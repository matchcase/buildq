mod common;
use common::*;
use std::{
    fs,
    process::Child,
    time::{Duration, Instant},
};
struct Children(Vec<Child>);
impl Drop for Children {
    fn drop(&mut self) {
        for c in &mut self.0 {
            if c.try_wait().unwrap().is_none() {
                signal(c.id(), libc::SIGTERM);
                let _ = c.wait();
            }
        }
    }
}
fn round(count: usize) {
    let f = Fixture::new();
    let mut children = Children(vec![
        f.cmd()
            .args([
                "sh",
                "-c",
                "touch ready; while ! test -f go; do sleep .02; done",
            ])
            .spawn()
            .unwrap(),
    ]);
    f.wait("work/ready");
    for i in 0..count {
        children.0.push(
            f.cmd()
                .args([
                    "sh",
                    "-c",
                    "mkdir exclusive || exit 1; echo \"$1\" >> order; rmdir exclusive",
                    "worker",
                    &i.to_string(),
                ])
                .stderr(fs::File::create(f.path(&format!("stderr-{i}"))).unwrap())
                .spawn()
                .unwrap(),
        );
    }
    until(|| f.status()["waiting"] == count);
    let snapshot = f.status();
    let mut expected = String::new();
    let jobs = snapshot["jobs"].as_array().unwrap();
    for j in jobs.iter().skip(1) {
        expected += j["argv"][4].as_str().unwrap();
        expected += "\n"
    }
    f.write("work/go", "");
    let start = Instant::now();
    for (idx, c) in children.0.iter_mut().enumerate() {
        while c.try_wait().unwrap().is_none() {
            assert!(
                start.elapsed().as_secs() < 35,
                "stalled {} {:?}",
                f.status(),
                f.json(&["logs", "--json"])
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let status = c.wait().unwrap();
        assert!(
            status.success(),
            "worker {idx} {status} stderr {:?}, queue {}, history {}",
            fs::read_to_string(f.path(&format!("stderr-{}", idx.saturating_sub(1)))),
            f.status(),
            f.json(&["logs", "--json"])
        );
    }
    assert_eq!(fs::read_to_string(f.path("work/order")).unwrap(), expected);
}
#[test]
fn concurrent_fifo() {
    round(8)
}
#[test]
#[ignore = "large FIFO load"]
fn contention() {
    for _ in 0..20 {
        round(64)
    }
}
#[test]
fn kill_waiting_submitter() {
    let f = Fixture::new();
    let mut group = Children(vec![
        f.cmd()
            .args([
                "sh",
                "-c",
                "touch ready; while ! test -f go; do sleep .02; done",
            ])
            .spawn()
            .unwrap(),
    ]);
    f.wait("work/ready");
    let mut waiting = f.cmd().args(["touch", "never"]).spawn().unwrap();
    until(|| f.status()["waiting"] == 1);
    let n = f.status()["jobs"][1]["ticket"].as_str().unwrap().to_owned();
    waiting.kill().unwrap();
    waiting.wait().unwrap();
    assert_eq!(f.status()["waiting"], 0);
    assert!(f.path("queue").join(&n).exists());
    f.write("work/go", "");
    group.0[0].wait().unwrap();
    f.run(&["true"], 0);
    assert!(!f.path("queue").join(n).exists());
    assert!(!f.path("work/never").exists())
}

#[test]
#[ignore = "1,000 handoffs with injected child notifications"]
fn handoff_and_exit_races() {
    let f = Fixture::new();
    let mut seed = 0x3549_62db_u32;
    eprintln!("notification race seed {seed:#x}");
    let start = Instant::now();
    for i in 0..1000 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let rc = i % 100;
        let mut child = f
            .cmd()
            .args(["--", "sh", "-c", &format!("exit {rc}")])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_micros((seed % 6000) as u64));
        // The submitter must recheck its own waitable child in every race.
        if child.try_wait().unwrap().is_none() {
            signal(child.id(), libc::SIGCHLD)
        }
        assert_eq!(
            child.wait().unwrap().code(),
            Some(rc),
            "iteration {i}, seed {seed}"
        );
        assert!(start.elapsed().as_secs() < 90, "stalled at {i}");
    }
    assert_eq!(f.json(&["logs", "--json"]).as_array().unwrap().len(), 1000)
}
