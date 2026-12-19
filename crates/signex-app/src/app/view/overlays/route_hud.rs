//! Compact live Routing HUD: floats at the bottom-left of the PCB canvas
//! while a routing tool is armed, showing active net, layer (and armed via
//! transition), track width, via size, conflict mode, corner style, gloss
//! effort, and a live graphical min/target/max length-matching bar when the
//! routed net belongs to a matched-length group.

use super::*;
use iced::widget::{Space, column, container, row};
use signex_engine::pcb::route::{GlossEffort, RouteMode};
use signex_types::corner::CornerMode;
use signex_types::pcb::PcbBoard;
use signex_types::pcb_layer::PcbLayer;

use crate::app::pcb_tools::BoardPlaceTool;
use crate::kit::surface;
use crate::pcb_canvas::layer_style;
use crate::styles::{Radii, ti};

const TS: crate::styles::TypeScale = crate::styles::TypeScale::DEFAULT;
const SP: crate::styles::Spacing = crate::styles::Spacing::DEFAULT;

impl Signex {
    /// Floating live Routing HUD at the bottom-left of the PCB canvas in
    /// `window_id` while a routing tool is armed.
    pub(in crate::app::view) fn route_hud_overlay(
        &self,
        window_id: iced::window::Id,
    ) -> Option<Element<'_, Message>> {
        let win = (self.ui_state.main_window_id != Some(window_id)).then_some(window_id);
        let session = self.interaction_state.pcb_tool.as_ref()?;
        if session.window != win {
            return None;
        }
        if !matches!(
            session.tool,
            BoardPlaceTool::InteractiveRouting
                | BoardPlaceTool::DiffPairRouting
                | BoardPlaceTool::MultiRoute
                | BoardPlaceTool::QuickRoute
                | BoardPlaceTool::Track
        ) {
            return None;
        }
        let board = self.document_state.pcb_board(&session.path)?;
        let view = self.pcb_layer_view(&session.path);
        let active_copper = view.active().copper()?;
        let order = board.copper_order();
        let i18n = &self.ui_state.i18n;
        let tokens = &self.document_view.panel_ctx.tokens;
        let r = crate::styles::tokens::resolve(tokens);

        let active_layer = PcbLayer::Copper(active_copper);
        let layer_color = board
            .options
            .layer_color(active_layer)
            .map(|c| iced::Color::from_rgb8(c.r, c.g, c.b))
            .unwrap_or_else(|| layer_style::layer_colour(active_layer, tokens));
        let layer_text = if let Some(pv) = session.pending_via {
            format!(
                "{} -> {} (via)",
                layer_style::layer_name(i18n, &order, PcbLayer::Copper(pv.leg_layer)).into_string(),
                layer_style::layer_name(i18n, &order, PcbLayer::Copper(pv.target_layer))
                    .into_string(),
            )
        } else {
            layer_style::layer_name(i18n, &order, PcbLayer::Copper(active_copper)).into_string()
        };

        let net_num = session.route.map(|s| s.net).unwrap_or(0);
        let bus = session.router.as_ref().and_then(|rt| rt.bus.as_ref());
        let net_label = if let Some(bus) = bus {
            if session.tool == BoardPlaceTool::DiffPairRouting && bus.members.len() == 2 {
                let p = net_name_of(board, bus.members[0].net);
                let n = net_name_of(board, bus.members[1].net);
                format!("Pair: {p} / {n}")
            } else {
                format!("Bus ({} nets)", bus.members.len())
            }
        } else if net_num != 0 {
            net_name_of(board, net_num)
        } else {
            "Ready".to_string()
        };

        let page = &self.interaction_state.route_page;
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let width_mm = page
            .overrides
            .width_mm
            .or_else(|| session.route.map(|s| s.width_mm))
            .or(defaults.track_width_mm)
            .unwrap_or(signex_types::pcb::PCB_DEFAULT_TRACE_WIDTH_MM);
        let width_src = if page.overrides.width_mm.is_some() {
            "Ovr"
        } else if defaults.track_width_mm.is_some() {
            "Form"
        } else {
            "Rule"
        };
        let mut via = defaults.via(board, uuid::Uuid::nil(), signex_types::pcb::Point::new(0.0, 0.0));
        via.net = net_num;
        let target_layer = session
            .pending_via
            .map_or(active_copper, |pv| pv.target_layer);
        let from_layer = session
            .pending_via
            .map_or(active_copper, |pv| pv.leg_layer);
        via = self.page_via(board, via, (from_layer, target_layer));
        if let Some(router) = session.router.as_ref() {
            via = crate::app::handlers::pcb_tool::rule_via_clamped(via, &router.rules);
        }
        let via_d = via.diameter;
        let via_drill = via.drill;

