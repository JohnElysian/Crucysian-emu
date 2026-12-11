//! Locally authored character-selection news. No HTML from the file is trusted.
//!
//! The client shows these pages in EVE's own HTML engine (`uicls.Edit`), not a
//! browser: CSS sizes in px only (no em/%), six-digit colours, `<ul>/<li>` lists,
//! `<b>/<i>`, no `<strong>/<em>/<code>`, and never a bare `>` in text.
use bytes::Bytes;
use serde::Deserialize;
use std::{fs::File, io::Read, path::PathBuf};

const MAX_FILE_BYTES: u64 = 64 * 1024;
const UNAVAILABLE: &str = "<html><body><h2>Crucysian updates</h2><p>Patch notes could not be loaded. Check config/patch-notes.json.</p></body></html>";

#[derive(Deserialize)]
struct Notes {
    entries: Vec<Entry>,
}

/// One update. Its text may use `**bold**`, `*italic*` and `` `highlight` ``.
#[derive(Deserialize)]
struct Entry {
    date: String,
    title: String,
    /// A short opening paragraph.
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    changes: Vec<String>,
    /// Headed groups of changes.
    #[serde(default)]
    sections: Vec<Section>,
}

#[derive(Deserialize)]
struct Section {
    heading: String,
    #[serde(default)]
    changes: Vec<String>,
}

/// Readable sizes for the panel (the client's default is 12 px). Grouped selectors
/// must not have a space after the comma in this engine.
const STYLE: &str = "<style>body{font-size:16px;color:#E6E6E6}h1{font-size:30px;color:#FFFFFF}h2{font-size:22px;color:#FFD27F}h3{font-size:18px;color:#9FD3FF}.date{font-size:13px;color:#9AA8B8}.hl{color:#FFD27F}</style>";

/// Read off the async executor on each request so edits appear on refresh.
pub async fn read(path: PathBuf) -> Bytes {
    tokio::task::spawn_blocking(move || load(path))
        .await
        .unwrap_or_else(|_| Bytes::from_static(UNAVAILABLE.as_bytes()))
}

/// The Militia window's news panel (`/mb/fwnews.asp`), from its own local file in the
/// same format. A missing file is simply no news yet.
pub async fn read_militia(path: PathBuf) -> Bytes {
    tokio::task::spawn_blocking(move || {
        let notes = parse(path).unwrap_or(Notes { entries: Vec::new() });
        render_titled(&notes, "Militia news", "No militia news has been posted.")
    })
    .await
    .unwrap_or_else(|_| Bytes::from_static(UNAVAILABLE.as_bytes()))
}

fn parse(path: PathBuf) -> Option<Notes> {
    let file = File::open(path).ok()?;
    let mut input = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut input).ok()?;
    if input.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let json = input.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&input);
    serde_json::from_slice(json).ok()
}

fn load(path: PathBuf) -> Bytes {
    match parse(path) {
        Some(notes) => render(&notes),
        None => Bytes::from_static(UNAVAILABLE.as_bytes()),
    }
}

fn escape(value: &str) -> String {
    let mut escaped = String::new();
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            '\n' => escaped.push_str("<br>"),
            '\r' => {}
            '\t' => escaped.push(' '),
            c if !c.is_control() => escaped.push(c),
            _ => {}
        }
    }
    escaped
}

fn render(notes: &Notes) -> Bytes {
    render_titled(notes, "Crucysian updates", "No patch notes yet.")
}

/// `**bold**`, `*italic*` and `` `highlight` `` in an escaped line; an unmatched
/// marker stays as written.
fn inline(text: &str) -> String {
    let escaped = escape(text);
    let mut out = String::with_capacity(escaped.len() + 16);
    let mut rest = escaped.as_str();
    while let Some(at) = rest.find(['*', '`']) {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let (marker, open, close) = if tail.starts_with("**") {
            ("**", "<b>", "</b>")
        } else if tail.starts_with('*') {
            ("*", "<i>", "</i>")
        } else {
            ("`", "<span class=\"hl\">", "</span>")
        };
        let body = &tail[marker.len()..];
        match body.find(marker) {
            Some(end) if end > 0 => {
                out.push_str(open);
                out.push_str(&body[..end]);
                out.push_str(close);
                rest = &body[end + marker.len()..];
            }
            _ => {
                out.push_str(marker);
                rest = body;
            }
        }
    }
    out.push_str(rest);
    out
}

