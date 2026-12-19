//! The copper and keepouts a new route is checked against (#2389): the
//! board's copper in an R-tree (copper of no net too: pads, tracks, arcs
//! and vias of net 0, and drawings and strings on copper, #2883, #2515),
//! and the keepouts that forbid tracks
//! or vias. A keepout forbids what the design rule check says it forbids
//! (`signex_drc`, keepout check): tracks for `no_routing` or `no_copper`,
//! vias for `no_vias`, `no_copper` or `no_drilling`, the last on every
//! layer.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rstar::{AABB, RTree, RTreeObject};
use signex_types::pcb::PcbBoard;
use signex_types::pcb_sketch::PcbKeepout;
use uuid::Uuid;

use crate::copper::{CopperItem, collect_all_copper, layer_bit};
use crate::index::{ItemRef, envelope_of};
use crate::rect::RectNm;
use crate::shape::Shape;
use crate::units::PointNm;

/// The clearance in nm two copper items of different nets need where they
/// share copper layers: the design rules' answer for the pair.
pub type ClearanceRule<'a> = dyn Fn(&CopperItem, &CopperItem) -> i64 + 'a;

/// What kind of copper the router adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewKind {
    Track,
    Via,
}

/// Copper the router is about to add, or a track it is moving.
#[derive(Debug, Clone, PartialEq)]
pub struct NewCopper {
    pub kind: NewKind,
    pub net: u32,
    /// A [`layer_bit`] mask.
    pub layers: u32,
    pub shape: Shape,
}

impl NewCopper {
    /// A track from `a` to `b` of half width `radius`.
    pub fn track(a: PointNm, b: PointNm, radius: i64, net: u32, layers: u32) -> Self {
        NewCopper {
            kind: NewKind::Track,
            net,
            layers,
            shape: Shape::Capsule { a, b, radius },
        }
    }

    /// The item the clearance rule is asked about; its id is never read.
    pub(crate) fn as_item(&self) -> CopperItem {
        let item = match self.kind {
            NewKind::Track => ItemRef::Track(Uuid::nil()),
            NewKind::Via => ItemRef::Via(Uuid::nil()),
        };
        CopperItem {
            item,
            net: self.net,
            layers: self.layers,
            shape: self.shape.clone(),
            pad_center: None,
        }
    }
}

/// A keepout in nm with what it forbids new copper.
pub(super) struct KeepoutArea {
    pub(super) polygon: Vec<PointNm>,
    pub(super) bounds: RectNm,
    pub(super) layers: u32,
    pub(super) tracks: bool,
    vias: bool,
    drilling: bool,
}

impl KeepoutArea {
    /// `None` for a keepout with no copper layer, no corner, or a corner
    /// the geometry cannot hold.
    fn of(keepout: &PcbKeepout) -> Option<Self> {
        let layers = keepout
            .layers
            .iter()
            .filter_map(|layer| layer.copper())
            .fold(0, |mask, layer| mask | 1 << layer_bit(layer));
        let polygon = keepout
            .boundary
            .iter()
            .map(|&p| PointNm::from_mm(p, "keepout.boundary"))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        let bounds = RectNm::bounding(polygon.iter().copied())?;
        let forbids = keepout.forbids;
        (layers != 0).then_some(KeepoutArea {
            polygon,
            bounds,
            layers,
            tracks: forbids.no_routing || forbids.no_copper,
            vias: forbids.no_vias || forbids.no_copper,
            drilling: forbids.no_drilling,
        })
    }

    fn forbids(&self, new: &NewCopper, new_aabb: &RectNm) -> bool {
        let (forbidden, layers) = match new.kind {
            NewKind::Track => (self.tracks, new.layers),
            NewKind::Via if self.drilling => (true, u32::MAX),
            NewKind::Via => (self.vias, new.layers),
        };
        forbidden
            && layers & self.layers != 0
            && new_aabb.intersects(&self.bounds)
            && new.shape.overlaps_polygon(&self.polygon)
    }

    pub(super) fn forbids_track_shape(&self, shape: &Shape, aabb: &RectNm) -> bool {
        aabb.intersects(&self.bounds) && shape.overlaps_polygon(&self.polygon)
    }
}

/// An item's place in the tree, with its layer mask and net stored inline so
/// broad-phase traversal skips wrong-layer / same-net items without chasing
/// into `RouteIndex::items`.
pub(super) struct Slot {
    pub(super) index: usize,
    pub(super) net: u32,
    pub(super) layers: u32,
    envelope: AABB<[i128; 2]>,
}

