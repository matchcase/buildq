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
fn mask(block: bool) -> io::Result<()> {
    // Single-threaded process. The detached image inherits this blocked set.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in CANCEL {
            libc::sigaddset(&mut set, s);
        }
        cv(libc::sigprocmask(
            if block {
                libc::SIG_BLOCK
            } else {
                libc::SIG_UNBLOCK
            },
            &set,
            std::ptr::null_mut(),
        ))?;
    }
    Ok(())
}

use crate::{
    config::Settings,
    disk::Gate,
    logs,
    queue::{self, LanePaths, Ticket},
};
use std::{
    collections::BTreeMap,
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
fn disposition() {
    // The signal mask stays blocked until exec of the supervisor.
    unsafe {
        for s in [SIGINT, SIGTERM, SIGHUP, SIGCHLD, libc::SIGPIPE] {
            libc::signal(s, libc::SIG_DFL);
        }
    }
}
pub fn direct(a: &[OsString]) -> Error {
    let exec = match Exec::new(a, &env::vars_os().collect()) {
        Ok(e) => e,
        Err(e) => return e.into(),
    };
    disposition();
    let _ = mask(false);
    Error::from(io::Error::from_raw_os_error(exec.execute())).context(a[0].to_string_lossy())
}
pub fn pipe() -> io::Result<(File, File)> {
    // No threads or concurrent fork. Both ends are private until explicitly mapped.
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
pub fn nonblock(fd: RawFd) -> io::Result<()> {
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
    // Receivers and remote jobs must have a durable process identity before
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
            disposition();
            let mut ok = libc::setsid() != -1;
            if let Some(p) = &cwd
                && ok
            {
                ok = libc::chdir(p.as_ptr()) == 0
            }
            for (dest, &src) in stdio.iter().enumerate() {
                if ok && src >= 0 {
                    ok = libc::dup2(src, dest as i32) >= 0
                }
            }
            for &fd in handoff {
                if ok {
                    ok = libc::fcntl(fd, libc::F_SETFD, 0) == 0
                }
            }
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
            if ok && handoff.is_empty() {
                ok = mask(false).is_ok()
            }
            let errno = if ok { e.execute() } else { *fs::errno() };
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
        ev.pump(0, &mut []);
        if ev.pending.iter().any(|&s| s) {
            continue;
        }
        if exited && (deadline.is_none() || !matches!(mode, Mode::Group)) {
            break;
        }
        let ms = if let Some(until) = deadline {
            if Instant::now() >= until {
                send(-pid, libc::SIGKILL);
                break;
            }
            (until - Instant::now()).as_millis().min(250) as i32
        } else {
            250
        };
        service(ev, ms);
    }
    let status = reap(pid)?;
    Ok(ev.signal.map_or(status, |s| 128 + s as u8))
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
pub fn submit(s: &Settings, lane: &str, a: Vec<OsString>, ev: &mut Events) -> Result<u8> {
    Gate::new(lane)?;
    let q = LanePaths::writable(s, lane)?;
    let t = queue::enqueue(&q, ev, a, s.cwd.clone(), s.remote, |_| Ok(()))?;
    handoff(q, t, ev, None)
}
use crate::remote::{self, Claim, stream};
use std::io::Write;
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
pub fn supervisor(a: &[OsString], ev: &mut Events) -> Result<u8> {
    if !matches!(a.len(), 6 | 8) {
        return Err(usage("private supervisor entry"));
    }
    let fd = |i: usize| {
        a[i].to_string_lossy()
            .parse::<i32>()
            .ok()
            .filter(|&n| n > 2)
            .ok_or_else(|| usage("invalid handoff descriptor"))
    };
    let (f, d) = (fd(0)?, fd(1)?);
    if f == d || unsafe { libc::getsid(0) != libc::getpid() } {
        return Err(usage("invalid supervisor session"));
    }
    cloexec(f)?;
    cloexec(d)?;
    // These distinct, inherited FDs are now owned by the detached image.
    let (file, dir) = unsafe { (File::from_raw_fd(f), Dir(File::from_raw_fd(d))) };
    fs::owned(&file.metadata()?)?;
    fs::owned(&dir.0.metadata()?)?;
    let lane = a[4].to_string_lossy();
    let q = LanePaths::inherited(a[3].clone().into(), lane.into_owned(), dir)?;
    let mut t = Ticket::recover(
        file,
        a[2].to_string_lossy().into_owned(),
        a[5].to_string_lossy().parse().unwrap_or_default(),
    )?;
    if a.len() == 8 {
        let (l, r) = (fd(6)?, fd(7)?);
        if l == r || [f, d].contains(&l) || [f, d].contains(&r) {
            return Err(usage("duplicate handoff descriptor"));
        }
        cloexec(l)?;
        cloexec(r)?;
        // Private request and lease are distinct inherited descriptors.
        let (lease, read) = unsafe { (File::from_raw_fd(l), File::from_raw_fd(r)) };
        stream::begin()?;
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
    let result = (|| {
        priority(10)?;
        if let Err(e) = Gate::new(&q.lane)?.check(&Settings::new()?) {
            outcome = "refused-disk";
            return Err(e);
        }
        let mut env: Env = env::vars_os().collect();
        env.insert("BUILDQ_ACTIVE_JOB".into(), t.name.clone().into());
        let pid = spawn(ev, &t.argv, &env, [-1; 3], &[])?;
        monitor(ev, pid, Mode::Group, idle)
    })();
    let code = result.unwrap_or_else(Error::report);
    t.finish(&q, ev, code, outcome);
    Ok(code)
}
