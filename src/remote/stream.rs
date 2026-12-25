//! Bounded duplex I/O. Only isolated writers touch borrowed output streams.
use super::*;
use std::{
    cell::RefCell,
    io::{Read, Write},
    os::fd::AsFd,
    sync::mpsc::{SyncSender, sync_channel},
};
use supervise::{Mode, nonblock, pollfd};

const TAIL: Duration = Duration::from_millis(500);
const BUFFER: usize = 512 * 1024;
// Let the client shed an individual stalled stream before the server
// abandons the shared channel carrying both streams and the exit frame.
const CLIENT_STALL: Duration = Duration::from_millis(500);
const FRAME_STALL: Duration = Duration::from_secs(2);
pub const LIMIT: usize = 16 * 1024 * 1024;
// Readiness on a shared FD can be stolen between poll and write. A writer
// owns a CLOEXEC duplicate, never changes its flags, and acknowledges each
// batch on a private pipe. Only one batch may be outstanding per stream.
// No join on shutdown: a blocked write must never delay the CLI's exit.
struct Relay {
    send: SyncSender<Vec<u8>>,
    ack: File,
    inflight: usize,
}
impl Relay {
    fn new(fd: i32) -> io::Result<Self> {
        let mut output = File::from(match fd {
            1 => io::stdout().as_fd().try_clone_to_owned()?,
            2 => io::stderr().as_fd().try_clone_to_owned()?,
            _ => unreachable!(),
        });
        let (ack, mut done) = supervise::pipe()?;
        nonblock(&ack)?;
        let (send, recv) = sync_channel::<Vec<u8>>(1);
        // Deliver cancellation to the event-loop thread even during fork.
        supervise::mask(true)?;
        let worker = std::thread::Builder::new()
            .name(format!("buildq-output-{fd}"))
            .spawn(move || {
                for data in recv {
                    if write_batch(&mut output, &data).is_err() || done.write_all(&[1]).is_err() {
                        break;
                    }
                }
            });
        supervise::mask(false)?;
        worker?;
        Ok(Self {
            send,
            ack,
            inflight: 0,
        })
    }

