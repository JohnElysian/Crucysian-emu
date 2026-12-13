//! Shared presentation kit for both demos: theme, glass surfaces, capsule
//! buttons, switches, search, client menu, the virtual log list and the
//! details drawer. Demos differ in composition and art, not in behaviour.
use crate::{
    feed::{Level, SourceState},
    fonts::{self, font, glyph},
    paint::{self, MessageColors, alpha, mix},
    session::LiveSession,
    store::group_digits,
};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Id, Key, LayerId, Modifiers, Order, Painter, Pos2, Rect,
    Response, Sense, Stroke, StrokeKind, TextEdit, Ui, UiBuilder, Vec2, pos2, vec2,
    text::{LayoutJob, TextFormat},
};

pub const ARRIVAL_SECONDS: f64 = 0.45;
/// Above this many events per second, rows appear without animation.
const ARRIVAL_MAX_RATE: u32 = 40;
pub const ALERT_SECONDS: f64 = 2.2;
const DRAWER_SECONDS: f32 = 0.24;

pub struct Theme {
    pub bg: Color32,
    pub text: Color32,
    pub text2: Color32,
    pub text3: Color32,
    pub text4: Color32,
    pub hairline: Color32,
    pub glass: Color32,
    pub glass_edge: Color32,
    pub hover: Color32,
    pub selected: Color32,
    pub accent: Color32,
    /// Indexed by `Level::index`.
    pub levels: [Color32; 5],
}

impl Theme {
    pub fn level(&self, level: Level) -> Color32 {
        self.levels[level.index()]
    }
    pub fn message_colors(&self) -> MessageColors {
        MessageColors {
            text: self.text,
            dim: self.text3,
            header: self.level(Level::Error),
            label: self.accent,
            path: self.text3,
            line_number: self.accent,
            function: self.text,
            key: self.level(Level::Info),
        }
    }
}

pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

pub fn text_width(painter: &Painter, text: &str, font_id: FontId) -> f32 {
    painter.layout_no_wrap(text.to_owned(), font_id, Color32::WHITE).size().x
}

/// Letter-spaced text (wordmarks, small caps labels).
pub fn tracked(painter: &Painter, pos: Pos2, align: Align2, text: &str, face: &str, size: f32, color: Color32, spacing: f32) -> Rect {
    let mut job = LayoutJob::default();
    job.append(text, 0.0, TextFormat { font_id: font(face, size), color, extra_letter_spacing: spacing, ..Default::default() });
    let galley = painter.layout_job(job);
    // Trailing spacing would push centred/right text off its anchor.
    let size = galley.size() - vec2(spacing, 0.0);
    let rect = align.anchor_size(pos, size);
    painter.galley(rect.min, galley, color);
    rect
}

pub fn caps(painter: &Painter, pos: Pos2, align: Align2, text: &str, size: f32, color: Color32) -> Rect {
    tracked(painter, pos, align, text, fonts::UI_SEMIBOLD, size, color, size * 0.2)
}

/// Frosted surface: translucent fill, hairline edge, faint top light.
pub fn glass(painter: &Painter, rect: Rect, radius: u8, theme: &Theme) {
    painter.rect_filled(rect, CornerRadius::same(radius), theme.glass);
    let top = Rect::from_min_size(rect.min, vec2(rect.width(), (rect.height() * 0.5).min(60.0)));
    painter.with_clip_rect(top).rect_filled(rect, CornerRadius::same(radius), alpha(Color32::WHITE, 0.012));
    painter.rect_stroke(rect, CornerRadius::same(radius), Stroke::new(1.0, theme.glass_edge), StrokeKind::Inside);
}

/// Line that fades out at both ends.
pub fn fading_rule(painter: &Painter, left: Pos2, right: Pos2, color: Color32) {
    let mid = pos2((left.x + right.x) / 2.0, left.y);
    let r1 = Rect::from_min_max(pos2(left.x, left.y - 0.5), pos2(mid.x, left.y + 0.5));
    let r2 = Rect::from_min_max(pos2(mid.x, left.y - 0.5), pos2(right.x, left.y + 0.5));
    paint::hgradient(painter, r1, Color32::TRANSPARENT, color);
    paint::hgradient(painter, r2, color, Color32::TRANSPARENT);
}

pub fn pill_width(painter: &Painter, icon: bool, label: &str) -> f32 {
    32.0 + if icon { 22.0 } else { 0.0 } + text_width(painter, label, font(fonts::UI, 13.0))
}

