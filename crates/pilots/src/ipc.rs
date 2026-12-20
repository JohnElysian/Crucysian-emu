//! Owner console. A local Windows pipe has no network listener, no history
//! on disk, and no game commands. New connections prove the Windows owner's key
//! on fresh nonces. A closed dashboard costs no roster formatting or writes.
use crate::{
    overview::{Action, Desk, Frame},
    settings::{self, Installed, OWNER},
};
use anyhow::{Context, Result, bail, ensure};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    io::{self, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeServer},
    sync::Semaphore,
    time::{sleep, timeout},
};
use zeroize::Zeroizing;
type Master = Arc<Zeroizing<Vec<u8>>>;
const MAX_FRAME: usize = 48 * 1024 * 1024;
const LIMIT: Duration = Duration::from_secs(6);
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Request {
    Overview {
        detail: bool,
    },
    History,
    Changes {
        after: u64,
    },
    Admit {
        count: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<(u64, usize)>,
    },
    Command {
        action: Action,
        slot: Option<usize>,
    },
}
fn mac(seed: &[u8], domain: u8, challenge: &[u8], content: &[u8]) -> Hmac<Sha256> {
    let mut h = Hmac::<Sha256>::new_from_slice(seed).expect("any key length");
    h.update(b"Crucysian/PlayerBots/management/v1");
    h.update(&[domain]);
    h.update(challenge);
    h.update(content);
    h
}
fn path(seed: &[u8]) -> String {
    let tag = mac(seed, 0, &[], &[]).finalize().into_bytes();
    format!(
        r"\\.\pipe\Crucysian-PlayerBots-{}",
        settings::hex(&tag[..16])
    )
}
pub struct Server {
    next: NamedPipeServer,
    path: String,
    seed: Master,
}
impl Server {
    pub fn open(seed: Master) -> Result<Self> {
        let path = path(&seed);
        let next = crate::windows::owner_pipe(&path, true)?;
        Ok(Self { next, path, seed })
    }
    pub async fn serve(mut self, desk: Arc<Desk>) -> Result<()> {
        let budget = Arc::new(Semaphore::new(4));
        loop {
            let permit = budget.clone().acquire_owned().await?;
            self.next.connect().await?;
            let next = crate::windows::owner_pipe(&self.path, false)?;
            let pipe = std::mem::replace(&mut self.next, next);
            let (seed, d) = (self.seed.clone(), desk.clone());
            tokio::spawn(async move {
                let _permit = permit;
                let _ = timeout(LIMIT, respond(pipe, &seed, &d)).await;
            });
        }
    }
}
async fn respond(mut p: NamedPipeServer, seed: &[u8], desk: &Desk) -> Result<()> {
    let nonce = settings::random::<32>()?;
    p.write_all(&nonce).await?;
    let n = p.read_u16_le().await? as usize;
    ensure!((1..=256).contains(&n), "Invalid owner request");
    let mut data = vec![0; n];
    let mut tag = [0u8; 32];
    p.read_exact(&mut data).await?;
    p.read_exact(&mut tag).await?;
    mac(seed, 1, &nonce, &data)
        .verify_slice(&tag)
        .map_err(|_| anyhow::anyhow!("Not owner"))?;
    let answer = match serde_json::from_slice::<Request>(&data)? {
        Request::Overview { detail } => serde_json::to_vec(&desk.report(detail))?,
        Request::History => serde_json::to_vec(&desk.history())?,
        Request::Changes { after } => serde_json::to_vec(&desk.changes(after))?,
        Request::Admit { count, expected } => serde_json::to_vec(&desk.admit(count, expected))?,
        Request::Command { action, slot } => {
            serde_json::to_vec(&desk.control(action, slot).is_ok())?
        }
    };
    ensure!(answer.len() <= MAX_FRAME, "Roster is too large");
    p.write_u32_le(u32::try_from(answer.len())?).await?;
    p.write_all(&answer).await?;
    p.write_all(&mac(seed, 2, &tag, &answer).finalize().into_bytes())
        .await?;
    // A named pipe discards unread bytes when the last server handle closes.
    ensure!(p.read_u8().await? == 1, "Client did not read the status");
    Ok(())
}
async fn request(seed: &[u8], request: Request) -> Result<Option<Vec<u8>>> {
    timeout(LIMIT, async {
        let name = path(seed);
        let mut p = loop {
            match ClientOptions::new().open(&name) {
                Ok(pipe) => break pipe,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) if e.raw_os_error() == Some(231) => sleep(Duration::from_millis(30)).await,
                Err(e) => return Err(e).context("Cannot open the local Player Bots owner channel"),
            }
        };
        let mut nonce = [0u8; 32];
        p.read_exact(&mut nonce).await?;
        let data = serde_json::to_vec(&request)?;
        let tag = mac(seed, 1, &nonce, &data).finalize().into_bytes();
        p.write_u16_le(u16::try_from(data.len())?).await?;
        p.write_all(&data).await?;
        p.write_all(&tag).await?;
        let n = p.read_u32_le().await? as usize;
        ensure!((1..=MAX_FRAME).contains(&n), "Invalid manager response");
        let mut answer = vec![0; n];
        let mut response = [0u8; 32];
        p.read_exact(&mut answer).await?;
        p.read_exact(&mut response).await?;
        mac(seed, 2, &tag, &answer)
            .verify_slice(&response)
            .map_err(|_| anyhow::anyhow!("Unexpected manager"))?;
        p.write_u8(1).await?;
        Ok(Some(answer))
    })
    .await
    .context("Player manager is busy")?
}
pub async fn admit(count: usize, expected: Option<(u64, usize)>) -> Result<()> {
    let seed = settings::owner(false)?;
    let answer = request(&seed, Request::Admit { count, expected })
        .await?
        .context("Player Bots are offline")?;
    let accepted: std::result::Result<usize, String> = serde_json::from_slice(&answer)?;
    match accepted {
        Ok(target) => println!("Temporary population target {target}"),
        Err(reason) => bail!("{reason}"),
    }
    Ok(())
}
pub async fn control(action: Action, slot: Option<usize>) -> Result<()> {
    let seed = settings::owner(false)?;
    let answer = request(&seed, Request::Command { action, slot })
        .await?
        .context("Player Bots are offline")?;
    ensure!(answer == b"true", "Control is not available for that pilot");
    Ok(())
}
#[derive(Deserialize)]
pub(crate) struct Summary {
    pub online: usize,
    #[serde(default)]
    pub launch_free_mib: u64,
    pub private_resident_mib: Option<u64>,
}
pub fn summary() -> Option<Summary> {
    if !Path::new(OWNER).is_file() {
        return None;
    }
    let seed = settings::owner(false).ok()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let answer = runtime
        .block_on(request(&seed, Request::Overview { detail: false }))
        .ok()??;
    serde_json::from_slice(&answer).ok()
}
#[derive(Clone, Copy)]
pub enum View {
    Summary,
    History,
    Full,
    Changes,
}
/// The enrolment process releases the owner channel before the live manager
/// takes over. Retry an interrupted read once. Commands are never replayed.
async fn observation(seed: &[u8], after: u64, view: View) -> Result<Option<Vec<u8>>> {
    let read = || {
        request(
            seed,
            match view {
                View::Summary => Request::Overview { detail: false },
                View::History => Request::History,
                View::Full => Request::Overview { detail: true },
                View::Changes => Request::Changes { after },
            },
        )
    };
    match read().await {
        Err(error)
            if error.downcast_ref::<io::Error>().is_some_and(|e| {
                matches!(
                    e.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::UnexpectedEof
                )
            }) =>
        {
            sleep(Duration::from_millis(200)).await;
            read().await
        }
        answer => answer,
    }
}

