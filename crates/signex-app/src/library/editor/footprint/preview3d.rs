//! Interactive procedural 3D preview pane for the Footprint Editor (`3D` mode)
//! and Components panel 3D preview.
//!
//! Renders an interactive CPU 3D view (left/right drag to orbit, scroll/pinch to
//! zoom, double-click to reset) of the FR4 board slab, extruded copper pads,
//! silkscreen, courtyard outline, and `Footprint::body_3d` solid.

use iced::event::Event;
use iced::widget::canvas::{self, Action, Path, Stroke};
use iced::{Color, Element, Length, Point, Rectangle, Renderer, Theme, Widget, mouse};
use signex_library::{BodyShape, Footprint, FpGraphicKind};
use signex_types::theme::{ThemeId, ThemeTokens};

use crate::kit::canvas_ink::CanvasInk;
use crate::library::messages::LibraryMessage;

const DEFAULT_YAW_RAD: f32 = std::f32::consts::FRAC_PI_4;
const DEFAULT_PITCH_RAD: f32 = 0.60; // ~34° elevation
const MIN_PITCH_RAD: f32 = -std::f32::consts::FRAC_PI_2 + 0.08;
const MAX_PITCH_RAD: f32 = std::f32::consts::FRAC_PI_2 - 0.08;
const MIN_ZOOM: f32 = 0.25;
const MAX_ZOOM: f32 = 8.0;
const DOUBLE_CLICK_MS: u128 = 320;

/// Render the procedural 3D preview as an iced canvas widget (light backdrop).
pub fn view<'a>(fp: &'a Footprint) -> Element<'a, LibraryMessage> {
    let program = Preview3D {
        fp,
        ink: CanvasInk::for_theme(ThemeId::GraphiteLight),
    };
    iced::widget::Canvas::new(program)
        .width(Length::Fill)
        .height(Length::Fill)
        .boxed()
}

/// Render the procedural 3D preview themed to `tokens` (used by the standalone
/// Footprint Editor's `3D` mode).
pub fn view_with_tokens<'a>(
    fp: &'a Footprint,
    tokens: &ThemeTokens,
) -> Element<'a, LibraryMessage> {
    let program = Preview3D {
        fp,
        ink: CanvasInk::from_tokens(tokens),
    };
    iced::widget::Canvas::new(program)
        .width(Length::Fill)
        .height(Length::Fill)
        .boxed()
}

struct Preview3D<'a> {
    fp: &'a Footprint,
    ink: CanvasInk,
}

#[derive(Debug)]
struct OrbitState {
    yaw: f32,
    pitch: f32,
    zoom: f32,
    dragging: bool,
    last_pos: Option<Point>,
    last_click: Option<std::time::Instant>,
}

impl Default for OrbitState {
    fn default() -> Self {
        Self {
            yaw: DEFAULT_YAW_RAD,
            pitch: DEFAULT_PITCH_RAD,
            zoom: 1.0,
            dragging: false,
            last_pos: None,
            last_click: None,
        }
    }
}

#[derive(Clone, Copy)]
struct Vec3 {
    x: f32,
    y: f32,
    z: f32,
}

impl Vec3 {
    fn new(x: f64, y: f64, z: f64) -> Self {
        Self {
            x: x as f32,
            y: y as f32,
            z: z as f32,
        }
    }
}

struct Camera3D {
    cx: f32,
    cy: f32,
    mid_x: f32,
    mid_y: f32,
    scale: f32,
    cos_y: f32,
    sin_y: f32,
    cos_p: f32,
    sin_p: f32,
}