impl RTreeObject for Slot {
    type Envelope = AABB<[i128; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.envelope
    }
}

/// Rule-independent spatial index of a board's copper, keepouts, and locked
/// tracks. Owned and `'static` so interactive routing can cache one
/// `Arc<RouteIndex>` across pointer moves between clicks instead of cloning
/// `PcbBoard` and rebuilding the R-tree on every cursor move.
pub struct RouteIndex {
    pub(super) items: Vec<CopperItem>,
    pub(super) aabbs: Vec<RectNm>,
    pub(super) tree: RTree<Slot>,
    pub(super) keepouts: Vec<KeepoutArea>,
    locked_tracks: HashSet<Uuid>,
}

impl std::fmt::Debug for RouteIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouteIndex")
            .field("items", &self.items.len())
            .field("keepouts", &self.keepouts.len())
            .field("locked_tracks", &self.locked_tracks.len())
            .finish()
    }
}

impl RouteIndex {
    /// Collect all netted and no-net copper, keepouts, and locked tracks from
    /// `board` in a single pass and bulk-load the spatial index.
    pub fn build(board: &PcbBoard) -> Self {
        let items = collect_all_copper(board);
        let aabbs: Vec<RectNm> = items.iter().map(|item| item.shape.aabb()).collect();
        let slots = items
            .iter()
            .zip(&aabbs)
            .enumerate()
            .map(|(index, (item, aabb))| Slot {
                index,
                net: item.net,
                layers: item.layers,
                envelope: envelope_of(aabb),
            })
            .collect();
        let drawn: Vec<PcbKeepout> = board.zones.iter().filter_map(|z| z.as_keepout()).collect();
        let sketch = board.sketch.iter().flat_map(|s| s.keepouts.iter());
        let keepouts = sketch.chain(&drawn).filter_map(KeepoutArea::of).collect();
        let locked_tracks = board
            .segments
            .iter()
            .filter(|s| s.locked)
            .map(|s| s.uuid)
            .collect();
        Self {
            items,
            aabbs,
            tree: RTree::bulk_load(slots),
            keepouts,
            locked_tracks,
        }
    }

    /// Footprint pads of no net (net 0) under any `(at, net)` end with
    /// `net != 0`, returned as `(ItemRef::Pad { .. }, net)` overrides so a
    /// [`RouteWorld`] can treat them as joining `net` without cloning
    /// `PcbBoard`.
    pub fn joined_no_net_pads(
        &self,
        ends: impl IntoIterator<Item = (PointNm, u32)>,
    ) -> Vec<(ItemRef, u32)> {
        let mut overrides = Vec::new();
        for (at, net) in ends {
            if net == 0 {
                continue;
            }
            let query = envelope_of(&RectNm::point(at));
            for slot in self.tree.locate_in_envelope_intersecting(&query) {
                if slot.net != 0 {
                    continue;
                }
                let item = &self.items[slot.index];
                if matches!(item.item, ItemRef::Pad { .. }) && item.shape.contains(at, 0) {
                    if let Some(existing) = overrides.iter_mut().find(|(id, _)| *id == item.item) {
                        existing.1 = net;
                    } else {
                        overrides.push((item.item, net));
                    }
                }
            }
        }
        overrides
    }
}

/// The copper a route meets, with the rule that says how far from it new
/// copper stays.
pub struct RouteWorld<'a> {
    pub(super) index: Arc<RouteIndex>,
    rule: &'a ClearanceRule<'a>,
    /// How far the broad phase looks: the widest clearance the rules can
    /// ask of any pair.
    pub(super) reach: i64,
    /// Nets routed together (a differential pair, a bus): none is an
    /// obstacle to another ([`Self::with_kin`]).
    kin: Vec<u32>,
    /// No-net pads temporarily treated as belonging to a route's net
    /// (`with_joined_ends`), so `PcbBoard` does not need to be cloned.
    net_overrides: Vec<(ItemRef, u32)>,
}

impl<'a> RouteWorld<'a> {
    /// [`Self::with_reach`] looking as far as the widest clearance any item
    /// asks of an item like itself. Rules scoped to a pair of object kinds
    /// need [`Self::with_reach`].
    pub fn new(board: &PcbBoard, rule: &'a ClearanceRule<'a>) -> Self {
        Self::with_reach(board, rule, 0)
    }

