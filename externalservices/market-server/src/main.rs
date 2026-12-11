use anyhow::{Context, Result, ensure};
use clap::Parser;
use crucysian_tools::Config;
use market_common::crucible::seed_is_current;
use rusqlite::{Connection, OpenFlags};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddrV4},
    path::PathBuf,
    sync::Arc,
};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

mod rpc;
mod state;

#[derive(Parser)]
#[command(about = "Crucysian market server, started by Crucysian")]
struct Args {
    #[arg(long, default_value = "config/default.toml")]
    config: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(EnvFilter::new("warn"))
        .with_writer(std::io::stderr).init();
    let args = Args::parse();
    let game = Config::load(args.config)?;
    let mut secret = [0u8; 32];
    std::io::stdin().read_exact(&mut secret).context("Start the market with Start.bat")?;
    let (parent_closed, stopped) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().name("market-parent".into()).spawn(move || {
        // The game host retains the other end of this pipe for its lifetime.
        let _ = std::io::stdin().read(&mut [0u8; 1]);
        let _ = parent_closed.send(());
    })?;

    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let database = PathBuf::from(game.runtime.database);
    let runtime = async {
        {
            let db = Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            ensure!(seed_is_current(&db, game.market.seed.as_str())?,
                "Open Setup.bat to apply your market seed profile");
        }
        let runtime = state::MarketRuntime::load(&database).await?;
        writeln!(std::io::stdout(), "{address}")?;
        std::io::stdout().flush()?;
        rpc::serve(runtime, listener, Arc::from(secret)).await
    };
    tokio::select! {
        result = runtime => result,
        _ = stopped => Ok(()),
    }
}