impl Camera3D {
    fn new(bounds: Rectangle, bbox: (f64, f64, f64, f64), orbit: &OrbitState) -> Self {
        let (w_min_x, w_min_y, w_max_x, w_max_y) = bbox;
        let world_w = (w_max_x - w_min_x).max(1.0) as f32;
        let world_h = (w_max_y - w_min_y).max(1.0) as f32;
        let span = world_w.hypot(world_h).max(2.0);
        let pad = 32.0_f32;
        let avail = (bounds.width - pad * 2.0)
            .min(bounds.height - pad * 2.0)
            .max(48.0);
        let base_scale = (avail / span * 0.85).max(2.0);
        Self {
            cx: bounds.width * 0.5,
            cy: bounds.height * 0.56,
            mid_x: ((w_min_x + w_max_x) * 0.5) as f32,
            mid_y: ((w_min_y + w_max_y) * 0.5) as f32,
            scale: base_scale * orbit.zoom,
            cos_y: orbit.yaw.cos(),
            sin_y: orbit.yaw.sin(),
            cos_p: orbit.pitch.cos(),
            sin_p: orbit.pitch.sin(),
        }
    }

    /// Project a 3D world point (mm) into `(screen_point, depth)` where larger
    /// `depth` is closer to the viewer.
    fn project(&self, p: Vec3) -> (Point, f32) {
        let x = p.x - self.mid_x;
        let y = p.y - self.mid_y;
        let z = p.z;
        // Rotate around Z (yaw), then tilt by pitch around screen-X.
        let rx = x * self.cos_y - y * self.sin_y;
        let ry = x * self.sin_y + y * self.cos_y;
        let sy_world = ry * self.sin_p + z * self.cos_p;
        let depth = -ry * self.cos_p + z * self.sin_p;
        (
            Point::new(self.cx + rx * self.scale, self.cy - sy_world * self.scale),
            depth,
        )
    }
}

struct Face {
    pts: [Point; 4],
    depth: f32,
    fill: Color,
    stroke: Option<Color>,
}

