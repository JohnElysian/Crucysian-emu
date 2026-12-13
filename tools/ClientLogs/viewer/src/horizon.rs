//! Event Horizon: the log seen from orbit. A planet's night side under a
//! glowing atmosphere limb; every connected client is a satellite gliding
//! just above it. Errors flare the satellite and send a shockwave through
//! the sky. The log rests on the dark planet in a glass panel.
use crate::{
    BRAND,
    app::{Core, controls_right},
    feed::{Level, SourceState},
    fonts::{self, font},
    kit::{self, Theme},
    paint::{alpha, mix, rgb},
    session::LiveSession,
    sky::{self, Pulse, Sky},
    store::{ACTIVITY_SECONDS, group_digits},
};
use eframe::egui::{self, Align2, Color32, CornerRadius, CursorIcon, Id, Pos2, Rect, Sense, Stroke, Ui, pos2, vec2};

const SIDE: f32 = 44.0;
const HORIZON_Y: f32 = 258.0;
const HORIZON_RADIUS: f32 = 2.6;
const ORBIT_LIFT: f32 = 22.0;
const ORBIT_SECONDS: f64 = 140.0;
const SEARCH_TOP: f32 = 286.0;
const PANEL_TOP: f32 = 346.0;
const FOOTER_H: f32 = 46.0;
const LIST_HEAD_H: f32 = 32.0;
const DRAWER_W: f32 = 520.0;

fn hash_unit(pid: u32) -> f64 {
    let mut x = u64::from(pid).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 29;
    (x % 10_000) as f64 / 10_000.0
}

struct Satellite {
    pid: u32,
    at: Pos2,
    alive: bool,
}

pub struct Horizon {
    pub theme: Theme,
    satellites: Vec<Satellite>,
}

impl Horizon {
    pub const ROW_H: f32 = 36.0;
    pub const CAPTION: ([u8; 3], [u8; 3], [u8; 3]) = ([0x03, 0x05, 0x0A], [0xEE, 0xF3, 0xFA], [0x10, 0x16, 0x22]);

    pub fn new() -> Self {
        Self {
            theme: Theme {
                bg: rgb(0x04060B),
                text: rgb(0xEEF3FA),
                text2: rgb(0x9AA6B8),
                text3: rgb(0x5F6B7C),
                text4: rgb(0x3B4452),
                hairline: Color32::from_rgba_unmultiplied(170, 200, 255, 10),
                glass: Color32::from_rgba_unmultiplied(7, 11, 19, 214),
                glass_edge: Color32::from_rgba_unmultiplied(160, 196, 255, 30),
                hover: Color32::from_rgba_unmultiplied(170, 200, 255, 9),
                selected: Color32::from_rgba_unmultiplied(170, 200, 255, 20),
                accent: rgb(0xA9CBFF),
                levels: [rgb(0xFF5F5F), rgb(0xFFB547), rgb(0x7FB2FF), rgb(0xB79CFF), rgb(0x8A94A6)],
            },
            satellites: Vec::new(),
        }
    }

    /// Height of the limb at `x` (the circle the sky shader draws).
    fn limb_y(full: Rect, x: f32) -> f32 {
        let radius = full.width() * HORIZON_RADIUS;
        let dx = x - full.center().x;
        full.top() + HORIZON_Y + radius - (radius * radius - dx * dx).max(0.0).sqrt()
    }

