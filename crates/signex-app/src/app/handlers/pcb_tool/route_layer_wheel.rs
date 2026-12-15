//! Altium-style Ctrl+Shift+mouse wheel layer switching on a board:
//! - Outside an active route: steps to the upper (`up = true`) or lower
//!   (`up = false`) visible signal layer.
//! - Mid-route (`InteractiveRouting`, `Track`, `QuickRoute`): commits the leg
//!   to the cursor (if moved off the anchor), places a rule-checked via at the
//!   transition point, switches to the upper/lower signal layer, and continues
//!   routing there. Multiple notches at the same point update/reuse that single
//!   via rather than stacking duplicates, and scrolling back to the origin
//!   layer before moving removes the temporary draft via.

use std::path::Path;

use pcb_geom::{CopperItem, layer_bit, via_layers};
use signex_engine::pcb::route::{LegRequest, RouteMode, RoutedLeg, SEARCH_BUDGET, via_fits};
use signex_engine::pcb::{BoardCommand, BoardItem, draw};
use signex_i18n::{ids, t};
use signex_renderer::pcb::signal_layers;
use signex_types::pcb::{Point, Via};
use signex_types::pcb_layer::{CopperLayer, PcbLayer};
use uuid::Uuid;

use super::route::next_leg_style;
use super::route_end::{
    joined_line, leg_end, track_end_refusal, via_other_net_refusal, with_end_via_unless_stopped,
};
use super::router::{AnchorVia, refusal_line, route_on, rule_via, walk_rules};
use crate::app::pcb_tools::BoardPlaceTool;
use crate::app::{PcbViewMsg, Signex};

impl Signex {
    /// Ctrl+Shift+wheel over the board at `at` (board mm): `up = true` moves
    /// toward an upper signal layer, `up = false` toward a lower signal layer.
    pub(crate) fn board_layer_wheel_scrolled(&mut self, at: Point, up: bool) {
        if self.is_board_tool_paused() {
            return;
        }
        let forward = !up;
        let routing_tool = self
            .own_board_tool()
            .filter(|session| !session.points.is_empty())
            .map(|session| session.tool)
            .filter(|tool| {
                matches!(
                    tool,
                    BoardPlaceTool::InteractiveRouting
                        | BoardPlaceTool::Track
                        | BoardPlaceTool::QuickRoute
                )
            });

        let Some(tool) = routing_tool else {
            self.apply_pcb_view_event(
                self.interaction_state.acting_window,
                PcbViewMsg::SignalLayerStepped { forward },
            );
            return;
        };

        let Some(target) = self.next_signal_copper_layer(forward) else {
            return;
        };
        let Some(board) = self.active_pcb() else {
            return;
        };
        let at = self.board_tool_point(board, at);
        if let Some(session) = self.own_board_tool_mut() {
            session.note = None;
        }

        match tool {
            BoardPlaceTool::InteractiveRouting => self.router_layer_wheel(at, target),
            BoardPlaceTool::Track => self.track_layer_wheel(at, target),
            BoardPlaceTool::QuickRoute => self.quick_route_layer_wheel(at, target),
            _ => {}
        }
    }

    /// The next visible signal copper layer in direction `forward` (`true` =
    /// lower layer, `false` = upper layer), or `None` when the active layer
    /// would not change.
    fn next_signal_copper_layer(&self, forward: bool) -> Option<CopperLayer> {
        let window = self.interaction_state.acting_window;
        let (path, board) = self.pcb_view_target(window)?;
        let mut view = self.pcb_layer_view(&path);
        let before = view.active();
        view.step_active(&signal_layers(&board.layers), forward);
        let after = view.active();
        (after != before).then(|| after.copper()).flatten()
    }

