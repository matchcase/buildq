//! Set BUILDQ_REFERENCE to opt in to exercising the read-only Python CLI.
mod common;
use common::*;
use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf, process::Command};
fn reference() -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("BUILDQ_REFERENCE")?);
    assert!(p.is_absolute() && p.is_file());
    Some(p)
}
fn command(f: &Fixture, p: &OsStr) -> Command {
    let mut cmd = Command::new(p);
    f.setup(&mut cmd);
    cmd
}
#[test]
fn local_differential() {
    let Some(reference) = reference() else { return };
    let f = Fixture::new();
    f.script("bin/-program", "#!/bin/sh\nexit 42\n");
    f.write("bin/noexec", "no");
    let mut cases = Vec::new();
    for (prog, python, rust) in [
        ("true", 0, 0),
        ("noexec", 126, 126),
        ("unknown-program", 127, 127),
        ("-program", 42, 2),
        ("-- -program", 42, 42),
        ("wait 1 2", 0, 2),
        ("cancel 1 2", 1, 2),
        ("wait --help", 0, 0),
    ] {
        cases.push((prog.split_whitespace().collect::<Vec<_>>(), python, rust))
    }
    for code in [42, 255] {
        let script = format!("exit {code}");
        for bin in [reference.as_os_str(), OsStr::new(BIN)] {
            expect(command(&f, bin).args(["--", "sh", "-c", &script]), code);
        }
    }
    for (args, py, rs) in cases {
        expect(command(&f, reference.as_os_str()).args(&args), py);
        f.run(&args, rs);
    }
    for (bin, code) in [(reference.as_os_str(), 0), (OsStr::new(BIN), 75)] {
        expect(
            command(&f, bin)
                .env("BUILDQ_MIN_FREE_GB", "100000000")
                .env("CARGO_TARGET_DIR", "does/not/exist")
                .arg("true"),
            code,
        );
        let o = expect(
            command(&f, bin)
                .args(["--", "printf", "%s\\0", "a b", "", "--", "x'\n"])
                .arg(OsStr::from_bytes(b"\x80\xff")),
            0,
        );
        assert_eq!(o.stdout, b"a b\0\0--\0x'\n\0\x80\xff\0");
    }
}
#[test]
fn mixed_queue_both_directions() {
    let Some(reference) = reference() else { return };
    for flip in [false, true] {
        let f = Fixture::new();
        let mut bins = [reference.as_os_str(), OsStr::new(BIN)];
        if flip {
            bins.reverse()
        }
        let mut head = command(&f, bins[0])
            .args([
                "sh",
                "-c",
                "touch ready; while ! test -f go; do sleep .02; done",
            ])
            .spawn()
            .unwrap();
        f.wait("work/ready");
        let mut waiter = command(&f, bins[1])
            .args(["touch", "after"])
            .spawn()
            .unwrap();
        until(|| f.status()["waiting"] == 1);
        let out = expect(
            command(&f, reference.as_os_str()).args(["status", "--local"]),
            0,
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 running, 1 waiting"));
        assert!(!f.path("work/after").exists());
        f.write("work/go", "");
        assert!(head.wait().unwrap().success());
        assert!(waiter.wait().unwrap().success());
        assert!(f.path("work/after").exists());
        let logs = f.json(&["logs", "--json"]);
        assert_eq!(logs.as_array().unwrap().len(), 2);
    }
}
#[test]
fn python_flock_interop() {
    let f = Fixture::new();
    f.run(&["true"], 0);
    let mut p = f
        .cmd()
        .args([
            "--",
            "python3",
            "-c",
            r#"import fcntl, os, pathlib
q = pathlib.Path(os.environ['BUILDQ_STATE'])
with open(q/os.environ['BUILDQ_ACTIVE_JOB'],'rb') as t:
    try:
        fcntl.flock(t, fcntl.LOCK_EX|fcntl.LOCK_NB)
        raise RuntimeError('acquired running ticket')
    except BlockingIOError: pass
with open(q/'queue.lock','rb') as lock:
    fcntl.flock(lock, fcntl.LOCK_EX|fcntl.LOCK_NB)
    pathlib.Path('locked').touch()
    import time
    for i in range(500):
        if pathlib.Path('done').exists(): break
        time.sleep(.01)
"#,
        ])
        .spawn()
        .unwrap();
    f.wait("work/locked");
    let mut status = f.cmd().args(["status", "--local"]).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(status.try_wait().unwrap().is_none());
    f.write("work/done", "");
    assert!(p.wait().unwrap().success());
    assert!(status.wait().unwrap().success())
}