impl<'a> canvas::Program<LibraryMessage> for Preview3D<'a> {
    type State = OrbitState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<LibraryMessage>> {
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left | mouse::Button::Right,
            )) => {
                let pos = cursor.position_in(bounds)?;
                let now = std::time::Instant::now();
                if state
                    .last_click
                    .is_some_and(|prev| now.duration_since(prev).as_millis() <= DOUBLE_CLICK_MS)
                {
                    *state = OrbitState::default();
                    return Some(Action::request_redraw().and_capture());
                }
                state.last_click = Some(now);
                state.dragging = true;
                state.last_pos = Some(pos);
                Some(Action::capture())
            }
            Event::Mouse(mouse::Event::ButtonReleased(
                mouse::Button::Left | mouse::Button::Right,
            )) => {
                if state.dragging {
                    state.dragging = false;
                    state.last_pos = None;
                    return Some(Action::capture());
                }
                None
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) if state.dragging => {
                let pos = cursor.position_in(bounds)?;
                if let Some(prev) = state.last_pos {
                    let dx = pos.x - prev.x;
                    let dy = pos.y - prev.y;
                    state.yaw += dx * 0.01;
                    state.pitch = (state.pitch + dy * 0.01).clamp(MIN_PITCH_RAD, MAX_PITCH_RAD);
                }
                state.last_pos = Some(pos);
                Some(Action::request_redraw().and_capture())
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                cursor.position_in(bounds)?;
                let dy = match *delta {
                    mouse::ScrollDelta::Lines { y, .. } => y,
                    mouse::ScrollDelta::Pixels { y, .. } => y / 40.0,
                };
                if dy.abs() > f32::EPSILON {
                    let factor = 1.12_f32.powf(dy);
                    state.zoom = (state.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
                    return Some(Action::request_redraw().and_capture());
                }
                None
            }
            Event::Mouse(mouse::Event::PinchGesture { delta }) => {
                cursor.position_in(bounds)?;
                let factor = (1.0 + *delta as f32).clamp(0.5, 2.0);
                state.zoom = (state.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
                Some(Action::request_redraw().and_capture())
            }
            _ => None,
        }
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if state.dragging {
            mouse::Interaction::Grabbing
        } else if cursor.is_over(bounds) {
            mouse::Interaction::Grab
        } else {
            mouse::Interaction::default()
        }
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        frame.fill_rectangle(Point::ORIGIN, bounds.size(), self.ink.model_view_backdrop);

        let bbox = compute_bbox(self.fp);
        let (w_min_x, w_min_y, w_max_x, w_max_y) = bbox;
        let cam = Camera3D::new(bounds, bbox, state);

        // 1. FR4 board substrate slab (1.6 mm thick below z = 0).
        let board_top = Color::from_rgb(0.09, 0.22, 0.12);
        let board_side = Color::from_rgb(0.06, 0.15, 0.08);
        let board_edge = Color::from_rgba(0.28, 0.56, 0.32, 0.9);
        let mut board_faces = Vec::with_capacity(6);
        push_box_faces(
            &cam,
            (w_min_x - 0.8, w_min_y - 0.8, w_max_x + 0.8, w_max_y + 0.8),
            (-1.6, 0.0),
            board_top,
            board_side,
            Some(board_edge),
            &mut board_faces,
        );
        draw_sorted_faces(&mut frame, board_faces);

        // 2. Pads: extruded copper rectangles at z = 0..0.05 mm.
        let pad_height = 0.05_f64;
        let mut pad_faces = Vec::new();
        for pad in &self.fp.pads {
            let cx_w = pad.position[0];
            let cy_w = pad.position[1];
            let hw = pad.size[0] * 0.5;
            let hh = pad.size[1] * 0.5;
            let c = pad_color(pad);
            let side = darken(c, 0.72);
            push_box_faces(
                &cam,
                (cx_w - hw, cy_w - hh, cx_w + hw, cy_w + hh),
                (0.0, pad_height),
                c,
                side,
                Some(Color { a: 1.0, ..c }),
                &mut pad_faces,
            );
        }
        draw_sorted_faces(&mut frame, pad_faces);

        // 3. Top silkscreen lines & rectangles on z = 0.06 mm.
        let silk_color = Color::from_rgba(0.92, 0.92, 0.92, 0.85);
        for g in self.fp.silk_f.iter().chain(&self.fp.generated.silk) {
            draw_silk_graphic(&mut frame, &cam, &g.kind, 0.06, silk_color);
        }

        // 4. Courtyard outline at z = 0.02 mm.
        if !self.fp.courtyard.points.is_empty() {
            let courtyard_pts: Vec<Point> = self
                .fp
                .courtyard
                .points
                .iter()
                .map(|[x, y]| cam.project(Vec3::new(*x, *y, 0.02)).0)
                .collect();
            let path = Path::new(|b| {
                if let Some((first, rest)) = courtyard_pts.split_first() {
                    b.move_to(*first);
                    for p in rest {
                        b.line_to(*p);
                    }
                    b.close();
                }
            });
            frame.stroke(
                &path,
                Stroke::default()
                    .with_color(Color::from_rgba(0.95, 0.85, 0.20, 0.85))
                    .with_width(1.2),
            );
        }

        // 5. Body3D solid above the board.
        let body = &self.fp.body_3d;
        let body_bounds = body_bbox(self.fp);
        let bz = f64::from(body.offset_z_mm);
        let tz = bz + f64::from(body.height_mm).max(0.2);
        let side_c = Color::from_rgba(
            body.side_color[0],
            body.side_color[1],
            body.side_color[2],
            body.side_color[3].max(0.85),
        );
        let top_c = Color::from_rgba(
            body.top_color[0],
            body.top_color[1],
            body.top_color[2],
            body.top_color[3].max(0.85),
        );
        let mut body_faces = Vec::with_capacity(6);
        match body.shape {
            BodyShape::Extrude | BodyShape::Custom | BodyShape::Cylinder | BodyShape::Dome => {
                push_box_faces(
                    &cam,
                    body_bounds,
                    (bz, tz),
                    top_c,
                    side_c,
                    Some(Color::from_rgba(0.0, 0.0, 0.0, 0.35)),
                    &mut body_faces,
                );
            }
            _ => {
                push_box_faces(
                    &cam,
                    body_bounds,
                    (bz, tz),
                    top_c,
                    side_c,
                    Some(Color::from_rgba(0.0, 0.0, 0.0, 0.35)),
                    &mut body_faces,
                );
            }
        }
        draw_sorted_faces(&mut frame, body_faces);

        // Hint caption at bottom-left.
        let hint = match self.fp.step_attachment.as_ref() {
            Some(att) => format!(
                "3D View \u{00b7} {} \u{2014} drag to orbit, scroll to zoom, double-click to reset",
                att.filename
            ),
            None => "3D View \u{2014} drag to orbit, scroll to zoom, double-click to reset".into(),
        };
        frame.fill_text(canvas::Text {
            content: hint,
            position: Point::new(12.0, (bounds.height - 22.0).max(8.0)),
            size: 11.0.into(),
            color: self.ink.model_view_label,
            ..canvas::Text::default()
        });

        vec![frame.into_geometry()]
    }
}

