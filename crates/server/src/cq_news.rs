//! The Captain's Quarters holoscreen news ticker, from editable story files.
//!
//! The holoscreen reads two RSS feeds, `http://www.eveonline.com/feed/rdfnews.asp`
//! with `tid=7` and `tid=4` (01057:10-12), line by line rather than as XML
//! (01057:519-592): an `<item rdf:about="LINK">` line opens an entry, `<title>`,
//! `<dc:date>YYYY-MM-DDTHH:MM+00:00</dc:date>` and `<dc:extra mode="solarsystem"
//! id="3">` / `mode="region" id="5"` lines fill it, `</item>` closes it. It keeps the
//! 15 newest of both feeds and opens a clicked entry's link in the in-game browser.
//!
//! The same stories are the in-game browser's home page and the billboards' "Read
//! News" page (`/mb2/news.asp`, 00294:8, 00803:2681) and the headlines the space
//! billboards scroll (`/mb/news-headlines.asp`, `date;caption` lines, 00240:69-90).
//!
//! Stories are plain text files in `config/cqnews/` (see its README), read once and
//! kept prepared in memory; a changed, added or removed file is picked up within
//! `RECHECK` of the next request. Story links point at this server, never CCP.
use bytes::Bytes;
use std::{
    collections::HashMap,
    ffi::OsString,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// How often a request may look at the folder for changed stories.
const RECHECK: Duration = Duration::from_secs(2);
const MAX_STORIES: usize = 500;
const MAX_STORY_BYTES: u64 = 64 * 1024;
/// The holoscreen shows the 15 newest; a little more lets a later feed merge.
const FEED_ITEMS: usize = 50;
const HEAD: &str = "<?xml version=\"1.0\" encoding=\"windows-1252\"?>\n<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns=\"http://purl.org/rss/1.0/\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\n";
const TAIL: &str = "</rdf:RDF>\n";

struct Story {
    slug: String,
    title: String,
    /// (year, month, day, hour, minute), UTC.
    date: (u16, u8, u8, u8, u8),
    system: Option<String>,
    region: Option<String>,
    paragraphs: Vec<String>,
}

struct Prepared {
    stamp: Vec<(OsString, Option<SystemTime>, u64)>,
    feed: Bytes,
    articles: HashMap<String, Bytes>,
    index: Bytes,
    headlines: Bytes,
}

pub struct CqNews {
    folder: PathBuf,
    web: SocketAddr,
    /// When the folder was last looked at, and what it held then.
    prepared: Mutex<Option<(Instant, Arc<Prepared>)>>,
}

impl CqNews {
    pub fn new(folder: PathBuf, web: SocketAddr) -> Arc<Self> {
        Arc::new(Self {
            folder,
            web,
            prepared: Mutex::new(None),
        })
    }
    /// The holoscreen's news feed (`tid=7`); its second feed (`tid=4`) is empty, so
    /// no story shows twice.
    pub async fn feed(self: &Arc<Self>, news: bool) -> Bytes {
        if !news {
            return Bytes::from(format!("{HEAD}{TAIL}"));
        }
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.current().feed.clone())
            .await
            .unwrap_or_else(|_| Bytes::from(format!("{HEAD}{TAIL}")))
    }
    /// The Scope's front page: every story, newest first.
    pub async fn index(self: &Arc<Self>) -> Bytes {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.current().index.clone())
            .await
            .unwrap_or_default()
    }
    /// The billboards' headline lines.
    pub async fn headlines(self: &Arc<Self>) -> Bytes {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.current().headlines.clone())
            .await
            .unwrap_or_default()
    }
    /// One story's page for the in-game browser.
    pub async fn article(self: &Arc<Self>, slug: String) -> Option<Bytes> {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.current().articles.get(&slug).cloned())
            .await
            .ok()
            .flatten()
    }
    fn current(&self) -> Arc<Prepared> {
        let mut guard = self.prepared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((checked, prepared)) = guard.as_mut() {
            if checked.elapsed() < RECHECK {
                return Arc::clone(prepared);
            }
            let stamp = self.stamp();
            if prepared.stamp == stamp {
                *checked = Instant::now();
                return Arc::clone(prepared);
            }
            let fresh = Arc::new(self.prepare(stamp));
            *guard = Some((Instant::now(), Arc::clone(&fresh)));
            return fresh;
        }
        let fresh = Arc::new(self.prepare(self.stamp()));
        *guard = Some((Instant::now(), Arc::clone(&fresh)));
        fresh
    }
    /// Which story files exist, with their change time and size.
    fn stamp(&self) -> Vec<(OsString, Option<SystemTime>, u64)> {
        let mut stamp: Vec<_> = std::fs::read_dir(&self.folder)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("txt")))
            .take(MAX_STORIES)
            .map(|e| {
                let meta = e.metadata().ok();
                (
                    e.file_name(),
                    meta.as_ref().and_then(|m| m.modified().ok()),
                    meta.map_or(0, |m| m.len()),
                )
            })
            .collect();
        stamp.sort();
        stamp
    }
    fn prepare(&self, stamp: Vec<(OsString, Option<SystemTime>, u64)>) -> Prepared {
        let mut stories: Vec<Story> = stamp
            .iter()
            .filter(|(_, _, len)| *len <= MAX_STORY_BYTES)
            .filter_map(|(name, _, _)| {
                let path = self.folder.join(name);
                let slug = slug(path.file_stem()?.to_str()?)?;
                let text = std::fs::read_to_string(&path).ok()?;
                parse(slug, text.trim_start_matches('\u{feff}'))
            })
            .collect();
        stories.sort_by(|a, b| b.date.cmp(&a.date).then(a.slug.cmp(&b.slug)));
        let mut feed = String::from(HEAD);
        for story in stories.iter().take(FEED_ITEMS) {
            let (y, mo, d, h, mi) = story.date;
            feed.push_str(&format!(
                "<item rdf:about=\"http://{}/cqnews/{}\">\n<title>{}</title>\n<dc:date>{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}+00:00</dc:date>\n",
                self.web,
                story.slug,
                ticker_title(&story.title)
            ));
            if let Some(system) = &story.system {
                feed.push_str(&format!("<dc:extra mode=\"solarsystem\" id=\"3\">{}</dc:extra>\n", one_line(system)));
            }
            if let Some(region) = &story.region {
                feed.push_str(&format!("<dc:extra mode=\"region\" id=\"5\">{}</dc:extra>\n", one_line(region)));
            }
            feed.push_str("</item>\n");
        }
        feed.push_str(TAIL);
        let mut headlines = String::new();
        for story in stories.iter().take(FEED_ITEMS) {
            let (y, mo, d, _, _) = story.date;
            headlines.push_str(&format!("{y:04}-{mo:02}-{d:02};{}\r\n", one_line(&story.title)));
        }
        Prepared {
            stamp,
            feed: Bytes::from(crucysian_domain::text::encode_cp1252(&feed)),
            articles: stories.iter().map(|s| (s.slug.clone(), page(s))).collect(),
            index: front_page(&stories),
            headlines: Bytes::from(crucysian_domain::text::encode_cp1252(&headlines)),
        }
    }
}

