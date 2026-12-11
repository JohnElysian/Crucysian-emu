//! Windows' own typefaces, loaded at runtime from the Fonts folder (nothing
//! is bundled). egui's built-in fonts stay as glyph fallbacks.
use eframe::egui::{Context, FontData, FontDefinitions, FontFamily, FontId};
use std::{path::PathBuf, sync::Arc};

pub const UI: &str = "ui";
pub const UI_SEMIBOLD: &str = "ui-semibold";
pub const UI_LIGHT: &str = "ui-light";
pub const DISPLAY: &str = "display";
pub const MONO: &str = "mono";
pub const ICONS: &str = "icons";

/// Segoe Fluent Icons code points used by the demos.
pub mod glyph {
    pub const SEARCH: char = '\u{E721}';
    pub const PAUSE: char = '\u{E769}';
    pub const PLAY: char = '\u{E768}';
    pub const CLOSE: char = '\u{E8BB}';
    pub const COPY: char = '\u{E8C8}';
    pub const SAVE: char = '\u{E74E}';
    pub const CLEAR: char = '\u{E74D}';
    pub const DOWN: char = '\u{E74B}';
    pub const CHECK: char = '\u{E73E}';
    pub const FILTER: char = '\u{E71C}';
}

const FACES: [(&str, &[&str]); 6] = [
    (UI, &["segoeui.ttf"]),
    (UI_SEMIBOLD, &["seguisb.ttf", "segoeuib.ttf"]),
    (UI_LIGHT, &["segoeuil.ttf", "segoeuisl.ttf"]),
    (DISPLAY, &["bahnschrift.ttf"]),
    (MONO, &["CascadiaMono.ttf", "consola.ttf"]),
    (ICONS, &["SegoeIcons.ttf", "segmdl2.ttf"]),
];

fn fonts_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into())).join("Fonts")
}

pub fn install(ctx: &Context) {
    let mut defs = FontDefinitions::default();
    let fallback = defs.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let dir = fonts_dir();
    for (name, files) in FACES {
        let mut chain = Vec::new();
        if let Some(bytes) = files.iter().find_map(|f| std::fs::read(dir.join(f)).ok()) {
            defs.font_data.insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
            chain.push(name.to_owned());
        }
        chain.extend(fallback.iter().cloned());
        defs.families.insert(FontFamily::Name(name.into()), chain);
    }
    if defs.font_data.contains_key(UI) {
        defs.families.entry(FontFamily::Proportional).or_default().insert(0, UI.to_owned());
    }
    if defs.font_data.contains_key(MONO) {
        defs.families.entry(FontFamily::Monospace).or_default().insert(0, MONO.to_owned());
    }
    ctx.set_fonts(defs);
}

pub fn font(name: &str, size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(name.into()))
}
