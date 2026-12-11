//! The Client Logs mark: a chamfered hull plate, a gate ring, and a signal
//! trace that spikes as it passes through the ring. Rendered analytically
//! (signed distances, 4x4 supersampling) so every size is drawn, not scaled.
//! Std-only: shared by build.rs (the .ico resource) and the running window.

/// Sizes written into the .ico resource (Windows picks per DPI and context).
pub const ICO_SIZES: [u32; 9] = [16, 20, 24, 32, 40, 48, 64, 128, 256];
/// Size used for the live window/taskbar icon.
pub const WINDOW_ICON_SIZE: u32 = 64;

const SUPERSAMPLE: u32 = 4;
const PLATE_HALF: f32 = 0.92;
const PLATE_CHAMFER: f32 = 1.38;
const RING_RADIUS: f32 = 0.50;
const PLATE_TOP: [f32; 3] = [0x1D as f32, 0x26 as f32, 0x39 as f32];
const PLATE_BOTTOM: [f32; 3] = [0x0A as f32, 0x0E as f32, 0x17 as f32];
const PLATE_EDGE: [f32; 3] = [0x5A as f32, 0x66 as f32, 0x80 as f32];
const RING: [f32; 3] = [0xEE as f32, 0xE7 as f32, 0xD9 as f32];
const TRACE: [f32; 3] = [0xFF as f32, 0xA6 as f32, 0x3D as f32];
const TRACE_HOT: [f32; 3] = [0xFF as f32, 0x5E as f32, 0x3A as f32];

/// Trace polyline in plate space (x right, y down), flat line with one spike.
const TRACE_POINTS: [(f32, f32); 6] = [
    (-0.78, 0.10),
    (-0.20, 0.10),
    (-0.07, -0.44),
    (0.07, 0.42),
    (0.19, 0.10),
    (0.78, 0.10),
];

fn segment_distance(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (px, py) = (p.0 - a.0, p.1 - a.1);
    let (bx, by) = (b.0 - a.0, b.1 - a.1);
    let h = ((px * bx + py * by) / (bx * bx + by * by)).clamp(0.0, 1.0);
    let (dx, dy) = (px - bx * h, py - by * h);
    (dx * dx + dy * dy).sqrt()
}

fn trace_distance(p: (f32, f32)) -> f32 {
    TRACE_POINTS
        .windows(2)
        .map(|w| segment_distance(p, w[0], w[1]))
        .fold(f32::MAX, f32::min)
}

fn plate_distance(p: (f32, f32)) -> f32 {
    let (x, y) = (p.0.abs(), p.1.abs());
    (x.max(y) - PLATE_HALF).max((x + y - PLATE_CHAMFER) * std::f32::consts::FRAC_1_SQRT_2)
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

/// Straight (non-premultiplied) RGBA, row-major, top row first.
pub fn render_rgba(size: u32) -> Vec<u8> {
    // Small sizes get heavier strokes so the mark survives 16 px.
    let weight = if size <= 20 { 1.75 } else if size <= 32 { 1.3 } else { 1.0 };
    let ring_half = 0.045 * weight;
    let trace_half = 0.042 * weight;
    let knockout = trace_half + 0.05 * weight;
    let edge_half = (0.9 / size as f32).max(0.012);
    let show_dot = size >= 32;

    let mut out = vec![0u8; (size * size * 4) as usize];
    let samples = (SUPERSAMPLE * SUPERSAMPLE) as f32;
    for py in 0..size {
        for px in 0..size {
            let mut acc = [0.0f32; 4];
            for sy in 0..SUPERSAMPLE {
                for sx in 0..SUPERSAMPLE {
                    let u = (px as f32 + (sx as f32 + 0.5) / SUPERSAMPLE as f32) / size as f32;
                    let v = (py as f32 + (sy as f32 + 0.5) / SUPERSAMPLE as f32) / size as f32;
                    let p = (u * 2.0 - 1.0, v * 2.0 - 1.0);
                    let plate = plate_distance(p);
                    if plate > 0.0 {
                        continue;
                    }
                    let mut c = mix(PLATE_TOP, PLATE_BOTTOM, v);
                    if plate > -edge_half * 2.0 {
                        c = mix(c, PLATE_EDGE, 0.55);
                    }
                    let trace = trace_distance(p);
                    let ring = ((p.0 * p.0 + p.1 * p.1).sqrt() - RING_RADIUS).abs();
                    if ring < ring_half && trace > knockout {
                        c = RING;
                    }
                    if trace < trace_half {
                        let heat = (1.0 - (p.1 + 0.44) / 0.86).clamp(0.0, 1.0) * (p.0.abs() < 0.2) as u8 as f32;
                        c = mix(TRACE, TRACE_HOT, heat * 0.8);
                    }
                    if show_dot {
                        let end = TRACE_POINTS[TRACE_POINTS.len() - 1];
                        let (dx, dy) = (p.0 - end.0, p.1 - end.1);
                        if (dx * dx + dy * dy).sqrt() < 0.075 {
                            c = TRACE;
                        }
                    }
                    acc[0] += c[0];
                    acc[1] += c[1];
                    acc[2] += c[2];
                    acc[3] += 1.0;
                }
            }
            let i = ((py * size + px) * 4) as usize;
            if acc[3] > 0.0 {
                out[i] = (acc[0] / acc[3]).round() as u8;
                out[i + 1] = (acc[1] / acc[3]).round() as u8;
                out[i + 2] = (acc[2] / acc[3]).round() as u8;
                out[i + 3] = (acc[3] / samples * 255.0).round() as u8;
            }
        }
    }
    out
}

/// A Windows .ico with uncompressed 32-bit DIB entries (alpha preserved).
pub fn ico_bytes() -> Vec<u8> {
    let images: Vec<(u32, Vec<u8>)> = ICO_SIZES
        .iter()
        .map(|&s| (s, dib(s, &render_rgba(s))))
        .collect();
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len() as u32;
    for (size, data) in &images {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.extend_from_slice(&[dim, dim, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in images {
        out.extend_from_slice(&data);
    }
    out
}

fn dib(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mask_stride = size.div_ceil(32) * 4;
    let mut out = Vec::with_capacity((40 + size * size * 4 + mask_stride * size) as usize);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&((size * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0u8; 24]);
    for row in (0..size).rev() {
        for col in 0..size {
            let i = ((row * size + col) * 4) as usize;
            out.extend_from_slice(&[rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
        }
    }
    out.extend(std::iter::repeat_n(0u8, (mask_stride * size) as usize));
    out
}