    /// Keep a pending `Ctrl+Shift+scroll` anchor via in sync if the user
    /// switches the active copper layer via a layer tab or `+`/`-`/`*` before
    /// routing away from that anchor, preventing stacked duplicate vias.
    pub(crate) fn sync_anchor_via_to_active_layer(&mut self, path: &Path) {
        let Some(new_layer) = self.pcb_layer_view(path).active().copper() else {
            return;
        };
        let Some(session) = self
            .interaction_state
            .pcb_tool
            .as_ref()
            .filter(|s| s.path == path && !s.points.is_empty())
        else {
            return;
        };
        if session.route.map(|r| r.layer) == Some(new_layer) {
            return;
        }
        let tool = session.tool;
        let point_count = session.points.len();
        let anchor = match session.points.last().copied() {
            Some(p) => p,
            None => return,
        };

        if tool == BoardPlaceTool::Track {
            if session
                .anchor_via_point
                .is_some_and(|(count, _)| count == point_count)
                && let Some(session) = self.interaction_state.pcb_tool.as_mut()
                && let Some(route) = session.route.as_mut()
            {
                route.layer = new_layer;
            }
            return;
        }

        let Some(av) = session
            .router
            .as_ref()
            .and_then(|r| r.anchor_via)
            .filter(|av| av.point_count == point_count)
        else {
            return;
        };

        if new_layer == av.from_layer {
            if let Some(session) = self.interaction_state.pcb_tool.as_mut() {
                if let Some(router) = session.router.as_mut() {
                    router.draft.vias.retain(|v| v.uuid != av.via_id);
                    router.anchor_via = None;
                }
                if let Some(route) = session.route.as_mut() {
                    route.layer = new_layer;
                }
            }
            self.refresh_route_gloss();
            return;
        }

        let Some(board) = self.document_state.pcb_board(path) else {
            return;
        };
        let Some(session) = self.interaction_state.pcb_tool.as_ref() else {
            return;
        };
        let Some(router) = session.router.as_ref() else {
            return;
        };
        let net = session.route.map_or(0, |r| r.net);
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let mut via = defaults.via(board, Uuid::now_v7(), anchor);
        via.net = net;
        if tool == BoardPlaceTool::InteractiveRouting {
            via = self.page_via(board, via, (av.from_layer, new_layer));
        }
        let via = rule_via(via, &router.rules);
        let new_id = via.uuid;

        if let Some(session) = self.interaction_state.pcb_tool.as_mut() {
            if let Some(router) = session.router.as_mut() {
                router.draft.vias.retain(|v| v.uuid != av.via_id);
                router.draft.add(RoutedLeg {
                    via: Some(via),
                    ..RoutedLeg::default()
                });
                router.anchor_via = Some(AnchorVia {
                    via_id: new_id,
                    from_layer: av.from_layer,
                    point_count,
                    confirmed: av.confirmed,
                });
            }
            if let Some(route) = session.route.as_mut() {
                route.layer = new_layer;
            }
        }
        self.refresh_route_gloss();
    }

