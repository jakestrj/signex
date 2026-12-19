//! Interactive Routing (#2389) on the board in view. The first click starts
//! a route on the active copper layer, on the net of the copper under it,
//! with the width its net class (else the board) gives, held within the
//! written rules' limits. Each later click routes a leg to the point with
//! `signex_engine::pcb::route`: around other nets' copper at the rule
//! clearance, or pushing their tracks aside (`cycle_route_mode`), bent by
//! the corner rule of #2372; a layer change adds a via no smaller than the
//! rules allow. The legs stay off the board until the route ends (a click
//! on its end, Esc, a right-click, another tool), then land as one undo
//! step, checked against the board revision they were routed on. How a
//! board that changed under the route is handled: `docs/PCB_TOOLS.md`,
//! "Interactive Routing".

use std::sync::Arc;

use pcb_geom::CopperItem;
use pcb_geom::route::RouteIndex;
use signex_drc::DrcRules;
use signex_engine::pcb::draw::{self, TrackStyle};
use signex_engine::pcb::placement::grid_step_mm;
use signex_engine::pcb::route::{
    BusMember, BusStyle, LegRequest, PREVIEW_BUDGET, RouteDraft, RouteMode, RouteRefusal,
    RouteRules, RoutedLeg, SEARCH_BUDGET, draft_fits, join_pads, reaches_pad_of, route_index_for,
    route_leg, route_leg_with_index,
};
use signex_i18n::{MessageId, ids, t};
use signex_types::corner::CornerRule;
use signex_types::net_class::{NetClass, first_matching_class};
use signex_types::pcb::{PCB_GRID_MM, PcbBoard, Point, Segment, Via};
use signex_types::pcb_layer::CopperLayer;
use uuid::Uuid;

use super::route::{next_leg_style, start_on_copper};
use super::route_end::{joined_line, leg_end, router_line, with_end_via_unless_stopped};
use super::route_gloss::RouteGlossState;
use super::route_loops::route_commands;
use super::{BoardToolSession, PendingVia};
use crate::app::Signex;
use crate::app::pcb_tools::BoardPlaceTool;
use crate::app::state::pcb_edit::CheckedStep;

/// Cached [`RouteIndex`] for a `(board_revision, draft_gen)` pair so pointer
/// moves reuse the board's spatial index instead of cloning `PcbBoard`,
/// bulk-loading the R-tree, or structurally comparing `RouteDraft` on every
/// cursor event.
#[derive(Debug, Clone)]
pub struct CachedRouteIndex {
    pub revision: u64,
    pub draft_gen: u64,
    pub index: Arc<RouteIndex>,
}

impl PartialEq for CachedRouteIndex {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// The route being drawn: its legs not yet on the board, the rules they
/// keep (read once when the route starts) and the board revision they were
/// last checked against.
#[derive(Debug, Clone, PartialEq)]
pub struct RouterState {
    pub draft: RouteDraft,
    /// Monotonic generation bumped whenever `draft` mutates, avoiding full
    /// structural `RouteDraft` clones/comparisons on every pointer move.
    pub draft_gen: u64,
    pub rules: DrcRules,
    pub revision: u64,
    /// Landing the draft was refused once: the next Esc discards it.
    pub refused: bool,
    /// The leg the next click adds, routed for the pointer.
    pub preview: Option<RouterPreview>,
    /// The nets a Differential Pair or Multi-Route route runs side by side
    /// (`side_by_side.rs`); `None` for a one-net route.
    pub bus: Option<BusRoute>,
    /// Pads of no net the route ends on, `(footprint, pad, net)`: each
    /// joins the route's net when it lands (maintainer 2026-11-18).
    pub joined: Vec<(Uuid, Uuid, u32)>,
    /// What each pad of `joined` says once the route lands: the status bar
    /// says it at the click, Messages when the net is given.
    pub joined_lines: Vec<String>,
    /// Gloss while routing (#3498): the rules the tracks were laid with
    /// and the glossed copy drawn; the draft itself is never glossed.
    pub gloss: RouteGlossState,
    /// Cached spatial index for the current `(revision, draft)`.
    pub world_cache: Option<CachedRouteIndex>,
    /// Per-click snapshots for Backspace mid-route leg undo.
    pub undo_stack: Vec<RouteStepSnapshot>,
}

impl RouterState {
    /// Record a mutation to `self.draft` so caches keyed by `draft_gen`
    /// invalidate cleanly.
    pub(super) fn bump_draft(&mut self) {
        self.draft_gen = self.draft_gen.wrapping_add(1);
    }

    /// Append `leg` to `self.draft` and advance `draft_gen`.
    pub(super) fn add_leg(&mut self, leg: RoutedLeg) {
        self.draft.add(leg);
        self.bump_draft();
    }
}

/// Snapshot of a routing session before one leg/via click, restored by
/// Backspace (`remove_last_vertex` / `undo_last_segment`).
/// Gloss cache is intentionally omitted since popping immediately calls
/// `refresh_route_gloss()`.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteStepSnapshot {
    pub points: Vec<Point>,
    pub route: Option<TrackStyle>,
    pub draft: RouteDraft,
    pub gloss_frozen: Option<signex_types::corner::CornerMode>,
    pub gloss_laid: std::collections::BTreeMap<Uuid, signex_types::corner::CornerMode>,
    pub joined: Vec<(Uuid, Uuid, u32)>,
    pub joined_lines: Vec<String>,
    pub bus: Option<BusRoute>,
}

