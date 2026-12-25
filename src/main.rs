mod cargo_guard;
mod cli;
mod error;
use error::*;
use std::{env, process::ExitCode};
fn main() -> ExitCode {
    run().unwrap_or_else(Error::report).into()
}
fn run() -> Result<u8> {
    let cli = cli::parse(env::args_os().skip(1).collect())?;
    match cli.action {
        cli::Action::Print(s) => {
            println!("{s}");
            Ok(0)
        }
        cli::Action::Run(a, _) => {
            cargo_guard::check(&a)?;
            Err(fail("queue unavailable"))
        }
        _ => Err(fail("queue unavailable")),
    }
}