    /// Interactive Routing: commit the current leg to `at` (when moved off the
    /// anchor), add or update the rule-checked via, and switch to `target`.
    fn router_layer_wheel(&mut self, at: Point, target: CopperLayer) {
        if let Err(why) = self.recheck_route() {
            if let Some(router) = self.own_router_mut() {
                router.refused = true;
            }
            let line = t!(self.ui_state.i18n, ids::PCB_ROUTE_STALE, "why" => why);
            self.note_board_tool(line.into_string());
            return;
        }
        let Some(current_layer) = self.tool_copper_layer(BoardPlaceTool::InteractiveRouting) else {
            return;
        };
        let Some(anchor) = self
            .own_board_tool()
            .and_then(|session| session.points.last().copied())
        else {
            return;
        };

        if self.clicks_run_end(at, anchor) {
            self.router_switch_via_at_anchor(anchor, current_layer, target);
            return;
        }

        let Some((board, session)) = self.active_pcb().zip(self.own_board_tool()) else {
            return;
        };
        let Some(router) = session.router.as_ref() else {
            return;
        };
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let classes = self.board_net_classes(&session.path);
        let from = session.route.map_or(current_layer, |route| route.layer);
        let (style, start_via) =
            next_leg_style(board, session, defaults, anchor, at, current_layer, classes);
        let start_via = start_via.map(|via| self.page_via(board, via, (from, current_layer)));
        let i18n = &self.ui_state.i18n;
        let end = match leg_end(
            i18n,
            board,
            defaults,
            &router.rules,
            at,
            start_via.as_ref(),
            style,
        ) {
            Ok(end) => end,
            Err(line) => {
                self.note_board_tool(line);
                return;
            }
        };
        let mut style = end.style;
        let leg = LegRequest {
            from: anchor,
            to: at,
            style,
            via: start_via.map(|via| rule_via(via, &router.rules)),
        };
        let interaction = &self.interaction_state;
        let corner = interaction.board_corner_rule();
        let route_mode = interaction.route_mode;
        let modes = (corner, route_mode, SEARCH_BUDGET);
        let end_via = end.via;
        let routed = route_on(board, router, leg, modes, Uuid::now_v7)
            .and_then(|leg| with_end_via_unless_stopped(board, router, leg, end_via, corner));
        let legs = match routed {
            Ok(legs) => legs,
            Err(refusal) => {
                let line = t!(self.ui_state.i18n, refusal_line(refusal));
                self.note_board_tool(line.into_string());
                return;
            }
        };
        let stopped = legs.first().and_then(|leg| leg.stopped_at);
        let reached = stopped.unwrap_or(at);
        let joined = end.joins.filter(|_| stopped.is_none()).map(|pad| {
            let line = joined_line(i18n, board, &pad, style.net);
            ((pad.footprint, pad.pad, style.net), line)
        });

        let target_bit = 1 << layer_bit(target);
        let covered_at_reached = legs
            .iter()
            .filter_map(|l| l.via.as_ref())
            .any(|v| v.position == reached && (via_layers(v) & target_bit) != 0);

        let extra_via = if !covered_at_reached && style.layer != target {
            let mut via = defaults.via(board, Uuid::now_v7(), reached);
            via.net = style.net;
            let via = self.page_via(board, via, (style.layer, target));
            let via = rule_via(via, &router.rules);
            if let Some(line) = via_other_net_refusal(
                i18n,
                board,
                &via,
                style.net,
                BoardPlaceTool::InteractiveRouting,
            ) {
                self.note_board_tool(line);
                return;
            }
            if route_mode != RouteMode::IgnoreObstacles {
                let mut draft_after = router.draft.clone();
                for l in &legs {
                    draft_after.add(l.clone());
                }
                let rules = &router.rules;
                let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
                let route_rules = walk_rules(board, &clearance, rules, corner);
                if let Err(refusal) = via_fits(board, &draft_after, &via, &route_rules) {
                    let line = t!(self.ui_state.i18n, refusal_line(refusal));
                    self.note_board_tool(line.into_string());
                    return;
                }
            }
            Some((via, style.layer))
        } else {
            None
        };

        style.layer = target;
        if let Some(session) = self.own_board_tool_mut() {
            session.points.push(reached);
            let point_count = session.points.len();
            session.route = Some(style);
            session.cursor = Some(reached);
            if let Some(router) = session.router.as_mut() {
                for l in legs {
                    router.gloss.record(&l, corner.mode);
                    router.draft.add(l);
                }
                router.anchor_via = extra_via.map(|(via, from_layer)| {
                    let via_id = via.uuid;
                    router.draft.add(RoutedLeg {
                        via: Some(via),
                        ..RoutedLeg::default()
                    });
                    AnchorVia {
                        via_id,
                        from_layer,
                        point_count,
                        confirmed: false,
                    }
                });
                router.refused = false;
                router.joined.extend(joined.as_ref().map(|(join, _)| *join));
                router
                    .joined_lines
                    .extend(joined.as_ref().map(|(_, line)| line.clone()));
            }
            session.note = joined.map(|(_, line)| line);
        }

        self.activate_copper_layer(target);
        self.refresh_route_gloss();
        self.sync_route_ratsnest();
        self.refresh_pcb_highlight();
    }

