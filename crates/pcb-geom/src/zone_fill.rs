//! Polygon pour fills (#2216): the copper a pour holds.
//!
//! A pour's fill is its outline less its holes, less the copper of every
//! other net on its layer grown by the pour's clearance, less the keepouts
//! that keep pours off that layer and the pockets that cut into it (#3206,
//! `crate::pocket_copper`), inside the board outline. Copper of the
//! pour's own net is filled over; a pad of its net is joined solidly, or
//! with Thermal Relief on through spokes across an air gap (#2580, module
//! `relief`). Pours fill in priority order (a higher `Zone::priority` first,
//! then board order), and each clears the fills of other nets' pours filled
//! before it. Islands below the pour's minimum area, and with
//! `remove_dead_islands` those touching no copper of its net, are dropped.
//! A shelved pour (`Zone::is_shelved_pour`) has no fill and clears nothing;
//! an unfilled one (`Zone::is_unfilled_pour`, #2506) neither, and is listed
//! as [`Unfilled::UntilRepour`]. A pour's corners (#2578) shape its outline
//! before the cut-outs, and a hatched pour (#2579) is hatched before its
//! islands are dropped (`shape`).
//! Rules and what is not modelled: `docs/PCB_TOOLS.md`, "Polygon Pour".

mod islands;
mod obstacles;
mod relief;
mod shape;

pub use shape::shaped_outline_mm;

use std::cmp::Reverse;
use std::collections::BTreeSet;

use signex_types::pcb::{Footprint, Pad, PcbBoard, Segment, Via, Zone};
use signex_types::pcb_arc::TrackArc;
use uuid::Uuid;

use crate::copper::{layer_mask, pad_layers, via_pieces_full};
use crate::free::arc_shapes;
use crate::index::track_shape;
use crate::rect::RectNm;
use crate::region::{Polygon, chord_sag, difference, intersection, offset};
use crate::units::{PointNm, mm_to_nm};
use obstacles::Obstacles;

/// The fill of one pour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneFill {
    pub zone: Uuid,
    /// The pour's position in `PcbBoard::zones`.
    pub index: usize,
    pub net: u32,
    /// The pour's copper layer, as a [`crate::layer_bit`] mask.
    pub layers: u32,
    /// The separate areas of copper; empty when nothing is left to fill.
    pub pieces: Vec<Polygon>,
    /// How many islands the pour's island rules dropped.
    pub islands_removed: usize,
}

impl ZoneFill {
    /// The copper area of the fill, in mm².
    pub fn area_mm2(&self) -> f64 {
        let twice: i128 = self.pieces.iter().map(Polygon::twice_area).sum();
        twice as f64 / 2.0e12
    }
}

/// Why a pour has no fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unfilled {
    /// Its layer is no copper layer.
    NoCopperLayer,
    /// Its outline has fewer than three corners the geometry can hold.
    Outline,
    /// Its clearance is not a length the geometry can hold.
    Clearance,
    /// It was unfilled (`Zone::unfilled`, #2506) and holds no copper until
    /// the next Repour.
    UntilRepour,
    /// Its hatch (#2579) is finer than the fill draws: more than
    /// 2000 lines across (`shape::MAX_HATCH_LINES`), or a width or gap the geometry
    /// cannot hold.
    Hatch,
}

/// The fills of a board's pours, in board order, and why the pours with
/// none have none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZoneFills {
    fills: Vec<ZoneFill>,
    /// `(index in PcbBoard::zones, zone, why)`, in board order.
    unfilled: Vec<(usize, Uuid, Unfilled)>,
    /// The pockets whose depth the stack cannot place (#3206), which took
    /// the copper of every layer; empty on a board with no pour to fill.
    unresolved_pockets: Vec<Uuid>,
}

impl ZoneFills {
    /// The pockets that took the copper of every layer because the stack
    /// cannot place their depth (#3206), in board order.
    pub fn unresolved_pockets(&self) -> &[Uuid] {
        &self.unresolved_pockets
    }

