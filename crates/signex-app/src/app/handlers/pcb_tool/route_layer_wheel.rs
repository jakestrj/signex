//! Altium-style Ctrl+Shift+mouse wheel layer switching on a board:
//! - Outside an active route: steps to the upper (`up = true`) or lower
//!   (`up = false`) visible signal layer.
//! - Mid-route (`InteractiveRouting`, `Track`, `QuickRoute`): arms a floating
//!   via targeting the upper/lower visible signal layer and updates the active
//!   layer indicator, without placing anything yet. The incoming leg and via
//!   follow the cursor until the user left-clicks, which places the leg and via
//!   and continues routing on the target layer. Scrolling back to the leg's
//!   origin layer cancels the floating via, and Esc/right-click cancels without
//!   dropping an accidental via.

use std::path::Path;

use pcb_geom::{CopperItem, layer_bit, via_layers};
use signex_engine::pcb::route::{
    LegRequest, PREVIEW_BUDGET, RouteMode, RouteRefusal, RoutedLeg, SEARCH_BUDGET, via_fits,
};
use signex_engine::pcb::{BoardCommand, BoardItem, draw};
use signex_i18n::{ids, t};
use signex_renderer::pcb::signal_layers;
use signex_types::pcb::{PcbBoard, Point, Via};
use signex_types::pcb_layer::{CopperLayer, PcbLayer};
use uuid::Uuid;