    /// The netted copper of `board` (`collect_copper`), its copper of no
    /// net (`no_net_copper`, #2515) and its keepouts, the board sketch's
    /// and those drawn as zones. The broad phase looks `reach` nm round new
    /// copper; when `reach <= 0`, scans each item against itself to infer
    /// the reach (used by [`Self::new`]).
    pub fn with_reach(board: &PcbBoard, rule: &'a ClearanceRule<'a>, reach: i64) -> Self {
        Self::from_index(Arc::new(RouteIndex::build(board)), rule, reach)
    }

    /// Build a [`RouteWorld`] over a prebuilt/cached [`RouteIndex`]. When
    /// `reach > 0` (the caller passed `DrcRules::widest_clearance()`), uses
    /// `reach` directly without scanning every item against itself.
    pub fn from_index(index: Arc<RouteIndex>, rule: &'a ClearanceRule<'a>, reach: i64) -> Self {
        let reach = if reach > 0 {
            reach
        } else {
            index
                .items
                .iter()
                .map(|item| rule(item, item))
                .fold(reach, i64::max)
                .max(0)
        };
        RouteWorld {
            index,
            rule,
            reach,
            kin: Vec::new(),
            net_overrides: Vec::new(),
        }
    }

    /// This world with `nets` routed together: copper of one of them is no
    /// obstacle to new copper of another, so the centre line of a pair or
    /// a bus walks past its own members' pads. Their gaps to each other are
    /// checked on the member tracks, in a world without kin.
    #[must_use]
    pub fn with_kin(mut self, nets: &[u32]) -> Self {
        self.kin = nets.to_vec();
        self
    }

    /// Temporarily treat the listed items (typically net-0 pads the leg joins)
    /// as belonging to the given net.
    #[must_use]
    pub fn with_net_overrides(mut self, overrides: Vec<(ItemRef, u32)>) -> Self {
        self.net_overrides = overrides;
        self
    }

    #[inline]
    pub(super) fn items(&self) -> &[CopperItem] {
        &self.index.items
    }

    #[inline]
    pub(super) fn aabb(&self, index: usize) -> RectNm {
        self.index.aabbs[index]
    }

    #[inline]
    pub(super) fn effective_net(&self, index: usize) -> u32 {
        let item = &self.index.items[index];
        if self.net_overrides.is_empty() {
            return item.net;
        }
        self.net_overrides
            .iter()
            .find(|(id, _)| *id == item.item)
            .map_or(item.net, |&(_, net)| net)
    }

    /// Whether copper of nets `a` and `b` never needs a clearance: one net,
    /// or two nets routed together.
    #[inline]
    pub(super) fn is_kin(&self, a: u32, b: u32) -> bool {
        a == b || (!self.kin.is_empty() && self.kin.contains(&a) && self.kin.contains(&b))
    }

    /// Whether `new` keeps the clearance from every other net's copper and
    /// stays out of every keepout that forbids it. Short-circuits on the
    /// first conflict with zero heap allocations.
    pub fn is_clear(&self, new: &NewCopper) -> bool {
        let cand_aabb = new.shape.aabb();
        if self.in_keepout_with(new, &cand_aabb) {
            return false;
        }
        let candidate = new.as_item();
        let reach = self.clearance(&candidate, &candidate).max(self.reach);
        let near = cand_aabb.inflate(reach);
        let has_overrides = !self.net_overrides.is_empty();
        !self
            .index
            .tree
            .locate_in_envelope_intersecting(&envelope_of(&near))
            .any(|slot| {
                if slot.layers & new.layers == 0 {
                    return false;
                }
                let other_net = if has_overrides {
                    self.effective_net(slot.index)
                } else {
                    slot.net
                };
                if self.is_kin(new.net, other_net) {
                    return false;
                }
                let other = &self.index.items[slot.index];
                let required = self.clearance_with_net(&candidate, other, other_net);
                let other_aabb = self.index.aabbs[slot.index];
                if !cand_aabb.inflate(required.max(0)).intersects(&other_aabb) {
                    return false;
                }
                new.shape.violates_clearance(&other.shape, required)
            })
    }

    pub(super) fn in_keepout(&self, new: &NewCopper) -> bool {
        if self.index.keepouts.is_empty() {
            return false;
        }
        let aabb = new.shape.aabb();
        self.in_keepout_with(new, &aabb)
    }

