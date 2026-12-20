//! rattcp: a nuttcp-style TCP and UDP throughput tester with a live terminal dashboard.

mod args;
mod client;
mod diag;
mod diagnose;
mod model;
mod monitor;
mod proto;
mod report;
mod selftest;
mod server;
mod sys;
mod tui;
mod units;
mod worker;

use std::process::ExitCode;
use std::signal::{Signal, Signals};

use crate::args::Parsed;

fn main() -> ExitCode {
    // Signals are read from a descriptor, which has to exist before any thread starts.
    // With them blocked, Ctrl-C ends a test cleanly and still prints its summary.
    let signals = match Signals::new(&[Signal::Interrupt, Signal::Terminate]) {
        Ok(set) => Some(set),
        Err(_) => None,
    };

    let mut words: Vec<String> = Vec::new();
    let mut first = true;
    for word in std::env::args() {
        if first {
            first = false;
        } else {
            words.push(word);
        }
    }

    let cfg = match args::parse(words.as_slice()) {
        Ok(Parsed::Run(cfg)) => cfg,
        Ok(Parsed::Help) => {
            println!("{}", args::usage());
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Version) => {
            println!("rattcp {}", model::VERSION);
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::SelfTest) => return ExitCode::from(selftest::run()),
        Err(message) => {
            eprintln!("rattcp: {}", message);
            eprintln!("Try 'rattcp --help'.");
            return ExitCode::from(2);
        }
    };

    let status = if cfg.server {
        server::run(&cfg, signals.as_ref())
    } else if cfg.diag {
        diagnose::run(&cfg, signals.as_ref())
    } else {
        client::run(&cfg, signals.as_ref())
    };
    ExitCode::from(status)
}
