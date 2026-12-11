//! The Client Logs window: one live core, two views (Monolith by default,
//! Event Horizon on the corner switch). Views hold only art and theme, so
//! switching changes nothing but what is drawn: the feed, list position,
//! selection, filters and search all carry on exactly as they were.
use crate::{
    feed::Level,
    fonts::{self, font, glyph},
    horizon::Horizon,
    kit::{self, ClientMenu, Drawer, LogList, Theme},
    monolith::Monolith,
    paint::alpha,
    session::LiveSession,
    shell::{self, Instance, ShellEvent, Tray},
    sky,
    store::Filter,
    winsys,
};
use eframe::egui::{self, Align2, Pos2, Rect, Stroke, Ui, ViewportCommand, pos2};
use std::{sync::mpsc, time::Duration};

const DATA_FRAME: Duration = Duration::from_millis(16);
const AMBIENT_FRAME: Duration = Duration::from_millis(33);
const IDLE_FRAME: Duration = Duration::from_secs(1);
/// Distance of the view switch from the window's top-right corner.
const TOGGLE_MARGIN: Pos2 = Pos2::new(44.0, 17.0);
const STILL_LISTENING: &str = "Client Logs is still listening. Right-click this icon to reopen or quit.";
const QUIT_BLOCKED: &str = "Close the connected legacy clients and let any export finish before quitting.";

/// Everything both views share.
pub struct Core {
    pub session: LiveSession,
    pub logo: egui::TextureHandle,
    pub hwnd: Option<isize>,
    pub search: String,
    pub level: Option<Level>,
    pub pid: Option<u32>,
    pub selected: Option<u32>,
    pub list: LogList,
    pub drawer: Drawer,
    pub menu: ClientMenu,
    pub motion: bool,
    pub system_motion: bool,
    pub focus_search: bool,
    pub sky_clock: f64,
}

impl Core {
    pub fn motion(&self) -> bool {
        self.motion && self.system_motion
    }

    /// Export, Clear view and Pause, right to left from `right`.
    pub fn actions(&mut self, ui: &Ui, painter: &egui::Painter, right: f32, cy: f32, theme: &Theme) {
        let paused = self.session.paused();
        let exporting = self.session.exporting();
        let mut x = right - 19.0;
        if kit::icon_button(ui, painter, pos2(x, cy), "export", glyph::SAVE, theme, exporting, "Export all logs since Clear view (ignores view filters)").clicked() {
            self.session.export(self.hwnd);
        }
        x -= 48.0;
        if kit::icon_button(ui, painter, pos2(x, cy), "clear", glyph::CLEAR, theme, false, "Clear view (totals restart at zero)").clicked() {
            self.session.clear_view();
            self.selected = None;
            self.list.reset();
        }
        x -= 48.0;
        let tip = if paused { "Resume" } else { "Pause the list" };
        if kit::icon_button(ui, painter, pos2(x, cy), "pause", if paused { glyph::PLAY } else { glyph::PAUSE }, theme, paused, tip).clicked() {
            self.session.set_paused(!paused);
            if paused {
                self.list.follow = true;
            }
        }
    }

    pub fn footer(&mut self, ui: &Ui, painter: &egui::Painter, rect: Rect, side: f32, now: f64, theme: &Theme) {
        let status = painter.text(pos2(rect.left() + side, rect.center().y), Align2::LEFT_CENTER, kit::status_text(&self.session), font(fonts::UI, 12.0), theme.text3);
        if let Some((notice, age)) = self.session.notice(now) {
            let fade = (1.0 - (age - 3.0).max(0.0) as f32).clamp(0.0, 1.0);
            painter.text(pos2(status.right() + 24.0, rect.center().y), Align2::LEFT_CENTER, notice, font(fonts::UI, 12.0), alpha(theme.accent, fade));
        }
        let mut right = pos2(rect.right() - side, rect.center().y);
        let (r, w) = kit::switch(ui, painter, right, "motion", "Animations", self.motion(), self.system_motion, theme);
        if r.clicked() {
            self.motion = !self.motion;
        }
        if !self.system_motion {
            r.on_hover_text("Animations are off in your Windows settings.");
        }
        right.x -= w + 28.0;
        let (r, _) = kit::switch(ui, painter, right, "follow", "Follow latest", self.list.follow, true, theme);
        if r.clicked() {
            self.list.follow = !self.list.follow;
        }
    }

