//! Loop removal (#3498): a route that lands between two pads or vias its
//! net already joins by a plain run of copper takes that old run off, in
//! the same undo step. Rules and limits: `docs/PCB_TOOLS.md`, "Loop
//! removal"; the decisions, `docs/DECISIONS.md` (2026-12-04, #3498).
//!
//! It runs only when a route lands, on the board as it will be, and keeps
//! the old copper whenever anything is unclear: each route net must have
//! exactly two pad or via ends, the route alone must join them, every
//! removed item must be a plain unlocked run between them, and no other
//! copper of the nets may change island ([`pcb_geom::NetGraph`]).

mod chain;

use std::collections::{BTreeSet, HashMap, HashSet};

use pcb_geom::{ItemRef, end_contacts, net_graph};
use signex_types::pcb::{PcbBoard, Segment};
use uuid::Uuid;

use super::RouteDraft;
use crate::pcb::items::BoardItemId;

/// What a landing route may take off (the Interactive Routing settings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LoopRemoval {
    /// Take off an old run the route duplicates.
    pub remove: bool,
    /// An old run through a via may go too, with its vias.
    pub with_vias: bool,
    /// Dead-ended stubs on the old run go with it.
    pub net_antennas: bool,
}

/// The board items `draft`, landing on `board` for the nets `route_nets`
/// (one net; a pair's or bus's members), makes redundant under `options`:
/// sorted, each once. Empty whenever any check fails; for a pair or bus,
/// unless every member has an old run to take off.
pub fn loop_removal(
    board: &PcbBoard,
    draft: &RouteDraft,
    route_nets: &[u32],
    options: LoopRemoval,
) -> Vec<BoardItemId> {
    loop_removal_counted(board, draft, route_nets, options).0
}

/// How much work one [`loop_removal`] did: the graph's nodes, the pairs
/// its build tested, and the pours the island check filled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LoopWork {
    pub nodes: usize,
    pub pair_tests: usize,
    pub pours_filled: usize,
}

/// [`loop_removal`] with the work it did, for the tests that hold it near
/// linear in the copper of the route's nets.
pub fn loop_removal_counted(
    board: &PcbBoard,
    draft: &RouteDraft,
    route_nets: &[u32],
    options: LoopRemoval,
) -> (Vec<BoardItemId>, LoopWork) {
    let mut work = LoopWork::default();
    if !options.remove || draft.tracks.is_empty() {
        return (Vec::new(), work);
    }
    let nets: BTreeSet<u32> = route_nets.iter().copied().collect();
    let drafted: BTreeSet<u32> = (draft.tracks.iter().map(|t| t.net))
        .chain(draft.vias.iter().map(|v| v.net))
        .collect();
    if nets.contains(&0) || drafted != nets {
        return (Vec::new(), work);
    }
    let items: BTreeSet<ItemRef> = route_items(draft).collect();
    // Two pad or via ends per net, or nothing to do: probe only the route's
    // own tracks and the route nets' pads/vias before cloning the full board.
    let probe = end_probe(board, draft, &nets);
    let two_ends = |net: &u32| end_contacts(&probe, *net, &items).len() == 2;
    if !nets.iter().all(two_ends) {
        return (Vec::new(), work);
    }
    // The one board-as-it-will-be builder (#3498): a glossed draft's merged
    // tracks are gone from it, its kept tracks at their new place.
    let after = draft.applied_to(board);
    let Some(graph) = net_graph(&after, &nets) else {
        return (Vec::new(), work);
    };
    work.nodes = graph.nodes.len();
    work.pair_tests = graph.pair_tests;
    let route: BTreeSet<usize> = items.iter().filter_map(|&i| graph.index_of(i)).collect();
    if route.len() != items.len() {
        return (Vec::new(), work);
    }
    let mut removed = BTreeSet::new();
    for &net in &nets {
        let Some(found) = chain::net_removal(&graph, &route, net, options) else {
            return (Vec::new(), work);
        };
        removed.extend(found);
    }
    if removed.is_empty() || graph.touches_foreign(&after, &removed) {
        return (Vec::new(), work);
    }
    let check = graph.keeps_islands(&after, &removed);
    work.pours_filled = check.pours_filled;
    if !check.kept {
        return (Vec::new(), work);
    }
    let ids: BTreeSet<BoardItemId> = (removed.iter())
        .filter_map(|&i| board_id(graph.nodes[i].item))
        .collect();
    if ids.len() != removed.len() {
        return (Vec::new(), work);
    }
    (ids.into_iter().collect(), work)
}