pub fn pill_button(ui: &Ui, painter: &Painter, rect: Rect, id: &str, icon: Option<char>, label: &str, theme: &Theme, emphasized: bool) -> Response {
    let response = ui.interact(rect, Id::unique(id), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
    let radius = (rect.height() / 2.0) as u8;
    let lift = ui.ctx().animate_bool_with_time(Id::unique((id, "hover")), response.hovered(), 0.15);
    let fill = if emphasized { mix(alpha(theme.accent, 0.16), alpha(theme.accent, 0.26), lift) } else { mix(alpha(Color32::WHITE, 0.04), alpha(Color32::WHITE, 0.09), lift) };
    // Solid base: stars must not shimmer through controls.
    painter.rect_filled(rect, CornerRadius::same(radius), theme.bg);
    painter.rect_filled(rect, CornerRadius::same(radius), fill);
    let edge = if emphasized { alpha(theme.accent, 0.55) } else { mix(theme.glass_edge, alpha(Color32::WHITE, 0.2), lift) };
    painter.rect_stroke(rect, CornerRadius::same(radius), Stroke::new(1.0, edge), StrokeKind::Inside);
    let mut x = rect.left() + 16.0;
    let ink = if emphasized { theme.accent } else { theme.text };
    if let Some(icon) = icon {
        paint::glyph(painter, pos2(x + 7.0, rect.center().y), icon, 12.0, ink);
        x += 22.0;
    }
    painter.text(pos2(x, rect.center().y), Align2::LEFT_CENTER, label, font(fonts::UI, 13.0), ink);
    response
}

pub fn icon_button(ui: &Ui, painter: &Painter, center: Pos2, id: &str, icon: char, theme: &Theme, active: bool, tip: &str) -> Response {
    let rect = Rect::from_center_size(center, vec2(38.0, 38.0));
    let response = ui.interact(rect, Id::unique(id), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
    let lift = ui.ctx().animate_bool_with_time(Id::unique((id, "hover")), response.hovered(), 0.15);
    painter.circle_filled(center, 19.0, theme.bg);
    painter.circle_filled(center, 19.0, mix(alpha(Color32::WHITE, 0.035), alpha(Color32::WHITE, 0.10), lift));
    painter.circle_stroke(center, 18.5, Stroke::new(1.0, if active { alpha(theme.accent, 0.7) } else { theme.glass_edge }));
    paint::glyph(painter, center, icon, 13.0, if active { theme.accent } else { mix(theme.text2, theme.text, lift) });
    response.on_hover_text(tip)
}

/// iOS-style switch; returns its response and total width.
pub fn switch(ui: &Ui, painter: &Painter, right_center: Pos2, id: &str, label: &str, on: bool, enabled: bool, theme: &Theme) -> (Response, f32) {
    let label_w = text_width(painter, label, font(fonts::UI, 12.0));
    let rect = Rect::from_min_max(pos2(right_center.x - label_w - 42.0, right_center.y - 11.0), pos2(right_center.x, right_center.y + 11.0));
    let response = ui.interact(rect, Id::unique(id), if enabled { Sense::click() } else { Sense::hover() });
    let response = if enabled { response.on_hover_cursor(CursorIcon::PointingHand) } else { response };
    let t = ui.ctx().animate_bool_with_time(Id::unique((id, "knob")), on, 0.18);
    let track = Rect::from_min_size(pos2(rect.right() - 30.0, right_center.y - 9.0), vec2(30.0, 18.0));
    let on_fill = if enabled { theme.accent } else { theme.text4 };
    painter.rect_filled(track, CornerRadius::same(9), mix(alpha(Color32::WHITE, 0.12), on_fill, t));
    let knob = pos2(track.left() + 9.0 + t * 12.0, track.center().y);
    painter.circle_filled(knob + vec2(0.0, 1.0), 7.5, alpha(Color32::BLACK, 0.35));
    painter.circle_filled(knob, 7.0, if enabled { Color32::from_gray(245) } else { Color32::from_gray(150) });
    painter.text(pos2(rect.left(), right_center.y), Align2::LEFT_CENTER, label, font(fonts::UI, 12.0), if enabled { theme.text2 } else { theme.text4 });
    (response, rect.width())
}

pub fn tooltip(ctx: &egui::Context, at: Pos2, lines: &[(String, Color32)], theme: &Theme) {
    let painter = ctx.layer_painter(LayerId::new(Order::Tooltip, Id::unique("kit-tooltip")));
    let galleys: Vec<_> = lines.iter().map(|(t, c)| painter.layout_no_wrap(t.clone(), font(fonts::UI, 12.0), *c)).collect();
    let width = galleys.iter().map(|g| g.size().x).fold(0.0, f32::max) + 24.0;
    let height = galleys.iter().map(|g| g.size().y + 3.0).sum::<f32>() + 16.0;
    let screen = ctx.content_rect();
    let mut min = at + vec2(16.0, 16.0);
    if min.x + width > screen.right() - 8.0 {
        min.x = at.x - width - 16.0;
    }
    if min.y + height > screen.bottom() - 8.0 {
        min.y = at.y - height - 16.0;
    }
    let rect = Rect::from_min_size(min, vec2(width, height));
    painter.rect_filled(rect.translate(vec2(0.0, 6.0)).expand(2.0), CornerRadius::same(12), alpha(Color32::BLACK, 0.35));
    glass(&painter, rect, 10, theme);
    let mut y = rect.top() + 8.0;
    for galley in galleys {
        let h = galley.size().y;
        painter.galley(pos2(rect.left() + 12.0, y), galley, theme.text);
        y += h + 3.0;
    }
}

/// Spotlight-style capsule search field.
pub fn search_field(ui: &mut Ui, painter: &Painter, rect: Rect, text: &mut String, id: &str, theme: &Theme, focus: &mut bool) -> Response {
    let field_id = Id::unique(id);
    let focused = ui.ctx().memory(|m| m.has_focus(field_id));
    let glow = ui.ctx().animate_bool_with_time(Id::unique((id, "glow")), focused, 0.2);
    let radius = (rect.height() / 2.0) as u8;
    if glow > 0.0 {
        painter.rect_stroke(rect.expand(3.0), CornerRadius::same(radius + 3), Stroke::new(3.0, alpha(theme.accent, 0.14 * glow)), StrokeKind::Inside);
    }
    painter.rect_filled(rect, CornerRadius::same(radius), theme.bg);
    painter.rect_filled(rect, CornerRadius::same(radius), mix(alpha(Color32::WHITE, 0.045), alpha(Color32::WHITE, 0.075), glow));
    painter.rect_stroke(rect, CornerRadius::same(radius), Stroke::new(1.0, mix(theme.glass_edge, alpha(theme.accent, 0.6), glow)), StrokeKind::Inside);
    paint::glyph(painter, pos2(rect.left() + 20.0, rect.center().y), glyph::SEARCH, 13.0, mix(theme.text3, theme.accent, glow));
    let field = Rect::from_min_max(pos2(rect.left() + 40.0, rect.center().y - 11.0), pos2(rect.right() - 42.0, rect.center().y + 13.0));
    let response = ui.put(
        field,
        TextEdit::singleline(text)
            .id(field_id)
            .hint_text(egui::RichText::new("Search messages and channels").color(theme.text3))
            .font(font(fonts::UI, 14.0))
            .text_color(theme.text)
            .frame(egui::Frame::NONE)
            .background_color(Color32::TRANSPARENT)
            .margin(egui::Margin::ZERO)
            .char_limit(256),
    );
    if *focus {
        response.request_focus();
        *focus = false;
    }
    let slot = Rect::from_center_size(pos2(rect.right() - 22.0, rect.center().y), vec2(22.0, 22.0));
    if text.is_empty() {
        painter.rect_stroke(slot.shrink(1.0), CornerRadius::same(5), Stroke::new(1.0, theme.text4), StrokeKind::Inside);
        painter.text(slot.center(), Align2::CENTER_CENTER, "/", font(fonts::MONO, 11.0), theme.text3);
    } else {
        let clear = ui.interact(slot, Id::unique((id, "clear")), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
        painter.circle_filled(slot.center(), 9.0, alpha(Color32::WHITE, if clear.hovered() { 0.2 } else { 0.1 }));
        paint::glyph(painter, slot.center(), glyph::CLOSE, 7.5, theme.text);
        if clear.clicked() {
            text.clear();
        }
    }
    response
}

/// Capsule that lists running clients; exited clients' logs remain in the store.
#[derive(Default)]
pub struct ClientMenu {
    open: bool,
}

impl ClientMenu {
    pub fn show(&mut self, ui: &Ui, painter: &Painter, rect: Rect, session: &mut LiveSession, pid: &mut Option<u32>, theme: &Theme) {
        let label = match *pid {
            Some(p) => format!("{} \u{b7} {p}", session.client_label(p).trim_end_matches(".exe")),
            None => "All clients".to_owned(),
        };
        let response = ui.interact(rect, Id::unique("client-menu"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
        let radius = (rect.height() / 2.0) as u8;
        let lift = ui.ctx().animate_bool_with_time(Id::unique("client-menu-hover"), response.hovered() || self.open, 0.15);
        painter.rect_filled(rect, CornerRadius::same(radius), theme.bg);
        painter.rect_filled(rect, CornerRadius::same(radius), mix(alpha(Color32::WHITE, 0.045), alpha(Color32::WHITE, 0.09), lift));
        painter.rect_stroke(rect, CornerRadius::same(radius), Stroke::new(1.0, if pid.is_some() { alpha(theme.accent, 0.6) } else { theme.glass_edge }), StrokeKind::Inside);
        painter.with_clip_rect(rect.shrink2(vec2(14.0, 0.0))).text(
            pos2(rect.left() + 18.0, rect.center().y),
            Align2::LEFT_CENTER,
            &label,
            font(fonts::UI, 13.0),
            if pid.is_some() { theme.accent } else { theme.text },
        );
        let chevron = pos2(rect.right() - 18.0, rect.center().y);
        painter.line_segment([chevron + vec2(-4.0, -2.0), chevron + vec2(0.0, 2.0)], Stroke::new(1.3, theme.text2));
        painter.line_segment([chevron + vec2(0.0, 2.0), chevron + vec2(4.0, -2.0)], Stroke::new(1.3, theme.text2));
        if response.clicked() {
            self.open = !self.open;
        }
        if !self.open {
            return;
        }
        let pids = session.active_client_pids();
        let row_h = 40.0;
        let width = rect.width().max(300.0);
        let menu = Rect::from_min_size(pos2(rect.right() - width, rect.bottom() + 8.0), vec2(width, row_h * (pids.len() + 1) as f32 + 12.0));
        let pointer = ui.ctx().pointer_latest_pos();
        let clicked = ui.ctx().input(|i| i.pointer.primary_clicked());
        let mut chosen = None;
        // Its own foreground area, so clicks never fall through to the list.
        egui::Area::new(Id::unique("client-menu-area")).order(Order::Foreground).fixed_pos(menu.min).show(ui.ctx(), |area| {
            let _ = area.allocate_exact_size(menu.size(), Sense::click());
            let top = area.painter().with_clip_rect(area.ctx().content_rect());
            top.rect_filled(menu.translate(vec2(0.0, 10.0)).expand(4.0), CornerRadius::same(16), alpha(Color32::BLACK, 0.45));
            glass(&top, menu, 14, theme);
            top.rect_filled(menu.shrink(1.0), CornerRadius::same(14), alpha(theme.bg, 0.55));
            let mut y = menu.top() + 6.0;
        for entry in std::iter::once(None).chain(pids.iter().copied().map(Some)) {
            let row = Rect::from_min_size(pos2(menu.left() + 6.0, y), vec2(menu.width() - 12.0, row_h));
            let hovered = pointer.is_some_and(|p| row.contains(p));
            if hovered {
                top.rect_filled(row, CornerRadius::same(9), alpha(Color32::WHITE, 0.07));
                area.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let current = *pid == entry;
            match entry {
                None => {
                    top.text(pos2(row.left() + 14.0, row.center().y), Align2::LEFT_CENTER, "All clients", font(fonts::UI, 13.0), theme.text);
                }
                Some(p) => {
                    let identity = session.clients.identity(p).clone();
                    let dot = pos2(row.left() + 16.0, row.center().y);
                    if identity.alive {
                        top.circle_filled(dot, 3.5, theme.accent);
                    } else {
                        top.circle_stroke(dot, 3.2, Stroke::new(1.0, theme.text4));
                    }
                    let name = identity.file_name().map_or_else(|| format!("PID {p}"), str::to_owned);
                    top.text(pos2(row.left() + 30.0, row.center().y - 7.0), Align2::LEFT_CENTER, &name, font(fonts::UI, 13.0), theme.text);
                    let hint = identity.folder_hint().map_or_else(|| format!("PID {p}"), |h| format!("{h}  \u{b7}  {p}"));
                    let sub = if identity.alive { hint } else { format!("exited  \u{b7}  {p}") };
                    top.with_clip_rect(row).text(pos2(row.left() + 30.0, row.center().y + 9.0), Align2::LEFT_CENTER, sub, font(fonts::UI, 11.0), theme.text3);
                }
            }
            if current {
                paint::glyph(&top, pos2(row.right() - 18.0, row.center().y), glyph::CHECK, 11.0, theme.accent);
            }
            if hovered && clicked {
                chosen = Some(entry);
            }
            y += row_h;
        }
        });
        if let Some(entry) = chosen {
            *pid = entry;
            self.open = false;
        } else if clicked && !pointer.is_some_and(|p| menu.contains(p) || rect.contains(p)) {
            self.open = false;
        }
    }
}

/// Recent errors, at most one per client every `PULSE_SPACING` seconds:
/// (pid, age seconds), newest first. Feeds the sky's shockwaves.
pub fn recent_pulses(session: &LiveSession, now: f64, limit: usize) -> Vec<(u32, f32)> {
    let mut out: Vec<(u32, f32)> = Vec::new();
    for (pid, warning, age) in recent_alerts(session, now, 64) {
        if warning || out.iter().any(|&(p, a)| p == pid && (a - age).abs() < PULSE_SPACING) {
            continue;
        }
        out.push((pid, age));
        if out.len() == limit {
            break;
        }
    }
    out
}

const PULSE_SPACING: f32 = 0.5;

/// Recent errors and warnings, newest first: (pid, warning?, age seconds).
pub fn recent_alerts(session: &LiveSession, now: f64, limit: usize) -> Vec<(u32, bool, f32)> {
    let mut out = Vec::new();
    for event in session.store.events.recent().take(4096) {
        if event.arrived <= 0.0 || now - event.arrived > ALERT_SECONDS {
            break;
        }
        if matches!(event.level, Level::Error | Level::Warning) {
            out.push((event.pid, event.level == Level::Warning, (now - event.arrived) as f32));
            if out.len() == limit {
                break;
            }
        }
    }
    out
}

pub fn status_text(session: &LiveSession) -> String {
    let store = &session.store;
    let mut text = if store.visible_events() == 0 {
        "No events yet".to_owned()
    } else {
        format!("{} events", group_digits(store.visible_events() as u64))
    };
    if store.filter().is_active() {
        text += &format!("  \u{b7}  {} shown", group_digits(session.rows().len() as u64));
    }
    let missed = store.missed + session.health.dropped + session.health.live_dropped;
    if missed > 0 {
        text += &format!("  \u{b7}  {} events were missed", group_digits(missed));
    }
    if session.health.malformed > 0 {
        text += &format!("  \u{b7}  {} could not be read", group_digits(session.health.malformed));
    }
    text += &match &session.state {
        SourceState::Listening { .. } => "  \u{b7}  listening on this PC".to_owned(),
        SourceState::Mirroring { .. } => "  \u{b7}  live from Client Logs".to_owned(),
        SourceState::Searching => "  \u{b7}  starting".to_owned(),
        SourceState::Unavailable(reason) => format!("  \u{b7}  {reason}"),
    };
    text
}

pub struct LogList {
    pub scroll: f32,
    pub follow: bool,
    pub height: f32,
    pub row_h: f32,
}

impl LogList {
    pub fn new(row_h: f32) -> Self {
        Self { scroll: 0.0, follow: true, height: 400.0, row_h }
    }

    pub fn reset(&mut self) {
        self.scroll = 0.0;
        self.follow = true;
    }

    /// Changes the row height, keeping the same rows in view.
    pub fn set_row_height(&mut self, row_h: f32) {
        self.scroll *= row_h / self.row_h;
        self.row_h = row_h;
    }

    pub fn select_row(&mut self, session: &LiveSession, selected: &mut Option<u32>, row: usize) {
        let rows = session.rows();
        if rows.is_empty() {
            return;
        }
        let row = row.min(rows.len() - 1);
        *selected = Some(rows[row]);
        let top = row as f32 * self.row_h;
        if top < self.scroll {
            self.scroll = top;
        } else if top + self.row_h > self.scroll + self.height {
            self.scroll = top + self.row_h - self.height;
        }
        self.follow = row + 1 == rows.len();
    }

    /// Arrows, Page Up/Down, Home/End, / and Ctrl+F (search), Esc, Ctrl+C.
    pub fn keyboard(&mut self, ctx: &egui::Context, session: &mut LiveSession, selected: &mut Option<u32>, focus_search: &mut bool, now: f64) {
        if ctx.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::F)) {
            *focus_search = true;
        }
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let page = (self.height / self.row_h).floor().max(1.0) as isize;
        let (step, slash, escape, copy, end, home) = ctx.input(|i| {
            let mut step = 0isize;
            step += i.key_pressed(Key::ArrowDown) as isize - i.key_pressed(Key::ArrowUp) as isize;
            step += (i.key_pressed(Key::PageDown) as isize - i.key_pressed(Key::PageUp) as isize) * page;
            (step, i.key_pressed(Key::Slash), i.key_pressed(Key::Escape), i.modifiers.ctrl && i.key_pressed(Key::C), i.key_pressed(Key::End), i.key_pressed(Key::Home))
        });
        if slash {
            *focus_search = true;
        }
        if escape {
            *selected = None;
        }
        if end {
            self.follow = true;
        }
        if home {
            self.follow = false;
            self.scroll = 0.0;
        }
        if step != 0 {
            let current = selected.and_then(|s| session.rows().binary_search(&s).ok());
            let target = match current {
                Some(row) => (row as isize + step).max(0) as usize,
                None if step > 0 => (self.scroll / self.row_h) as usize,
                None => ((self.scroll + self.height) / self.row_h) as usize,
            };
            self.select_row(session, selected, target);
        }
        if copy && let Some(event) = *selected {
            session.copy_event(ctx, event as usize, now);
        }
    }

    fn columns(&self, row: Rect) -> [Rect; 5] {
        let flexible = (row.width() - 100.0 - 22.0 - 360.0).max(0.0);
        let client_w = 112.0 + (flexible * 0.14).min(56.0);
        let channel_w = 140.0 + (flexible * 0.2).min(80.0);
        let widths = [96.0, 22.0, client_w, channel_w];
        let mut x = row.left() + 16.0;
        let mut out = [Rect::NOTHING; 5];
        for (cell, w) in out.iter_mut().zip(widths) {
            *cell = Rect::from_min_max(pos2(x, row.top()), pos2(x + w, row.bottom()));
            x += w + 14.0;
        }
        out[4] = Rect::from_min_max(pos2(x, row.top()), pos2(row.right() - 16.0, row.bottom()));
        out
    }

    pub fn header(&self, painter: &Painter, rect: Rect, theme: &Theme) {
        let cols = self.columns(rect);
        for (cell, label) in [(cols[0], "TIME"), (cols[2], "CLIENT"), (cols[3], "CHANNEL"), (cols[4], "MESSAGE")] {
            caps(painter, pos2(cell.left(), rect.center().y), Align2::LEFT_CENTER, label, 9.5, theme.text4);
        }
    }

    /// The scrolling, virtualised rows.
    #[allow(clippy::too_many_arguments)]
    pub fn show(&mut self, ui: &Ui, painter: &Painter, rect: Rect, session: &mut LiveSession, selected: &mut Option<u32>, theme: &Theme, now: f64, motion: bool) {
        self.height = rect.height();
        let row_h = self.row_h;
        let total = session.rows().len();
        let content = total as f32 * row_h;
        let max_scroll = (content - rect.height()).max(0.0);
        let response = ui.interact(rect, Id::unique("kit-list"), Sense::click());
        if response.hovered() {
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            if dy > 0.0 {
                self.follow = false;
            }
            self.scroll -= dy;
            if dy < 0.0 && self.scroll >= max_scroll - 1.0 {
                self.follow = true;
            }
        }
        if self.follow {
            self.scroll = max_scroll;
        }
        self.scroll = self.scroll.clamp(0.0, max_scroll);

        let clip = painter.with_clip_rect(rect);
        // In a flood every visible row is new; arrivals then stay still.
        let motion = motion && session.rate() < ARRIVAL_MAX_RATE;
        let first = (self.scroll / row_h).floor() as usize;
        let offset = self.scroll - first as f32 * row_h;
        let count = (rect.height() / row_h).ceil() as usize + 1;
        let rows: Vec<u32> = session.rows().iter().skip(first).take(count).copied().collect();
        let pointer = response.hover_pos();
        for (k, &index) in rows.iter().enumerate() {
            let top = rect.top() - offset + k as f32 * row_h;
            let row = Rect::from_min_max(pos2(rect.left(), top), pos2(rect.right(), top + row_h));
            let (level, pid, unix_ms, arrived, records, channel) = {
                let e = &session.store.events[index as usize];
                (e.level, e.pid, e.unix_ms, e.arrived, e.records(), e.channel)
            };
            let is_selected = *selected == Some(index);
            let hovered = pointer.is_some_and(|p| row.contains(p));
            let plate = row.shrink2(vec2(6.0, 2.0));
            if is_selected {
                clip.rect_filled(plate, CornerRadius::same(8), theme.selected);
            } else if hovered {
                clip.rect_filled(plate, CornerRadius::same(8), theme.hover);
            } else if k > 0 {
                clip.line_segment([pos2(row.left() + 16.0, row.top()), pos2(row.right() - 16.0, row.top())], Stroke::new(1.0, theme.hairline));
            }
            let appear = if motion && arrived > 0.0 { ease_out(((now - arrived) / ARRIVAL_SECONDS) as f32) } else { 1.0 };
            let lift = (1.0 - appear) * 7.0;
            let row = row.translate(vec2(0.0, lift));
            let fade = |c: Color32| alpha(c, appear);
            let cols = self.columns(row);
            paint::cell_text(&clip, cols[0], &session.time_text(unix_ms), font(fonts::MONO, 11.5), fade(theme.text3), Align2::LEFT_CENTER);
            let level_color = theme.level(level);
            let dot = cols[1].center();
            if level == Level::Error {
                clip.circle_filled(dot, 8.0, alpha(level_color, 0.16 * appear));
            }
            clip.circle_filled(dot, if matches!(level, Level::Error | Level::Warning) { 3.4 } else { 2.6 }, fade(level_color));
            let label = session.client_label(pid);
            let mut job = LayoutJob::default();
            job.append(label.trim_end_matches(".exe"), 0.0, TextFormat::simple(font(fonts::UI, 12.5), fade(theme.text2)));
            job.append(&format!("  {pid}"), 0.0, TextFormat::simple(font(fonts::MONO, 10.5), fade(theme.text4)));
            paint::cell_job(&clip, cols[2], job, Align2::LEFT_CENTER);
            let name = session.store.channel_name(channel);
            let (module, rest) = name.split_once('/').unwrap_or(("", name));
            let mut job = LayoutJob::default();
            if !module.is_empty() {
                job.append(&format!("{module}/"), 0.0, TextFormat::simple(font(fonts::UI, 12.5), fade(theme.text4)));
            }
            job.append(rest, 0.0, TextFormat::simple(font(fonts::UI, 12.5), fade(theme.text3)));
            paint::cell_job(&clip, cols[3], job, Align2::LEFT_CENTER);
            let mut message = cols[4];
            if records > 1 {
                let tag = format!("+{}", records - 1);
                let w = text_width(&clip, &tag, font(fonts::MONO, 10.0)) + 14.0;
                let pill = Rect::from_min_size(pos2(message.right() - w, row.center().y - 9.0), vec2(w, 18.0));
                clip.rect_filled(pill, CornerRadius::same(9), alpha(Color32::WHITE, 0.06 * appear));
                clip.text(pill.center(), Align2::CENTER_CENTER, tag, font(fonts::MONO, 10.0), fade(theme.text3));
                message.max.x = pill.left() - 10.0;
            }
            let ink = if level == Level::Error { mix(theme.text, level_color, 0.2) } else { theme.text };
            let summary = session.store.events[index as usize].summary().to_owned();
            paint::cell_text(&clip, message, &summary, font(fonts::UI, 13.5), fade(ink), Align2::LEFT_CENTER);
        }

        if response.clicked()
            && let Some(p) = response.interact_pointer_pos()
        {
            let row = ((p.y - rect.top() + self.scroll) / row_h) as usize;
            if row < total {
                *selected = Some(session.rows()[row]);
                self.follow = self.follow && row + 1 == total;
            }
        }

        // Overlay scrollbar that appears on hover.
        if max_scroll > 0.0 {
            let track = Rect::from_min_max(pos2(rect.right() - 9.0, rect.top() + 4.0), pos2(rect.right() - 3.0, rect.bottom() - 4.0));
            let bar = ui.interact(track.expand2(vec2(5.0, 0.0)), Id::unique("kit-scroll"), Sense::click_and_drag());
            let shown = ui.ctx().animate_bool_with_time(Id::unique("kit-scroll-shown"), response.hovered() || bar.hovered() || bar.dragged(), 0.25);
            let thumb_h = (track.height() * rect.height() / content).max(36.0);
            let travel = (track.height() - thumb_h).max(1.0);
            if bar.dragged() {
                self.scroll = (self.scroll + bar.drag_delta().y * max_scroll / travel).clamp(0.0, max_scroll);
                self.follow = self.scroll >= max_scroll;
            } else if bar.clicked()
                && let Some(p) = bar.interact_pointer_pos()
            {
                self.scroll = ((p.y - track.top() - thumb_h / 2.0) / travel * max_scroll).clamp(0.0, max_scroll);
                self.follow = false;
            }
            let thumb = Rect::from_min_size(pos2(track.left(), track.top() + travel * self.scroll / max_scroll), vec2(track.width(), thumb_h));
            clip.rect_filled(thumb, CornerRadius::same(3), alpha(Color32::WHITE, 0.08 + 0.22 * shown));
        }

        // Way back to the newest rows.
        let below = total.saturating_sub(first + count);
        let held = session.pending_rows();
        if (!self.follow && below > 0) || held > 0 {
            let label = if held > 0 { format!("Paused  \u{b7}  {} new  \u{b7}  Resume", group_digits(held as u64)) } else { format!("{} newer  \u{b7}  Latest", group_digits(below as u64)) };
            let w = text_width(&clip, &label, font(fonts::UI, 12.5)) + 52.0;
            let pill = Rect::from_center_size(pos2(rect.center().x, rect.bottom() - 30.0), vec2(w, 34.0));
            let r = ui.interact(pill, Id::unique("kit-latest"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
            clip.rect_filled(pill.translate(vec2(0.0, 8.0)).expand(3.0), CornerRadius::same(20), alpha(Color32::BLACK, 0.45));
            clip.rect_filled(pill, CornerRadius::same(17), mix(theme.bg, Color32::WHITE, if r.hovered() { 0.12 } else { 0.07 }));
            clip.rect_stroke(pill, CornerRadius::same(17), Stroke::new(1.0, alpha(theme.accent, 0.5)), StrokeKind::Inside);
            paint::glyph(&clip, pos2(pill.left() + 22.0, pill.center().y), if held > 0 { glyph::PLAY } else { glyph::DOWN }, 11.0, theme.accent);
            clip.text(pos2(pill.left() + 36.0, pill.center().y), Align2::LEFT_CENTER, label, font(fonts::UI, 12.5), theme.text);
            if r.clicked() {
                session.set_paused(false);
                self.follow = true;
            }
        }
    }

    /// Centered message for an empty list; returns the rect below it.
    pub fn empty_state(&self, painter: &Painter, rect: Rect, session: &LiveSession, theme: &Theme, display: &str) -> Option<Rect> {
        if !session.rows().is_empty() {
            return None;
        }
        let (title, body) = match &session.state {
            SourceState::Searching => ("Starting", "Connecting to the client log feed\u{2026}"),
            SourceState::Unavailable(reason) => ("Not listening", reason.as_str()),
            _ if session.store.filter().is_active() && session.store.visible_events() > 0 => ("No matching events", "Try another search, level or client."),
            _ if session.store.clear_from > 0 => ("All clear", "New events will appear here."),
            SourceState::Mirroring { syncing: true } => ("Catching up", "Loading this session\u{2019}s events\u{2026}"),
            _ => ("Listening for EVE clients", "Start any client \u{2014} it connects on its own."),
        };
        let c = rect.center() - vec2(0.0, 24.0);
        tracked(painter, c, Align2::CENTER_CENTER, title, display, 26.0, theme.text, 1.0);
        painter.text(c + vec2(0.0, 34.0), Align2::CENTER_CENTER, body, font(fonts::UI, 13.5), theme.text3);
        Some(Rect::from_center_size(c + vec2(0.0, 84.0), vec2(220.0, 36.0)))
    }
}

/// Details drawer that glides in from the right over the list.
#[derive(Default)]
pub struct Drawer {
    shown: Option<u32>,
    received: Option<(u32, String)>,
}

impl Drawer {
    #[allow(clippy::too_many_arguments)]
    pub fn show(&mut self, ui: &mut Ui, painter: &Painter, area: Rect, width: f32, session: &mut LiveSession, selected: &mut Option<u32>, theme: &Theme, display: &str, now: f64, hwnd: Option<isize>, motion: bool) {
        if selected.is_some() {
            self.shown = *selected;
        }
        let duration = if motion { DRAWER_SECONDS } else { 0.0 };
        let t = ease_out(ui.ctx().animate_bool_with_time(Id::unique("kit-drawer"), selected.is_some(), duration));
        let Some(index) = self.shown.filter(|&i| (i as usize) < session.store.events.len()) else { return };
        if t <= 0.0 {
            return;
        }
        let width = width.min(area.width() - 40.0);
        let panel = Rect::from_min_max(pos2(area.right() - width * t, area.top()), pos2(area.right() - width * t + width, area.bottom()));
        let shade = Rect::from_min_max(pos2(panel.left() - 60.0, area.top()), pos2(panel.left(), area.bottom()));
        paint::hgradient(painter, shade, Color32::TRANSPARENT, alpha(Color32::BLACK, 0.45 * t));
        painter.rect_filled(panel, CornerRadius { nw: 16, sw: 16, ne: 0, se: 0 }, theme.glass);
        painter.rect_filled(panel, CornerRadius { nw: 16, sw: 16, ne: 0, se: 0 }, alpha(theme.bg, 0.94));
        painter.line_segment([panel.left_top() + vec2(0.0, 16.0), panel.left_bottom() - vec2(0.0, 16.0)], Stroke::new(1.0, theme.glass_edge));
        let block = ui.interact(panel, Id::unique("kit-drawer-block"), Sense::click());
        let _ = block;

        let (level, code, unix_ms, pid, channel, kind, records) = {
            let e = &session.store.events[index as usize];
            (e.level, e.level_code(), e.unix_ms, e.pid, e.channel, e.kind, e.records())
        };
        if self.received.as_ref().map(|r| r.0) != Some(index) {
            self.received = Some((index, session.store.received(index as usize)));
        }
        let received = self.received.as_ref().map(|r| r.1.clone()).unwrap_or_default();
        let identity = session.clients.identity(pid).clone();
        let x0 = panel.left() + 28.0;
        let x1 = panel.right() - 28.0;
        let mut y = panel.top() + 26.0;
        let level_color = theme.level(level);
        painter.circle_filled(pos2(x0 + 4.0, y + 7.0), 4.0, level_color);
        caps(painter, pos2(x0 + 16.0, y + 7.0), Align2::LEFT_CENTER, &level.name().to_uppercase(), 10.5, level_color);
        painter.text(pos2(x1 - 40.0, y + 7.0), Align2::RIGHT_CENTER, format!("#{}", group_digits(index as u64 + 1)), font(fonts::MONO, 11.5), theme.text3);
        let close = Rect::from_center_size(pos2(x1 - 8.0, y + 7.0), vec2(28.0, 28.0));
        let close_r = ui.interact(close, Id::unique("kit-drawer-close"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
        painter.circle_filled(close.center(), 13.0, alpha(Color32::WHITE, if close_r.hovered() { 0.14 } else { 0.06 }));
        paint::glyph(painter, close.center(), glyph::CLOSE, 9.0, theme.text);
        if close_r.clicked() {
            *selected = None;
        }
        y += 30.0;
        let summary = session.store.events[index as usize].summary().to_owned();
        let title = painter.layout(paint::limit(&summary, 600).to_owned(), font(display, 21.0), theme.text, x1 - x0);
        let title_h = title.size().y.min(84.0);
        painter.with_clip_rect(Rect::from_min_size(pos2(x0, y), vec2(x1 - x0, title_h))).galley(pos2(x0, y), title, theme.text);
        y += title_h + 10.0;
        painter.text(pos2(x0, y), Align2::LEFT_TOP, session.time_text(unix_ms), font(fonts::MONO, 12.5), theme.text2);
        y += 32.0;

        let channel_name = session.store.channel_name(channel).to_owned();
        let session_id = session.store.session.clone();
        let facts: [(&str, String); 6] = [
            ("Client", identity.file_name().map_or_else(|| format!("PID {pid}"), |n| format!("{n}  \u{b7}  PID {pid}"))),
            ("Channel", channel_name),
            ("Level", format!("{} ({})", level.name(), code.map_or("\u{2014}".into(), |c| c.to_string()))),
            ("Records", format!("{records}  \u{b7}  kind {kind}")),
            ("Image", identity.image.clone().unwrap_or_else(|| "\u{2014}".into())),
            ("Received", format!("{received}  \u{b7}  {session_id}")),
        ];
        let card_h = facts.len() as f32 * 26.0 + 16.0;
        let card = Rect::from_min_size(pos2(x0 - 8.0, y), vec2(x1 - x0 + 16.0, card_h));
        painter.rect_filled(card, CornerRadius::same(12), alpha(Color32::WHITE, 0.035));
        let mut fy = y + 8.0;
        for (label, value) in facts {
            painter.text(pos2(x0 + 6.0, fy + 13.0), Align2::LEFT_CENTER, label, font(fonts::UI, 12.0), theme.text3);
            let cell = Rect::from_min_max(pos2(x0 + 86.0, fy), pos2(x1 - 6.0, fy + 26.0));
            paint::cell_text(painter, cell, &value, font(fonts::UI, 12.5), theme.text2, Align2::LEFT_CENTER);
            fy += 26.0;
        }
        y = card.bottom() + 20.0;
        caps(painter, pos2(x0, y), Align2::LEFT_TOP, "MESSAGE", 9.5, theme.text4);
        y += 22.0;
        let actions_y = panel.bottom() - 64.0;
        let body = Rect::from_min_max(pos2(x0, y), pos2(x1 + 10.0, actions_y - 14.0));
        let text = session.store.events[index as usize].text.clone();
        let job = paint::message_job(&text, font(fonts::MONO, 12.5), &theme.message_colors(), body.width() - 14.0);
        ui.scope_builder(UiBuilder::new().max_rect(body).id_salt("kit-drawer-body"), |ui| {
            egui::ScrollArea::vertical().id_salt(("kit-message", index)).auto_shrink([false, false]).show(ui, |ui| {
                ui.add(egui::Label::new(job).selectable(true));
            });
        });
        let copy_w = pill_width(painter, true, "Copy event");
        let copy = Rect::from_min_size(pos2(x0, actions_y + 12.0), vec2(copy_w, 36.0));
        if pill_button(ui, painter, copy, "kit-copy", Some(glyph::COPY), "Copy event", theme, true).clicked() {
            session.copy_event(ui.ctx(), index as usize, now);
        }
        let export_w = pill_width(painter, true, "Export matching");
        let export = Rect::from_min_size(pos2(copy.right() + 10.0, actions_y + 12.0), vec2(export_w, 36.0));
        if pill_button(ui, painter, export, "kit-export", Some(glyph::SAVE), "Export matching", theme, false).clicked() {
            session.export(hwnd);
        }
    }
}

/// Width and height of the corner view switch.
pub const VIEW_TOGGLE_SIZE: Vec2 = Vec2::new(76.0, 34.0);

fn sparkle(painter: &Painter, center: Pos2, r: f32, color: Color32) {
    for (w, h) in [(0.26, 1.0), (1.0, 0.26)] {
        let points = vec![
            center + vec2(0.0, -r * h),
            center + vec2(r * w, 0.0),
            center + vec2(0.0, r * h),
            center + vec2(-r * w, 0.0),
        ];
        painter.add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
    }
    let small = center + vec2(r * 0.75, -r * 0.7);
    painter.circle_filled(small, r * 0.16, color);
}

fn planet(painter: &Painter, center: Pos2, r: f32, color: Color32) {
    painter.circle_filled(center, r * 0.52, color);
    let tilt = -0.42f32;
    let ring: Vec<Pos2> = (0..=40)
        .map(|i| {
            let a = i as f32 / 40.0 * std::f32::consts::TAU;
            let (x, y) = (a.cos() * r, a.sin() * r * 0.32);
            center + vec2(x * tilt.cos() - y * tilt.sin(), x * tilt.sin() + y * tilt.cos())
        })
        .collect();
    painter.add(egui::Shape::line(ring, egui::epaint::PathStroke::new(1.3, color)));
}

/// Corner switch between the two views: a lit sparkle (Monolith) or a lit
/// ringed planet (Event Horizon), with the knob gliding to the active side.
pub fn view_toggle(ui: &Ui, painter: &Painter, rect: Rect, horizon: bool, theme: &Theme) -> Response {
    let response = ui
        .interact(rect, Id::unique("view-toggle"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(if horizon { "Event Horizon view \u{2014} click for Monolith" } else { "Monolith view \u{2014} click for Event Horizon" });
    let t = ease_out(ui.ctx().animate_bool_with_time(Id::unique("view-toggle-knob"), horizon, 0.22));
    let hover = ui.ctx().animate_bool_with_time(Id::unique("view-toggle-hover"), response.hovered(), 0.15);
    let radius = (rect.height() / 2.0) as u8;
    painter.rect_filled(rect, CornerRadius::same(radius), theme.bg);
    painter.rect_filled(rect, CornerRadius::same(radius), mix(alpha(Color32::WHITE, 0.05), alpha(Color32::WHITE, 0.09), hover));
    painter.rect_stroke(rect, CornerRadius::same(radius), Stroke::new(1.0, mix(theme.glass_edge, alpha(theme.accent, 0.5), hover)), StrokeKind::Inside);
    let left = pos2(rect.left() + rect.height() / 2.0, rect.center().y);
    let right = pos2(rect.right() - rect.height() / 2.0, rect.center().y);
    let knob = left + (right - left) * t;
    let knob_r = rect.height() / 2.0 - 3.0;
    painter.circle_filled(knob, knob_r + 5.0, alpha(theme.accent, 0.10));
    painter.circle_filled(knob, knob_r, mix(alpha(theme.accent, 0.20), alpha(theme.accent, 0.28), hover));
    painter.circle_stroke(knob, knob_r, Stroke::new(1.0, alpha(theme.accent, 0.65)));
    let lit = |on: f32| mix(theme.text4, theme.accent, on);
    sparkle(painter, left, 8.5, lit(1.0 - t));
    planet(painter, right, 8.5, lit(t));
    response
}
