use crate::{
    config::{LocalConfig, account_home},
    error::*,
};
use std::{
    env,
    ffi::OsString,
    path::{Component, Path, PathBuf},
};

const SENSITIVE_DIRS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".config/gh",
    ".kube",
    ".config/buildq",
];
const SENSITIVE_FILES: &[&str] = &[".netrc"];

#[derive(Debug, Clone)]
pub struct Policy {
    pub cwd: PathBuf,
    pub allow_net: bool,
    pub extra_rw: Vec<PathBuf>,
    pub tmp_mb: Option<u64>,
}

fn expand_tilde(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

pub fn validate_rw_path(raw: &str, cwd: &Path, home: &Path) -> Result<PathBuf> {
    if raw.is_empty() || raw.len() > 4096 || raw.chars().any(char::is_control) {
        return Err(usage("invalid sandbox_rw path"));
    }
    let expanded = expand_tilde(raw, home);
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    let canon = std::fs::canonicalize(&abs).unwrap_or_else(|_| normalize_lexical(&abs));
    let home_canon = std::fs::canonicalize(home).unwrap_or_else(|_| normalize_lexical(home));

    if canon == Path::new("/") || canon == home_canon {
        return Err(usage(format!(
            "refusing broad sandbox_rw path {:?}",
            canon.display()
        )));
    }
    for rel in SENSITIVE_DIRS.iter().chain(SENSITIVE_FILES.iter()) {
        let secret = home_canon.join(rel);
        if canon == secret || canon.starts_with(&secret) || secret.starts_with(&canon) {
            return Err(usage(format!(
                "refusing sandbox_rw path overlapping sensitive directory {:?}",
                secret.display()
            )));
        }
    }
    Ok(canon)
}

pub fn build_policy(
    cwd: &Path,
    cfg: &LocalConfig,
    cli_sandbox: Option<bool>,
    cli_no_net: bool,
    cli_rw: &[String],
) -> Result<Option<Policy>> {
    let enabled = match cli_sandbox {
        Some(v) => v,
        None => cfg.sandbox || cli_no_net || !cli_rw.is_empty(),
    };
    if !enabled {
        return Ok(None);
    }
    let home = account_home()?;
    let mut extra_rw = Vec::new();
    for raw in cfg.sandbox_rw.iter().chain(cli_rw.iter()) {
        let p = validate_rw_path(raw, cwd, &home)?;
        if !extra_rw.contains(&p) {
            extra_rw.push(p);
        }
    }
    let allow_net = if cli_no_net {
        false
    } else {
        cfg.sandbox_net.unwrap_or(true)
    };
    let cwd_canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| normalize_lexical(cwd));
    Ok(Some(Policy {
        cwd: cwd_canon,
        allow_net,
        extra_rw,
        tmp_mb: cfg.sandbox_tmp_mb,
    }))
}

#[cfg(target_os = "linux")]
fn find_bwrap() -> Option<PathBuf> {
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let candidate = dir.join("bwrap");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for fallback in ["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"] {
        let p = Path::new(fallback);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

#[cfg(target_os = "linux")]
pub fn wrap(argv: &[OsString], policy: &Policy) -> Result<Vec<OsString>> {
    let bwrap = find_bwrap()
        .ok_or_else(|| temp("sandbox requested but `bwrap` (bubblewrap) was not found in PATH"))?;
    let home = account_home()?;
    let home_canon = std::fs::canonicalize(&home).unwrap_or_else(|_| normalize_lexical(&home));

    let mut out: Vec<OsString> = vec![
        bwrap.into_os_string(),
        "--die-with-parent".into(),
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
    ];

    if let Some(mb) = policy.tmp_mb {
        let bytes = mb.saturating_mul(1024 * 1024);
        out.push("--size".into());
        out.push(bytes.to_string().into());
    }
    out.push("--tmpfs".into());
    out.push("/tmp".into());

    if !policy.allow_net {
        out.push("--unshare-net".into());
    }

    // Bind working directory read-write and ensure bwrap starts inside it.
    out.push("--bind".into());
    out.push(policy.cwd.as_os_str().to_owned());
    out.push(policy.cwd.as_os_str().to_owned());
    out.push("--chdir".into());
    out.push(policy.cwd.as_os_str().to_owned());

    for rw in &policy.extra_rw {
        if rw.exists() {
            out.push("--bind".into());
            out.push(rw.as_os_str().to_owned());
            out.push(rw.as_os_str().to_owned());
        }
    }

    // Mask sensitive credential paths last so they are never readable or writable.
    for rel in SENSITIVE_DIRS {
        let p = home_canon.join(rel);
        if p.is_dir() {
            out.push("--tmpfs".into());
            out.push(p.into_os_string());
        }
    }
    for rel in SENSITIVE_FILES {
        let p = home_canon.join(rel);
        if p.is_file() {
            out.push("--ro-bind".into());
            out.push("/dev/null".into());
            out.push(p.into_os_string());
        }
    }

    out.push("--".into());
    out.extend(argv.iter().cloned());
    Ok(out)
}

#[cfg(not(target_os = "linux"))]
pub fn wrap(_argv: &[OsString], _policy: &Policy) -> Result<Vec<OsString>> {
    Err(temp(
        "buildq --sandbox is currently supported on Linux (requires bubblewrap)",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_broad_and_sensitive_rw_paths() {
        let home = Path::new("/tmp/fake-home-buildq-test");
        let cwd = Path::new("/tmp/fake-home-buildq-test/proj");
        assert!(validate_rw_path("/", cwd, home).is_err());
        assert!(validate_rw_path("~", cwd, home).is_err());
        assert!(validate_rw_path("~/.ssh", cwd, home).is_err());
        assert!(validate_rw_path("~/.ssh/keys", cwd, home).is_err());
        assert!(validate_rw_path("~/.config/gh", cwd, home).is_err());
        assert!(validate_rw_path("~/.config/buildq", cwd, home).is_err());
        assert!(validate_rw_path("~/.config", cwd, home).is_err());
        assert!(validate_rw_path("~/.cargo", cwd, home).is_ok());
        assert!(validate_rw_path("~/.cache/uv", cwd, home).is_ok());
    }
}
