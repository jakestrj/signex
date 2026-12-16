//! On-canvas zoom-culled copper labels for View Options ▸ Additional Options:
//! Pad Nets, Pad Numbers, Via Nets, Via Span, and Repeated Net Names on Tracks.

use std::collections::HashMap;

use iced::widget::canvas;
use iced::{Color, Point, Radians, Rectangle, alignment};
use signex_renderer::pcb::{BoardPaint, PcbLayerView};
use signex_types::pcb::PcbBoard;

use super::BoardCamera;

/// One label anchored on copper in board mm.
#[derive(Clone, Debug, PartialEq)]
pub struct CopperLabel {
    pub x_mm: f32,
    pub y_mm: f32,
    pub text: String,
    pub max_w_mm: f32,
    pub max_h_mm: f32,
    pub angle_deg: f32,
    pub net: u32,
}

/// Collect copper labels enabled in `view.options()` for visible items on `board`.
pub fn build_copper_labels(board: &PcbBoard, view: &PcbLayerView) -> Vec<CopperLabel> {
    let opts = view.options();
    if !opts.any_copper_label() {
        return Vec::new();
    }

    let net_names: HashMap<u32, &str> = board
        .nets
        .iter()
        .filter(|n| n.number != 0 && !n.name.is_empty())
        .map(|n| (n.number, n.name.as_str()))
        .collect();

    let mut out = Vec::new();

    if opts.pad_nets || opts.pad_numbers {
        for fp in &board.footprints {
            for pad in &fp.pads {
                if !view.shows_pad(fp, pad) {
                    continue;
                }
                let Ok(center) = pcb_geom::pad_world_center(fp, pad) else {
                    continue;
                };
                let c = center.to_mm();
                let net_num = pad.net.as_ref().map_or(0, |n| n.number);
                let num_text =
                    (opts.pad_numbers && !pad.number.is_empty()).then_some(pad.number.as_str());
                let net_text = opts
                    .pad_nets
                    .then(|| net_names.get(&net_num).copied())
                    .flatten();
                let label = match (num_text, net_text) {
                    (Some(n), Some(net)) => format!("{n}:{net}"),
                    (Some(n), None) => n.to_string(),
                    (None, Some(net)) => net.to_string(),
                    (None, None) => continue,
                };
                let max_w_mm = (pad.size.x.max(0.1) as f32) * 0.9;
                let max_h_mm = (pad.size.y.max(0.1) as f32) * 0.72;
                out.push(CopperLabel {
                    x_mm: c.x as f32,
                    y_mm: c.y as f32,
                    text: label,
                    max_w_mm,
                    max_h_mm,
                    angle_deg: 0.0,
                    net: net_num,
                });
            }
        }
    }

    if opts.via_nets || opts.via_span {
        for via in &board.vias {
            if !view.shows_via(&via.layers) {
                continue;
            }
            let net_text = opts
                .via_nets
                .then(|| net_names.get(&via.net).copied())
                .flatten();
            let span_text = opts.via_span.then(|| via_span_label(via, board));
            let label = match (net_text, span_text) {
                (Some(net), Some(span)) => format!("{net} {span}"),
                (Some(net), None) => net.to_string(),
                (None, Some(span)) => span,
                (None, None) => continue,
            };
            let d = (via.diameter.max(0.2) as f32) * 0.85;
            out.push(CopperLabel {
                x_mm: via.position.x as f32,
                y_mm: via.position.y as f32,
                text: label,
                max_w_mm: d,
                max_h_mm: d * 0.65,
                angle_deg: 0.0,
                net: via.net,
            });
        }
    }

    if opts.repeated_net_names {
        for seg in &board.segments {
            if seg.net == 0 || !view.shows_any(std::slice::from_ref(&seg.layer)) {
                continue;
            }
            let Some(&net_name) = net_names.get(&seg.net) else {
                continue;
            };
            let dx = seg.end.x - seg.start.x;
            let dy = seg.end.y - seg.start.y;
            let len = dx.hypot(dy);
            if len < 1.5 || seg.width < 0.08 {
                continue;
            }
            let mut angle = dy.atan2(dx).to_degrees() as f32;
            if angle > 90.0 {
                angle -= 180.0;
            } else if angle <= -90.0 {
                angle += 180.0;
            }
            let step = (len / 2.0).clamp(6.0, 24.0);
            let count = ((len / step).floor() as usize).max(1);
            for i in 0..count {
                let t = (i as f64 + 0.5) / (count as f64);
                out.push(CopperLabel {
                    x_mm: (seg.start.x + dx * t) as f32,
                    y_mm: (seg.start.y + dy * t) as f32,
                    text: net_name.to_string(),
                    max_w_mm: (len / count as f64) as f32 * 0.85,
                    max_h_mm: seg.width as f32 * 0.78,
                    angle_deg: angle,
                    net: seg.net,
                });
            }
        }
    }

    out
}

