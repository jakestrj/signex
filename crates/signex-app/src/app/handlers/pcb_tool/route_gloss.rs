//! Gloss while routing (#3498): the gloss of a route's own tracks and of
//! the tracks it pushed, Off, Weak or Strong each
//! (`signex_engine::pcb::route::gloss`). The draft a route is drawn and
//! extended with is never glossed (Decision 7): after each click a glossed
//! copy is made for drawing and cached with the board revision it was made
//! on; it is made again on a new click or an effort picked mid-route
//! (#3547; a pick keeps a stale revision), goes with the end of the route,
//! never with a revision change.
//! At land the gloss is made again and checked in
//! full; when a cache exists and the board moved past its revision, the
//! route lands unglossed and Messages says so (Decision 5). Interactive
//! Routing and Quick Route gloss; Track, Differential Pair Routing and
//! Multi-Route do not (Decisions 3, 4). Rules: `docs/PCB_TOOLS.md`, "Gloss
//! while routing".

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use pcb_geom::{CopperItem, ZoneFills};
use signex_drc::DrcRules;
use signex_engine::pcb::route::{
    GlossAsk, GlossSkip, RouteDraft, RouteGloss, RoutedLeg, checked_gloss_with_fills, gloss_skip,
};
use signex_i18n::{ids, t};
use signex_types::corner::CornerMode;
use signex_types::net_class::NetClass;
use signex_types::pcb::{PcbBoard, Point};
use uuid::Uuid;

use crate::app::Signex;
use crate::app::pcb_tools::BoardPlaceTool;

/// What a route keeps for its gloss: the corner rule it started with, the
/// rule each of its tracks was laid with, and the glossed copy drawn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RouteGlossState {
    /// The corner rule of the route's first leg.
    pub frozen: Option<CornerMode>,
    /// The corner rule each route track was laid with, by its uuid (a
    /// click can lay several legs, a cover splits a leg into pieces).
    pub laid: BTreeMap<Uuid, CornerMode>,
    /// The glossed copy of the draft made after the last click.
    pub cache: Option<GlossCache>,
    /// Why the last gloss attempt was skipped outright (e.g. single half of a
    /// diff pair), surfaced to the user instead of silently doing nothing.
    pub skip: Option<GlossSkip>,
}

/// The glossed draft of the last click and the inputs it was made on.
/// `drawn` is `None` when that gloss cut nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct GlossCache {
    pub revision: u64,
    pub draft_gen: u64,
    pub efforts: RouteGloss,
    pub classes: Vec<NetClass>,
    pub drawn: Option<RouteDraft>,
}

impl RouteGlossState {
    /// `leg`'s tracks were laid under `mode`.
    pub fn record(&mut self, leg: &RoutedLeg, mode: CornerMode) {
        self.frozen.get_or_insert(mode);
        for track in &leg.tracks {
            self.laid.insert(track.uuid, mode);
        }
    }

    /// The glossed draft to draw, when the last click's gloss cut.
    pub fn drawn(&self) -> Option<&RouteDraft> {
        self.cache.as_ref().and_then(|cache| cache.drawn.as_ref())
    }
}

/// Whether `tool` glosses its route (not Track, not a pair or bus).
pub(super) fn glosses(tool: BoardPlaceTool) -> bool {
    matches!(
        tool,
        BoardPlaceTool::InteractiveRouting | BoardPlaceTool::QuickRoute
    )
}

/// What a gloss reads besides the draft.
pub(super) struct GlossInputs<'a> {
    pub board: &'a PcbBoard,
    pub board_fills: Option<&'a ZoneFills>,
    pub rules: &'a DrcRules,
    pub classes: &'a [NetClass],
    pub efforts: RouteGloss,
    pub frozen: CornerMode,
    pub laid: &'a BTreeMap<Uuid, CornerMode>,
    pub pinned: Vec<Point>,
}

