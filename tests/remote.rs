mod common;
use common::*;
use std::{
    fs,
    os::unix::fs::symlink,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
const SSH: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
from pathlib import Path
home = Path.home()
os.chdir(home)
args = sys.argv[1:]
with open("calls", "a") as out:
    print(json.dumps(args), file=out)
i = args.index("buildbox.example.com")
op = " ".join(args[i+1:])
if os.getenv("FAIL_PRE_RECEIVER") and "--remote-run receive" in op:
    sys.exit(23)
if os.getenv("FAIL_PUBLISH") and " --remote-run probe)" in op:
    sys.exit(69)
if op.endswith("--remote-run run"):
    if os.getenv("PAUSE_CLAIM"):
        Path("uploaded").touch()
        for _ in range(1500):
            if Path("claim").exists(): break
            time.sleep(.01)
        else: sys.exit(42)
    if os.getenv("BREAK_CWD"):
        path = next(home.glob("buildq-remote/*/generations/*/input/work/sub"))
        path.rename(path.with_name("old"))
        path.symlink_to(home)
    if os.getenv("BAD_FRAME"):
        os.write(1, b"\x04\x00\x00\x00\x01\x00" * 2)
        sys.exit(0)
env = {"HOME": str(home), "PATH": os.environ["PATH"], "LC_ALL":"C"}
if op.endswith("--remote-run run") and os.getenv("STALL_FRAMES"):
    import subprocess
    # Keep the SSH pipe open without consuming even a single frame.
    with subprocess.Popen(["sh","-c",op],env=env,stdout=subprocess.PIPE) as p:
        try: sys.exit(p.wait(timeout=5))
        except subprocess.TimeoutExpired:
            Path("frame-timeout").touch()
            sys.exit(42)
if op.endswith("--remote-run run") and os.getenv("CHECK_FLAGS"):
    import fcntl, subprocess
    mask = os.O_NONBLOCK | os.O_APPEND | getattr(os, "O_ACCMODE", 3)
    def flags(): return [fcntl.fcntl(i, fcntl.F_GETFL) & mask for i in range(3)]
    before=flags()
    p=subprocess.Popen(["sh","-c",op],env=env)
    for _ in range(1000):
        if Path("running").exists(): break
        if p.poll() is not None: sys.exit(40)
        time.sleep(.01)
    Path("flags").write_text(json.dumps([before, flags()]))
    sys.exit(p.wait())
os.execve("/bin/sh", ["sh", "-c", op], env)
"#;
const BASE: &str = "[remotes.box]\nhost='buildbox.example.com'\nremote_bin='path'\nsync_mode='cwd'\nmin_free_gb=0\nmin_mem_gb=0\nmax_base_gb=2\n";
fn fixture() -> Fixture {
    let f = Fixture::new();
    f.script("bin/ssh", SSH);
    symlink(BIN, f.path("bin/buildq")).unwrap();
    for prog in ["rsync", "python3"] {
        if let Some(path) = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|p| p.join(prog))
            .find(|p| p.is_file())
        {
            symlink(path, f.path("bin").join(prog)).unwrap()
        }
    }
    f.write("config", BASE);
    f
}
fn calls(f: &Fixture) -> Vec<Vec<String>> {
    fs::read_to_string(f.path("home/calls"))
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}
fn remote(f: &Fixture) -> Command {
    let mut c = f.cmd();
    c.args(["--remote", "box", "--"]);
    c
}
fn records(f: &Fixture) -> Vec<serde_json::Value> {
    let Ok(rd) = f.path("home/buildq-remote/.queue/logs").read_dir() else {
        return vec![];
    };
    rd.flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .map(|e| serde_json::from_slice(&fs::read(e.path()).unwrap()).unwrap())
        .collect()
}
#[test]
fn preflight_policy() {
    let f = fixture();
    fs::create_dir(f.path("work/.git")).unwrap();
    for line in [
        "other=true",
        "nice=9",
        "jobs=0",
        "ssh_args=['-F','x']",
        "ssh_args=['-o','ProxyCommand=x']",
        "ssh_args=['-p','0']",
        "forward_env=['LD_PRELOAD']",
        "forward_env=['CARGO_BUILD_BUILD_DIR']",
        "remote_base='foo/../bar'",
        "cargo_target_dir='/tmp'",
        "sync_excludes=['!']",
        "sync_excludes=['. rules']",
        "sync_excludes=['.e rules']",
        "sync_excludes=['.n_rules']",
        "sync_excludes=['merge rules']",
    ] {
        f.write("config", &format!("{BASE}{line}\n"));
        expect(remote(&f).arg("true"), 2);
    }
    f.write("config", &format!("{BASE}deny_subcommands=['run']\n"));
    for s in [
        "cargo check && cargo run",
        "cargo check&&cargo --color never run;echo",
        "cargo --color auto r",
        "cargo check;cargo run",
        "cargo +stable r",
        "cargo test --config foo",
        "cargo build --target-dir=t",
        "cargo build --artifact-dir x",
        "'cargo",
    ] {
        expect(remote(&f).args(["sh", "-c", s]), 2);
    }
    f.write(
        "config",
        &format!("trusted_repos=['{}']\n{BASE}", f.path("work").display()),
    );
    f.chmod("config", 0o600);
    for line in [
        "host='redirect.invalid'",
        "extra_paths=['../home']",
        "sync_excludes=['!']",
        "ssh_args=['-i','file']",
        "forward_env=['SECRET']",
        "deny_subcommands=['build']",
    ] {
        f.write("work/.buildq.toml", &format!("[remotes.box]\n{line}\n"));
        expect(remote(&f).args(["cargo", "build"]), 2);
    }
    assert!(!f.path("home/calls").exists());
    assert!(!f.path("queue").exists());
}
#[test]
fn transport_exclusions_overlay_and_status() {
    let f = fixture();
    let config = format!(
        "{BASE}ssh_args=[\"-i\", \"a b'c\\\"d\\\\e\", \"-p\", \"22\"]\nsync_excludes=['secret-file*']\nextra_paths=['../sibling']\nforward_env=['EXPLICIT']\n"
    );
    f.write("config", &config);
    f.write("work/.buildq.toml", "THIS IS NOT TOML");
    for root in ["work", "work/deep", "sibling"] {
        fs::create_dir_all(f.path(root)).unwrap();
        for dir in ["target", "node_modules", "__pycache__", ".ssh"] {
            fs::create_dir(f.path(root).join(dir)).unwrap();
            f.write(&format!("{root}/{dir}/bad"), "secret")
        }
        for name in [
            ".git",
            ".env",
            ".env.local",
            "id_rsa",
            "id_ed25519",
            "a.key",
            "a.pem",
            "secret-file",
            "extra",
            "allowed",
        ] {
            f.write(&format!("{root}/{name}"), "")
        }
    }
    let command = "test -z \"$SECRET\" && test \"$EXPLICIT\" = hello || exit 1; find . ../sibling -type f | sort; printf '\\377\\000'; printf 'stderr-token' >&2; exit 255";
    for trusted in [false, true] {
        if trusted {
            f.write(
                "config",
                &format!("trusted_repos=['{}']\n{config}", f.path("work").display()),
            );
            f.chmod("config", 0o600);
            f.write(
                "work/.buildq.toml",
                "[remotes.box]\nsync_excludes=['extra','extra']\njobs=2\n",
            );
        }
        let o = expect(
            remote(&f)
                .env("SECRET", "never")
                .env("EXPLICIT", "hello")
                .args(["sh", "-c", command]),
            255,
        );
        assert!(o.stdout.ends_with(&[255, 0]));
        let out = String::from_utf8_lossy(&o.stdout);
        assert_eq!(out.matches("allowed").count(), 3);
        assert_eq!(out.matches("extra").count(), if trusted { 0 } else { 3 });
        for line in out.lines().filter(|x| x.starts_with('.')) {
            assert!(
                ["allowed", "extra", ".buildq.toml"].contains(&line.rsplit('/').next().unwrap()),
                "{out}"
            )
        }
        assert!(String::from_utf8_lossy(&o.stderr).contains("stderr-token"));
    }
    let q = f.json(&["status", "--json"]);
    assert_eq!(q["queues"][1]["profile"], "box");
    assert_eq!(q["queues"][1]["readable"], true);
    for a in calls(&f) {
        let end = a.iter().position(|s| s == "buildbox.example.com").unwrap();
        let opts = &a[..end];
        assert!(opts.contains(&"a b'c\"d\\e".into()));
        for required in [
            "-F",
            "none",
            "StrictHostKeyChecking=yes",
            "UpdateHostKeys=no",
            "PermitLocalCommand=no",
            "ForwardAgent=no",
            "ClearAllForwardings=yes",
        ] {
            assert!(opts.contains(&required.into()))
        }
    }
    assert!(!f.path("queue").exists());
    assert_eq!(records(&f).len(), 2);
}
#[test]
fn auto_install_and_status_never_bootstraps() {
    let f = fixture();
    f.write("config", &BASE.replace("'path'", "'auto'"));
    let q = f.json(&["status", "--json"]);
    assert_eq!(q["queues"][1]["error"], "never installed");
    assert!(!f.path("home/buildq-remote").exists());
    expect(remote(&f).args(["echo", "ok"]), 0);
    assert!(f.path("home/buildq-remote/.bin/buildq").is_file());
    assert_eq!(f.json(&["status", "--json"])["queues"][1]["running"], 0);
}
#[test]
fn capacity_and_lost_result() {
    let f = fixture();
    f.write(
        "config",
        &BASE.replace("max_base_gb=2", "max_base_gb=0.000001"),
    );
    expect(remote(&f).arg("true"), 75);
    assert!(!calls(&f).iter().flatten().any(|s| s.contains("receive")));
    f.write("config", BASE);
    expect(remote(&f).env("BAD_FRAME", "1").arg("true"), 75);
    assert!(records(&f).is_empty())
}
#[test]
fn nofollow_intermediate() {
    let f = fixture();
    f.write("config", &BASE.replace("'cwd'", "'git-worktree'"));
    fs::create_dir_all(f.path("work/sub/child")).unwrap();
    fs::create_dir(f.path("home/child")).unwrap();
    f.script("bin/git", "#!/bin/sh\ncd ../..; pwd\n");
    let o = remote(&f)
        .current_dir(f.path("work/sub/child"))
        .env("BREAK_CWD", "1")
        .args(["touch", "escaped"])
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(!f.path("home/child/escaped").exists());
    assert_eq!(records(&f)[0]["outcome"], "refused-prepare")
}
#[test]
fn eof_while_running_and_queued() {
    let f = fixture();
    let mut head = remote(&f)
        .args(["sh", "-c", "touch \"$HOME/ready\"; exec sleep 40"])
        .spawn()
        .unwrap();
    f.wait("home/ready");
    fs::create_dir(f.path("different")).unwrap();
    let mut second = remote(&f)
        .current_dir(f.path("different"))
        .args(["touch", "never"])
        .spawn()
        .unwrap();
    until(|| f.json(&["status", "--json"])["queues"][1]["waiting"] == 1);
    second.kill().unwrap();
    second.wait().unwrap();
    until(|| records(&f).len() == 1);
    assert_eq!(records(&f)[0]["outcome"], "cancelled-waiting");
    head.kill().unwrap();
    head.wait().unwrap();
    until(|| records(&f).len() == 2);
    assert!(records(&f).iter().all(|v| v["exit"] == 143))
}
#[test]
fn bounded_pipe_tail() {
    let f = fixture();
    let script = "import os,time\nif os.fork()==0:\n os.setsid()\n open(os.path.expanduser('~/escaped'),'w').write(str(os.getpid()))\n time.sleep(15)";
    let now = Instant::now();
    expect(remote(&f).args(["python3", "-c", script]), 0);
    let pid = fs::read_to_string(f.path("home/escaped"))
        .unwrap()
        .parse()
        .unwrap();
    signal(pid, libc::SIGKILL);
    assert!(now.elapsed() < Duration::from_secs(5));
    assert_eq!(records(&f)[0]["output_truncated"], true)
}
#[test]
fn compiled_equal_mtime_generations_in_reverse_order() {
    let f = fixture();
    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(sysroot.status.success());
    let bin =
        std::path::Path::new(std::str::from_utf8(&sysroot.stdout).unwrap().trim()).join("bin");
    for prog in ["cargo", "rustc"] {
        symlink(bin.join(prog), f.path("bin").join(prog)).unwrap()
    }
    f.write(
        "config",
        &format!("{BASE}cargo_target_dir='artifacts/custom'\ncargo_fetch=false\n"),
    );
    fs::create_dir_all(f.path("work/.cargo")).unwrap();
    f.write(
        "work/.cargo/config.toml",
        "[build]\nbuild-dir='../shared'\n",
    );
    f.write("work/Cargo.toml","[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n[[bin]]\nname='probe'\npath='main.rs'\n");
    f.write("work/rust-toolchain", "stable\n");
    let src = |x| f.write("work/main.rs", &format!("fn main(){{println!(\"{x}\")}}\n"));
    src('A');
    let path = f.path("work/main.rs");
    let m = path.metadata().unwrap();
    let script = r#"set -e
test ! -d "$CARGO_TARGET_DIR/debug"
test ! -d "$CARGO_BUILD_BUILD_DIR/debug"
cargo build --offline -q
"$CARGO_TARGET_DIR/debug/probe"
printf '%s\n' "$PWD" "$CARGO_TARGET_DIR" "$CARGO_BUILD_BUILD_DIR""#;
    let first = remote(&f)
        .env("PAUSE_CLAIM", "1")
        .args(["sh", "-c", script])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    f.wait("home/uploaded");
    src('B');
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(m.modified().unwrap())
        .unwrap();
    assert_eq!(path.metadata().unwrap().len(), m.len());
    assert_eq!(
        path.metadata().unwrap().modified().unwrap(),
        m.modified().unwrap()
    );
    let b = expect(remote(&f).args(["sh", "-c", script]), 0);
    f.write("home/claim", "");
    let a = first.wait_with_output().unwrap();
    assert!(a.status.success());
    let lines = |o: Vec<u8>| {
        String::from_utf8(o)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let (a, b) = (lines(a.stdout), lines(b.stdout));
    assert_eq!(a[0], "A");
    assert_eq!(b[0], "B");
    assert_eq!(a.len(), 4);
    for i in 1..4 {
        assert_ne!(a[i], b[i])
    }
    assert!(a[2].ends_with("out/artifacts/custom"));
    assert!(b[3].ends_with("/build"));
}

fn mirrors(f: &Fixture) -> std::path::PathBuf {
    f.path("home/buildq-remote")
        .read_dir()
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|d| d.join("generations").is_dir())
        .unwrap()
}
#[test]
fn expired_upload_and_live_lease() {
    let f = fixture();
    expect(remote(&f).env("BAD_FRAME", "1").arg("true"), 75);
    let parent = mirrors(&f).join("generations");
    let g = parent.read_dir().unwrap().next().unwrap().unwrap().path();
    let mut owner: serde_json::Value =
        serde_json::from_slice(&fs::read(g.join("owner.json")).unwrap()).unwrap();
    assert_eq!(owner["phase"], "ready");
    owner["time"] = 0.into();
    fs::write(g.join("owner.json"), serde_json::to_vec(&owner).unwrap()).unwrap();
    f.write("home/kept", "");
    symlink(f.path("home/kept"), g.join("input/link")).unwrap();
    let lease = fs::File::open(g.join("lease")).unwrap();
    lease.try_lock().unwrap();
    expect(remote(&f).arg("true"), 0);
    assert!(g.exists());
    drop(lease);
    expect(remote(&f).arg("true"), 0);
    assert!(!g.exists());
    assert!(f.path("home/kept").exists());
}
#[test]
fn cwd_extra_ancestor_and_config_selection() {
    let f = fixture();
    for d in ["target", "node_modules", ".git", "__pycache__", ".ssh"] {
        fs::create_dir_all(f.path(d).join("inner")).unwrap();
        f.write("config", &format!("{BASE}extra_paths=['../{d}/inner']\n"));
        expect(remote(&f).arg("true"), 2);
    }
    assert!(!f.path("home/calls").exists());
    fs::create_dir_all(f.path("xdg/buildq")).unwrap();
    f.write("xdg/buildq/config.toml", BASE);
    expect(
        remote(&f)
            .env_remove("BUILDQ_CONFIG")
            .env("XDG_CONFIG_HOME", f.path("xdg"))
            .arg("true"),
        0,
    );
    f.write("config", &format!("{BASE}remote_base='nested/box space'\n"));
    expect(remote(&f).arg("true"), 0);
    assert!(f.path("home/nested/box space/.queue/logs").exists());
}
#[test]
fn interrupted_lock_wait_and_memory_wait() {
    let f = fixture();
    expect(remote(&f).arg("true"), 0);
    let l = fs::File::open(mirrors(&f).join(".lock")).unwrap();
    l.try_lock().unwrap();
    let count = calls(&f).len();
    let mut pending = remote(&f).arg("false").spawn().unwrap();
    until(|| calls(&f).len() >= count + 2);
    let start = Instant::now();
    signal(pending.id(), libc::SIGINT);
    until(|| pending.try_wait().unwrap().is_some());
    assert_eq!(pending.wait().unwrap().code(), Some(130));
    assert!(start.elapsed() < Duration::from_secs(1));
    drop(l);
    f.write(
        "config",
        &BASE.replace("min_mem_gb=0", "min_mem_gb=100000000"),
    );
    let mut pending = remote(&f).args(["touch", "never"]).spawn().unwrap();
    until(|| f.json(&["status", "--json"])["queues"][1]["running"] == 1);
    signal(pending.id(), libc::SIGINT);
    until(|| pending.try_wait().unwrap().is_some());
    assert_eq!(pending.wait().unwrap().code(), Some(130));
    until(|| records(&f).len() == 2);
    assert!(
        records(&f)
            .iter()
            .any(|v| v["exit"] == 143 && v["outcome"] == "refused-prepare")
    )
}
#[test]
fn cargo_preparation_and_failed_measurements() {
    let f = fixture();
    f.write("work/rust-toolchain", "stable");
    f.script("bin/rustc", "#!/bin/sh\necho 'rustc 1.89.0'\n");
    f.script(
        "bin/cargo",
        r#"#!/bin/sh
echo "$@" >> "$HOME/cargo-calls"
case "$1" in
--version) echo 'cargo 1.89.0';;
fetch) exit 7;;
metadata) echo 'failed to download a required package' >&2; exit 101;;
*) exit 42;;
esac
"#,
    );
    let o = expect(remote(&f).args(["cargo", "test"]), 42);
    assert!(String::from_utf8_lossy(&o.stderr).contains("fetch failed"));
    expect(
        remote(&f).args([
            "cargo",
            "test",
            "--offline",
            "--target",
            "target-name",
            "-F",
            "x",
        ]),
        69,
    );
    let calls = fs::read_to_string(f.path("home/cargo-calls")).unwrap();
    assert_eq!(calls.matches("fetch").count(), 1);
    assert!(
        calls.contains("metadata --offline --format-version 1 --filter-platform target-name -F x")
    );
    f.script("bin/rustc", "#!/bin/sh\nexit 1\n");
    expect(remote(&f).args(["cargo", "test"]), 69);
    f.script("bin/du", "#!/bin/sh\necho malformed\n");
    expect(remote(&f).arg("true"), 75);
}
#[test]
fn rejects_internal_bad_frames_and_destinations() {
    use std::io::Write;
    let f = fixture();
    for (bytes, code) in [
        (vec![255; 4], 2),
        (vec![0, 0, 0, 0], 2),
        (vec![0, 0, 0, 1, 255], 2),
        (vec![0, 0, 0, 3, b'{'], 75),
    ] {
        let mut c = f
            .cmd()
            .args(["--remote-run", "run"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(&bytes).unwrap();
        assert_eq!(c.wait().unwrap().code(), Some(code))
    }
    for x in [
        "--sender",
        "--files-from=foo",
        "--inplace",
        "--copy-dest=elsewhere",
    ] {
        f.run(
            &[
                "--remote-run",
                "receive",
                "base",
                "test-0000000000000000",
                "00000000000000000000000000000000",
                "00000000000000000000000000000000",
                "--server",
                "-logtprcRe.iLsfxCIvu",
                "--safe-links",
                x,
                ".",
                "partial",
            ],
            2,
        );
    }
    assert!(!f.path("home/base").exists());
    assert!(!f.path("queue").exists())
}

#[test]
fn local_status_skips_transport_and_remote_probe_has_deadline() {
    let f = fixture();
    f.script(
        "bin/ssh",
        "#!/bin/sh\ntouch \"$HOME/contacted\"\nexec sleep 30\n",
    );
    f.run(&["status", "--local", "--all"], 0);
    expect(f.cmd().env("BUILDQ_REMOTE", "1").arg("status"), 0);
    assert!(!f.path("home/contacted").exists());
    let now = Instant::now();
    let rows = f.json(&["status", "--json"]);
    assert_eq!(rows["queues"][1]["error"], "SSH timeout");
    assert!((7.9..10.).contains(&now.elapsed().as_secs_f64()));
    assert!(!f.path("queue").exists() && !f.path("home/buildq-remote").exists());
}
#[test]
fn pipe_tail_cannot_be_extended_by_a_writer() {
    let f = fixture();
    let code = r#"import os,time
if os.fork()==0:
    os.setsid()
    with open(os.path.expanduser('~/writer'),'w') as out: out.write(str(os.getpid()))
    try:
        for i in range(5000):
            os.write(1,b'x'*512)
            time.sleep(.002)
    except BrokenPipeError: pass
    open(os.path.expanduser('~/closed'),'w').close()
"#;
    let start = Instant::now();
    let o = expect(remote(&f).args(["python3", "-c", code]), 0);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(o.stdout.len() >= 512);
    f.wait("home/closed");
    assert_eq!(records(&f)[0]["output_truncated"], true);
    expect(remote(&f).arg("true"), 0);
    assert_eq!(records(&f).len(), 2)
}
#[test]
fn eof_during_fetch_releases_generation() {
    let f = fixture();
    f.write("work/rust-toolchain", "stable");
    f.script("bin/rustc", "#!/bin/sh\necho 'rustc 1.89.0'\n");
    f.script(
        "bin/cargo",
        r#"#!/bin/sh
case "$1" in
--version) echo 'cargo 1.89.0';;
fetch) touch "$HOME/in-fetch"; exec sleep 30;;
*) touch "$HOME/unexpected";;
esac
"#,
    );
    let mut child = remote(&f).args(["cargo", "check"]).spawn().unwrap();
    f.wait("home/in-fetch");
    child.kill().unwrap();
    child.wait().unwrap();
    until(|| !records(&f).is_empty());
    assert_eq!(records(&f)[0]["outcome"], "refused-prepare");
    assert_eq!(records(&f)[0]["exit"], 143);
    assert!(!f.path("home/unexpected").exists());
    until(|| {
        mirrors(&f)
            .join("generations")
            .read_dir()
            .unwrap()
            .next()
            .is_none()
    });
}