/// The nets of a pair or bus route and the tracks they run in. The centre
/// line is the session's points; the draft holds every member's tracks.
#[derive(Debug, Clone, PartialEq)]
pub struct BusRoute {
    pub members: Vec<BusMember>,
    pub style: BusStyle,
    /// The vias that take members starting off the active layer to it.
    pub start_vias: Vec<Via>,
}

/// The leg on the pointer and what it was routed from: routed again only
/// when one of those changes, not on every repaint.
#[derive(Debug, Clone, PartialEq)]
pub struct RouterPreview {
    pub key: PreviewKey,
    pub leg: Option<RoutedLeg>,
    /// Why no leg was routed to the pointer, for the status bar; the
    /// straight legs it was aimed along are drawn in `aimed` instead of
    /// nothing.
    pub refused: Option<String>,
    pub aimed: Vec<Segment>,
    /// Offending copper/keepout obstacles colliding with `aimed` when refused.
    pub obstacles: Vec<pcb_geom::Shape>,
    /// The via at the leg's end that reaches a pad off its layer.
    pub end_via: Option<Via>,
}

/// What the leg on the pointer depends on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewKey {
    pub anchor: Point,
    pub cursor: Point,
    /// Points placed so far: a new leg changes the draft.
    pub placed: usize,
    pub revision: u64,
    pub corner: CornerRule,
    pub mode: RouteMode,
    pub layer: CopperLayer,
    pub pending_via: Option<PendingVia>,
}

/// How ending a route went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RouteEnd {
    /// It landed, or there was nothing to land.
    Landed,
    /// It no longer fits the board and is kept for another try.
    Kept,
    /// It no longer fits the board and was dropped, said in Messages.
    Discarded,
}

impl Signex {
    /// An Interactive Routing click at `at` (already on the grid or an
    /// object point).
    pub(super) fn router_clicked(&mut self, at: Point) {
        let Some(layer) = self.tool_copper_layer(BoardPlaceTool::InteractiveRouting) else {
            return;
        };
        let Some(anchor) = self
            .own_board_tool()
            .map(|session| session.points.last().copied())
        else {
            return;
        };
        let Some(anchor) = anchor else {
            self.start_route(at, layer);
            return;
        };
        if let Some(pending) = self.own_board_tool().and_then(|s| s.pending_via) {
            self.router_place_pending_via(at, pending);
            return;
        }
        if self.clicks_run_end(at, anchor) {
            // A second click on the route's end finishes it.
            self.end_route_shape();
            return;
        }
        if let Err(why) = self.recheck_route() {
            if let Some(router) = self.own_router_mut() {
                router.refused = true;
            }
            let line = t!(self.ui_state.i18n, ids::PCB_ROUTE_STALE, "why" => why);
            self.note_board_tool(line.into_string());
            return;
        }
        self.ensure_router_world_cache();
        let Some((board, session)) = self.active_pcb().zip(self.own_board_tool()) else {
            return;
        };
        let Some(router) = session.router.as_ref() else {
            return;
        };
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let classes = self.board_net_classes(&session.path);
        let from = session.route.map_or(layer, |route| route.layer);
        let (style, via) = next_leg_style(board, session, defaults, anchor, at, layer, classes);
        // The routing page's Via Style and sizes (#3497).
        let via = via.map(|via| self.page_via(board, via, (from, layer)));
        let i18n = &self.ui_state.i18n;
        let end = match leg_end(
            i18n,
            board,
            defaults,
            &router.rules,
            at,
            via.as_ref(),
            style,
        ) {
            Ok(end) => end,
            Err(line) => {
                self.note_board_tool(line);
                return;
            }
        };
        let style = end.style;
        let leg = LegRequest {
            from: anchor,
            to: at,
            style,
            via: via.map(|via| rule_via(via, &router.rules)),
        };
        let interaction = &self.interaction_state;
        let corner = interaction.board_corner_rule();
        let modes = (corner, interaction.route_mode, SEARCH_BUDGET);
        let end_via = end.via;
        // A leg that stopped short of an obstacle (#3497) ends where it
        // stopped: no end via, no pad joined there.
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
        let reached = stopped.unwrap_or(at);
        // Automatically terminate routing (#3497): a leg that reaches a pad
        // of the route's net (or a pad it joins) ends the route; ending on
        // the pad it left (a click snapped to its edge) does not.
        let terminates = self.interaction_state.route_page.toggles.terminate_at_pad
            && stopped.is_none()
            && (joined.is_some() || reaches_pad_of(board, anchor, at, style.net));
        self.push_route_undo();
        if let Some(session) = self.own_board_tool_mut() {
            session.points.push(reached);
            session.route = Some(style);
            if let Some(router) = session.router.as_mut() {
                for leg in legs {
                    router.gloss.record(&leg, corner.mode);
                    router.add_leg(leg);
                }
                router.refused = false;
                router.joined.extend(joined.as_ref().map(|(join, _)| *join));
                router
                    .joined_lines
                    .extend(joined.as_ref().map(|(_, line)| line.clone()));
            }
            // The status bar says which pad took the route's net, or why the
            // leg stopped short of an obstacle.
            session.note = joined.map(|(_, line)| line).or(stopped_note);
        }
        self.refresh_route_gloss();
        if terminates {
            crate::diagnostics::log_info(
                t!(self.ui_state.i18n, ids::ROUTE_PAGE_TERMINATED).into_string(),
            );
            self.end_route_shape();
        }
    }

