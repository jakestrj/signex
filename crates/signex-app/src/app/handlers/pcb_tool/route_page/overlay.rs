//! What the routing page's display switches draw over the board (#3497):
//! the clearance boundary round the route (Display clearance boundaries,
//! Shift+K; only round the leg on the pointer with Reduce clearance display
//! area) and the length gauge beside the pointer (Show length gauge,
//! Shift+L): the net's length with the route, and the leg on the pointer.

use std::sync::Arc;

use pcb_geom::Shape;
use signex_drc::DrcRules;
use signex_engine::pcb::draw;
use signex_engine::pcb::route::bus_tracks;
use signex_i18n::{ids, t};
use signex_types::pcb::{Point, Segment};
use uuid::Uuid;

use crate::app::Signex;
use crate::app::pcb_tools::BoardPlaceTool;

/// The routed tracks a boundary or the gauge is drawn for.
struct Drawn {
    route: Vec<Segment>,
    leg: Vec<Segment>,
}

impl Signex {
    /// The route's tracks and the leg on the pointer, while any routing tool
    /// draws a route on the board in view. Reads the glossed copy when one was
    /// drawn so clearance envelopes and length gauges match landing copper.
    fn drawn_route(&self) -> Option<Drawn> {
        let session = self.own_board_tool().filter(|s| s.is_routing())?;
        let board = self.document_state.pcb_board(&session.path)?;
        match session.tool {
            BoardPlaceTool::InteractiveRouting => {
                let router = session.router.as_ref()?;
                let route_draft = router.gloss.drawn().unwrap_or(&router.draft);
                let leg = router
                    .preview
                    .as_ref()
                    .and_then(|p| p.leg.as_ref())
                    .map(|leg| leg.tracks.clone())
                    .unwrap_or_default();
                Some(Drawn {
                    route: route_draft.tracks.clone(),
                    leg,
                })
            }
            BoardPlaceTool::DiffPairRouting | BoardPlaceTool::MultiRoute => {
                let router = session.router.as_ref()?;
                let bus = router.bus.as_ref()?;
                let mut centre = session.points.clone();
                if let Some(cursor) = session.cursor.filter(|c| centre.last() != Some(c)) {
                    centre.push(cursor);
                }
                let leg = bus_tracks(board, &bus.members, &centre, &bus.style, Uuid::nil)
                    .unwrap_or_default();
                Some(Drawn {
                    route: router.draft.tracks.clone(),
                    leg,
                })
            }
            BoardPlaceTool::QuickRoute => {
                let router = session.router.as_ref()?;
                let route_draft = router.gloss.drawn().unwrap_or(&router.draft);
                let mut leg = Vec::new();
                if let (Some(anchor), Some(cursor), Some(layer)) = (
                    session.points.last().copied(),
                    session.cursor,
                    self.active_copper_layer(),
                ) && cursor != anchor
                {
                    let leg_layer = session.pending_via.map_or(layer, |p| p.leg_layer);
                    let style = session.route.unwrap_or_else(|| {
                        self.interaction_state
                            .pcb_tool_defaults
                            .track_style(board, anchor, leg_layer)
                    });
                    let corner = self.interaction_state.board_corner_rule();
                    leg = draw::track_run(anchor, cursor, corner, style, Uuid::nil);
                }
                Some(Drawn {
                    route: route_draft.tracks.clone(),
                    leg,
                })
            }
            BoardPlaceTool::Track => {
                let mut leg = Vec::new();
                if let (Some(anchor), Some(cursor), Some(layer)) = (
                    session.points.last().copied(),
                    session.cursor,
                    self.active_copper_layer(),
                ) && cursor != anchor
                {
                    let leg_layer = session.pending_via.map_or(layer, |p| p.leg_layer);
                    let style = session.route.unwrap_or_else(|| {
                        self.interaction_state
                            .pcb_tool_defaults
                            .track_style(board, anchor, leg_layer)
                    });
                    let corner = self.interaction_state.board_corner_rule();
                    leg = draw::track_run(anchor, cursor, corner, style, Uuid::nil);
                }
                Some(Drawn {
                    route: Vec::new(),
                    leg,
                })
            }
            _ => None,
        }
    }

    /// Populate `session.rules_cache` for tools without a `RouterState` (e.g.
    /// `Track`) so pointer moves reuse compiled rules across the same revision.
    pub(crate) fn ensure_tool_rules_cache(&mut self) {
        let built = (|| {
            let session = self.own_board_tool()?;
            if session.router.is_some()
                || !self.interaction_state.route_page.toggles.clearance_boundaries
                || !matches!(session.tool, BoardPlaceTool::Track)
            {
                return None;
            }
            let engine = self.document_state.board_engine(&session.path)?;
            let revision = engine.revision();
            let valid = session
                .rules_cache
                .as_ref()
                .is_some_and(|c| c.path == session.path && c.revision == revision);
            if valid {
                return None;
            }
            let (rules, _) = self
                .board_design_rules(&session.path, engine.board())
                .ok()?;
            Some(crate::app::handlers::pcb_tool::CachedRules {
                path: session.path.clone(),
                revision,
                rules: Arc::new(rules),
            })
        })();
        if let (Some(cache), Some(session)) = (built, self.own_board_tool_mut()) {
            session.rules_cache = Some(cache);
        }
    }