    /// Why the pour at `index` of `PcbBoard::zones` has no fill; `None`
    /// when it has one or is no pour.
    pub fn unfilled(&self, index: usize) -> Option<Unfilled> {
        self.unfilled
            .iter()
            .find(|(at, _, _)| *at == index)
            .map(|(_, _, why)| *why)
    }

    /// Every pour with no fill: its index, id and why.
    pub fn unfilled_pours(&self) -> &[(usize, Uuid, Unfilled)] {
        &self.unfilled
    }

    /// The fill of the zone at `index` of `PcbBoard::zones`, if it is a
    /// pour that could be filled.
    pub fn of(&self, index: usize) -> Option<&ZoneFill> {
        self.fills
            .binary_search_by_key(&index, |f| f.index)
            .ok()
            .map(|i| &self.fills[i])
    }

    pub fn iter(&self) -> impl Iterator<Item = &ZoneFill> {
        self.fills.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.fills.is_empty()
    }
}

/// Copper regions that changed since a cached [`ZoneFills`] was computed.
///
/// Passed to [`zone_fills_incremental`] so pours outside every changed copper
/// region (and on untouched layers) reuse their cached fill verbatim.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PourDirty {
    /// Per-item changed copper footprints `(layer_mask, aabb_nm)` covering both
    /// old and new positions/extents of modified items.
    pub regions: Vec<(u32, RectNm)>,
    /// Copper layers where an unbounded or pad/relief change occurred: every
    /// pour on these layers is recomputed regardless of `regions`.
    pub full_layers: u32,
}

impl PourDirty {
    /// Mark `(layers, bounds)` as dirty copper.
    pub fn add_region(&mut self, layers: u32, bounds: RectNm) {
        if layers != 0 {
            self.regions.push((layers, bounds));
        }
    }

    /// Mark every pour on `layers` as dirty.
    pub fn add_full_layers(&mut self, layers: u32) {
        self.full_layers |= layers;
    }

    /// Record a segment's copper footprint as dirty.
    pub fn add_segment(&mut self, segment: &Segment) {
        let layers = layer_mask(std::iter::once(segment.layer.as_str()));
        if layers == 0 {
            return;
        }
        match track_shape(segment) {
            Ok(shape) => self.add_region(layers, shape.aabb()),
            Err(_) => self.add_full_layers(layers),
        }
    }

    /// Record a via's copper footprint across all layers it spans as dirty.
    pub fn add_via(&mut self, via: &Via) {
        match via_pieces_full(via) {
            Ok(pieces) => {
                for (layers, shape) in pieces {
                    self.add_region(layers, shape.aabb());
                }
            }
            Err(_) => self.add_full_layers(u32::MAX),
        }
    }

    /// Record a free copper arc's footprint as dirty.
    pub fn add_arc(&mut self, arc: &TrackArc) {
        let layers = layer_mask(std::iter::once(arc.layer.as_str()));
        if layers == 0 {
            return;
        }
        match arc_shapes(arc) {
            Ok(shapes) => {
                for shape in shapes {
                    self.add_region(layers, shape.aabb());
                }
            }
            Err(_) => self.add_full_layers(layers),
        }
    }

    /// Record all copper layers a pad touches as full-layer dirty (covers
    /// both obstacle clearance and thermal relief changes).
    pub fn add_pad_layers(&mut self, footprint: &Footprint, pad: &Pad) {
        self.add_full_layers(pad_layers(footprint, pad));
    }

    /// Whether no copper layer or region is marked dirty.
    pub fn is_empty(&self) -> bool {
        self.full_layers == 0 && self.regions.is_empty()
    }
}

/// The fill of every pour of `board`. A shelved or unfilled pour, a pour on
/// no copper layer, or one with an outline, clearance or hatch the geometry
/// cannot hold, has no fill and clears nothing; [`ZoneFills::unfilled`] says
/// which of the last five it is (a shelved pour is left out on purpose and is
/// not listed).
pub fn zone_fills(board: &PcbBoard) -> ZoneFills {
    fill_in_order(board, pour_fill_order(board), true)
}