fn list(page: &mut String, changes: &[String]) {
    if changes.is_empty() {
        return;
    }
    page.push_str("<ul>");
    for change in changes {
        page.push_str("<li>");
        page.push_str(&inline(change));
        page.push_str("</li>");
    }
    page.push_str("</ul>");
}

fn render_titled(notes: &Notes, title: &str, empty: &str) -> Bytes {
    let mut page = format!(
        "<html><head>{STYLE}</head><body><h1>{}</h1><hr size=\"1\">",
        escape(title)
    );
    if notes.entries.is_empty() {
        page.push_str(&format!("<p>{}</p>", escape(empty)));
    }
    for entry in &notes.entries {
        page.push_str(&format!(
            "<br><h2>{}</h2><p class=\"date\">{}</p>",
            inline(&entry.title),
            escape(&entry.date)
        ));
        if let Some(summary) = &entry.summary {
            page.push_str(&format!("<p>{}</p>", inline(summary)));
        }
        list(&mut page, &entry.changes);
        for section in &entry.sections {
            page.push_str(&format!("<h3>{}</h3>", inline(&section.heading)));
            list(&mut page, &section.changes);
        }
    }
    page.push_str("</body></html>");
    Bytes::from(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn local_file_reloads_escapes_markup_and_reports_bad_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.json");
        fs::write(&path, r#"{"entries":[{"date":"2026-11-03","title":"<img src='https://example.com'>","changes":["A & B\nnext"]}]}"#).unwrap();
        let page = read(path.clone()).await;
        let page = std::str::from_utf8(&page).unwrap();
        assert!(page.contains("&lt;img src=&#39;https://example.com&#39;&gt;"));
        assert!(page.contains("A &amp; B<br>next"));
        assert!(!page.contains("<img"));
        fs::write(
            &path,
            r#"{"entries":[{"date":"today","title":"Updated","changes":[]}]}"#,
        )
        .unwrap();
        assert!(
            std::str::from_utf8(&read(path.clone()).await)
                .unwrap()
                .contains("Updated")
        );
        let shipped = load(PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config/patch-notes.json"
        )));
        assert!(
            !std::str::from_utf8(&shipped)
                .unwrap()
                .contains("could not be loaded")
        );
        fs::write(
            &path,
            r#"{"entries":[{"date":"d","title":"T","summary":"**big** news","sections":[{"heading":"Logins","changes":["*one* per `account` 3 > 2"]}]}]}"#,
        )
        .unwrap();
        let page = read(path.clone()).await;
        let page = std::str::from_utf8(&page).unwrap();
        assert!(page.contains("<p><b>big</b> news</p>"));
        assert!(page.contains("<h3>Logins</h3><ul><li><i>one</i> per <span class=\"hl\">account</span> 3 &gt; 2</li></ul>"));
        assert!(page.contains("font-size:16px"));
        let bom_json = b"\xef\xbb\xbf{\"entries\":[]}";
        fs::write(&path, bom_json).unwrap();
        assert!(
            std::str::from_utf8(&read(path.clone()).await)
                .unwrap()
                .contains("No patch notes yet")
        );
        fs::write(&path, "invalid JSON").unwrap();
        assert!(
            std::str::from_utf8(&read(path.clone()).await)
                .unwrap()
                .contains("could not be loaded")
        );
        fs::write(&path, vec![b' '; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert!(
            std::str::from_utf8(&read(path).await)
                .unwrap()
                .contains("could not be loaded")
        );
    }
}