    pub fn show(&mut self, core: &mut Core, ui: &mut Ui, now: f64) {
        let full = ui.max_rect();
        let painter = ui.painter().clone();
        self.place_satellites(core, full);
        self.sky(core, &painter, full, now);
        self.masthead(core, ui, &painter, full, now);
        self.orbit(core, ui, &painter, full, now);

        let t = &self.theme;
        let footer = Rect::from_min_max(pos2(full.left(), full.bottom() - FOOTER_H), full.max);
        let panel = Rect::from_min_max(pos2(full.left() + SIDE, full.top() + PANEL_TOP), pos2(full.right() - SIDE, footer.top() - 6.0));
        kit::glass(&painter, panel, 18, t);
        let head = Rect::from_min_max(pos2(panel.left() + 6.0, panel.top() + 8.0), pos2(panel.right() - 6.0, panel.top() + 8.0 + LIST_HEAD_H));
        let rows = Rect::from_min_max(pos2(head.left(), head.bottom() + 4.0), pos2(head.right(), panel.bottom() - 8.0));
        core.list_area(ui, &painter, head, rows, t, now);
        core.footer(ui, &painter, footer, SIDE, now, t);
        core.drawer(ui, &painter, panel, DRAWER_W, t, now);

        // Search and client menu sit on the planet, just under the limb.
        let search = Rect::from_center_size(pos2(full.center().x - 110.0, full.top() + SEARCH_TOP + 20.0), vec2(520.0, 42.0));
        core.search(ui, &painter, search, t);
        let menu_rect = Rect::from_min_size(pos2(search.right() + 12.0, search.top()), vec2(208.0, 42.0));
        let (session, pid) = (&mut core.session, &mut core.pid);
        core.menu.show(ui, &painter, menu_rect, session, pid, t);
    }

    fn place_satellites(&mut self, core: &mut Core, full: Rect) {
        let wall = LiveSession::now_unix_ms() as f64 / 1000.0;
        self.satellites.clear();
        for pid in core.session.active_client_pids() {
            let phase = (hash_unit(pid) + wall / ORBIT_SECONDS).fract() as f32;
            let x = full.left() + 80.0 + phase * (full.width() - 160.0);
            self.satellites.push(Satellite { pid, at: pos2(x, Self::limb_y(full, x) - ORBIT_LIFT), alive: true });
        }
    }

    fn sky(&self, core: &Core, painter: &egui::Painter, full: Rect, now: f64) {
        let mut pulses = [None; sky::MAX_PULSES];
        if core.motion() {
            let origins = kit::recent_pulses(&core.session, now, sky::MAX_PULSES)
                .into_iter()
                .filter_map(|(pid, age)| self.satellites.iter().find(|s| s.pid == pid).map(|s| ((s.at - full.min).to_pos2(), age)));
            for (slot, (at, age)) in pulses.iter_mut().zip(origins) {
                *slot = Some(Pulse { at, age, warning: false });
            }
        }
        sky::paint(
            painter,
            full,
            Sky {
                time: core.sky_clock as f32,
                base: [0.010, 0.014, 0.026],
                star_density: 0.7,
                star_brightness: 1.15,
                drift: 0.5,
                nebula: 0.85,
                nebula_tint: [0.05, 0.10, 0.21],
                horizon: Some((1.0, HORIZON_Y, HORIZON_RADIUS)),
                vignette: 0.4,
                pulses,
                ..Sky::default()
            },
        );
    }