// APFS rejects non-UTF-8 path components with EILSEQ before buildq runs.
#[cfg(target_os = "linux")]
#[test]
fn invalid_relative_cwd_never_contacts_host() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let f = fixture();
    let child = f.path("work").join(OsStr::from_bytes(b"raw-\xff"));
    fs::create_dir(&child).unwrap();
    f.write("config", &BASE.replace("'cwd'", "'git-worktree'"));
    f.script("bin/git", "#!/bin/sh\ncd ..; pwd\n");
    let out = expect(remote(&f).current_dir(child).arg("true"), 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("non-UTF-8"));
    assert!(!f.path("home/calls").exists());
}

#[test]
fn recovery_retains_generation_after_supervisor_and_helper_leader_die() {
    let f = fixture();
    f.write("work/rust-toolchain", "stable");
    f.script("bin/rustc", "#!/bin/sh\necho 'rustc 1.89.0'\n");
    f.script(
        "bin/cargo",
        r#"#!/usr/bin/env python3
import json, os, pathlib, signal, sys, time
home=pathlib.Path.home()
g=pathlib.Path.cwd().parents[1]
owner=json.loads((g/"owner.json").read_bytes())
assert owner["holder"]["pid"]==os.getppid()
assert os.getpid()==os.getpgrp()
assert any(p["pid"]==os.getpid() and p["start"] is not None for p in owner["helpers"])
if sys.argv[1]=="--version":
    print("cargo 1.89.0")
    sys.exit()
assert sys.argv[1]=="fetch"
(home/"generation").write_text(str(g))
if os.fork()==0:
    for fd in (0,1,2): os.close(fd)
    (home/"member").touch()
    for _ in range(1500):
        if (home/"release").exists(): break
        time.sleep(.02)
    os._exit(0)
# Only kill our own supervisor, after verifying the owner and parent PID.
supervisor=owner["holder"]["pid"]
assert supervisor>1 and supervisor==os.getppid()
os.kill(supervisor,signal.SIGKILL)
"#,
    );
    expect(remote(&f).args(["cargo", "check"]), 75);
    f.wait("home/member");
    let g = std::path::PathBuf::from(fs::read_to_string(f.path("home/generation")).unwrap());
    let owner: serde_json::Value =
        serde_json::from_slice(&fs::read(g.join("owner.json")).unwrap()).unwrap();
    assert_eq!(owner["phase"], "running");
    let leader = owner["helpers"][0]["pid"].as_i64().unwrap() as i32;
    assert!(leader > 1);
    until(|| unsafe { libc::kill(leader, 0) } != 0);
    assert_eq!(unsafe { libc::kill(-leader, 0) }, 0);
    expect(remote(&f).arg("true"), 0);
    assert!(
        g.join("input/work").exists(),
        "live helper group lost its input"
    );
    f.write("home/release", "");
    until(|| unsafe { libc::kill(-leader, 0) } != 0);
    expect(remote(&f).arg("true"), 0);
    assert!(!g.exists());
}

