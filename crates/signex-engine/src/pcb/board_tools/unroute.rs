//! Unroute tools: remove routed copper (`Segment`, copper `TrackArc`, `Via`)
//! by net, connection, component, room, selection, or whole board as one
//! atomic `BoardCommand::DeleteItems` undo step. Locked items are skipped and
//! counted in [`ToolReport::skipped`]; if every candidate is locked, the edit
//! is refused with [`PlacementRefusal::Locked`].

use std::collections::BTreeSet;

use pcb_geom::{
    ItemRef, PointNm, Shape, arc_is_copper, arc_shapes, connected_copper_items, track_shape,
    via_shape,
};
use signex_types::pcb::PcbBoard;
use uuid::Uuid;

use super::{ToolEdit, ToolRefusal, ToolReport};
use crate::pcb::command::BoardCommand;
use crate::pcb::items::BoardItemId;
use crate::pcb::lock::locked_names;
use crate::pcb::placement::PlacementRefusal;

/// Unroute every unlocked track, copper arc, and via on `nets`.
pub fn unroute_net(board: &PcbBoard, nets: &BTreeSet<u32>) -> Result<ToolEdit, ToolRefusal> {
    if nets.is_empty() {
        return Err(ToolRefusal::NothingSelected);
    }
    let mut candidates = Vec::new();
    for s in &board.segments {
        if nets.contains(&s.net) {
            candidates.push((BoardItemId::Segment(s.uuid), s.uuid, s.locked));
        }
    }
    for a in &board.free.arcs {
        if arc_is_copper(a) && nets.contains(&a.net) {
            candidates.push((BoardItemId::Arc(a.uuid), a.uuid, a.locked));
        }
    }
    for v in &board.vias {
        if nets.contains(&v.net) {
            candidates.push((BoardItemId::Via(v.uuid), v.uuid, v.locked));
        }
    }
    finish_unroute(board, candidates)
}

/// Unroute the connected copper branch(es) (`Track`, `Arc`, `Via`, stopping at
/// pads) reachable from `seeds`.
pub fn unroute_connection(board: &PcbBoard, seeds: &[ItemRef]) -> Result<ToolEdit, ToolRefusal> {
    if seeds.is_empty() {
        return Err(ToolRefusal::NothingSelected);
    }
    let items = connected_copper_items(board, seeds);
    unroute_selected(board, &items)
}

/// Unroute every connected copper branch touching any pad of `footprints`.
pub fn unroute_component(
    board: &PcbBoard,
    footprints: &BTreeSet<Uuid>,
) -> Result<ToolEdit, ToolRefusal> {
    if footprints.is_empty() {
        return Err(ToolRefusal::NothingSelected);
    }
    let mut seeds = Vec::new();
    for fp in &board.footprints {
        if footprints.contains(&fp.uuid) {
            for pad in &fp.pads {
                if pad.net_number() != 0 {
                    seeds.push(ItemRef::Pad {
                        footprint: fp.uuid,
                        pad: pad.uuid,
                    });
                }
            }
        }
    }
    if seeds.is_empty() {
        return Err(ToolRefusal::NothingToUnroute);
    }
    unroute_connection(board, &seeds)
}

