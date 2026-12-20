//! The host's ordinary headless pilots. No other endpoint can be supplied.
mod advisor;
mod capacity;
mod catalog;
mod clearance;
mod identity;
mod industry;
mod inventory;
mod ipc;
mod market;
mod motion;
mod navigation;
mod overview;
mod pilot;
mod provision;
mod runtime;
mod settings;
mod sight;
mod social;
mod windows;
mod wire;
mod work;
use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "Crucysian Player Bots • host controls for your own universe")]
struct Options {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read settings and this machine's recommendation. Never returns credentials.
    Settings,
    /// Accept the Setup draft on standard input.
    Configure,
    /// Enrol this Windows user on a dedicated host without an interactive profile.
    EnrolHeadless,
    /// Enrol only the selected pool, before the server opens the database.
    Prepare,
    /// Stay connected to this installation until the server closes.
    Run,
    /// Stream live UTF-8 observations for the native owner dashboard.
    Monitor {
        #[arg(long)]
        changes: bool,
    },
    /// Show the current status once.
    Status {
        /// Omit individual pilots, activity and the time series.
        #[arg(long)]
        summary: bool,
        /// Include recent performance charts without the roster or events.
        #[arg(long, conflicts_with = "summary")]
        history: bool,
    },
    /// Set this run's manual total. Excess pilots dock before signing out.
    Admit {
        count: usize,
        /// Only apply to the run that started at this UTC epoch second.
        #[arg(long, requires = "expected")]
        started: Option<u64>,
        /// Only apply if the live target still matches this number.
        #[arg(long, requires = "started")]
        expected: Option<usize>,
    },
    /// Pause, resume or recall pilots, or turn off paid decisions until restart.
    Control {
        action: overview::Action,
        #[arg(long)]
        slot: Option<usize>,
    },
}

fn local<F: std::future::Future<Output = Result<()>>>(future: F) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future)
}
fn main() -> Result<()> {
    match Options::parse().command {
        Command::Settings => settings::describe(),
        Command::Configure => settings::configure(),
        Command::EnrolHeadless => windows::enrol(),
        Command::Prepare => provision::prepare(),
        Command::Run => tokio::runtime::Builder::new_multi_thread()
            .worker_threads((windows::Host::now()?.threads / 3).clamp(1, 8))
            .enable_all()
            .build()?
            .block_on(runtime::run()),
        Command::Monitor { changes } => local(ipc::monitor(
            false,
            if changes {
                ipc::View::Changes
            } else {
                ipc::View::Full
            },
        )),
        Command::Status { summary, history } => local(ipc::monitor(
            true,
            if summary {
                ipc::View::Summary
            } else if history {
                ipc::View::History
            } else {
                ipc::View::Full
            },
        )),
        Command::Admit {
            count,
            started,
            expected,
        } => local(ipc::admit(count, started.zip(expected))),
        Command::Control { action, slot } => local(ipc::control(action, slot)),
    }
}