/// Update `previous` fills for `board` when only copper described by `dirty`
/// changed (zones, board outline, cutouts, stackup, sketch, setup and graphics
/// must be unchanged since `previous` was built).
///
/// Pours on untouched layers and pours whose clearance-inflated bounding box
/// misses every dirty region reuse their cached [`ZoneFill`] verbatim. If a
/// higher-priority pour is recomputed and its fill changes, its bounding box is
/// propagated to `dirty` on its layer so overlapping lower-priority pours on
/// that layer are recomputed too. Result is identical to [`zone_fills`].
pub fn zone_fills_incremental(
    board: &PcbBoard,
    previous: &ZoneFills,
    dirty: &PourDirty,
) -> ZoneFills {
    let order = pour_fill_order(board);
    let mut inside: Option<Option<Vec<Polygon>>> = None;
    let mut fills: Vec<ZoneFill> = Vec::with_capacity(order.len());
    let mut unfilled = Vec::new();
    let mut dynamic_regions = dirty.regions.clone();

    for index in order {
        let zone = &board.zones[index];
        if zone.is_unfilled_pour() {
            unfilled.push((index, zone.uuid, Unfilled::UntilRepour));
            continue;
        }
        let layers = layer_mask(std::iter::once(zone.layer.as_str()));
        let bounds_and_reach = (layers != 0)
            .then(|| {
                let area = zone_area(zone).filter(|a| a.outer.len() >= 3)?;
                let bounds = area.bounds()?;
                let clearance = mm_to_nm(zone.pour_clearance_mm(board), "zone.clearance").ok()?;
                let reach = bounds.inflate(
                    clearance
                        .saturating_add(chord_sag(clearance))
                        .saturating_add(2),
                );
                Some((bounds, reach))
            })
            .flatten();

        let cached = previous
            .of(index)
            .filter(|prev| prev.zone == zone.uuid && prev.net == zone.net && prev.layers == layers);

        if let (Some(prev), Some((_, reach))) = (cached, bounds_and_reach) {
            let is_dirty = (layers & dirty.full_layers) != 0
                || dynamic_regions
                    .iter()
                    .any(|&(r_layers, r_box)| (r_layers & layers) != 0 && r_box.intersects(&reach));
            if !is_dirty {
                fills.push(prev.clone());
                continue;
            }
        }

        let inside_ref = inside.get_or_insert_with(|| board_area(board)).as_deref();
        match fill_pour(board, index, zone, &fills, inside_ref) {
            Ok(fill) => {
                if cached.is_none_or(|prev| prev != &fill)
                    && let Some((bounds, _)) = bounds_and_reach
                {
                    dynamic_regions.push((layers, bounds));
                }
                fills.push(fill);
            }
            Err(why) => {
                if cached.is_some()
                    && let Some((bounds, _)) = bounds_and_reach
                {
                    dynamic_regions.push((layers, bounds));
                }
                unfilled.push((index, zone.uuid, why));
            }
        }
    }

    fills.sort_by_key(|fill| fill.index);
    unfilled.sort_by_key(|(index, _, _)| *index);
    let unresolved_pockets = if fills.is_empty() {
        Vec::new()
    } else {
        crate::pocket_copper::unresolved_pockets(board)
    };
    ZoneFills {
        fills,
        unfilled,
        unresolved_pockets,
    }
}

/// The fills of the pours of `nets` (#3498), each as [`zone_fills`] gives
/// it: on each copper layer that holds a pour of `nets`, only the pours on
/// that layer up to the last of `nets` in fill order are filled, since a pour
/// is cut only by earlier pours on the same layer. Pockets are not resolved.
pub fn zone_fills_of_nets(board: &PcbBoard, nets: &BTreeSet<u32>) -> ZoneFills {
    zone_fills_of_nets_on_layers(board, nets, u32::MAX)
}

