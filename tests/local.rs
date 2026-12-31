mod common;
use common::*;
use std::{
    ffi::OsStr,
    fs::{self, File},
    os::unix::ffi::OsStrExt,
    process::Stdio,
    time::Instant,
};

#[test]
fn cli_precedes_state() {
    let f = Fixture::new();
    for a in [
        "--bad",
        "wait 1 2",
        "cancel 1 2",
        "status --all --fast",
        "--lane ../x true",
        "--fast --remote p true",
        "--",
        "cancel",
        "logs --last -1",
        "cargo test a b",
        "--remote p cargo +stable t foo bar",
    ] {
        f.run(&a.split_whitespace().collect::<Vec<_>>(), 2);
    }
    for a in ["wait --help", "--help", "--version", "logs --help"] {
        assert!(
            !f.run(&a.split_whitespace().collect::<Vec<_>>(), 0)
                .stdout
                .is_empty()
        )
    }
    assert!(!f.path("queue").exists());
    f.script("bin/-x", "#!/bin/sh\nexit 42\n");
    f.run(&["-x"], 2);
    f.run(&["--", "-x"], 42);
    f.script("bin/status", "#!/bin/sh\nexit 255\n");
    f.run(&["--", "status"], 255);
}
#[test]
fn bytes_and_exec() {
    let f = Fixture::new();
    let raw = b"\x80\\udcff\n\xff";
    let o = expect(
        f.cmd()
            .args(["--", "printf", "%s"])
            .arg(OsStr::from_bytes(raw)),
        0,
    );
    assert_eq!(o.stdout, raw);
    let log = f.json(&["logs", "--json"]);
    assert_eq!(log[0]["command_bytes"][2], serde_json::json!(raw));
    f.script("bin/plain", "touch surprise\n");
    f.write("bin/denied", "x");
    for (prog, rc) in [("missing", 127), ("plain", 1), ("denied", 126)] {
        f.run(&[prog], rc);
        f.run(&[BIN, "--", prog], rc);
    }
    assert!(!f.path("work/surprise").exists());
    f.script("work/denied", "#!/bin/sh\nexit 24\n");
    expect(
        f.cmd()
            .arg("denied")
            .env("PATH", format!("{}/bin:", f.0.display())),
        24,
    );
    f.run(&["sh", "-c", "kill -TERM $$"], 143);
    assert_eq!(f.json(&["logs", "--json"]).as_array().unwrap().len(), 9);
}
#[test]
fn disk_and_read_only() {
    let f = Fixture::new();
    expect(
        f.cmd()
            .env("CARGO_TARGET_DIR", "absent/target")
            .env("BUILDQ_MIN_FREE_GB", "1e12")
            .args(["touch", "ran"]),
        75,
    );
    assert!(!f.path("work/ran").exists() && !f.path("work/absent").exists());
    assert_eq!(f.json(&["logs", "--json"])[0]["outcome"], "refused-disk");
    f.write("queue/debris.job", "garbage");
    f.chmod("queue", 0o555);
    let before = f.path("queue").metadata().unwrap().modified().unwrap();
    let q = f.status();
    assert_eq!(q["running"], 0);
    assert!(f.path("queue/debris.job").exists());
    assert_eq!(
        before,
        f.path("queue").metadata().unwrap().modified().unwrap()
    );
    assert!(!f.path("runtime/queue").exists());
    f.chmod("queue", 0o700);
    fs::remove_file(f.path("queue/queue.lock")).unwrap();
    assert_eq!(f.status()["readable"], false);
    assert!(!f.path("queue/queue.lock").exists());
    f.run(&["true"], 0);
    assert!(!f.path("queue/debris.job").exists());
}
const ONE: &str = "00000000000000000001-py.job";
fn lock(f: &Fixture, n: &str, marker: &str) -> File {
    let path = f.path("queue").join(n);
    fs::write(
        &path,
        format!("{{\"command\":\"sleep\",\"directory\":\".\",\"pid\":1}}\n{marker}"),
    )
    .unwrap();
    let file = File::open(path).unwrap();
    file.try_lock().unwrap();
    file
}
#[test]
fn fail_closed_even_for_nested_and_waiting() {
    let f = Fixture::new();
    f.run(&["true"], 0);
    let head = lock(&f, ONE, "running\n");
    let mut waiting = f.cmd().args(["touch", "ran"]).spawn().unwrap();
    until(|| f.status()["waiting"] == 1);
    for n in [
        "1-old.job",
        "word.job",
        "100000000000000000001-s.job",
        "00000000000000000001-second.job",
        "00000000000000000000-zero.job",
        "00000000000000000003-x.job",
    ] {
        let bad = lock(&f, n, "running\n");
        let q = f.status();
        assert!(q["admission_error"].is_string());
        assert!(q["jobs"].as_array().unwrap().len() >= 2);
        expect(
            f.cmd().env("BUILDQ_ACTIVE_JOB", ONE).args(["touch", "ran"]),
            1,
        );
        f.run(&["true"], 1);
        if n == "1-old.job" {
            assert_eq!(waiting.wait().unwrap().code(), Some(1))
        }
        drop(bad);
    }
    assert_eq!(waiting.wait().unwrap().code(), Some(1));
    drop(head);
    assert!(!f.path("work/ran").exists());
    f.run(&["true"], 0);
    assert!(
        f.json(&["logs", "--json"])
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["outcome"] == "aborted")
    );
}
#[test]
fn interrupt_stalled_guard() {
    let f = Fixture::new();
    f.run(&["true"], 0);
    let l = File::open(f.path("queue/queue.lock")).unwrap();
    l.try_lock().unwrap();
    for (a, s) in [
        (vec!["status", "--local"], libc::SIGINT),
        (vec!["true"], libc::SIGTERM),
    ] {
        let mut c = f.cmd().args(a).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let start = Instant::now();
        signal(c.id(), s);
        until(|| c.try_wait().unwrap().is_some());
        assert_eq!(c.wait().unwrap().code(), Some(128 + s));
        assert!(start.elapsed().as_secs() < 1);
    }
}
#[test]
fn lanes_wait_and_cancel() {
    let f = Fixture::new();
    let head = f
        .cmd()
        .args([
            "sh",
            "-c",
            "touch ready; while ! test -e go; do sleep .05; done",
        ])
        .spawn()
        .unwrap();
    f.wait("work/ready");
    let mut wait = f.cmd().args(["wait", "."]).spawn().unwrap();
    let fast = f
        .cmd()
        .args([
            "--light",
            "sh",
            "-c",
            "touch fast; while ! test -e go; do sleep .05; done",
        ])
        .spawn()
        .unwrap();
    f.wait("work/fast");
    f.run(&["--lane", "link", "true"], 0);
    let mut children = vec![];
    for opt in ["--check", "--fast"] {
        children.push(f.cmd().args([opt, "true"]).spawn().unwrap())
    }
    until(|| f.json(&["status", "--local", "--all", "--json"])["queues"][1]["waiting"] == 2);
    let mut c = f.cmd().args(["touch", "never"]).spawn().unwrap();
    until(|| f.status()["waiting"] == 1);
    f.run(&["cancel", &c.id().to_string()], 0);
    assert_eq!(c.wait().unwrap().code(), Some(143));
    assert!(!f.path("work/never").exists());
    assert!(wait.try_wait().unwrap().is_none());
    f.write("work/go", "");
    for mut c in [head, fast, wait].into_iter().chain(children) {
        assert!(c.wait().unwrap().success())
    }
    assert_eq!(
        f.json(&["logs", "--last", "0", "--json"]),
        serde_json::json!([])
    );
    f.run(&["cancel", "1"], 1);
    f.run(&["wait"], 0);
}
#[test]
fn detached_owner_and_group_escalation() {
    let f = Fixture::new();
    let mut c = f
        .cmd()
        .args([
            "sh",
            "-c",
            "trap 'exit 0' TERM; sh -c 'trap \"\" TERM; echo $$ > worker; exec sleep 40' & wait",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    f.wait("work/worker");
    let pid: i32 = fs::read_to_string(f.path("work/worker"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    c.kill().unwrap();
    c.wait().unwrap();
    assert_eq!(f.status()["running"], 1);
    let mut next = f.cmd().args(["touch", "done"]).spawn().unwrap();
    until(|| f.status()["waiting"] == 1);
    let t = Instant::now();
    f.run(&["cancel", "1"], 0);
    f.wait("work/done");
    assert!(next.wait().unwrap().success());
    assert!(t.elapsed().as_secs() >= 5);
    until(||unsafe{libc::kill(pid,0)!=0}||fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|v|v.contains(") Z ")));
    let logs = f.json(&["logs", "--json"]);
    assert_eq!(logs.as_array().unwrap().len(), 2);
    assert_eq!(logs[1]["exit"], 143);
}
#[test]
fn fallback() {
    let f = Fixture::new();
    f.write("queue", "blocked");
    f.run(&["true"], 0);
    assert!(f.path("runtime/queue/queue.lock").exists());
    assert_eq!(f.status()["readable"], false);
    f.write("runtime/queue-fast", "blocked");
    expect(
        f.cmd()
            .env("BUILDQ_STATE", f.path("queue/sub"))
            .args(["--fast", "true"]),
        0,
    );
    assert!(f.path("runtime/sub-fast/queue.lock").exists());
}

#[test]
fn sparse_tickets_limits_and_reused_identity() {
    let f = Fixture::new();
    f.run(&["true"], 0);
    let max = lock(&f, "99999999999999999999-legacy.job", "");
    assert_eq!(
        f.status()["jobs"][0]["id"].to_string(),
        "99999999999999999999"
    );
    f.run(&["true"], 1);
    drop(max);
    let mut bystander = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let name = "00000000000000000002-identity";
    for rust in [false, true] {
        let file = format!("queue/{name}.job");
        let pid = bystander.id();
        f.write(&file,&format!("{{\"command\":\"true\",\"directory\":\".\",\"pid\":{pid},\"pid_start\":1,\"cancel_v1\":{rust}}}\nrunning\n"));
        let l = File::open(f.path(&file)).unwrap();
        l.try_lock().unwrap();
        let m = l.metadata().unwrap();
        use std::os::unix::fs::MetadataExt;
        f.write(
            &format!("queue/{name}.owner"),
            &format!(
                "{{\"pid\":{pid},\"start\":1,\"ticket\":\"{name}.job\",\"dev\":{},\"ino\":{}}}",
                m.dev(),
                m.ino()
            ),
        );
        f.run(&["cancel", "2"], if rust { 0 } else { 1 });
        assert!(bystander.try_wait().unwrap().is_none());
        assert_eq!(f.path(&format!("queue/{name}.cancel")).exists(), rust);
        l.unlock().unwrap();
        drop(l);
    }
    bystander.kill().unwrap();
    bystander.wait().unwrap();
    f.run(&["true"], 0);
    assert!(!f.path(&format!("queue/{name}.owner")).exists());
}
#[test]
fn history_ties_and_damage() {
    let f = Fixture::new();
    fs::create_dir_all(f.path("queue/logs")).unwrap();
    for id in [1, 2] {
        f.write(&format!("queue/logs/{id}.json"),&format!("{{\"id\":{id},\"exit\":0,\"ended\":10,\"started\":null,\"queued\":null,\"outcome\":\"finished\",\"directory\":\".\",\"command\":[\"true\"]}}"));
    }
    f.write("queue/logs/.pending.tmp", "partial");
    assert_eq!(f.json(&["logs", "--last", "1", "--json"])[0]["id"], 2);
    f.write("queue/logs/broken.json", "partial");
    let out = f.run(&["logs", "--json"], 1);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 2);
}
#[test]
fn priority_session_and_fds() {
    let f = Fixture::new();
    // Default invocation must enforce at least the nice-10 floor.
    f.run(
        &[
            "--",
            "python3",
            "-c",
            "import os; p=os.getpriority(os.PRIO_PROCESS, 0); assert p>=10, p",
        ],
        0,
    );
    // Use getpriority() directly: Darwin's nice(0) returns 0 on success when
    // Python is built without HAVE_BROKEN_NICE, and setpriority() sets an
    // absolute floor even if the test runner starts at a negative nice value.
    let script = r#"import os
assert os.getsid(0)==os.getpgrp()==os.getpid()
p=os.getpriority(os.PRIO_PROCESS, 0)
assert p>=15, p
if os.path.isdir('/proc/self/fd'):
    for name in os.listdir('/proc/self/fd'):
        try: link=os.readlink('/proc/self/fd/'+name)
        except OSError: continue
        assert not link.endswith(('.job','queue.lock')), link
"#;
    let launcher = r#"import os, sys
cur=os.getpriority(os.PRIO_PROCESS, 0)
if cur < 15:
    os.setpriority(os.PRIO_PROCESS, 0, 15)
os.execv(sys.argv[1], sys.argv[1:])
"#;
    let mut py = std::process::Command::new("python3");
    f.setup(&mut py);
    expect(
        py.args(["-c", launcher, BIN, "--", "python3", "-c", script]),
        0,
    );
}
#[test]
fn precedence_and_fixed_deadline() {
    let f = Fixture::new();
    let mut job = f
        .cmd()
        .args([
            "sh",
            "-c",
            "trap '' HUP TERM INT; touch ready; exec sleep 30",
        ])
        .spawn()
        .unwrap();
    f.wait("work/ready");
    let start = Instant::now();
    signal(job.id(), libc::SIGHUP);
    std::thread::sleep(std::time::Duration::from_secs(1));
    signal(job.id(), libc::SIGTERM);
    signal(job.id(), libc::SIGINT);
    // Keep sending through the original deadline, only while this child
    // is unreaped. A continuous relay must not starve group escalation.
    while start.elapsed().as_secs_f64() < 6. && job.try_wait().unwrap().is_none() {
        for sig in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
            signal(job.id(), sig)
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(job.wait().unwrap().code(), Some(130));
    assert!(start.elapsed().as_secs_f64() < 5.9);
    assert_eq!(f.json(&["logs", "--json"])[0]["exit"], 130)
}

#[cfg(target_os = "linux")]
#[test]
fn queued_submitter_survives_executable_replacement() {
    use std::process::Command;
    let f = Fixture::new();
    let path = f.path("bin/temporary");
    fs::copy(BIN, &path).unwrap();
    let mut head = f
        .cmd()
        .args([
            "sh",
            "-c",
            "touch ready; while ! test -f go; do sleep .02; done",
        ])
        .spawn()
        .unwrap();
    f.wait("work/ready");
    let mut cmd = Command::new(&path);
    f.setup(&mut cmd);
    let mut waiter = cmd.args(["--", "true"]).spawn().unwrap();
    until(|| f.status()["waiting"] == 1);
    fs::remove_file(&path).unwrap();
    f.write("work/go", "");
    assert!(head.wait().unwrap().success());
    assert!(waiter.wait().unwrap().success());
}

#[test]
fn admission_is_rechecked_in_detached_image() {
    let f = Fixture::new();
    f.run(&["true"], 0);
    // Simulate the submitter at the exact handoff boundary. An injected
    // running non-head owns a real flock before the supervisor reacquires.
    let test = r#"import os, json, fcntl, pathlib, sys, time, subprocess
q=pathlib.Path(os.environ["BUILDQ_STATE"])
head=q/"00000000000000000001-first.job"
bad=q/"00000000000000000002-bad.job"
record=dict(command='touch',argv=['touch','never'],directory=os.getcwd(),pid=os.getpid(),queued=time.time(),cancel_v1=True)
with head.open('x+b') as ticket, bad.open('x+b') as blocker:
    for f in [ticket,blocker]:
        fcntl.flock(f,fcntl.LOCK_EX|fcntl.LOCK_NB)
        f.write(json.dumps(record).encode()+b'\n')
        f.flush()
    blocker.write(b'running\n')
    blocker.flush()
    d=os.open(q,os.O_DIRECTORY|os.O_RDONLY)
    args=[sys.argv[1],'--supervise',str(ticket.fileno()),str(d),head.name,str(q),'main','0']
    p=subprocess.run(args,pass_fds=(ticket.fileno(),d),start_new_session=True,timeout=4)
    assert p.returncode==1
    assert b'running' not in head.read_bytes()
    assert bad.exists()
    log=json.loads((q/'logs'/(head.stem+'.json')).read_bytes())
    assert log['outcome']=='aborted' and log['started'] is None
"#;
    let mut py = std::process::Command::new("python3");
    f.setup(&mut py);
    expect(py.args(["-c", test, BIN]), 0);
    assert!(!f.path("work/never").exists());
}
#[test]
fn safe_uid_parent_and_failed_persistence() {
    let f = Fixture::new();
    f.write("blocked", "");
    f.write("runtime/blocked", "");
    let parent = format!("tmp/buildq-{}", unsafe { libc::getuid() });
    fs::create_dir(f.path(&parent)).unwrap();
    f.chmod(&parent, 0o755);
    let cmd = || {
        let mut c = f.cmd();
        c.env("BUILDQ_STATE", f.path("blocked"));
        c
    };
    let first = expect(cmd().arg("true"), 0);
    let msg = String::from_utf8_lossy(&first.stderr);
    assert!(msg.contains("isolated") && msg.contains("BUILDQ_STATE"));
    assert!(f.path(&format!("{parent}/blocked/queue.lock")).is_file());
    f.chmod(&parent, 0o777);
    assert!(!cmd().arg("true").status().unwrap().success());
    f.chmod(&parent, 0o755);
    fs::create_dir(f.path("queue")).unwrap();
    f.write("queue/logs", "blocked");
    let o = f.run(&["sh", "-c", "exit 42"], 42);
    assert!(String::from_utf8_lossy(&o.stderr).contains("cannot persist"));
}
#[test]
fn direct_argv_and_streams() {
    use std::io::Write;
    let f = Fixture::new();
    let mut c = f
        .cmd()
        .env("MARKER", "inherited")
        .args([
            "--",
            "sh",
            "-c",
            "printf '%s\\n' \"$PWD\" \"$MARKER\" \"$@\"; cat; printf separate >&2",
            "prog",
            "--",
            "",
            "a\nb",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(b"stdin").unwrap();
    let o = c.wait_with_output().unwrap();
    assert!(o.status.success());
    assert_eq!(
        String::from_utf8(o.stdout).unwrap(),
        format!("{}\ninherited\n--\n\na\nb\nstdin", f.path("work").display())
    );
    assert_eq!(o.stderr, b"separate");
}

#[test]
fn reject_invented_inherited_descriptors_and_invalid_records() {
    let f = Fixture::new();
    f.run(&["true"], 0);
    let test = r#"import fcntl,json,os,pathlib,subprocess,sys
q=pathlib.Path(os.environ["BUILDQ_STATE"])
name="00000000000000000001-fixture.job"
with (q/name).open('x+b') as ticket:
    fcntl.flock(ticket,fcntl.LOCK_EX|fcntl.LOCK_NB)
    d=os.open(q,os.O_DIRECTORY|os.O_RDONLY)
    t=ticket.fileno()
    ro=os.open(q/name,os.O_RDONLY)
    r,w=os.pipe()
    lease=os.open(q/"lease",os.O_CREAT|os.O_RDONLY,0o600)
    def identity(fd):
        m=os.fstat(fd)
        return f"{m.st_dev}:{m.st_ino}"
    def run(f,folder,extra=(),expected=2,filename=name):
        args=[sys.argv[1],"--supervise",str(f),str(folder),filename,str(q),"main","0",*map(str,extra)]
        p=subprocess.run(args,pass_fds=(t,d,r,w,ro,lease),start_new_session=True,timeout=3,stderr=subprocess.PIPE)
        assert p.returncode==expected,(args,p)
    for a,b in [(3,4),(t,t),(d,t),(ro,d),(t,r),(r,d),(t,1000000)]:
        if a==t and b==d: continue
        run(a,b)
    run(t,d,filename="00000000000000000001-other.job")
    for extra in [(ro,r),(ro,r,"0:0","0:0"),(ro,w,"0:0","0:0"),(ro,t,"0:0","0:0"),(ro,1000000,"0:0","0:0")]:
        run(t,d,extra)
    run(t,d,(lease,r,identity(t),identity(r)))
    run(t,d,(lease,r,identity(lease),identity(t)))
    run(t,d,(lease,w,identity(lease),identity(w)))
    run(t,d,(lease,lease,identity(lease),identity(lease)))
    for argv in ([],[""]):
        ticket.seek(0)
        ticket.truncate()
        ticket.write(json.dumps(dict(command='true',argv=argv,directory=os.getcwd(),queued=1,cancel_v1=True)).encode()+b'\n')
        ticket.flush()
        run(t,d,expected=1)
p=subprocess.run([sys.argv[1],"--supervise","3","4",name,str(q),"main","0"],start_new_session=True,timeout=3)
assert p.returncode==2
"#;
    let mut py = std::process::Command::new("python3");
    f.setup(&mut py);
    expect(py.args(["-c", test, BIN]), 0);
}

#[test]
fn only_object_tickets_and_normalized_sparse_status() {
    let f = Fixture::new();
    f.run(&["true"], 0);
    let n = "queue/00000000000000000001-legacy.job";
    f.write(n, "[\"true\",null,\".\",null,null,null,null,false]\n");
    let live = File::open(f.path(n)).unwrap();
    live.try_lock().unwrap();
    assert!(f.status()["admission_error"].is_string());
    f.run(&["true"], 1);
    f.write(
        n,
        "{\"command\":\" one   two\\n\\t three \",\"directory\":\".\"}\n",
    );
    let text = f.run(&["status", "--local"], 0);
    assert!(
        String::from_utf8(text.stdout)
            .unwrap()
            .contains("  one two three  in .")
    );
    assert!(f.status()["admission_error"].is_null());
}

#[test]
fn version_and_cli_validation_for_new_flags() {
    let f = Fixture::new();
    let v = String::from_utf8(f.run(&["--version"], 0).stdout).unwrap();
    assert!(v.starts_with("buildq "), "{v}");
    for bad in [
        vec!["--name", "", "true"],
        vec!["--name", "a\nb", "true"],
        vec!["--name", "x", "status"],
        vec!["--remote", "p", "--name", "x", "true"],
        vec!["--name", "x", "--remote", "p", "true"],
        vec!["--max", "0", "true"],
        vec!["--max", "-5", "true"],
        vec!["--max", "999999", "true"],
        vec!["--max", "abc", "true"],
        vec!["--max", "10", "--max", "20", "true"],
        vec!["--remote", "p", "--max", "10", "true"],
        vec!["--exclusive", "--exclusive", "true"],
        vec!["--remote", "p", "--exclusive", "true"],
        vec!["--exclusive", "status"],
        vec!["--no-pause", "--no-pause", "true"],
        vec!["--remote", "p", "--no-pause", "true"],
        vec!["--no-pause", "status"],
    ] {
        f.run(&bad, 2);
    }
    assert!(!f.path("queue").exists());
}

#[test]
fn named_jobs_wait_and_cancel() {
    let f = Fixture::new();
    let mut head = f
        .cmd()
        .args([
            "--name",
            "walk: door film",
            "--",
            "sh",
            "-c",
            "touch ready; while ! test -e go; do sleep .05; done",
        ])
        .spawn()
        .unwrap();
    f.wait("work/ready");

    let text = String::from_utf8(f.run(&["status", "--local"], 0).stdout).unwrap();
    assert!(text.contains("[walk: door film]"), "{text}");
    assert_eq!(f.status()["jobs"][0]["name"], "walk: door film");

    let mut wait = f.cmd().args(["wait", "walk: door film"]).spawn().unwrap();
    let mut second = f
        .cmd()
        .args(["--name", "cancel-me", "--", "touch", "never"])
        .spawn()
        .unwrap();
    until(|| f.status()["waiting"] == 1);
    f.run(&["cancel", "cancel-me"], 0);
    assert_eq!(second.wait().unwrap().code(), Some(143));
    assert!(!f.path("work/never").exists());
    assert!(wait.try_wait().unwrap().is_none());

    f.write("work/go", "");
    assert!(head.wait().unwrap().success());
    assert!(wait.wait().unwrap().success());

    let log_text = String::from_utf8(f.run(&["logs", "--last", "2"], 0).stdout).unwrap();
    assert!(log_text.contains("[walk: door film]"), "{log_text}");
    assert!(log_text.contains("[cancel-me]"), "{log_text}");
    let log_json = f.json(&["logs", "--last", "2", "--json"]);
    assert!(
        log_json
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["name"] == "walk: door film")
    );
}

#[test]
fn wait_finds_named_job_in_fast_lane() {
    let f = Fixture::new();
    let mut fast = f
        .cmd()
        .args([
            "--fast",
            "--name",
            "fast-one",
            "--",
            "sh",
            "-c",
            "touch fast; while ! test -e go; do sleep .05; done",
        ])
        .spawn()
        .unwrap();
    f.wait("work/fast");
    let mut wait = f.cmd().args(["wait", "fast-one"]).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert!(
        wait.try_wait().unwrap().is_none(),
        "wait returned before the fast-lane job finished"
    );
    f.write("work/go", "");
    assert!(fast.wait().unwrap().success());
    assert!(wait.wait().unwrap().success());
}

#[test]
fn max_runtime_enforces_timeout() {
    let f = Fixture::new();
    let start = Instant::now();
    f.run(&["--max", "1", "--", "sleep", "30"], 124);
    assert!(start.elapsed().as_secs() < 5);
    let logs = f.json(&["logs", "--last", "1", "--json"]);
    assert_eq!(logs[0]["outcome"], "timed_out");
    assert_eq!(logs[0]["exit"], 124);
}

#[cfg(target_os = "linux")]
#[test]
fn cancel_kills_setsid_descendants() {
    let f = Fixture::new();
    // Exact repro of papercut #145: a grandchild calls setsid() to leave the job's process group.
    let mut job = f
        .cmd()
        .args([
            "--lane",
            "probe",
            "--",
            "sh",
            "-c",
            "setsid sh -c 'echo $$ > escaped; exec sleep 40' & sleep 40 & wait",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    f.wait("work/escaped");
    let escaped_pid: i32 = fs::read_to_string(f.path("work/escaped"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(escaped_pid, 0) }, 0);

    let pid_gone = |pid: i32| {
        let dead = unsafe { libc::kill(pid, 0) != 0 };
        dead || fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|v| v.contains(") Z "))
    };
    f.run(&["cancel", "1", "--lane", "probe"], 0);
    assert_eq!(job.wait().unwrap().code(), Some(143));
    until(|| pid_gone(escaped_pid));
    let logs = f.json(&["logs", "--lane", "probe", "--last", "1", "--json"]);
    assert_eq!(logs[0]["exit"], 143);
    assert!(logs[0].get("survivors").is_none());

    // Variant 2: setsid child also traps SIGTERM and requires 5s SIGKILL escalation.
    let mut stubborn = f
        .cmd()
        .args([
            "--lane",
            "probe",
            "--",
            "sh",
            "-c",
            "setsid sh -c 'trap \"\" TERM; echo $$ > stubborn; exec sleep 40' & sleep 40 & wait",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    f.wait("work/stubborn");
    let stubborn_pid: i32 = fs::read_to_string(f.path("work/stubborn"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    f.run(&["cancel", "1", "--lane", "probe"], 0);
    assert_eq!(stubborn.wait().unwrap().code(), Some(143));
    until(|| pid_gone(stubborn_pid));
}

#[test]
fn exclusive_and_local_config_gates() {
    let f = Fixture::new();
    // 1. Invalid [local] config fails closed before creating state.
    f.write("config", "[local]\nmax_temp_c = 5\n");
    f.chmod("config", 0o600);
    f.run(&["true"], 2);
    assert!(!f.path("queue").exists());

    // 2. exclusive_lanes = ["main"] serializes --fast behind main.
    f.write("config", "[local]\nexclusive_lanes = [\"main\"]\n");
    f.chmod("config", 0o600);
    let mut main_job = f
        .cmd()
        .args([
            "sh",
            "-c",
            "touch main_ready; while ! test -e main_go; do sleep .05; done",
        ])
        .spawn()
        .unwrap();
    f.wait("work/main_ready");
    let fast_job = f
        .cmd()
        .args(["--fast", "--", "touch", "fast_ran"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    until(|| f.json(&["status", "--local", "--all", "--json"])["queues"][1]["gated"] == 1);
    let fast_q = f.json(&["status", "--local", "--all", "--json"])["queues"][1].clone();
    assert_eq!(fast_q["running"], 0);
    assert_eq!(fast_q["jobs"][0]["state"], "gated");
    assert_eq!(fast_q["jobs"][0]["gate"], "lane");
    let status_text = String::from_utf8(f.run(&["status", "--local", "--all"], 0).stdout).unwrap();
    assert!(status_text.contains("gated:lane"), "{status_text}");
    std::thread::sleep(std::time::Duration::from_millis(80));
    assert!(!f.path("work/fast_ran").exists());
    f.write("work/main_go", "");
    assert!(main_job.wait().unwrap().success());
    let fast_out = fast_job.wait_with_output().unwrap();
    assert!(fast_out.status.success());
    let fast_err = String::from_utf8_lossy(&fast_out.stderr);
    assert!(
        fast_err.contains("waits for a gap between exclusive main-lane jobs"),
        "{fast_err}"
    );
    assert!(f.path("work/fast_ran").exists());
    let fast_logs = f.json(&["logs", "--lane", "fast", "--last", "1", "--json"]);
    assert!(
        fast_logs[0]["gated_seconds"].as_f64().unwrap_or(0.0) > 0.0,
        "{fast_logs}"
    );

    // 3. [local] min_mem_gb reports gated:memory, leaves started=null on cancel, and honors cancel.
    f.write("config", "[local]\nmin_mem_gb = 100000000\n");
    f.chmod("config", 0o600);
    let mut mem_job = f.cmd().args(["touch", "never_mem"]).spawn().unwrap();
    until(|| f.status()["gated"] == 1);
    assert_eq!(f.status()["running"], 0);
    assert_eq!(f.status()["jobs"][0]["state"], "gated");
    assert_eq!(f.status()["jobs"][0]["gate"], "memory");
    f.run(&["cancel", &mem_job.id().to_string()], 0);
    assert_eq!(mem_job.wait().unwrap().code(), Some(143));
    assert!(!f.path("work/never_mem").exists());
    let mem_log = f.json(&["logs", "--last", "1", "--json"]);
    assert!(mem_log[0]["started"].is_null(), "{mem_log}");

    // 4. Per-job --exclusive CLI flag serializes without config.toml.
    fs::remove_file(f.path("config")).unwrap();
    let mut ex_job = f
        .cmd()
        .args([
            "--exclusive",
            "--",
            "sh",
            "-c",
            "touch ex_ready; while ! test -e ex_go; do sleep .05; done",
        ])
        .spawn()
        .unwrap();
    f.wait("work/ex_ready");
    let mut fast2 = f
        .cmd()
        .args(["--fast", "--", "touch", "fast2_ran"])
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(350));
    assert!(!f.path("work/fast2_ran").exists());
    f.write("work/ex_go", "");
    assert!(ex_job.wait().unwrap().success());
    assert!(fast2.wait().unwrap().success());
    assert!(f.path("work/fast2_ran").exists());
}

#[test]
fn submit_prechecks_disk_immediately_behind_busy_queue() {
    let f = Fixture::new();
    let mut head = f
        .cmd()
        .args([
            "sh",
            "-c",
            "touch ready; while ! test -e go; do sleep .05; done",
        ])
        .spawn()
        .unwrap();
    f.wait("work/ready");

    let start = Instant::now();
    expect(
        f.cmd()
            .env("BUILDQ_MIN_FREE_GB", "1e12")
            .args(["touch", "never_disk"]),
        75,
    );
    assert!(start.elapsed().as_secs() < 2);
    assert!(!f.path("work/never_disk").exists());
    assert_eq!(
        f.json(&["logs", "--last", "1", "--json"])[0]["outcome"],
        "refused-disk"
    );

    f.write("work/go", "");
    assert!(head.wait().unwrap().success());
}

#[test]
fn inflight_memory_and_thermal_guards() {
    let f = Fixture::new();
    // 1. Validate bad in-flight guard configs fail closed.
    for bad in [
        "[local]\npause_temp_c = 70\nresume_temp_c = 75\n",
        "[local]\npause_temp_c = 80\nstop_temp_c = 75\n",
        "[local]\nmax_pause_seconds = 0\n",
        "[local]\nstop_mem_gb = -1\n",
    ] {
        f.write("config", bad);
        f.chmod("config", 0o600);
        f.run(&["true"], 2);
    }

    // 2. stop_mem_gb stops a running job with exit 75 and outcome "stopped-memory".
    f.write("config", "[local]\nstop_mem_gb = 100000000\n");
    f.chmod("config", 0o600);
    let out = f.run(&["sleep", "30"], 75);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("stopping job (memory:"), "{err}");
    let logs = f.json(&["logs", "--last", "1", "--json"]);
    assert_eq!(logs[0]["outcome"], "stopped-memory");
    assert_eq!(logs[0]["exit"], 75);

    // 3. On Linux hosts with readable hwmon/thermal sensors, verify --no-pause stop and pause/resume.
    #[cfg(target_os = "linux")]
    {
        let has_sensor = std::fs::read_dir("/sys/class/hwmon").is_ok_and(|mut rd| {
            rd.any(|e| {
                e.ok().is_some_and(|d| {
                    std::fs::read_dir(d.path()).is_ok_and(|mut f| {
                        f.any(|x| {
                            x.ok().is_some_and(|p| {
                                p.file_name()
                                    .to_str()
                                    .is_some_and(|n| n.starts_with("temp") && n.ends_with("_input"))
                            })
                        })
                    })
                })
            })
        });
        if has_sensor {
            // 3a. --no-pause stops immediately at pause_temp_c with stopped-heat + peak_temp_c.
            f.write(
                "config",
                "[local]\npause_temp_c = 21\nresume_temp_c = 20\nstop_temp_c = 115\n",
            );
            f.chmod("config", 0o600);
            let out = f.run(&["--no-pause", "--", "sleep", "30"], 75);
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains("stopping job (heat:"), "{err}");
            let logs = f.json(&["logs", "--last", "1", "--json"]);
            assert_eq!(logs[0]["outcome"], "stopped-heat");
            assert_eq!(logs[0]["exit"], 75);
            assert!(logs[0]["peak_temp_c"].as_f64().unwrap_or(0.0) >= 21.0);

            // 3b. Pause on heat, show paused:heat in status, resume after max_pause_seconds=1, and finish.
            f.write(
                "config",
                "[local]\npause_temp_c = 21\nresume_temp_c = 20\nmax_pause_seconds = 1\nstop_temp_c = 115\n",
            );
            f.chmod("config", 0o600);
            let job = f
                .cmd()
                .args(["--max", "5", "--", "sh", "-c", "sleep 0.4; touch done_heat"])
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            until(|| {
                f.status()["jobs"]
                    .as_array()
                    .and_then(|a| a.first())
                    .is_some_and(|j| j["state"] == "paused" && j["gate"] == "paused:heat")
            });
            let st = f.status();
            assert_eq!(st["paused"], 1);
            assert!(!st["jobs"][0]["started"].is_null(), "{st}");
            let status_txt = String::from_utf8(f.run(&["status", "--local"], 0).stdout).unwrap();
            assert!(status_txt.contains("paused:heat"), "{status_txt}");
            assert!(status_txt.contains("1 paused"), "{status_txt}");
            let out = job.wait_with_output().unwrap();
            assert!(out.status.success(), "{out:?}");
            assert!(f.path("work/done_heat").exists());
            let logs = f.json(&["logs", "--last", "1", "--json"]);
            assert_eq!(logs[0]["outcome"], "finished");
            assert!(logs[0]["pause_count"].as_u64().unwrap_or(0) >= 1, "{logs}");
            assert!(
                logs[0]["paused_seconds"].as_f64().unwrap_or(0.0) >= 0.8,
                "{logs}"
            );
            assert!(logs[0]["peak_temp_c"].as_f64().unwrap_or(0.0) >= 21.0);
        }
    }
}

#[test]
fn inflight_disk_and_btrfs_guards() {
    let f = Fixture::new();

    // 1. Invalid disk / btrfs / sandbox config keys fail closed with exit 2.
    for bad in [
        "[local]\nstop_disk_gb = -1\n",
        "[local]\nmax_disk_write_gb = -0.5\n",
        "[local]\nmin_btrfs_unallocated_gb = -2\n",
        "[local]\nmax_btrfs_meta_pct = 40\n",
        "[local]\nmax_btrfs_meta_pct = 100\n",
        "[local]\nsandbox_tmp_mb = 0\n",
    ] {
        f.write("config", bad);
        f.chmod("config", 0o600);
        f.run(&["true"], 2);
    }

    // 2. stop_disk_gb stops a running job with exit 75 and outcome "stopped-disk".
    f.write("config", "[local]\nstop_disk_gb = 100000000\n");
    f.chmod("config", 0o600);
    let out = f.run(&["sleep", "30"], 75);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("stopping job (disk:"), "{err}");
    let logs = f.json(&["logs", "--last", "1", "--json"]);
    assert_eq!(logs[0]["outcome"], "stopped-disk");
    assert_eq!(logs[0]["exit"], 75);

    // 3. max_disk_write_gb stops a runaway writer and records disk_delta_mb.
    // Write 40 MiB across two ticks so even a concurrent 32 MiB test fixture cleanup in /tmp cannot mask the drop.
    f.write("config", "[local]\nmax_disk_write_gb = 0.004\n");
    f.chmod("config", 0o600);
    let out = f.run(
        &[
            "sh",
            "-c",
            "sleep 0.3; dd if=/dev/zero of=bloat.bin bs=1M count=40 2>/dev/null; sleep 5",
        ],
        75,
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("disk growth:"), "{err}");
    let logs = f.json(&["logs", "--last", "1", "--json"]);
    assert_eq!(logs[0]["outcome"], "stopped-disk");
    assert!(
        logs[0]["disk_delta_mb"].as_f64().unwrap_or(0.0) >= 4.0,
        "{logs}"
    );
    let _ = fs::remove_file(f.path("work/bloat.bin"));
}

#[test]
fn sandbox_cli_validation_and_bwrap_isolation() {
    let f = Fixture::new();

    // 1. Conflicting or unsafe CLI flags fail closed with exit 2.
    f.run(&["--sandbox", "--no-sandbox", "--", "true"], 2);
    f.run(&["--no-sandbox", "--no-net", "--", "true"], 2);
    f.run(&["--no-sandbox", "--sandbox-rw", "/tmp", "--", "true"], 2);
    f.run(&["--sandbox", "--remote", "x", "--", "true"], 2);
    f.run(&["--sandbox-rw", "/", "--", "true"], 2);
    f.run(&["--sandbox-rw", "~/.ssh", "--", "true"], 2);

    // 2. When bubblewrap is available on Linux, verify full filesystem, secret, tmpfs, and timeout isolation.
    #[cfg(target_os = "linux")]
    {
        let bwrap_ok = std::process::Command::new("bwrap")
            .args([
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--",
                "true",
            ])
            .output()
            .is_ok_and(|o| o.status.success());
        if bwrap_ok {
            // 2a. Writes inside cwd succeed; writes to /tmp do not leak to host /tmp; host root is RO.
            let marker = format!("buildq-sb-isolated-{}", std::process::id());
            let host_tmp_leak = std::path::PathBuf::from("/tmp").join(&marker);
            let _ = fs::remove_file(&host_tmp_leak);
            let out = f.run(
                &[
                    "--sandbox",
                    "--",
                    "sh",
                    "-c",
                    &format!(
                        "echo ok > inside.txt && echo tmp > /tmp/{marker} && ! touch /etc/buildq_ro_probe 2>/dev/null"
                    ),
                ],
                0,
            );
            assert!(out.status.success());
            assert_eq!(
                fs::read_to_string(f.path("work/inside.txt"))
                    .unwrap()
                    .trim(),
                "ok"
            );
            assert!(!host_tmp_leak.exists(), "sandbox /tmp leaked to host /tmp!");

            // 2b. --sandbox-rw permits writing to an explicit extra directory.
            let extra = f.path("extra_rw");
            fs::create_dir_all(&extra).unwrap();
            f.run(
                &[
                    "--sandbox",
                    "--sandbox-rw",
                    extra.to_str().unwrap(),
                    "--",
                    "sh",
                    "-c",
                    &format!("echo rw_ok > {}/probe.txt", extra.display()),
                ],
                0,
            );
            assert_eq!(
                fs::read_to_string(extra.join("probe.txt")).unwrap().trim(),
                "rw_ok"
            );

            // 2c. --no-sandbox overrides [local] sandbox = true.
            f.write("config", "[local]\nsandbox = true\nsandbox_tmp_mb = 32\n");
            f.chmod("config", 0o600);
            f.run(&["--no-sandbox", "--", "touch", "unsandboxed_ok"], 0);
            assert!(f.path("work/unsandboxed_ok").exists());

            // 2d. --max 1 cleanly kills a sandboxed sleeper with exit 124 and 0 survivors.
            let out = f.run(
                &["--sandbox", "--no-net", "--max", "1", "--", "sleep", "30"],
                124,
            );
            assert_eq!(out.status.code(), Some(124));
            let logs = f.json(&["logs", "--last", "1", "--json"]);
            assert_eq!(logs[0]["outcome"], "timed_out");
            assert!(logs[0]["survivors"].is_null(), "{logs}");
        }
    }
}
