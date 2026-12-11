//! Painting helpers shared by both presentations (one helper per job).
use crate::fonts;
use eframe::egui::{
    Align2, Color32, FontId, Mesh, Painter, Pos2, Rect, Shape, Stroke, Vec2,
    epaint::PathStroke,
    text::{LayoutJob, TextFormat, TextWrapping},
};

/// Longest single-line summary laid out per row (the rest is clipped anyway).
pub const ROW_TEXT_LIMIT: usize = 480;
/// Longest message body laid out in a details view.
pub const DETAILS_TEXT_LIMIT: usize = 96 * 1024;

pub fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub fn alpha(c: Color32, a: f32) -> Color32 {
    c.gamma_multiply(a.clamp(0.0, 1.0))
}

pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()), l(a.a(), b.a()))
}

/// Quad with per-corner colours (top-left, top-right, bottom-right, bottom-left).
pub fn quad(painter: &Painter, rect: Rect, colors: [Color32; 4]) {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), colors[0]);
    mesh.colored_vertex(rect.right_top(), colors[1]);
    mesh.colored_vertex(rect.right_bottom(), colors[2]);
    mesh.colored_vertex(rect.left_bottom(), colors[3]);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(Shape::mesh(mesh));
}

pub fn hgradient(painter: &Painter, rect: Rect, left: Color32, right: Color32) {
    quad(painter, rect, [left, right, right, left]);
}

pub fn vgradient(painter: &Painter, rect: Rect, top: Color32, bottom: Color32) {
    quad(painter, rect, [top, top, bottom, bottom]);
}

/// Octagonal "hull plate" outline with per-corner cuts (nw, ne, se, sw).
pub fn chamfer(rect: Rect, cuts: [f32; 4]) -> Vec<Pos2> {
    let [nw, ne, se, sw] = cuts;
    let (l, r, t, b) = (rect.left(), rect.right(), rect.top(), rect.bottom());
    let mut points = Vec::with_capacity(8);
    let mut push = |p: Pos2| {
        if points.last() != Some(&p) {
            points.push(p);
        }
    };
    push(Pos2::new(l + nw, t));
    push(Pos2::new(r - ne, t));
    push(Pos2::new(r, t + ne));
    push(Pos2::new(r, b - se));
    push(Pos2::new(r - se, b));
    push(Pos2::new(l + sw, b));
    push(Pos2::new(l, b - sw));
    push(Pos2::new(l, t + nw));
    points
}

pub fn plate(painter: &Painter, rect: Rect, cuts: [f32; 4], fill: Color32, stroke: Stroke) {
    let points = chamfer(rect, cuts);
    painter.add(Shape::convex_polygon(points.clone(), fill, Stroke::NONE));
    if stroke.width > 0.0 {
        let mut closed = points;
        closed.push(closed[0]);
        painter.add(Shape::line(closed, PathStroke::from(stroke)));
    }
}

/// Little L-shaped corner brackets around a rect (instrument framing).
pub fn brackets(painter: &Painter, rect: Rect, arm: f32, stroke: Stroke) {
    for (corner, dx, dy) in [
        (rect.left_top(), 1.0, 1.0),
        (rect.right_top(), -1.0, 1.0),
        (rect.right_bottom(), -1.0, -1.0),
        (rect.left_bottom(), 1.0, -1.0),
    ] {
        painter.line_segment([corner, corner + Vec2::new(arm * dx, 0.0)], stroke);
        painter.line_segment([corner, corner + Vec2::new(0.0, arm * dy)], stroke);
    }
}

pub fn glyph(painter: &Painter, center: Pos2, codepoint: char, size: f32, color: Color32) {
    painter.text(center, Align2::CENTER_CENTER, codepoint, fonts::font(fonts::ICONS, size), color);
}

