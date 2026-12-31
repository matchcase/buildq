use crate::{
    error::*,
    fs::{self, Dir, cv},
};
use libc::{SIGCHLD, SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::{backend::SignalDelivery, exfiltrator::SignalOnly};
use std::{
    fs::{File, TryLockError},
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};

pub const CANCEL: [i32; 3] = [SIGINT, SIGTERM, SIGHUP];
pub fn process_start(pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()?
            .rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(19)?
            .parse()
            .ok()
    }
    #[cfg(target_os = "macos")]
    unsafe {
        let mut b: libc::proc_bsdinfo = std::mem::zeroed();
        let n = size_of_val(&b) as i32;
        if libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut b).cast(), n) != n {
            return None;
        }
        Some(b.pbi_start_tvsec * 1_000_000 + b.pbi_start_tvusec)
    }
}
pub fn alive(pid: i32, start: Option<u64>) -> Option<bool> {
    if pid <= 0 {
        return None;
    }
    if unsafe { libc::kill(pid, 0) } != 0 {
        return (io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)).then_some(false);
    }
    Some(match start {
        None => true,
        Some(t) => t == process_start(pid)?,
    })
}

pub struct Events {
    signals: SignalDelivery<UnixStream, SignalOnly>,
    pub control: bool,
    pub protocol_input: bool,
    pub marker: Option<(Dir, String)>,
    pub signal: Option<i32>,
    pending: [bool; 3],
    pub truncated: bool,
}
impl Events {
    pub fn new() -> Result<Self> {
        // Restore waitable children before registering SIGCHLD. No children exist yet.
        unsafe {
            libc::signal(SIGCHLD, libc::SIG_DFL);
        }
        let (r, w) = UnixStream::pair()?;
        let signals =
            SignalDelivery::with_pipe(r, w, SignalOnly, [SIGINT, SIGTERM, SIGHUP, SIGCHLD])?;
        let ev = Self {
            signals,
            control: false,
            protocol_input: false,
            marker: None,
            signal: None,
            pending: [false; 3],
            truncated: false,
        };
        mask(false)?;
        Ok(ev)
    }
    pub fn raise(&mut self, sig: i32) {
        if let Some(i) = CANCEL.iter().position(|s| *s == sig) {
            self.pending[i] = true;
            if !CANCEL[..i].iter().any(|s| Some(*s) == self.signal) {
                self.signal = Some(sig)
            }
        }
    }
    pub fn pump(&mut self, ms: i32, extra: &mut [libc::pollfd]) {
        let mut fds = vec![
            pollfd(self.signals.get_read().as_raw_fd(), libc::POLLIN),
            pollfd(
                if self.control || self.protocol_input {
                    0
                } else {
                    -1
                },
                if self.control { libc::POLLIN } else { 0 },
            ),
        ];
        fds.extend_from_slice(extra);
        // poll borrows only these initialized elements, and returns early on EINTR.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, ms) };
        if n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            self.raise(SIGTERM)
        }
        extra.copy_from_slice(&fds[2..]);
        if fds[1].revents != 0 {
            self.control = false;
            self.protocol_input = false;
            self.raise(SIGTERM)
        }
        let signals = self.signals.pending();
        for s in signals {
            self.raise(s)
        }
        if let Some((d, n)) = &self.marker
            && d.read(n).is_ok()
        {
            self.marker = None;
            self.raise(SIGTERM)
        }
    }
    pub fn check(&mut self) -> Result<()> {
        self.pump(0, &mut []);
        if let Some(s) = self.signal {
            return Err(Error(128 + s as u8, format!("cancelled by signal {s}")));
        }
        Ok(())
    }
    pub fn sleep(&mut self, ms: u64) -> Result<()> {
        let until = Instant::now() + Duration::from_millis(ms);
        loop {
            self.check()?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            self.pump((left.as_millis() as i32).clamp(1, 250), &mut [])
        }
    }
    pub fn lock(&mut self, f: &File) -> Result<()> {
        loop {
            self.check()?;
            match f.try_lock() {
                Ok(()) => return self.check(),
                Err(TryLockError::WouldBlock) => self.sleep(50)?,
                Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }
}
pub fn pollfd(fd: i32, events: i16) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}
pub fn mask(block: bool) -> io::Result<()> {
    // Detached images and isolated stream writers inherit this thread's mask.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in CANCEL {
            libc::sigaddset(&mut set, s);
        }
        let rc = libc::pthread_sigmask(
            if block {
                libc::SIG_BLOCK
            } else {
                libc::SIG_UNBLOCK
            },
            &set,
            std::ptr::null_mut(),
        );
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
    }
    Ok(())
}

