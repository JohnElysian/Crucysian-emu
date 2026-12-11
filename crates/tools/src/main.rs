use anyhow::Result;
use clap::{Parser, Subcommand};
use crucysian_tools::Config;
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Crucysian local tools")]
struct Args {
    #[arg(long, default_value = "config/default.toml", global = true)]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Check the settings in config/default.toml and config/local.toml.
    Validate,
}
fn main() {
    if let Err(e) = run() {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}
fn run() -> Result<()> {
    let args = Args::parse();
    match args.command {
        Command::Validate => {
            Config::load(&args.config)?;
            println!("Your settings are valid.");
        }
    }
    Ok(())
}
