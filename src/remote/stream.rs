//! Single-threaded, bounded duplex I/O. A slow pipe never delays child reaping.
use super::*;
use std::{
    cell::RefCell,
    io::{Read, Write},
};
use supervise::{Mode, nonblock, pollfd};

const TAIL: Duration = Duration::from_millis(500);
const BUFFER: usize = 512 * 1024;
pub const LIMIT: usize = 16 * 1024 * 1024;
#[derive(Default)]
struct Sink {
    data: Vec<u8>,
    sent: usize,
    broken: bool,
}
impl Sink {
    fn flush(&mut self, fd: i32) {
        // dup/fork share status flags with the caller. Poll before each bounded
        // write instead of changing O_NONBLOCK on a borrowed description.
        for _ in 0..16 {
            if self.broken || self.sent == self.data.len() {
                return;
            }
            let mut ready = pollfd(fd, libc::POLLOUT);
            // One initialized pollfd. A full pipe defers output to the next pump.
            let n = unsafe { libc::poll(&mut ready, 1, 0) };
            if n == 0 || (n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted)
            {
                return;
            }
            if ready.revents & libc::POLLOUT != 0 {
                let buf = &self.data[self.sent..];
                // The initialized slice stays alive throughout the write.
                let n =
                    unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len().min(libc::PIPE_BUF)) };
                if n > 0 {
                    self.sent += n as usize;
                    if self.sent == self.data.len() {
                        self.sent = 0;
                        self.data.clear()
                    }
                    continue;
                }
                if n < 0
                    && matches!(
                        io::Error::last_os_error().kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    )
                {
                    return;
                }
            }
            self.broken = true;
            self.data.clear();
            self.sent = 0
        }
    }
    fn push(&mut self, kind: u8, b: &[u8]) {
        if self.broken {
            return;
        }
        if self.sent > 0 {
            self.data.drain(..self.sent);
            self.sent = 0
        }
        if kind != 0 {
            self.data.push(kind);
            self.data.extend((b.len() as u32).to_be_bytes())
        }
        self.data.extend_from_slice(b)
    }
}
thread_local! {static FRAMES:RefCell<Option<Sink>>=const {RefCell::new(None)};}
pub fn begin() {
    FRAMES.set(Some(Sink::default()));
}
pub fn diagnostic(s: &str) -> bool {
    FRAMES.with_borrow_mut(|v| {
        let Some(w) = v else { return false };
        if w.data.len() < BUFFER {
            let msg = format!("buildq: {s}\n");
            w.push(3, &msg.as_bytes()[..msg.len().min(65536)]);
            w.flush(1)
        }
        true
    })
}
pub fn finish(code: u8) -> Result<u8> {
    let Some(mut w) = FRAMES.take() else {
        return Ok(code);
    };
    w.push(4, &[code]);
    let end = Instant::now() + TAIL;
    loop {
        w.flush(1);
        if w.broken || Instant::now() >= end {
            return Err(temp("remote output transport blocked"));
        }
        if w.data.is_empty() {
            return Ok(0);
        }
        let mut fd = pollfd(1, libc::POLLOUT);
        unsafe {
            libc::poll(&mut fd, 1, 10);
        }
    }
}
pub fn frame(data: &impl Serialize) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(data)?;
    if bytes.len() > LIMIT {
        return Err(usage("request too large"));
    }
    let mut v = (bytes.len() as u32).to_be_bytes().to_vec();
    v.extend(bytes);
    Ok(v)
}
pub fn request<T: serde::de::DeserializeOwned>(ev: &mut Events, mut f: File) -> Result<T> {
    let mut read = |mut b: &mut [u8]| -> Result<()> {
        while !b.is_empty() {
            ev.check()?;
            let mut ready = [pollfd(f.as_raw_fd(), libc::POLLIN)];
            ev.pump(250, &mut ready);
            if ready[0].revents == 0 {
                continue;
            }
            match f.read(b) {
                Ok(0) => return Err(temp("connection closed during request")),
                Ok(n) => b = &mut b[n..],
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    };
    let mut size = [0; 4];
    read(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    if size == 0 || size > LIMIT {
        return Err(usage("invalid request size"));
    }
    let mut buf = vec![0; size];
    read(&mut buf)?;
    serde_json::from_slice(&buf).map_err(|e| usage(e.to_string()))
}

pub struct Output {
    pub code: u8,
    pub out: Vec<u8>,
    pub err: Vec<u8>,
}
#[derive(Default)]
struct Decoder {
    buf: Vec<u8>,
    result: Option<u8>,
    bad: bool,
    sinks: [Sink; 2],
}
impl Decoder {
    fn consume(&mut self, data: &[u8]) {
        if self.bad {
            return;
        }
        self.buf.extend_from_slice(data);
        while self.buf.len() >= 5 {
            let kind = self.buf[0];
            let n = u32::from_be_bytes(self.buf[1..5].try_into().unwrap()) as usize;
            if self.result.is_some() || n > 65536 || !(1..=4).contains(&kind) || kind == 4 && n != 1
            {
                self.bad = true;
                return;
            }
            if self.buf.len() < n + 5 {
                return;
            }
            if kind == 4 {
                self.result = Some(self.buf[5])
            } else {
                self.sinks[usize::from(kind != 1)].push(0, &self.buf[5..5 + n])
            }
            self.buf.drain(..5 + n);
        }
    }
}
#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Helper,
    Job,
    Run,
    Upload,
    Reserve,
    Probe,
}
pub struct Task<'a> {
    pub args: &'a [OsString],
    pub env: &'a Env,
    pub kind: Kind,
    pub input: Vec<u8>,
    pub cwd: Option<&'a Path>,
}
impl<'a> Task<'a> {
    pub fn new(args: &'a [OsString], env: &'a Env, kind: Kind) -> Self {
        Self {
            args,
            env,
            kind,
            input: vec![],
            cwd: None,
        }
    }
    pub fn run(self, ev: &mut Events) -> Result<Output> {
        self.start(ev, None)
    }
    pub fn start(
        self,
        ev: &mut Events,
        mut tracking: Option<(&mut storage::Owner, &Dir)>,
    ) -> Result<Output> {
        let kind = self.kind;
        let remote = kind == Kind::Run;
        let stream = kind == Kind::Job;
        let (input, w) = supervise::pipe()?;
        let (out, stdout) = supervise::pipe()?;
        let (err, stderr) = supervise::pipe()?;
        let mut writer = (!self.input.is_empty()).then_some(w);
        if let Some(w) = &writer {
            nonblock(w)?
        }
        let mut pipes = [Some(out), Some(err)];
        for f in pipes.iter().flatten() {
            nonblock(f)?
        }
        let inherit = matches!(kind, Kind::Run | Kind::Reserve | Kind::Upload);
        let mut stdio = [
            input.as_raw_fd(),
            stdout.as_raw_fd(),
            if inherit { -1 } else { stderr.as_raw_fd() },
        ];
        let null = File::open("/dev/null")?;
        if writer.is_none() {
            stdio[0] = null.as_raw_fd()
        }
        let pid = supervise::spawn_at(
            ev,
            self.args,
            self.env,
            stdio,
            &[],
            self.cwd,
            tracking
                .as_mut()
                .map(|(owner, dir)| move |pid| owner.publish_child(dir, kind, pid)),
        )?;
        drop((input, stdout, stderr));
        let mut output = Output {
            code: 0,
            out: vec![],
            err: vec![],
        };
        let mut decoder = Decoder::default();
        let mut pos = 0;
        let mut timed_out = false;
        let mut overflow = false;
        let started = Instant::now();
        let mut service = |ev: &mut Events, ms: i32, draining: bool| {
            if kind == Kind::Probe && !draining && started.elapsed() >= Duration::from_secs(8) {
                timed_out = true;
                supervise::send(-pid, libc::SIGKILL)
            }
            if ev.signal.is_some() || draining {
                writer = None
            }
            let mut fds = vec![];
            let mut full = false;
            let mut pending = false;
            FRAMES.with_borrow_mut(|v| {
                if let Some(w) = v {
                    w.flush(1);
                    full = w.data.len() >= BUFFER;
                    if !w.data.is_empty() {
                        fds.push(pollfd(1, libc::POLLOUT));
                        pending = true
                    }
                }
            });
            for (i, s) in decoder.sinks.iter_mut().enumerate() {
                s.flush(1 + i as i32);
                full |= s.data.len() >= BUFFER;
                if !s.data.is_empty() {
                    fds.push(pollfd(1 + i as i32, libc::POLLOUT));
                    pending = true
                }
            }
            if let Some(w) = &writer
                && pos < self.input.len()
            {
                fds.push(pollfd(w.as_raw_fd(), libc::POLLOUT))
            }
            if !full {
                for p in pipes.iter().flatten() {
                    fds.push(pollfd(p.as_raw_fd(), libc::POLLIN))
                }
            }
            if draining && !pending && pipes.iter().all(Option::is_none) {
                return true;
            }
            ev.pump(if kind == Kind::Probe { ms.min(50) } else { ms }, &mut fds);
            if let Some(w) = &mut writer
                && pos < self.input.len()
            {
                match w.write(&self.input[pos..]) {
                    Ok(n) => pos += n,
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => writer = None,
                }
            }
            if !full {
                for (i, p) in pipes.iter_mut().enumerate() {
                    let Some(f) = p else { continue };
                    let mut b = [0; 32768];
                    match f.read(&mut b) {
                        Ok(0) => *p = None,
                        Ok(n) => {
                            let bytes = &b[..n];
                            if stream {
                                FRAMES.with_borrow_mut(|v| {
                                    v.as_mut().unwrap().push(1 + i as u8, bytes)
                                })
                            } else if remote {
                                decoder.consume(bytes)
                            } else {
                                let dst = if i == 0 {
                                    &mut output.out
                                } else {
                                    &mut output.err
                                };
                                if dst.len() + n > LIMIT {
                                    overflow = true
                                } else {
                                    dst.extend_from_slice(bytes)
                                }
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) => {}
                        Err(_) => *p = None,
                    }
                }
            }
            false
        };
        let mode = if remote || kind == Kind::Reserve {
            Mode::Transport
        } else {
            Mode::Group
        };
        let status = supervise::monitor(ev, pid, mode, |ev, ms| {
            service(ev, ms, false);
        })?;
        let end = Instant::now() + TAIL;
        while !service(ev, 10, true) {
            if Instant::now() >= end {
                ev.truncated = true;
                warn("output truncated after 500 ms");
                break;
            }
        }

        if let Some((owner, dir)) = tracking
            && let Err(e) = owner.reaped(dir, pid)
        {
            warn(format!(
                "could not update generation metadata after reaping PID {pid} (exit {status}): {}",
                e.1
            ));
        }
        if let Some(s) = ev.signal {
            return Err(Error(128 + s as u8, "cancelled".into()));
        }
        if timed_out {
            return Err(temp("SSH timeout"));
        }
        if overflow {
            return Err(temp("helper response too large"));
        }
        if remote {
            if status != 0
                || decoder.bad
                || !decoder.buf.is_empty()
                || decoder.result.is_none()
                || ev.truncated
            {
                return Err(temp(
                    "lost remote result, outcome uncertain. Do not replay automatically.",
                ));
            }
            output.code = decoder.result.unwrap()
        } else {
            output.code = status
        }
        Ok(output)
    }
}
pub fn stdin_file() -> io::Result<File> {
    use std::os::fd::FromRawFd;
    let fd = fs::cv(unsafe { libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3) })?;
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub fn before_handoff() -> Result<()> {
    FRAMES.with_borrow_mut(|slot| {
        if let Some(s) = slot {
            s.flush(1);
            if s.broken || !s.data.is_empty() {
                return Err(temp("blocked SSH before handoff"));
            }
        }
        Ok(())
    })
}
pub fn detach() {
    FRAMES.set(None)
}