    pub fn list_area(&mut self, ui: &mut Ui, painter: &egui::Painter, head: Rect, rows: Rect, theme: &Theme, now: f64) {
        self.list.header(painter, head, theme);
        painter.line_segment([pos2(head.left() + 16.0, head.bottom()), pos2(head.right() - 16.0, head.bottom())], Stroke::new(1.0, theme.glass_edge));
        let motion = self.motion();
        self.list.show(ui, painter, rows, &mut self.session, &mut self.selected, theme, now, motion);
        self.list.empty_state(painter, rows, &self.session, theme, fonts::UI_LIGHT);
    }

    pub fn drawer(&mut self, ui: &mut Ui, painter: &egui::Painter, area: Rect, width: f32, theme: &Theme, now: f64) {
        let (hwnd, motion) = (self.hwnd, self.motion());
        self.drawer.show(ui, painter, area, width, &mut self.session, &mut self.selected, theme, fonts::UI_LIGHT, now, hwnd, motion);
    }

    pub fn search(&mut self, ui: &mut Ui, painter: &egui::Painter, rect: Rect, theme: &Theme) {
        if kit::search_field(ui, painter, rect, &mut self.search, "client-logs-search", theme, &mut self.focus_search).changed() {
            self.list.follow = true;
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum View {
    Monolith,
    Horizon,
}

pub struct ClientLogsApp {
    core: Core,
    view: View,
    monolith: Monolith,
    horizon: Horizon,
    tray: Option<Tray>,
    shell: mpsc::Receiver<ShellEvent>,
    _instance: Option<Instance>,
    hidden: bool,
    allow_close: bool,
    busy: bool,
    styled_view: Option<View>,
}

impl ClientLogsApp {
    pub fn new(cc: &eframe::CreationContext<'_>, instance: Option<(Instance, [usize; 2])>) -> Self {
        fonts::install(&cc.egui_ctx);
        let monolith = Monolith::new();
        let theme = &monolith.theme;
        cc.egui_ctx.global_style_mut(|style| {
            style.visuals = egui::Visuals::dark();
            style.visuals.panel_fill = theme.bg;
            style.visuals.extreme_bg_color = theme.bg;
            style.visuals.selection.bg_fill = alpha(theme.accent, 0.35);
            style.visuals.text_cursor.stroke = Stroke::new(1.5, theme.accent);
            style.visuals.override_text_color = Some(theme.text);
            style.interaction.selectable_labels = true;
        });
        if let Some(render_state) = &cc.wgpu_render_state {
            sky::install(render_state);
        }
        let size = crate::icon::WINDOW_ICON_SIZE as usize;
        let logo = cc.egui_ctx.load_texture(
            "logo",
            egui::ColorImage::from_rgba_unmultiplied([size, size], &crate::icon::render_rgba(size as u32)),
            egui::TextureOptions::LINEAR,
        );
        let (tx, shell) = mpsc::channel();
        let instance = instance.map(|(instance, events)| {
            shell::watch_requests(events, cc.egui_ctx.clone(), tx.clone());
            instance
        });
        let tray = shell::spawn_tray(cc.egui_ctx.clone(), tx);
        let system_motion = winsys::system_animations_enabled();
        Self {
            core: Core {
                session: LiveSession::start(&cc.egui_ctx),
                logo,
                hwnd: None,
                search: String::new(),
                level: None,
                pid: None,
                selected: None,
                list: LogList::new(Monolith::ROW_H),
                drawer: Drawer::default(),
                menu: ClientMenu::default(),
                motion: system_motion,
                system_motion,
                focus_search: false,
                sky_clock: 0.0,
            },
            view: View::Monolith,
            monolith,
            horizon: Horizon::new(),
            tray,
            shell,
            _instance: instance,
            hidden: false,
            allow_close: false,
            busy: false,
            styled_view: None,
        }
    }

    fn theme(&self) -> &Theme {
        match self.view {
            View::Monolith => &self.monolith.theme,
            View::Horizon => &self.horizon.theme,
        }
    }

    fn restore(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        if let Some(tray) = &self.tray {
            tray.hide();
        }
        self.hidden = false;
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        if let Some(tray) = &self.tray {
            tray.show(STILL_LISTENING);
        }
        self.hidden = true;
    }

    fn quit(&mut self, ctx: &egui::Context, now: f64) {
        let session = &mut self.core.session;
        if session.health.legacy_clients > 0 || session.exporting() {
            match (&self.tray, self.hidden) {
                (Some(tray), true) => tray.show(QUIT_BLOCKED),
                _ => session.notify(QUIT_BLOCKED.into(), now),
            }
            return;
        }
        self.allow_close = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn switch_view(&mut self) {
        self.view = match self.view {
            View::Monolith => View::Horizon,
            View::Horizon => View::Monolith,
        };
        let row_h = match self.view {
            View::Monolith => Monolith::ROW_H,
            View::Horizon => Horizon::ROW_H,
        };
        self.core.list.set_row_height(row_h);
    }

    fn schedule(&self, ctx: &egui::Context, now: f64) {
        let core = &self.core;
        if self.busy {
            ctx.request_repaint();
        } else if self.hidden || ctx.input(|i| i.viewport().minimized.unwrap_or(false)) {
            // Hidden: no ambience; arriving records still wake the logic.
        } else if core.motion() {
            let newest = core.session.store.events.last().map_or(0.0, |e| e.arrived);
            ctx.request_repaint_after(if newest > 0.0 && now - newest < kit::ARRIVAL_SECONDS { DATA_FRAME } else { AMBIENT_FRAME });
        } else if core.session.notice(now).is_some() {
            ctx.request_repaint_after(AMBIENT_FRAME);
        } else {
            ctx.request_repaint_after(IDLE_FRAME);
        }
    }
}

impl eframe::App for ClientLogsApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        egui::Rgba::from(self.theme().bg).to_array()
    }

    /// Runs every frame and also while hidden in the tray.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = ctx.input(|i| i.time);
        self.busy = self.core.session.tick(now);
        while let Ok(event) = self.shell.try_recv() {
            match event {
                ShellEvent::Restore => self.restore(ctx),
                ShellEvent::Quit => self.quit(ctx, now),
            }
        }
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_close
            && (self.core.session.owns_listener() || self.core.session.exporting())
        {
            self.hide_to_tray(ctx);
        }
        if self.hidden && self.busy {
            ctx.request_repaint();
        }
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        if self.core.hwnd.is_none() {
            self.core.hwnd = crate::window_hwnd(frame);
        }
        if self.styled_view != Some(self.view)
            && let Some(hwnd) = self.core.hwnd
        {
            let (caption, text, border) = match self.view {
                View::Monolith => Monolith::CAPTION,
                View::Horizon => Horizon::CAPTION,
            };
            winsys::style_caption(hwnd, caption, text, border);
            self.styled_view = Some(self.view);
        }
        let core = &mut self.core;
        if core.motion() {
            core.sky_clock += f64::from(ctx.input(|i| i.stable_dt).min(0.1));
        }
        if core.pid.is_some_and(|pid| !core.session.clients.is_alive(pid)) {
            core.pid = None;
        }
        core.session.set_filter(Filter { search: core.search.clone(), level: core.level, pid: core.pid, channel: None });
        if core.selected.is_some_and(|s| s as usize >= core.session.store.events.len()) {
            core.selected = None;
        }
        core.list.keyboard(&ctx, &mut core.session, &mut core.selected, &mut core.focus_search, now);

        match self.view {
            View::Monolith => self.monolith.show(&mut self.core, ui, now),
            View::Horizon => self.horizon.show(&mut self.core, ui, now),
        }

        let full = ui.max_rect();
        let toggle = Rect::from_min_size(pos2(full.right() - TOGGLE_MARGIN.x - kit::VIEW_TOGGLE_SIZE.x, full.top() + TOGGLE_MARGIN.y), kit::VIEW_TOGGLE_SIZE);
        let painter = ui.painter().clone();
        if kit::view_toggle(ui, &painter, toggle, self.view == View::Horizon, self.theme()).clicked() {
            self.switch_view();
            ctx.request_repaint();
        }
        self.schedule(&ctx, now);
    }
}

/// Left edge available to a view's top-right controls (left of the switch).
pub fn controls_right(full: Rect) -> f32 {
    full.right() - TOGGLE_MARGIN.x - kit::VIEW_TOGGLE_SIZE.x - 18.0
}
