//! Local, allowlisted HTTP responses for evidenced build-360229 client requests.
//! Client requests are never forwarded upstream. This does not provide HTTPS
//! interception or establish client egress isolation.
use anyhow::{Result, ensure};
use bytes::Bytes;
use http_body_util::Full;
use hyper::{
    Method, Request, Response, StatusCode,
    body::Incoming,
    header::{
        CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, EXPECT, HOST, TRAILER, TRANSFER_ENCODING,
        UPGRADE,
    },
    http::uri::Authority,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
    task::JoinSet,
    time::timeout,
};

const MAX_HEADERS: usize = 32;
const MAX_HEADER_BYTES: usize = 8192;
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_MOTD_BYTES: usize = 4091;
const NEWS: &str =
    "<!doctype html><title>Local news</title><h1>Local news</h1><p>No local news is available.</p>";
const SUPPORT: &str = "<!doctype html><title>Local support</title><h1>Local support</h1><p>Support information is unavailable.</p>";
const ACCOUNT: &str = "<!doctype html><title>Local account</title><h1>Local account</h1><p>Account management is unavailable.</p>";

/// What the client takes as a message of the day.
fn motd_body(motd: &str) -> Result<Bytes> {
    ensure!(
        motd.len() <= MAX_MOTD_BYTES && !motd.contains('\0'),
        "invalid message of the day"
    );
    Ok(if motd.is_empty() {
        Bytes::new()
    } else {
        Bytes::from(format!("MOTD {motd}"))
    })
}

#[derive(Clone)]
pub struct ClientServices {
    motd: Bytes,
    /// Another message, for the visitors this picks out by their address.
    lan_motd: Option<(Arc<dyn Fn(SocketAddr) -> bool + Send + Sync>, Bytes)>,
    news: Option<PathBuf>,
    cq_news: Option<Arc<crate::cq_news::CqNews>>,
    portraits: Option<Arc<crate::portrait_upload_service::PortraitUploadService>>,
    media: Option<Arc<crate::client_media::ClientMedia>>,
}
impl ClientServices {
    /// Message text is sent only to a local client; an empty string suppresses it.
    pub fn new(motd: &str) -> Result<Self> {
        Ok(Self {
            motd: motd_body(motd)?,
            lan_motd: None,
            news: None,
            cq_news: None,
            portraits: None,
            media: None,
        })
    }

    /// The message for pilots at other PCs, whose connections `from_lan` knows.
    pub fn with_lan_motd(
        mut self,
        motd: &str,
        from_lan: impl Fn(SocketAddr) -> bool + Send + Sync + 'static,
    ) -> Result<Self> {
        self.lan_motd = Some((Arc::new(from_lan), motd_body(motd)?));
        Ok(self)
    }
    fn motd(&self, peer: SocketAddr) -> Bytes {
        match &self.lan_motd {
            Some((from_lan, motd)) if from_lan(peer) => motd.clone(),
            _ => self.motd.clone(),
        }
    }

    /// Serve both news pages from this local JSON file.
    pub fn with_local_news(mut self, path: PathBuf) -> Self {
        self.news = Some(path);
        self
    }

    /// The Captain's Quarters news ticker, from this folder of story files.
    pub fn with_cq_news(mut self, folder: PathBuf, web: SocketAddr) -> Self {
        self.cq_news = Some(crate::cq_news::CqNews::new(folder, web));
        self
    }