    /// The first click: read the board's rules and start the route at `at`.
    pub(super) fn start_route(&mut self, at: Point, layer: CopperLayer) {
        let Some((path, board)) = self.active_tab_path().zip(self.active_pcb()) else {
            return;
        };
        let Some(revision) = self
            .document_state
            .board_engine(&path)
            .map(|engine| engine.revision())
        else {
            return;
        };
        // A route starts only on copper of a net, a pad or a track (Caner,
        // 2026-12-11, #3848); a click anywhere else says why, in the status
        // bar until the next click.
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let start = start_on_copper(board, defaults, at, defaults.track_style(board, at, layer));
        if start.net == 0 {
            let line = self.route_start_refusal(board);
            self.note_board_tool(line);
            return;
        }
        let (rules, classes) = match self.board_design_rules(&path, board) {
            Ok(found) => found,
            Err(why) => {
                let line = t!(self.ui_state.i18n, ids::PCB_ROUTE_NO_RULES, "why" => why);
                self.note_board_tool(line.into_string());
                return;
            }
        };
        // The Properties form's width and net come first (#2393); a width
        // set there replaces the net class's, and the rules still bound it.
        let defaults = &self.interaction_state.pcb_tool_defaults;
        let mut style = start;
        let classes: &[NetClass] = if defaults.track_width_mm.is_some() {
            &[]
        } else {
            &classes
        };
        style.width_mm = rule_width(board, classes, &rules, &style);
        // The routing page's Width for this route, within the rules (#3497).
        if let Some(width) = self.interaction_state.route_page.overrides.width_mm {
            let asked = TrackStyle {
                width_mm: width,
                ..style
            };
            style.width_mm = rule_width(board, &[], &rules, &asked);
        }
        if let Some(session) = self.own_board_tool_mut() {
            session.points = vec![at];
            session.route = Some(style);
            session.router = Some(RouterState {
                draft: RouteDraft::default(),
                draft_gen: 0,
                rules,
                revision,
                refused: false,
                preview: None,
                bus: None,
                joined: Vec::new(),
                joined_lines: Vec::new(),
                gloss: RouteGlossState::default(),
                world_cache: None,
                undo_stack: Vec::new(),
            });
        }
    }

    /// Record the current routing state onto `router.undo_stack` before
    /// committing a new leg or via so Backspace can step back cleanly.
    pub(super) fn push_route_undo(&mut self) {
        let Some(session) = self.own_board_tool_mut() else {
            return;
        };
        let points = session.points.clone();
        let route = session.route;
        if let Some(router) = session.router.as_mut() {
            let snap = RouteStepSnapshot {
                points,
                route,
                draft: router.draft.clone(),
                gloss_frozen: router.gloss.frozen,
                gloss_laid: router.gloss.laid.clone(),
                joined: router.joined.clone(),
                joined_lines: router.joined_lines.clone(),
                bus: router.bus.clone(),
            };
            router.undo_stack.push(snap);
        }
    }

    /// Whether `window` (`None`: main) has a PCB placement/routing tool with at
    /// least one placed point or an armed floating via.
    pub(crate) fn has_board_drawing_in(&self, window: Option<iced::window::Id>) -> bool {
        let undocked = window.filter(|id| self.ui_state.main_window_id != Some(*id));
        let path = match undocked {
            Some(id) => self.undocked_pcb_path(id),
            None => self.active_tab_path(),
        };
        self.interaction_state
            .pcb_tool
            .as_ref()
            .is_some_and(|s| s.is_for(path.as_deref(), undocked) && !s.points.is_empty())
    }