use crate::{
    cli,
    config::{self, Settings},
    disk::{self, Gate},
    logs,
    queue::{self, LanePaths, Ticket},
    sandbox,
};
use std::{
    collections::{BTreeMap, HashSet},
    env,
    ffi::{CString, OsStr, OsString},
    io::Read,
    os::{fd::FromRawFd, unix::ffi::OsStrExt},
};
pub type Env = BTreeMap<OsString, OsString>;
struct Exec {
    paths: Vec<CString>,
    _args: Vec<CString>,
    _env: Vec<CString>,
    argv: Vec<*const libc::c_char>,
    envp: Vec<*const libc::c_char>,
}
impl Exec {
    fn new(a: &[OsString], env: &Env) -> io::Result<Self> {
        let args: Vec<_> = a.iter().map(|x| fs::cstr(x)).collect::<io::Result<_>>()?;
        let vars: Vec<_> = env
            .iter()
            .map(|(k, v)| {
                let mut key = k.clone();
                key.push("=");
                key.push(v);
                fs::cstr(&key)
            })
            .collect::<io::Result<_>>()?;
        let path = env
            .get(OsStr::new("PATH"))
            .map(|v| v.as_os_str())
            .unwrap_or(OsStr::new("/bin:/usr/bin"));
        let paths = if a[0].as_bytes().contains(&b'/') {
            vec![fs::cstr(&a[0])?]
        } else {
            env::split_paths(path)
                .map(|p| fs::cstr(p.join(&a[0]).as_os_str()))
                .collect::<io::Result<_>>()?
        };
        let ptrs = |v: &[CString]| {
            v.iter()
                .map(|s| s.as_ptr())
                .chain([std::ptr::null()])
                .collect()
        };
        Ok(Self {
            paths,
            argv: ptrs(&args),
            envp: ptrs(&vars),
            _args: args,
            _env: vars,
        })
    }
    fn execute(&self) -> i32 {
        let mut last = libc::ENOENT;
        let mut first = None;
        // All C strings and their trailing NULL pointer arrays are pinned by self.
        for path in &self.paths {
            unsafe {
                libc::execve(
                    path.as_ptr(),
                    self.argv.as_ptr().cast(),
                    self.envp.as_ptr().cast(),
                );
                last = *fs::errno();
                if !matches!(last, libc::ENOENT | libc::ENOTDIR) && first.is_none() {
                    first = Some(last)
                }
            }
        }
        first.unwrap_or(last)
    }
}
fn disposition() -> std::result::Result<(), i32> {
    // The signal mask stays blocked until exec of the supervisor.
    unsafe {
        for s in [SIGINT, SIGTERM, SIGHUP, SIGCHLD, libc::SIGPIPE] {
            if libc::signal(s, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(*fs::errno());
            }
        }
    }
    Ok(())
}
pub fn direct(a: &[OsString]) -> Error {
    let exec = match Exec::new(a, &env::vars_os().collect()) {
        Ok(e) => e,
        Err(e) => return e.into(),
    };
    if let Err(e) = disposition() {
        return io::Error::from_raw_os_error(e).into();
    }
    if let Err(e) = mask(false) {
        return e.into();
    }
    Error::from(io::Error::from_raw_os_error(exec.execute())).context(a[0].to_string_lossy())
}
pub fn pipe() -> io::Result<(File, File)> {
    // Only the event loop forks. Both ends are private until explicitly mapped.
    let mut p = [0; 2];
    cv(unsafe { libc::pipe(p.as_mut_ptr()) })?;
    let f = unsafe { (File::from_raw_fd(p[0]), File::from_raw_fd(p[1])) };
    for fd in p {
        cloexec(fd)?
    }
    Ok(f)
}
fn cloexec(fd: RawFd) -> io::Result<()> {
    cv(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
    Ok(())
}
pub fn nonblock(private_pipe: &File) -> io::Result<()> {
    let fd = private_pipe.as_raw_fd();
    unsafe {
        let flags = cv(libc::fcntl(fd, libc::F_GETFL))?;
        cv(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
    }
    Ok(())
}
pub fn spawn(
    ev: &mut Events,
    a: &[OsString],
    env: &Env,
    stdio: [RawFd; 3],
    handoff: &[RawFd],
) -> Result<i32> {
    spawn_at(
        ev,
        a,
        env,
        stdio,
        handoff,
        None,
        None::<fn(i32) -> Result<()>>,
    )
}
pub fn spawn_at(
    ev: &mut Events,
    a: &[OsString],
    env: &Env,
    stdio: [RawFd; 3],
    handoff: &[RawFd],
    cwd: Option<&std::path::Path>,
    publish: Option<impl FnOnce(i32) -> Result<()>>,
) -> Result<i32> {
    let cwd = cwd.map(|p| fs::cstr(p.as_os_str())).transpose()?;
    let e = Exec::new(a, env)?;
    let (mut r, w) = pipe()?;
    let err = w.as_raw_fd();
    // Receivers, helpers and remote jobs need a durable identity before
    // they can write. A dead parent closes the gate without releasing them.
    let gate = publish.as_ref().map(|_| pipe()).transpose()?;
    let gate_fds = gate.as_ref().map(|(r, w)| (r.as_raw_fd(), w.as_raw_fd()));
    ev.check()?;
    mask(true)?;
    if let Err(e) = ev.check() {
        mask(false)?;
        return Err(e);
    }
    // After fork only async-signal-safe operations touch prepared memory.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        unsafe {
            // Snapshot the first failing syscall immediately. Gate reads,
            // closes and signal restoration may all overwrite errno.
            let setup = (|| -> std::result::Result<(), i32> {
                disposition()?;
                if libc::setsid() == -1 {
                    return Err(*fs::errno());
                }
                if let Some(p) = &cwd
                    && libc::chdir(p.as_ptr()) != 0
                {
                    return Err(*fs::errno());
                }
                for (dest, &src) in stdio.iter().enumerate() {
                    if src >= 0 && libc::dup2(src, dest as i32) < 0 {
                        return Err(*fs::errno());
                    }
                }
                for &fd in handoff {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(*fs::errno());
                    }
                }
                Ok(())
            })();
            if let Some((reader, writer)) = gate_fds {
                libc::close(writer);
                let mut token = 0u8;
                loop {
                    let n = libc::read(reader, (&raw mut token).cast(), 1);
                    if n == 1 {
                        break;
                    }
                    if n == 0 || *fs::errno() != libc::EINTR {
                        libc::_exit(1)
                    }
                }
                libc::close(reader);
            }
            let errno = match setup {
                Err(code) => code,
                Ok(()) if handoff.is_empty() => match mask(false) {
                    Ok(()) => e.execute(),
                    Err(e) => e.raw_os_error().unwrap_or(libc::EIO),
                },
                Ok(()) => e.execute(),
            };
            let bytes = errno.to_ne_bytes();
            while libc::write(err, bytes.as_ptr().cast(), 4) < 0 && *fs::errno() == libc::EINTR {}
            libc::_exit(1)
        }
    }
    let child = cv(pid);
    drop(w);
    mask(false)?;
    let pid = child?;
    if let (Some(f), Some((reader, mut writer))) = (publish, gate) {
        drop(reader);
        let release = f(pid)
            .and_then(|_| ev.check())
            .and_then(|_| Ok(writer.write_all(&[1])?));
        drop(writer);
        if let Err(e) = release {
            let _ = reap(pid);
            return Err(e);
        }
    }
    let mut b = [0; 4];
    match r.read_exact(&mut b) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(pid),
        result => {
            let _ = reap(pid);
            result?;
            Err(
                Error::from(io::Error::from_raw_os_error(i32::from_ne_bytes(b)))
                    .context(a[0].to_string_lossy()),
            )
        }
    }
}
fn reap(pid: i32) -> Result<u8> {
    let mut status = 0;
    loop {
        match cv(unsafe { libc::waitpid(pid, &mut status, 0) }) {
            Ok(_) => {
                return Ok(if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status) as u8
                } else {
                    128 + libc::WTERMSIG(status) as u8
                });
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
}
fn done(pid: i32) -> Result<bool> {
    // WNOWAIT prevents reuse of the leader PID while signals may still be sent.
    unsafe {
        let mut info = std::mem::zeroed();
        match cv(libc::waitid(
            libc::P_PID,
            pid as _,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )) {
            Ok(_) => Ok(info.si_pid() != 0),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}
pub fn send(pid: i32, sig: i32) {
    if pid.unsigned_abs() > 1 && unsafe { libc::kill(pid, sig) } < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ESRCH) {
            warn(format!("signal {sig} to {pid}: {e}"))
        }
    }
}
#[cfg(target_os = "linux")]
fn set_subreaper() {
    // Best-effort adoption of orphaned descendants (including setsid children)
    // so cancellation can signal and reap the entire job tree.
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
}
#[cfg(not(target_os = "linux"))]
fn set_subreaper() {}

#[cfg(target_os = "linux")]
fn scan_tree(root: i32, leader: i32) -> (Vec<i32>, Vec<i32>) {
    let mut children: std::collections::HashMap<i32, Vec<i32>> = std::collections::HashMap::new();
    let mut state: std::collections::HashMap<i32, char> = std::collections::HashMap::new();
    let mut in_group = Vec::new();
    let mut direct_zombies = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
                continue;
            };
            if pid <= 1 || pid == root {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let Some((_, tail)) = stat.rsplit_once(')') else {
                continue;
            };
            let mut parts = tail.split_whitespace();
            let Some(st) = parts.next().and_then(|s| s.chars().next()) else {
                continue;
            };
            let Some(ppid) = parts.next().and_then(|s| s.parse::<i32>().ok()) else {
                continue;
            };
            let pgrp = parts.next().and_then(|s| s.parse::<i32>().ok());
            if ppid == root && pid != leader && matches!(st, 'Z' | 'X') {
                direct_zombies.push(pid);
            }
            if leader > 1 && pid != leader && pgrp == Some(leader) && !matches!(st, 'Z' | 'X') {
                in_group.push(pid);
            }
            children.entry(ppid).or_default().push(pid);
            state.insert(pid, st);
        }
    }
    let mut live = Vec::new();
    let mut stack = vec![root];
    let mut seen = HashSet::from([root]);
    while let Some(p) = stack.pop() {
        if let Some(kids) = children.get(&p) {
            for &k in kids {
                if seen.insert(k) {
                    stack.push(k);
                    if k != leader && !matches!(state.get(&k), Some('Z' | 'X')) {
                        live.push(k);
                    }
                }
            }
        }
    }
    for p in in_group {
        if seen.insert(p) {
            live.push(p);
        }
    }
    (live, direct_zombies)
}
#[cfg(target_os = "linux")]
fn reap_non_leader(zombies: &[i32]) {
    let mut st = 0;
    for &p in zombies {
        unsafe {
            libc::waitpid(p, &mut st, libc::WNOHANG);
        }
    }
}
#[cfg(target_os = "linux")]
fn reap_reparented_zombies(leader: i32) {
    // Reap orphaned grandchildren adopted via PR_SET_CHILD_SUBREAPER promptly
    // without touching our direct child `leader` (which reap() owns).
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_ALL,
                0,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc != 0 {
            break;
        }
        let zpid = unsafe { info.si_pid() };
        if zpid <= 0 || zpid == leader {
            break;
        }
        let mut st = 0;
        if unsafe { libc::waitpid(zpid, &mut st, libc::WNOHANG) } <= 0 {
            break;
        }
    }
}
#[cfg(target_os = "linux")]
fn reap_all_remaining() {
    let mut st = 0;
    while unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) } > 0 {}
}
#[cfg(target_os = "macos")]
fn group_has_others(pgid: i32) -> bool {
    if pgid <= 1 {
        return false;
    }
    let mut buf = [0 as libc::pid_t; 64];
    let n = unsafe {
        libc::proc_listpgrppids(
            pgid,
            buf.as_mut_ptr().cast(),
            (buf.len() * size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    if n < 0 {
        return unsafe { libc::kill(-pgid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
    }
    // Darwin's proc_listpgrppids divides proc_listpids' byte count by sizeof(int)
    // and returns the number of PIDs directly.
    let count = n as usize;
    count >= buf.len() || buf[..count].iter().any(|&p| p > 0 && p != pgid)
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn group_has_others(pgid: i32) -> bool {
    if pgid <= 1 {
        return false;
    }
    if unsafe { libc::kill(-pgid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}
pub enum Mode {
    Relay,
    Group,
    Transport,
}
pub fn monitor(
    ev: &mut Events,
    pid: i32,
    mode: Mode,
    mut service: impl FnMut(&mut Events, i32),
) -> Result<u8> {
    let mut deadline = None;
    loop {
        ev.pump(0, &mut []);
        for (i, sig) in CANCEL.iter().enumerate() {
            if !std::mem::take(&mut ev.pending[i]) {
                continue;
            }
            match mode {
                Mode::Relay => send(pid, *sig),
                Mode::Group => {
                    send(-pid, *sig);
                    deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(5));
                }
                Mode::Transport => {
                    deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
                }
            }
        }
        let exited = done(pid)?;
        #[cfg(target_os = "linux")]
        if !exited {
            reap_reparented_zombies(pid);
        }
        ev.pump(0, &mut []);
        // A steady stream of notifications must neither starve the
        // transport nor defer escalation. Never reset this deadline.
        let now = Instant::now();
        if deadline.is_some_and(|end| now >= end) {
            send(-pid, libc::SIGKILL);
            break;
        }
        let pending = ev.pending.iter().any(|&s| s);
        if exited
            && (!pending || matches!(mode, Mode::Relay))
            && (deadline.is_none() || !matches!(mode, Mode::Group))
        {
            break;
        }
        let ms = if pending {
            0
        } else {
            deadline.map_or(250, |end| (end - now).as_millis().min(250) as i32)
        };
        service(ev, ms);
    }
    let status = reap(pid)?;
    Ok(ev.signal.map_or(status, |s| 128 + s as u8))
}
pub struct GroupOutcome {
    pub code: u8,
    pub outcome: &'static str,
    pub survivors: u32,
    pub peak_temp_c: Option<f64>,
    pub pause_count: u32,
    pub paused_seconds: f64,
    pub disk_delta_mb: Option<f64>,
}
struct RuntimeGuard<'a> {
    cfg: &'a config::LocalConfig,
    no_pause: bool,
    ticket: &'a Ticket,
    queue: &'a LanePaths,
    disk_path: std::path::PathBuf,
    start_disk_free: Option<u128>,
}
fn signal_group_tree(me: i32, pid: i32, sig: i32, signaled: &mut HashSet<i32>) {
    send(-pid, sig);
    #[cfg(target_os = "linux")]
    {
        let (live, zombies) = scan_tree(me, pid);
        reap_non_leader(&zombies);
        for p in live {
            send(p, sig);
            signaled.insert(p);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (me, signaled);
    }
}
fn monitor_group(
    ev: &mut Events,
    pid: i32,
    max_runtime: Option<Duration>,
    guard: Option<RuntimeGuard<'_>>,
) -> Result<GroupOutcome> {
    let me = std::process::id() as i32;
    let mut active_runtime = Duration::ZERO;
    let mut last_tick = Instant::now();
    let mut last_sample: Option<Instant> = None;
    let mut deadline: Option<Instant> = None;
    let mut timed_out = false;
    let mut guard_stop: Option<&'static str> = None;
    let mut paused_since: Option<Instant> = None;
    let mut no_pause_until: Option<Instant> = None;
    let mut pause_count: u32 = 0;
    let mut paused_seconds: f64 = 0.0;
    let mut peak_temp_c: Option<f64> = None;
    let mut disk_samples: u64 = 0;
    let mut peak_disk_free: Option<u128> = guard.as_ref().and_then(|g| g.start_disk_free);
    let mut max_disk_drop: u128 = 0;
    let mut signaled: HashSet<i32> = HashSet::new();
    let mut last_sig = SIGTERM;

    let resume_if_paused = |paused: &mut Option<Instant>,
                            paused_secs: &mut f64,
                            signaled: &mut HashSet<i32>,
                            guard: &Option<RuntimeGuard<'_>>|
     -> Option<u64> {
        let ps = paused.take()?;
        let elapsed = ps.elapsed();
        *paused_secs += elapsed.as_secs_f64();
        if let Some(g) = guard {
            g.ticket.clear_gate(g.queue);
        }
        signal_group_tree(me, pid, libc::SIGCONT, signaled);
        Some(elapsed.as_secs())
    };

    loop {
        ev.pump(0, &mut []);
        let now = Instant::now();
        let dt = now.saturating_duration_since(last_tick);
        last_tick = now;
        if paused_since.is_none() {
            active_runtime += dt;
        }
        for (i, sig) in CANCEL.iter().enumerate() {
            if !std::mem::take(&mut ev.pending[i]) {
                continue;
            }
            resume_if_paused(
                &mut paused_since,
                &mut paused_seconds,
                &mut signaled,
                &guard,
            );
            last_sig = *sig;
            signal_group_tree(me, pid, *sig, &mut signaled);
            deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(5));
        }
        if !timed_out
            && deadline.is_none()
            && paused_since.is_none()
            && max_runtime.is_some_and(|lim| active_runtime >= lim)
        {
            timed_out = true;
            warn(format!(
                "reached --max {}s limit; terminating job",
                max_runtime.unwrap().as_secs()
            ));
            last_sig = SIGTERM;
            signal_group_tree(me, pid, SIGTERM, &mut signaled);
            deadline.get_or_insert_with(|| now + Duration::from_secs(5));
        }
        if let Some(g) = &guard
            && deadline.is_none()
            && last_sample
                .is_none_or(|ls| now.saturating_duration_since(ls) >= Duration::from_millis(250))
        {
            last_sample = Some(now);
            let want_temp = g.cfg.pause_temp_c.is_some() || g.cfg.stop_temp_c.is_some();
            let temp = if want_temp {
                disk::current_temp(g.cfg.temp_sensor.as_deref())
            } else {
                None
            };
            if let Some((c, _)) = &temp {
                peak_temp_c = Some(peak_temp_c.map_or(*c, |p| p.max(*c)));
            }
            let avail = if g.cfg.stop_mem_gb.is_some_and(|m| m > 0.0) {
                disk::available_bytes()
            } else {
                None
            };
            let cur_disk_free = if g.cfg.has_disk_guard() {
                disk::free(&g.disk_path).ok()
            } else {
                None
            };
            if let Some(cur) = cur_disk_free {
                let peak = peak_disk_free.map_or(cur, |p| p.max(cur));
                peak_disk_free = Some(peak);
                max_disk_drop = max_disk_drop.max(peak.saturating_sub(cur));
            }
            let btrfs_err = if (g.cfg.min_btrfs_unallocated_gb.is_some_and(|v| v > 0.0)
                || g.cfg.max_btrfs_meta_pct.is_some())
                && disk_samples.is_multiple_of(4)
            {
                disk::btrfs_space(&g.disk_path).and_then(|info| disk::btrfs_violation(info, g.cfg))
            } else {
                None
            };
            disk_samples += 1;
            let heat_stop_limit = if g.no_pause {
                match (g.cfg.pause_temp_c, g.cfg.stop_temp_c) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
            } else {
                g.cfg.stop_temp_c
            };
            if let (Some((c, sensor_name)), Some(limit)) = (&temp, heat_stop_limit)
                && *c >= limit
            {
                guard_stop = Some("stopped-heat");
                warn(format!(
                    "stopping job (heat: {c:.1} C >= {limit} C on {sensor_name})"
                ));
                resume_if_paused(
                    &mut paused_since,
                    &mut paused_seconds,
                    &mut signaled,
                    &guard,
                );
                last_sig = SIGTERM;
                signal_group_tree(me, pid, SIGTERM, &mut signaled);
                deadline.get_or_insert_with(|| now + Duration::from_secs(5));
            } else if let (Some(bytes), Some(floor)) = (avail, g.cfg.stop_mem_gb)
                && floor > 0.0
                && (bytes as f64) < floor * disk::GB
            {
                guard_stop = Some("stopped-memory");
                warn(format!(
                    "stopping job (memory: {:.2} GB < {floor} GB)",
                    bytes as f64 / disk::GB
                ));
                resume_if_paused(
                    &mut paused_since,
                    &mut paused_seconds,
                    &mut signaled,
                    &guard,
                );
                last_sig = SIGTERM;
                signal_group_tree(me, pid, SIGTERM, &mut signaled);
                deadline.get_or_insert_with(|| now + Duration::from_secs(5));
            } else if let (Some(bytes), Some(floor)) = (cur_disk_free, g.cfg.stop_disk_gb)
                && floor > 0.0
                && (bytes as f64) < floor * disk::GB
            {
                guard_stop = Some("stopped-disk");
                warn(format!(
                    "stopping job (disk: {:.2} GB available < {floor} GB on {})",
                    bytes as f64 / disk::GB,
                    g.disk_path.display()
                ));
                resume_if_paused(
                    &mut paused_since,
                    &mut paused_seconds,
                    &mut signaled,
                    &guard,
                );
                last_sig = SIGTERM;
                signal_group_tree(me, pid, SIGTERM, &mut signaled);
                deadline.get_or_insert_with(|| now + Duration::from_secs(5));
            } else if let (Some(peak), Some(cur), Some(limit)) =
                (peak_disk_free, cur_disk_free, g.cfg.max_disk_write_gb)
                && limit > 0.0
                && (peak.saturating_sub(cur) as f64) >= limit * disk::GB
            {
                guard_stop = Some("stopped-disk");
                warn(format!(
                    "stopping job (disk growth: {:.2} GB >= max_disk_write_gb={limit} GB on {})",
                    peak.saturating_sub(cur) as f64 / disk::GB,
                    g.disk_path.display()
                ));
                resume_if_paused(
                    &mut paused_since,
                    &mut paused_seconds,
                    &mut signaled,
                    &guard,
                );
                last_sig = SIGTERM;
                signal_group_tree(me, pid, SIGTERM, &mut signaled);
                deadline.get_or_insert_with(|| now + Duration::from_secs(5));
            } else if let Some(msg) = btrfs_err {
                guard_stop = Some("stopped-disk");
                warn(format!("stopping job ({msg})"));
                resume_if_paused(
                    &mut paused_since,
                    &mut paused_seconds,
                    &mut signaled,
                    &guard,
                );
                last_sig = SIGTERM;
                signal_group_tree(me, pid, SIGTERM, &mut signaled);
                deadline.get_or_insert_with(|| now + Duration::from_secs(5));
            } else if !g.no_pause
                && let (Some((c, sensor_name)), Some(pause_c)) = (&temp, g.cfg.pause_temp_c)
            {
                let base_resume = g.cfg.effective_resume_temp().unwrap_or(pause_c - 10.0);
                // Thermal mass overshoots the hard stop after a few full-width resumes. Keep a
                // little more headroom on each subsequent pause and cool further before resuming.
                let resume_c = if pause_count > 1 {
                    (base_resume - 2.0 * f64::from((pause_count - 1).min(3))).max(50.0)
                } else {
                    base_resume
                };
                let pause_at = if pause_count == 0 {
                    pause_c
                } else {
                    (pause_c - 3.0 * f64::from(pause_count.min(4))).max(resume_c + 2.0)
                };
                if paused_since.is_none()
                    && *c >= pause_at
                    && no_pause_until.is_none_or(|until| now >= until)
                {
                    signal_group_tree(me, pid, libc::SIGSTOP, &mut signaled);
                    paused_since = Some(now);
                    pause_count += 1;
                    g.ticket.set_gate(g.queue, "paused:heat", logs::now());
                    warn(format!(
                        "pausing job (heat: {c:.1} C >= {pause_at:.1} C on {sensor_name}; pause #{pause_count})"
                    ));
                } else if let Some(ps) = paused_since {
                    let max_pause = g.cfg.effective_max_pause();
                    if (*c <= resume_c || ps.elapsed() >= max_pause)
                        && let Some(dur) = resume_if_paused(
                            &mut paused_since,
                            &mut paused_seconds,
                            &mut signaled,
                            &guard,
                        )
                    {
                        let grace = (max_pause / 2)
                            .clamp(Duration::from_millis(500), Duration::from_secs(5));
                        no_pause_until = Some(now + grace);
                        warn(format!(
                            "resuming job ({c:.1} C on {sensor_name}, paused {dur}s)"
                        ));
                    }
                }
            }
        }
        let exited = done(pid)?;
        #[cfg(target_os = "linux")]
        if !exited {
            reap_reparented_zombies(pid);
        }
        ev.pump(0, &mut []);
        let now = Instant::now();
        if deadline.is_some_and(|end| now >= end) {
            resume_if_paused(
                &mut paused_since,
                &mut paused_seconds,
                &mut signaled,
                &guard,
            );
            send(-pid, libc::SIGKILL);
            #[cfg(target_os = "linux")]
            {
                let settle = Instant::now() + Duration::from_millis(250);
                loop {
                    let (live, zombies) = scan_tree(me, pid);
                    reap_non_leader(&zombies);
                    for &p in &live {
                        send(p, libc::SIGKILL);
                    }
                    if live.is_empty() {
                        break;
                    }
                    if Instant::now() >= settle {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
            break;
        }
        let pending = ev.pending.iter().any(|&s| s);
        if exited && !pending {
            if deadline.is_none() {
                break;
            }
            #[cfg(target_os = "linux")]
            {
                let (live, zombies) = scan_tree(me, pid);
                reap_non_leader(&zombies);
                for &p in &live {
                    if signaled.insert(p) {
                        send(p, last_sig);
                    }
                }
                if live.is_empty() {
                    break;
                }
            }
            #[cfg(not(target_os = "linux"))]
            if !group_has_others(pid) {
                break;
            }
        } else if deadline.is_some() {
            #[cfg(target_os = "linux")]
            {
                let (live, zombies) = scan_tree(me, pid);
                reap_non_leader(&zombies);
                for &p in &live {
                    if signaled.insert(p) {
                        send(p, last_sig);
                    }
                }
            }
        }
        let remaining_max = if !timed_out && paused_since.is_none() {
            max_runtime.map(|lim| lim.saturating_sub(active_runtime))
        } else {
            None
        };
        let next_dur = match (
            deadline.map(|end| end.saturating_duration_since(now)),
            remaining_max,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let ms = if pending {
            0
        } else {
            next_dur.map_or(250, |d| d.as_millis().clamp(1, 250) as i32)
        };
        idle(ev, ms);
    }
    resume_if_paused(
        &mut paused_since,
        &mut paused_seconds,
        &mut signaled,
        &guard,
    );
    let status = reap(pid)?;
    if let Some(g) = &guard
        && let (Some(peak), Ok(cur)) = (peak_disk_free, disk::free(&g.disk_path))
    {
        max_disk_drop = max_disk_drop.max(peak.saturating_sub(cur));
    }
    let disk_delta_mb = (max_disk_drop >= 1_000_000).then_some(max_disk_drop as f64 / 1_000_000.0);
    #[cfg(target_os = "linux")]
    let survivors = if deadline.is_some() {
        reap_all_remaining();
        let (live, zombies) = scan_tree(me, -1);
        reap_non_leader(&zombies);
        let n = live.len() as u32;
        if n > 0 {
            warn(format!(
                "{n} descendant process(es) still running after cancel"
            ));
        }
        n
    } else {
        0
    };
    #[cfg(not(target_os = "linux"))]
    let survivors = {
        let _ = (&me, &mut signaled, last_sig);
        0
    };
    if pause_count > 0 {
        let peak = peak_temp_c
            .map(|c| format!("peak {c:.1} C, "))
            .unwrap_or_default();
        warn(format!(
            "{peak}paused {pause_count} time(s) for {}",
            logs::age(paused_seconds)
        ));
    }
    let (code, outcome) = if let Some(s) = ev.signal {
        (128 + s as u8, "finished")
    } else if let Some(kind) = guard_stop {
        (75, kind)
    } else if timed_out {
        (124, "timed_out")
    } else {
        (status, "finished")
    };
    Ok(GroupOutcome {
        code,
        outcome,
        survivors,
        peak_temp_c,
        pause_count,
        paused_seconds,
        disk_delta_mb,
    })
}
pub fn idle(ev: &mut Events, ms: i32) {
    ev.pump(ms, &mut [])
}
pub fn priority(floor: i32) -> Result<i32> {
    // getpriority may legitimately return -1, so inspect errno separately.
    unsafe {
        *fs::errno() = 0;
        let n = libc::getpriority(libc::PRIO_PROCESS, 0);
        if n == -1 && *fs::errno() != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let target = n.max(floor).max(10);
        if target != n {
            cv(libc::setpriority(libc::PRIO_PROCESS, 0, target))?;
        }
        Ok(target)
    }
}
fn acquire_exec_lock(
    q: &LanePaths,
    s: &Settings,
    exclusive: bool,
    fast_promote: Option<Duration>,
    ev: &mut Events,
    mut on_wait: impl FnMut(),
) -> Result<Option<File>> {
    let base_name = s
        .base
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "buildq".into());
    let lock_name = format!("{base_name}.run.lock");
    let file = match q
        .path
        .parent()
        .map(|p| Dir::open(p, true).and_then(|d| d.lockfile(&lock_name)))
    {
        Some(Ok(f)) => f,
        Some(Err(e)) => {
            if exclusive {
                warn(format!("cannot open cross-lane execution lock: {e}"));
            }
            return Ok(None);
        }
        None => return Ok(None),
    };
    let poll_ms = if q.lane == "fast" { 50 } else { 150 };
    let mut warned = false;
    let mut yielding_fast: Option<Instant> = None;
    let mut warned_fast = false;
    loop {
        ev.check()?;
        // A steady main queue would otherwise grab the exclusive lock again before a waiting
        // fast-lane supervisor wakes up. Give an aged fast-lane head a real gap first.
        if exclusive
            && q.lane != "fast"
            && let Some(after) = fast_promote
            && queue::fast_waiting_eligible(s, after, ev)?
        {
            let start = *yielding_fast.get_or_insert_with(Instant::now);
            if start.elapsed() < Duration::from_secs(600) {
                if !warned_fast {
                    warn("yielding to an aged fast-lane job");
                    warned_fast = true;
                }
                ev.sleep(100)?;
                continue;
            }
        }
        let res = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match res {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) => {
                if !warned {
                    on_wait();
                    warn(if exclusive {
                        "waiting for active jobs in other lanes (exclusive)"
                    } else {
                        "waiting for exclusive job in another lane"
                    });
                    warned = true;
                }
                ev.sleep(poll_ms)?;
            }
            Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}
pub fn submit(
    s: &Settings,
    lane: &str,
    a: Vec<OsString>,
    opts: cli::RunOpts,
    ev: &mut Events,
) -> Result<u8> {
    let gate = Gate::new(lane)?;
    let local_cfg = config::local(s)?;
    if let Some(policy) = sandbox::build_policy(
        &s.cwd,
        &local_cfg,
        opts.sandbox,
        opts.no_net,
        &opts.sandbox_rw,
    )? {
        let _ = sandbox::wrap(&a, &policy)?;
    }
    let q = LanePaths::writable(s, lane)?;
    let t = queue::enqueue(&q, ev, a, s.cwd.clone(), s.remote, &opts, |_| Ok(()))?;
    if let Err(e) = gate
        .check(s)
        .and_then(|()| disk::check_btrfs_limits(s, &local_cfg))
    {
        t.finish(&q, ev, e.0, "refused-disk");
        let _ = q.dir.remove(&t.name, false);
        return Err(e);
    }
    handoff(q, t, ev, None)
}
use crate::remote::{self, Claim, stream};
use std::io::Write;

// Use the same native st_dev representation on both sides of exec. Darwin's
// dev_t is signed, unlike the widened value exposed by MetadataExt.
fn fd_stat(fd: RawFd) -> io::Result<libc::stat> {
    let mut m = std::mem::MaybeUninit::zeroed();
    // fstat borrows fd and initializes the record on success.
    cv(unsafe { libc::fstat(fd, m.as_mut_ptr()) })?;
    Ok(unsafe { m.assume_init() })
}
pub fn handoff(q: LanePaths, t: Ticket, ev: &mut Events, mut claim: Option<Claim>) -> Result<u8> {
    let mut start = || -> Result<i32> {
        t.wait(&q, ev)?;
        let f = t.file.as_raw_fd();
        let d = q.dir.as_raw_fd();
        // On Linux the proc link stays bound to this image even if a new
        // installation replaces the executable during a long queue wait.
        #[cfg(target_os = "linux")]
        let image = OsString::from("/proc/self/exe");
        #[cfg(target_os = "macos")]
        let image = env::current_exe()?.into_os_string();
        let mut args = vec![
            image,
            "--supervise".into(),
            f.to_string().into(),
            d.to_string().into(),
            t.name.clone().into(),
            q.path.clone().into(),
            q.lane.clone().into(),
            t.ahead.to_string().into(),
        ];
        let mut pass = vec![f, d];
        if let Some(c) = &claim {
            let data = stream::frame(&c.req)?;
            let (r, mut w) = pipe()?;
            for fd in [c.lease.as_raw_fd(), r.as_raw_fd()] {
                pass.push(fd);
                args.push(fd.to_string().into())
            }
            // Bind even the anonymous pipe to the sender's descriptor set.
            for file in [&c.lease, &r] {
                let m = fd_stat(file.as_raw_fd())?;
                args.push(format!("{}:{}", m.st_dev, m.st_ino).into());
            }
            stream::before_handoff()?;
            let pid = spawn(ev, &args, &env::vars_os().collect(), [-1; 3], &pass)?;
            drop(r);
            let _ = w.write_all(&data);
            stream::detach();
            ev.control = false;
            Ok(pid)
        } else {
            spawn(ev, &args, &env::vars_os().collect(), [-1; 3], &pass)
        }
    };
    let pid = match start() {
        Ok(p) => p,
        Err(e) => {
            let code = t.abort(&q, ev, e);
            if let Some(c) = &mut claim {
                c.cleanup()
            }
            return Ok(code);
        }
    };
    drop(claim);
    drop(t);
    drop(q);
    ev.marker = None;
    monitor(ev, pid, Mode::Relay, idle)
}
struct Inherited {
    ticket: File,
    lane: Dir,
    remote: Option<(File, File)>,
}

// This is the first operation in the exec'd image. No descriptor may be
// allocated between parsing these untrusted numbers and taking ownership.
impl Inherited {
    fn adopt(a: &[OsString]) -> Result<Self> {
        let invalid = || usage("invalid supervisor handoff");
        if !matches!(a.len(), 6 | 10)
            || unsafe { libc::getsid(0) != libc::getpid() }
            || !crate::cli::name(a[4].to_str().unwrap_or_default())
            || a[2].to_str().is_none()
            || a[2].as_bytes().contains(&b'/')
            || queue::number(&a[2]).is_none()
            || !std::path::Path::new(&a[3]).is_absolute()
        {
            return Err(invalid());
        }
        let mut seen = Vec::with_capacity(4);
        let mut check =
            |i: usize, kind: libc::mode_t, access: i32| -> Result<(RawFd, libc::stat)> {
                let fd = a[i]
                    .to_str()
                    .and_then(|s| s.parse::<i32>().ok())
                    .filter(|&n| n > 2)
                    .ok_or_else(invalid)?;
                if seen.contains(&fd) {
                    return Err(invalid());
                }
                seen.push(fd);
                // fstat and F_GET* inspect existing descriptors without opening
                // paths. CLOEXEC descriptors cannot have survived our exec.
                let m = fd_stat(fd).map_err(|_| invalid())?;
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                if flags < 0
                    || flags & libc::O_ACCMODE != access
                    || flags & libc::O_APPEND != 0
                    || unsafe { libc::fcntl(fd, libc::F_GETFD) } != 0
                    || m.st_mode & libc::S_IFMT != kind
                    || (kind != libc::S_IFIFO && m.st_uid != fs::uid())
                    || (kind == libc::S_IFREG && m.st_nlink != 1)
                {
                    return Err(invalid());
                }
                #[cfg(target_os = "linux")]
                if flags & libc::O_PATH != 0 {
                    return Err(invalid());
                }
                Ok((fd, m))
            };
        let (f, ticket) = check(0, libc::S_IFREG, libc::O_RDWR)?;
        let (d, lane) = check(1, libc::S_IFDIR, libc::O_RDONLY)?;
        for (parent, name, m) in [(libc::AT_FDCWD, &a[3], lane), (d, &a[2], ticket)] {
            let path = fs::cstr(name)?;
            // fstatat does not allocate a descriptor. Recheck the ticket
            // under the queue guard at promotion as well.
            let mut entry: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::fstatat(parent, path.as_ptr(), &mut entry, libc::AT_SYMLINK_NOFOLLOW)
            } != 0
                || (entry.st_dev, entry.st_ino) != (m.st_dev, m.st_ino)
            {
                return Err(invalid());
            }
        }
        let extra = if a.len() == 10 {
            let (l, lease) = check(6, libc::S_IFREG, libc::O_RDONLY)?;
            let (r, pipe) = check(7, libc::S_IFIFO, libc::O_RDONLY)?;
            if (lease.st_dev, lease.st_ino) == (ticket.st_dev, ticket.st_ino) {
                return Err(invalid());
            }
            for (arg, m) in [(&a[8], lease), (&a[9], pipe)] {
                if arg.to_str() != Some(&format!("{}:{}", m.st_dev, m.st_ino)) {
                    return Err(invalid());
                }
            }
            Some((l, r))
        } else {
            None
        };
        for fd in seen {
            cloexec(fd)?
        }
        // SAFETY: single-threaded startup, all FDs inherited, live, distinct,
        // above stderr and unowned. Each is adopted exactly once.
        Ok(unsafe {
            Self {
                ticket: File::from_raw_fd(f),
                lane: Dir(File::from_raw_fd(d)),
                remote: extra.map(|(l, r)| (File::from_raw_fd(l), File::from_raw_fd(r))),
            }
        })
    }
}
pub fn supervisor(a: &[OsString]) -> Result<u8> {
    let Inherited {
        ticket: file,
        lane: dir,
        remote,
    } = Inherited::adopt(a)?;
    let ev = &mut Events::new()?;
    let q = LanePaths::inherited(
        a[3].clone().into(),
        a[4].to_string_lossy().into_owned(),
        dir,
    )?;
    let mut t = Ticket::recover(
        file,
        a[2].to_string_lossy().into_owned(),
        a[5].to_string_lossy().parse().unwrap_or_default(),
    )?;
    if let Some((lease, read)) = remote {
        stream::begin();
        let restored = (|| {
            let mut req: remote::Request = stream::request(ev, read)?;
            req.validate()?;
            ev.control = true;
            Claim::open(req, Some(lease))
        })();
        return match restored {
            Ok(c) => remote::supervise_job(q, t, ev, c),
            Err(e) => stream::finish(t.abort(&q, ev, e)),
        };
    }
    set_subreaper();
    if let Err(e) = t.promote(&q, ev) {
        return Ok(t.abort(&q, ev, e));
    }
    if t.ahead > 0 {
        warn(format!(
            "starting after {} in the queue",
            logs::age(logs::now() - t.queued)
        ))
    }
    let mut outcome = "finished";
    let mut stats = logs::RuntimeStats::default();
    let mut gated_start: Option<f64> = None;
    let record_gate = |t: &Ticket, gs: &mut Option<f64>, reason: &str| {
        let now_ts = logs::now();
        gs.get_or_insert(now_ts);
        t.set_gate(&q, reason, now_ts);
    };
    let result = (|| {
        priority(10)?;
        let settings = Settings::new()?;
        let local_cfg = config::local(&settings)?;
        let exclusive = t.exclusive || local_cfg.is_exclusive(&q.lane);
        let _exec_lock = acquire_exec_lock(
            &q,
            &settings,
            exclusive,
            local_cfg.effective_fast_promote(),
            ev,
            || record_gate(&t, &mut gated_start, "lane"),
        )?;
        if let Err(e) = Gate::new(&q.lane)?
            .check(&settings)
            .and_then(|()| disk::check_btrfs_limits(&settings, &local_cfg))
        {
            outcome = "refused-disk";
            return Err(e);
        }
        if let Some(mem) = local_cfg.min_mem_gb {
            disk::memory_poll_hook(mem, 2_000, ev, || {
                record_gate(&t, &mut gated_start, "memory")
            })?;
        }
        if let Some(max_c) = local_cfg.max_temp_c {
            disk::temperature_hook(max_c, local_cfg.temp_sensor.as_deref(), ev, || {
                record_gate(&t, &mut gated_start, "heat")
            })?;
        }
        t.clear_gate(&q);
        if let Some(gs) = gated_start {
            stats.gated_seconds = (logs::now() - gs).max(0.0);
        }
        let mut env: Env = env::vars_os().collect();
        env.insert("BUILDQ_ACTIVE_JOB".into(), t.name.clone().into());
        let exec_argv =
            match sandbox::build_policy(&t.cwd, &local_cfg, t.sandbox, t.no_net, &t.sandbox_rw)? {
                Some(policy) => sandbox::wrap(&t.argv, &policy)?,
                None => t.argv.clone(),
            };
        let disk_path = disk::target_path(&settings);
        let start_disk_free = disk::free(&disk_path).ok();
        let pid = spawn(ev, &exec_argv, &env, [-1; 3], &[])?;
        t.mark_started();
        let guard = local_cfg.has_runtime_guard().then_some(RuntimeGuard {
            cfg: &local_cfg,
            no_pause: t.no_pause,
            ticket: &t,
            queue: &q,
            disk_path,
            start_disk_free,
        });
        let res = monitor_group(ev, pid, t.max_seconds.map(Duration::from_secs), guard)?;
        stats.survivors = res.survivors;
        stats.peak_temp_c = res.peak_temp_c;
        stats.pause_count = res.pause_count;
        stats.paused_seconds = res.paused_seconds;
        stats.disk_delta_mb = res.disk_delta_mb;
        outcome = res.outcome;
        Ok(res.code)
    })();
    t.clear_gate(&q);
    if t.started.is_none()
        && let Some(gs) = gated_start
    {
        stats.gated_seconds = (logs::now() - gs).max(0.0);
    }
    let code = result.unwrap_or_else(Error::report);
    t.finish_with(&q, ev, code, outcome, stats);
    Ok(code)
}

#[test]
fn gated_setup_reports_first_errno() {
    // Keep the process-wide signal dispositions isolated from other tests.
    const CHILD: &str = "BUILDQ_TEST_GATED_ERRNO";
    if env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(env::current_exe().unwrap())
            .args(["--exact", "supervise::gated_setup_reports_first_errno"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        return;
    }
    let mut ev = Events::new().unwrap();
    let missing = env::temp_dir().join(fs::random().unwrap());
    let mut published = false;
    // chdir must fail with ENOENT before the invalid dup2 would yield EBADF.
    let e = spawn_at(
        &mut ev,
        &["/bin/true".into()],
        &Env::new(),
        [i32::MAX, -1, -1],
        &[],
        Some(&missing),
        Some(|_| {
            published = true;
            Ok(())
        }),
    )
    .unwrap_err();
    assert!(published);
    assert_eq!(e.0, 127);
    assert!(e.1.contains(&io::Error::from_raw_os_error(libc::ENOENT).to_string()));
}