/// [`zone_fills_of_nets`] restricted to copper layers matching `layers`.
pub fn zone_fills_of_nets_on_layers(
    board: &PcbBoard,
    nets: &BTreeSet<u32>,
    layers: u32,
) -> ZoneFills {
    if nets.is_empty() || layers == 0 {
        return ZoneFills::default();
    }
    let order = pour_fill_order(board);
    // For each copper layer bit present in `layers`, find the last position in
    // `order` of a pour on that layer belonging to `nets`. Pours on different
    // layers never clip each other, so layers without a pour of `nets` (and
    // pours after the last target pour on a layer) can be skipped completely.
    let mut last_on_layer = [None::<usize>; 32];
    for (pos, &index) in order.iter().enumerate() {
        let zone = &board.zones[index];
        if !nets.contains(&zone.net) {
            continue;
        }
        let mask = layer_mask(std::iter::once(zone.layer.as_str())) & layers;
        let mut bits = mask;
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            last_on_layer[bit] = Some(pos);
        }
    }
    let filtered: Vec<usize> = order
        .into_iter()
        .enumerate()
        .filter(|&(pos, index)| {
            let mask = layer_mask(std::iter::once(board.zones[index].layer.as_str())) & layers;
            let mut bits = mask;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if last_on_layer[bit].is_some_and(|last| pos <= last) {
                    return true;
                }
            }
            false
        })
        .map(|(_, index)| index)
        .collect();
    if filtered.is_empty() {
        return ZoneFills::default();
    }
    fill_in_order(board, filtered, false)
}

/// The fills of the pours `order` names, in that order.
fn fill_in_order(board: &PcbBoard, order: Vec<usize>, pockets: bool) -> ZoneFills {
    let inside = board_area(board);
    let mut fills: Vec<ZoneFill> = Vec::with_capacity(order.len());
    let mut unfilled = Vec::new();
    for index in order {
        let zone = &board.zones[index];
        if zone.is_unfilled_pour() {
            unfilled.push((index, zone.uuid, Unfilled::UntilRepour));
            continue;
        }
        match fill_pour(board, index, zone, &fills, inside.as_deref()) {
            Ok(fill) => fills.push(fill),
            Err(why) => unfilled.push((index, zone.uuid, why)),
        }
    }
    fills.sort_by_key(|fill| fill.index);
    unfilled.sort_by_key(|(index, _, _)| *index);
    let unresolved_pockets = if fills.is_empty() || !pockets {
        Vec::new()
    } else {
        crate::pocket_copper::unresolved_pockets(board)
    };
    ZoneFills {
        fills,
        unfilled,
        unresolved_pockets,
    }
}

/// The pours of `board` in the order they fill, as indices of
/// `PcbBoard::zones`: a higher `Zone::priority` first, then board order. A
/// shelved pour does not fill and is left out; an unfilled pour keeps its
/// place but [`zone_fills`] does not fill it. The Polygon Manager's Order
/// column reads it (mockup row 178).
pub fn pour_fill_order(board: &PcbBoard) -> Vec<usize> {
    let mut order: Vec<(usize, &Zone)> = board
        .zones
        .iter()
        .enumerate()
        .filter(|(_, zone)| zone.is_pour() && !zone.is_shelved_pour())
        .collect();
    order.sort_by_key(|(index, zone)| (Reverse(zone.priority), *index));
    order.into_iter().map(|(index, _)| index).collect()
}

/// The copper area a zone's outline and usable holes enclose; `None` for an
/// outline the geometry cannot hold.
pub fn zone_area(zone: &Zone) -> Option<Polygon> {
    let outer = ring_nm(&zone.outline)?;
    let holes = zone
        .usable_holes()
        .into_iter()
        .filter_map(|i| ring_nm(&zone.holes[i]))
        .collect();
    Some(Polygon::new(outer, holes))
}

