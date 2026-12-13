//! Monolith (the default view): the original Client Logs composition,
//! elevated. A live starfield header, thin wide-tracked type, five quiet
//! numerals that are also the level filter, and a calm full-width list.
use crate::{
    BRAND,
    app::Core,
    feed::{Level, SourceState},
    fonts::{self, font},
    kit::{self, Theme},
    paint::{alpha, mix, rgb},
    sky::{self, Pulse, Sky},
    store::group_digits,
};
use eframe::egui::{self, Align2, Color32, CornerRadius, CursorIcon, Id, Pos2, Rect, Sense, Stroke, Ui, pos2, vec2};

const HEADER_H: f32 = 178.0;
const STATS_H: f32 = 112.0;
const FOOTER_H: f32 = 46.0;
const SIDE: f32 = 48.0;
const LIST_HEAD_H: f32 = 30.0;
/// Minimum width of a total, and the space kept after a wide number.
const STAT_W: f32 = 132.0;
const STAT_GAP: f32 = 40.0;
/// Widest character advance of the 42 px light numerals (digits and commas).
const NUMERAL_ADVANCE: f32 = 24.0;
const DRAWER_W: f32 = 520.0;

pub struct Monolith {
    pub theme: Theme,
    numerals: [Pos2; 5],
}

impl Monolith {
    pub const ROW_H: f32 = 38.0;
    pub const CAPTION: ([u8; 3], [u8; 3], [u8; 3]) = ([0x05, 0x06, 0x08], [0xF5, 0xF5, 0xF7], [0x16, 0x17, 0x1C]);

    pub fn new() -> Self {
        Self {
            theme: Theme {
                bg: rgb(0x050608),
                text: rgb(0xF5F5F7),
                text2: rgb(0xA1A1A6),
                text3: rgb(0x6E6E73),
                text4: rgb(0x46464B),
                hairline: alpha(Color32::WHITE, 0.045),
                glass: Color32::from_rgba_unmultiplied(18, 19, 24, 232),
                glass_edge: alpha(Color32::WHITE, 0.09),
                hover: alpha(Color32::WHITE, 0.035),
                selected: alpha(Color32::WHITE, 0.075),
                accent: rgb(0xD9BE8F),
                levels: [rgb(0xFF6961), rgb(0xF5C46A), rgb(0x8DB7FF), rgb(0xC5A3FF), rgb(0x8E8E93)],
            },
            numerals: [Pos2::ZERO; 5],
        }
    }

    pub fn show(&mut self, core: &mut Core, ui: &mut Ui, now: f64) {
        let full = ui.max_rect();
        let painter = ui.painter().clone();
        let mut pulses = [None; sky::MAX_PULSES];
        if core.motion() {
            let origin = (self.numerals[Level::Error.index()] - full.min).to_pos2();
            for (slot, (_, age)) in pulses.iter_mut().zip(kit::recent_pulses(&core.session, now, sky::MAX_PULSES)) {
                *slot = Some(Pulse { at: origin, age, warning: false });
            }
        }
        sky::paint(
            &painter,
            full,
            Sky {
                time: core.sky_clock as f32,
                base: [0.018, 0.020, 0.028],
                star_density: 0.62,
                star_brightness: 1.05,
                drift: 0.35,
                nebula: 0.32,
                nebula_tint: [0.06, 0.08, 0.15],
                band: Some((0.0, HEADER_H, 80.0)),
                outside: 0.14,
                vignette: 0.25,
                pulses,
                ..Sky::default()
            },
        );

        let header = Rect::from_min_size(full.min, vec2(full.width(), HEADER_H));
        let stats = Rect::from_min_size(pos2(full.left(), header.bottom()), vec2(full.width(), STATS_H));
        let footer = Rect::from_min_max(pos2(full.left(), full.bottom() - FOOTER_H), full.max);
        let head = Rect::from_min_max(pos2(full.left() + SIDE - 16.0, stats.bottom()), pos2(full.right() - SIDE + 16.0, stats.bottom() + LIST_HEAD_H));
        let rows = Rect::from_min_max(pos2(head.left(), head.bottom() + 4.0), pos2(head.right(), footer.top() - 4.0));

        self.header(core, &painter, header, now);
        core.list_area(ui, &painter, head, rows, &self.theme, now);
        kit::fading_rule(&painter, pos2(footer.left() + SIDE, footer.top()), pos2(footer.right() - SIDE, footer.top()), alpha(Color32::WHITE, 0.08));
        core.footer(ui, &painter, footer, SIDE, now, &self.theme);
        let drawer_area = Rect::from_min_max(pos2(full.left(), stats.bottom()), pos2(full.right(), footer.top()));
        core.drawer(ui, &painter, drawer_area, DRAWER_W, &self.theme, now);
        // Last: the stats row hosts the search field and the client menu.
        self.stats(core, ui, &painter, stats);
    }