    /// Place, retarget, or remove the layer-change via at `anchor` without
    /// adding a leg (cursor is still at the route's end).
    fn router_switch_via_at_anchor(
        &mut self,
        anchor: Point,
        current_layer: CopperLayer,
        target: CopperLayer,
    ) {
        let Some((board, session)) = self.active_pcb().zip(self.own_board_tool()) else {
            return;
        };
        let Some(router) = session.router.as_ref() else {
            return;
        };
        let point_count = session.points.len();
        let existing = router.anchor_via.filter(|av| av.point_count == point_count);
        let origin_layer = existing
            .map(|av| av.from_layer)
            .or_else(|| session.route.map(|r| r.layer))
            .unwrap_or(current_layer);
        let old_via_id = existing.map(|av| av.via_id);

        if target == origin_layer {
            if let Some(session) = self.own_board_tool_mut() {
                if let Some(router) = session.router.as_mut() {
                    if let Some(id) = old_via_id {
                        router.draft.vias.retain(|v| v.uuid != id);
                    }
                    router.anchor_via = None;
                }
                if let Some(route) = session.route.as_mut() {
                    route.layer = target;
                }
                session.cursor = Some(anchor);
            }
            self.activate_copper_layer(target);
            self.refresh_route_gloss();
            self.sync_route_ratsnest();
            self.refresh_pcb_highlight();
            return;
        }

        let net = session.route.map_or(0, |r| r.net);
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let mut via = defaults.via(board, Uuid::now_v7(), anchor);
        via.net = net;
        let via = self.page_via(board, via, (origin_layer, target));
        let via = rule_via(via, &router.rules);
        let i18n = &self.ui_state.i18n;
        if let Some(line) =
            via_other_net_refusal(i18n, board, &via, net, BoardPlaceTool::InteractiveRouting)
        {
            self.note_board_tool(line);
            return;
        }
        let route_mode = self.interaction_state.route_mode;
        if route_mode != RouteMode::IgnoreObstacles {
            let mut draft_without_old = router.draft.clone();
            if let Some(id) = old_via_id {
                draft_without_old.vias.retain(|v| v.uuid != id);
            }
            let rules = &router.rules;
            let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
            let corner = self.interaction_state.board_corner_rule();
            let route_rules = walk_rules(board, &clearance, rules, corner);
            if let Err(refusal) = via_fits(board, &draft_without_old, &via, &route_rules) {
                let line = t!(self.ui_state.i18n, refusal_line(refusal));
                self.note_board_tool(line.into_string());
                return;
            }
        }

        let via_id = via.uuid;
        if let Some(session) = self.own_board_tool_mut() {
            if let Some(router) = session.router.as_mut() {
                if let Some(id) = old_via_id {
                    router.draft.vias.retain(|v| v.uuid != id);
                }
                router.draft.add(RoutedLeg {
                    via: Some(via),
                    ..RoutedLeg::default()
                });
                router.anchor_via = Some(AnchorVia {
                    via_id,
                    from_layer: origin_layer,
                    point_count,
                    confirmed: false,
                });
                router.refused = false;
            }
            if let Some(route) = session.route.as_mut() {
                route.layer = target;
            }
            session.cursor = Some(anchor);
        }

        self.activate_copper_layer(target);
        self.refresh_route_gloss();
        self.sync_route_ratsnest();
        self.refresh_pcb_highlight();
    }