    /// Backspace mid-route on a board: cancels an armed floating via, else pops
    /// the last committed leg/via/vertex while keeping the tool armed. Returns
    /// `true` when the board tool consumed the key.
    pub(crate) fn pop_board_route_leg(&mut self) -> bool {
        let Some((tool, has_points, pending_via, has_router)) = self.own_board_tool().map(|s| {
            (
                s.tool,
                !s.points.is_empty(),
                s.pending_via,
                s.router.is_some(),
            )
        }) else {
            return false;
        };
        if !has_points {
            return false;
        }
        // 1. If a floating via is armed, cancel it and restore the leg's layer.
        if let Some(pending) = pending_via {
            if let Some(session) = self.own_board_tool_mut() {
                session.pending_via = None;
                if let Some(router) = session.router.as_mut() {
                    router.preview = None;
                }
            }
            self.apply_pcb_view_event(
                self.interaction_state.acting_window,
                crate::app::PcbViewMsg::ActiveLayerPicked(
                    signex_types::pcb_layer::PcbLayer::Copper(pending.leg_layer),
                ),
            );
            self.refresh_pcb_highlight();
            return true;
        }
        // 2. Router-backed tools (InteractiveRouting, QuickRoute, DiffPair, MultiRoute).
        if has_router {
            let popped = self
                .own_board_tool_mut()
                .and_then(|s| s.router.as_mut())
                .and_then(|r| r.undo_stack.pop());
            if let Some(snap) = popped {
                let target_layer = snap
                    .bus
                    .as_ref()
                    .map(|b| b.style.layer)
                    .or_else(|| snap.route.map(|r| r.layer));
                if let Some(session) = self.own_board_tool_mut() {
                    session.points = snap.points;
                    session.route = snap.route;
                    session.note = None;
                    if let Some(router) = session.router.as_mut() {
                        router.draft = snap.draft;
                        router.bump_draft();
                        router.gloss = RouteGlossState {
                            frozen: snap.gloss_frozen,
                            laid: snap.gloss_laid,
                            cache: None,
                            skip: None,
                        };
                        router.joined = snap.joined;
                        router.joined_lines = snap.joined_lines;
                        router.bus = snap.bus;
                        router.preview = None;
                        router.refused = false;
                        router.world_cache = None;
                    }
                }
                if let Some(layer) = target_layer {
                    self.apply_pcb_view_event(
                        self.interaction_state.acting_window,
                        crate::app::PcbViewMsg::ActiveLayerPicked(
                            signex_types::pcb_layer::PcbLayer::Copper(layer),
                        ),
                    );
                }
                self.refresh_route_gloss();
                self.sync_route_ratsnest();
                self.refresh_pcb_highlight();
                return true;
            }
            // Only the start point is placed: drop the route, keep the tool armed.
            self.drop_board_shape();
            return true;
        }
        // 3. Track tool commits one board undo step per click.
        if tool == BoardPlaceTool::Track {
            let multi_path = self
                .own_board_tool()
                .filter(|s| s.points.len() > 1)
                .map(|s| s.path.clone());
            if let Some(_path) = multi_path {
                if let Some(session) = self.own_board_tool_mut() {
                    session.points.pop();
                    session.note = None;
                }
                let _ = self.update(crate::app::Message::Edit(crate::app::EditMsg::Undo));
                self.sync_route_ratsnest();
                self.refresh_pcb_highlight();
                return true;
            }
            self.drop_board_shape();
            return true;
        }
        // 4. Multi-point polygon/area/line tools: pop the last placed corner.
        if let Some(session) = self.own_board_tool_mut() {
            session.points.pop();
            session.note = None;
            self.refresh_pcb_highlight();
            return true;
        }
        false
    }

    /// Why a click off copper of a net started no route: on a board with no
    /// such copper at all, that there is none yet and Track draws free
    /// copper; else to click on some.
    fn route_start_refusal(&self, board: &PcbBoard) -> String {
        let i18n = &self.ui_state.i18n;
        let tool = self
            .own_board_tool()
            .map_or(BoardPlaceTool::InteractiveRouting, |s| s.tool);
        let why = if signex_engine::pcb::route::has_netted_copper(board) {
            t!(i18n, ids::PCB_ROUTE_NO_NET).into_string()
        } else {
            let track = t!(i18n, BoardPlaceTool::Track.name()).into_string();
            t!(i18n, ids::PCB_ROUTE_NO_NET_COPPER, "track" => track).into_string()
        };
        let name = t!(i18n, tool.name()).into_string();
        t!(i18n, ids::PCB_ROUTE_REFUSED, "tool" => name, "why" => why).into_string()
    }

    /// End the route on the board in view (its end clicked, Esc or a
    /// right-click): the tool stays armed for a new route, unless the route
    /// no longer fits and is kept for another try.
    pub(super) fn end_route_shape(&mut self) {
        if self.finish_board_route(false) != RouteEnd::Kept {
            self.drop_board_shape();
        }
    }

    /// Land the route being drawn, on whichever board it is drawn, as one
    /// undo step. Nothing when no route is drawn or it has no leg yet. When
    /// the board changed under it and it no longer fits, nothing lands: the
    /// route is kept for one more try, or dropped when `last_chance` (the
    /// tool is ending) or a try was refused already; Messages says which.
    pub(super) fn finish_board_route(&mut self, last_chance: bool) -> RouteEnd {
        let Some(router) = self.drawn_router() else {
            return RouteEnd::Landed;
        };
        if router.draft.is_empty() {
            return RouteEnd::Landed;
        }
        let refused_before = router.refused;
        let why = match self.land_route() {
            Ok(()) => {
                if let Some(router) = self.drawn_router_mut() {
                    router.draft = RouteDraft::default();
                    router.bump_draft();
                    router.gloss = RouteGlossState::default();
                    router.joined.clear();
                    // A pad that took the route's net is said in Messages
                    // too: the net is now the pad's, not the status bar's.
                    for line in std::mem::take(&mut router.joined_lines) {
                        crate::diagnostics::log_info(line);
                    }
                }
                return RouteEnd::Landed;
            }
            Err(why) => why,
        };
        let i18n = &self.ui_state.i18n;
        if last_chance || refused_before {
            let line = t!(i18n, ids::PCB_ROUTE_DISCARDED, "why" => why);
            crate::diagnostics::log_warning(line.into_string());
            if let Some(router) = self.drawn_router_mut() {
                router.draft = RouteDraft::default();
                router.bump_draft();
                router.gloss = RouteGlossState::default();
                router.joined.clear();
                router.joined_lines.clear();
            }
            return RouteEnd::Discarded;
        }
        let line = t!(i18n, ids::PCB_ROUTE_NOT_PLACED, "why" => why);
        crate::diagnostics::log_warning(line.into_string());
        if let Some(router) = self.drawn_router_mut() {
            router.refused = true;
        }
        RouteEnd::Kept
    }