    fn masthead(&self, core: &mut Core, ui: &mut Ui, painter: &egui::Painter, full: Rect, now: f64) {
        let t = &self.theme;
        let top = full.top() + 34.0;
        let logo = Rect::from_center_size(pos2(full.left() + SIDE + 15.0, top), vec2(30.0, 30.0));
        painter.image(core.logo.id(), logo, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        kit::tracked(painter, pos2(logo.right() + 14.0, top), Align2::LEFT_CENTER, BRAND, fonts::UI_SEMIBOLD, 10.0, t.text3, 3.6);
        core.actions(ui, painter, controls_right(full), top, t);

        // Wordmark and live line, centred in space.
        let cx = full.center().x;
        kit::tracked(painter, pos2(cx, full.top() + 98.0), Align2::CENTER_CENTER, "CLIENT LOGS", fonts::UI_LIGHT, 36.0, t.text, 15.0);
        let alive = core.session.connected_clients();
        let line = match &core.session.state {
            SourceState::Listening { .. } | SourceState::Mirroring { syncing: false } if alive == 0 => "LISTENING  \u{b7}  NO CLIENTS YET".to_owned(),
            SourceState::Listening { .. } | SourceState::Mirroring { syncing: false } => {
                let rate = core.session.rate();
                let orbit = if alive == 1 { "1 CLIENT IN ORBIT".to_owned() } else { format!("{alive} CLIENTS IN ORBIT") };
                if rate > 0 { format!("LIVE  \u{b7}  {orbit}  \u{b7}  {}/S", group_digits(u64::from(rate))) } else { format!("LIVE  \u{b7}  {orbit}") }
            }
            SourceState::Mirroring { syncing: true } => "SYNCING".to_owned(),
            SourceState::Searching => "STARTING".to_owned(),
            SourceState::Unavailable(_) => "NOT LISTENING".to_owned(),
        };
        let live = core.session.live();
        let breath = if core.motion() && live && alive > 0 { 0.45 + 0.55 * ((now * 2.0).sin() * 0.5 + 0.5) as f32 } else { 1.0 };
        let r = kit::caps(painter, pos2(cx + 8.0, full.top() + 138.0), Align2::CENTER_CENTER, &line, 10.0, if live { t.accent } else { t.text3 });
        painter.circle_filled(pos2(r.left() - 12.0, r.center().y), 3.2, alpha(if live { t.accent } else { t.text3 }, breath));

        // Totals, a quiet line that doubles as the level filter.
        let any = core.level.is_some();
        let parts: Vec<(Level, String)> = Level::ALL.iter().map(|&l| (l, group_digits(core.session.store.totals[l.index()]))).collect();
        let gap = 34.0;
        let widths: Vec<f32> = parts
            .iter()
            .map(|(l, n)| kit::text_width(painter, n, font(fonts::UI_LIGHT, 17.0)) + 8.0 + kit::text_width(painter, &l.plural().to_uppercase(), font(fonts::UI_SEMIBOLD, 9.0)) + l.plural().len() as f32 * 1.8)
            .collect();
        let total_w: f32 = widths.iter().sum::<f32>() + gap * (parts.len() - 1) as f32;
        let mut x = cx - total_w / 2.0;
        let y = full.top() + 176.0;
        for ((level, number), w) in parts.into_iter().zip(widths) {
            let hit = Rect::from_min_max(pos2(x - 8.0, y - 16.0), pos2(x + w + 8.0, y + 16.0));
            let response = ui
                .interact(hit, Id::unique(("total", level.index())), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let on = core.level == Some(level);
            let n = core.session.store.totals[level.index()];
            let base = if n == 0 { t.text4 } else if matches!(level, Level::Error | Level::Warning) { t.level(level) } else { t.text };
            let dim = if any && !on { 0.4 } else { 1.0 };
            let hover = ui.ctx().animate_bool_with_time(
                Id::unique(("total-hover", level.index())),
                response.hovered(),
                0.15,
            );
            let num = painter.text(
                pos2(x, y),
                Align2::LEFT_CENTER,
                &number,
                font(fonts::UI_LIGHT, 17.0),
                alpha(base, (dim + 0.3 * hover).min(1.0)),
            );
            kit::caps(
                painter,
                pos2(num.right() + 8.0, y + 1.0),
                Align2::LEFT_CENTER,
                &level.plural().to_uppercase(),
                9.0,
                if on {
                    t.accent
                } else {
                    mix(t.text3, t.text2, hover)
                },
            );
            if on {
                painter.rect_filled(Rect::from_min_size(pos2(x, y + 13.0), vec2(w, 1.0)), CornerRadius::ZERO, alpha(t.accent, 0.8));
            }
            if response.clicked() {
                core.level = if on { None } else { Some(level) };
                core.list.follow = true;
            }
            x += w + gap;
        }
    }

    fn orbit(&self, core: &mut Core, ui: &Ui, painter: &egui::Painter, full: Rect, now: f64) {
        let t = &self.theme;
        // The orbital path itself: a hairline that follows the limb.
        let steps = 96;
        let points: Vec<Pos2> = (0..=steps)
            .map(|i| {
                let x = full.left() + 40.0 + (full.width() - 80.0) * i as f32 / steps as f32;
                pos2(x, Self::limb_y(full, x) - ORBIT_LIFT)
            })
            .collect();
        for pair in points.windows(2) {
            let mid = (pair[0].x - full.center().x).abs() / (full.width() / 2.0);
            painter.line_segment([pair[0], pair[1]], Stroke::new(1.0, alpha(t.accent, 0.10 * (1.0 - mid).max(0.0))));
        }
        let alerts = kit::recent_alerts(&core.session, now, 32);
        let now_s = LiveSession::now_unix_ms().div_euclid(1000);
        let pointer = ui.ctx().pointer_latest_pos();
        let mut labels: Vec<Rect> = Vec::new();
        for satellite in &self.satellites {
            let (pid, at, alive) = (satellite.pid, satellite.at, satellite.alive);
            let activity: u32 = core.session.store.client(pid).map_or(0, |c| c.activity(now_s)[ACTIVITY_SECONDS - 3..].iter().sum());
            let flare = alerts
                .iter()
                .filter(|a| a.0 == pid)
                .map(|a| (1.0 - a.2 / kit::ALERT_SECONDS as f32, a.1))
                .fold(None::<(f32, bool)>, |best, a| match best {
                    Some(b) if b.0 >= a.0 => Some(b),
                    _ => Some(a),
                });
            let energy = ((activity as f32).sqrt() / 6.0).min(1.0);
            let core_color = match (alive, flare) {
                (false, _) => t.text4,
                (true, Some((_, true))) => t.level(Level::Warning),
                (true, Some((_, false))) => t.level(Level::Error),
                (true, None) => t.accent,
            };
            let glow = if alive { 0.10 + 0.25 * energy + flare.map_or(0.0, |f| f.0 * 0.5) } else { 0.0 };
            painter.circle_filled(at, 16.0, alpha(core_color, glow * 0.35));
            painter.circle_filled(at, 7.0, alpha(core_color, glow));
            painter.circle_filled(at, if alive { 2.8 } else { 2.2 }, core_color);
            let on = core.pid == Some(pid);
            if on {
                painter.circle_stroke(at, 11.0, Stroke::new(1.0, alpha(t.accent, 0.8)));
            }
            let label = core.session.client_label(pid);
            let name = label.trim_end_matches(".exe").to_uppercase();
            // Label beside the satellite: right, else left, else none, so
            // neighbouring satellites never print over each other.
            let pid_text = pid.to_string();
            let name_w = kit::text_width(painter, &name, font(fonts::UI_SEMIBOLD, 8.5)) + name.len() as f32 * 1.7;
            let label_w = name_w + 6.0 + kit::text_width(painter, &pid_text, font(fonts::MONO, 9.0));
            let candidates = [
                Rect::from_min_size(pos2(at.x + 14.0, at.y - 8.0), vec2(label_w, 14.0)),
                Rect::from_min_size(pos2(at.x - 14.0 - label_w, at.y - 8.0), vec2(label_w, 14.0)),
            ];
            if let Some(place) = candidates.into_iter().find(|c| !labels.iter().any(|l| l.expand(4.0).intersects(*c))) {
                labels.push(place);
                let l = kit::caps(painter, pos2(place.left(), at.y - 1.0), Align2::LEFT_CENTER, &name, 8.5, if alive { t.text2 } else { t.text4 });
                painter.text(pos2(l.right() + 6.0, at.y - 1.0), Align2::LEFT_CENTER, pid_text, font(fonts::MONO, 9.0), t.text4);
            }
            let hit = Rect::from_center_size(at, vec2(36.0, 36.0));
            let response = ui
                .interact(hit, Id::unique(("satellite", pid)), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            if response.clicked() {
                core.pid = if on { None } else { Some(pid) };
                core.list.follow = true;
            }
            if response.hovered()
                && let Some(p) = pointer
            {
                let identity = core.session.clients.identity(pid).clone();
                let stats = core.session.store.client(pid).map(|c| (c.events, c.errors, c.warnings)).unwrap_or_default();
                let mut lines = vec![(identity.file_name().map_or_else(|| format!("PID {pid}"), str::to_owned), t.text)];
                if let Some(path) = identity.image.as_deref() {
                    lines.push((path.to_owned(), t.text3));
                }
                lines.push((format!("{} events \u{b7} {} errors \u{b7} {} warnings", group_digits(stats.0), group_digits(stats.1), group_digits(stats.2)), t.text2));
                lines.push((if alive { "In orbit \u{b7} click to follow only this client".into() } else { "Process exited".into() }, t.text3));
                kit::tooltip(ui.ctx(), p, &lines, t);
            }
        }
    }
}