fn via_span_label(via: &signex_types::pcb::Via, board: &PcbBoard) -> String {
    let layers = signex_renderer::pcb::board_copper_layers(&board.layers);
    let total = layers.len().max(2);
    let parsed: Vec<_> = via
        .layers
        .iter()
        .filter_map(|name| signex_types::format::parse_pcb_layer(name)?.copper())
        .collect();
    if let (Some(&lo), Some(&hi)) = (parsed.iter().min(), parsed.iter().max()) {
        let a = layers.iter().position(|&l| l == lo).map_or(1, |i| i + 1);
        let b = layers
            .iter()
            .position(|&l| l == hi)
            .map_or(total, |i| i + 1);
        return format!("L{a}-L{b}");
    }
    format!("L1-L{total}")
}

/// Maximum copper labels drawn in one frame so dense boards stay smooth
/// while panning at intermediate zoom levels.
const MAX_VISIBLE_COPPER_LABELS: usize = 400;

/// Draw zoom-culled copper labels onto `frame`.
pub(super) fn paint_copper_labels(
    frame: &mut canvas::Frame,
    labels: &[CopperLabel],
    paint: &BoardPaint,
    camera: &BoardCamera,
    view: Rectangle,
) {
    if labels.is_empty() {
        return;
    }
    let scale = camera.scale();
    // Precompute the visible world-space AABB once from the four viewport
    // corners so offscreen labels are culled with four float comparisons
    // before any screen projection or text layout.
    let margin = 24.0;
    let expanded = Rectangle {
        x: view.x - margin,
        y: view.y - margin,
        width: view.width + margin * 2.0,
        height: view.height + margin * 2.0,
    };
    let corners = [
        Point::new(expanded.x, expanded.y),
        Point::new(expanded.x + expanded.width, expanded.y),
        Point::new(expanded.x, expanded.y + expanded.height),
        Point::new(expanded.x + expanded.width, expanded.y + expanded.height),
    ]
    .map(|p| camera.screen_to_world(p));
    let (mut min_x, mut max_x) = (corners[0].x, corners[0].x);
    let (mut min_y, mut max_y) = (corners[0].y, corners[0].y);
    for c in &corners[1..] {
        min_x = min_x.min(c.x);
        max_x = max_x.max(c.x);
        min_y = min_y.min(c.y);
        max_y = max_y.max(c.y);
    }

    let turn = camera.rotation().degrees();
    let mirrored = camera.rotation().is_mirrored();
    let mut drawn = 0usize;

    for label in labels {
        if label.x_mm < min_x || label.x_mm > max_x || label.y_mm < min_y || label.y_mm > max_y {
            continue;
        }
        let avail_h_px = label.max_h_mm * scale;
        if avail_h_px < 6.0 {
            continue;
        }
        let avail_w_px = label.max_w_mm * scale;
        if avail_w_px < 10.0 {
            continue;
        }
        let est_char_px = avail_w_px / (label.text.len().max(1) as f32 * 0.62);
        let px = avail_h_px.min(est_char_px).min(12.0);
        if px < 6.0 {
            continue;
        }
        let pos = camera.world_to_screen(Point::new(label.x_mm, label.y_mm));
        if !expanded.contains(pos) {
            continue;
        }
        let alpha = 0.92 * paint.net_opacity(label.net);
        let color = Color::from_rgba(0.96, 0.96, 0.98, alpha);
        let angle_deg = if mirrored {
            -label.angle_deg - turn
        } else {
            label.angle_deg + turn
        };
        let mut rad = angle_deg.to_radians();
        if rad.abs() > std::f32::consts::FRAC_PI_2 {
            rad = (rad + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU);
            if rad > std::f32::consts::PI {
                rad -= std::f32::consts::TAU;
            }
        }
        if rad.abs() > 1e-3 {
            frame.with_save(|frame| {
                frame.translate(iced::Vector::new(pos.x, pos.y));
                frame.rotate(Radians(rad));
                frame.fill_text(canvas::Text {
                    content: label.text.clone(),
                    position: Point::ORIGIN,
                    color,
                    size: px.into(),
                    align_x: iced::advanced::text::Alignment::Center,
                    align_y: alignment::Vertical::Center,
                    ..canvas::Text::default()
                });
            });
        } else {
            frame.fill_text(canvas::Text {
                content: label.text.clone(),
                position: pos,
                color,
                size: px.into(),
                align_x: iced::advanced::text::Alignment::Center,
                align_y: alignment::Vertical::Center,
                ..canvas::Text::default()
            });
        }
        drawn += 1;
        if drawn >= MAX_VISIBLE_COPPER_LABELS {
            break;
        }
    }
}
