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
    // Older owner records remain readable for recovery. New reservations
    // require the entry count to bound destination allocation slack.
    #[serde(default)]
    entries: u64,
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
#[derive(Clone, Copy, PartialEq)]
enum FilterUse {
    Ancestor,
    Source,
    Estimate,
}

// With --relative the transfer root is the source parent. A leading slash
// anchors there. Otherwise rsync compares the final N path components.
fn matches_filter(rel: &Path, is_dir: bool, p: &Profile, usage: FilterUse) -> Result<bool> {
    let path = rel.as_os_str().as_bytes();
    for pattern in p.filters() {
        if pattern.ends_with('/') && !is_dir {
            continue;
        }
        let pattern = pattern.strip_suffix('/').unwrap_or(pattern);
        let anchored = pattern.starts_with('/');
        if anchored && usage == FilterUse::Ancestor {
            continue;
        }
        let rule = pattern.strip_prefix('/').unwrap_or(pattern);
        let recursive = rule.contains("**");
        let glob = rule.contains(['*', '?', '[']);
        // fnmatch is not rsync wildmatch. Never subtract complex syntax
        // or locale-sensitive glob comparisons from a capacity reservation.
        if usage == FilterUse::Estimate
            && (recursive
                || rule.contains(['[', '\\'])
                || glob && (!rule.is_ascii() || !path.is_ascii()))
        {
            continue;
        }
        let mut candidate = path;
        if !anchored && !recursive {
            let slashes = rule.bytes().filter(|&c| c == b'/').count();
            if let Some((i, _)) = path
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, c)| **c == b'/')
                .nth(slashes)
            {
                candidate = &path[i + 1..];
            }
        }
        loop {
            let matched = if !glob {
                rule.as_bytes() == candidate
            } else {
                let pat = fs::cstr(rule.as_ref())?;
                let c = fs::cstr(OsStr::from_bytes(candidate))?;
                let flags = if recursive { 0 } else { libc::FNM_PATHNAME };
                // Both inputs are NUL-terminated and borrowed for this call.
                unsafe { libc::fnmatch(pat.as_ptr(), c.as_ptr(), flags) == 0 }
            };
            if matched {
                return Ok(true);
            }
            if anchored || !recursive {
                break;
            }
            let Some(pos) = candidate.iter().position(|b| *b == b'/') else {
                break;
            };
            candidate = &candidate[pos + 1..];
        }
    }
    Ok(false)
}