    pub(super) fn in_keepout_with(&self, new: &NewCopper, aabb: &RectNm) -> bool {
        self.index.keepouts.iter().any(|k| k.forbids(new, aabb))
    }

    /// Shapes of all copper obstacles and keepout zones that conflict with
    /// `new` (clearance violation or forbidden keepout). Used to highlight the
    /// offending obstacle when an interactive routing leg is blocked.
    pub fn conflict_shapes(&self, new: &NewCopper) -> Vec<Shape> {
        let mut out = Vec::new();
        let cand_aabb = new.shape.aabb();
        for k in &self.index.keepouts {
            if k.forbids(new, &cand_aabb) && k.polygon.len() >= 3 {
                out.push(Shape::Polygon {
                    ring: k.polygon.clone().into(),
                    radius: 0,
                });
            }
        }
        let candidate = new.as_item();
        let reach = self.clearance(&candidate, &candidate).max(self.reach);
        let near = cand_aabb.inflate(reach);
        let has_overrides = !self.net_overrides.is_empty();
        for slot in self
            .index
            .tree
            .locate_in_envelope_intersecting(&envelope_of(&near))
        {
            if slot.layers & new.layers == 0 {
                continue;
            }
            let other_net = if has_overrides {
                self.effective_net(slot.index)
            } else {
                slot.net
            };
            if self.is_kin(new.net, other_net) {
                continue;
            }
            let other = &self.index.items[slot.index];
            let required = self.clearance_with_net(&candidate, other, other_net);
            let other_aabb = self.index.aabbs[slot.index];
            if !cand_aabb.inflate(required.max(0)).intersects(&other_aabb) {
                continue;
            }
            if new.shape.violates_clearance(&other.shape, required) {
                out.push(other.shape.clone());
            }
        }
        out
    }

    /// The clearance `a` and `b` need, by the caller's rule.
    #[inline]
    pub(super) fn clearance(&self, a: &CopperItem, b: &CopperItem) -> i64 {
        (self.rule)(a, b)
    }

    /// Clearance between `a` and `b` when `b`'s effective net may be
    /// overridden.
    #[inline]
    pub(super) fn clearance_with_net(&self, a: &CopperItem, b: &CopperItem, b_net: u32) -> i64 {
        if b_net == b.net {
            (self.rule)(a, b)
        } else {
            let overridden = CopperItem {
                item: b.item,
                net: b_net,
                layers: b.layers,
                shape: b.shape.clone(),
                pad_center: b.pad_center,
            };
            (self.rule)(a, &overridden)
        }
    }

    /// Whether `a` and the copper `b_shape` of item `b` come closer than
    /// the rule asks (touching included); false for one net, kin nets or no
    /// shared layer.
    pub(super) fn too_close(&self, a: &CopperItem, b: &CopperItem, b_shape: &Shape) -> bool {
        self.too_close_with(a, &a.shape.aabb(), b, b.net, b_shape, &b_shape.aabb())
    }

    #[inline]
    fn too_close_with(
        &self,
        a: &CopperItem,
        a_aabb: &RectNm,
        b: &CopperItem,
        b_net: u32,
        b_shape: &Shape,
        b_aabb: &RectNm,
    ) -> bool {
        if self.is_kin(a.net, b_net) || a.layers & b.layers == 0 {
            return false;
        }
        let required = self.clearance_with_net(a, b, b_net);
        if !a_aabb.inflate(required.max(0)).intersects(b_aabb) {
            return false;
        }
        a.shape.violates_clearance(b_shape, required)
    }

