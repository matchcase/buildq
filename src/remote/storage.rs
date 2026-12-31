//! Per-base capacity accounting and generation state machine.
use super::*;
use std::{
    fs::{Permissions, TryLockError},
    os::unix::fs::PermissionsExt,
};
use supervise::{alive, process_start};
pub fn home() -> Result<PathBuf> {
    let home = config::var("HOME")
        .map(PathBuf::from)
        .unwrap_or(config::account_home()?);
    if !home.is_absolute() {
        return Err(usage("invalid remote home"));
    }
    Ok(home)
}
pub fn walk(start: &Dir, rel: &str, create: bool) -> Result<Dir> {
    if !relative(rel) {
        return Err(usage("invalid managed path"));
    }
    let mut d = Dir(start.0.try_clone()?);
    for c in rel.split('/') {
        d = d.dir(c, create)?;
        if create {
            d.secure(0o022)?
        }
    }
    Ok(d)
}
pub fn enter(d: &Dir) -> Result<()> {
    // Pin the checked directory rather than resolving a second pathname.
    fs::cv(unsafe { libc::fchdir(d.as_raw_fd()) })?;
    Ok(())
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Reserved,
    PreReceiver,
    Receiving,
    Verified,
    Ready,
    Claimed,
    Running,
    Terminal,
}
#[derive(Serialize, Deserialize, Clone)]
pub struct Process {
    pub pid: i32,
    start: Option<u64>,
}
impl Process {
    pub fn new(pid: i32) -> Self {
        Self {
            pid,
            start: process_start(pid),
        }
    }
    pub fn this() -> Self {
        Self::new(std::process::id() as i32)
    }
    fn gone(&self) -> bool {
        alive(self.pid, self.start) == Some(false)
    }
    fn group_gone(&self) -> bool {
        self.pid > 1
            && unsafe { libc::kill(-self.pid, 0) } != 0
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    pub plan: Plan,
    uid: u32,
    dev: u64,
    ino: u64,
    pub phase: Phase,
    pub time: f64,
    pub bytes: u64,
    pub holder: Process,
    pub receiver: Option<Process>,
    pub job: Option<Process>,
    // A helper leader can exit while descendants remain in its PGID.
    #[serde(default)]
    helpers: Vec<Process>,
    pub ticket: Option<String>,
    receipt: Option<String>,
    pub claim: Option<String>,
}
impl Owner {
    pub fn save(&mut self, d: &Dir, phase: Phase) -> Result<()> {
        self.phase = phase;
        self.time = logs::now();
        self.holder = Process::this();
        d.atomic("owner.json", &serde_json::to_vec(self)?)?;
        Ok(())
    }
    pub fn read(d: &Dir, key: &str, nonce: &str) -> Result<Self> {
        let mut o: Self = serde_json::from_reader(d.read("owner.json")?)?;
        o.plan.validate()?;
        let m = d.0.metadata()?;
        if o.uid != fs::uid()
            || o.dev != m.dev()
            || o.ino != m.ino()
            || o.plan.nonce != nonce
            || o.plan.key != key
        {
            return Err(temp("generation identity changed"));
        }
        Ok(o)
    }
    pub fn groups_gone(&self) -> bool {
        self.receiver
            .iter()
            .chain(&self.job)
            .chain(&self.helpers)
            .all(|child| child.gone() && child.group_gone())
    }
    pub fn publish_child(&mut self, dir: &Dir, kind: Kind, pid: i32) -> Result<()> {
        let child = Process::new(pid);
        match kind {
            Kind::Job => self.job = Some(child),
            Kind::Helper => self.helpers.push(child),
            _ => return Err(fail("unexpected generation child")),
        }
        self.save(dir, self.phase.clone())
    }
    // Called only after monitor has reaped this leader. Retain the durable
    // identity on any uncertainty, including a still-live process group.
    pub fn reaped(&mut self, dir: &Dir, pid: i32) -> Result<()> {
        let clear = |p: &Process| p.pid == pid && p.gone() && p.group_gone();
        // A failed publication must not let a later save silently forget
        // a recorded group. Commit the in-memory change only after sync.
        let mut updated = self.clone();
        if updated.job.as_ref().is_some_and(clear) {
            updated.job = None
        }
        updated.helpers.retain(|p| !clear(p));
        updated.save(dir, self.phase.clone())?;
        *self = updated;
        Ok(())
    }
    pub fn expired(&self) -> bool {
        logs::now() - self.time >= 3600.
    }
}
pub struct Store {
    pub path: PathBuf,
    pub base: Dir,
    pub mirror: Dir,
    pub gens: Dir,
    pub key: String,
}
fn valid_key(k: &str) -> bool {
    k.rsplit_once('-').is_some_and(|(name, hash)| {
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            && hash.len() == 16
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
    })
}
impl Store {
    pub fn open(base: &str, key: &str, create: bool) -> Result<Self> {
        if !valid_key(key) || !relative(base) {
            return Err(usage("invalid remote base or key"));
        }
        let home = home()?;
        let path = home.join(base);
        let base = walk(&Dir::open(&home, false)?, base, create)?;
        base.secure(0o077)?;
        let mirror = base.dir(key, create)?;
        mirror.secure(0o077)?;
        let gens = mirror.dir("generations", create)?;
        gens.secure(0o077)?;
        let dev = base.0.metadata()?.dev();
        if mirror.0.metadata()?.dev() != dev || gens.0.metadata()?.dev() != dev {
            return Err(temp("managed storage must occupy one filesystem"));
        }
        Ok(Self {
            base,
            path,
            mirror,
            gens,
            key: key.into(),
        })
    }
    pub fn generation(&self, n: &str) -> Result<Dir> {
        if !hex(n) {
            return Err(usage("invalid nonce"));
        }
        let d = self.gens.dir(n, false)?;
        d.secure(0o077)?;
        if d.0.metadata()?.dev() != self.base.0.metadata()?.dev() {
            return Err(temp("invalid generation device"));
        }
        Ok(d)
    }
    pub fn lock(&self, ev: &mut Events) -> Result<File> {
        let f = self.mirror.lockfile(".lock")?;
        ev.lock(&f)?;
        Ok(f)
    }
    fn locks(&self, ev: &mut Events) -> Result<(File, File)> {
        let mut announced = false;
        loop {
            ev.check()?;
            let m = self.mirror.lockfile(".lock")?;
            let b = self.base.lockfile(".capacity.lock")?;
            if take(&m)? && take(&b)? {
                ev.check()?;
                return Ok((m, b));
            }
            drop((m, b));
            if !announced {
                warn("waiting for remote mirror or capacity lock");
                announced = true
            }
            ev.sleep(50)?
        }
    }
    pub fn identity(&self, p: &Plan, create: bool) -> Result<()> {
        let identity = serde_json::to_vec(&(&p.profile, &p.root))?;
        match self.mirror.read(".identity") {
            Ok(mut f) => {
                let mut data = vec![];
                std::io::Read::read_to_end(&mut f, &mut data)?;
                if data != identity {
                    return Err(temp("worktree key collision"));
                }
            }
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                self.mirror.atomic(".identity", &identity)?
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
    // A bootstrap can be interrupted before it has a generation. The
    // capacity lock serializes publication across every mirror in this base.
    // Preserve even malformed generation names that match a candidate nonce.
    fn sweep_bootstraps(&self, now: f64) -> Result<()> {
        let bin = match self.base.dir(".bin", false) {
            Ok(bin) => bin,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        bin.secure(0o077)?;
        let mut protected = std::collections::HashSet::new();
        for name in self.base.names()? {
            let Some(k) = name.to_str().filter(|s| valid_key(s)) else {
                continue;
            };
            let mirror = self.base.dir(k, false)?;
            let gens = mirror.dir("generations", false)?;
            for name in gens.names()? {
                let Some(name) = name.to_str() else { continue };
                let n = name
                    .strip_prefix(".trash-")
                    .or_else(|| name.strip_prefix(".reserve-"))
                    .unwrap_or(name);
                if hex(n) {
                    protected.insert(n.to_owned());
                }
            }
        }
        for name in bin.names()? {
            let Some(name) = name.to_str() else { continue };
            let Some(nonce) = [".tmp-", "pin-", "link-"]
                .iter()
                .find_map(|prefix| name.strip_prefix(prefix))
                .filter(|s| hex(s))
            else {
                continue;
            };
            if protected.contains(nonce) {
                continue;
            }
            let Ok(file) = bootstrap_file(&bin, name) else {
                continue;
            };
            // rsync preserves the local mtime, so age by inode change time.
            if now - file.metadata()?.ctime() as f64 >= 3600. && take(&file)? {
                bin.remove(name, false)?;
            }
        }
        Ok(())
    }
    fn reservations(&self) -> Result<u128> {
        let mut total = 0u128;
        for name in self.base.names()? {
            let Some(k) = name.to_str().filter(|s| valid_key(s)) else {
                continue;
            };
            let m = self.base.dir(k, false)?;
            let g = m.dir("generations", false)?;
            for n in g.names()? {
                let Some(n) = n.to_str().filter(|n| hex(n)) else {
                    continue;
                };
                total += Owner::read(&g.dir(n, false)?, k, n)?.bytes as u128;
            }
        }
        Ok(total)
    }
    pub fn check(
        &self,
        p: &Profile,
        additional: u64,
        project: bool,
        tracking: Option<(&mut Owner, &Dir)>,
        ev: &mut Events,
    ) -> Result<()> {
        if p.max_base_gb == 0. && p.min_free_gb == 0. {
            return ev.check();
        }
        let reserved = if project {
            self.reservations()
                .map_err(|e| temp(format!("reservation accounting failed: {}", e.1)))?
                + additional as u128
        } else {
            0
        };
        if p.min_free_gb > 0. {
            let free =
                disk::free(&self.path).map_err(|e| temp(format!("capacity probe failed: {e}")))?;
            if !project {
                warn(format!(
                    "remote free {:.2} GB, floor {} GB",
                    free as f64 / GB,
                    p.min_free_gb
                ))
            }
            if (free as f64) < p.min_free_gb * GB + reserved as f64 {
                return Err(temp(format!(
                    "insufficient remote capacity: {:.2} GB free, {:.2} GB reserved, floor {} GB. Clean up storage.",
                    free as f64 / GB,
                    reserved as f64 / GB,
                    p.min_free_gb
                )));
            }
        }
        if p.max_base_gb > 0. {
            let mut env: Env = env::vars_os().collect();
            env.insert("LC_ALL".into(), "C".into());
            let args = [
                "du".into(),
                "-skx".into(),
                self.path.clone().into_os_string(),
            ];
            let out = Task::new(&args, &env, Kind::Helper)
                .start(ev, tracking)
                .map_err(|e| if e.0 >= 128 { e } else { temp(e.1) })?;
            let used = std::str::from_utf8(&out.out)
                .ok()
                .and_then(|s| {
                    s.split_whitespace()
                        .next()?
                        .parse::<u128>()
                        .ok()?
                        .checked_mul(1024)
                })
                .filter(|_| out.code == 0)
                .ok_or_else(|| temp("remote usage measurement failed"))?;
            if !project {
                warn(format!(
                    "remote usage {:.2} GB of {} GB",
                    used as f64 / GB,
                    p.max_base_gb
                ))
            }
            if used.saturating_add(reserved) as f64 > p.max_base_gb * GB {
                return Err(temp(format!(
                    "quota exceeded: {:.2} GB used, {:.2} GB reserved, budget {} GB. Remove unused files.",
                    used as f64 / GB,
                    reserved as f64 / GB,
                    p.max_base_gb
                )));
            }
        }
        Ok(())
    }
    fn removable(&self, o: &Owner) -> bool {
        if !o.groups_gone() {
            return false;
        }
        match o.phase {
            Phase::Reserved | Phase::Ready => o.expired(),
            Phase::Terminal => true,
            _ => {
                if !o.holder.gone() {
                    return false;
                }
                // Old receiving records without an identity are ambiguous.
                // New transfers explicitly distinguish both sides of exec.
                if o.phase == Phase::Receiving && o.receiver.is_none() {
                    return false;
                }
                if let Some(ticket) = &o.ticket {
                    match self.base.dir(".queue", false).and_then(|d| d.read(ticket)) {
                        Ok(f) => matches!(f.try_lock(), Ok(())),
                        Err(e) => e.kind() == io::ErrorKind::NotFound,
                    }
                } else {
                    o.phase != Phase::Running
                }
            }
        }
    }
    // Only an interrupted publisher can leave an unpublished directory while
    // both locks are held. It may contain our lease, owner and one atomic
    // write, never a payload. Refuse foreign, busy or ambiguous entries.
    fn unfinished(&self, name: &str, nonce: &str, d: &Dir) -> Result<()> {
        let mut lease = None;
        for file in d.names()? {
            let Some(file) = file.to_str() else {
                return Ok(());
            };
            let Ok(f) = d.read(file) else { return Ok(()) };
            match file {
                "lease" if take(&f)? => lease = Some(f),
                "owner.json" => {
                    let Ok(o) = Owner::read(d, &self.key, nonce) else {
                        return Ok(());
                    };
                    if o.phase != Phase::Reserved
                        || !o.groups_gone()
                        || self.identity(&o.plan, false).is_err()
                    {
                        return Ok(());
                    }
                }
                _ if file
                    .strip_prefix('.')
                    .and_then(|s| s.strip_suffix(".tmp"))
                    .is_some_and(hex) => {}
                _ => return Ok(()),
            }
        }
        if fs::same(&self.gens.dir(name, false)?.0.metadata()?, &d.0.metadata()?) {
            clear(d, true)?;
            self.gens.remove(name, true)?;
        }
        drop(lease);
        Ok(())
    }
    pub fn sweep(&self) -> Result<()> {
        for name in self.gens.names()? {
            let Some(n) = name.to_str() else { continue };
            let pending = n.strip_prefix(".reserve-");
            let trash = n.strip_prefix(".trash-");
            let nonce = pending.or(trash).unwrap_or(n);
            if !hex(nonce) {
                continue;
            }
            let Ok(d) = self.gens.dir(n, false) else {
                continue;
            };
            if d.secure(0o077).is_err() || d.0.metadata()?.dev() != self.gens.0.metadata()?.dev() {
                continue;
            }
            if pending.is_some() {
                self.unfinished(n, nonce, &d)?;
                continue;
            }
            // Cleanup removes owner.json and then lease last. Nothing else
            // may be removed from a trash directory missing its owner.
            if trash.is_some() && d.names()?.iter().all(|v| v == "lease") {
                self.unfinished(n, nonce, &d)?;
                continue;
            }
            let Ok(l) = d.read("lease") else { continue };
            if !take(&l)? {
                continue;
            }
            let Ok(o) = Owner::read(&d, &self.key, nonce) else {
                continue;
            };
            if !self.removable(&o) || self.identity(&o.plan, false).is_err() {
                continue;
            }
            self.discard(n, &d)?
        }
        Ok(())
    }
    pub fn discard(&self, n: &str, d: &Dir) -> Result<()> {
        let trash = if n.starts_with(".trash-") {
            n.into()
        } else {
            let dest = format!(".trash-{n}");
            if !fs::same(&self.gens.dir(n, false)?.0.metadata()?, &d.0.metadata()?) {
                return Err(temp("generation changed before cleanup"));
            }
            self.gens.rename_exclusive(n, &dest)?;
            dest
        };
        // A pinned bootstrap name is private to this nonce. The shared
        // status hard link may already refer to a later upload.
        if let Ok(bin) = self.base.dir(".bin", false) {
            let nonce = n.strip_prefix(".trash-").unwrap_or(n);
            for prefix in ["pin-", ".tmp-", "link-"] {
                if let Err(e) = bin.remove(format!("{prefix}{nonce}"), false)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    return Err(e.into());
                }
            }
        }
        clear(d, true)?;
        self.gens.remove(trash, true)?;
        self.gens.sync()?;
        Ok(())
    }
}
fn clear(d: &Dir, top: bool) -> Result<()> {
    // rsync preserves read-only modes. Change only the pinned, owned
    // directory after the caller's same-device check, never a path or link.
    let m = d.0.metadata()?;
    fs::owned(&m)?;
    if m.mode() & 0o700 != 0o700 {
        d.0.set_permissions(Permissions::from_mode(0o700))?;
    }
    let mut names = d.names()?;
    if top {
        names.sort_by_key(|x| match x.to_str() {
            Some("lease") => 2,
            Some("owner.json") => 1,
            _ => 0,
        })
    }
    for n in names {
        match d.dir(&n, false) {
            Ok(child) => {
                if child.0.metadata()?.dev() != d.0.metadata()?.dev() {
                    return Err(temp("refusing cleanup across mount"));
                }
                clear(&child, false)?;
                d.remove(n, true)?
            }
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) => {
                d.remove(n, false)?
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
pub fn take(f: &File) -> Result<bool> {
    match f.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}
// The client knows the claim token only after a successful reservation.
// Acquire in normal order without blocking cleanup behind an active owner.
pub fn abandon(base: &str, key: &str, nonce: &str, claim: &str) -> Result<()> {
    if !hex(claim) || !hex(nonce) {
        return Err(usage("invalid upload token"));
    }
    let s = Store::open(base, key, false)?;
    let m = s.mirror.lockfile(".lock")?;
    let b = s.base.lockfile(".capacity.lock")?;
    if !take(&m)? || !take(&b)? {
        return Err(temp("busy mirror"));
    }
    let g = s.generation(nonce)?;
    let l = g.read("lease")?;
    if !take(&l)? {
        return Err(temp("busy upload"));
    }
    let o = Owner::read(&g, key, nonce)?;
    s.identity(&o.plan, false)?;
    if !matches!(o.phase, Phase::Reserved | Phase::Ready)
        || o.plan.policy.remote_base != base
        || o.claim.as_deref() != Some(claim)
        || o.ticket.is_some()
        || !o.groups_gone()
    {
        return Err(temp("invalid or consumed claim"));
    }
    s.discard(nonce, &g)
}

// The status executable and a pin may legitimately be hard links.
fn bootstrap_file(bin: &Dir, name: &str) -> Result<File> {
    let f = fs::openat(bin.as_raw_fd(), &fs::cstr(name.as_ref())?, libc::O_RDONLY)?;
    let m = f.metadata()?;
    fs::owned(&m)?;
    if !m.is_file() || m.dev() != bin.0.metadata()?.dev() {
        return Err(temp("invalid bootstrap file"));
    }
    Ok(f)
}
// Each entry can lose up to unit-1 bytes to independent block rounding.
// Retain two additional destination blocks per entry for metadata. Work
// in checked arithmetic so oversized projections fail before publication.
pub(super) fn reservation_bytes(bytes: u64, entries: u64, unit: u64) -> Result<u64> {
    if entries == 0 {
        return Err(temp("upload estimate lacks entry count"));
    }
    let unit = unit.max(4096);
    let count = entries
        .checked_mul(3)
        .and_then(|n| bytes.div_ceil(unit).checked_add(n));
    count
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(|| temp("upload reservation overflow"))
}

fn allocation_unit(d: &Dir) -> Result<u64> {
    let mut stat = std::mem::MaybeUninit::zeroed();
    // Query the pinned destination directory, on the generation filesystem.
    fs::cv(unsafe { libc::fstatvfs(d.as_raw_fd(), stat.as_mut_ptr()) })
        .map_err(|e| temp(format!("destination allocation probe failed: {e}")))?;
    let stat = unsafe { stat.assume_init() };
    Ok(stat.f_bsize.max(stat.f_frsize).max(4096))
}

pub fn reserve(p: Plan, ev: &mut Events) -> Result<Tokens> {
    let s = Store::open(&p.policy.remote_base, &p.key, true)?;
    // A reservation can wait on the worktree lock for longer than the
    // expiry window. Protect this pre-publication pin from other mirrors.
    let _pin = if p.policy.remote_bin == "auto" {
        let bin = s.base.dir(".bin", false)?;
        bin.secure(0o077)?;
        let f = bootstrap_file(&bin, &format!("pin-{}", p.nonce))?;
        if !take(&f)? {
            return Err(temp("busy bootstrap pin"));
        }
        Some(f)
    } else {
        None
    };
    let bytes = reservation_bytes(p.estimate, p.entries, allocation_unit(&s.gens)?)?;
    let mut retry = true;
    let _locks = loop {
        let locks = s.locks(ev)?;
        s.identity(&p, true)?;
        s.sweep()?;
        if let Err(e) = s.sweep_bootstraps(logs::now()) {
            warn(format!("bootstrap cleanup deferred: {}", e.1));
        }
        match s.check(&p.policy, bytes, true, None, ev) {
            Ok(()) => break locks,
            Err(e) if e.0 == 75 && retry => {
                drop(locks);
                retry = false;
                for n in s.base.names()? {
                    if let Some(k) = n.to_str().filter(|k| valid_key(k) && *k != p.key)
                        && let Ok(other) = Store::open(&p.policy.remote_base, k, false)
                    {
                        let m = other.mirror.lockfile(".lock")?;
                        let b = s.base.lockfile(".capacity.lock")?;
                        if take(&m)? && take(&b)? {
                            other.sweep()?
                        }
                    }
                }
            }
            Err(e) => return Err(e),
        }
    };
    ev.check()?;
    let nonce = p.nonce.clone();
    let stage = format!(".reserve-{nonce}");
    s.gens.mkdir(&stage)?;
    let g = s.gens.dir(&stage, false)?;
    let publish = (|| {
        let lease = g.new_file("lease")?;
        lease.sync_all()?;
        let m = g.0.metadata()?;
        let tokens = Tokens {
            receipt: fs::random()?,
            claim: fs::random()?,
        };
        let mut o = Owner {
            uid: fs::uid(),
            dev: m.dev(),
            ino: m.ino(),
            bytes,
            plan: p,
            phase: Phase::Reserved,
            time: 0.,
            holder: Process::this(),
            receiver: None,
            job: None,
            helpers: vec![],
            ticket: None,
            receipt: Some(tokens.receipt.clone()),
            claim: Some(tokens.claim.clone()),
        };
        o.save(&g, Phase::Reserved)?;
        ev.check()?;
        s.gens.rename_exclusive(&stage, &nonce)?;
        Ok(tokens)
    })();
    if publish.is_err() {
        // A post-rename sync failure may already have published a complete
        // reservation. Never remove the final name on this path.
        let _ = s.unfinished(&stage, &nonce, &g);
    }
    publish
}
fn receiver_args(a: &[&str]) -> bool {
    let ["--server", flags, options @ .., ".", "partial"] = a else {
        return false;
    };
    let Some((opts, features)) = flags.strip_prefix('-').and_then(|s| s.split_once("e.")) else {
        return false;
    };
    opts.bytes().all(|b| b"logtprcR".contains(&b))
        && b"rcR".iter().all(|c| opts.as_bytes().contains(c))
        && features.bytes().all(|b| b"iLsfxCIvuTt".contains(&b))
        && options == ["--safe-links"]
}
pub fn receive(
    base: &str,
    key: &str,
    nonce: &str,
    token: &str,
    a: &[&str],
    ev: &mut Events,
) -> Result<u8> {
    if !hex(token) || !receiver_args(a) {
        return Err(usage("invalid rsync receiver arguments"));
    }
    ev.protocol_input = true;
    let s = Store::open(base, key, false)?;
    let _locks = s.locks(ev)?;
    let g = s.generation(nonce)?;
    let l = g.read("lease")?;
    if !take(&l)? {
        return Err(temp("busy upload"));
    }
    let mut o = Owner::read(&g, key, nonce)?;
    s.identity(&o.plan, false)?;
    if o.phase != Phase::Reserved
        || o.expired()
        || o.receipt.as_deref() != Some(token)
        || o.plan.policy.remote_base != base
    {
        return Err(temp("invalid or expired receipt"));
    }
    o.receipt = None;
    o.save(&g, Phase::PreReceiver)?;
    let policy = o.plan.policy.clone();
    let result = (|| {
        s.check(&policy, 0, true, Some((&mut o, &g)), ev)?;
        g.mkdir("partial")?;
        enter(&g)?;
        let mut args = vec![OsString::from("rsync")];
        args.extend(strings(a));
        let pid = supervise::spawn_at(
            ev,
            &args,
            &transport_env(),
            [-1; 3],
            &[],
            None,
            Some(|pid| {
                o.receiver = Some(Process::new(pid));
                o.save(&g, Phase::Receiving)
            }),
        )?;
        ev.protocol_input = false;
        let code = supervise::monitor(ev, pid, supervise::Mode::Group, supervise::idle)?;

        ev.check()?;
        if code != 0 {
            return Err(temp("rsync verification failed"));
        }
        if !o.groups_gone() {
            return Err(temp("upload process group still active"));
        }
        o.bytes = 0;
        o.receiver = None;
        o.save(&g, Phase::Verified)?;
        s.check(&policy, 0, true, Some((&mut o, &g)), ev)?;
        if !o.groups_gone() {
            return Err(temp("verification process group still active"));
        }
        g.rename("partial", "input")?;
        o.save(&g, Phase::Ready)?;
        Ok(0)
    })();
    if result.is_err() && o.groups_gone() {
        let _ = s.discard(nonce, &g);
    }
    result
}

#[test]
fn orphaned_bootstraps_expire_without_unpinning_other_generations() {
    let path = env::temp_dir().join(format!("bootstrap-{}", fs::random().unwrap()));
    std::fs::create_dir(&path).unwrap();
    let base = Dir::open(&path, false).unwrap();
    let bin = base.dir(".bin", true).unwrap();
    let key = key("box", "/work");
    let mirror = base.dir(&key, true).unwrap();
    let gens = mirror.dir("generations", true).unwrap();
    let s = Store {
        path: path.clone(),
        base,
        mirror,
        gens,
        key,
    };
    let stale = fs::random().unwrap();
    for prefix in [".tmp-", "link-", "pin-"] {
        bin.new_file(format!("{prefix}{stale}")).unwrap();
    }
    let busy = format!("pin-{}", fs::random().unwrap());
    let held = bin.new_file(&busy).unwrap();
    assert!(take(&held).unwrap());
    let active = fs::random().unwrap();
    let other = s.base.dir(super::key("box", "/other"), true).unwrap();
    other
        .dir("generations", true)
        .unwrap()
        .mkdir(&active)
        .unwrap();
    let protected = format!("pin-{active}");
    bin.new_file(&protected).unwrap();
    bin.new_file("buildq").unwrap();
    s.sweep_bootstraps(logs::now()).unwrap();
    assert_eq!(bin.names().unwrap().len(), 6);
    s.sweep_bootstraps(logs::now() + 3601.).unwrap();
    assert_eq!(bin.names().unwrap().len(), 3);
    for name in ["buildq", &busy, &protected] {
        bin.read(name).unwrap();
    }
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn destination_blocks_cover_individually_rounded_files() {
    let unit = 65536u64;
    let files = [
        0,
        1,
        4095,
        4096,
        4097,
        unit - 1,
        unit,
        unit + 1,
        3 * unit + 1,
    ];
    for sizes in [&files[..], &[1u64; 1024][..]] {
        let entries = sizes.len() as u64;
        let actual = sizes.iter().map(|n| n.div_ceil(unit) * unit).sum::<u64>();
        let reserved = reservation_bytes(sizes.iter().sum(), entries, unit).unwrap();
        assert!(reserved >= actual + 2 * unit * entries);
        assert_eq!(reserved % unit, 0);
    }
    assert!(reservation_bytes(1, 0, unit).is_err());
    assert!(reservation_bytes(u64::MAX, 1, unit).is_err());
    assert!(reservation_bytes(1, u64::MAX, unit).is_err());
}