pub async fn monitor(once: bool, view: View) -> Result<()> {
    #[derive(Deserialize)]
    struct Cursor {
        revision: u64,
    }
    let mut after = 0;
    let mut seed = None;
    loop {
        if seed.is_none() && Path::new(OWNER).is_file() {
            seed = Some(
                settings::owner(false)
                    .context("Cannot open this Windows owner's Player Bots settings")?,
            );
        }
        let data = match &seed {
            Some(s) => observation(s, after, view).await?,
            None => None,
        };
        let message = if let Some(b) = data {
            b
        } else {
            let loaded = Installed::load()?;
            let s = &loaded.settings;
            let message = if !s.enabled {
                "Player Bots are off. Open Setup to enable them."
            } else if seed.is_none() {
                bail!("Use the Windows owner account")
            } else if loaded.program_sha256 != settings::digest()? {
                "Open Setup to approve the updated player manager."
            } else {
                "Start Crucysian with Start.bat to bring pilots online."
            };
            serde_json::to_vec(&Frame::offline(s, message))?
        };
        if matches!(view, View::Changes) {
            after = serde_json::from_slice::<Cursor>(&message)?.revision;
        }
        {
            let mut out = io::stdout().lock();
            if let Err(e) = out
                .write_all(&message)
                .and_then(|_| out.write_all(b"\n"))
                .and_then(|_| out.flush())
            {
                if e.kind() == io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(e.into());
            }
        }
        if once {
            return Ok(());
        }
        sleep(Duration::from_secs(3)).await;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn authenticated_control_is_visible_in_the_next_frame() -> Result<()> {
        let master = Arc::new(Zeroizing::new(settings::random::<32>()?.to_vec()));
        let d = Arc::new(Desk::new(&Default::default()));
        d.add("Miner");
        let server = Server::open(master.clone())?;
        assert!(Server::open(master.clone()).is_err());
        let job = tokio::spawn(server.serve(d.clone()));
        d.enable_stages(100);
        let run = d.report(false).started;
        let limit = request(
            &master,
            Request::Admit {
                count: 70,
                expected: Some((run, 100)),
            },
        )
        .await?
        .unwrap();
        let answer: std::result::Result<usize, String> = serde_json::from_slice(&limit)?;
        assert_eq!(answer, Ok(70));
        assert_eq!(d.requested(), Some(70));
        let response = request(
            &master,
            Request::Command {
                action: Action::Pause,
                slot: Some(1),
            },
        )
        .await?;
        assert_eq!(response.as_deref(), Some(&b"true"[..]));
        let frame = request(&master, Request::Overview { detail: true })
            .await?
            .unwrap();
        let data: serde_json::Value = serde_json::from_slice(&frame)?;
        assert_eq!(data["pilots"][0]["paused"], true);
        let chart = observation(&master, 0, View::History).await?.unwrap();
        let chart: serde_json::Value = serde_json::from_slice(&chart)?;
        assert_eq!(chart["slots"], 1);
        assert_eq!(chart["pilots"], serde_json::json!([]));
        let first = request(&master, Request::Changes { after: 0 })
            .await?
            .unwrap();
        let baseline = serde_json::from_slice::<serde_json::Value>(&first)?["revision"]
            .as_u64()
            .unwrap();
        let same = request(&master, Request::Changes { after: baseline })
            .await?
            .unwrap();
        let same: serde_json::Value = serde_json::from_slice(&same)?;
        assert_eq!(same["baseline"], baseline);
        assert_eq!(same["pilots"].as_array().unwrap().len(), 0);
        d.control(Action::Resume, Some(1))?;
        let next = request(&master, Request::Changes { after: baseline })
            .await?
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&next)?["pilots"][0]["paused"],
            false
        );
        assert!(
            request(&[0; 32], Request::Overview { detail: true })
                .await?
                .is_none()
        );
        job.abort();
        Ok(())
    }
}