pub fn limit(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Lays out `job` on one line within `cell`, ending in an ellipsis if it
/// overflows, and paints it. Nothing is drawn over what lies beneath.
pub fn cell_job(painter: &Painter, cell: Rect, mut job: LayoutJob, align: Align2) {
    job.wrap = TextWrapping::truncate_at_width(cell.width().max(1.0));
    let galley = painter.layout_job(job);
    let size = galley.size();
    let pos = match align.x() {
        eframe::egui::Align::Max => Pos2::new(cell.right() - size.x, cell.center().y - size.y / 2.0),
        eframe::egui::Align::Center => Pos2::new(cell.center().x - size.x / 2.0, cell.center().y - size.y / 2.0),
        eframe::egui::Align::Min => Pos2::new(cell.left(), cell.center().y - size.y / 2.0),
    };
    painter.galley(pos, galley, Color32::WHITE);
}

/// Single-line text within `cell`, ellipsis on overflow.
pub fn cell_text(painter: &Painter, cell: Rect, text: &str, font: FontId, color: Color32, align: Align2) {
    let job = LayoutJob::single_section(limit(text, ROW_TEXT_LIMIT).to_owned(), TextFormat::simple(font, color));
    cell_job(painter, cell, job, align);
}

/// Polyline + soft fill under it, for activity histories.
pub fn sparkline(painter: &Painter, rect: Rect, values: &[u32], color: Color32, fill: Color32) {
    if values.len() < 2 {
        return;
    }
    let peak = values.iter().copied().max().unwrap_or(0).max(1) as f32;
    let step = rect.width() / (values.len() - 1) as f32;
    let points: Vec<Pos2> = values
        .iter()
        .enumerate()
        .map(|(i, &v)| Pos2::new(rect.left() + i as f32 * step, rect.bottom() - (v as f32 / peak).sqrt() * rect.height()))
        .collect();
    if fill.a() > 0 {
        let mut mesh = Mesh::default();
        for p in &points {
            mesh.colored_vertex(*p, fill);
            mesh.colored_vertex(Pos2::new(p.x, rect.bottom()), Color32::TRANSPARENT);
        }
        for i in 0..points.len() as u32 - 1 {
            let k = i * 2;
            mesh.add_triangle(k, k + 1, k + 2);
            mesh.add_triangle(k + 1, k + 3, k + 2);
        }
        painter.add(Shape::mesh(mesh));
    }
    painter.add(Shape::line(points, PathStroke::new(1.2, color)));
}

/// Colours used when laying out a message body with trace structure.
pub struct MessageColors {
    pub text: Color32,
    pub dim: Color32,
    pub header: Color32,
    pub label: Color32,
    pub path: Color32,
    pub line_number: Color32,
    pub function: Color32,
    pub key: Color32,
}

fn split_frame(line: &str) -> Option<(&str, &str, &str, &str)> {
    // "<indent>/client/script/parklife/gameui.py(196) _UpdateCrashKeyValues"
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    let open = trimmed.find(".py(")? + 3;
    let close = open + trimmed[open..].find(')')?;
    let number = &trimmed[open + 1..close];
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((indent, &trimmed[..open], number, trimmed[close + 1..].trim_start()))
}

/// Lays out a message body, recognising Blue exception/stack trace structure.
pub fn message_job(text: &str, font: FontId, colors: &MessageColors, wrap_width: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    let fmt = |color: Color32| TextFormat { font_id: font.clone(), color, ..Default::default() };
    for (n, line) in limit(text, DETAILS_TEXT_LIMIT).split('\n').enumerate() {
        if n > 0 {
            job.append("\n", 0.0, fmt(colors.text));
        }
        let trimmed = line.trim();
        if ["EXCEPTION #", "REMOTEEXCEPTION #", "STACKTRACE #"].iter().any(|p| trimmed.starts_with(p)) {
            job.append(line, 0.0, fmt(colors.header));
        } else if trimmed.ends_with(" END") && trimmed.len() < 24 {
            job.append(line, 0.0, fmt(colors.dim));
        } else if trimmed == "Caught at:" || trimmed == "Thrown at:" || trimmed.ends_with("Traceback (most recent call last):") {
            job.append(line, 0.0, fmt(colors.label));
        } else if let Some((indent, path, number, function)) = split_frame(line) {
            job.append(indent, 0.0, fmt(colors.text));
            job.append(path, 0.0, fmt(colors.path));
            job.append("(", 0.0, fmt(colors.dim));
            job.append(number, 0.0, fmt(colors.line_number));
            job.append(") ", 0.0, fmt(colors.dim));
            job.append(function, 0.0, fmt(colors.function));
        } else if let Some(eq) = line.find(" = ").filter(|_| line.starts_with(' ')) {
            job.append(&line[..eq], 0.0, fmt(colors.key));
            job.append(&line[eq..], 0.0, fmt(colors.dim));
        } else {
            job.append(line, 0.0, fmt(colors.text));
        }
    }
    job
}