fn push_box_faces(
    cam: &Camera3D,
    (x0, y0, x1, y1): (f64, f64, f64, f64),
    (z0, z1): (f64, f64),
    top_color: Color,
    side_color: Color,
    stroke: Option<Color>,
    out: &mut Vec<Face>,
) {
    let corners = [
        cam.project(Vec3::new(x0, y0, z0)), // 0
        cam.project(Vec3::new(x1, y0, z0)), // 1
        cam.project(Vec3::new(x1, y1, z0)), // 2
        cam.project(Vec3::new(x0, y1, z0)), // 3
        cam.project(Vec3::new(x0, y0, z1)), // 4
        cam.project(Vec3::new(x1, y0, z1)), // 5
        cam.project(Vec3::new(x1, y1, z1)), // 6
        cam.project(Vec3::new(x0, y1, z1)), // 7
    ];
    let quads: [([usize; 4], Color); 6] = [
        ([0, 3, 2, 1], darken(top_color, 0.65)),  // bottom
        ([4, 5, 6, 7], top_color),                // top
        ([0, 1, 5, 4], side_color),               // front (-Y)
        ([2, 3, 7, 6], darken(side_color, 0.85)), // back (+Y)
        ([1, 2, 6, 5], darken(side_color, 0.92)), // right (+X)
        ([3, 0, 4, 7], darken(side_color, 0.78)), // left (-X)
    ];
    for (idx, fill) in quads {
        let pts = [
            corners[idx[0]].0,
            corners[idx[1]].0,
            corners[idx[2]].0,
            corners[idx[3]].0,
        ];
        let depth =
            (corners[idx[0]].1 + corners[idx[1]].1 + corners[idx[2]].1 + corners[idx[3]].1) * 0.25;
        out.push(Face {
            pts,
            depth,
            fill,
            stroke,
        });
    }
}

fn draw_sorted_faces(frame: &mut canvas::Frame, mut faces: Vec<Face>) {
    faces.sort_by(|a, b| a.depth.total_cmp(&b.depth));
    for face in faces {
        fill_quad(frame, &face.pts, face.fill);
        if let Some(stroke) = face.stroke {
            stroke_quad(frame, &face.pts, stroke);
        }
    }
}

fn draw_silk_graphic(
    frame: &mut canvas::Frame,
    cam: &Camera3D,
    kind: &FpGraphicKind,
    z: f64,
    color: Color,
) {
    let stroke = Stroke::default().with_color(color).with_width(1.2);
    match kind {
        FpGraphicKind::Line { from, to } => {
            let a = cam.project(Vec3::new(from[0], from[1], z)).0;
            let b = cam.project(Vec3::new(to[0], to[1], z)).0;
            frame.stroke(&Path::line(a, b), stroke);
        }
        FpGraphicKind::Rectangle { from, to } => {
            let pts = [
                cam.project(Vec3::new(from[0], from[1], z)).0,
                cam.project(Vec3::new(to[0], from[1], z)).0,
                cam.project(Vec3::new(to[0], to[1], z)).0,
                cam.project(Vec3::new(from[0], to[1], z)).0,
            ];
            stroke_quad(frame, &pts, color);
        }
        FpGraphicKind::Circle { center, radius } => {
            let path = Path::new(|b| {
                let steps = 24;
                for i in 0..=steps {
                    let t = std::f64::consts::TAU * (i as f64) / (steps as f64);
                    let p = cam
                        .project(Vec3::new(
                            center[0] + radius * t.cos(),
                            center[1] + radius * t.sin(),
                            z,
                        ))
                        .0;
                    if i == 0 {
                        b.move_to(p);
                    } else {
                        b.line_to(p);
                    }
                }
                b.close();
            });
            frame.stroke(&path, stroke);
        }
        FpGraphicKind::Polygon { vertices } if vertices.len() >= 2 => {
            let path = Path::new(|b| {
                for (i, v) in vertices.iter().enumerate() {
                    let p = cam.project(Vec3::new(v[0], v[1], z)).0;
                    if i == 0 {
                        b.move_to(p);
                    } else {
                        b.line_to(p);
                    }
                }
                b.close();
            });
            frame.stroke(&path, stroke);
        }
        _ => {}
    }
}

