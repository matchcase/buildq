use std::{path::Path, process::Command};

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn main() {
    let base = env!("CARGO_PKG_VERSION");
    let head_path = Path::new(".git/HEAD");
    let version = if head_path.exists() {
        println!("cargo:rerun-if-changed=.git/HEAD");
        if let Ok(head) = std::fs::read_to_string(head_path)
            && let Some(ref_path) = head.trim().strip_prefix("ref: ")
        {
            let full = Path::new(".git").join(ref_path);
            if full.exists() {
                println!("cargo:rerun-if-changed={}", full.display());
            }
        }
        if Path::new(".git/packed-refs").exists() {
            println!("cargo:rerun-if-changed=.git/packed-refs");
        }
        if let Some(sha) = git(&["rev-parse", "--short=7", "HEAD"]) {
            let dirty = git(&["status", "--porcelain"]).is_some();
            let suffix = if dirty { "-dirty" } else { "" };
            match git(&["show", "-s", "--format=%cs", "HEAD"]) {
                Some(date) => format!("{base} ({sha}{suffix} {date})"),
                None => format!("{base} ({sha}{suffix})"),
            }
        } else {
            base.to_owned()
        }
    } else {
        base.to_owned()
    };
    println!("cargo:rustc-env=BUILDQ_VERSION={version}");
}
