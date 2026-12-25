use crate::{cli, error::*};
use std::{ffi::OsString, os::unix::ffi::OsStrExt, path::Path};

const VALUE: &str = "-p --package --exclude -j --jobs --features -F --test --bin --example --bench --target --target-dir --manifest-path --profile --message-format --color --config -Z --lockfile-path -C";
pub fn check(a: &[OsString]) -> Result<()> {
    if Path::new(&a[0]).file_name().is_none_or(|x| x != "cargo") {
        return Ok(());
    }
    let mut args = a[1..].iter().filter(|v| !v.as_bytes().starts_with(b"+"));
    let Some(sub @ ("test" | "t" | "bench")) = args.next().and_then(|x| x.to_str()) else {
        return Ok(());
    };
    let mut filters = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if !arg.as_bytes().starts_with(b"-") {
            filters.push(arg)
        } else if VALUE.split_whitespace().any(|v| v == arg) {
            args.next();
        }
    }
    if filters.len() > 1 {
        let names = cli::command(&filters, usize::MAX);
        return Err(usage(format!(
            "not queued: cargo {sub} takes one filter before --, got {} ({names}). Try cargo {sub} -- {names}",
            filters.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filters() {
        for flag in VALUE.split_whitespace() {
            for sub in ["test", "t", "bench"] {
                let mut a: Vec<_> = [
                    "/bin/cargo",
                    "+stable",
                    sub,
                    flag,
                    "x",
                    "--color=never",
                    "-pfoo",
                    "one",
                    "--",
                    "two",
                ]
                .map(OsString::from)
                .into();
                check(&a).unwrap();
                a.insert(7, "extra".into());
                assert_eq!(check(&a).unwrap_err().0, 2);
            }
        }
    }
}

#[derive(Default)]
pub struct Cargo {
    pub detected: bool,
    pub offline: bool,
    pub metadata: Vec<OsString>,
    pub fetch: Vec<OsString>,
    pub toolchain: Option<OsString>,
}
fn canonical(s: &str) -> &str {
    match s {
        "r" => "run",
        "b" => "build",
        "t" => "test",
        "c" => "check",
        "d" => "doc",
        "s" => "search",
        _ => s,
    }
}
fn inspect_words(
    words: &[String],
    deny: &[String],
    policy: &mut Cargo,
    depth: usize,
) -> Result<()> {
    if depth > 8 {
        return Err(usage("too many nested shells"));
    }
    for (i, w) in words.iter().enumerate() {
        let base = Path::new(w)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if matches!(base, "sh" | "bash" | "dash" | "zsh" | "ksh") {
            let mut flags = words[i + 1..].iter();
            while let Some(flag) = flags.next() {
                if !flag.starts_with('-') {
                    break;
                }
                if flag.contains('c') {
                    let script = flags.next().ok_or_else(|| usage("missing shell script"))?;
                    let split =
                        shlex::split(script).ok_or_else(|| usage("malformed shell text"))?;
                    inspect_words(&split, deny, policy, depth + 1)?;
                    break;
                }
            }
        }
        if base != "cargo" {
            continue;
        }
        policy.detected = true;
        let mut args = words[i + 1..].iter().peekable();
        let mut sub = false;
        while let Some(a) = args.next() {
            if a == "--" {
                break;
            }
            if ["--target-dir", "--artifact-dir", "--config"]
                .iter()
                .any(|p| a.starts_with(p))
            {
                return Err(usage(
                    "remote Cargo output and config overrides are forbidden",
                ));
            }
            if a.starts_with('+') {
                policy.toolchain = Some(a.into());
                continue;
            }
            if matches!(a.as_str(), "--offline" | "--frozen") {
                policy.offline = true
            }
            let flag = a.split('=').next().unwrap();
            if matches!(
                flag,
                "--manifest-path"
                    | "--target"
                    | "--features"
                    | "-F"
                    | "--all-features"
                    | "--no-default-features"
                    | "--locked"
                    | "--frozen"
            ) || flag.starts_with("-F")
            {
                let mut v = vec![a.into()];
                if a == flag
                    && VALUE.split_whitespace().any(|f| f == flag)
                    && let Some(val) = args.next()
                {
                    v.push(val.into())
                }
                if matches!(
                    flag,
                    "--manifest-path" | "--target" | "--locked" | "--frozen"
                ) {
                    policy.fetch.extend(v.clone())
                }
                if flag == "--target" {
                    v[0] = a.replacen("--target", "--filter-platform", 1).into()
                }
                policy.metadata.extend(v);
                continue;
            }
            if !sub && !a.starts_with('-') {
                if deny.iter().any(|d| canonical(d) == canonical(a)) {
                    return Err(usage(format!("remote Cargo {a} denied by profile")));
                }
                sub = true
            }
        }
    }
    Ok(())
}
pub fn inspect(a: &[OsString], deny: &[String]) -> Result<Cargo> {
    check(a)?;
    let mut policy = Cargo::default();
    let words: Vec<_> = a.iter().map(|x| x.to_string_lossy().into_owned()).collect();
    inspect_words(&words, deny, &mut policy, 0)?;
    Ok(policy)
}
