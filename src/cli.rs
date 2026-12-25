use crate::error::*;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;

const HELP: &str = "Usage: buildq [--lane NAME | --fast | --check | --light] [--] COMMAND [ARG ...]
       buildq --remote PROFILE [--] COMMAND [ARG ...]
       buildq status [--local] [--all | --lane NAME] [--json]
       buildq wait [ID|PID|DIRECTORY] [--lane NAME]
       buildq cancel ID|PID [--lane NAME]
       buildq logs [--last N] [--json] [--lane NAME]

Run one foreground command per lane in FIFO order. Use -- before a
reserved word or dash-prefixed program. The fast aliases share one lane.
Wait observes the initial matches (default cwd). Cancel requests TERM.
Status is read-only. Use --local to skip remote probes.
Tickets and logs store arguments and paths verbatim. Keep secrets off
the command line. Remote sync can include ignored files.
Use -h or --help for help and --version for the version.";
pub enum Action {
    Print(&'static str),
    Run(Vec<OsString>, Option<String>),
    Status { local: bool, all: bool, json: bool },
    Wait(Option<OsString>),
    Cancel(OsString),
    Logs { last: Option<usize>, json: bool },
}
pub struct Cli {
    pub lane: String,
    pub action: Action,
}
pub fn name(v: &str) -> bool {
    (1..=64).contains(&v.len())
        && v.as_bytes()[0].is_ascii_alphanumeric()
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
fn help(verb: &str) -> Action {
    Action::Print(match verb {
        "status" => {
            "Usage: buildq status [--local] [--json] [--lane NAME | --all]\nUse --local to skip remote probes."
        }
        "wait" => {
            "Usage: buildq wait [ID|PID|DIRECTORY] [--lane NAME]\nWait for current matches. Defaults to cwd."
        }
        "cancel" => {
            "Usage: buildq cancel ID|PID [--lane NAME]\nRequest termination without waiting."
        }
        "logs" => {
            "Usage: buildq logs [--last N] [--json] [--lane NAME]\nNewest completion records first."
        }
        _ => HELP,
    })
}
pub fn parse(args: Vec<OsString>) -> Result<Cli> {
    let mut lane = None;
    let mut remote = None;
    let mut verb = "";
    let (mut json, mut all, mut local) = (false, false, false);
    let mut last = None;
    let mut selector = None;
    let mut it = args.into_iter();
    let action = loop {
        let Some(arg) = it.next() else {
            break match verb {
                "status" => Action::Status { local, all, json },
                "logs" => Action::Logs { last, json },
                "wait" => Action::Wait(selector),
                "cancel" => {
                    Action::Cancel(selector.ok_or_else(|| usage("cancel requires a selector"))?)
                }
                _ => return Err(usage(HELP)),
            };
        };
        let word = arg.to_str().unwrap_or("");
        let mut value = || {
            it.next()
                .and_then(|s| s.into_string().ok())
                .ok_or_else(|| usage(format!("{word} requires a value")))
        };
        match word {
            "-h" | "--help" => break help(verb),
            "--version" | "-V" if verb.is_empty() => {
                break Action::Print(concat!("buildq ", env!("CARGO_PKG_VERSION")));
            }
            "--lane" | "--fast" | "--light" | "--check" => {
                let n = if word == "--lane" {
                    value()?
                } else {
                    "fast".into()
                };
                if !name(&n) || lane.replace(n).is_some() || remote.is_some() || all {
                    return Err(usage("invalid or conflicting lane"));
                }
            }
            "--remote" if verb.is_empty() => {
                let p = value()?;
                if !name(&p) || remote.replace(p).is_some() || lane.is_some() {
                    return Err(usage("invalid or conflicting remote profile"));
                }
            }
            "--all" if verb == "status" && lane.is_none() => all = true,
            "--local" if verb == "status" => local = true,
            "--json" if matches!(verb, "status" | "logs") => json = true,
            "--last" if verb == "logs" && last.is_none() => {
                let n = value()?;
                last = Some(
                    n.parse()
                        .ok()
                        .filter(|_| n.bytes().all(|c| c.is_ascii_digit()))
                        .ok_or_else(|| usage("expected a nonnegative count"))?,
                )
            }
            "--" if verb.is_empty() => {
                let command: Vec<_> = it.collect();
                if command.is_empty() {
                    return Err(usage(HELP));
                }
                break Action::Run(command, remote);
            }
            _ if arg.as_bytes().starts_with(b"-") => {
                return Err(usage(format!(
                    "unknown or conflicting option {}",
                    arg.to_string_lossy()
                )));
            }
            _ if verb.is_empty() => {
                verb = match word {
                    "status" => "status",
                    "wait" => "wait",
                    "logs" => "logs",
                    "cancel" => "cancel",
                    _ => break Action::Run(std::iter::once(arg).chain(it).collect(), remote),
                };
                if remote.is_some() {
                    return Err(usage("use --remote PROFILE -- COMMAND"));
                }
            }
            _ if matches!(verb, "wait" | "cancel") && selector.is_none() => selector = Some(arg),
            _ => return Err(usage(format!("unexpected {verb} operand"))),
        }
    };
    Ok(Cli {
        lane: lane.unwrap_or_else(|| "main".into()),
        action,
    })
}

pub fn safe(s: &str) -> String {
    s.chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}
pub fn quote(value: &OsStr) -> String {
    let v = value.to_string_lossy();
    if !v.is_empty()
        && v.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&c))
    {
        v.into_owned()
    } else {
        format!("'{}'", v.replace('\'', "'\"'\"'"))
    }
}
pub fn command<T: AsRef<OsStr>>(a: &[T], len: usize) -> String {
    let text = a
        .iter()
        .map(|x| quote(x.as_ref()))
        .collect::<Vec<_>>()
        .join(" ");
    let line = safe(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    if len == 140 && line.chars().count() > 140 {
        format!("{}...", line.chars().take(137).collect::<String>())
    } else {
        line.chars().take(len).collect()
    }
}
