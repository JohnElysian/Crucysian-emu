//! Supervise the market subprocess from the normal game-server launch.
use anyhow::{Context, Result, ensure};
use rsa::rand_core::{OsRng, RngCore};
use std::{
    io::{BufRead, BufReader, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, mpsc},
    time::Duration,
};

pub struct MarketProcess {
    child: Child,
    parent_pipe: Option<ChildStdin>,
}

impl MarketProcess {
    pub fn start(config: &Path) -> Result<(Self, Arc<market_common::rpc::Client>)> {
        let executable = match std::env::var_os("CRUCYSIAN_MARKET_SERVER") {
            Some(path) => PathBuf::from(path),
            None => std::env::current_exe()?.with_file_name(if cfg!(windows) {
                "crucysian-market-server.exe"
            } else {
                "crucysian-market-server"
            }),
        };
        let mut command = Command::new(executable);
        command.arg("--config").arg(config)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut secret = [0u8; 32];
        OsRng.try_fill_bytes(&mut secret)?;
        let child = command.spawn().context("Open Setup.bat to prepare the market server")?;
        let mut market = Self { child, parent_pipe: None };
        let mut pipe = market.child.stdin.take().context("Market parent pipe missing")?;
        pipe.write_all(&secret)?;
        market.parent_pipe = Some(pipe);

        let stdout = market.child.stdout.take().context("Market readiness pipe missing")?;
        let (ready, address) = mpsc::sync_channel(1);
        let reader = std::thread::Builder::new().name("market-readiness".into()).spawn(move || {
            let mut line = String::new();
            let reply = BufReader::new(stdout).read_line(&mut line).map(|_| line);
            let _ = ready.send(reply);
        })?;
        let outcome = address.recv_timeout(Duration::from_secs(45));
        let line = match outcome {
            Ok(reply) => reply?,
            Err(error) => {
                drop(market);
                let _ = reader.join();
                return Err(error).context("The market server did not become ready");
            }
        };
        let _ = reader.join();
        ensure!(!line.trim().is_empty(), "The market server stopped during startup. Open Setup.bat or check the server log.");
        let address: SocketAddr = line.trim().parse().context("Invalid market server readiness response")?;
        ensure!(address.ip().is_loopback() && address.port() != 0, "Market endpoint must be local");
        Ok((market, Arc::new(market_common::rpc::Client::new(address, Arc::from(secret)))))
    }
}

impl Drop for MarketProcess {
    fn drop(&mut self) {
        drop(self.parent_pipe.take());
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