fn darken(c: Color, factor: f32) -> Color {
    Color::from_rgba(c.r * factor, c.g * factor, c.b * factor, c.a)
}

fn fill_quad(frame: &mut canvas::Frame, pts: &[Point; 4], color: Color) {
    let path = Path::new(|b| {
        b.move_to(pts[0]);
        b.line_to(pts[1]);
        b.line_to(pts[2]);
        b.line_to(pts[3]);
        b.close();
    });
    frame.fill(&path, color);
}

fn stroke_quad(frame: &mut canvas::Frame, pts: &[Point; 4], color: Color) {
    let path = Path::new(|b| {
        b.move_to(pts[0]);
        b.line_to(pts[1]);
        b.line_to(pts[2]);
        b.line_to(pts[3]);
        b.close();
    });
    frame.stroke(&path, Stroke::default().with_color(color).with_width(1.0));
}

fn compute_bbox(fp: &Footprint) -> (f64, f64, f64, f64) {
    let mut bbox: Option<(f64, f64, f64, f64)> = None;
    let mut grow = |x0: f64, y0: f64, x1: f64, y1: f64| {
        bbox = Some(match bbox {
            Some((a, b, c, d)) => (a.min(x0), b.min(y0), c.max(x1), d.max(y1)),
            None => (x0, y0, x1, y1),
        });
    };
    for p in &fp.pads {
        let hw = p.size[0] * 0.5;
        let hh = p.size[1] * 0.5;
        grow(
            p.position[0] - hw,
            p.position[1] - hh,
            p.position[0] + hw,
            p.position[1] + hh,
        );
    }
    for v in &fp.courtyard.points {
        grow(v[0], v[1], v[0], v[1]);
    }
    bbox.unwrap_or((-3.0, -2.0, 3.0, 2.0))
}

/// The 3D body's box in footprint mm, `(x0, y0, x1, y1)`: what this
/// preview draws and the 3D body snap reads (#2726).
pub(crate) fn body_bbox(fp: &Footprint) -> (f64, f64, f64, f64) {
    if let Some(outline) = fp.body_3d.outline.as_ref() {
        let mut bbox: Option<(f64, f64, f64, f64)> = None;
        for v in &outline.points {
            bbox = Some(match bbox {
                Some((a, b, c, d)) => (a.min(v[0]), b.min(v[1]), c.max(v[0]), d.max(v[1])),
                None => (v[0], v[1], v[0], v[1]),
            });
        }
        if let Some(bb) = bbox {
            return bb;
        }
    }
    // Default: shrink the pad/courtyard bbox by 0.5mm so the body
    // doesn't crash through the courtyard.
    let (x0, y0, x1, y1) = compute_bbox(fp);
    let mx = 0.5_f64;
    (x0 + mx, y0 + mx, x1 - mx, y1 - mx)
}

fn pad_color(pad: &signex_library::Pad) -> Color {
    // Pick a colour from the pad's primary layer name. Falls back to
    // a generic copper colour for unknown layers.
    let name = pad.layers.first().map(|l| l.as_str()).unwrap_or("F.Cu");
    match name {
        "F.Cu" => Color::from_rgba(0.85, 0.55, 0.20, 1.0),
        "B.Cu" => Color::from_rgba(0.30, 0.45, 0.90, 1.0),
        _ => Color::from_rgba(0.75, 0.50, 0.20, 1.0),
    }
}
