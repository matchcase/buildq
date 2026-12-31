use crate::error::*;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;

const HELP: &str = "Usage: buildq [--lane NAME | --fast | --check | --light] [--name LABEL] [--max SECONDS] [--exclusive] [--no-pause] [--sandbox | --no-sandbox] [--no-net] [--sandbox-rw PATH]... [--] COMMAND [ARG ...]
       buildq --remote PROFILE [--] COMMAND [ARG ...]
       buildq status [--local] [--all | --lane NAME] [--json]
       buildq wait [ID|PID|NAME|DIRECTORY] [--lane NAME]
       buildq cancel ID|PID|NAME [--lane NAME]
       buildq logs [--last N] [--json] [--lane NAME]

Run one foreground command per lane in FIFO order. Use -- before a
reserved word or dash-prefixed program. The fast aliases share one lane.
--name labels a job in status, logs, wait, and cancel. --max enforces a
runtime limit in seconds (exit 124, excluding pauses). --exclusive
serializes across lanes. --no-pause stops instead of pausing on heat.
--sandbox isolates writes to cwd and a private /tmp via bubblewrap
(Linux; --no-net disables network, --sandbox-rw PATH adds writable dirs,
--no-sandbox opts out of [local].sandbox).
Wait observes the initial matches (default cwd) across all local lanes. Cancel requests TERM.
Status is read-only. Use --local to skip remote probes.
Tickets and logs store arguments and paths verbatim. Keep secrets off
the command line. Remote sync can include ignored files.
Use -h or --help for help and --version for the version.";
#[derive(Debug, Default, Clone)]
pub struct RunOpts {
    pub name: Option<String>,
    pub max_seconds: Option<u64>,
    pub exclusive: bool,
    pub no_pause: bool,
    pub sandbox: Option<bool>,
    pub no_net: bool,
    pub sandbox_rw: Vec<String>,
}
impl RunOpts {
    pub fn has_local_only(&self) -> bool {
        self.name.is_some()
            || self.max_seconds.is_some()
            || self.exclusive
            || self.no_pause
            || self.sandbox.is_some()
            || self.no_net
            || !self.sandbox_rw.is_empty()
    }
}
pub enum Action {
    Print(&'static str),
    Run(Vec<OsString>, Option<String>, RunOpts),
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
fn label_ok(v: &str) -> bool {
    !v.is_empty() && v.chars().count() <= 120 && !v.chars().any(char::is_control)
}
fn help(verb: &str) -> Action {
    Action::Print(match verb {
        "status" => {
            "Usage: buildq status [--local] [--json] [--lane NAME | --all]\nUse --local to skip remote probes."
        }
        "wait" => {
            "Usage: buildq wait [ID|PID|NAME|DIRECTORY] [--lane NAME]\nWait for current matches. Defaults to cwd."
        }
        "cancel" => {
            "Usage: buildq cancel ID|PID|NAME [--lane NAME]\nRequest termination without waiting."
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
    let mut opts = RunOpts::default();
    let mut verb = "";
    let (mut json, mut all, mut local) = (false, false, false);
    let mut last = None;
    let mut selector = None;
    let mut it = args.into_iter();
    let action = loop {
        let Some(arg) = it.next() else {
            if opts.has_local_only() {
                return Err(usage(
                    "run options (--name, --max, --exclusive, --no-pause, --sandbox*) apply only to runs",
                ));
            }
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
                break Action::Print(concat!("buildq ", env!("BUILDQ_VERSION")));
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
                if !name(&p)
                    || remote.replace(p).is_some()
                    || lane.is_some()
                    || opts.has_local_only()
                {
                    return Err(usage("invalid or conflicting remote profile"));
                }
            }
            "--name" if verb.is_empty() && remote.is_none() => {
                let v = value()?;
                if !label_ok(&v) || opts.name.replace(v).is_some() {
                    return Err(usage("invalid or duplicate --name"));
                }
            }
            "--max" if verb.is_empty() && remote.is_none() => {
                let v = value()?;
                let secs = v
                    .parse::<u64>()
                    .ok()
                    .filter(|&n| v.bytes().all(|c| c.is_ascii_digit()) && (1..=86_400).contains(&n))
                    .ok_or_else(|| usage("expected --max seconds in 1..=86400"))?;
                if opts.max_seconds.replace(secs).is_some() {
                    return Err(usage("duplicate --max"));
                }
            }
            "--exclusive" if verb.is_empty() && remote.is_none() => {
                if std::mem::replace(&mut opts.exclusive, true) {
                    return Err(usage("duplicate --exclusive"));
                }
            }
            "--no-pause" if verb.is_empty() && remote.is_none() => {
                if std::mem::replace(&mut opts.no_pause, true) {
                    return Err(usage("duplicate --no-pause"));
                }
            }
            "--sandbox" if verb.is_empty() && remote.is_none() => {
                if opts.sandbox.replace(true).is_some() {
                    return Err(usage("duplicate or conflicting --sandbox"));
                }
            }
            "--no-sandbox" if verb.is_empty() && remote.is_none() => {
                if opts.no_net
                    || !opts.sandbox_rw.is_empty()
                    || opts.sandbox.replace(false).is_some()
                {
                    return Err(usage("duplicate or conflicting --no-sandbox"));
                }
            }
            "--no-net" if verb.is_empty() && remote.is_none() => {
                if opts.sandbox == Some(false) || std::mem::replace(&mut opts.no_net, true) {
                    return Err(usage("duplicate or conflicting --no-net"));
                }
            }
            "--sandbox-rw" if verb.is_empty() && remote.is_none() => {
                if opts.sandbox == Some(false) {
                    return Err(usage("--sandbox-rw conflicts with --no-sandbox"));
                }
                let p = value()?;
                if p.is_empty() || p.len() > 4096 || p.chars().any(char::is_control) {
                    return Err(usage("invalid --sandbox-rw path"));
                }
                opts.sandbox_rw.push(p);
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
                break Action::Run(command, remote, opts);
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
                    _ => {
                        break Action::Run(std::iter::once(arg).chain(it).collect(), remote, opts);
                    }
                };
                if remote.is_some() {
                    return Err(usage("use --remote PROFILE -- COMMAND"));
                }
                if opts.has_local_only() {
                    return Err(usage(
                        "run options (--name, --max, --exclusive, --no-pause, --sandbox*) apply only to runs",
                    ));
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
    display_command(&text, len)
}
fn display_command(text: &str, len: usize) -> String {
    let line = safe(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    if len == 140 && line.chars().count() > 140 {
        format!("{}...", line.chars().take(137).collect::<String>())
    } else {
        line.chars().take(len).collect()
    }
}

pub fn status(rows: Vec<serde_json::Value>, json: bool) -> Result<u8> {
    use std::io::{self, Write};
    let mut out = io::stdout().lock();
    if json {
        writeln!(out, "{}", serde_json::json!({"version":1,"queues":rows}))?;
        return Ok(0);
    }
    for q in rows {
        let clean = |v: &serde_json::Value| safe(v.as_str().unwrap_or("?"));
        if let Some(p) = q["profile"].as_str() {
            write!(out, "{}: ", safe(p))?
        }
        write!(
            out,
            "queue: {} ({} lane)",
            clean(&q["path"]),
            clean(&q["lane"])
        )?;
        let Some(jobs) = q["jobs"].as_array() else {
            writeln!(out, " (not readable here: {})", clean(&q["error"]))?;
            continue;
        };
        writeln!(out)?;
        if let Some(s) = q["admission_error"].as_str() {
            writeln!(out, "unsafe for admission: {}", safe(s))?
        }
        if jobs.is_empty() {
            writeln!(out, "Build queue is empty.")?;
            continue;
        }
        for j in jobs {
            let ticket = clean(&j["ticket"]);
            let id = if j["id"].is_null() {
                ticket.trim_end_matches(".job").into()
            } else {
                j["id"].to_string()
            };
            let args: Vec<_> = j["argv"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str())
                .collect();
            let cmd = if args.is_empty() {
                display_command(j["command"].as_str().unwrap_or("?"), 140)
            } else {
                command(&args, 140)
            };
            let label = j["name"]
                .as_str()
                .map(|s| format!("[{}] ", safe(s)))
                .unwrap_or_default();
            let state = match (j["state"].as_str(), j["gate"].as_str()) {
                (Some("paused"), Some(g)) => g.to_owned(),
                (Some("gated"), Some(g)) => format!("gated:{g}"),
                _ => clean(&j["state"]),
            };
            write!(
                out,
                "#{id:<4} {:11} {:>7}  {label}{cmd}  in {}",
                state,
                crate::logs::age(j["age_seconds"].as_f64().unwrap_or(0.)),
                clean(&j["directory"])
            )?;
            if let Some(pid) = j["pid"].as_i64() {
                write!(out, "  pid {pid}")?
            }
            if let Some(e) = j["ordering_error"].as_str() {
                write!(out, "  {ticket}: {}", safe(e))?
            }
            writeln!(out)?;
        }
        let gated = q["gated"].as_u64().unwrap_or(0);
        let paused = q["paused"].as_u64().unwrap_or(0);
        let mut parts = vec![format!("{} running", q["running"])];
        if paused > 0 {
            parts.push(format!("{paused} paused"));
        }
        if gated > 0 {
            parts.push(format!("{gated} gated"));
        }
        parts.push(format!("{} waiting", q["waiting"]));
        writeln!(out, "{}", parts.join(", "))?;
    }
    Ok(0)
}
