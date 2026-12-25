mod common;
use common::*;
use std::{
    fs,
    process::{Child, Stdio},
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
                .stderr(Stdio::null())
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
    for c in &mut children.0 {
        while c.try_wait().unwrap().is_none() {
            assert!(
                start.elapsed().as_secs() < 35,
                "stalled {} {:?}",
                f.status(),
                f.json(&["logs", "--json"])
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(c.wait().unwrap().success());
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