    /// Run the draft on its board as one step checked against the revision
    /// it fits; why not, when it does not.
    fn land_route(&mut self) -> Result<(), String> {
        // Decision 5: a gloss drawn on a board that has moved since is not
        // landed; read before the recheck moves the route's revision.
        let stale = self.gloss_is_stale();
        let say_dropped = stale && self.stale_gloss_dropped();
        self.recheck_route()?;
        let glossed = if stale { None } else { self.landing_gloss() };
        let Some(session) = self.interaction_state.pcb_tool.as_ref() else {
            return Ok(());
        };
        let Some(router) = session.router.as_ref() else {
            return Ok(());
        };
        let path = session.path.clone();
        let landing = glossed.as_ref().unwrap_or(&router.draft);
        // The old run the route duplicates goes in the same step (#3498),
        // under the switches as they are now, judged on the glossed route.
        let nets: Vec<u32> = match &router.bus {
            Some(bus) => bus.members.iter().map(|m| m.net).collect(),
            None => landing.tracks.iter().take(1).map(|t| t.net).collect(),
        };
        let loops = self.landing_loop_removal(session.tool);
        let (mut commands, removed) = match self.document_state.pcb_board(&path) {
            Some(board) => route_commands(board, landing, &nets, loops),
            None => (landing.commands(), Vec::new()),
        };
        if !router.joined.is_empty() {
            // The pads of no net it ends on join its net in the same step.
            let board = self.document_state.pcb_board(&path);
            let Some(join) = board.and_then(|board| join_pads(board, &router.joined)) else {
                return Err(t!(self.ui_state.i18n, ids::PCB_ROUTE_JOIN_GONE).into_string());
            };
            commands.push(join);
        }
        let pushed_count = landing.shoved.len();
        let mut pushed_nets: Vec<u32> = Vec::new();
        for seg in &landing.shoved {
            if seg.net != 0 && !pushed_nets.contains(&seg.net) {
                pushed_nets.push(seg.net);
            }
        }
        let pushed_net_count = pushed_nets.len();
        let expected_revision = router.revision;
        let label = t!(self.ui_state.i18n, session.tool.name()).into_string();
        let step = CheckedStep {
            label: &label,
            expected_revision,
        };
        let mut landed_joined_lines = Vec::new();
        self.execute_board_commands_then(&path, commands, Some(step), |app| {
            // Clear the route state before `after_board_change` paints the
            // board so the canvas rebuilds once in its settled state (no net
            // focus, no mid-route ratsnest split) instead of painting twice.
            if let Some(session) = app.interaction_state.pcb_tool.as_mut() {
                if let Some(router) = session.router.as_mut() {
                    landed_joined_lines = std::mem::take(&mut router.joined_lines);
                }
                session.points.clear();
                session.route = None;
                session.router = None;
                session.pending_via = None;
            }
            app.interaction_state.route_page.end_route();
            app.interaction_state.pcb_ratsnest.clear_route();
        })
        .map_err(|error| error.to_string())?;
        for line in landed_joined_lines {
            crate::diagnostics::log_info(line);
        }
        if say_dropped {
            self.say_gloss_dropped(&path);
        }
        if pushed_count > 0 {
            let board_name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            crate::diagnostics::log_info(format!(
                "{board_name}: pushed {pushed_count} track segment(s) on {pushed_net_count} net(s)"
            ));
        }
        self.say_loops_removed(&path, removed.len());
        if self.active_tab_path().as_deref() != Some(path.as_path()) {
            self.refresh_pcb_highlight();
        }
        Ok(())
    }

    /// Check the draft against its board when the board moved past the
    /// revision it was last checked on (an undo, an edit from another
    /// window or panel); a draft that still fits is then held against the
    /// new revision. Why it does not fit, when it does not.
    pub(super) fn recheck_route(&mut self) -> Result<(), String> {
        let Some(session) = self.interaction_state.pcb_tool.as_ref() else {
            return Ok(());
        };
        let Some(router) = session.router.as_ref() else {
            return Ok(());
        };
        let Some(engine) = self.document_state.board_engine(&session.path) else {
            let gone = crate::app::BoardEditError::NotLoaded(session.path.clone());
            return Err(gone.to_string());
        };
        let live = engine.revision();
        if live == router.revision {
            return Ok(());
        }
        let rules = &router.rules;
        let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
        draft_fits(
            engine.board(),
            &router.draft,
            &clearance,
            rules.widest_clearance(),
        )
        .map_err(|refusal| refusal.to_string())?;
        if let Some(router) = self.drawn_router_mut() {
            router.revision = live;
        }
        Ok(())
    }

    /// The route drawn with the tool armed, on whichever board.
    fn drawn_router(&self) -> Option<&RouterState> {
        self.interaction_state.pcb_tool.as_ref()?.router.as_ref()
    }

    fn drawn_router_mut(&mut self) -> Option<&mut RouterState> {
        self.interaction_state.pcb_tool.as_mut()?.router.as_mut()
    }

    pub(super) fn own_router_mut(&mut self) -> Option<&mut RouterState> {
        self.own_board_tool_mut()?.router.as_mut()
    }

    /// `cycle_route_mode` (Shift+W): the next conflict mode, in the routing
    /// page's order (#3497). The Messages panel says which; a route being
    /// drawn redraws its next leg.
    pub(crate) fn step_route_mode(&mut self) {
        self.set_route_mode(self.interaction_state.route_mode.next());
    }