    fn header(&self, core: &Core, painter: &egui::Painter, rect: Rect, now: f64) {
        let t = &self.theme;
        let cy = rect.top() + 92.0;
        let logo = Rect::from_center_size(pos2(rect.left() + SIDE + 24.0, cy), vec2(48.0, 48.0));
        painter.image(core.logo.id(), logo, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        let x = logo.right() + 20.0;
        kit::tracked(painter, pos2(x + 2.0, cy - 16.0), Align2::LEFT_BOTTOM, BRAND, fonts::UI_SEMIBOLD, 10.0, t.text3, 3.4);
        kit::tracked(painter, pos2(x, cy - 12.0), Align2::LEFT_TOP, "CLIENT LOGS", fonts::UI_LIGHT, 34.0, t.text, 7.0);

        // Live capsule.
        let alive = core.session.connected_clients();
        let (word, detail, live) = match &core.session.state {
            SourceState::Listening { .. } | SourceState::Mirroring { syncing: false } if alive == 0 => ("LISTENING", "no clients yet".to_owned(), true),
            SourceState::Listening { .. } | SourceState::Mirroring { syncing: false } => {
                let rate = core.session.rate();
                let clients = if alive == 1 { "1 client".to_owned() } else { format!("{alive} clients") };
                let detail = if rate > 0 { format!("{clients}  \u{b7}  {}/s", group_digits(u64::from(rate))) } else { clients };
                ("LIVE", detail, true)
            }
            SourceState::Mirroring { syncing: true } => ("SYNCING", format!("{} records", group_digits(core.session.store.records_received)), true),
            SourceState::Searching => ("STARTING", String::new(), false),
            SourceState::Unavailable(_) => ("OFFLINE", String::new(), false),
        };
        let word_w = kit::text_width(painter, word, font(fonts::UI_SEMIBOLD, 10.5)) + word.len() as f32 * 2.1;
        let detail_w = if detail.is_empty() { 0.0 } else { kit::text_width(painter, &detail, font(fonts::UI, 13.0)) + 18.0 };
        let capsule = Rect::from_min_max(pos2(rect.right() - SIDE - (52.0 + word_w + detail_w), cy - 20.0), pos2(rect.right() - SIDE, cy + 20.0));
        kit::glass(painter, capsule, 20, t);
        let dot = pos2(capsule.left() + 22.0, cy);
        let breath = if core.motion() && live && alive > 0 { 0.5 + 0.5 * ((now * 2.2).sin() * 0.5 + 0.5) as f32 } else { 1.0 };
        if live && alive > 0 {
            painter.circle_filled(dot, 9.0, alpha(t.accent, 0.12 * breath));
            painter.circle_filled(dot, 3.8, alpha(t.accent, 0.4 + 0.6 * breath));
        } else {
            painter.circle_stroke(dot, 3.6, Stroke::new(1.2, t.text3));
        }
        let w = kit::caps(painter, pos2(dot.x + 16.0, cy), Align2::LEFT_CENTER, word, 10.5, if live { t.accent } else { t.text3 });
        if !detail.is_empty() {
            painter.text(pos2(w.right() + 12.0, cy), Align2::LEFT_CENTER, detail, font(fonts::UI, 13.0), t.text2);
        }
        kit::fading_rule(painter, pos2(rect.left() + SIDE, rect.bottom()), pos2(rect.right() - SIDE, rect.bottom()), alpha(Color32::WHITE, 0.13));
    }

    fn stats(&mut self, core: &mut Core, ui: &mut Ui, painter: &egui::Painter, rect: Rect) {
        let t = &self.theme;
        let mut x = rect.left() + SIDE;
        let any = core.level.is_some();
        for level in Level::ALL {
            let n = core.session.store.totals[level.index()];
            let shown = ui
                .ctx()
                .animate_value_with_time(Id::unique(("count", level.index())), n as f32, 0.35)
                .round()
                .max(0.0) as u64;
            let digits = group_digits(shown);
            // Each total reserves room by the digit count of its final value
            // (never the rolling one), so large counts never touch their
            // neighbour and the layout beside them (search) stays still.
            let numeral_w = group_digits(n).len() as f32 * NUMERAL_ADVANCE;
            let slot = STAT_W.max(numeral_w + STAT_GAP);
            let block =
                Rect::from_min_size(pos2(x - 10.0, rect.top() + 14.0), vec2(slot - 8.0, 88.0));
            let response = ui
                .interact(block, Id::unique(("stat", level.index())), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let on = core.level == Some(level);
            let hover = ui.ctx().animate_bool_with_time(
                Id::unique(("stat-hover", level.index())),
                response.hovered(),
                0.15,
            );
            let color = if n == 0 {
                t.text4
            } else if matches!(level, Level::Error | Level::Warning) {
                t.level(level)
            } else {
                t.text
            };
            let dim = if any && !on { 0.38 + 0.3 * hover } else { 1.0 };
            let numeral = kit::tracked(painter, pos2(x, rect.top() + 22.0), Align2::LEFT_TOP, &digits, fonts::UI_LIGHT, 42.0, alpha(color, dim), 0.5);
            self.numerals[level.index()] = numeral.center();
            let label_color = if on { t.accent } else { mix(t.text3, t.text2, hover) };
            let label = kit::caps(painter, pos2(x + 2.0, rect.top() + 80.0), Align2::LEFT_TOP, &level.plural().to_uppercase(), 9.5, alpha(label_color, dim.max(0.6)));
            if on {
                painter.rect_filled(Rect::from_min_size(pos2(x + 2.0, label.bottom() + 7.0), vec2(20.0, 1.5)), CornerRadius::ZERO, t.accent);
            }
            if response.clicked() {
                core.level = if on { None } else { Some(level) };
                core.list.follow = true;
            }
            x += slot;
        }

        // Controls, right to left: export, clear, pause, clients, search.
        let cy = rect.top() + 52.0;
        let right = rect.right() - SIDE;
        core.actions(ui, painter, right, cy, t);
        let menu_right = right - 3.0 * 48.0 - 4.0;
        let menu_rect = Rect::from_min_max(pos2(menu_right - 200.0, cy - 20.0), pos2(menu_right, cy + 20.0));
        let search_right = menu_rect.left() - 12.0;
        let search_w = (search_right - x - 8.0).clamp(180.0, 400.0);
        let search = Rect::from_min_max(pos2(search_right - search_w, cy - 20.0), pos2(search_right, cy + 20.0));
        core.search(ui, painter, search, t);
        let (session, pid) = (&mut core.session, &mut core.pid);
        core.menu.show(ui, painter, menu_rect, session, pid, t);
    }
}