use super::route::next_leg_style;
use super::route_end::{
    joined_line, leg_end, router_line, track_end_refusal, via_other_net_refusal,
    with_end_via_unless_stopped,
};
use super::router::{
    PreviewKey, RouterPreview, refusal_line, route_on, route_on_revision, rule_via, walk_rules,
};
use super::{BoardToolSession, PendingVia};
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
        let routing_session = self
            .own_board_tool()
            .filter(|session| !session.points.is_empty())
            .filter(|session| {
                matches!(
                    session.tool,
                    BoardPlaceTool::InteractiveRouting
                        | BoardPlaceTool::Track
                        | BoardPlaceTool::QuickRoute
                        | BoardPlaceTool::DiffPairRouting
                        | BoardPlaceTool::MultiRoute
                )
            })
            .map(|session| {
                let bus_layer = session
                    .router
                    .as_ref()
                    .and_then(|r| r.bus.as_ref())
                    .map(|b| b.style.layer);
                (
                    bus_layer.or_else(|| session.route.map(|r| r.layer)),
                    session.pending_via,
                )
            });

        let Some((route_layer, existing_pending)) = routing_session else {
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
        let leg_layer = existing_pending
            .map(|pv| pv.leg_layer)
            .or_else(|| self.active_copper_layer())
            .or(route_layer);
        let Some(leg_layer) = leg_layer else {
            return;
        };
        let at = self.board_tool_point(board, at);
        let next_pending = (target != leg_layer).then_some(PendingVia {
            leg_layer,
            target_layer: target,
        });

        if let Some(session) = self.own_board_tool_mut() {
            session.pending_via = next_pending;
            session.cursor = Some(at);
            session.note = None;
        }
        self.activate_copper_layer(target);
        self.refresh_pcb_highlight();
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

    /// Keep an armed floating via in sync if the user switches the active layer
    /// via a layer tab or `+`/`-`/`*` before clicking to place it.
    pub(crate) fn sync_pending_via_to_active_layer(&mut self, path: &Path) {
        let active_copper = self.pcb_layer_view(path).active().copper();
        let Some(session) = self
            .interaction_state
            .pcb_tool
            .as_mut()
            .filter(|s| s.path == path)
        else {
            return;
        };
        let Some(pending) = session.pending_via else {
            return;
        };
        session.pending_via = match active_copper {
            Some(layer) if layer != pending.leg_layer => Some(PendingVia {
                leg_layer: pending.leg_layer,
                target_layer: layer,
            }),
            _ => None,
        };
    }

    /// Interactive Routing preview while a floating via is armed: routes the
    /// incoming leg on `pending.leg_layer` and previews/checks the via at the
    /// cursor (or at `anchor` when cursor == anchor).
    pub(super) fn router_preview_pending_via(
        &self,
        key: PreviewKey,
        pending: PendingVia,
    ) -> RouterPreview {
        let mut out = RouterPreview {
            key,
            leg: None,
            refused: None,
            aimed: Vec::new(),
            obstacles: Vec::new(),
            end_via: None,
        };
        let Some(session) = self.own_board_tool() else {
            return out;
        };
        let (Some(router), Some(board)) = (
            session.router.as_ref(),
            self.document_state.pcb_board(&session.path),
        ) else {
            return out;
        };
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let i18n = &self.ui_state.i18n;

        if key.cursor == key.anchor {
            let net = session.route.map_or(0, |r| r.net);
            let mut via = defaults.via(board, Uuid::nil(), key.anchor);
            via.net = net;
            let via = self.page_via(board, via, (pending.leg_layer, pending.target_layer));
            let via = rule_via(via, &router.rules);
            if let Some(line) =
                via_other_net_refusal(i18n, board, &via, net, BoardPlaceTool::InteractiveRouting)
            {
                out.refused = Some(line);
                return out;
            }
            if key.mode != RouteMode::IgnoreObstacles {
                let rules = &router.rules;
                let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
                let route_rules = walk_rules(board, &clearance, rules, key.corner);
                if let Err(refusal) = via_fits(board, &router.draft, &via, &route_rules) {
                    out.refused = Some(t!(i18n, refusal_line(refusal)).into_string());
                    return out;
                }
            }
            out.end_via = Some(via);
            return out;
        }

        let classes = self.board_net_classes(&session.path);
        let from = session.route.map_or(pending.leg_layer, |route| route.layer);
        let (style, start_via) = next_leg_style(
            board,
            session,
            defaults,
            key.anchor,
            key.cursor,
            pending.leg_layer,
            classes,
        );
        let start_via = start_via.map(|via| self.page_via(board, via, (from, pending.leg_layer)));
        let why = match leg_end(
            i18n,
            board,
            defaults,
            &router.rules,
            key.cursor,
            start_via.as_ref(),
            style,
        ) {
            Err(line) => line,
            Ok(end) => {
                let leg = LegRequest {
                    from: key.anchor,
                    to: key.cursor,
                    style: end.style,
                    via: start_via.map(|via| rule_via(via, &router.rules)),
                };
                let modes = (key.corner, key.mode, PREVIEW_BUDGET);
                match route_on_revision(board, router, key.revision, leg, modes, Uuid::nil) {
                    Ok(routed) => {
                        let reached = routed.stopped_at.unwrap_or(key.cursor);
                        let target_bit = 1 << layer_bit(pending.target_layer);
                        let covered_by_end = end
                            .via
                            .as_ref()
                            .filter(|_| routed.stopped_at.is_none())
                            .is_some_and(|v| {
                                v.position == reached && (via_layers(v) & target_bit) != 0
                            });
                        if covered_by_end {
                            out.end_via = end.via;
                            out.leg = Some(routed);
                            return out;
                        }
                        let mut via = defaults.via(board, Uuid::nil(), reached);
                        via.net = end.style.net;
                        let via =
                            self.page_via(board, via, (pending.leg_layer, pending.target_layer));
                        let via = rule_via(via, &router.rules);
                        if let Some(line) = via_other_net_refusal(
                            i18n,
                            board,
                            &via,
                            end.style.net,
                            BoardPlaceTool::InteractiveRouting,
                        ) {
                            line
                        } else if key.mode != RouteMode::IgnoreObstacles {
                            let mut draft_after = router.draft.clone();
                            draft_after.add(routed.clone());
                            let rules = &router.rules;
                            let clearance =
                                |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
                            let route_rules = walk_rules(board, &clearance, rules, key.corner);
                            match via_fits(board, &draft_after, &via, &route_rules) {
                                Ok(()) => {
                                    out.end_via = Some(via);
                                    out.leg = Some(routed);
                                    return out;
                                }
                                Err(refusal) => t!(i18n, refusal_line(refusal)).into_string(),
                            }
                        } else {
                            out.end_via = Some(via);
                            out.leg = Some(routed);
                            return out;
                        }
                    }
                    Err(RouteRefusal::Blocked) => {
                        let why = t!(i18n, ids::PCB_ROUTE_AIM_BLOCKED).into_string();
                        router_line(i18n, why)
                    }
                    Err(refusal) => t!(i18n, refusal_line(refusal)).into_string(),
                }
            }
        };
        out.aimed = draw::track_run(key.anchor, key.cursor, key.corner, style, Uuid::nil);
        out.obstacles = super::router::blocked_obstacles(board, router, key.revision, &out.aimed);
        out.refused = Some(why);
        out
    }

    /// Interactive Routing left-click while a floating via is armed: commits the
    /// leg on `pending.leg_layer` (if moved off `anchor`), places the via at
    /// `reached`, switches the route onto `pending.target_layer`, and continues
    /// routing on the target layer.
    pub(super) fn router_place_pending_via(&mut self, at: Point, pending: PendingVia) {
        if let Err(why) = self.recheck_route() {
            if let Some(router) = self.own_router_mut() {
                router.refused = true;
            }
            let line = t!(self.ui_state.i18n, ids::PCB_ROUTE_STALE, "why" => why);
            self.note_board_tool(line.into_string());
            return;
        }
        self.ensure_router_world_cache();
        let Some(anchor) = self
            .own_board_tool()
            .and_then(|session| session.points.last().copied())
        else {
            return;
        };

        if self.clicks_run_end(at, anchor) {
            self.router_place_pending_via_at_anchor(anchor, pending);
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
        let from = session.route.map_or(pending.leg_layer, |route| route.layer);
        let (style, start_via) = next_leg_style(
            board,
            session,
            defaults,
            anchor,
            at,
            pending.leg_layer,
            classes,
        );
        let start_via = start_via.map(|via| self.page_via(board, via, (from, pending.leg_layer)));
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
        let stopped_note = stopped.map(|p| {
            let short_mm = (at.x - p.x).hypot(at.y - p.y);
            format!(
                "Interactive Routing: stopped short of obstacle ({short_mm:.3} mm from cursor)"
            )
        });
        let joined = end.joins.filter(|_| stopped.is_none()).map(|pad| {
            let line = joined_line(i18n, board, &pad, style.net);
            ((pad.footprint, pad.pad, style.net), line)
        });

        let target_bit = 1 << layer_bit(pending.target_layer);
        let covered_at_reached = legs
            .iter()
            .filter_map(|l| l.via.as_ref())
            .any(|v| v.position == reached && (via_layers(v) & target_bit) != 0);

        let extra_via = if !covered_at_reached && style.layer != pending.target_layer {
            let mut via = defaults.via(board, Uuid::now_v7(), reached);
            via.net = style.net;
            let via = self.page_via(board, via, (style.layer, pending.target_layer));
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
            Some(via)
        } else {
            None
        };

        style.layer = pending.target_layer;
        self.push_route_undo();
        if let Some(session) = self.own_board_tool_mut() {
            session.points.push(reached);
            session.route = Some(style);
            session.pending_via = None;
            session.cursor = Some(reached);
            if let Some(router) = session.router.as_mut() {
                for l in legs {
                    router.gloss.record(&l, corner.mode);
                    router.add_leg(l);
                }
                if let Some(via) = extra_via {
                    router.add_leg(RoutedLeg {
                        via: Some(via),
                        ..RoutedLeg::default()
                    });
                }
                router.refused = false;
                router.joined.extend(joined.as_ref().map(|(join, _)| *join));
                router
                    .joined_lines
                    .extend(joined.as_ref().map(|(_, line)| line.clone()));
            }
            session.note = joined.map(|(_, line)| line).or(stopped_note);
        }

        self.activate_copper_layer(pending.target_layer);
        self.refresh_route_gloss();
    }

    /// Interactive Routing left-click right on `anchor` while a floating via is
    /// armed: places the via at `anchor`, switches to `pending.target_layer`,
    /// and continues routing there.
    fn router_place_pending_via_at_anchor(&mut self, anchor: Point, pending: PendingVia) {
        if let Err(why) = self.recheck_route() {
            if let Some(router) = self.own_router_mut() {
                router.refused = true;
            }
            let line = t!(self.ui_state.i18n, ids::PCB_ROUTE_STALE, "why" => why);
            self.note_board_tool(line.into_string());
            return;
        }
        let Some((board, session)) = self.active_pcb().zip(self.own_board_tool()) else {
            return;
        };
        let Some(router) = session.router.as_ref() else {
            return;
        };
        let net = session.route.map_or(0, |r| r.net);
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let mut via = defaults.via(board, Uuid::now_v7(), anchor);
        via.net = net;
        let via = self.page_via(board, via, (pending.leg_layer, pending.target_layer));
        let via = rule_via(via, &router.rules);
        let i18n = &self.ui_state.i18n;
        if let Some(line) =
            via_other_net_refusal(i18n, board, &via, net, BoardPlaceTool::InteractiveRouting)
        {
            self.note_board_tool(line);
            return;
        }
        if self.interaction_state.route_mode != RouteMode::IgnoreObstacles {
            let rules = &router.rules;
            let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
            let corner = self.interaction_state.board_corner_rule();
            let route_rules = walk_rules(board, &clearance, rules, corner);
            if let Err(refusal) = via_fits(board, &router.draft, &via, &route_rules) {
                let line = t!(self.ui_state.i18n, refusal_line(refusal));
                self.note_board_tool(line.into_string());
                return;
            }
        }

        self.push_route_undo();
        if let Some(session) = self.own_board_tool_mut() {
            if let Some(router) = session.router.as_mut() {
                router.add_leg(RoutedLeg {
                    via: Some(via),
                    ..RoutedLeg::default()
                });
                router.refused = false;
            }
            if let Some(route) = session.route.as_mut() {
                route.layer = pending.target_layer;
            }
            session.pending_via = None;
            session.cursor = Some(anchor);
        }
        self.activate_copper_layer(pending.target_layer);
        self.refresh_route_gloss();
    }

    /// Track tool preview while a floating via is armed: draws the incoming
    /// track on `pending.leg_layer` and the floating via at `cursor`.
    pub(super) fn track_preview_pending_via(
        &self,
        session: &BoardToolSession,
        board: &PcbBoard,
        cursor: Point,
        pending: PendingVia,
        preview: &mut PcbBoard,
    ) {
        let Some(anchor) = session.points.last().copied() else {
            return;
        };
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let classes = self.track_tool_net_classes();
        let (style, start_via) = next_leg_style(
            board,
            session,
            defaults,
            anchor,
            cursor,
            pending.leg_layer,
            classes,
        );
        let floating_via = Via {
            attributes: Default::default(),
            net: style.net,
            ..defaults.via(board, Uuid::nil(), cursor)
        };
        let refused = track_end_refusal(
            &self.ui_state.i18n,
            board,
            cursor,
            &style,
            start_via.as_ref(),
            Some(&floating_via),
        );
        if refused.is_some() {
            return;
        }
        if cursor != anchor {
            let rule = self.interaction_state.board_corner_rule();
            preview
                .segments
                .extend(draw::track_run(anchor, cursor, rule, style, Uuid::nil));
            preview.vias.extend(start_via);
        }
        preview.vias.push(floating_via);
    }

    /// Track tool left-click while a floating via is armed: places the leg on
    /// `pending.leg_layer` + via at `at` in one undo step and continues routing
    /// on `pending.target_layer`.
    pub(super) fn track_place_pending_via(&mut self, at: Point, pending: PendingVia) {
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
            let (mut style, _) = next_leg_style(
                board,
                session,
                defaults,
                anchor,
                anchor,
                pending.leg_layer,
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
            style.layer = pending.target_layer;
            if let Some(session) = self.own_board_tool_mut() {
                session.route = Some(style);
                session.pending_via = None;
                session.cursor = Some(anchor);
            }
            self.activate_copper_layer(pending.target_layer);
            return;
        }

        let (mut style, start_via) = next_leg_style(
            board,
            session,
            defaults,
            anchor,
            at,
            pending.leg_layer,
            classes,
        );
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

        style.layer = pending.target_layer;
        self.push_route_undo();
        if let Some(session) = self.own_board_tool_mut() {
            session.points.push(at);
            session.route = Some(style);
            session.pending_via = None;
            session.cursor = Some(at);
        }
        self.activate_copper_layer(pending.target_layer);
    }

    /// Quick Route preview while a floating via is armed: draws the straight
    /// leg on `pending.leg_layer` and the floating via at `cursor`.
    pub(super) fn quick_route_preview_pending_via(
        &self,
        session: &BoardToolSession,
        pending: PendingVia,
        preview: &mut PcbBoard,
    ) {
        let (Some(anchor), Some(cursor)) = (session.points.last().copied(), session.cursor) else {
            return;
        };
        let Some(board) = self.document_state.pcb_board(&session.path) else {
            return;
        };
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let classes = self.track_tool_net_classes();
        let (style, start_via) = next_leg_style(
            board,
            session,
            defaults,
            anchor,
            cursor,
            pending.leg_layer,
            classes,
        );
        if cursor != anchor {
            let corner = self.interaction_state.board_corner_rule();
            preview
                .segments
                .extend(draw::track_run(anchor, cursor, corner, style, Uuid::nil));
            preview.vias.extend(start_via);
        }
        let mut via = defaults.via(board, Uuid::nil(), cursor);
        via.net = style.net;
        if let Some(router) = session.router.as_ref() {
            via = rule_via(via, &router.rules);
        }
        preview.vias.push(via);
    }

    /// Quick Route left-click while a floating via is armed: appends the leg on
    /// `pending.leg_layer` (if moved) + via to `router.draft` and continues
    /// routing on `pending.target_layer` (without ending the route).
    pub(super) fn quick_route_place_pending_via(&mut self, at: Point, pending: PendingVia) {
        if let Err(why) = self.recheck_route() {
            if let Some(router) = self.own_router_mut() {
                router.refused = true;
            }
            let line = t!(self.ui_state.i18n, ids::PCB_ROUTE_STALE, "why" => why);
            self.note_board_tool(line.into_string());
            return;
        }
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
        let corner = self.interaction_state.board_corner_rule();
        let route_mode = self.interaction_state.route_mode;
        let i18n = &self.ui_state.i18n;

        if self.clicks_run_end(at, anchor) {
            let net = session.route.map_or(0, |r| r.net);
            let mut via = defaults.via(board, Uuid::now_v7(), anchor);
            via.net = net;
            let via = self.page_via(board, via, (pending.leg_layer, pending.target_layer));
            let via = rule_via(via, &router.rules);
            if let Some(line) =
                via_other_net_refusal(i18n, board, &via, net, BoardPlaceTool::QuickRoute)
            {
                self.note_board_tool(line);
                return;
            }
            if route_mode != RouteMode::IgnoreObstacles {
                let rules = &router.rules;
                let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
                let route_rules = walk_rules(board, &clearance, rules, corner);
                if let Err(refusal) = via_fits(board, &router.draft, &via, &route_rules) {
                    let line = t!(i18n, refusal_line(refusal));
                    self.note_board_tool(line.into_string());
                    return;
                }
            }
            self.push_route_undo();
            if let Some(session) = self.own_board_tool_mut() {
                if let Some(router) = session.router.as_mut() {
                    router.add_leg(RoutedLeg {
                        via: Some(via),
                        ..RoutedLeg::default()
                    });
                    router.refused = false;
                }
                if let Some(route) = session.route.as_mut() {
                    route.layer = pending.target_layer;
                }
                session.pending_via = None;
                session.cursor = Some(anchor);
            }
            self.activate_copper_layer(pending.target_layer);
            self.refresh_route_gloss();
            return;
        }

        let (mut style, start_via) = next_leg_style(
            board,
            session,
            defaults,
            anchor,
            at,
            pending.leg_layer,
            classes,
        );
        let from = session.route.map_or(pending.leg_layer, |route| route.layer);
        let start_via = start_via
            .map(|via| self.page_via(board, via, (from, pending.leg_layer)))
            .map(|via| rule_via(via, &router.rules));
        let leg = RoutedLeg {
            tracks: draw::track_run(anchor, at, corner, style, Uuid::now_v7),
            via: start_via,
            ..RoutedLeg::default()
        };
        let mut via = defaults.via(board, Uuid::now_v7(), at);
        via.net = style.net;
        let via = self.page_via(board, via, (pending.leg_layer, pending.target_layer));
        let via = rule_via(via, &router.rules);
        if let Some(line) =
            via_other_net_refusal(i18n, board, &via, style.net, BoardPlaceTool::QuickRoute)
        {
            self.note_board_tool(line);
            return;
        }
        if route_mode != RouteMode::IgnoreObstacles {
            let mut draft_after = router.draft.clone();
            draft_after.add(leg.clone());
            let rules = &router.rules;
            let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
            let route_rules = walk_rules(board, &clearance, rules, corner);
            if let Err(refusal) = via_fits(board, &draft_after, &via, &route_rules) {
                let line = t!(i18n, refusal_line(refusal));
                self.note_board_tool(line.into_string());
                return;
            }
        }
        style.layer = pending.target_layer;

        self.push_route_undo();
        if let Some(session) = self.own_board_tool_mut() {
            session.points.push(at);
            session.route = Some(style);
            session.pending_via = None;
            session.cursor = Some(at);
            if let Some(router) = session.router.as_mut() {
                router.gloss.record(&leg, corner.mode);
                router.add_leg(leg);
                router.add_leg(RoutedLeg {
                    via: Some(via),
                    ..RoutedLeg::default()
                });
                router.refused = false;
            }
        }
        self.activate_copper_layer(pending.target_layer);
        self.refresh_route_gloss();
    }

    /// Diff Pair / Multi-Route preview while a floating via is armed: draws the
    /// incoming member tracks on `pending.leg_layer` plus one transition via per
    /// member spaced orthogonally at the cursor.
    pub(super) fn bus_preview_pending_via(
        &self,
        session: &BoardToolSession,
        pending: PendingVia,
        preview: &mut PcbBoard,
    ) {
        let Some(router) = session.router.as_ref() else {
            return;
        };
        let Some(bus) = router.bus.as_ref() else {
            return;
        };
        let Some(board) = self.document_state.pcb_board(&session.path) else {
            return;
        };
        preview.segments.extend(router.draft.tracks.iter().cloned());
        preview.vias.extend(router.draft.vias.iter().cloned());
        preview.vias.extend(bus.start_vias.iter().cloned());
        let mut centre = session.points.clone();
        let cursor = session
            .cursor
            .unwrap_or_else(|| centre.last().copied().unwrap_or(Point::new(0.0, 0.0)));
        if centre.last() != Some(&cursor) {
            centre.push(cursor);
        }
        let leg_style = signex_engine::pcb::route::BusStyle {
            layer: pending.leg_layer,
            ..bus.style
        };
        let mut member_tips: Vec<Point> = Vec::new();
        if let Ok(tracks) = signex_engine::pcb::route::bus_tracks(
            board,
            &bus.members,
            &centre,
            &leg_style,
            Uuid::nil,
        ) {
            for member in &bus.members {
                if let Some(last) = tracks.iter().rev().find(|t| t.net == member.net) {
                    member_tips.push(last.end);
                }
            }
            preview.segments.extend(tracks);
        }
        if member_tips.len() != bus.members.len() {
            member_tips = bus_via_positions(&bus.members, &centre, cursor, bus.style.pitch_mm);
        }
        let defaults = &self.interaction_state.pcb_tool_defaults;
        for (member, tip) in bus.members.iter().zip(member_tips) {
            let mut via = defaults.via(board, Uuid::nil(), tip);
            via.net = member.net;
            let via = self.page_via(board, via, (pending.leg_layer, pending.target_layer));
            preview.vias.push(rule_via(via, &router.rules));
        }
    }

    /// Diff Pair / Multi-Route left-click while a floating via is armed: places
    /// the incoming member legs + transition vias and continues routing on
    /// `pending.target_layer`.
    pub(super) fn bus_place_pending_via(
        &mut self,
        tool: BoardPlaceTool,
        at: Point,
        pending: PendingVia,
    ) {
        if let Err(why) = self.recheck_route() {
            if let Some(router) = self.own_router_mut() {
                router.refused = true;
            }
            let line = t!(self.ui_state.i18n, ids::PCB_ROUTE_STALE, "why" => why);
            self.note_board_tool(line.into_string());
            return;
        }
        let Some((board, session)) = self.active_pcb().zip(self.own_board_tool()) else {
            return;
        };
        let Some(router) = session.router.as_ref() else {
            return;
        };
        let Some(bus) = router.bus.as_ref() else {
            return;
        };
        let Some(anchor) = session.points.last().copied() else {
            return;
        };
        let mut centre = session.points.clone();
        if !self.clicks_run_end(at, anchor) {
            centre.push(at);
        }
        let leg_style = signex_engine::pcb::route::BusStyle {
            layer: pending.leg_layer,
            ..bus.style
        };
        let incoming = if centre.len() >= 2 {
            match signex_engine::pcb::route::bus_tracks(
                board,
                &bus.members,
                &centre,
                &leg_style,
                Uuid::now_v7,
            ) {
                Ok(tracks) => tracks,
                Err(refusal) => {
                    let i18n = &self.ui_state.i18n;
                    let name = t!(i18n, tool.name()).into_string();
                    let line = t!(i18n, ids::PCB_ROUTE_REFUSED, "tool" => name, "why" => refusal.to_string());
                    self.note_board_tool(line.into_string());
                    return;
                }
            }
        } else {
            Vec::new()
        };
        let mut member_tips: Vec<Point> = Vec::with_capacity(bus.members.len());
        for member in &bus.members {
            if let Some(last) = incoming.iter().rev().find(|t| t.net == member.net) {
                member_tips.push(last.end);
            }
        }
        if member_tips.len() != bus.members.len() {
            member_tips = bus_via_positions(&bus.members, &centre, at, bus.style.pitch_mm);
        }
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let mut vias = Vec::with_capacity(bus.members.len());
        let mut next_members = Vec::with_capacity(bus.members.len());
        for (member, tip) in bus.members.iter().zip(member_tips) {
            let mut via = defaults.via(board, Uuid::now_v7(), tip);
            via.net = member.net;
            let via = self.page_via(board, via, (pending.leg_layer, pending.target_layer));
            vias.push(rule_via(via, &router.rules));
            next_members.push(signex_engine::pcb::route::BusMember {
                net: member.net,
                anchor: tip,
            });
        }
        let next_start = signex_engine::pcb::route::bus_start(&next_members).unwrap_or(at);
        self.push_route_undo();
        if let Some(session) = self.own_board_tool_mut() {
            session.points = vec![next_start];
            session.pending_via = None;
            session.cursor = Some(next_start);
            if let Some(route) = session.route.as_mut() {
                route.layer = pending.target_layer;
            }
            if let Some(router) = session.router.as_mut() {
                let mut bumped = false;
                if let Some(bus) = router.bus.as_mut() {
                    let start_vias = std::mem::take(&mut bus.start_vias);
                    for v in start_vias {
                        router.draft.vias.push(v);
                    }
                    router.draft.tracks.extend(incoming);
                    router.draft.vias.extend(vias);
                    bus.members = next_members;
                    bus.style.layer = pending.target_layer;
                    bumped = true;
                }
                if bumped {
                    router.bump_draft();
                }
                router.refused = false;
            }
        }
        self.activate_copper_layer(pending.target_layer);
        self.refresh_pcb_highlight();
    }

    fn activate_copper_layer(&mut self, layer: CopperLayer) {
        self.apply_pcb_view_event(
            self.interaction_state.acting_window,
            PcbViewMsg::ActiveLayerPicked(PcbLayer::Copper(layer)),
        );
    }
}

/// Fallback orthogonal via row centred at `at` spaced by `pitch_mm` when
/// `bus_tracks` has not laid a leg yet (e.g. clicking right at anchor).
fn bus_via_positions(
    members: &[signex_engine::pcb::route::BusMember],
    centre: &[Point],
    at: Point,
    pitch_mm: f64,
) -> Vec<Point> {
    let n = members.len();
    if n == 0 {
        return Vec::new();
    }
    let (dx, dy) = if centre.len() >= 2 {
        let prev = centre[centre.len() - 2];
        let vx = at.x - prev.x;
        let vy = at.y - prev.y;
        let len = vx.hypot(vy);
        if len > 1e-6 {
            (vx / len, vy / len)
        } else {
            (1.0, 0.0)
        }
    } else {
        (1.0, 0.0)
    };
    // Perpendicular unit vector.
    let (nx, ny) = (-dy, dx);
    let mid = (n as f64 - 1.0) * 0.5;
    (0..n)
        .map(|i| {
            let offset = (i as f64 - mid) * pitch_mm;
            Point::new(at.x + nx * offset, at.y + ny * offset)
        })
        .collect()
}