#[derive(Default)]
struct UploadSize {
    bytes: u64,
    entries: u64,
}
impl UploadSize {
    fn add(&mut self, m: &std::fs::Metadata) {
        // Sparse inputs can expand in transit. Keep any larger allocation
        // reported on the source, but defer block rounding to the receiver.
        self.bytes = self
            .bytes
            .saturating_add(m.len().max(m.blocks().saturating_mul(512)));
        self.entries = self.entries.saturating_add(1);
    }
}
fn estimate(
    parent: &Path,
    rel: &Path,
    p: &Profile,
    size: &mut UploadSize,
    visit: &mut impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    let path = parent.join(rel);
    let m = path.symlink_metadata()?;
    if matches_filter(rel, m.is_dir(), p, FilterUse::Estimate)? {
        return Ok(());
    }
    visit(rel)?;
    size.add(&m);
    if m.is_dir() {
        for child in path.read_dir()? {
            let name = child?.file_name();
            estimate(parent, &rel.join(name), p, size, visit)?;
        }
    }
    Ok(())
}
fn sources(root: &Path, p: &Profile, ev: &mut Events) -> Result<(Vec<OsString>, UploadSize)> {
    let parent = root
        .parent()
        .ok_or_else(|| usage("cannot upload filesystem root"))?;
    // A protected ancestor cannot become an implicit include by changing
    // the start of the transfer, even for cwd sync and explicit siblings.
    for part in parent.iter().skip(1) {
        if matches_filter(Path::new(part), true, p, FilterUse::Ancestor)? {
            return Err(usage("source beneath an excluded directory"));
        }
    }
    let mut sources = vec![];
    let mut size = UploadSize {
        bytes: 65536,
        entries: 0,
    };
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
            let relative = walk.strip_prefix(parent).unwrap();
            if !source_name(s) || matches_filter(relative, walk.is_dir(), p, FilterUse::Source)? {
                return Err(usage("protected or invalid source path"));
            }
            // --relative also creates implied parents of nested extras.
            if relative != rel {
                size.add(&walk.symlink_metadata()?)
            }
        }
        estimate(parent, rel, p, &mut size, &mut |_| ev.check())?;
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
    let cwd = rel
        .iter()
        .map(|v| {
            v.to_str()
                .map(str::to_owned)
                .ok_or_else(|| usage("non-UTF-8 worktree cwd component"))
        })
        .collect::<Result<Vec<_>>>()?;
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
        cwd,
        policy: p.clone(),
        estimate: estimate.bytes,
        entries: estimate.entries,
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
    let (bin, tokens) = match open_upload(&p, &plan, &env, ev) {
        Ok(session) => session,
        Err(e) => {
            // No run was dispatched. Clean only this invocation's private
            // bootstrap names. A disconnected client falls back to sweeping.
            if p.remote_bin == "auto" && ev.signal.is_none() {
                let mut cmd = String::from("set -e;");
                for part in p.remote_base.split('/').chain([".bin"]) {
                    let part = shell(part);
                    cmd += &format!(" test ! -L ./{part} || exit 1; cd ./{part};");
                }
                cmd += &format!(" rm -f .tmp-{nonce} link-{nonce} pin-{nonce}");
                let _ = probe(&p, &cmd, false, ev);
            }
            return Err(e);
        }
    };
    let operation = |op: &str| ssh(&p, &format!("{bin} --remote-run {op}"), false);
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
    let key = plan.key.clone();
    let prepare = (|| {
        upload(&p, args, root.parent().unwrap(), ev)?;
        warn(format!(
            "transfer finished in {:.2}s",
            start.elapsed().as_secs_f64()
        ));
        let req = Request {
            plan,
            claim: tokens.claim.clone(),
            argv: a.into_iter().map(OsString::into_vec).collect(),
            env: forward,
            release,
            terminal: io::stdout().is_terminal(),
        };
        stream::frame(&req)
    })();
    let input = match prepare {
        Ok(input) => input,
        Err(e) => {
            // Only the holder of the unused claim can relinquish an upload.
            // Once dispatch starts, the outcome may be uncertain. Never
            // attempt to roll back a potentially queued or running command.
            let cleanup = operation("abandon");
            let mut t = Task::new(&cleanup, &env, Kind::Probe);
            t.input = stream::frame(&(&p.remote_base, key, nonce, tokens.claim))?;
            let _ = t.run(ev);
            return Err(e);
        }
    };
    let run = operation("run");
    let mut t = Task::new(&run, &env, Kind::Run);
    t.input = input;
    Ok(t.run(ev)?.code)
}
fn open_upload(p: &Profile, plan: &Plan, env: &Env, ev: &mut Events) -> Result<(String, Tokens)> {
    let bin = bootstrap(p, &plan.nonce, ev)?;
    let reserve = ssh(p, &format!("{bin} --remote-run reserve"), false);
    let mut t = Task::new(&reserve, env, Kind::Reserve);
    t.input = stream::frame(plan)?;
    let reply = t.run(ev)?;
    if reply.code != 0 {
        return Err(temp("remote reservation failed"));
    }
    let tokens: Tokens =
        serde_json::from_slice(&reply.out).map_err(|_| temp("invalid reservation response"))?;
    if !hex(&tokens.receipt) || !hex(&tokens.claim) {
        return Err(temp("invalid reservation tokens"));
    }
    Ok((bin, tokens))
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
        ["abandon"] => {
            let (base, key, nonce, claim): (String, String, String, String) =
                stream::request(ev, stream::stdin_file()?)?;
            storage::abandon(&base, &key, &nonce, &claim)?;
            Ok(0)
        }
        ["receive", base, key, nonce, token, rest @ ..] => {
            storage::receive(base, key, nonce, token, rest, ev)
        }
        ["run"] => {
            let mut req: Request = stream::request(ev, stream::stdin_file()?)?;
            req.validate()?;
            stream::begin();
            ev.control = true;
            execute::run(req, ev)
        }
        _ => Err(usage("invalid internal operation")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, fs, process::Command};

    fn received(root: &Path, dir: &Path, set: &mut BTreeSet<PathBuf>) -> u64 {
        let mut bytes = 0;
        for e in dir.read_dir().unwrap() {
            let path = e.unwrap().path();
            set.insert(path.strip_prefix(root).unwrap().into());
            let m = path.symlink_metadata().unwrap();
            bytes += m.len().max(m.blocks() * 512);
            if m.is_dir() {
                bytes += received(root, &path, set)
            }
        }
        bytes
    }

    #[test]
    fn estimate_covers_real_relative_rsync() {
        let root = env::temp_dir().join(format!("estimate-{}", crate::fs::random().unwrap()));
        fs::create_dir(&root).unwrap();
        for path in [
            "remote/big",
            "src/remote/other",
            "work/remote/big",
            "work/src/remote/big",
            "work/nested/src/remote/keep",
            "work/nested/remote/big",
            "work/nested/a.ext",
            "work/file/remote",
            "work/normal",
            "work/.git/hidden",
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![b'a'; 262145]).unwrap();
        }
        for (i, rule) in [
            "/remote/",
            "src/remote/",
            "remote/",
            "*.ext",
            "/work/src/remote/",
            "/work/remote",
            "/src/remote/",
            "src/*/",
            "**/remote/",
            "[ab].ext",
        ]
        .iter()
        .enumerate()
        {
            let profile = Profile {
                sync_excludes: vec![rule.to_string()],
                ..Profile::default()
            };
            let dest = root.join(format!("dst-{i}"));
            fs::create_dir(&dest).unwrap();
            let mut estimated = BTreeSet::new();
            let mut size = UploadSize::default();
            for src in ["work", "remote", "src"] {
                estimate(&root, Path::new(src), &profile, &mut size, &mut |path| {
                    estimated.insert(path.to_owned());
                    Ok(())
                })
                .unwrap();
            }
            let result = Command::new("rsync")
                .current_dir(&root)
                .args([
                    "--archive",
                    "--relative",
                    "--checksum",
                    "--safe-links",
                    "--no-devices",
                    "--no-specials",
                ])
                .args(profile.filters().map(|v| format!("--filter=- {v}")))
                .args(["--", "./work", "./remote", "./src"])
                .arg(&dest)
                .status()
                .unwrap();
            assert!(result.success());
            let mut actual = BTreeSet::new();
            let transferred = received(&dest, &dest, &mut actual);
            assert_eq!(size.entries, estimated.len() as u64);
            let bytes = storage::reservation_bytes(size.bytes, size.entries, 4096).unwrap();
            assert!(bytes >= transferred, "{rule}: {bytes} < {transferred}");
            assert!(
                actual.is_subset(&estimated),
                "{rule}: missing {:?}",
                actual.difference(&estimated)
            );
            if !rule.contains("**") && !rule.contains('[') {
                assert_eq!(actual, estimated, "{rule}")
            }
        }
        fs::remove_dir_all(root).unwrap();
    }
}