/// `draft` glossed and checked in full on `inputs.board`; `None` when it
/// cannot be, so the unglossed draft lands. The pair and length-group
/// limits (Decisions 4, 9) are the engine's (`gloss_limits`).
pub(super) fn checked_route_gloss(inputs: &GlossInputs, draft: &RouteDraft) -> Option<RouteDraft> {
    let efforts = inputs.efforts;
    if efforts.is_off() {
        return None;
    }
    let rules = inputs.rules;
    let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
    let gap = |a: u32, b: u32| rules.net_pair_clearance(a, b);
    // Each track's own edge clearance, as the design rule check measures it.
    let edge = |net: u32, layers: u32| rules.edge_clearance(net, layers);
    let excluded = BTreeSet::new();
    let ask = GlossAsk {
        efforts,
        frozen: inputs.frozen,
        laid: inputs.laid,
        pinned: inputs.pinned.clone(),
        net_gap: &gap,
        edge: &edge,
        widest_edge: rules.widest_edge_clearance(),
        classes: inputs.classes,
        excluded: &excluded,
    };
    checked_gloss_with_fills(
        inputs.board,
        draft,
        &ask,
        &clearance,
        rules.widest_clearance(),
        inputs.board_fills,
    )
}

/// The tracks `landing` (a glossed copy of `draft`) moved: the route's
/// and the pushed tracks it lands at a new place.
pub(super) fn moved_by_gloss(draft: &RouteDraft, landing: &RouteDraft) -> Vec<Uuid> {
    let was = |t: &signex_types::pcb::Segment| {
        draft.tracks.iter().chain(&draft.shoved).any(|old| old == t)
    };
    (landing.tracks.iter().chain(&landing.shoved))
        .filter(|t| !was(t))
        .map(|t| t.uuid)
        .collect()
}

/// A route's first and last point: its start and current end.
pub(super) fn first_and_last(points: &[Point]) -> Vec<Point> {
    points
        .first()
        .into_iter()
        .chain(points.last())
        .copied()
        .collect()
}

/// The points a click route's gloss never cuts at: its first and current
/// point and the pads it joins.
fn click_pins(board: &PcbBoard, points: &[Point], joined: &[(Uuid, Uuid, u32)]) -> Vec<Point> {
    let mut pins = first_and_last(points);
    for &(footprint, pad, _) in joined {
        let at = (board.footprints.iter())
            .filter(|f| f.uuid == footprint)
            .flat_map(|f| f.pads.iter().filter(|p| p.uuid == pad).map(move |p| (f, p)))
            .find_map(|(f, p)| pcb_geom::pad_world_center(f, p).ok());
        pins.extend(at.map(|nm| nm.to_mm()));
    }
    pins
}

impl Signex {
    /// The efforts a route of `tool` glosses with now: the person's, or
    /// none for a tool that does not gloss.
    pub(super) fn gloss_efforts(&self, tool: BoardPlaceTool) -> RouteGloss {
        if glosses(tool) {
            self.interaction_state.route_page.gloss
        } else {
            RouteGloss::default()
        }
    }

    /// After a click: gloss the drawn route again for drawing and keep it
    /// with the board revision (the last cache goes with this click).
    pub(super) fn refresh_route_gloss(&mut self) {
        let made = (|| {
            let session = self.own_board_tool()?;
            let router = session.router.as_ref()?;
            let efforts = self.gloss_efforts(session.tool);
            if efforts.is_off() || router.bus.is_some() {
                return Some((None, None));
            }
            let engine = self.document_state.board_engine(&session.path)?;
            let revision = engine.revision();
            let board = engine.board();
            let fills_key = (session.path.clone(), revision);
            let board_fills = self.interaction_state.pcb_ratsnest.fills_for(&fills_key);
            let classes = self.board_net_classes(&session.path);
            let skip = gloss_skip(board, &router.draft, efforts, classes);
            let drawn = if skip.is_some() {
                None
            } else {
                let inputs = GlossInputs {
                    board,
                    board_fills,
                    rules: &router.rules,
                    classes,
                    efforts,
                    frozen: router.gloss.frozen.unwrap_or_default(),
                    laid: &router.gloss.laid,
                    pinned: click_pins(board, &session.points, &router.joined),
                };
                checked_route_gloss(&inputs, &router.draft)
            };
            Some((
                skip,
                Some(GlossCache {
                    revision,
                    draft_gen: router.draft_gen,
                    efforts,
                    classes: classes.to_vec(),
                    drawn,
                }),
            ))
        })();
        if let (Some((skip, cache)), Some(router)) = (made, self.own_router_mut()) {
            router.gloss.skip = skip;
            router.gloss.cache = cache;
        } else if let Some(router) = self.own_router_mut() {
            router.gloss.skip = None;
        }
    }

