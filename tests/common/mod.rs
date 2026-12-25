#![allow(dead_code)]
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};
pub const BIN: &str = env!("CARGO_BIN_EXE_buildq");
pub struct Fixture(pub PathBuf);
impl Fixture {
    pub fn new() -> Self {
        let mut random = [0; 16];
        getrandom::fill(&mut random).unwrap();
        let p =
            std::env::temp_dir().join(format!("buildq-test-{:032x}", u128::from_le_bytes(random)));
        fs::DirBuilder::new().mode(0o700).create(&p).unwrap();
        for sub in ["work", "bin", "home", "runtime", "tmp"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(p.join(sub))
                .unwrap()
        }
        Self(p.canonicalize().unwrap())
    }
    pub fn cmd(&self) -> Command {
        let mut c = Command::new(BIN);
        self.setup(&mut c);
        c
    }
    pub fn setup(&self, c: &mut Command) {
        for (k, _) in std::env::vars_os() {
            if k.as_encoded_bytes().starts_with(b"BUILDQ_")
                || k.as_encoded_bytes().starts_with(b"CARGO_")
            {
                c.env_remove(k);
            }
        }
        c.current_dir(self.path("work"))
            .env("HOME", self.path("home"))
            .env("BUILDQ_STATE", self.path("queue"))
            .env("BUILDQ_CONFIG", self.path("config"))
            .env("BUILDQ_MIN_FREE_GB", "0")
            .env("BUILDQ_FAST_MIN_FREE_GB", "0")
            .env("XDG_RUNTIME_DIR", self.path("runtime"))
            .env("TMPDIR", self.path("tmp"))
            .env("PATH", format!("{}/bin:/usr/bin:/bin", self.0.display()));
    }
    pub fn path(&self, s: &str) -> PathBuf {
        self.0.join(s)
    }
    pub fn write(&self, n: &str, data: &str) {
        assert!(!self.path(n).is_symlink());
        fs::write(self.path(n), data).unwrap()
    }
    pub fn chmod(&self, n: &str, mode: u32) {
        fs::set_permissions(self.path(n), fs::Permissions::from_mode(mode)).unwrap()
    }
    pub fn script(&self, n: &str, data: &str) {
        self.write(n, data);
        self.chmod(n, 0o755)
    }
    pub fn run(&self, a: &[&str], code: i32) -> Output {
        expect(self.cmd().args(a), code)
    }
    pub fn json(&self, a: &[&str]) -> serde_json::Value {
        serde_json::from_slice(&self.run(a, 0).stdout).unwrap()
    }
    pub fn status(&self) -> serde_json::Value {
        self.json(&["status", "--local", "--json"])["queues"][0].clone()
    }
    pub fn wait(&self, n: &str) {
        until(|| self.path(n).exists())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
pub fn expect(c: &mut Command, code: i32) -> Output {
    let out = c.output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{c:?} {out:?}");
    out
}
pub fn until(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "barrier timed out"
        );
        thread::sleep(Duration::from_millis(15))
    }
}
pub fn signal(pid: u32, sig: i32) {
    assert_eq!(unsafe { libc::kill(pid as i32, sig) }, 0)
}