/// A slim board holding only what `end_contacts` reads for `nets` and
/// `draft`: pads and vias of `nets`, `draft`'s tracks and vias, and any
/// covered board tracks (with `shoved`/`glossed_away` applied). Avoids
/// cloning unrelated footprints, tracks, arcs, zones, graphics and texts
/// when the two-ends check bails out.
fn end_probe(board: &PcbBoard, draft: &RouteDraft, nets: &BTreeSet<u32>) -> PcbBoard {
    let away: HashSet<Uuid> = draft.glossed_away.iter().copied().collect();
    let shoved_by_id: HashMap<Uuid, &Segment> =
        draft.shoved.iter().map(|s| (s.uuid, s)).collect();
    let cover_ids: HashSet<Uuid> = draft.covers.iter().map(|s| s.uuid).collect();
    let mut segments: Vec<Segment> = Vec::with_capacity(draft.tracks.len() + cover_ids.len());
    if !cover_ids.is_empty() {
        for seg in &board.segments {
            if cover_ids.contains(&seg.uuid) && !away.contains(&seg.uuid) {
                let effective = shoved_by_id.get(&seg.uuid).copied().unwrap_or(seg);
                segments.push(effective.clone());
            }
        }
    }
    segments.extend(draft.tracks.iter().cloned());
    let mut vias: Vec<_> = board
        .vias
        .iter()
        .filter(|v| nets.contains(&v.net))
        .cloned()
        .collect();
    vias.extend(draft.vias.iter().cloned());
    let footprints = board
        .footprints
        .iter()
        .filter(|fp| fp.pads.iter().any(|p| nets.contains(&p.net_number())))
        .cloned()
        .collect();
    let free_pads = board
        .free
        .pads
        .iter()
        .filter(|p| nets.contains(&p.net_number()))
        .cloned()
        .collect();
    PcbBoard {
        uuid: board.uuid,
        version: board.version,
        generator: String::new(),
        thickness: board.thickness,
        outline: Vec::new(),
        layers: board.layers.clone(),
        setup: None,
        nets: Vec::new(),
        footprints,
        segments,
        vias,
        zones: Vec::new(),
        graphics: Vec::new(),
        texts: Vec::new(),
        free: signex_types::pcb_free::FreePrimitives {
            pads: free_pads,
            ..Default::default()
        },
        sketch: None,
        options: Default::default(),
        stackup: board.stackup.clone(),
        rooms: Vec::new(),
        unknown: Default::default(),
    }
}

/// The route's own copper: its tracks and vias, and the board tracks it
/// runs along (#2492), which are never taken off.
fn route_items(draft: &RouteDraft) -> impl Iterator<Item = ItemRef> + '_ {
    (draft.tracks.iter().chain(&draft.covers))
        .map(|t| ItemRef::Track(t.uuid))
        .chain(draft.vias.iter().map(|v| ItemRef::Via(v.uuid)))
}

fn board_id(item: ItemRef) -> Option<BoardItemId> {
    match item {
        ItemRef::Track(id) => Some(BoardItemId::Segment(id)),
        ItemRef::Arc(id) => Some(BoardItemId::Arc(id)),
        ItemRef::Via(id) => Some(BoardItemId::Via(id)),
        _ => None,
    }
}