/// Unroute every unlocked track, copper arc, and via whose copper intersects
/// any of `rooms`.
pub fn unroute_room(board: &PcbBoard, rooms: &BTreeSet<Uuid>) -> Result<ToolEdit, ToolRefusal> {
    if rooms.is_empty() {
        return Err(ToolRefusal::NothingSelected);
    }
    let polys: Vec<Vec<PointNm>> = board
        .rooms
        .iter()
        .filter(|r| rooms.contains(&r.uuid))
        .filter_map(|r| {
            let pts: Vec<PointNm> = r
                .outline
                .corners()
                .into_iter()
                .map(|p| PointNm::from_mm(p, "room.corner"))
                .collect::<Result<_, _>>()
                .ok()?;
            (pts.len() >= 3).then_some(pts)
        })
        .collect();
    if polys.is_empty() {
        return Err(ToolRefusal::NothingSelected);
    }
    let touches = |shape: &Shape| polys.iter().any(|poly| shape.overlaps_polygon(poly));
    let mut candidates = Vec::new();
    for s in &board.segments {
        if track_shape(s).is_ok_and(|shape| touches(&shape)) {
            candidates.push((BoardItemId::Segment(s.uuid), s.uuid, s.locked));
        }
    }
    for a in &board.free.arcs {
        if arc_is_copper(a)
            && arc_shapes(a).is_ok_and(|shapes| shapes.iter().any(|shape| touches(shape)))
        {
            candidates.push((BoardItemId::Arc(a.uuid), a.uuid, a.locked));
        }
    }
    for v in &board.vias {
        if via_shape(v).is_ok_and(|shape| touches(&shape)) {
            candidates.push((BoardItemId::Via(v.uuid), v.uuid, v.locked));
        }
    }
    finish_unroute(board, candidates)
}

/// Unroute the tracks, copper arcs, and vias present in `items`.
pub fn unroute_selected(board: &PcbBoard, items: &[ItemRef]) -> Result<ToolEdit, ToolRefusal> {
    let mut tracks = BTreeSet::new();
    let mut arcs = BTreeSet::new();
    let mut vias = BTreeSet::new();
    for item in items {
        match *item {
            ItemRef::Track(id) => {
                tracks.insert(id);
            }
            ItemRef::Arc(id) => {
                arcs.insert(id);
            }
            ItemRef::Via(id) => {
                vias.insert(id);
            }
            _ => {}
        }
    }
    let mut candidates = Vec::new();
    for s in &board.segments {
        if tracks.contains(&s.uuid) {
            candidates.push((BoardItemId::Segment(s.uuid), s.uuid, s.locked));
        }
    }
    for a in &board.free.arcs {
        if arc_is_copper(a) && arcs.contains(&a.uuid) {
            candidates.push((BoardItemId::Arc(a.uuid), a.uuid, a.locked));
        }
    }
    for v in &board.vias {
        if vias.contains(&v.uuid) {
            candidates.push((BoardItemId::Via(v.uuid), v.uuid, v.locked));
        }
    }
    finish_unroute(board, candidates)
}

/// Unroute every unlocked track, copper arc, and via on the board.
pub fn unroute_all(board: &PcbBoard) -> Result<ToolEdit, ToolRefusal> {
    let mut candidates = Vec::new();
    for s in &board.segments {
        candidates.push((BoardItemId::Segment(s.uuid), s.uuid, s.locked));
    }
    for a in &board.free.arcs {
        if arc_is_copper(a) {
            candidates.push((BoardItemId::Arc(a.uuid), a.uuid, a.locked));
        }
    }
    for v in &board.vias {
        candidates.push((BoardItemId::Via(v.uuid), v.uuid, v.locked));
    }
    finish_unroute(board, candidates)
}

fn finish_unroute(
    board: &PcbBoard,
    candidates: Vec<(BoardItemId, Uuid, bool)>,
) -> Result<ToolEdit, ToolRefusal> {
    if candidates.is_empty() {
        return Err(ToolRefusal::NothingToUnroute);
    }
    let mut locked = Vec::new();
    let mut free_ids = Vec::new();
    let mut removed = Vec::new();
    for (id, uuid, is_locked) in candidates {
        if is_locked {
            locked.push(id);
        } else {
            free_ids.push(id);
            removed.push(uuid);
        }
    }
    if free_ids.is_empty() {
        let names = locked_names(board, locked);
        return Err(PlacementRefusal::Locked(names).into());
    }
    let report = ToolReport {
        removed,
        skipped: locked.len(),
        ..ToolReport::default()
    };
    Ok(ToolEdit {
        commands: vec![BoardCommand::DeleteItems { items: free_ids }],
        report,
    })
}