    /// Route in `mode` from now on: `cycle_route_mode`, `route_options`
    /// (#2719) and the routing page (#3497) all set it here.
    pub(crate) fn set_route_mode(&mut self, mode: RouteMode) {
        self.interaction_state.route_mode = mode;
        let id = match mode {
            RouteMode::IgnoreObstacles => ids::ROUTE_PAGE_MODE_IGNORE_LINE,
            RouteMode::Walkaround => ids::PCB_ROUTE_MODE_WALKAROUND,
            RouteMode::Shove => ids::PCB_ROUTE_MODE_SHOVE,
            RouteMode::StopAtObstacle => ids::ROUTE_PAGE_MODE_STOP_LINE,
        };
        crate::diagnostics::log_info(t!(self.ui_state.i18n, id).into_string());
        if self.is_routing_board_track() {
            self.refresh_pcb_highlight();
        }
    }

    /// Route the leg on the pointer again when what it depends on changed
    /// (the pointer's grid point, a leg, the board, the corner rule, the
    /// mode or the layer), with the preview's smaller search budget.
    pub(crate) fn update_router_preview(&mut self) {
        let Some(key) = self.router_preview_key() else {
            return;
        };
        let held = self
            .own_board_tool()
            .and_then(|session| session.router.as_ref())
            .and_then(|router| router.preview.as_ref())
            .is_some_and(|preview| preview.key == key);
        if held {
            return;
        }
        self.ensure_router_world_cache();
        let preview = self.preview_leg(key);
        if let Some(router) = self.own_router_mut() {
            router.preview = Some(preview);
        }
    }

    /// Populate `router.world_cache` for the live board revision and current
    /// draft when absent or stale, so preview moves and clicks reuse the same
    /// `RouteIndex` without cloning `PcbBoard` or rebuilding the R-tree.
    pub(super) fn ensure_router_world_cache(&mut self) {
        let built = (|| {
            let session = self.own_board_tool()?;
            let router = session.router.as_ref()?;
            let engine = self.document_state.board_engine(&session.path)?;
            let revision = engine.revision();
            let valid = router
                .world_cache
                .as_ref()
                .is_some_and(|c| c.revision == revision && c.draft_gen == router.draft_gen);
            if valid {
                return None;
            }
            let index = route_index_for(engine.board(), &router.draft);
            Some(CachedRouteIndex {
                revision,
                draft_gen: router.draft_gen,
                index,
            })
        })();
        if let (Some(cache), Some(router)) = (built, self.own_router_mut()) {
            router.world_cache = Some(cache);
        }
    }

    /// The key of the leg on the pointer; `None` for the other routing
    /// tools, which draw theirs straight (`side_by_side.rs`, `quick.rs`).
    fn router_preview_key(&self) -> Option<PreviewKey> {
        let session = self
            .own_board_tool()
            .filter(|s| s.router.is_some() && s.tool == BoardPlaceTool::InteractiveRouting)?;
        let anchor = *session.points.last()?;
        let cursor = session.cursor?;
        let revision = self.document_state.board_engine(&session.path)?.revision();
        let interaction = &self.interaction_state;
        Some(PreviewKey {
            anchor,
            cursor,
            placed: session.points.len(),
            revision,
            corner: interaction.board_corner_rule(),
            mode: interaction.route_mode,
            layer: self.active_copper_layer()?,
            pending_via: session.pending_via,
        })
    }