    /// Track tool: place the current leg + via in one undo step (or a via at
    /// the anchor if none was placed here yet) and continue routing on `target`.
    fn track_layer_wheel(&mut self, at: Point, target: CopperLayer) {
        let Some(current_layer) = self.tool_copper_layer(BoardPlaceTool::Track) else {
            return;
        };
        let Some(board) = self.active_pcb() else {
            return;
        };
        let Some(session) = self.own_board_tool() else {
            return;
        };
        let Some(anchor) = session.points.last().copied() else {
            return;
        };
        let classes = self.track_tool_net_classes();
        let defaults = &self.interaction_state.pcb_tool_defaults;

        if self.clicks_run_end(at, anchor) {
            let point_count = session.points.len();
            if session
                .anchor_via_point
                .is_some_and(|(count, _)| count == point_count)
            {
                if let Some(session) = self.own_board_tool_mut() {
                    if let Some(route) = session.route.as_mut() {
                        route.layer = target;
                    }
                    session.anchor_via_point = Some((point_count, false));
                    session.cursor = Some(anchor);
                }
                self.activate_copper_layer(target);
                self.sync_route_ratsnest();
                self.refresh_pcb_highlight();
                return;
            }
            let (mut style, _) = next_leg_style(
                board,
                session,
                defaults,
                anchor,
                anchor,
                current_layer,
                classes,
            );
            let via = Via {
                attributes: Default::default(),
                net: style.net,
                ..defaults.via(board, Uuid::now_v7(), anchor)
            };
            if let Some(line) = via_other_net_refusal(
                &self.ui_state.i18n,
                board,
                &via,
                style.net,
                BoardPlaceTool::Track,
            ) {
                self.note_board_tool(line);
                return;
            }
            let command = BoardCommand::AddItems {
                items: vec![BoardItem::Via(via)],
            };
            self.run_placement("Track", Ok(vec![command]));
            style.layer = target;
            if let Some(session) = self.own_board_tool_mut() {
                session.route = Some(style);
                session.anchor_via_point = Some((session.points.len(), false));
                session.cursor = Some(anchor);
            }
            self.activate_copper_layer(target);
            self.sync_route_ratsnest();
            self.refresh_pcb_highlight();
            return;
        }

        let (mut style, start_via) =
            next_leg_style(board, session, defaults, anchor, at, current_layer, classes);
        let layer_via = Via {
            attributes: Default::default(),
            net: style.net,
            ..defaults.via(board, Uuid::now_v7(), at)
        };
        if let Some(line) = track_end_refusal(
            &self.ui_state.i18n,
            board,
            at,
            &style,
            start_via.as_ref(),
            Some(&layer_via),
        ) {
            self.note_board_tool(line);
            return;
        }
        let rule = self.interaction_state.board_corner_rule();
        let tracks = draw::track_run(anchor, at, rule, style, Uuid::now_v7);
        let mut items: Vec<BoardItem> = Vec::with_capacity(tracks.len() + 2);
        items.extend(start_via.map(BoardItem::Via));
        items.extend(tracks.into_iter().map(BoardItem::Segment));
        items.push(BoardItem::Via(layer_via));
        self.run_placement("Track", Ok(vec![BoardCommand::AddItems { items }]));

        style.layer = target;
        if let Some(session) = self.own_board_tool_mut() {
            session.points.push(at);
            let point_count = session.points.len();
            session.route = Some(style);
            session.anchor_via_point = Some((point_count, false));
            session.cursor = Some(at);
        }
        self.activate_copper_layer(target);
        self.sync_route_ratsnest();
        self.refresh_pcb_highlight();
    }