    /// Compute both clearance boundary shapes and length gauge in one pass so
    /// `drawn_route()` / `bus_tracks()` run once per highlight refresh instead
    /// of twice.
    pub(crate) fn router_clearance_and_gauge(&self) -> (Vec<Shape>, Option<(Point, String)>) {
        let toggles = self.interaction_state.route_page.toggles;
        if !toggles.clearance_boundaries && !toggles.length_gauge {
            return (Vec::new(), None);
        }
        let Some(drawn) = self.drawn_route() else {
            return (Vec::new(), None);
        };
        let clearance = if toggles.clearance_boundaries {
            self.clearance_shapes_for(&drawn, toggles.reduce_clearance_area)
        } else {
            Vec::new()
        };
        let gauge = if toggles.length_gauge {
            self.length_gauge_for(&drawn)
        } else {
            None
        };
        (clearance, gauge)
    }

    fn clearance_shapes_for(&self, drawn: &Drawn, reduce: bool) -> Vec<Shape> {
        let Some(session) = self.own_board_tool() else {
            return Vec::new();
        };
        let revision = self
            .document_state
            .pcb_revisions
            .get(&session.path)
            .copied()
            .unwrap_or(0);
        let cached_rules = session
            .rules_cache
            .as_ref()
            .filter(|c| c.path == session.path && c.revision == revision)
            .map(|c| c.rules.as_ref());
        let owned_fallback: Option<DrcRules>;
        let rules = if let Some(r) = session.router.as_ref().map(|r| &r.rules) {
            r
        } else if let Some(r) = cached_rules {
            r
        } else {
            owned_fallback = self
                .document_state
                .pcb_board(&session.path)
                .and_then(|b| self.board_design_rules(&session.path, b).ok())
                .map(|(r, _)| r);
            match owned_fallback.as_ref() {
                Some(r) => r,
                None => return Vec::new(),
            }
        };
        let tracks: Vec<&Segment> = if reduce {
            drawn.leg.iter().collect()
        } else {
            drawn.route.iter().chain(&drawn.leg).collect()
        };
        tracks
            .into_iter()
            .filter_map(|track| {
                let clearance = rules.net_pair_clearance(track.net, 0);
                match pcb_geom::track_shape(track).ok()? {
                    Shape::Capsule { a, b, radius } => Some(Shape::Capsule {
                        a,
                        b,
                        radius: radius + clearance,
                    }),
                    _ => None,
                }
            })
            .collect()
    }

    fn length_gauge_for(&self, drawn: &Drawn) -> Option<(Point, String)> {
        let session = self.own_board_tool()?;
        let at = session.cursor?;
        let board = self.document_state.pcb_board(&session.path)?;
        let revision = self
            .document_state
            .pcb_revisions
            .get(&session.path)
            .copied()
            .unwrap_or(0);
        let canvas = self
            .interaction_state
            .acting_window
            .or(self.ui_state.main_window_id)
            .map(|id| self.interaction_state.pcb_canvas_for_window(id))
            .unwrap_or(&self.interaction_state.pcb_canvas);
        if let Some(bus) = session.router.as_ref().and_then(|r| r.bus.as_ref()) {
            let net0 = bus.members.first()?.net;
            let on_board = canvas.cached_net_matched_length_mm(board, net0, revision);
            let route = pcb_geom::tracks_length_mm(drawn.route.iter().filter(|t| t.net == net0))
                .unwrap_or(0.0);
            let leg = pcb_geom::tracks_length_mm(drawn.leg.iter().filter(|t| t.net == net0))
                .unwrap_or(0.0);
            let total0 = on_board + route + leg;
            let line = if bus.members.len() == 2 {
                let net1 = bus.members[1].net;
                // Cache holds one net; compute second member directly so the
                // primary member cache stays warm across pointer moves.
                let on_board1 = pcb_geom::net_matched_length_mm(board, net1).unwrap_or(0.0);
                let route1 =
                    pcb_geom::tracks_length_mm(drawn.route.iter().filter(|t| t.net == net1))
                        .unwrap_or(0.0);
                let leg1 = pcb_geom::tracks_length_mm(drawn.leg.iter().filter(|t| t.net == net1))
                    .unwrap_or(0.0);
                let skew = (total0 - (on_board1 + route1 + leg1)).abs();
                format!("{total0:.2} mm (Δ {skew:.2} mm)")
            } else {
                t!(
                    self.ui_state.i18n,
                    ids::ROUTE_PAGE_GAUGE_LINE,
                    "total" => format!("{total0:.2}"),
                    "leg" => format!("{leg:.2}")
                )
                .into_string()
            };
            return Some((at, line));
        }
        let net = session.route?.net;
        let on_board = canvas.cached_net_matched_length_mm(board, net, revision);
        let route = pcb_geom::tracks_length_mm(drawn.route.iter()).unwrap_or(0.0);
        let leg = pcb_geom::tracks_length_mm(drawn.leg.iter()).unwrap_or(0.0);
        let line = t!(
            self.ui_state.i18n,
            ids::ROUTE_PAGE_GAUGE_LINE,
            "total" => format!("{:.2}", on_board + route + leg),
            "leg" => format!("{leg:.2}")
        );
        Some((at, line.into_string()))
    }
}