/// A story's file name is its link: letters, digits, `-` and `_` only.
fn slug(stem: &str) -> Option<String> {
    (!stem.is_empty()
        && stem.len() <= 96
        && stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then(|| stem.to_ascii_lowercase())
}

fn one_line(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_owned()
}

/// The holoscreen strips a title with Python's `lstrip('<title>')` and
/// `rstrip('</title>')`, which remove any of those letters, not the tag: a title
/// that starts or ends with one keeps it behind a no-break space.
fn ticker_title(title: &str) -> String {
    let mut title = one_line(title);
    if title.starts_with(|c| "<title>".contains(c)) {
        title.insert(0, '\u{a0}');
    }
    if title.ends_with(|c| "</title>".contains(c)) {
        title.push('\u{a0}');
    }
    title
}

/// `Title:`, `Date: YYYY-MM-DD HH:MM` (UTC) and optional `System:` / `Region:`
/// lines, a blank line, then the story; a blank line starts a new paragraph.
fn parse(slug: String, text: &str) -> Option<Story> {
    let (head, body) = text.split_once("\n\n").or_else(|| text.split_once("\r\n\r\n"))?;
    let mut fields: HashMap<String, String> = HashMap::new();
    for line in head.lines() {
        let (key, value) = line.split_once(':')?;
        fields.insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    let title = fields.remove("title").filter(|t| !t.is_empty() && t.len() <= 300)?;
    let date = date(fields.get("date")?)?;
    let paragraphs = body
        .replace("\r\n", "\n")
        .split("\n\n")
        .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|p| !p.is_empty())
        .collect();
    Some(Story {
        slug,
        title,
        date,
        system: fields.remove("system").filter(|s| !s.is_empty()),
        region: fields.remove("region").filter(|s| !s.is_empty()),
        paragraphs,
    })
}

fn date(text: &str) -> Option<(u16, u8, u8, u8, u8)> {
    let (day, time) = text.trim().split_once(' ')?;
    let mut d = day.split('-').map(str::parse::<u16>);
    let (y, mo, da) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let (h, mi) = time.trim().split_once(':')?;
    let (h, mi) = (h.parse::<u8>().ok()?, mi.parse::<u8>().ok()?);
    ((1..=9999).contains(&y) && (1..=12).contains(&mo) && (1..=31).contains(&da) && h < 24 && mi < 60)
        .then_some((y, mo as u8, da as u8, h, mi))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

const PAGE_STYLE: &str = "<style>body{background:#0b0f14;color:#e6e6e6;font-family:Tahoma,Arial,sans-serif;max-width:760px;margin:32px auto;padding:0 16px}h1{color:#ffd27f;font-size:28px}h2{font-size:18px;margin:22px 0 4px}a{color:#9fd3ff;text-decoration:none}.meta{color:#9aa8b8;font-size:13px;letter-spacing:1px;text-transform:uppercase}p{font-size:16px;line-height:1.55}</style>";

fn when_and_where(story: &Story) -> String {
    let (y, mo, d, h, mi) = story.date;
    let place: Vec<&str> = [story.system.as_deref(), story.region.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    format!(
        "{y:04}.{mo:02}.{d:02} {h:02}:{mi:02}{}",
        if place.is_empty() { String::new() } else { format!(" &middot; {}", escape(&place.join(", "))) }
    )
}

fn front_page(stories: &[Story]) -> Bytes {
    let mut html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>The Scope</title>{PAGE_STYLE}</head><body><div class=\"meta\">New Eden's news network</div><h1>The Scope</h1>"
    );
    if stories.is_empty() {
        html.push_str("<p>No news today. New Eden is suspiciously quiet.</p>");
    }
    for story in stories {
        html.push_str(&format!(
            "<h2><a href=\"/cqnews/{}\">{}</a></h2><div class=\"meta\">{}</div>",
            story.slug,
            escape(&story.title),
            when_and_where(story)
        ));
    }
    html.push_str("</body></html>");
    Bytes::from(html)
}

fn page(story: &Story) -> Bytes {
    let mut html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{}</title>{PAGE_STYLE}</head><body><div class=\"meta\"><a href=\"/mb2/news.asp\">The Scope</a> &middot; {}</div><h1>{}</h1>",
        escape(&story.title),
        when_and_where(story),
        escape(&story.title)
    );
    for paragraph in &story.paragraphs {
        html.push_str(&format!("<p>{}</p>", escape(paragraph)));
    }
    html.push_str("</body></html>");
    Bytes::from(html)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn titles_survive_the_holoscreens_strip_and_stories_parse() {
        // Python: 'the Gate'.lstrip('<title>') eats the 't'; the guard keeps it.
        assert_eq!(ticker_title("the Gate"), "\u{a0}the Gate\u{a0}");
        assert_eq!(ticker_title("Jita burns!"), "Jita burns!");
        let story = parse(
            "jita".into(),
            "Title: Jita burns!\nDate: 2026-11-09 07:30\nSystem: Jita\n\nFirst line\nsame paragraph.\n\nSecond.",
        )
        .unwrap();
        assert_eq!(story.date, (2026, 11, 9, 7, 30));
        assert_eq!(story.paragraphs, vec!["First line same paragraph.", "Second."]);
        assert!(parse("x".into(), "Title: No date\n\nBody").is_none());
        assert_eq!(slug("Jita-4-4_news"), Some("jita-4-4_news".into()));
        assert_eq!(slug("../etc"), None);
    }
    /// The shipped stories, read back by the holoscreen's own line parser
    /// (01057:550-583, Python's character-set `lstrip`/`rstrip`).
    #[test]
    fn the_holoscreen_reads_every_shipped_story_intact() {
        let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../config/cqnews");
        let news = CqNews::new(folder, "127.0.0.1:26001".parse().unwrap());
        let prepared = news.current();
        let feed: String = prepared.feed.iter().map(|b| char::from(*b)).collect();
        let (mut items, mut titles) = (0, Vec::new());
        for line in feed.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("<item rdf:about=") {
                items += 1;
                let link = line.trim_start_matches(|c| "<item rdf:about=\"".contains(c));
                let link = link.trim_end_matches(|c| "\">".contains(c));
                assert!(link.starts_with("http://127.0.0.1:26001/cqnews/"), "{rest}");
                let slug = &link["http://127.0.0.1:26001/cqnews/".len()..];
                assert!(prepared.articles.contains_key(slug));
            } else if line.starts_with("<title>") {
                let title = line.trim_start_matches(|c| "<title>".contains(c));
                titles.push(title.trim_end_matches(|c| "</title>".contains(c)).replace('\u{a0}', ""));
            }
        }
        assert!(items >= 20 && items == titles.len());
        assert!(titles.iter().any(|t| t == "Jita 4-4 undock camper admits he 'just likes the fucking explosions.'"));
    }
}