#[test]
fn streaming_preserves_inherited_status_flags_while_running() {
    use std::os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::UnixStream,
    };
    let f = fixture();
    let (_r1, out) = UnixStream::pair().unwrap();
    let (_r2, err) = UnixStream::pair().unwrap();
    let mask = libc::O_NONBLOCK | libc::O_APPEND | libc::O_ACCMODE;
    let flags = || {
        [&out, &err].map(|s| {
            let raw = unsafe { libc::fcntl(s.as_raw_fd(), libc::F_GETFL) };
            assert!(
                raw >= 0,
                "fcntl(F_GETFL) failed: {}",
                std::io::Error::last_os_error()
            );
            raw & mask
        })
    };
    let before = flags();
    let mut c = remote(&f).env("CHECK_FLAGS","1")
        .args(["sh","-c",r#"touch "$HOME/running"; while [ ! -e "$HOME/go" ]; do sleep .05; done; echo out; echo err >&2"#])
        .stdout(OwnedFd::from(out.try_clone().unwrap()))
        .stderr(OwnedFd::from(err.try_clone().unwrap()))
        .spawn().unwrap();
    until(|| fs::read(f.path("home/flags")).is_ok_and(|v| !v.is_empty()));
    let during = flags();
    f.write("home/go", "");
    assert!(c.wait().unwrap().success());
    let [initial, active]: [Vec<i32>; 2] =
        serde_json::from_slice(&fs::read(f.path("home/flags")).unwrap()).unwrap();
    assert_eq!(initial, active);
    assert_eq!(before, during);
    assert_eq!(before, flags());
}
#[test]
fn stalled_output_does_not_trap_the_relay() {
    let f = fixture();
    let mut child = remote(&f)
        .args(["python3", "-c", "import os; os.write(1,b'x'*(400*1024))"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Keep the reader alive without draining it through the entire tail deadline.
    let _reader = child.stdout.take().unwrap();
    until(|| child.try_wait().unwrap().is_some());
    assert_eq!(child.wait().unwrap().code(), Some(75));
}

// Force sustained backpressure before the command can exit. Verify the
// healthy stream still carries bytes emitted after the last blocked write.
const FLOOD: &str = r#"import sys
stream, other = sys.stdout.buffer, sys.stderr.buffer
if sys.argv[1] == 'stderr':
    stream, other = other, stream
for _ in range(128):
    stream.write(b'x' * 32768)
stream.flush()
other.write(b'finished writing\n')
"#;

#[test]
fn sustained_stall_drops_only_the_blocked_sink() {
    for stalled in ["stdout", "stderr"] {
        let f = fixture();
        let mut child = remote(&f)
            .args(["python3", "-c", FLOOD, stalled])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Do not drain either pipe until exit. The healthy stream contains
        // only diagnostics and the small completion marker.
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let exited = child.try_wait().unwrap().is_some();
        let out = child.wait_with_output().unwrap();
        assert!(exited, "{stalled} backpressure prevented exit");
        assert_eq!(out.status.code(), Some(75));
        assert_eq!(records(&f)[0]["exit"], 0);
        if stalled == "stdout" {
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains("finished writing"), "{err}");
            assert!(err.contains("stdout stalled"), "{err}");
        } else {
            assert_eq!(out.stdout, b"finished writing\n");
        }
    }
}

#[test]
fn sustained_ssh_stall_does_not_block_the_remote_command() {
    let f = fixture();
    let out = expect(
        remote(&f)
            .env("STALL_FRAMES", "1")
            .args(["python3", "-c", FLOOD, "stdout"]),
        75,
    );
    assert!(!f.path("home/frame-timeout").exists());
    assert!(String::from_utf8_lossy(&out.stderr).contains("remote output transport blocked"));
    let log = records(&f);
    assert_eq!(log[0]["exit"], 0);
    assert_eq!(log[0]["output_truncated"], true);
}

#[test]
fn reservation_collision_never_replaces_an_existing_directory() {
    use std::{io::Write, os::unix::fs::MetadataExt};
    let f = fixture();
    expect(remote(&f).env("BAD_FRAME", "1").arg("true"), 75);
    let parent = mirrors(&f).join("generations");
    let g = parent.read_dir().unwrap().next().unwrap().unwrap().path();
    let owner: serde_json::Value =
        serde_json::from_slice(&fs::read(g.join("owner.json")).unwrap()).unwrap();
    let mut plan = owner["plan"].clone();
    let nonce = "a".repeat(32);
    plan["nonce"] = nonce.clone().into();
    // Disable the accounting scan to exercise the actual exclusive rename.
    plan["policy"]["max_base_gb"] = 0.into();
    let existing = parent.join(&nonce);
    fs::create_dir(&existing).unwrap();
    let ino = existing.metadata().unwrap().ino();
    let data = serde_json::to_vec(&plan).unwrap();
    let mut c = f
        .cmd()
        .args(["--remote-run", "reserve"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = c.stdin.take().unwrap();
    input.write_all(&(data.len() as u32).to_be_bytes()).unwrap();
    input.write_all(&data).unwrap();
    let out = c.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("File exists"),
        "{out:?}"
    );
    assert_eq!(existing.metadata().unwrap().ino(), ino);
    assert!(existing.read_dir().unwrap().next().is_none());
    assert!(!parent.join(format!(".reserve-{nonce}")).exists());
}
#[test]
fn sweep_tolerates_interrupted_publication_and_read_only_trees() {
    use std::os::unix::fs::DirBuilderExt;
    let f = fixture();
    expect(remote(&f).arg("true"), 0);
    let parent = mirrors(&f).join("generations");
    let pending = parent.join(format!(".reserve-{}", "a".repeat(32)));
    let ambiguous = parent.join(format!(".reserve-{}", "b".repeat(32)));
    let trash = parent.join(format!(".trash-{}", "c".repeat(32)));
    for d in [&pending, &ambiguous, &trash] {
        fs::DirBuilder::new().mode(0o700).create(d).unwrap();
        fs::write(d.join("lease"), "").unwrap();
    }
    fs::write(pending.join(format!(".{}.tmp", "1".repeat(32))), "partial").unwrap();
    fs::write(ambiguous.join("private"), "untouched").unwrap();
    fs::create_dir_all(f.path("work/dir/sub")).unwrap();
    f.write("work/dir/sub/file", "data");
    f.chmod("work/dir/sub", 0o555);
    f.chmod("work/dir", 0o555);
    let out = remote(&f).args(["cat", "dir/sub/file"]).output().unwrap();
    f.chmod("work/dir", 0o755);
    f.chmod("work/dir/sub", 0o755);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"data");
    assert!(!pending.exists() && !trash.exists());
    assert_eq!(fs::read(ambiguous.join("private")).unwrap(), b"untouched");
    assert_eq!(parent.read_dir().unwrap().count(), 1);
}
#[test]
fn interrupted_phases_require_unambiguous_receiver_state() {
    let f = fixture();
    for phase in ["prereceiver", "verified", "receiving"] {
        expect(remote(&f).env("BAD_FRAME", "1").arg("true"), 75);
        let parent = mirrors(&f).join("generations");
        let g = parent.read_dir().unwrap().next().unwrap().unwrap().path();
        let file = g.join("owner.json");
        let mut owner: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        owner["phase"] = phase.into();
        owner["time"] = 0.into();
        assert_eq!(owner["receiver"], serde_json::Value::Null);
        fs::write(&file, serde_json::to_vec(&owner).unwrap()).unwrap();
        expect(remote(&f).arg("true"), 0);
        assert_eq!(g.exists(), phase == "receiving", "{phase}");
    }
}

#[test]
fn failed_bootstraps_and_unstarted_uploads_leave_no_private_files() {
    let f = fixture();
    let cfg = BASE.replace("'path'", "'auto'");
    f.write("config", &cfg);
    let bin = f.path("home/buildq-remote/.bin");
    expect(remote(&f).env("FAIL_PUBLISH", "1").arg("true"), 69);
    assert_eq!(bin.read_dir().unwrap().count(), 0);
    f.write(
        "config",
        &cfg.replace("max_base_gb=2", "max_base_gb=0.000001"),
    );
    expect(remote(&f).arg("true"), 75);
    assert!(bin.join("buildq").is_file());
    assert_eq!(bin.read_dir().unwrap().count(), 1);
    f.write("config", &cfg);
    expect(remote(&f).env("FAIL_PRE_RECEIVER", "1").arg("true"), 75);
    assert_eq!(
        mirrors(&f).join("generations").read_dir().unwrap().count(),
        0
    );
    assert!(bin.join("buildq").is_file());
    assert_eq!(bin.read_dir().unwrap().count(), 1);
    // No job reached admission, so read-only status reports a missing queue.
    let rows = f.json(&["status", "--json"]);
    assert!(
        rows["queues"][1]["path"]
            .as_str()
            .unwrap()
            .ends_with("/.queue")
    );
    assert_eq!(rows["queues"][1]["readable"], false);
    assert!(!f.path("home/buildq-remote/.queue").exists());
}

#[test]
fn abandonment_requires_the_unused_claim_and_a_free_lease() {
    use std::io::Write;
    let f = fixture();
    expect(remote(&f).env("BAD_FRAME", "1").arg("true"), 75);
    let parent = mirrors(&f).join("generations");
    let g = parent.read_dir().unwrap().next().unwrap().unwrap().path();
    let owner: serde_json::Value =
        serde_json::from_slice(&fs::read(g.join("owner.json")).unwrap()).unwrap();
    let claim = owner["claim"].as_str().unwrap();
    let abandon = |token: &str| {
        let data = serde_json::to_vec(&(
            "buildq-remote",
            &owner["plan"]["key"],
            &owner["plan"]["nonce"],
            token,
        ))
        .unwrap();
        let mut c = f
            .cmd()
            .args(["--remote-run", "abandon"])
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut input = c.stdin.take().unwrap();
        input.write_all(&(data.len() as u32).to_be_bytes()).unwrap();
        input.write_all(&data).unwrap();
        c.wait().unwrap().code()
    };
    assert_eq!(abandon(&"0".repeat(32)), Some(75));
    let lease = fs::File::open(g.join("lease")).unwrap();
    lease.try_lock().unwrap();
    assert_eq!(abandon(claim), Some(75));
    assert!(g.exists());
    drop(lease);
    assert_eq!(abandon(claim), Some(0));
    assert!(!g.exists());
}

#[test]
fn failed_reap_metadata_preserves_output_status_and_history() {
    for code in [0, 37] {
        let f = fixture();
        // Force the atomic rename to fail even when running as root. The
        // detached writer emits the last bytes after the leader exits.
        let script = r#"import os, pathlib, sys, time
owner=pathlib.Path.cwd().parents[1]/"owner.json"
owner.rename(owner.with_suffix(".prior"))
owner.mkdir()
if os.fork() == 0:
    os.setsid()
    time.sleep(.08)
    os.write(1,b"tail\n")
    os._exit(0)
sys.exit(int(sys.argv[1]))
"#;
        let result = expect(
            remote(&f).args(["python3", "-c", script, &code.to_string()]),
            code,
        );
        assert_eq!(result.stdout, b"tail\n");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains("could not update generation metadata after reaping"),
            "{stderr}"
        );
        assert_eq!(records(&f)[0]["exit"], code);
    }
}

#[test]
fn competing_writer_saturating_stderr_cannot_hold_up_completion() {
    use std::{
        io::Write,
        os::{fd::OwnedFd, unix::net::UnixStream},
    };
    let f = fixture();
    let (_reader, writer) = UnixStream::pair().unwrap();
    let script = r#"touch "$HOME/started"
while [ ! -e "$HOME/release" ]; do sleep .02; done
echo last-line >&2
exit 23"#;
    let mut c = remote(&f)
        .args(["sh", "-c", script])
        .stderr(OwnedFd::from(writer.try_clone().unwrap()))
        .spawn()
        .unwrap();
    f.wait("home/started");
    // Fill the shared stream while the remote job is paused, then restore
    // blocking mode before releasing it. Darwin's AF_UNIX send() ignores
    // MSG_DONTWAIT once the buffer is full.
    writer.set_nonblocking(true).unwrap();
    for chunk in [&[0u8; 4096][..], &[0u8; 64][..], &[0u8; 1][..]] {
        loop {
            match (&writer).write(chunk) {
                Ok(n) => assert!(n > 0),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
    }
    writer.set_nonblocking(false).unwrap();
    let start = Instant::now();
    f.write("home/release", "");
    until(|| c.try_wait().unwrap().is_some());
    assert!(start.elapsed() < Duration::from_secs(4));
    assert_eq!(c.wait().unwrap().code(), Some(75));
    assert_eq!(records(&f)[0]["exit"], 23);
}

#[test]
fn relay_acknowledges_all_batches_before_returning() {
    let f = fixture();
    let script = "import sys\nfor i in range(256):\n sys.stdout.buffer.write(bytes([i])*8192)\n sys.stderr.buffer.write(b'y'*8192)";
    let out = expect(remote(&f).args(["python3", "-c", script]), 0);
    assert_eq!(out.stdout.len(), 256 * 8192);
    for (i, chunk) in out.stdout.as_chunks::<8192>().0.iter().enumerate() {
        assert!(chunk.iter().all(|&b| b == i as u8));
    }
    assert!(out.stderr.ends_with(&vec![b'y'; 256 * 8192]));
}