    /// An effort picked mid-route: the drawn copy is made again, but a
    /// gloss already stale keeps its old revision, even through Off, so
    /// the route still lands unglossed and says so (Decision 5).
    pub(super) fn refresh_picked_gloss(&mut self) {
        let stale = self.stale_gloss_revision();
        self.refresh_route_gloss();
        let Some(revision) = stale else {
            return;
        };
        if let Some(router) = self.own_router_mut() {
            let prev = router.gloss.cache.take();
            let (draft_gen, efforts, classes, drawn) = match prev {
                Some(cache) => (cache.draft_gen, cache.efforts, cache.classes, cache.drawn),
                None => (router.draft_gen, RouteGloss::default(), Vec::new(), None),
            };
            router.gloss.cache = Some(GlossCache {
                revision,
                draft_gen,
                efforts,
                classes,
                drawn,
            });
        }
    }

    /// The revision of the drawn route's gloss, when the board has since
    /// moved past it.
    fn stale_gloss_revision(&self) -> Option<u64> {
        let session = self.interaction_state.pcb_tool.as_ref()?;
        let cache = session.router.as_ref()?.gloss.cache.as_ref()?;
        self.gloss_is_stale().then_some(cache.revision)
    }

    /// Whether the drawn route's gloss was made on a board revision the
    /// board has since moved past (read before `recheck_route` moves the
    /// route's own revision).
    pub(super) fn gloss_is_stale(&self) -> bool {
        let Some(session) = self.interaction_state.pcb_tool.as_ref() else {
            return false;
        };
        let cached = session.router.as_ref().and_then(|r| r.gloss.cache.as_ref());
        let live = self
            .document_state
            .board_engine(&session.path)
            .map(|engine| engine.revision());
        cached.is_some_and(|cache| Some(cache.revision) != live)
    }

    /// Whether a stale gloss is worth the "landed without gloss" line: a
    /// glossed copy was drawn, or the effort is now Off (#3547 (d)). Not
    /// when the gloss drew nothing, since what lands is what was drawn.
    pub(super) fn stale_gloss_dropped(&self) -> bool {
        let Some(session) = self.interaction_state.pcb_tool.as_ref() else {
            return false;
        };
        let cached = session.router.as_ref().and_then(|r| r.gloss.cache.as_ref());
        let off = self.gloss_efforts(session.tool).is_off();
        cached.is_some_and(|cache| cache.drawn.is_some() || off)
    }

    /// The glossed draft a clicked route lands with; reuses the drawn cache
    /// when the board revision, efforts, draft and net classes are unchanged,
    /// otherwise makes and checks it now. `None` lands the drawn draft.
    pub(super) fn landing_gloss(&self) -> Option<RouteDraft> {
        let session = self.interaction_state.pcb_tool.as_ref()?;
        let router = session.router.as_ref()?;
        let efforts = self.gloss_efforts(session.tool);
        if efforts.is_off() || router.bus.is_some() {
            return None;
        }
        let engine = self.document_state.board_engine(&session.path)?;
        let revision = engine.revision();
        let classes = self.board_net_classes(&session.path);
        if let Some(cache) = router.gloss.cache.as_ref().filter(|cache| {
            cache.revision == revision
                && cache.draft_gen == router.draft_gen
                && cache.efforts == efforts
                && cache.classes.as_slice() == classes
        }) {
            return cache.drawn.clone();
        }
        let board = engine.board();
        let fills_key = (session.path.clone(), revision);
        let board_fills = self.interaction_state.pcb_ratsnest.fills_for(&fills_key);
        let inputs = GlossInputs {
            board,
            board_fills,
            rules: &router.rules,
            classes,
            efforts,
            frozen: router.gloss.frozen.unwrap_or_default(),
            laid: &router.gloss.laid,
            pinned: click_pins(board, &session.points, &router.joined),
        };
        checked_route_gloss(&inputs, &router.draft)
    }

    /// Messages: the board at `path` changed under the route, which landed
    /// without its gloss.
    pub(super) fn say_gloss_dropped(&self, path: &Path) {
        let board = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let line = t!(
            self.ui_state.i18n,
            ids::ROUTE_PAGE_GLOSS_DROPPED,
            "board" => board
        );
        crate::diagnostics::log_info(line.into_string());
    }
}