        let mode_label = match self.interaction_state.route_mode {
            RouteMode::Walkaround => "Walk",
            RouteMode::Shove => "Push",
            RouteMode::IgnoreObstacles => "Ignore",
            RouteMode::StopAtObstacle => "Stop",
        };
        let corner_label = match self.interaction_state.board_corner_rule().mode {
            CornerMode::Angle45Start | CornerMode::Angle45End => "45°",
            CornerMode::Ortho90 => "90°",
            CornerMode::FreeAngle => "Any",
        };
        let tool_glosses = matches!(
            session.tool,
            BoardPlaceTool::InteractiveRouting | BoardPlaceTool::QuickRoute
        ) && bus.is_none();
        let gloss_skip = session.router.as_ref().and_then(|r| r.gloss.skip);
        let gloss_label = if !tool_glosses {
            "Gloss N/A".to_string()
        } else if let Some(signex_engine::pcb::route::GlossSkip::Pair) = gloss_skip {
            "Gloss N/A (pair)".to_string()
        } else {
            let effort = match page.gloss.route {
                GlossEffort::Off => "Off",
                GlossEffort::Weak => "Weak",
                GlossEffort::Strong => "Strong",
            };
            format!("Gloss {effort}")
        };
        let pushed_count = session.router.as_ref().map_or(0, |r| {
            let preview_shoved = r
                .preview
                .as_ref()
                .and_then(|p| p.leg.as_ref())
                .map(|l| l.shoved.as_slice())
                .unwrap_or(&[]);
            if r.draft.shoved.is_empty() {
                preview_shoved.len()
            } else if preview_shoved.is_empty() {
                r.draft.shoved.len()
            } else {
                let mut seen: std::collections::HashSet<uuid::Uuid> =
                    r.draft.shoved.iter().map(|s| s.uuid).collect();
                for s in preview_shoved {
                    seen.insert(s.uuid);
                }
                seen.len()
            }
        });
        let stopped_short = session
            .router
            .as_ref()
            .and_then(|r| r.preview.as_ref())
            .and_then(|p| p.leg.as_ref())
            .is_some_and(|l| l.stopped_at.is_some());
        let mut status_tail = format!("{mode_label} · {corner_label} · {gloss_label}");
        if pushed_count > 0 {
            status_tail.push_str(&format!(" · Push {pushed_count}"));
        }
        if stopped_short {
            status_tail.push_str(" · Stopped");
        }

        let swatch =
            container(Space::new().width(8.0).height(8.0)).style(move |_: &iced::Theme| {
                iced::widget::container::Style {
                    background: Some(iced::Background::Color(layer_color)),
                    border: iced::Border {
                        radius: 4.0.into(),
                        ..iced::Border::default()
                    },
                    ..iced::widget::container::Style::default()
                }
            });

        let label = |s: String| signex_i18n::UserText::new(s);
        let ink = ti(tokens.text);
        let top_row = row![
            swatch,
            signex_widgets::text(label(layer_text))
                .size(TS.caption)
                .color(ink),
            signex_widgets::text(label("·".to_string()))
                .size(TS.caption)
                .color(r.ink4),
            signex_widgets::text(label(net_label.clone()))
                .size(TS.caption)
                .color(ink),
            signex_widgets::text(label("·".to_string()))
                .size(TS.caption)
                .color(r.ink4),
            signex_widgets::text(label(format!("W {width_mm:.3}mm ({width_src})")))
                .size(TS.caption)
                .color(r.ink3),
            signex_widgets::text(label("·".to_string()))
                .size(TS.caption)
                .color(r.ink4),
            signex_widgets::text(label(format!("Via {via_d:.3}/{via_drill:.3}")))
                .size(TS.caption)
                .color(r.ink3),
            signex_widgets::text(label("·".to_string()))
                .size(TS.caption)
                .color(r.ink4),
            signex_widgets::text(label(status_tail))
                .size(TS.caption)
                .color(r.ink3),
        ]
        .spacing(SP.xs)
        .align_y(iced::Alignment::Center);

        let mut body = column![top_row.boxed()].spacing(SP.xs);

