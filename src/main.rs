mod cargo_guard;
mod cli;
mod config;
mod disk;
mod error;
mod fs;
mod logs;
mod queue;
mod remote;
mod supervise;
use cli::Action;
use error::*;
use std::{env, process::ExitCode};
fn main() -> ExitCode {
    let code = run().unwrap_or_else(Error::report);
    remote::stream::finish_diagnostics();
    code.into()
}
fn run() -> Result<u8> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.first().is_some_and(|x| x == "--supervise") {
        return supervise::supervisor(&args[1..]);
    }
    if args.first().is_some_and(|x| x == "--remote-run") {
        remote::stream::enable_diagnostics();
        return remote::entry(&args[1..], &mut supervise::Events::new()?);
    }
    let cli = cli::parse(args)?;
    let lane = &cli.lane;
    if let Action::Print(s) = cli.action {
        println!("{s}");
        return Ok(0);
    }
    if let Action::Run(a, _, _) = &cli.action {
        cargo_guard::check(a)?
    }
    let s = config::Settings::new()?;
    if lane == "fast" {
        if config::local(&s).is_ok_and(|c| c.is_exclusive("main")) {
            warn("--fast lane (waits for a gap between exclusive main-lane jobs)")
        } else {
            warn("--fast lane (short checks run in parallel with the main queue)")
        }
    }
    let ev = &mut supervise::Events::new()?;
    match cli.action {
        Action::Print(_) => unreachable!(),
        Action::Run(a, None, opts) => supervise::submit(&s, lane, a, opts, ev),
        Action::Run(a, Some(p), _) => {
            remote::stream::enable_diagnostics();
            remote::submit(&s, &p, a, ev)
        }
        Action::Wait(sel) => queue::wait(
            &queue::LanePaths::writable(&s, lane)?,
            ev,
            sel.as_deref().unwrap_or(s.cwd.as_os_str()),
        ),
        Action::Cancel(sel) => queue::cancel(&queue::LanePaths::writable(&s, lane)?, ev, &sel),
        Action::Logs { last, json } => logs::show(&s, lane, last, json),
        Action::Status { local, all, json } => {
            let mut rows = queue::snapshots(&s, lane, all, ev)?;
            if !local && !s.remote {
                remote::observe(&s, &mut rows, ev)?
            }
            cli::status(rows, json)
        }
    }
}
