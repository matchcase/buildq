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
