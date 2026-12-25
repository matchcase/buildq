//! SSH client and versioned remote entry. Only validated launcher arguments
//! go through the remote shell. Job content always travels in a private frame.
mod execute;
mod storage;
pub mod stream;
use crate::{
    cargo_guard,
    config::{self, Profile, Settings, component, relative},
    disk::{self, GB},
    error::*,
    fs::{self, Dir},
    logs, queue,
    supervise::{self, Env, Events},
};
pub use execute::{Claim, supervise_job};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, IsTerminal, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::MetadataExt,
        },
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use stream::{Kind, Task};

fn hex(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn source_name(s: &str) -> bool {
    component(s)
        && !s.starts_with('-')
        && !matches!(
            s,
            ".queue" | ".bin" | "generations" | "partial" | "input" | "out" | "build" | ".lock"
        )
}
fn key(profile: &str, root: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for b in profile.bytes().chain([0]).chain(root.bytes()) {
        hash = (hash ^ b as u64).wrapping_mul(0x100000001b3)
    }
    let name = root
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .chars()
        .take(80)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    format!("{name}-{hash:016x}")
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    version: u32,
    profile: String,
    root: String,
    key: String,
    nonce: String,
    cwd: Vec<String>,
    policy: Profile,
    estimate: u64,
}
impl Plan {
    pub(crate) fn validate(&mut self) -> Result<()> {
        if self.version != 1 {
            return Err(Error(69, "incompatible buildq protocol".into()));
        }
        self.policy.validate()?;
        if !crate::cli::name(&self.profile)
            || !Path::new(&self.root).is_absolute()
            || !relative(&self.root[1..])
            || !source_name(self.name())
            || self.key != key(&self.profile, &self.root)
            || !hex(&self.nonce)
            || !self.cwd.iter().all(|s| component(s))
            || self.estimate == 0
        {
            return Err(usage("invalid generation request"));
        }
        Ok(())
    }
    fn name(&self) -> &str {
        self.root.rsplit('/').next().unwrap_or_default()
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tokens {
    receipt: String,
    claim: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    plan: Plan,
    claim: String,
    argv: Vec<Vec<u8>>,
    env: BTreeMap<String, Vec<u8>>,
    release: Option<String>,
    terminal: bool,
}
impl Request {
    fn args(&self) -> Vec<OsString> {
        self.argv.iter().cloned().map(OsString::from_vec).collect()
    }
    pub(crate) fn validate(&mut self) -> Result<()> {
        self.plan.validate()?;
        if !hex(&self.claim)
            || self.argv.first().is_none_or(Vec::is_empty)
            || self
                .argv
                .iter()
                .chain(self.env.values())
                .any(|x| x.contains(&0))
            || self
                .env
                .keys()
                .any(|k| !self.plan.policy.forward_env.contains(k))
            || self.release.as_ref().is_some_and(|s| {
                !s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
            })
        {
            return Err(usage("invalid run arguments"));
        }
        cargo_guard::inspect(&self.args(), &self.plan.policy.deny_subcommands)?;
        Ok(())
    }
}
fn shell(s: &str) -> String {
    shlex::try_quote(s)
        .expect("validated shell argument")
        .into_owned()
}
fn strings(a: &[&str]) -> Vec<OsString> {
    a.iter().map(OsString::from).collect()
}
fn ssh(p: &Profile, cmd: &str, status: bool) -> Vec<OsString> {
    p.ssh(status)
        .into_iter()
        .chain([p.host.clone(), cmd.into()])
        .map(OsString::from)
        .collect()
}
fn transport_env() -> Env {
    env::vars_os()
        .filter(|(k, _)| !k.as_bytes().starts_with(b"RSYNC_"))
        .collect()
}
fn probe(p: &Profile, cmd: &str, status: bool, ev: &mut Events) -> Result<Vec<u8>> {
    let o = Task::new(&ssh(p, cmd, status), &transport_env(), Kind::Probe).run(ev)?;
    match o.code {
        0 => Ok(o.out),
        126 | 127 | 69 => Err(Error(
            69,
            "remote helper unavailable or incompatible. Install buildq and set remote_bin = 'path'"
                .into(),
        )),
        _ => Err(temp(format!(
            "SSH unavailable: {}",
            String::from_utf8_lossy(&o.err)
        ))),
    }
}
pub fn observe(s: &Settings, rows: &mut Vec<Value>, ev: &mut Events) -> Result<()> {
    let profiles = match config::profiles(s) {
        Ok(p) => p,
        Err(e) => {
            warn(e.1);
            return Ok(());
        }
    };
    for (name, p) in profiles {
        let b = shell(&p.remote_base);
        let bin = if p.remote_bin == "path" {
            "buildq".into()
        } else {
            format!("{b}/.bin/buildq")
        };
        let cmd = format!("BUILDQ_REMOTE=1 BUILDQ_STATE={b}/.queue {bin} status --local --json");
        let result = probe(&p, &cmd, true, ev).and_then(|data| {
            let mut v: Value = serde_json::from_slice(&data)?;
            if v["version"] != 1 || !v["queues"][0].is_object() {
                return Err(temp("invalid status response"));
            }
            Ok(v["queues"][0].take())
        });
        ev.check()?;
        let mut q = result.unwrap_or_else(|e| {
            let reason = if e.0 == 69 { "never installed" } else { &e.1 };
            json!({"path":format!("{}/.queue",p.remote_base),"lane":"main",
                "readable":false,"error":reason,"jobs":null,"waiting":null,
                "running":null,"admission_error":null})
        });
        q["profile"] = json!(name);
        rows.push(q)
    }
    Ok(())
}
fn upload(p: &Profile, args: Vec<OsString>, cwd: &Path, ev: &mut Events) -> Result<()> {
    let env = transport_env();
    let mut t = Task::new(&args, &env, Kind::Upload);
    t.cwd = Some(cwd);
    let output = t.run(ev)?;
    if output.code != 0 {
        return Err(temp(format!(
            "rsync failed ({}) to {}",
            output.code, p.host
        )));
    }
    Ok(())
}
fn bootstrap(p: &Profile, nonce: &str, ev: &mut Events) -> Result<String> {
    let bin = if p.remote_bin == "path" {
        "buildq".into()
    } else {
        let os = match env::consts::OS {
            "macos" => "Darwin",
            _ => "Linux",
        };
        let arch = match env::consts::ARCH {
            "aarch64" => "arm64|aarch64",
            s => s,
        };
        let mut cmd = format!(
            "set -e; umask 077; test \"$(uname -s)\" = {os} || exit 69; case $(uname -m) in {arch}) ;; *) exit 69;; esac;"
        );
        for c in p.remote_base.split('/').chain([".bin"]) {
            let c = shell(c);
            cmd += &format!(" test ! -L ./{c} || exit 69; test -d ./{c} || mkdir ./{c}; cd ./{c};")
        }
        probe(p, &cmd, false, ev)?;
        let dir = format!("{}/.bin", shell(&p.remote_base));
        let mut args = strings(&[
            "rsync",
            "--checksum",
            "--archive",
            "--no-devices",
            "--no-specials",
            "-e",
            &p.transport(),
            &format!("--rsync-path=cd {dir} && exec rsync"),
            "--",
        ]);
        args.push(env::current_exe()?.into_os_string());
        args.push(format!("{}:.tmp-{nonce}", p.host).into());
        upload(p, args, Path::new("."), ev)?;
        let cmd = format!(
            "cd {dir} && test \"$(./.tmp-{nonce} --remote-run probe)\" = buildq-v1 && mv .tmp-{nonce} pin-{nonce} && ln pin-{nonce} link-{nonce} && mv -f link-{nonce} buildq || exit 69"
        );
        probe(p, &cmd, false, ev)?;
        format!("{dir}/pin-{nonce}")
    };
    if probe(p, &format!("{bin} --remote-run probe"), false, ev)? != b"buildq-v1\n" {
        return Err(Error(
            69,
            "incompatible buildq helper. Try remote_bin = \"path\"".into(),
        ));
    }
    Ok(bin)
}
fn matches_filter(s: &str, is_dir: bool, p: &Profile) -> Result<bool> {
    let c = fs::cstr(s.as_ref())?;
    for pat in p.filters() {
        if pat.ends_with('/') && !is_dir {
            continue;
        }
        let pat = fs::cstr(OsStr::new(pat.trim_matches('/')))?;
        // Both arguments are terminated C strings without embedded NULs.
        if unsafe { libc::fnmatch(pat.as_ptr(), c.as_ptr(), 0) } == 0 {
            return Ok(true);
        }
    }
    Ok(false)
}
fn estimate(path: &Path, p: &Profile, ev: &mut Events) -> Result<u64> {
    ev.check()?;
    let m = path.symlink_metadata()?;
    let mut size = 8192 + m.len().saturating_add(4095) / 4096 * 4096;
    if m.is_dir() {
        for child in path.read_dir()? {
            let c = child?;
            if matches_filter(&c.file_name().to_string_lossy(), c.file_type()?.is_dir(), p)? {
                continue;
            }
            size = size.saturating_add(estimate(&c.path(), p, ev)?)
        }
    }
    Ok(size)
}
fn sources(root: &Path, p: &Profile, ev: &mut Events) -> Result<(Vec<OsString>, u64)> {
    let parent = root
        .parent()
        .ok_or_else(|| usage("cannot upload filesystem root"))?;
    // A protected ancestor cannot become an implicit include by changing
    // the start of the transfer, even for cwd sync and explicit siblings.
    for part in parent.iter().skip(1) {
        if matches_filter(&part.to_string_lossy(), true, p)? {
            return Err(usage("source beneath an excluded directory"));
        }
    }
    let mut sources = vec![];
    let mut size = 65536u64;
    for path in std::iter::once(root.to_owned()).chain(p.extra_paths.iter().map(|s| root.join(s))) {
        let actual = path
            .canonicalize()
            .map_err(|e| usage(format!("{}: {e}", path.display())))?;
        let rel = actual
            .strip_prefix(parent)
            .map_err(|_| usage("extra outside source parent"))?;
        if rel.as_os_str().is_empty()
            || sources
                .iter()
                .any(|x: &PathBuf| x.starts_with(&actual) || actual.starts_with(x))
        {
            return Err(usage("overlapping sources"));
        }
        let mut walk = PathBuf::new();
        for c in path.components() {
            walk.push(c);
            if walk.is_symlink() {
                return Err(usage("symlink in source"));
            }
        }
        walk = parent.to_owned();
        for c in rel {
            walk.push(c);
            let s = c.to_str().ok_or_else(|| usage("invalid source name"))?;
            if !source_name(s)
                || matches_filter(s, walk.is_dir(), p)?
                || matches_filter(
                    &walk.strip_prefix(parent).unwrap().to_string_lossy(),
                    walk.is_dir(),
                    p,
                )?
            {
                return Err(usage("protected or invalid source path"));
            }
        }
        size = size.saturating_add(estimate(&actual, p, ev)?);
        sources.push(actual)
    }
    Ok((
        sources
            .iter()
            .map(|path| {
                Path::new(".")
                    .join(path.strip_prefix(parent).unwrap())
                    .into_os_string()
            })
            .collect(),
        size,
    ))
}
pub fn submit(s: &Settings, name: &str, a: Vec<OsString>, ev: &mut Events) -> Result<u8> {
    let p = config::profiles(s)?
        .remove(name)
        .ok_or_else(|| usage(format!("unknown profile {name}")))?;
    let cargo = cargo_guard::inspect(&a, &p.deny_subcommands)?;
    let env = transport_env();
    let root = if p.sync_mode == "cwd" {
        s.cwd.clone()
    } else {
        let o = Task::new(
            &strings(&["git", "rev-parse", "--show-toplevel"]),
            &env,
            Kind::Helper,
        )
        .run(ev)?;
        if o.code != 0 {
            return Err(usage("not a Git worktree"));
        }
        Path::new(OsStr::from_bytes(
            o.out.strip_suffix(b"\n").unwrap_or(&o.out),
        ))
        .canonicalize()
        .map_err(|_| usage("invalid worktree root"))?
    };
    let rel = s
        .cwd
        .strip_prefix(&root)
        .map_err(|_| usage("cwd outside Git root"))?;
    let (src, estimate) = sources(&root, &p, ev)?;
    let root_str = root
        .to_str()
        .ok_or_else(|| usage("invalid worktree path"))?;
    let nonce = fs::random()?;
    let mut plan = Plan {
        version: 1,
        profile: name.into(),
        root: root_str.into(),
        key: key(name, root_str),
        nonce: nonce.clone(),
        cwd: rel
            .iter()
            .map(|v| v.to_string_lossy().into_owned())
            .collect(),
        policy: p.clone(),
        estimate,
    };
    // SSH credentials, local paths and filters are client-only data.
    plan.policy.ssh_args.clear();
    plan.policy.extra_paths.clear();
    plan.policy.sync_excludes.clear();
    plan.validate()?;
    let release = if cargo.detected {
        Task::new(&strings(&["rustc", "--version"]), &env, Kind::Helper)
            .run(ev)
            .ok()
            .and_then(|x| {
                String::from_utf8_lossy(&x.out)
                    .split_whitespace()
                    .nth(1)
                    .map(str::to_owned)
            })
    } else {
        None
    };
    let forward = p
        .forward_env
        .iter()
        .filter_map(|k| env::var_os(k).map(|s| (k.clone(), s.into_vec())))
        .collect();
    let bin = bootstrap(&p, &nonce, ev)?;
    let operation = |op: &str| ssh(&p, &format!("{bin} --remote-run {op}"), false);
    let reserve = operation("reserve");
    let mut t = Task::new(&reserve, &env, Kind::Reserve);
    t.input = stream::frame(&plan)?;
    let reply = t.run(ev)?;
    if reply.code != 0 {
        return Err(temp("remote reservation failed"));
    }
    let tokens: Tokens =
        serde_json::from_slice(&reply.out).map_err(|_| temp("invalid reservation response"))?;
    if !hex(&tokens.receipt) || !hex(&tokens.claim) {
        return Err(temp("invalid reservation tokens"));
    }
    let receiver = format!(
        "--rsync-path={bin} --remote-run receive {} {} {nonce} {}",
        shell(&p.remote_base),
        plan.key,
        tokens.receipt
    );
    let mut args = strings(&[
        "rsync",
        "--checksum",
        "--archive",
        "--relative",
        "--safe-links",
        "--no-devices",
        "--no-specials",
        "-e",
        &p.transport(),
        &receiver,
    ]);
    args.extend(
        p.filters()
            .map(|x| OsString::from(format!("--filter=- {x}"))),
    );
    args.push("--".into());
    args.extend(src);
    args.push(format!("{}:partial", p.host).into());
    let start = Instant::now();
    warn(format!(
        "sending {} to {}. Ignored files may contain secrets.",
        root.display(),
        p.host
    ));
    upload(&p, args, root.parent().unwrap(), ev)?;
    warn(format!(
        "transfer finished in {:.2}s",
        start.elapsed().as_secs_f64()
    ));
    let req = Request {
        plan,
        claim: tokens.claim,
        argv: a.into_iter().map(OsString::into_vec).collect(),
        env: forward,
        release,
        terminal: io::stdout().is_terminal(),
    };
    let run = operation("run");
    let mut t = Task::new(&run, &env, Kind::Run);
    t.input = stream::frame(&req)?;
    Ok(t.run(ev)?.code)
}
pub fn entry(args: &[OsString], ev: &mut Events) -> Result<u8> {
    let a: Vec<_> = args
        .iter()
        .map(|s| s.to_str().ok_or_else(|| usage("invalid helper option")))
        .collect::<Result<_>>()?;
    match a.as_slice() {
        ["probe"] => {
            println!("buildq-v1");
            Ok(0)
        }
        ["reserve"] => {
            let mut p: Plan = stream::request(ev, stream::stdin_file()?)?;
            p.validate()?;
            ev.control = true;
            let reply = storage::reserve(p, ev)?;
            writeln!(io::stdout(), "{}", serde_json::to_string(&reply)?)?;
            Ok(0)
        }
        ["receive", base, key, nonce, token, rest @ ..] => {
            storage::receive(base, key, nonce, token, rest, ev)
        }
        ["run"] => {
            let mut req: Request = stream::request(ev, stream::stdin_file()?)?;
            req.validate()?;
            stream::begin()?;
            ev.control = true;
            execute::run(req, ev)
        }
        _ => Err(usage("invalid internal operation")),
    }
}
