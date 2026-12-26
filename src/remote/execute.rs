use super::*;
use queue::{LanePaths, Ticket};
use storage::{Owner, Phase, Store, enter, walk};
pub struct Claim {
    pub req: Request,
    pub lease: File,
    store: Store,
    gen_dir: Dir,
    owner: Owner,
    mirror: Option<File>,
}
impl Claim {
    pub fn open(req: Request, existing: Option<File>) -> Result<Self> {
        let p = &req.plan;
        let store = Store::open(&p.policy.remote_base, &p.key, false)?;
        let gen_dir = store.generation(&p.nonce)?;
        let f = gen_dir.read("lease")?;
        let inherited = existing.is_some();
        let lease = match existing {
            Some(l) if fs::same(&l.metadata()?, &f.metadata()?) && !storage::take(&f)? => l,
            None if storage::take(&f)? => f,
            _ => return Err(temp("invalid or busy lease")),
        };
        let mut owner = Owner::read(&gen_dir, &p.key, &p.nonce)?;
        if serde_json::to_vec(p)? != serde_json::to_vec(&owner.plan)? {
            return Err(temp("generation policy mismatch"));
        }
        if inherited {
            if owner.phase != Phase::Claimed || owner.claim.is_some() {
                return Err(temp("invalid generation handoff"));
            }
        } else {
            if owner.phase != Phase::Ready
                || owner.expired()
                || owner.claim.as_ref() != Some(&req.claim)
            {
                return Err(temp("expired or invalid claim token"));
            }
            owner.claim = None;
            owner.save(&gen_dir, Phase::Claimed)?;
        }
        Ok(Self {
            req,
            lease,
            store,
            gen_dir,
            owner,
            mirror: None,
        })
    }
    pub fn bind(&mut self, ticket: &str) -> Result<()> {
        self.owner.ticket = Some(ticket.into());
        self.owner.save(&self.gen_dir, Phase::Claimed)
    }
    pub fn cleanup(&mut self) {
        let n = &self.req.plan.nonce;
        let result = (|| -> Result<()> {
            self.owner.save(&self.gen_dir, Phase::Terminal)?;
            if !self.owner.groups_gone() {
                return Err(temp("generation process group still active"));
            }
            if self.mirror.is_none() {
                let l = self.store.mirror.lockfile(".lock")?;
                if !storage::take(&l)? {
                    return Ok(());
                }
                self.mirror = Some(l)
            }
            let capacity = self.store.base.lockfile(".capacity.lock")?;
            if !storage::take(&capacity)? {
                return Ok(());
            }
            self.store.discard(n, &self.gen_dir)?;
            self.store.sweep()?;
            Ok(())
        })();
        if let Err(e) = result {
            warn(format!("generation cleanup deferred: {}", e.1))
        }
    }
    fn cwd(&self) -> PathBuf {
        let p = &self.req.plan;
        self.store
            .path
            .join(&p.key)
            .join("generations")
            .join(&p.nonce)
            .join("input")
            .join(p.name())
            .join(p.cwd.iter().collect::<PathBuf>())
    }
    fn prepare(&mut self, t: &Ticket, ev: &mut Events) -> Result<Env> {
        self.mirror = Some(self.store.lock(ev)?);
        let req = &self.req;
        let p = &req.plan;
        let policy = &p.policy;
        self.store.identity(p, false)?;
        let g = self.store.generation(&p.nonce)?;
        self.owner = Owner::read(&g, &p.key, &p.nonce)?;
        if self.owner.phase != Phase::Claimed
            || self.owner.ticket.as_deref() != Some(&t.name)
            || !fs::same(&g.0.metadata()?, &self.gen_dir.0.metadata()?)
            || t.cwd != self.cwd()
            || t.argv != req.args()
        {
            return Err(temp("generation or ticket binding changed"));
        }
        self.owner.save(&g, Phase::Running)?;
        let root = g.dir("input", false)?.dir(p.name(), false)?;
        let mut cwd = Dir(root.0.try_clone()?);
        let pinned =
            |d: &Dir| d.read("rust-toolchain.toml").is_ok() || d.read("rust-toolchain").is_ok();
        let mut pin = pinned(&root);
        for c in &p.cwd {
            cwd = cwd.dir(c, false)?;
            pin |= pinned(&cwd)
        }
        g.mkdir("out")?;
        g.mkdir("build")?;
        let out = walk(&g.dir("out", false)?, &policy.cargo_target_dir, true)?;
        let build = g.dir("build", false)?;
        let dev = g.0.metadata()?.dev();
        for d in [&root, &cwd, &out, &build] {
            if d.0.metadata()?.dev() != dev {
                return Err(temp("managed directories span filesystems"));
            }
        }
        enter(&cwd)?;
        let nice = supervise::priority(policy.nice)?;
        let mut env: Env = env::vars_os()
            .filter(|(k, _)| !k.as_bytes().starts_with(b"BUILDQ_"))
            .collect();
        for (k, v) in &req.env {
            env.insert(k.into(), OsString::from_vec(v.clone()));
        }
        let home = storage::home()?;
        let mut path = home.join(".cargo/bin").into_os_string();
        path.push(":");
        path.push(config::var("PATH").unwrap_or_else(|| "/bin:/usr/bin".into()));
        let generation = self
            .store
            .path
            .join(&p.key)
            .join("generations")
            .join(&p.nonce);
        let target = generation
            .join("out")
            .join(&policy.cargo_target_dir)
            .into_os_string();
        for (k, v) in [
            ("PATH", path),
            ("PWD", t.cwd.clone().into_os_string()),
            ("BUILDQ_REMOTE", "1".into()),
            (
                "BUILDQ_STATE",
                self.store.path.join(".queue").into_os_string(),
            ),
            ("BUILDQ_ACTIVE_JOB", t.name.clone().into()),
            ("CARGO_TARGET_DIR", target.clone()),
            ("CARGO_BUILD_TARGET_DIR", target),
            (
                "CARGO_BUILD_BUILD_DIR",
                generation.join("build").into_os_string(),
            ),
            ("CARGO_BUILD_JOBS", policy.jobs.to_string().into()),
        ] {
            env.insert(k.into(), v);
        }
        if req.terminal {
            env.entry("CARGO_TERM_COLOR".into())
                .or_insert("always".into());
        }
        let check = |owner: &mut Owner, ev: &mut Events| {
            self.store.check(policy, 0, false, Some((owner, &g)), ev)
        };
        check(&mut self.owner, ev)?;
        disk::memory(policy.min_mem_gb, ev)?;
        check(&mut self.owner, ev)?;
        let cargo = cargo_guard::inspect(&t.argv, &policy.deny_subcommands)?;
        if cargo.detected {
            prepare_cargo(&cargo, pin, req, &mut env, ev, &mut self.owner, &g)?;
        }
        check(&mut self.owner, ev)?;
        warn(format!(
            "cwd {}  nice {nice}  jobs {}  disk floor {} GB  quota {} GB",
            t.cwd.display(),
            policy.jobs,
            policy.min_free_gb,
            policy.max_base_gb
        ));
        Ok(env)
    }
}
fn prepare_cargo(
    cargo: &cargo_guard::Cargo,
    pin: bool,
    req: &Request,
    env: &mut Env,
    ev: &mut Events,
    owner: &mut Owner,
    dir: &Dir,
) -> Result<()> {
    let missing = || Error(69, "remote Rust toolchain unavailable".into());
    if !pin
        && cargo.toolchain.is_none()
        && let Some(release) = &req.release
        && Task::new(&strings(&["rustup", "--version"]), env, Kind::Helper)
            .start(ev, Some((owner, dir)))
            .is_ok_and(|o| o.code == 0)
    {
        env.insert("RUSTUP_TOOLCHAIN".into(), release.into());
    }
    let mut tool =
        |bin: &str, args: &[&str], extra: &[OsString], ev: &mut Events| -> Result<stream::Output> {
            let mut a = vec![OsString::from(bin)];
            if let Some(t) = &cargo.toolchain {
                a.push(t.clone())
            }
            a.extend(strings(args));
            a.extend_from_slice(extra);
            Task::new(&a, env, Kind::Helper)
                .start(ev, Some((owner, dir)))
                .map_err(|e| if e.0 >= 128 { e } else { missing() })
        };
    for bin in ["rustc", "cargo"] {
        let o = tool(bin, &["--version"], &[], ev)?;
        if o.code != 0 {
            return Err(missing());
        }
        warn(String::from_utf8_lossy(&o.out).trim())
    }
    let offline = cargo.offline
        || env
            .get(OsStr::new("CARGO_NET_OFFLINE"))
            .is_some_and(|v| v == "true");
    if req.plan.policy.cargo_fetch
        && !offline
        && tool("cargo", &["fetch", "-q"], &cargo.fetch, ev)?.code != 0
    {
        warn("fetch failed, trying the cached build")
    }
    if offline {
        let o = tool(
            "cargo",
            &["metadata", "--offline", "--format-version", "1"],
            &cargo.metadata,
            ev,
        )?;
        let msg = String::from_utf8_lossy(&o.err);
        if o.code != 0
            && [
                "no matching package",
                "failed to download",
                "attempting to make an HTTP request",
                "can't checkout",
            ]
            .iter()
            .any(|s| msg.contains(s))
        {
            return Err(Error(69, msg.into_owned()));
        }
    }
    Ok(())
}
pub fn run(req: Request, ev: &mut Events) -> Result<u8> {
    let result = (|| {
        let mut claim = Claim::open(req, None)?;
        let s = Settings {
            cwd: claim.cwd(),
            base: claim.store.path.join(".queue"),
            remote: true,
        };
        let queued = (|| {
            let q = LanePaths::writable(&s, "main")?;
            let t = queue::enqueue(
                &q,
                ev,
                claim.req.args(),
                s.cwd,
                true,
                &crate::cli::RunOpts::default(),
                |n| claim.bind(n),
            )?;
            Ok((q, t))
        })();
        let (q, t) = match queued {
            Ok(v) => v,
            Err(e) => {
                claim.cleanup();
                return Err(e);
            }
        };
        supervise::handoff(q, t, ev, Some(claim))
    })();
    stream::finish(result.unwrap_or_else(Error::report))
}
pub fn supervise_job(q: LanePaths, mut t: Ticket, ev: &mut Events, mut claim: Claim) -> Result<u8> {
    let code = if let Err(e) = t.promote(&q, ev) {
        t.abort(&q, ev, e)
    } else {
        let mut outcome = "refused-prepare";
        let result = (|| {
            let env = claim.prepare(&t, ev)?;
            ev.check()?;
            t.mark_started();
            outcome = "finished";
            let out = Task::new(&t.argv, &env, Kind::Job)
                .start(ev, Some((&mut claim.owner, &claim.gen_dir)))?;
            Ok(out.code)
        })();
        let code = result.unwrap_or_else(Error::report);
        t.finish(&q, ev, code, outcome);
        code
    };
    drop(t);
    claim.cleanup();
    drop(claim);
    drop(q);
    stream::finish(code)
}