        // Graphical min / target / max length-matching bar when the active net
        // (or a diff-pair member net) belongs to a board LengthGroup.
        let matched_net = bus
            .and_then(|b| {
                b.members.iter().find_map(|m| {
                    let name = net_name_of(board, m.net);
                    board
                        .options
                        .length_groups
                        .iter()
                        .find(|g| g.has_member(&name))
                        .map(|g| (m.net, g))
                })
            })
            .or_else(|| {
                (net_num != 0).then(|| {
                    let name = net_name_of(board, net_num);
                    board
                        .options
                        .length_groups
                        .iter()
                        .find(|g| g.has_member(&name))
                        .map(|g| (net_num, g))
                })?
            });
        if let Some((match_net, group)) = matched_net {
            let revision = self
                .document_state
                .pcb_revisions
                .get(&session.path)
                .copied()
                .unwrap_or(0);
            let mut total_mm = self
                .interaction_state
                .pcb_canvas_for_window(window_id)
                .cached_net_matched_length_mm(board, match_net, revision);
            if let Some(router) = session.router.as_ref() {
                let drawn = router.gloss.drawn().unwrap_or(&router.draft);
                for seg in &drawn.tracks {
                    if seg.net == match_net {
                        total_mm += (seg.end.x - seg.start.x).hypot(seg.end.y - seg.start.y);
                    }
                }
                if let Some(leg) = router.preview.as_ref().and_then(|p| p.leg.as_ref()) {
                    for seg in &leg.tracks {
                        if seg.net == match_net {
                            total_mm += (seg.end.x - seg.start.x).hypot(seg.end.y - seg.start.y);
                        }
                    }
                }
            }
            let min_mm = (group.target_mm - group.tolerance_mm).max(0.0);
            let max_mm = group.target_mm + group.tolerance_mm;
            let delta = total_mm - group.target_mm;
            let bar_color = if total_mm < min_mm {
                iced::Color::from_rgb8(230, 162, 48)
            } else if total_mm <= max_mm {
                iced::Color::from_rgb8(56, 193, 114)
            } else {
                iced::Color::from_rgb8(229, 72, 77)
            };
            let span = (max_mm * 1.15).max(group.target_mm).max(0.01);
            let frac = (total_mm / span).clamp(0.0, 1.0) as f32;
            let bar_w = 140.0_f32;
            let fill_w = (bar_w * frac).max(2.0);
            let track_bg = r.line_strong;
            let fill_bar =
                container(Space::new().width(fill_w).height(5.0)).style(move |_: &iced::Theme| {
                    iced::widget::container::Style {
                        background: Some(iced::Background::Color(bar_color)),
                        border: iced::Border {
                            radius: 2.5.into(),
                            ..iced::Border::default()
                        },
                        ..iced::widget::container::Style::default()
                    }
                });
            let bar = container(fill_bar)
                .width(bar_w)
                .height(5.0)
                .style(move |_: &iced::Theme| iced::widget::container::Style {
                    background: Some(iced::Background::Color(track_bg)),
                    border: iced::Border {
                        radius: 2.5.into(),
                        ..iced::Border::default()
                    },
                    ..iced::widget::container::Style::default()
                });
            let readout = format!(
                "{}: {total_mm:.2} / {:.2} ±{:.2} mm ({delta:+.2})",
                group.name, group.target_mm, group.tolerance_mm
            );
            body = body.push(
                row![
                    bar,
                    signex_widgets::text(label(readout))
                        .size(TS.caption)
                        .color(bar_color),
                ]
                .spacing(SP.s)
                .align_y(iced::Alignment::Center)
                .boxed(),
            );
        }

        let card = container(body)
            .padding([SP.xs, SP.s])
            .style(surface::framed(
                Some(r.raised),
                ti(tokens.border),
                Radii::GRAPHITE.control,
            ));

        let bounds = self.canvas_bounds_in(win);
        let left = bounds.x + SP.m;
        let bottom_pad = (self.window_size_of(win).1 - (bounds.y + bounds.height)).max(0.0) + 34.0;
        Some(
            column![
                Space::new().height(Length::Fill),
                row![Space::new().width(left), scroll_guard(card.boxed())],
                Space::new().height(bottom_pad),
            ]
            .width(Length::Fill)
            .height(Length::Fill)
            .boxed(),
        )
    }
}

fn net_name_of(board: &PcbBoard, net: u32) -> String {
    board
        .nets
        .iter()
        .find(|n| n.number == net)
        .filter(|n| !n.name.is_empty())
        .map(|n| n.name.clone())
        .unwrap_or_else(|| format!("Net #{net}"))
}