    /// Quick Route: add the straight leg to `at` (if moved) and a via at the
    /// transition point into the route draft, then continue routing on `target`.
    fn quick_route_layer_wheel(&mut self, at: Point, target: CopperLayer) {
        let Some(current_layer) = self.tool_copper_layer(BoardPlaceTool::QuickRoute) else {
            return;
        };
        let Some((board, session)) = self.active_pcb().zip(self.own_board_tool()) else {
            return;
        };
        let Some(anchor) = session.points.last().copied() else {
            return;
        };
        let Some(router) = session.router.as_ref() else {
            return;
        };
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let classes = self.track_tool_net_classes();

        if self.clicks_run_end(at, anchor) {
            let point_count = session.points.len();
            let existing = router.anchor_via.filter(|av| av.point_count == point_count);
            let origin_layer = existing
                .map(|av| av.from_layer)
                .or_else(|| session.route.map(|r| r.layer))
                .unwrap_or(current_layer);
            let old_via_id = existing.map(|av| av.via_id);

            if target == origin_layer {
                if let Some(session) = self.own_board_tool_mut() {
                    if let Some(router) = session.router.as_mut() {
                        if let Some(id) = old_via_id {
                            router.draft.vias.retain(|v| v.uuid != id);
                        }
                        router.anchor_via = None;
                    }
                    if let Some(route) = session.route.as_mut() {
                        route.layer = target;
                    }
                    session.cursor = Some(anchor);
                }
                self.activate_copper_layer(target);
                self.refresh_route_gloss();
                self.sync_route_ratsnest();
                self.refresh_pcb_highlight();
                return;
            }

            let net = session.route.map_or(0, |r| r.net);
            let mut via = defaults.via(board, Uuid::now_v7(), anchor);
            via.net = net;
            let via = rule_via(via, &router.rules);
            let via_id = via.uuid;
            if let Some(session) = self.own_board_tool_mut() {
                if let Some(router) = session.router.as_mut() {
                    if let Some(id) = old_via_id {
                        router.draft.vias.retain(|v| v.uuid != id);
                    }
                    router.draft.add(RoutedLeg {
                        via: Some(via),
                        ..RoutedLeg::default()
                    });
                    router.anchor_via = Some(AnchorVia {
                        via_id,
                        from_layer: origin_layer,
                        point_count,
                        confirmed: false,
                    });
                }
                if let Some(route) = session.route.as_mut() {
                    route.layer = target;
                }
                session.cursor = Some(anchor);
            }
            self.activate_copper_layer(target);
            self.refresh_route_gloss();
            self.sync_route_ratsnest();
            self.refresh_pcb_highlight();
            return;
        }

        let (mut style, start_via) =
            next_leg_style(board, session, defaults, anchor, at, current_layer, classes);
        let corner = self.interaction_state.board_corner_rule();
        let leg = RoutedLeg {
            tracks: draw::track_run(anchor, at, corner, style, Uuid::now_v7),
            via: start_via.map(|via| rule_via(via, &router.rules)),
            ..RoutedLeg::default()
        };
        let mut via = defaults.via(board, Uuid::now_v7(), at);
        via.net = style.net;
        let via = rule_via(via, &router.rules);
        let via_id = via.uuid;
        let from_layer = style.layer;
        style.layer = target;

        if let Some(session) = self.own_board_tool_mut() {
            session.points.push(at);
            let point_count = session.points.len();
            session.route = Some(style);
            session.cursor = Some(at);
            if let Some(router) = session.router.as_mut() {
                router.gloss.record(&leg, corner.mode);
                router.draft.add(leg);
                router.draft.add(RoutedLeg {
                    via: Some(via),
                    ..RoutedLeg::default()
                });
                router.anchor_via = Some(AnchorVia {
                    via_id,
                    from_layer,
                    point_count,
                    confirmed: false,
                });
            }
        }
        self.activate_copper_layer(target);
        self.refresh_route_gloss();
        self.sync_route_ratsnest();
        self.refresh_pcb_highlight();
    }

    fn activate_copper_layer(&mut self, layer: CopperLayer) {
        self.apply_pcb_view_event(
            self.interaction_state.acting_window,
            PcbViewMsg::ActiveLayerPicked(PcbLayer::Copper(layer)),
        );
    }
}
