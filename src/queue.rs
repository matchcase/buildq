use crate::{
    cli,
    config::{Settings, var},
    error::*,
    fs::{self, Dir},
    logs::{self, Word, now},
    supervise::{self, Events, alive, process_start},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs::{File, Metadata, TryLockError},
    io::{self, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, MetadataExt},
    },
    path::{Path, PathBuf},
};

const LOCK: &str = "queue.lock";
const MAX: u128 = 99_999_999_999_999_999_999;
pub struct LanePaths {
    pub path: PathBuf,
    pub lane: String,
    pub dir: Dir,
    lock: File,
}
struct QueueGuard<'a>(&'a LanePaths);
impl Drop for QueueGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.lock.unlock();
    }
}
impl LanePaths {
    fn open(path: PathBuf, lane: &str, writing: bool, private: bool) -> io::Result<Self> {
        let dir = Dir::open(&path, writing)?;
        dir.secure(if private { 0o077 } else { 0o022 })?;
        let lock = if writing {
            dir.lockfile(LOCK)?
        } else {
            dir.read(LOCK)?
        };
        Ok(Self {
            path,
            lane: lane.into(),
            dir,
            lock,
        })
    }
    pub fn writable(s: &Settings, lane: &str) -> Result<Self> {
        let path = s.path(lane);
        let e = match Self::open(path.clone(), lane, true, false) {
            Ok(q) => return Ok(q),
            Err(e) => e,
        };
        if s.remote {
            return Err(temp(format!("{}: {e}", path.display())));
        }
        let name = path.file_name().unwrap();
        let runtime = var("XDG_RUNTIME_DIR").map(|p| s.cwd.join(p));
        let tmp = s
            .cwd
            .join(var("TMPDIR").unwrap_or_else(|| "/tmp".into()))
            .join(format!("buildq-{}", fs::uid()));
        let mut tried = HashSet::from([path.clone()]);
        for (root, mask) in runtime
            .into_iter()
            .map(|p| (p, 0o077))
            .chain([(tmp, 0o022)])
        {
            let p = root.join(name);
            if !tried.insert(p.clone()) {
                continue;
            }
            if Dir::open(&root, true).and_then(|d| d.secure(mask)).is_err() {
                continue;
            }
            if let Ok(q) = Self::open(p, lane, true, true) {
                warn(format!(
                    "{} is not writable here ({e}), using {}. This queue is isolated. Set BUILDQ_STATE to choose explicitly.",
                    path.display(),
                    q.path.display()
                ));
                return Ok(q);
            }
        }
        Err(Error::from(e).context(path.display()))
    }
    pub fn inherited(path: PathBuf, lane: String, dir: Dir) -> Result<Self> {
        let lock = dir.read(LOCK)?;
        Ok(Self {
            path,
            lane,
            dir,
            lock,
        })
    }
    fn guard(&self, ev: &mut Events) -> Result<QueueGuard<'_>> {
        if let Err(e) = ev.lock(&self.lock) {
            let _ = self.lock.unlock();
            return Err(e);
        }
        Ok(QueueGuard(self))
    }
}
#[derive(Deserialize, Default)]
struct Record {
    command: Option<Word>,
    argv: Option<Vec<Word>>,
    directory: Option<Word>,
    pid: Option<i32>,
    pid_start: Option<u64>,
    queued: Option<f64>,
    started: Option<f64>,
    #[serde(default, rename = "name")]
    label: Option<String>,
    #[serde(default)]
    max_seconds: Option<u64>,
    #[serde(default)]
    exclusive: bool,
    #[serde(default)]
    no_pause: bool,
    #[serde(default)]
    sandbox: Option<bool>,
    #[serde(default)]
    no_net: bool,
    #[serde(default)]
    sandbox_rw: Vec<String>,
    #[serde(default)]
    cancel_v1: bool,
}
#[derive(Serialize, Deserialize, Clone)]
struct GateState {
    reason: String,
    since: f64,
}
struct Job {
    name: OsString,
    id: Option<u128>,
    m: Metadata,
    r: Record,
    running: bool,
    gate: Option<GateState>,
    error: Option<String>,
}
pub(crate) fn number(n: &OsStr) -> Option<u128> {
    let stem = n.as_bytes().strip_suffix(b".job")?;
    let (p, s) = stem.split_at_checked(20)?;
    if p.iter().all(u8::is_ascii_digit) && s.starts_with(b"-") && s.len() > 1 {
        std::str::from_utf8(p).ok()?.parse().ok().filter(|&x| x > 0)
    } else {
        None
    }
}
fn read(f: &File) -> io::Result<(Record, bool)> {
    let size = f.metadata()?.len();
    if size > 32 << 20 {
        return Err(io::Error::other("ticket exceeds 32 MiB"));
    }
    let mut data = vec![0; size as usize];
    f.read_exact_at(&mut data, 0)?;
    let i = data
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| io::Error::other("missing LF"))?;
    // Serde also accepts positional arrays for structs. Check the token
    // directly so the byte visitor still receives legacy surrogate escapes.
    if data[..i].iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(io::Error::other("ticket must be a JSON object"));
    }
    let r: Record = serde_json::from_slice(&data[..i])?;
    if r.command.is_none() || r.directory.is_none() {
        return Err(io::Error::other("missing command or directory"));
    }
    let marker = &data[i + 1..];
    if !marker.is_empty() && marker != b"running\n" {
        return Err(io::Error::other("invalid running marker"));
    }
    Ok((r, !marker.is_empty()))
}
impl Job {
    fn cmd(&self) -> String {
        let base = match &self.r.argv {
            Some(a) if !a.is_empty() => cli::command(a, 100),
            _ => self
                .r
                .command
                .as_ref()
                .map(|x| {
                    cli::safe(&x.0.to_string_lossy())
                        .chars()
                        .take(100)
                        .collect()
                })
                .unwrap_or_default(),
        };
        match &self.r.label {
            Some(l) => format!("[{}] {base}", cli::safe(l)),
            None => base,
        }
    }
    fn directory(&self) -> String {
        self.r
            .directory
            .as_ref()
            .map(|x| cli::safe(&x.0.to_string_lossy()))
            .unwrap_or_default()
    }
    fn id(&self) -> String {
        self.id
            .map(|n| n.to_string())
            .unwrap_or_else(|| self.name.to_string_lossy().trim_end_matches(".job").into())
    }
    fn is_paused(&self) -> bool {
        self.gate
            .as_ref()
            .is_some_and(|g| g.reason.starts_with("paused:"))
    }
    fn is_prestart_gated(&self) -> bool {
        self.gate
            .as_ref()
            .is_some_and(|g| !g.reason.starts_with("paused:"))
    }
    fn state(&self) -> &'static str {
        if self.is_paused() {
            "paused"
        } else if self.is_prestart_gated() {
            "gated"
        } else if self.running {
            "running"
        } else {
            "waiting"
        }
    }
    fn view(&self, t: f64) -> Value {
        let started = self.r.started.or_else(|| {
            (self.running && !self.is_prestart_gated())
                .then(|| self.m.mtime() as f64 + self.m.mtime_nsec() as f64 * 1e-9)
        });
        let since = if let Some(g) = &self.gate {
            g.since
        } else if self.running {
            started.unwrap_or(self.m.ctime() as f64 + self.m.ctime_nsec() as f64 * 1e-9)
        } else {
            self.r
                .queued
                .unwrap_or(self.m.ctime() as f64 + self.m.ctime_nsec() as f64 * 1e-9)
        };
        let mut v = json!({"id":self.id,"pid":self.r.pid,"submitter_alive":self.r.pid.and_then(|p|alive(p,self.r.pid_start)),"command":null,"argv":null,"directory":null,"queued":self.r.queued,"started":started,"state":self.state(),"age_seconds":(t-since).max(0.0) as u64,"ordering_error":self.error});
        logs::public(&mut v, "ticket", &self.name);
        if let Some(a) = &self.r.argv {
            logs::arguments(&mut v, "argv", a)
        }
        if let Some(w) = &self.r.command {
            logs::public(&mut v, "command", &w.0)
        }
        if let Some(w) = &self.r.directory {
            logs::public(&mut v, "directory", &w.0)
        }
        if let Some(l) = &self.r.label {
            v["name"] = json!(l)
        }
        if let Some(m) = self.r.max_seconds {
            v["max_seconds"] = json!(m)
        }
        if self.r.exclusive {
            v["exclusive"] = json!(true)
        }
        if self.r.no_pause {
            v["no_pause"] = json!(true)
        }
        if let Some(sb) = self.r.sandbox {
            v["sandbox"] = json!(sb)
        }
        if self.r.no_net {
            v["no_net"] = json!(true)
        }
        if !self.r.sandbox_rw.is_empty() {
            v["sandbox_rw"] = json!(&self.r.sandbox_rw)
        }
        if let Some(g) = &self.gate {
            v["gate"] = json!(g.reason);
            v["gated_since"] = json!(g.since);
        }
        v
    }
}
fn live(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}
impl QueueGuard<'_> {
    fn scan(&self, mutate: bool) -> Result<Vec<Job>> {
        let d = &self.0.dir;
        let names = d.names()?;
        let mut jobs: Vec<Job> = vec![];
        let mut ids = HashMap::new();
        for name in names.iter().filter(|n| n.as_bytes().ends_with(b".job")) {
            let problem = |e| fail(format!("{} lane {name:?}: {e}", self.0.lane));
            let f = d.read(name).map_err(problem)?;
            let m = f.metadata()?;
            if !live(&f).map_err(problem)? {
                if mutate && fs::same(&m, &d.read(name)?.metadata()?) {
                    d.remove(name, false)?
                }
                continue;
            }
            let id = number(name);
            let mut error = None;
            match id {
                None => error = Some("noncanonical sequence or suffix".into()),
                Some(n) => {
                    if let Some(i) = ids.insert(n, jobs.len()) {
                        error = Some("duplicate sequence".into());
                        jobs[i].error = error.clone()
                    }
                }
            }
            let (r, running) = read(&f).unwrap_or_else(|e| {
                error = Some(format!("bad ticket: {e}"));
                (Record::default(), false)
            });
            if running && !jobs.is_empty() {
                error = Some("running non-head ticket".into())
            }
            let gate = if running {
                name.to_str()
                    .and_then(|s| s.strip_suffix(".job"))
                    .and_then(|stem| d.read(format!("{stem}.gate")).ok())
                    .and_then(|gf| serde_json::from_reader::<_, GateState>(gf).ok())
            } else {
                None
            };
            jobs.push(Job {
                name: name.clone(),
                id,
                m,
                r,
                running,
                gate,
                error,
            })
        }
        if mutate {
            for j in &jobs {
                if let Some(reason) = &j.error {
                    return Err(fail(format!(
                        "{} lane unsafe for admission: {:?}: {reason}",
                        self.0.lane, j.name
                    )));
                }
            }
            for n in names.iter().filter_map(|x| x.to_str()) {
                if let Some(stem) = n
                    .strip_suffix(".owner")
                    .or_else(|| n.strip_suffix(".cancel"))
                    .or_else(|| n.strip_suffix(".gate"))
                    && number(OsStr::new(&format!("{stem}.job"))).is_some()
                    && d.read(format!("{stem}.job"))
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    && d.read(n).is_ok()
                {
                    d.remove(n, false)?
                }
            }
        }
        Ok(jobs)
    }
}
#[derive(Serialize, Deserialize)]
struct Owner {
    pid: i32,
    start: Option<u64>,
    ticket: String,
    dev: u64,
    ino: u64,
}
pub struct Ticket {
    pub name: String,
    pub file: File,
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    pub queued: f64,
    pub started: Option<f64>,
    pub ahead: usize,
    pub label: Option<String>,
    pub max_seconds: Option<u64>,
    pub exclusive: bool,
    pub no_pause: bool,
    pub sandbox: Option<bool>,
    pub no_net: bool,
    pub sandbox_rw: Vec<String>,
}
impl Ticket {
    pub fn recover(file: File, name: String, ahead: usize) -> Result<Self> {
        let (r, running) = read(&file)?;
        if running || !r.cancel_v1 || number(name.as_ref()).is_none() {
            return Err(fail("invalid ticket handoff"));
        }
        Ok(Self {
            name,
            file,
            argv: r
                .argv
                .filter(|a| a.first().is_some_and(|w| !w.0.is_empty()))
                .ok_or_else(|| fail("missing command"))?
                .into_iter()
                .map(|w| w.0)
                .collect(),
            cwd: r.directory.unwrap().0.into(),
            queued: r.queued.ok_or_else(|| fail("missing time"))?,
            started: None,
            ahead,
            label: r.label,
            max_seconds: r.max_seconds,
            exclusive: r.exclusive,
            no_pause: r.no_pause,
            sandbox: r.sandbox,
            no_net: r.no_net,
            sandbox_rw: r.sandbox_rw,
        })
    }
    pub fn stem(&self) -> &str {
        self.name.strip_suffix(".job").unwrap()
    }
    pub fn watch(&self, q: &LanePaths, ev: &mut Events) -> Result<()> {
        ev.marker = Some((Dir(q.dir.0.try_clone()?), format!("{}.cancel", self.stem())));
        ev.check()
    }
    fn verify(&self, jobs: &[Job]) -> Result<bool> {
        let i = jobs
            .iter()
            .position(|j| j.name == self.name.as_str())
            .ok_or_else(|| fail("ticket disappeared"))?;
        if jobs[i].running || !fs::same(&jobs[i].m, &self.file.metadata()?) {
            return Err(fail("ticket changed before promotion"));
        }
        Ok(i == 0)
    }
    pub fn wait(&self, q: &LanePaths, ev: &mut Events) -> Result<()> {
        self.watch(q, ev)?;
        loop {
            let jobs = q.guard(ev)?.scan(true)?;
            if self.verify(&jobs)? {
                return Ok(());
            }
            ev.sleep(250)?
        }
    }
    pub fn promote(&mut self, q: &LanePaths, ev: &mut Events) -> Result<()> {
        self.watch(q, ev)?;
        let guard = q.guard(ev)?;
        if !self.verify(&guard.scan(true)?)? {
            return Err(fail("head changed during handoff"));
        }
        ev.check()?;
        let m = self.file.metadata()?;
        let pid = std::process::id() as i32;
        let o = Owner {
            pid,
            start: process_start(pid),
            ticket: self.name.clone(),
            dev: m.dev(),
            ino: m.ino(),
        };
        q.dir
            .atomic(&format!("{}.owner", self.stem()), &serde_json::to_vec(&o)?)?;
        ev.check()?;
        self.file.write_all_at(b"running\n", m.len())?;
        self.file.flush()?;
        Ok(())
    }
    pub fn mark_started(&mut self) {
        self.started = Some(now());
        let _ = self.file.set_modified(std::time::SystemTime::now());
    }
    pub fn set_gate(&self, q: &LanePaths, reason: &str, since: f64) {
        let g = GateState {
            reason: reason.into(),
            since,
        };
        if let Ok(bytes) = serde_json::to_vec(&g) {
            let _ = q.dir.atomic(&format!("{}.gate", self.stem()), &bytes);
        }
    }
    pub fn clear_gate(&self, q: &LanePaths) {
        let _ = q.dir.remove(format!("{}.gate", self.stem()), false);
    }
    pub fn finish(&self, q: &LanePaths, ev: &Events, code: u8, outcome: &str) {
        self.finish_with(q, ev, code, outcome, logs::RuntimeStats::default())
    }
    pub fn finish_with(
        &self,
        q: &LanePaths,
        ev: &Events,
        code: u8,
        outcome: &str,
        stats: logs::RuntimeStats,
    ) {
        if let Err(e) = (logs::Completion {
            id: number(self.name.as_ref()).unwrap(),
            command: &self.argv,
            directory: self.cwd.as_os_str(),
            queued: self.queued,
            started: self.started,
            exit: code,
            outcome,
            name: self.label.as_deref(),
            stats,
            truncated: ev.truncated,
        })
        .write(&q.dir, self.stem())
        {
            warn(format!("cannot persist end record: {e}"))
        }
    }
    pub fn abort(&self, q: &LanePaths, ev: &Events, e: Error) -> u8 {
        let (code, kind) = if let Some(s) = ev.signal {
            warn(format!(
                "cancelled by signal {s} after waiting {}, the command never ran: {}",
                logs::age(now() - self.queued),
                cli::command(&self.argv, 120)
            ));
            (128 + s as u8, "cancelled-waiting")
        } else {
            warn(e.1);
            (1, "aborted")
        };
        self.finish(q, ev, code, kind);
        code
    }
}
pub fn enqueue(
    q: &LanePaths,
    ev: &mut Events,
    argv: Vec<OsString>,
    cwd: PathBuf,
    remote: bool,
    opts: &cli::RunOpts,
    bind: impl FnOnce(&str) -> Result<()>,
) -> Result<Ticket> {
    let guard = q.guard(ev)?;
    let jobs = guard.scan(true)?;
    ev.check()?;
    if !ev.control
        && jobs
            .first()
            .is_some_and(|j| j.running && var("BUILDQ_ACTIVE_JOB").as_ref() == Some(&j.name))
    {
        drop(guard);
        return Err(supervise::direct(&argv));
    }
    let seq = jobs.last().and_then(|j| j.id).unwrap_or(0) + 1;
    if seq > MAX {
        return Err(fail(format!("{} lane sequence exhausted", q.lane)));
    }
    let (name, mut file) = loop {
        let n = format!("{seq:020}-{}.job", fs::random()?);
        match q.dir.new_file(&n) {
            Ok(f) => break (n, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    };
    file.try_lock().map_err(|e| fail(e.to_string()))?;
    let queued = now();
    let pid = std::process::id() as i32;
    let mut extras = String::new();
    if let Some(l) = &opts.name {
        extras.push_str(&format!(",\"name\":{}", serde_json::to_string(l)?));
    }
    if let Some(m) = opts.max_seconds {
        extras.push_str(&format!(",\"max_seconds\":{m}"));
    }
    if opts.exclusive {
        extras.push_str(",\"exclusive\":true");
    }
    if opts.no_pause {
        extras.push_str(",\"no_pause\":true");
    }
    if let Some(sb) = opts.sandbox {
        extras.push_str(&format!(",\"sandbox\":{sb}"));
    }
    if opts.no_net {
        extras.push_str(",\"no_net\":true");
    }
    if !opts.sandbox_rw.is_empty() {
        extras.push_str(&format!(
            ",\"sandbox_rw\":{}",
            serde_json::to_string(&opts.sandbox_rw)?
        ));
    }
    writeln!(
        file,
        "{{\"command\":{},\"argv\":{},\"directory\":{},\"queued\":{queued},\"pid\":{pid},\"pid_start\":{},\"cancel_v1\":true{extras}}}",
        logs::encoded(&argv[0]),
        logs::array(&argv),
        logs::encoded(cwd.as_os_str()),
        json!(process_start(pid))
    )?;
    file.flush()?;
    let t = Ticket {
        name,
        file,
        argv,
        cwd,
        queued,
        started: None,
        ahead: jobs.len(),
        label: opts.name.clone(),
        max_seconds: opts.max_seconds,
        exclusive: opts.exclusive,
        no_pause: opts.no_pause,
        sandbox: opts.sandbox,
        no_net: opts.no_net,
        sandbox_rw: opts.sandbox_rw.clone(),
    };
    let bound = bind(&t.name);
    drop(guard);
    if let Err(e) = bound {
        t.finish(q, ev, 1, "aborted");
        return Err(e);
    }
    if let Some(h) = jobs.first() {
        warn(format!(
            "waiting behind {} job(s): {} in {}",
            jobs.len(),
            h.cmd(),
            h.directory()
        ));
        if q.lane == "main" && !remote {
            warn("for a short job, cancel and use buildq --light -- ...")
        }
    }
    Ok(t)
}

pub fn snapshots(s: &Settings, lane: &str, all: bool, ev: &mut Events) -> Result<Vec<Value>> {
    let mut lanes = vec![lane.to_owned()];
    if all {
        lanes.push("fast".into());
        let mut prefix = s.base.file_name().unwrap().as_bytes().to_owned();
        prefix.push(b'-');
        let parent = s.base.parent().unwrap();
        match std::fs::read_dir(parent) {
            Ok(rd) => {
                let mut more = vec![];
                for e in rd {
                    let e = match e {
                        Ok(e) => e,
                        Err(e) => {
                            warn(e);
                            continue;
                        }
                    };
                    let n = e.file_name();
                    if let Some(l) = n
                        .as_bytes()
                        .strip_prefix(prefix.as_slice())
                        .and_then(|v| std::str::from_utf8(v).ok())
                        && cli::name(l)
                        && !matches!(l, "main" | "fast")
                    {
                        match e.path().join(LOCK).try_exists() {
                            Ok(true) => more.push(l.to_owned()),
                            Err(e) => warn(e),
                            _ => {}
                        }
                    }
                }
                more.sort();
                lanes.extend(more)
            }
            Err(e) => warn(format!("cannot discover lanes: {e}")),
        }
    }
    let mut rows = vec![];
    for l in lanes {
        let p = s.path(&l);
        let mut v = json!({"profile":null,"lane":l,"readable":false,"error":null,"admission_error":null,"running":null,"waiting":null,"jobs":null});
        logs::public(&mut v, "path", p.as_os_str());
        let result = LanePaths::open(p, &l, false, false)
            .map_err(Error::from)
            .and_then(|q| q.guard(ev)?.scan(false));
        match result {
            Err(e) => {
                ev.check()?;
                v["error"] = json!(e.1)
            }
            Ok(jobs) => {
                let t = now();
                let gated = jobs.iter().filter(|j| j.is_prestart_gated()).count();
                let paused = jobs.iter().filter(|j| j.is_paused()).count();
                let running = jobs
                    .iter()
                    .filter(|j| j.running && j.gate.is_none())
                    .count();
                v["readable"] = json!(true);
                v["running"] = json!(running);
                v["gated"] = json!(gated);
                if paused > 0 {
                    v["paused"] = json!(paused);
                }
                v["waiting"] = json!(jobs.len() - running - gated - paused);
                if let Some(j) = jobs.iter().find(|j| j.error.is_some()) {
                    v["admission_error"] =
                        json!(format!("{:?}: {}", j.name, j.error.as_ref().unwrap()))
                }
                v["jobs"] = Value::Array(jobs.iter().map(|j| j.view(t)).collect());
            }
        }
        rows.push(v);
    }
    Ok(rows)
}

fn matches(j: &Job, selector: &OsStr) -> bool {
    if let Some(s) = selector.to_str() {
        if s.bytes().all(|b| b.is_ascii_digit()) && !s.is_empty() {
            return s.parse::<u128>().is_ok_and(|n| {
                j.id == Some(n) || j.r.pid.is_some_and(|p| p > 0 && p as u128 == n)
            });
        }
        if j.r.label.as_deref() == Some(s) {
            return true;
        }
    }
    let path = Path::new(selector);
    let expanded = path
        .strip_prefix("~")
        .ok()
        .and_then(|rest| var("HOME").map(|v| PathBuf::from(v).join(rest)))
        .unwrap_or_else(|| path.to_owned());
    let dir = expanded
        .canonicalize()
        .ok()
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| path.to_owned());
    j.r.directory.as_ref().is_some_and(|v| v.0 == dir)
}
/// Is the fast lane's head waiting only on the cross-lane lock (not on heat/memory),
/// and has it waited at least `promote_after`? Main-lane supervisors yield to such a job before
/// taking the exclusive lock, so a steady main queue cannot starve short fast-lane checks.
pub fn fast_waiting_eligible(
    s: &Settings,
    promote_after: std::time::Duration,
    ev: &mut Events,
) -> Result<bool> {
    let Ok(q) = LanePaths::open(s.path("fast"), "fast", false, false) else {
        return Ok(false);
    };
    let guard = q.guard(ev)?;
    let jobs = guard.scan(false)?;
    let Some(j) = jobs.first() else {
        return Ok(false);
    };
    if j.running && j.gate.is_none() {
        return Ok(false);
    }
    if let Some(g) = &j.gate
        && (g.reason.starts_with("heat") || g.reason.starts_with("memory"))
    {
        return Ok(false);
    }
    let threshold = promote_after.as_secs_f64();
    Ok(j.r.queued.is_some_and(|queued| now() - queued >= threshold))
}

/// Wait for matching jobs in the selected lane and every other local lane (main, fast, named).
/// A named fast-lane job is found even when the caller did not pass --lane fast.
pub fn wait_all(
    s: &Settings,
    selected_lane: &str,
    ev: &mut Events,
    selector: &OsStr,
) -> Result<u8> {
    let mut names = vec![selected_lane.to_owned()];
    for fixed in ["main", "fast"] {
        if !names.iter().any(|n| n == fixed) {
            names.push(fixed.to_owned());
        }
    }
    let mut prefix = s.base.file_name().unwrap().as_bytes().to_owned();
    prefix.push(b'-');
    if let Some(parent) = s.base.parent()
        && let Ok(rd) = std::fs::read_dir(parent)
    {
        let mut more = vec![];
        for e in rd.flatten() {
            let n = e.file_name();
            if let Some(l) = n
                .as_bytes()
                .strip_prefix(prefix.as_slice())
                .and_then(|v| std::str::from_utf8(v).ok())
                && cli::name(l)
                && !matches!(l, "main" | "fast")
                && e.path().join(LOCK).try_exists().is_ok_and(|ok| ok)
            {
                more.push(l.to_owned());
            }
        }
        more.sort();
        names.extend(more);
    }
    let mut lanes = vec![];
    for l in &names {
        let opened = if l == selected_lane {
            // Preserve the old behavior: waiting in an empty selected lane creates its queue.
            LanePaths::writable(s, l)
        } else {
            LanePaths::open(s.path(l), l, false, false).map_err(Error::from)
        };
        if let Ok(q) = opened {
            lanes.push(q);
        }
    }
    let mut last: HashMap<(String, String), bool> = HashMap::new();
    let mut first = true;
    loop {
        let mut set: HashMap<(String, String), bool> = HashMap::new();
        let mut shown = vec![];
        for q in &lanes {
            let jobs = match q.guard(ev).and_then(|g| g.scan(false)) {
                Ok(j) => j,
                Err(_) => continue,
            };
            for j in &jobs {
                let key = (q.lane.clone(), j.name.to_string_lossy().into_owned());
                if (first && matches(j, selector)) || last.contains_key(&key) {
                    set.insert(key, j.running);
                    let lane = if q.lane == "main" {
                        String::new()
                    } else {
                        format!(" [{}]", q.lane)
                    };
                    shown.push(format!(
                        "#{}{lane} {} {} in {}",
                        j.id(),
                        j.state(),
                        j.cmd(),
                        j.directory()
                    ));
                }
            }
        }
        if set.is_empty() {
            if first {
                warn(format!("no matching jobs in lanes: {}", names.join(", ")))
            }
            return Ok(0);
        }
        if set != last {
            for line in shown {
                warn(line)
            }
        }
        last = set;
        first = false;
        ev.sleep(250)?
    }
}

#[allow(dead_code)]
pub fn wait(q: &LanePaths, ev: &mut Events, selector: &OsStr) -> Result<u8> {
    let mut last = HashMap::new();
    let mut first = true;
    loop {
        let jobs = q.guard(ev)?.scan(true)?;
        let mut set = HashMap::new();
        for j in &jobs {
            if (first && matches(j, selector)) || last.contains_key(&j.name) {
                set.insert(j.name.clone(), j.running);
            }
        }
        if set.is_empty() {
            if first {
                warn("no matching jobs")
            }
            return Ok(0);
        }
        if set != last {
            for j in jobs.iter().filter(|j| set.contains_key(&j.name)) {
                warn(format!(
                    "#{} {} {} in {}",
                    j.id(),
                    j.state(),
                    j.cmd(),
                    j.directory()
                ))
            }
        }
        last = set;
        first = false;
        ev.sleep(250)?
    }
}
pub fn cancel(q: &LanePaths, ev: &mut Events, selector: &OsStr) -> Result<u8> {
    let guard = q.guard(ev)?;
    let jobs = guard.scan(true)?;
    let mut messages = vec![];
    let mut delivered = false;
    for j in jobs.iter().filter(|j| matches(j, selector)) {
        messages.push(format!(
            "cancelling #{} pid {} {} in {}",
            j.id(),
            j.r.pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "unknown".into()),
            j.cmd(),
            j.directory()
        ));
        let f = q.dir.read(&j.name)?;
        if !fs::same(&f.metadata()?, &j.m) {
            return Err(fail("ticket replaced"));
        }
        if !live(&f)? {
            delivered = true;
            continue;
        }
        if !j.r.cancel_v1 {
            if legacy(j) {
                delivered = true
            } else {
                messages.push("skipped legacy cancellation: cannot prove process identity".into())
            }
            continue;
        }
        let stem = j.name.as_os_str().as_bytes()[..j.name.len() - 4].to_vec();
        let mut stem = OsStr::from_bytes(&stem).to_owned();
        let known = if j.running {
            let mut n = stem.clone();
            n.push(".owner");
            q.dir
                .read(n)
                .ok()
                .and_then(|f| serde_json::from_reader::<_, Owner>(f).ok())
                .is_some_and(|o| {
                    o.ticket.as_str() == j.name
                        && o.dev == j.m.dev()
                        && o.ino == j.m.ino()
                        && o.start.is_some()
                        && alive(o.pid, o.start) == Some(true)
                })
        } else {
            j.r.pid_start.is_some()
                && j.r
                    .pid
                    .is_some_and(|p| alive(p, j.r.pid_start) == Some(true))
        };
        if !known || j.r.pid.is_none() {
            messages.push("owner identity uncertain, using only the ticket request".into())
        }
        stem.push(".cancel");
        match q.dir.new_file(&stem) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                q.dir.read(stem)?;
            }
            Err(e) => return Err(e.into()),
        }
        delivered = true
    }
    drop(guard);
    if messages.is_empty() {
        warn("no matching jobs")
    }
    for m in messages {
        warn(m)
    }
    Ok(if delivered { 0 } else { 1 })
}
#[cfg(not(target_os = "linux"))]
fn legacy(_: &Job) -> bool {
    false
}
#[cfg(target_os = "linux")]
fn legacy(j: &Job) -> bool {
    use std::os::fd::{AsRawFd, FromRawFd};
    // Without a recorded start identity a legacy PID cannot be proven.
    let (Some(pid), Some(start)) = (j.r.pid, j.r.pid_start) else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    if fd < 0 {
        return io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    let handle = unsafe { File::from_raw_fd(fd) };
    let path = PathBuf::from(format!("/proc/{pid}"));
    let valid = || {
        process_start(pid) == Some(start)
            && path.metadata().is_ok_and(|m| m.uid() == fs::uid())
            && path.join("exe").read_link().is_ok_and(|p| {
                p.file_name()
                    .is_some_and(|n| n.as_bytes().starts_with(b"python"))
            })
            && std::fs::read(path.join("cmdline")).is_ok_and(|s| {
                s.split(|&b| b == 0).nth(1).is_some_and(|p| {
                    Path::new(OsStr::from_bytes(p)).file_name() == Some(OsStr::new("buildq"))
                })
            })
    };
    if j.running || !valid() {
        return false;
    }
    let owns = std::fs::read_dir(path.join("fd")).is_ok_and(|mut rd| {
        rd.any(|e| e.is_ok_and(|f| f.path().metadata().is_ok_and(|m| fs::same(&m, &j.m))))
    });
    if !owns || !valid() {
        return false;
    }
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            handle.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}