    /// The items (by index) `candidate` comes too close to. `moved` holds
    /// the new copper of tracks being pushed, read in place of their
    /// board copper; `own` is the candidate's own index, never its own
    /// conflict.
    pub(super) fn conflicts(
        &self,
        candidate: &CopperItem,
        moved: &HashMap<usize, Shape>,
        own: Option<usize>,
    ) -> Vec<usize> {
        let cand_aabb = candidate.shape.aabb();
        let reach = self.clearance(candidate, candidate).max(self.reach);
        let near = cand_aabb.inflate(reach);
        let has_overrides = !self.net_overrides.is_empty();
        let mut found: Vec<usize> = self
            .index
            .tree
            .locate_in_envelope_intersecting(&envelope_of(&near))
            .filter(|slot| {
                slot.layers & candidate.layers != 0
                    && Some(slot.index) != own
                    && !moved.contains_key(&slot.index)
            })
            .filter_map(|slot| {
                let other_net = if has_overrides {
                    self.effective_net(slot.index)
                } else {
                    slot.net
                };
                let other = &self.index.items[slot.index];
                let other_aabb = self.index.aabbs[slot.index];
                self.too_close_with(
                    candidate,
                    &cand_aabb,
                    other,
                    other_net,
                    &other.shape,
                    &other_aabb,
                )
                .then_some(slot.index)
            })
            .collect();
        found.extend(moved.iter().filter_map(|(&index, shape)| {
            if Some(index) == own {
                return None;
            }
            let other = &self.index.items[index];
            let other_net = self.effective_net(index);
            let shape_aabb = shape.aabb();
            let hit = shape_aabb.intersects(&near)
                && self.too_close_with(candidate, &cand_aabb, other, other_net, shape, &shape_aabb);
            hit.then_some(index)
        }));
        // R-tree indices are unique and `moved` keys are excluded above, so
        // `found` cannot contain duplicates; sorting keeps push order stable.
        found.sort_unstable();
        found
    }

    /// The tracks of item `index`'s net and layers that end at `end`,
    /// other than the item itself: what moves with that end when it moves.
    pub(super) fn joined_at(&self, index: usize, end: PointNm) -> Vec<usize> {
        let item = &self.index.items[index];
        let mut found: Vec<usize> = self
            .index
            .tree
            .locate_in_envelope_intersecting(&envelope_of(&RectNm::point(end)))
            .map(|slot| slot.index)
            .filter(|&other| {
                let o = &self.index.items[other];
                other != index
                    && o.net == item.net
                    && o.layers == item.layers
                    && matches!(o.item, ItemRef::Track(_))
                    && matches!(o.shape, Shape::Capsule { a, b, .. } if a == end || b == end)
            })
            .collect();
        found.sort_unstable();
        found
    }

    /// Whether item `index` is a locked track: one a push cannot move or
    /// stretch, so the route walks around it instead.
    pub(super) fn is_locked(&self, index: usize) -> bool {
        matches!(self.index.items[index].item, ItemRef::Track(id) if self.index.locked_tracks.contains(&id))
    }

    /// Whether `end` of item `index` sits on a pad or via of its net: an
    /// end that cannot move.
    pub(super) fn is_anchored(&self, index: usize, end: PointNm) -> bool {
        let item = &self.index.items[index];
        self.index
            .tree
            .locate_in_envelope_intersecting(&envelope_of(&RectNm::point(end)))
            .any(|slot| {
                let o = &self.index.items[slot.index];
                slot.index != index
                    && self.effective_net(slot.index) == item.net
                    && o.layers & item.layers != 0
                    && !matches!(o.item, ItemRef::Track(_))
                    && o.shape.contains(end, 0)
            })
    }

    /// Whether copper of item `index`'s net on its layers touches it other
    /// than the items in `moving` (which move with it) and copper holding
    /// one of the `kept` points (which stay where they are): a connection a
    /// push would break, a T-junction or an overlap.
    pub(super) fn is_joined_elsewhere(
        &self,
        index: usize,
        kept: &[PointNm],
        moving: &[usize],
    ) -> bool {
        let item = &self.index.items[index];
        self.index
            .tree
            .locate_in_envelope_intersecting(&envelope_of(&self.index.aabbs[index]))
            .map(|slot| slot.index)
            .any(|other| {
                let o = &self.index.items[other];
                other != index
                    && !moving.contains(&other)
                    && self.effective_net(other) == item.net
                    && o.layers & item.layers != 0
                    && o.shape.overlaps(&item.shape)
                    && !kept.iter().any(|&p| o.shape.contains(p, 0))
            })
    }

    /// Whether the track or via `id` comes closer than the rule to another
    /// net's copper, or sits in a keepout that forbids it. False for an
    /// item this world does not hold. A via is read piece by piece (#3499).
    pub fn is_crowded(&self, id: ItemRef) -> bool {
        (0..self.index.items.len())
            .filter(|&index| self.index.items[index].item == id)
            .any(|index| self.piece_crowded(index))
    }