    pub fn with_portraits(
        mut self,
        portraits: Arc<crate::portrait_upload_service::PortraitUploadService>,
    ) -> Self {
        self.portraits = Some(portraits);
        self
    }
    pub(crate) fn with_media(mut self, media: Arc<crate::client_media::ClientMedia>) -> Self {
        self.media = Some(media);
        self
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostKind {
    Web,
    Client,
    Local,
}
fn parse_authority(raw: &str, local: SocketAddr) -> Option<(HostKind, String, u16)> {
    if raw.contains('@') {
        return None;
    }
    let authority: Authority = raw.parse().ok()?;
    let host = authority.host().to_ascii_lowercase();
    let port = authority.port_u16();
    if host == "www.eveonline.com" {
        return (raw.eq_ignore_ascii_case(&host)
            || raw.eq_ignore_ascii_case("www.eveonline.com:80"))
        .then_some((HostKind::Web, host, 80));
    }
    if host == "client.eveonline.com" {
        return (raw.eq_ignore_ascii_case(&host)
            || raw.eq_ignore_ascii_case("client.eveonline.com:80"))
        .then_some((HostKind::Client, host, 80));
    }
    let ip: IpAddr = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()?;
    (ip == local.ip()
        && ip.is_loopback()
        && port == Some(local.port())
        && raw.eq_ignore_ascii_case(&local.to_string()))
    .then_some((HostKind::Local, ip.to_string(), local.port()))
}
fn text(
    status: StatusCode,
    body: Bytes,
    content_type: &'static str,
    head: bool,
) -> Response<Full<Bytes>> {
    let len = body.len();
    let mut response = Response::new(Full::new(if head { Bytes::new() } else { body }));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, content_type.parse().expect("static header"));
    response.headers_mut().insert(CONTENT_LENGTH, len.into());
    response
        .headers_mut()
        .insert(CACHE_CONTROL, "no-store".parse().expect("static header"));
    response
}
fn reject(status: StatusCode, head: bool) -> Response<Full<Bytes>> {
    text(
        status,
        Bytes::from_static(b"Request unavailable."),
        "text/plain; charset=utf-8",
        head,
    )
}
async fn route(
    req: Request<Incoming>,
    local: SocketAddr,
    peer: SocketAddr,
    services: &ClientServices,
) -> Response<Full<Bytes>> {
    let head = req.method() == Method::HEAD;
    if req.method() != Method::GET && !head {
        return reject(StatusCode::METHOD_NOT_ALLOWED, head);
    }
    // Reject all body framing, including Content-Length: 0; never consume body data.
    if [CONTENT_LENGTH, TRANSFER_ENCODING, EXPECT, TRAILER, UPGRADE]
        .iter()
        .any(|h| req.headers().contains_key(h))
    {
        return reject(StatusCode::BAD_REQUEST, head);
    }
    let mut hosts = req.headers().get_all(HOST).iter();
    let host = match hosts.next() {
        Some(value) => match value.to_str() {
            Ok(value) => Some(value),
            Err(_) => return reject(StatusCode::BAD_REQUEST, head),
        },
        None => None,
    };
    if hosts.next().is_some() {
        return reject(StatusCode::BAD_REQUEST, head);
    }
    let uri = req.uri();
    let target = match (uri.scheme_str(), uri.authority()) {
        (Some("http"), Some(authority)) => {
            let Some(target) = parse_authority(authority.as_str(), local) else {
                return reject(StatusCode::FORBIDDEN, head);
            };
            if let Some(host) = host {
                if parse_authority(host, local).as_ref() != Some(&target) {
                    return reject(StatusCode::BAD_REQUEST, head);
                }
            } else if req.version() == hyper::Version::HTTP_11 {
                return reject(StatusCode::BAD_REQUEST, head);
            }
            target
        }
        (None, None) => {
            let Some(target) = host.and_then(|v| parse_authority(v, local)) else {
                return reject(StatusCode::FORBIDDEN, head);
            };
            target
        }
        _ => return reject(StatusCode::FORBIDDEN, head),
    };
    let path = uri.path(); // Query is intentionally discarded and never logged.
    if target.0 == HostKind::Local {
        if let Some(media) = &services.media {
            if let Some(banner) = media.banner(path) {
                return text(StatusCode::OK, banner, "image/png", head);
            }
            if let Some((alliance, size)) = image_path(path, "/Alliance/", ".png") {
                return match media.alliance_logo(alliance, size).await {
                    Ok(Some(logo)) => text(StatusCode::OK, logo, "image/png", head),
                    Ok(None) => { unserved(target.0, path); reject(StatusCode::NOT_FOUND, head) },
                    Err(_) => reject(StatusCode::SERVICE_UNAVAILABLE, head),
                };
            }
        }
        if let Some((character, size)) = portrait_path(path) {
            let Some(portraits) = &services.portraits else {
                return reject(StatusCode::NOT_FOUND, head);
            };
            return match portraits.get_jpeg(character, size).await {
                Ok(crate::portrait_upload_service::PortraitResponse::Ready(jpeg)) => {
                    text(StatusCode::OK, jpeg, "image/jpeg", head)
                }
                Ok(crate::portrait_upload_service::PortraitResponse::Missing) => {
                    unserved(target.0, path);
                    reject(StatusCode::NOT_FOUND, head)
                }
                Ok(crate::portrait_upload_service::PortraitResponse::Pending) => {
                    let mut response = reject(StatusCode::SERVICE_UNAVAILABLE, head);
                    response.headers_mut().insert(
                        hyper::header::RETRY_AFTER,
                        hyper::header::HeaderValue::from_static("5"),
                    );
                    response
                }
                Err(_) => reject(StatusCode::SERVICE_UNAVAILABLE, head),
            };
        }
    }
    let (body, kind): (Bytes, &'static str) = match (target.0, path) {
        // StartupUI reads and discards this response solely to touch HTTP
        // networking before starting the UI (00924:431-441).
        (HostKind::Web | HostKind::Local, "/firewallcheck.htm") => {
            (Bytes::new(), "text/html; charset=utf-8")
        }
        // The holoscreen's two feeds (01057:10-12): the stories go in the news feed.
        (HostKind::Web | HostKind::Local, "/feed/rdfnews.asp") => match &services.cq_news {
            Some(news) => (
                news.feed(uri.query() == Some("tid=7")).await,
                "application/rss+xml; charset=windows-1252",
            ),
            None => return reject(StatusCode::NOT_FOUND, head),
        },
        // The in-game browser's home page and the billboards' Read News (00294:8);
        // on this server's own site it is also the root and the story folder.
        (HostKind::Web | HostKind::Local, "/mb2/news.asp")
        | (HostKind::Local, "/" | "/cqnews" | "/cqnews/") => match &services.cq_news {
            Some(news) => (news.index().await, "text/html; charset=utf-8"),
            None => return reject(StatusCode::NOT_FOUND, head),
        },
        // The space billboards' scrolling headlines (00240:69-90).
        (HostKind::Web | HostKind::Local, "/mb/news-headlines.asp") => match &services.cq_news {
            Some(news) => (news.headlines().await, "text/plain; charset=windows-1252"),
            None => return reject(StatusCode::NOT_FOUND, head),
        },
        // BillboardMgr downloads the advert texture separately from its headlines.
        (HostKind::Web | HostKind::Local, "/billboard.asp") => match &services.media {
            Some(media) => (media.billboard_advert(), "image/jpeg"),
            None => return reject(StatusCode::NOT_FOUND, head),
        },
        (HostKind::Web | HostKind::Local, path) if path.starts_with("/cqnews/") => {
            let slug = path["/cqnews/".len()..].trim_end_matches('/').to_ascii_lowercase();
            let page = match &services.cq_news {
                Some(news) if !slug.is_empty() && slug.len() <= 96 => news.article(slug).await,
                _ => None,
            };
            match page {
                Some(page) => (page, "text/html; charset=utf-8"),
                None => return reject(StatusCode::NOT_FOUND, head),
            }
        }
        (HostKind::Web | HostKind::Local, "/ads.asp") => {
            (Bytes::new(), "text/plain; charset=utf-8")
        }
        (HostKind::Web | HostKind::Local, "/mb/news.asp" | "/mb/patchnotes.asp") => {
            let body = match &services.news {
                Some(path) => crate::local_news::read(path.clone()).await,
                None => Bytes::from_static(NEWS.as_bytes()),
            };
            (body, "text/html; charset=utf-8")
        }
        (HostKind::Web | HostKind::Local, "/mb/fwnews.asp") => {
            let path = services
                .news
                .as_ref()
                .and_then(|news| news.parent())
                .map(|dir| dir.join("militia-news.json"))
                .unwrap_or_default();
            (
                crate::local_news::read_militia(path).await,
                "text/html; charset=utf-8",
            )
        }
        (HostKind::Web | HostKind::Local, "/mb/support.asp") => (
            Bytes::from_static(SUPPORT.as_bytes()),
            "text/html; charset=utf-8",
        ),
        (HostKind::Local, "/account/") => (
            Bytes::from_static(ACCOUNT.as_bytes()),
            "text/html; charset=utf-8",
        ),
        (HostKind::Client | HostKind::Local, path)
            if path.strip_prefix("/motd/").is_some_and(|v| {
                !v.is_empty()
                    && v.len() <= 64
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            }) =>
        {
            (services.motd(peer), "text/plain; charset=utf-8")
        }
        _ => {
            unserved(target.0, path);
            return reject(StatusCode::NOT_FOUND, head);
        }
    };
    let response = text(StatusCode::OK, body, kind, head);
    if services.news.is_some() && matches!(path, "/mb/news.asp" | "/mb/patchnotes.asp") {
        let mut response = response;
        response
            .headers_mut()
            .insert("refresh", hyper::header::HeaderValue::from_static("60"));
        return response;
    }
    response
}

/// A page the client asked for that this server does not have: written to the
/// server log once per path, so a missing client feature is seen, not guessed.
fn unserved(host: HostKind, path: &str) {
    static SEEN: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
        std::sync::Mutex::new(None);
    let shown: String = path.chars().filter(|c| !c.is_control()).take(120).collect();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(Default::default);
    if seen.len() < 256 && seen.insert(shown.clone()) {
        let site = match host {
            HostKind::Web => "www.eveonline.com",
            HostKind::Client => "client.eveonline.com",
            HostKind::Local => "local",
        };
        eprintln!("web page not served: {site}{shown}");
    }
}

fn portrait_path(path: &str) -> Option<(u64, u32)> {
    image_path(path, "/Character/", ".jpg")
}
fn image_path(path: &str, prefix: &str, suffix: &str) -> Option<(u64, u32)> {
    let value = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    let (character, size) = value.split_once('_')?;
    if character.is_empty()
        || character.len() > 19
        || character.starts_with('0')
        || !character.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let character = character.parse::<u64>().ok()?;
    if character == 0 || character > i64::MAX as u64 {
        return None;
    }
    let size = match size {
        "32" => 32,
        "64" => 64,
        "100" if prefix == "/Character/" => 100,
        "128" => 128,
        "256" => 256,
        "512" => 512,
        "1024" => 1024,
        _ => return None,
    };
    Some((character, size))
}

async fn connection(
    stream: TcpStream,
    local: SocketAddr,
    peer: SocketAddr,
    services: Arc<ClientServices>,
) {
    let (ready_tx, mut ready_rx) = watch::channel(false);
    let service = service_fn(move |request| {
        let services = Arc::clone(&services);
        let ready = ready_tx.clone();
        async move {
            let response = route(request, local, peer, &services).await;
            let _ = ready.send(true);
            Ok::<_, Infallible>(response)
        }
    });
    let mut builder = http1::Builder::new();
    builder
        .keep_alive(false)
        .max_buf_size(MAX_HEADER_BYTES)
        .max_header_size(MAX_HEADER_BYTES)
        .max_headers(MAX_HEADERS)
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT);
    let conn = builder.serve_connection(TokioIo::new(stream), service);
    tokio::pin!(conn);
    tokio::select! {
        // Parser-generated errors may be written before the service is called;
        // bound their entire lifetime as well as the normal response deadline.
        _ = timeout(HEADER_TIMEOUT + WRITE_TIMEOUT, &mut conn) => {},
        result = ready_rx.changed() => {
            if result.is_ok() && *ready_rx.borrow() { let _ = timeout(WRITE_TIMEOUT, &mut conn).await; }
        }
    }
}