    /// The leg on the pointer; when there is none, why, and the straight
    /// legs it was aimed along, so the preview never just vanishes.
    fn preview_leg(&self, key: PreviewKey) -> RouterPreview {
        if let Some(pending) = key.pending_via {
            return self.router_preview_pending_via(key, pending);
        }
        let mut out = RouterPreview {
            key,
            leg: None,
            refused: None,
            aimed: Vec::new(),
            obstacles: Vec::new(),
            end_via: None,
        };
        if key.cursor == key.anchor {
            return out;
        }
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
        let classes = self.board_net_classes(&session.path);
        let from = session.route.map_or(key.layer, |route| route.layer);
        let (style, via) = next_leg_style(
            board, session, defaults, key.anchor, key.cursor, key.layer, classes,
        );
        let via = via.map(|via| self.page_via(board, via, (from, key.layer)));
        let i18n = &self.ui_state.i18n;
        let why = match leg_end(
            i18n,
            board,
            defaults,
            &router.rules,
            key.cursor,
            via.as_ref(),
            style,
        ) {
            Err(line) => line,
            Ok(end) => {
                let leg = LegRequest {
                    from: key.anchor,
                    to: key.cursor,
                    style: end.style,
                    via: via.map(|via| rule_via(via, &router.rules)),
                };
                let modes = (key.corner, key.mode, PREVIEW_BUDGET);
                match route_on_revision(board, router, key.revision, leg, modes, Uuid::nil) {
                    Ok(leg) => {
                        // A leg stopped short (#3497) reaches no pad.
                        out.end_via = end.via.filter(|_| leg.stopped_at.is_none());
                        out.leg = Some(leg);
                        return out;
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
        out.obstacles = blocked_obstacles(board, router, key.revision, &out.aimed);
        out.refused = Some(why);
        out
    }

    /// The route so far and the leg the next click adds (routed by
    /// [`Self::update_router_preview`]), drawn into `preview`.
    pub(super) fn router_preview(&self, session: &BoardToolSession, preview: &mut PcbBoard) {
        let Some(router) = session.router.as_ref() else {
            return;
        };
        match session.tool {
            BoardPlaceTool::QuickRoute => return self.quick_route_preview(session, preview),
            BoardPlaceTool::DiffPairRouting | BoardPlaceTool::MultiRoute => {
                return self.bus_route_preview(session, preview);
            }
            _ => {}
        }
        // The glossed copy of the last click, when it cut; the draft else.
        draw_into(router.gloss.drawn().unwrap_or(&router.draft), preview);
        let key = self.router_preview_key();
        let Some(held) = router.preview.as_ref() else {
            return;
        };
        if Some(held.key) != key {
            return;
        }
        // A leg with no way is drawn by the highlight layer, in the DRC
        // error colour (`router_blocked_shapes`).
        if let Some(leg) = held.leg.clone() {
            let mut next = RouteDraft::default();
            next.add(leg);
            draw_into(&next, preview);
        }
        if held.refused.is_none() {
            preview.vias.extend(held.end_via.iter().cloned());
        }
    }

    /// The held preview of the leg on the pointer, while it is current.
    fn current_router_preview(&self) -> Option<&RouterPreview> {
        let key = self.router_preview_key()?;
        let router = self.own_board_tool()?.router.as_ref()?;
        router.preview.as_ref().filter(|held| held.key == key)
    }

    /// Why the leg on the pointer has no way, while it has none: the status
    /// bar says it.
    pub(super) fn router_preview_refusal(&self) -> Option<&str> {
        self.current_router_preview()?.refused.as_deref()
    }

    /// The leg on the pointer that has no way, as it was aimed: drawn in the
    /// DRC error colour.
    pub(crate) fn router_blocked_shapes(&self) -> Vec<pcb_geom::Shape> {
        let Some(held) = self.current_router_preview() else {
            return Vec::new();
        };
        held.aimed
            .iter()
            .filter_map(|track| pcb_geom::track_shape(track).ok())
            .collect()
    }

    /// Offending copper/keepout obstacles colliding with the blocked route leg.
    pub(crate) fn router_obstacle_shapes(&self) -> Vec<pcb_geom::Shape> {
        self.current_router_preview()
            .map(|held| held.obstacles.clone())
            .unwrap_or_default()
    }

    /// Pushed/shoved victim tracks (committed draft + active lookahead leg),
    /// rendered distinctly from the active route's own copper.
    pub(crate) fn router_shoved_shapes(&self) -> Vec<pcb_geom::Shape> {
        let Some(session) = self.own_board_tool() else {
            return Vec::new();
        };
        let Some(router) = session.router.as_ref() else {
            return Vec::new();
        };
        let drawn = router.gloss.drawn().unwrap_or(&router.draft);
        let mut out: Vec<pcb_geom::Shape> = drawn
            .shoved
            .iter()
            .filter_map(|t| pcb_geom::track_shape(t).ok())
            .collect();
        if let Some(held) = self.current_router_preview()
            && let Some(leg) = &held.leg
        {
            out.extend(
                leg.shoved
                    .iter()
                    .filter_map(|t| pcb_geom::track_shape(t).ok()),
            );
        }
        out
    }

    /// Where the current preview leg stopped short of an obstacle, if any.
    pub(crate) fn router_stopped_point(&self) -> Option<Point> {
        self.current_router_preview()?.leg.as_ref()?.stopped_at
    }

    /// The pointer-tracking look-ahead preview leg shapes (styled distinctly
    /// from committed draft segments).
    pub(crate) fn router_lookahead_shapes(&self) -> Vec<pcb_geom::Shape> {
        let Some(session) = self.own_board_tool() else {
            return Vec::new();
        };
        if let Some(held) = self.current_router_preview()
            && let Some(leg) = &held.leg
        {
            return leg
                .tracks
                .iter()
                .filter_map(|t| pcb_geom::track_shape(t).ok())
                .collect();
        }
        if session.tool == BoardPlaceTool::Track
            && let (Some(&anchor), Some(cursor), Some(style)) =
                (session.points.last(), session.cursor, session.route)
            && anchor != cursor
        {
            let corner = self.interaction_state.board_corner_rule();
            return draw::track_run(anchor, cursor, corner, style, Uuid::nil)
                .iter()
                .filter_map(|t| pcb_geom::track_shape(t).ok())
                .collect();
        }
        Vec::new()
    }
}

/// Find the copper/keepout shapes colliding with `aimed` segments when a
/// preview leg is blocked, so the highlight layer can light up the exact
/// offending obstacles.
pub(super) fn blocked_obstacles(
    board: &PcbBoard,
    router: &RouterState,
    revision: u64,
    aimed: &[Segment],
) -> Vec<pcb_geom::Shape> {
    if aimed.is_empty() {
        return Vec::new();
    }
    let rules = &router.rules;
    let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
    let index = match router
        .world_cache
        .as_ref()
        .filter(|c| c.revision == revision && c.draft_gen == router.draft_gen)
    {
        Some(cached) => Arc::clone(&cached.index),
        None => route_index_for(board, &router.draft),
    };
    let world =
        pcb_geom::route::RouteWorld::from_index(index, &clearance, rules.widest_clearance());
    let mut out = Vec::new();
    for seg in aimed {
        let Some(layer) =
            signex_types::format::parse_pcb_layer(&seg.layer).and_then(|l| l.copper())
        else {
            continue;
        };
        let Ok(pcb_geom::Shape::Capsule { a, b, radius }) = pcb_geom::track_shape(seg) else {
            continue;
        };
        let new = pcb_geom::route::NewCopper::track(
            a,
            b,
            radius,
            seg.net,
            1u32 << pcb_geom::layer_bit(layer),
        );
        for conflict in world.conflict_shapes(&new) {
            if !out.contains(&conflict) {
                out.push(conflict);
                if out.len() >= 16 {
                    return out;
                }
            }
        }
    }
    out
}

/// Route `leg` with the route's rules, in the corner rule and mode given,
/// expanding at most `budget` lattice points.
pub(super) fn route_on(
    board: &PcbBoard,
    router: &RouterState,
    leg: LegRequest,
    modes: (CornerRule, RouteMode, usize),
    ids: impl FnMut() -> Uuid,
) -> Result<RoutedLeg, RouteRefusal> {
    route_on_revision(board, router, router.revision, leg, modes, ids)
}

pub(super) fn route_on_revision(
    board: &PcbBoard,
    router: &RouterState,
    revision: u64,
    leg: LegRequest,
    (corner, mode, budget): (CornerRule, RouteMode, usize),
    ids: impl FnMut() -> Uuid,
) -> Result<RoutedLeg, RouteRefusal> {
    let rules = &router.rules;
    let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
    let route = RouteRules {
        clearance: &clearance,
        reach: rules.widest_clearance(),
        corner,
        mode,
        grid_mm: search_grid_mm(board),
        budget,
    };
    if let Some(cached) = router
        .world_cache
        .as_ref()
        .filter(|c| c.revision == revision && c.draft_gen == router.draft_gen)
    {
        return route_leg_with_index(board, &router.draft, &cached.index, leg, &route, ids);
    }
    route_leg(board, &router.draft, leg, &route, ids)
}

/// The step a route's walkaround searches on: the board's grid, but never
/// coarser than the default, so a coarse view grid cannot close a gap the
/// route fits through. The route's ends stay where snap put them.
pub(super) fn search_grid_mm(board: &PcbBoard) -> f64 {
    grid_step_mm(board).min(PCB_GRID_MM)
}

/// The rules a pair or bus leg is routed by on `board`: `rules`'s
/// clearances, the corner rule given, walking around other nets.
pub(super) fn walk_rules<'a>(
    board: &PcbBoard,
    clearance: &'a pcb_geom::route::ClearanceRule<'a>,
    rules: &DrcRules,
    corner: CornerRule,
) -> RouteRules<'a> {
    RouteRules {
        clearance,
        reach: rules.widest_clearance(),
        corner,
        mode: RouteMode::Walkaround,
        grid_mm: search_grid_mm(board),
        budget: SEARCH_BUDGET,
    }
}

/// A draft's own tracks and vias, drawn into `preview`. Shoved tracks are
/// painted separately via `router_shoved_shapes` so push victims stay
/// visually distinct from the active route.
fn draw_into(draft: &RouteDraft, preview: &mut PcbBoard) {
    preview.segments.extend(draft.tracks.iter().cloned());
    preview.vias.extend(draft.vias.iter().cloned());
}

/// The width a route of `style`'s net takes: its net class's track width,
/// else the board's, held within the written rules' minimum and maximum on
/// its layer.
pub(super) fn rule_width(
    board: &PcbBoard,
    classes: &[NetClass],
    rules: &DrcRules,
    style: &TrackStyle,
) -> f64 {
    let class_width = board
        .nets
        .iter()
        .find(|net| net.number == style.net)
        .and_then(|net| first_matching_class(classes, &net.name))
        .map(|class| class.trace_width)
        .filter(|width| width.is_finite() && *width > 0.0);
    let layers = 1 << pcb_geom::layer_bit(style.layer);
    let (min, max) = rules.track_width_limits(style.net, layers);
    let mut width = class_width.unwrap_or(style.width_mm);
    if let Some(max) = max {
        width = width.min(pcb_geom::nm_to_mm(max));
    }
    if let Some(min) = min {
        width = width.max(pcb_geom::nm_to_mm(min));
    }
    width
}

/// `via` grown to the smallest copper diameter and drill the written rules
/// allow for its net, its copper never narrower than its drill.
pub(crate) fn rule_via(mut via: Via, rules: &DrcRules) -> Via {
    let (diameter, drill) = rules.via_size_limits(via.net, pcb_geom::via_layers(&via));
    if let Some(min) = diameter {
        via.diameter = via.diameter.max(pcb_geom::nm_to_mm(min));
    }
    if let Some(min) = drill {
        via.drill = via.drill.max(pcb_geom::nm_to_mm(min));
    }
    via.diameter = via.diameter.max(via.drill);
    via
}

/// The Messages line for a leg that was not routed.
pub(super) fn refusal_line(refusal: RouteRefusal) -> MessageId {
    match refusal {
        RouteRefusal::Blocked => ids::PCB_ROUTE_BLOCKED,
        RouteRefusal::ViaBlocked => ids::PCB_ROUTE_VIA_BLOCKED,
        RouteRefusal::Unrepresentable => ids::PCB_ROUTE_UNREPRESENTABLE,
        RouteRefusal::BoardChanged => ids::PCB_ROUTE_BOARD_CHANGED,
        RouteRefusal::TooSharp => ids::PCB_ROUTE_TOO_SHARP,
    }
}
