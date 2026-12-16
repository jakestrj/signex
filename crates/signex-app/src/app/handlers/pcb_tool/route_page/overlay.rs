//! What the routing page's display switches draw over the board (#3497):
//! the clearance boundary round the route (Display clearance boundaries,
//! Shift+K; only round the leg on the pointer with Reduce clearance display
//! area) and the length gauge beside the pointer (Show length gauge,
//! Shift+L): the net's length with the route, and the leg on the pointer.

use pcb_geom::Shape;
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
    /// draws a route on the board in view.
    fn drawn_route(&self) -> Option<Drawn> {
        let session = self.own_board_tool().filter(|s| s.is_routing())?;
        let board = self.document_state.pcb_board(&session.path)?;
        match session.tool {
            BoardPlaceTool::InteractiveRouting => {
                let router = session.router.as_ref()?;
                let leg = router
                    .preview
                    .as_ref()
                    .and_then(|p| p.leg.as_ref())
                    .map(|leg| leg.tracks.clone())
                    .unwrap_or_default();
                Some(Drawn {
                    route: router.draft.tracks.clone(),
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
                    route: router.draft.tracks.clone(),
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

    /// The clearance boundary: each track of the route (or only the leg on
    /// the pointer) grown by the clearance its net keeps from every other
    /// net. Empty while the switch is off or no route is drawn.
    pub(crate) fn router_clearance_shapes(&self) -> Vec<Shape> {
        let toggles = self.interaction_state.route_page.toggles;
        if !toggles.clearance_boundaries {
            return Vec::new();
        }
        let Some(drawn) = self.drawn_route() else {
            return Vec::new();
        };
        let Some(session) = self.own_board_tool() else {
            return Vec::new();
        };
        let board = self.document_state.pcb_board(&session.path);
        let fallback_rules = board
            .and_then(|b| self.board_design_rules(&session.path, b).ok())
            .map(|(r, _)| r);
        let rules = session
            .router
            .as_ref()
            .map(|r| &r.rules)
            .or(fallback_rules.as_ref());
        let Some(rules) = rules else {
            return Vec::new();
        };
        let tracks = if toggles.reduce_clearance_area {
            drawn.leg
        } else {
            drawn.route.into_iter().chain(drawn.leg).collect()
        };
        tracks
            .into_iter()
            .filter_map(|track| {
                let clearance = rules.net_pair_clearance(track.net, 0);
                match pcb_geom::track_shape(&track).ok()? {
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

    /// The length gauge: where it sits (the pointer) and what it says (the
    /// net's routed length with the route and the leg, then the leg's).
    /// `None` while the switch is off or no route is drawn.
    pub(crate) fn router_length_gauge(&self) -> Option<(Point, String)> {
        if !self.interaction_state.route_page.toggles.length_gauge {
            return None;
        }
        let drawn = self.drawn_route()?;
        let session = self.own_board_tool()?;
        let at = session.cursor?;
        let board = self.document_state.pcb_board(&session.path)?;
        if let Some(bus) = session.router.as_ref().and_then(|r| r.bus.as_ref()) {
            let net0 = bus.members.first()?.net;
            let on_board = pcb_geom::net_matched_length_mm(board, net0).unwrap_or(0.0);
            let route = pcb_geom::tracks_length_mm(drawn.route.iter().filter(|t| t.net == net0))
                .unwrap_or(0.0);
            let leg = pcb_geom::tracks_length_mm(drawn.leg.iter().filter(|t| t.net == net0))
                .unwrap_or(0.0);
            let total0 = on_board + route + leg;
            let line = if bus.members.len() == 2 {
                let net1 = bus.members[1].net;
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
        let on_board = pcb_geom::net_matched_length_mm(board, net).unwrap_or(0.0);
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
