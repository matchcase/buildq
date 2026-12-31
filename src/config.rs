use crate::{error::*, fs::uid};
use std::{
    env,
    ffi::{CStr, OsString},
    path::PathBuf,
};
pub fn var(k: &str) -> Option<OsString> {
    env::var_os(k).filter(|v| !v.is_empty())
}
pub fn account_home() -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0u8; 16384];
    loop {
        // The passwd pointers borrow buf until the path is copied.
        unsafe {
            let mut user = std::mem::zeroed();
            let mut found = std::ptr::null_mut();
            let e = libc::getpwuid_r(
                uid(),
                &mut user,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut found,
            );
            if e == libc::ERANGE {
                buf.resize(buf.len() * 2, 0);
                continue;
            }
            if e != 0 || found.is_null() || user.pw_dir.is_null() {
                return Err(fail("cannot resolve account home"));
            }
            return Ok(std::ffi::OsStr::from_bytes(CStr::from_ptr(user.pw_dir).to_bytes()).into());
        }
    }
}
pub struct Settings {
    pub cwd: PathBuf,
    pub base: PathBuf,
    pub remote: bool,
}
impl Settings {
    pub fn new() -> Result<Self> {
        let cwd = env::current_dir()?;
        let base = match var("BUILDQ_STATE") {
            Some(v) => cwd.join(v),
            None => account_home()?.join(".local/state/buildq"),
        };
        if base.file_name().is_none() {
            return Err(usage("invalid state path"));
        }
        Ok(Self {
            cwd,
            base,
            remote: var("BUILDQ_REMOTE").is_some(),
        })
    }
    pub fn path(&self, lane: &str) -> PathBuf {
        let mut name = self.base.file_name().unwrap().to_owned();
        if lane != "main" {
            name.push(format!("-{lane}"))
        }
        self.base.with_file_name(name)
    }
}

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
pub const MANDATORY: [&str; 11] = [
    ".git",
    "target/",
    "node_modules/",
    "__pycache__/",
    ".env",
    ".env.*",
    ".ssh/",
    "*.pem",
    "*.key",
    "id_rsa",
    "id_ed25519",
];
#[derive(Deserialize, Debug, Default, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct LocalConfig {
    pub min_mem_gb: Option<f64>,
    pub max_temp_c: Option<f64>,
    pub temp_sensor: Option<String>,
    pub exclusive_lanes: Vec<String>,
    pub pause_temp_c: Option<f64>,
    pub resume_temp_c: Option<f64>,
    pub max_pause_seconds: Option<u64>,
    pub stop_temp_c: Option<f64>,
    pub stop_mem_gb: Option<f64>,
    /// Hard stop running job if target filesystem free space drops below this many GB.
    pub stop_disk_gb: Option<f64>,
    /// Hard stop running job if target filesystem free space drops by more than this many GB during the job.
    pub max_disk_write_gb: Option<f64>,
    /// Pre-flight and in-flight floor on Btrfs unallocated device space in GB (Linux Btrfs only).
    pub min_btrfs_unallocated_gb: Option<f64>,
    /// Pre-flight and in-flight ceiling on Btrfs metadata utilization percentage (50..=99.9, Linux Btrfs only).
    pub max_btrfs_meta_pct: Option<f64>,
    /// Yield a waiting main-lane job to a fast-lane job older than this many seconds (0 disables; default 60).
    pub fast_promote_seconds: Option<u64>,
    /// Run local jobs inside a bubblewrap sandbox by default (Linux only; opt out with --no-sandbox).
    pub sandbox: bool,
    /// Allow network access inside sandboxed jobs (default true; override with --no-net).
    pub sandbox_net: Option<bool>,
    /// Extra writable host directories inside sandboxed jobs (supports ~/ expansion).
    pub sandbox_rw: Vec<String>,
    /// Size cap in MiB for the sandbox's isolated /tmp tmpfs (optional).
    pub sandbox_tmp_mb: Option<u64>,
}
impl LocalConfig {
    pub fn validate(&self) -> Result<()> {
        if let Some(v) = self.min_mem_gb
            && (!v.is_finite() || v < 0.)
        {
            return Err(usage("invalid [local] min_mem_gb"));
        }
        if let Some(v) = self.max_temp_c
            && (!v.is_finite() || !(20.0..=120.0).contains(&v))
        {
            return Err(usage("invalid [local] max_temp_c (expected 20..=120)"));
        }
        if let Some(v) = self.pause_temp_c
            && (!v.is_finite() || !(20.0..=120.0).contains(&v))
        {
            return Err(usage("invalid [local] pause_temp_c (expected 20..=120)"));
        }
        if let Some(v) = self.resume_temp_c {
            if !v.is_finite() || !(20.0..=120.0).contains(&v) {
                return Err(usage("invalid [local] resume_temp_c (expected 20..=120)"));
            }
            if let Some(p) = self.pause_temp_c
                && v >= p
            {
                return Err(usage("[local] resume_temp_c must be below pause_temp_c"));
            }
        }
        if let Some(n) = self.max_pause_seconds
            && !(1..=3600).contains(&n)
        {
            return Err(usage(
                "invalid [local] max_pause_seconds (expected 1..=3600)",
            ));
        }
        if let Some(v) = self.stop_temp_c {
            if !v.is_finite() || !(20.0..=120.0).contains(&v) {
                return Err(usage("invalid [local] stop_temp_c (expected 20..=120)"));
            }
            if let Some(p) = self.pause_temp_c
                && v < p
            {
                return Err(usage("[local] stop_temp_c must be >= pause_temp_c"));
            }
        }
        if let Some(v) = self.stop_mem_gb
            && (!v.is_finite() || v < 0.)
        {
            return Err(usage("invalid [local] stop_mem_gb"));
        }
        if let Some(v) = self.stop_disk_gb
            && (!v.is_finite() || v < 0.)
        {
            return Err(usage("invalid [local] stop_disk_gb"));
        }
        if let Some(v) = self.max_disk_write_gb
            && (!v.is_finite() || v < 0.)
        {
            return Err(usage("invalid [local] max_disk_write_gb"));
        }
        if let Some(v) = self.min_btrfs_unallocated_gb
            && (!v.is_finite() || v < 0.)
        {
            return Err(usage("invalid [local] min_btrfs_unallocated_gb"));
        }
        if let Some(v) = self.max_btrfs_meta_pct
            && (!v.is_finite() || !(50.0..=99.9).contains(&v))
        {
            return Err(usage(
                "invalid [local] max_btrfs_meta_pct (expected 50..=99.9)",
            ));
        }
        if let Some(mb) = self.sandbox_tmp_mb
            && !(1..=1_048_576).contains(&mb)
        {
            return Err(usage(
                "invalid [local] sandbox_tmp_mb (expected 1..=1048576)",
            ));
        }
        if let Some(n) = self.fast_promote_seconds
            && n > 86_400
        {
            return Err(usage(
                "invalid [local] fast_promote_seconds (expected 0..=86400)",
            ));
        }
        if let Some(s) = &self.temp_sensor
            && (s.is_empty() || s.len() > 128 || s.chars().any(char::is_control))
        {
            return Err(usage("invalid [local] temp_sensor"));
        }
        if self.exclusive_lanes.iter().any(|l| !crate::cli::name(l)) {
            return Err(usage("invalid lane name in [local] exclusive_lanes"));
        }
        if self
            .sandbox_rw
            .iter()
            .any(|p| p.is_empty() || p.len() > 4096 || p.chars().any(char::is_control))
        {
            return Err(usage("invalid path in [local] sandbox_rw"));
        }
        Ok(())
    }
    pub fn is_exclusive(&self, lane: &str) -> bool {
        self.exclusive_lanes.iter().any(|l| l == lane)
    }
    pub fn has_disk_guard(&self) -> bool {
        self.stop_disk_gb.is_some_and(|v| v > 0.0)
            || self.max_disk_write_gb.is_some_and(|v| v > 0.0)
            || self.min_btrfs_unallocated_gb.is_some_and(|v| v > 0.0)
            || self.max_btrfs_meta_pct.is_some()
    }
    pub fn has_runtime_guard(&self) -> bool {
        self.pause_temp_c.is_some()
            || self.stop_temp_c.is_some()
            || self.stop_mem_gb.is_some_and(|m| m > 0.0)
            || self.has_disk_guard()
    }
    pub fn effective_resume_temp(&self) -> Option<f64> {
        self.pause_temp_c
            .map(|p| self.resume_temp_c.unwrap_or_else(|| (p - 10.0).max(20.0)))
    }
    pub fn effective_max_pause(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.max_pause_seconds.unwrap_or(60))
    }
    pub fn effective_fast_promote(&self) -> Option<std::time::Duration> {
        match self.fast_promote_seconds {
            Some(0) => None,
            Some(n) => Some(std::time::Duration::from_secs(n)),
            None => Some(std::time::Duration::from_secs(60)),
        }
    }
}
#[derive(Deserialize, Debug, Default)]
#[serde(default, deny_unknown_fields)]
struct User {
    trusted_repos: Vec<PathBuf>,
    local: LocalConfig,
    remotes: BTreeMap<String, Profile>,
}
#[derive(Deserialize, Debug, Default)]
#[serde(default, deny_unknown_fields)]
struct Repository {
    remotes: BTreeMap<String, Overlay>,
}
#[derive(Deserialize, Debug, Default)]
#[serde(default, deny_unknown_fields)]
struct Overlay {
    sync_excludes: Vec<String>,
    deny_subcommands: Vec<String>,
    min_free_gb: Option<f64>,
    max_base_gb: Option<f64>,
    min_mem_gb: Option<f64>,
    jobs: Option<u32>,
    nice: Option<i32>,
    cargo_target_dir: Option<String>,
    cargo_fetch: Option<bool>,
}
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    pub host: String,
    pub remote_base: String,
    pub ssh_args: Vec<String>,
    pub sync_mode: String,
    pub sync_excludes: Vec<String>,
    pub extra_paths: Vec<String>,
    pub forward_env: Vec<String>,
    pub min_free_gb: f64,
    pub max_base_gb: f64,
    pub min_mem_gb: f64,
    pub nice: i32,
    pub jobs: u32,
    pub deny_subcommands: Vec<String>,
    pub remote_bin: String,
    pub cargo_target_dir: String,
    pub cargo_fetch: bool,
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            host: String::new(),
            remote_base: "buildq-remote".into(),
            ssh_args: vec![],
            sync_mode: "git-worktree".into(),
            sync_excludes: vec![],
            extra_paths: vec![],
            forward_env:
                "RUSTFLAGS RUSTDOCFLAGS RUST_BACKTRACE RUST_LOG RUST_TEST_THREADS CARGO_TERM_COLOR"
                    .split_whitespace()
                    .map(String::from)
                    .collect(),
            min_free_gb: 30.,
            max_base_gb: 150.,
            min_mem_gb: 8.,
            nice: 19,
            jobs: 12,
            deny_subcommands: vec![],
            remote_bin: "auto".into(),
            cargo_target_dir: "target".into(),
            cargo_fetch: true,
        }
    }
}
pub fn component(s: &str) -> bool {
    !matches!(s, "" | "." | "..") && !s.contains('/') && !s.chars().any(char::is_control)
}
pub fn relative(s: &str) -> bool {
    s.split('/').all(component)
}
fn legal_env(k: &str) -> bool {
    let upper = k.to_ascii_uppercase();
    !k.is_empty()
        && !k.as_bytes()[0].is_ascii_digit()
        && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !["LD_", "DYLD_", "BUILDQ_", "SSH_", "RSYNC_", "BASH_FUNC_"]
            .iter()
            .any(|p| upper.starts_with(p))
        && !matches!(
            upper.as_str(),
            "HOME"
                | "PATH"
                | "PWD"
                | "IFS"
                | "SHELL"
                | "ENV"
                | "BASH_ENV"
                | "CDPATH"
                | "GCONV_PATH"
                | "CARGO_TARGET_DIR"
                | "CARGO_BUILD_TARGET_DIR"
                | "CARGO_BUILD_BUILD_DIR"
                | "CARGO_BUILD_JOBS"
                | "RUSTUP_TOOLCHAIN"
        )
}
fn pattern(s: &str) -> bool {
    let token = s.split([' ', '_', ',', '\t']).next().unwrap_or("");
    // Short merge rules may attach their modifiers directly to the dot
    // (without the optional comma), before a space or underscore.
    let dot_merge = token
        .strip_prefix('.')
        .is_some_and(|mods| mods.bytes().all(|b| b"-+Cenwsrp/x".contains(&b)));
    !dot_merge
        && !s.is_empty()
        && s.trim() == s
        && !s.chars().any(char::is_control)
        && !s.contains('!')
        && !s.starts_with(['+', '-', 'H', 'S', 'P', 'R', ':'])
        && !matches!(
            token,
            "." | "merge"
                | "dir-merge"
                | "clear"
                | "include"
                | "exclude"
                | "hide"
                | "show"
                | "risk"
                | "protect"
        )
}
fn login(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}
impl Profile {
    fn overlay(&mut self, o: Overlay) {
        self.sync_excludes.extend(o.sync_excludes);
        self.deny_subcommands.extend(o.deny_subcommands);
        macro_rules! merge{($($field:ident),*)=>{$(if let Some(v)=o.$field{self.$field=v})*}}
        merge!(
            min_free_gb,
            max_base_gb,
            min_mem_gb,
            nice,
            jobs,
            cargo_target_dir,
            cargo_fetch
        );
    }
    pub fn validate(&mut self) -> Result<()> {
        if let Some((user, host)) = self.host.split_once('@') {
            self.ssh_args.extend(["-l".into(), user.into()]);
            self.host = host.into()
        }
        if self.host.len() > 253
            || !self.host.split('.').all(|s| {
                !s.is_empty()
                    && s.len() <= 63
                    && !s.starts_with('-')
                    && !s.ends_with('-')
                    && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return Err(usage("invalid SSH destination"));
        }
        let mut seen = HashSet::new();
        for a in self.ssh_args.chunks(2) {
            if a.len() != 2
                || !seen.insert(&a[0])
                || a[1].is_empty()
                || a[1].chars().any(char::is_control)
                || !match a[0].as_str() {
                    "-p" => {
                        a[1].bytes().all(|b| b.is_ascii_digit())
                            && a[1].parse::<u16>().is_ok_and(|n| n > 0)
                    }
                    "-i" => !a[1].starts_with('-'),
                    "-l" => login(&a[1]),
                    _ => false,
                }
            {
                return Err(usage("invalid or duplicate SSH option"));
            }
        }
        if !matches!(self.sync_mode.as_str(), "git-worktree" | "cwd")
            || !matches!(self.remote_bin.as_str(), "auto" | "path")
            || !relative(&self.remote_base)
            || !relative(&self.cargo_target_dir)
            || self.remote_base.starts_with('-')
        {
            return Err(usage("invalid remote mode or relative directory"));
        }
        if !(10..=19).contains(&self.nice)
            || self.jobs == 0
            || [self.min_free_gb, self.max_base_gb, self.min_mem_gb]
                .into_iter()
                .any(|v| !v.is_finite() || v < 0.)
        {
            return Err(usage("invalid remote resource setting"));
        }
        for p in &self.sync_excludes {
            if !pattern(p) {
                return Err(usage(format!("unsafe rsync filter {p:?}")));
            }
        }
        if !self.forward_env.iter().all(|k| legal_env(k)) {
            return Err(usage("reserved or invalid forwarded environment name"));
        }
        if self.deny_subcommands.iter().any(|k| !crate::cli::name(k)) {
            return Err(usage("invalid Cargo subcommand"));
        }
        Ok(())
    }
    pub fn filters(&self) -> impl Iterator<Item = &str> {
        MANDATORY
            .into_iter()
            .chain(self.sync_excludes.iter().map(String::as_str))
    }
    pub fn ssh(&self, status: bool) -> Vec<String> {
        let mut a = vec!["ssh".into(), "-F".into(), "none".into(), "-T".into()];
        for v in [
            "BatchMode=yes",
            "StrictHostKeyChecking=yes",
            "UpdateHostKeys=no",
            "ControlMaster=no",
            "ControlPath=none",
            "ControlPersist=no",
            "ClearAllForwardings=yes",
            "ForwardAgent=no",
            "ForwardX11=no",
            "PermitLocalCommand=no",
            "ProxyCommand=none",
            "ProxyJump=none",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=4",
            if status {
                "ConnectTimeout=3"
            } else {
                "ConnectTimeout=8"
            },
        ] {
            a.push("-o".into());
            a.push(v.into())
        }
        a.extend(self.ssh_args.clone());
        a
    }
    pub fn transport(&self) -> String {
        self.ssh(false)
            .iter()
            .map(|s| format!("'{}'", s.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(" ")
    }
}
fn load<T: serde::de::DeserializeOwned + Default>(
    p: &Path,
    required: bool,
) -> Result<(T, Option<File>)> {
    let mut f = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
    {
        Err(e) if !required && e.kind() == io::ErrorKind::NotFound => {
            return Ok((T::default(), None));
        }
        Err(e) => return Err(usage(format!("{}: {e}", p.display()))),
        Ok(f) => f,
    };
    if !f.metadata()?.is_file() {
        return Err(usage("expected regular config file"));
    }
    let mut buf = String::new();
    f.read_to_string(&mut buf)
        .map_err(|e| usage(e.to_string()))?;
    Ok((
        toml::from_str(&buf).map_err(|e| usage(format!("{}: {e}", p.display())))?,
        Some(f),
    ))
}
fn user_config_path(s: &Settings) -> Result<(PathBuf, bool)> {
    let explicit = var("BUILDQ_CONFIG");
    let p = if let Some(v) = &explicit {
        s.cwd.join(v)
    } else {
        match var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            Some(p) => p,
            None => var("HOME")
                .map(PathBuf::from)
                .unwrap_or(account_home()?)
                .join(".config"),
        }
        .join("buildq/config.toml")
    };
    Ok((p, explicit.is_some()))
}
pub fn local(s: &Settings) -> Result<LocalConfig> {
    let (p, _) = user_config_path(s)?;
    let (u, _) = load::<User>(&p, false)?;
    u.local.validate()?;
    Ok(u.local)
}
pub fn profiles(s: &Settings) -> Result<BTreeMap<String, Profile>> {
    let (p, explicit) = user_config_path(s)?;
    let (mut u, file) = load::<User>(&p, explicit)?;
    u.local.validate()?;
    if !u.trusted_repos.is_empty() {
        let m = file.unwrap().metadata()?;
        if m.uid() != uid() || m.mode() & 0o077 != 0 {
            return Err(usage(
                "trusted_repos requires a private user config (chmod 600)",
            ));
        }
        let root = s
            .cwd
            .ancestors()
            .find(|x| x.join(".git").is_file() || x.join(".git").is_dir())
            .unwrap_or(&s.cwd);
        for r in u.trusted_repos {
            if !r.is_absolute() || r.canonicalize().as_ref().ok() != Some(&r) {
                return Err(usage("trusted_repos requires canonical absolute roots"));
            }
            if root == r {
                let (repo, _) = load::<Repository>(&root.join(".buildq.toml"), false)?;
                for (k, o) in repo.remotes {
                    u.remotes
                        .get_mut(&k)
                        .ok_or_else(|| usage("unknown repository profile"))?
                        .overlay(o)
                }
                break;
            }
        }
    }
    for (k, v) in &mut u.remotes {
        if !crate::cli::name(k) {
            return Err(usage("invalid profile name"));
        }
        v.validate()?
    }
    Ok(u.remotes)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn negative_rules_only() {
        for bad in [
            "",
            "!",
            "x!",
            " a",
            "a ",
            "a\nb",
            "a\rb",
            "a\0b",
            "+x",
            "-",
            "H",
            "S",
            "P",
            "R",
            ": .x",
            ".",
            ". file",
            ".,e foo",
            ".e rules",
            ".n_rules",
            ".C",
            ".- rules",
            ".+_rules",
            ".enw rules",
            ".p,s rules",
            "._foo",
            "dir-merge x",
            "merge x",
            "include x",
            "exclude x",
            "clear",
        ] {
            assert!(!pattern(bad), "{bad}")
        }
        for good in [".env", ".cache/", ".settings file", "*.o"] {
            assert!(pattern(good))
        }
        let mut p = Profile {
            host: "user@buildbox.example.com".into(),
            sync_excludes: vec!["user/".into()],
            ..Default::default()
        };
        p.validate().unwrap();
        let prefix: Vec<_> = p.filters().map(str::to_owned).collect();
        for n in 0..128 {
            let mut q = p.clone();
            q.overlay(Overlay {
                sync_excludes: (0..n).map(|i| format!("tmp {}/*.o", i % 7)).collect(),
                ..Default::default()
            });
            q.validate().unwrap();
            assert!(
                q.filters()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
                    .starts_with(&prefix)
            )
        }
    }
}