    fn advance(&mut self, data: &mut Vec<u8>) -> io::Result<()> {
        if self.inflight != 0 {
            match self.ack.read(&mut [0]) {
                Ok(0) => return Err(io::ErrorKind::BrokenPipe.into()),
                Ok(_) => self.inflight = 0,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        if !data.is_empty() {
            self.inflight = data.len();
            self.send
                .try_send(std::mem::take(data))
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
        }
        Ok(())
    }
}

// The caller may already have set O_NONBLOCK. Only the writer waits here.
fn write_batch(output: &mut File, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        match output.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut ready = pollfd(output.as_raw_fd(), libc::POLLOUT);
                // One live descriptor, borrowed for the duration of poll.
                let rc = unsafe { libc::poll(&mut ready, 1, -1) };
                if rc < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[derive(Default)]
struct Sink {
    data: Vec<u8>,
    relay: Option<Relay>,
    full_deadline: Option<Instant>,
    broken: bool,
}
impl Sink {
    fn buffered(&self) -> usize {
        self.data.len() + self.relay.as_ref().map_or(0, |r| r.inflight)
    }
    // Return a pollable completion FD, never the inherited stream.
    fn flush(&mut self, fd: i32) -> Option<libc::pollfd> {
        if self.buffered() == 0 {
            return None;
        }
        if self.relay.is_none() {
            self.relay = Relay::new(fd).ok();
        }
        if let Some(r) = &mut self.relay
            && r.advance(&mut self.data).is_ok()
        {
            return (r.inflight != 0).then(|| pollfd(r.ack.as_raw_fd(), libc::POLLIN));
        }
        self.fail();
        None
    }
    fn fail(&mut self) {
        // Detach without waiting for the borrowed write. Future pushes are
        // discarded, so the child can finish even if this reader never moves.
        self.broken = true;
        self.relay = None;
        self.data.clear();
        self.full_deadline = None;
    }
    fn drain(&mut self, fd: i32) -> bool {
        let end = Instant::now() + TAIL;
        while let Some(mut ack) = self.flush(fd) {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            // The relay keeps the acknowledgment pipe open across poll.
            unsafe {
                libc::poll(&mut ack, 1, left.as_millis().max(1) as i32);
            }
        }
        !self.broken
    }
    fn push(&mut self, kind: u8, b: &[u8]) {
        if self.broken {
            return;
        }
        if kind != 0 {
            self.data.push(kind);
            self.data.extend((b.len() as u32).to_be_bytes())
        }
        self.data.extend_from_slice(b)
    }
}

thread_local! {
    static FRAMES:RefCell<Option<Sink>>=const {RefCell::new(None)};
    static STDERR:RefCell<Option<Sink>>=const {RefCell::new(None)};
}
pub fn enable_diagnostics() {
    STDERR.set(Some(Sink::default()));
}
pub fn finish_diagnostics() {
    if let Some(mut s) = STDERR.take() {
        s.drain(2);
    }
}
pub fn begin() {
    enable_diagnostics();
    FRAMES.set(Some(Sink::default()));
}
pub fn diagnostic(s: &str) -> bool {
    let emit = |sink: &mut Option<Sink>, fd, kind| {
        let Some(w) = sink else { return false };
        if w.buffered() < BUFFER {
            let msg = format!("buildq: {s}\n");
            w.push(kind, &msg.as_bytes()[..msg.len().min(65536)]);
            w.flush(fd);
        }
        true
    };
    FRAMES.with_borrow_mut(|v| emit(v, 1, 3)) || STDERR.with_borrow_mut(|v| emit(v, 2, 0))
}
pub fn finish(code: u8) -> Result<u8> {
    let Some(mut w) = FRAMES.take() else {
        return Ok(code);
    };
    w.push(4, &[code]);
    if w.drain(1) {
        Ok(0)
    } else {
        Err(temp("remote output transport blocked"))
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
    stdout: Sink,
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
            } else if kind == 1 {
                self.stdout.push(0, &self.buf[5..5 + n])
            } else {
                STDERR.with_borrow_mut(|s| s.as_mut().unwrap().push(0, &self.buf[5..5 + n]))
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
        let mut stalled_output = None;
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
            let mut wait = if kind == Kind::Probe { ms.min(50) } else { ms };
            let mut pump_sink = |s: &mut Sink, fd| {
                let ack = s.flush(fd);
                if s.buffered() < BUFFER {
                    s.full_deadline = None;
                } else {
                    // Backpressure is temporary. Waiting for child exit to
                    // start a deadline would deadlock a full capture pipe.
                    let now = Instant::now();
                    let limit = if remote { CLIENT_STALL } else { FRAME_STALL };
                    let end = s.full_deadline.get_or_insert(now + limit);
                    if now >= *end {
                        s.fail();
                        if remote {
                            stalled_output = Some(if fd == 1 { "stdout" } else { "stderr" });
                        } else {
                            ev.truncated = true;
                        }
                        return;
                    }
                    wait = wait.min((*end - now).as_millis().max(1) as i32);
                    full = true;
                }
                if let Some(ack) = ack {
                    fds.push(ack);
                    pending = true;
                }
            };
            FRAMES.with_borrow_mut(|v| {
                if let Some(w) = v {
                    pump_sink(w, 1);
                }
            });
            if remote {
                pump_sink(&mut decoder.stdout, 1);
                STDERR.with_borrow_mut(|s| pump_sink(s.as_mut().unwrap(), 2));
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
            ev.pump(wait, &mut fds);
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
            output.code = decoder.result.unwrap();
            if let Some(name) = stalled_output {
                return Err(temp(format!(
                    "{name} stalled, output truncated. Remote command exited with status {}.",
                    output.code
                )));
            }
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
        if let Some(s) = slot
            && !s.drain(1)
        {
            return Err(temp("blocked SSH before handoff"));
        }
        Ok(())
    })
}
pub fn detach() {
    FRAMES.set(None)
}