    fn piece_crowded(&self, index: usize) -> bool {
        let item = &self.index.items[index];
        let kind = match item.item {
            ItemRef::Via(_) => NewKind::Via,
            _ => NewKind::Track,
        };
        let new = NewCopper {
            kind,
            net: self.effective_net(index),
            layers: item.layers,
            shape: item.shape.clone(),
        };
        self.in_keepout(&new)
            || !self
                .conflicts(item, &HashMap::new(), Some(index))
                .is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::test_board::{at, board, nm, pad_at, track_at};

    const CLEARANCE: i64 = 200_000;

    fn rule(_: &CopperItem, _: &CopperItem) -> i64 {
        CLEARANCE
    }

    #[test]
    fn new_copper_keeps_the_rule_clearance_from_other_nets_only() {
        let board = board(vec![pad_at(1, 5.0, 0.0, 1.0, 2)], vec![]);
        let world = RouteWorld::new(&board, &rule);
        let near = |y: f64, net| NewCopper::track(at(0.0, y), at(10.0, y), nm(0.15), net, 1);
        // The pad's edge is at y = 0.5: a track edge 0.2 mm off it is legal.
        assert!(world.is_clear(&near(0.85, 1)), "exactly at clearance");
        assert!(!world.is_clear(&near(0.84, 1)), "closer than the rule");
        assert!(world.is_clear(&near(0.0, 2)), "its own net is no obstacle");
        let bottom = NewCopper {
            layers: 1 << 31,
            ..near(0.0, 1)
        };
        assert!(world.is_clear(&bottom), "another layer is no obstacle");
    }

    /// #2389: the nets of a pair or a bus are no obstacle to each other's
    /// new copper; every other net still is.
    #[test]
    fn kin_nets_are_no_obstacle_to_each_other() {
        let board = board(
            vec![pad_at(1, 5.0, 0.0, 1.0, 2), pad_at(2, 5.0, 3.0, 1.0, 4)],
            vec![],
        );
        let through = |y: f64| NewCopper::track(at(0.0, y), at(10.0, y), nm(0.15), 3, 1);
        let plain = RouteWorld::new(&board, &rule);
        assert!(!plain.is_clear(&through(0.0)), "net 2's pad is in the way");
        let pair = RouteWorld::new(&board, &rule).with_kin(&[2, 3]);
        assert!(pair.is_clear(&through(0.0)), "net 2 is routed with net 3");
        assert!(!pair.is_clear(&through(3.0)), "net 4 is not kin");
        let unrelated = NewCopper::track(at(0.0, 0.0), at(10.0, 0.0), nm(0.15), 5, 1);
        assert!(
            !pair.is_clear(&unrelated),
            "kin covers the routed nets only"
        );
    }

    /// #2515: a pad and a track of no net are obstacles to new copper of
    /// every net.
    #[test]
    fn copper_of_no_net_is_an_obstacle_to_every_net() {
        let mut unnetted = pad_at(1, 5.0, 0.0, 1.0, 0);
        unnetted.pads[0].net = None;
        let board = board(
            vec![unnetted],
            vec![track_at(1, (0.0, 3.0), (10.0, 3.0), 0)],
        );
        let world = RouteWorld::new(&board, &rule);
        let through = |y: f64, net| NewCopper::track(at(0.0, y), at(10.0, y), nm(0.15), net, 1);
        for net in [1, 2] {
            assert!(!world.is_clear(&through(0.0, net)), "the pad, net {net}");
            assert!(!world.is_clear(&through(3.0, net)), "the track, net {net}");
            assert!(world.is_clear(&through(1.5, net)), "between, net {net}");
        }
    }

    #[test]
    fn a_track_end_on_a_pad_is_anchored_and_one_on_a_track_joins_it() {
        let board = board(
            vec![pad_at(1, 0.0, 0.0, 1.0, 2)],
            vec![
                track_at(1, (0.0, 0.0), (5.0, 0.0), 2),
                track_at(2, (5.0, 0.0), (5.0, 5.0), 2),
            ],
        );
        let world = RouteWorld::new(&board, &rule);
        let index = |id: u128| {
            world
                .items()
                .iter()
                .position(|c| c.item == ItemRef::Track(Uuid::from_u128(id)))
                .unwrap()
        };
        let (first, second) = (index(1), index(2));
        assert!(world.is_anchored(first, PointNm::new(0, 0)));
        assert!(!world.is_anchored(first, PointNm::new(5_000_000, 0)));
        assert_eq!(
            world.joined_at(first, PointNm::new(5_000_000, 0)),
            vec![second]
        );
    }
}