/// Serve only on an already-bound loopback socket. The caller owns shutdown;
/// this function cancels and joins all outstanding connections before returning.
pub async fn serve(
    listener: TcpListener,
    services: Arc<ClientServices>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let local = listener.local_addr()?;
    ensure!(
        local.ip().is_loopback() && local.port() != 0,
        "client services require a loopback listener"
    );
    // `[limits] web_connections`: every client fetches news and portraits at login.
    let permits = Arc::new(Semaphore::new(crate::limits::current().0.web_connections));
    let mut tasks = JoinSet::new();
    let result = loop {
        while tasks.try_join_next().is_some() {}
        if *shutdown.borrow() {
            break Ok(());
        }
        tokio::select! {
            changed = shutdown.changed() => { if changed.is_err() || *shutdown.borrow() { break Ok(()); } }
            joined = tasks.join_next(), if !tasks.is_empty() => { let _ = joined; }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted { Ok(value) => value, Err(error) => break Err(error.into()) };
                if !peer.ip().is_loopback() { continue; }
                let Ok(permit) = permits.clone().try_acquire_owned() else { drop(stream); continue; };
                let services = services.clone();
                tasks.spawn(async move { let _permit = permit; connection(stream, local, peer, services).await; });
            }
        }
    };
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn station_agent_portrait_size_is_scoped_to_character_images() {
        assert_eq!(portrait_path("/Character/3012040_100.jpg"), Some((3012040, 100)));
        assert_eq!(portrait_path("/Character/3012040_101.jpg"), None);
        assert_eq!(image_path("/Alliance/3012040_100.png", "/Alliance/", ".png"), None);
    }

    async fn setup() -> (
        SocketAddr,
        watch::Sender<bool>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(serve(
            listener,
            Arc::new(ClientServices::new("Welcome home").unwrap()),
            rx,
        ));
        (address, stop, task)
    }
    #[test]
    fn a_pilot_at_another_pc_is_told_so() {
        let [here, there] = ["127.0.0.1:1", "127.0.0.1:2"].map(|a| a.parse().unwrap());
        let services = ClientServices::new("here")
            .unwrap()
            .with_lan_motd("there", move |peer| peer == there)
            .unwrap();
        assert_eq!(services.motd(here), "MOTD here");
        assert_eq!(services.motd(there), "MOTD there");
    }
    async fn request(address: SocketAddr, pieces: &[&[u8]]) -> Vec<u8> {
        let mut socket = TcpStream::connect(address).await.unwrap();
        for piece in pieces {
            socket.write_all(piece).await.unwrap();
            tokio::task::yield_now().await;
        }
        let mut result = Vec::new();
        timeout(Duration::from_secs(3), socket.read_to_end(&mut result))
            .await
            .unwrap()
            .unwrap();
        result
    }
    fn body(response: &[u8]) -> &[u8] {
        let i = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        &response[i..]
    }
    fn status(response: &[u8], code: u16) -> bool {
        response.starts_with(format!("HTTP/1.1 {code}").as_bytes())
    }
    async fn stop(tx: watch::Sender<bool>, task: tokio::task::JoinHandle<Result<()>>) {
        tx.send(true).unwrap();
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn local_news_routes_reload_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("patch-notes.json");
        std::fs::write(
            &path,
            r#"{"entries":[{"date":"today","title":"First","changes":["A & B"]}]}"#,
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(false);
        let services = ClientServices::new("")
            .unwrap()
            .with_local_news(path.clone());
        let task = tokio::spawn(serve(listener, Arc::new(services), rx));
        let first = request(
            addr,
            &[b"GET /mb/news.asp HTTP/1.1\r\nHost: www.eveonline.com\r\n\r\n"],
        )
        .await;
        assert!(status(&first, 200));
        assert!(String::from_utf8_lossy(&first).contains("A &amp; B"));
        assert!(
            String::from_utf8_lossy(&first)
                .to_ascii_lowercase()
                .contains("refresh: 60")
        );
        std::fs::write(
            &path,
            r#"{"entries":[{"date":"today","title":"Second","changes":[]}]}"#,
        )
        .unwrap();
        let second = request(
            addr,
            &[b"GET /mb/patchnotes.asp HTTP/1.1\r\nHost: www.eveonline.com\r\n\r\n"],
        )
        .await;
        assert!(String::from_utf8_lossy(body(&second)).contains("Second"));
        stop(tx, task).await;
    }
    #[tokio::test]
    async fn fragmented_proxy_requests_discard_query_and_preserve_head_semantics() {
        let (addr, tx, task) = setup().await;
        let ads = request(
            addr,
            &[
                b"GET http://www.eveonline.com/ads",
                b".asp?username=PRIVATE HTTP/1.1\r\nHost: www.eveonline.com\r\n\r\n",
            ],
        )
        .await;
        assert!(status(&ads, 200));
        assert!(body(&ads).is_empty());
        assert!(!ads.windows(7).any(|x| x == b"PRIVATE"));
        let motd = request(addr, &[b"GET http://client.eveonline.com/motd/127.0.0.1?u=PRIVATE HTTP/1.1\r\nHost: client.eveonline.com\r\n\r\n"]).await;
        assert!(status(&motd, 200));
        assert_eq!(body(&motd), b"MOTD Welcome home");
        let http10 = request(
            addr,
            &[b"GET http://www.eveonline.com/ads.asp HTTP/1.0\r\n\r\n"],
        )
        .await;
        assert!(http10.starts_with(b"HTTP/1.0 200"));
        let local = format!("GET /account/ HTTP/1.1\r\nHost: {addr}\r\n\r\n");
        let account = request(addr, &[local.as_bytes()]).await;
        assert!(status(&account, 200));
        assert!(
            body(&account)
                .windows(b"unavailable".len())
                .any(|v| v == b"unavailable")
        );
        let get = request(
            addr,
            &[b"GET /mb/news.asp HTTP/1.1\r\nHost: www.eveonline.com\r\n\r\n"],
        )
        .await;
        let head = request(
            addr,
            &[b"HEAD /mb/news.asp HTTP/1.1\r\nHost: www.eveonline.com\r\n\r\n"],
        )
        .await;
        assert!(status(&get, 200) && status(&head, 200));
        assert!(body(&head).is_empty());
        let needle = format!("content-length: {}", body(&get).len());
        assert!(
            String::from_utf8_lossy(&head)
                .to_ascii_lowercase()
                .contains(&needle)
        );
        stop(tx, task).await;
    }
    #[tokio::test]
    async fn rejects_tunnels_framing_unknown_and_conflicting_authorities() {
        let (addr, tx, task) = setup().await;
        for (wire, code) in [
            (
                "CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n",
                405,
            ),
            (
                "GET http://www.eveonline.com/ads.asp HTTP/1.1\r\nHost: client.eveonline.com\r\n\r\n",
                400,
            ),
            (
                "GET http://example.com/ads.asp HTTP/1.1\r\nHost: example.com\r\n\r\n",
                403,
            ),
            (
                "GET https://www.eveonline.com/ads.asp HTTP/1.1\r\nHost: www.eveonline.com\r\n\r\n",
                403,
            ),
            (
                "GET /ads.asp HTTP/1.1\r\nHost: www.eveonline.com\r\nContent-Length: 0\r\n\r\n",
                400,
            ),
            (
                "GET /ads.asp HTTP/1.1\r\nHost: www.eveonline.com\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
                400,
            ),
            (
                "GET /patches/patchinfo.asp HTTP/1.1\r\nHost: client.eveonline.com\r\n\r\n",
                404,
            ),
        ] {
            let response = request(addr, &[wire.as_bytes()]).await;
            assert!(
                status(&response, code),
                "expected {code}: {}",
                String::from_utf8_lossy(&response)
            );
        }
        for authority in [
            "www.eveonline.com:garbage",
            "www.eveonline.com:",
            "www.eveonline.com:65536",
            "www.eveonline.com:-1",
        ] {
            assert!(parse_authority(authority, addr).is_none());
            let wire =
                format!("GET http://{authority}/ads.asp HTTP/1.1\r\nHost: {authority}\r\n\r\n");
            let response = request(addr, &[wire.as_bytes()]).await;
            assert!(!status(&response, 200));
            let wire = format!("GET /ads.asp HTTP/1.1\r\nHost: {authority}\r\n\r\n");
            let response = request(addr, &[wire.as_bytes()]).await;
            assert!(!status(&response, 200));
        }
        assert!(parse_authority("www.eveonline.com:80", addr).is_some());
        assert!(parse_authority("www.eveonline.com", addr).is_some());
        let denied_head = request(
            addr,
            &[b"HEAD /missing HTTP/1.1\r\nHost: www.eveonline.com\r\n\r\n"],
        )
        .await;
        assert!(status(&denied_head, 404));
        assert!(body(&denied_head).is_empty());
        stop(tx, task).await;
    }
    #[tokio::test]
    async fn oversized_headers_are_bounded_and_shutdown_closes_partial_requests() {
        let (addr, tx, task) = setup().await;
        let wire = format!(
            "GET /ads.asp HTTP/1.1\r\nHost: www.eveonline.com\r\nX-Big: {}\r\n\r\n",
            "a".repeat(9000)
        );
        let response = request(addr, &[wire.as_bytes()]).await;
        assert!(response.is_empty() || status(&response, 431));
        let many = format!(
            "GET /ads.asp HTTP/1.1\r\nHost: www.eveonline.com\r\n{}\r\n",
            (0..40).map(|i| format!("X-{i}: a\r\n")).collect::<String>()
        );
        let response = request(addr, &[many.as_bytes()]).await;
        assert!(response.is_empty() || status(&response, 431));
        let mut pending = TcpStream::connect(addr).await.unwrap();
        pending
            .write_all(b"GET /ads.asp HTTP/1.1\r\n")
            .await
            .unwrap();
        stop(tx, task).await;
        let mut buf = [0u8; 1];
        let read = timeout(Duration::from_secs(2), pending.read(&mut buf))
            .await
            .unwrap();
        assert!(matches!(read, Ok(0) | Err(_)));
    }
    #[tokio::test]
    async fn incomplete_headers_time_out() {
        let (addr, tx, task) = setup().await;
        let mut socket = TcpStream::connect(addr).await.unwrap();
        socket
            .write_all(b"GET /ads.asp HTTP/1.1\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 1];
        let result = timeout(
            HEADER_TIMEOUT + Duration::from_secs(3),
            socket.read(&mut buf),
        )
        .await;
        assert!(matches!(result, Ok(Ok(0)) | Ok(Err(_))));
        stop(tx, task).await;
    }
}