/// The area the board outline encloses less the through cutouts, the
/// sketch's and the placed parts' (#3201); `None` for a board with no
/// outline (or one the geometry cannot hold), whose pours are not clipped.
fn board_area(board: &PcbBoard) -> Option<Vec<Polygon>> {
    let outline = ring_nm(&board.outline).filter(|r| r.len() >= 3)?;
    let cutouts: Vec<Polygon> = board
        .cutouts()
        .iter()
        .filter(|cutout| cutout.through)
        .filter_map(|cutout| ring_nm(&cutout.boundary).filter(|r| r.len() >= 3))
        .map(|ring| Polygon::new(ring, Vec::new()))
        .collect();
    Some(difference(&[Polygon::new(outline, Vec::new())], &cutouts))
}

fn fill_pour(
    board: &PcbBoard,
    index: usize,
    zone: &Zone,
    earlier: &[ZoneFill],
    inside: Option<&[Polygon]>,
) -> Result<ZoneFill, Unfilled> {
    let layers = layer_mask(std::iter::once(zone.layer.as_str()));
    if layers == 0 {
        return Err(Unfilled::NoCopperLayer);
    }
    let area = zone_area(zone)
        .filter(|a| a.outer.len() >= 3)
        .ok_or(Unfilled::Outline)?;
    let clearance = mm_to_nm(zone.pour_clearance_mm(board), "zone.clearance")
        .map_err(|_| Unfilled::Clearance)?;
    let reach = area.bounds().ok_or(Unfilled::Outline)?.inflate(clearance);
    let area = match zone.pour_corner_shape() {
        Some((corners, size)) => {
            let size = mm_to_nm(size, "zone.corner_size").map_err(|_| Unfilled::Outline)?;
            shape::shaped_area(&area, corners, size)
        }
        None => vec![area],
    };
    let obstacles = Obstacles {
        board,
        zone,
        layers,
        clearance,
        reach,
        earlier,
    }
    .collect();
    let mut open = difference(&area, &obstacles);
    if let Some(inside) = inside {
        open = intersection(&open, inside);
    }
    // Spokes stay inside the copper the pour may hold, so they keep every
    // clearance; they join after the thin parts go, so a spoke narrower than
    // `min_thickness` stays.
    let reliefs = relief::reliefs(board, zone, layers, reach);
    let (mut pieces, spokes) = if reliefs.spokes.is_empty() {
        (open, Vec::new())
    } else {
        let spokes = intersection(&reliefs.spokes, &open);
        (difference(&open, &reliefs.clear), spokes)
    };
    if let Ok(min) = mm_to_nm(zone.min_thickness, "zone.min_thickness")
        && min > 1
    {
        pieces = without_thin_parts(&pieces, min);
    }
    // The hatch comes before the spokes, so a spoke stays solid copper.
    if let Some(hatch) = zone.pour_hatch() {
        pieces = shape::hatched(&pieces, hatch).map_err(|_| Unfilled::Hatch)?;
    }
    let pieces = relief::joined(pieces, &spokes);
    let (pieces, islands_removed) = islands::drop_islands(board, zone, layers, pieces);
    Ok(ZoneFill {
        zone: zone.uuid,
        index,
        net: zone.net,
        layers,
        pieces,
        islands_removed,
    })
}

/// `pieces` less every part narrower than `width`: shrunk by half of it and
/// grown back. The grown corners lie on or inside the arcs they stand for,
/// so the result never reaches past the pieces.
fn without_thin_parts(pieces: &[Polygon], width: i64) -> Vec<Polygon> {
    let half = width / 2;
    let opened = offset(&offset(pieces, -half), half);
    intersection(&opened, pieces)
}

/// A ring of board points in nm; `None` when a point is beyond what the
/// geometry holds.
fn ring_nm(points: &[signex_types::pcb::Point]) -> Option<Vec<PointNm>> {
    points
        .iter()
        .map(|&p| PointNm::from_mm(p, "zone.outline"))
        .collect::<Result<Vec<_>, _>>()
        .ok()
}

#[cfg(test)]
#[path = "zone_fill_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "zone_fill_rings_tests.rs"]
mod rings_tests;
