//! Walkaround (#2389): a leg from the anchor to the pointer that keeps the
//! clearance from other nets' copper. The legs the corner rule draws are
//! tried first, as they are, then with the bend flipped; when both are
//! blocked, an A* search on a lattice anchored at the start finds a way
//! round, in the rule's directions (axis-aligned for 90°, axis and 45°
//! otherwise, turning 45° at most in the 45° modes), and joins the target
//! with the rule's legs from the first lattice point that reaches it clear.
//! Any-angle routes are pulled taut.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};

use rstar::{AABB, RTree, RTreeObject};
use signex_types::corner::{CornerMode, CornerRule};

use super::world::{KeepoutArea, NewCopper, RouteWorld};
use crate::index::envelope_of;
use crate::rect::RectNm;
use crate::shape::Shape;
use crate::units::PointNm;

/// Minimal deterministic non-cryptographic hasher (FxHash-style) for A*
/// integer-coordinate maps, avoiding SipHash overhead without adding a crate.
#[derive(Default)]
struct FxHasher(u64);

const FX_SEED: u64 = 0x517c_c1b7_2722_0a95;

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(FX_SEED);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(FX_SEED);
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(FX_SEED);
    }
}

type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

/// How a leg is searched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Walk {
    pub net: u32,
    /// The leg's copper layer, a `layer_bit` mask.
    pub layers: u32,
    /// Half the track width.
    pub radius: i64,
    pub rule: CornerRule,
    /// The lattice step of the search.
    pub step: i64,
    /// Lattice points the search may expand before it gives up.
    pub budget: usize,
}

/// One obstacle inside a walkaround search window, with its exact clearance
/// to the routed `(walk.net, walk.layers)` precomputed and baked into its
/// R-tree envelope (`item_aabb + walk.radius + required`).
///
/// This eliminates both per-step rule lookups and false-positive broad-phase
/// hits when the board has high-voltage clearances (e.g. 3 mm) alongside
/// dense low-voltage traces (e.g. 0.254 mm).
struct WalkSlot {
    index: usize,
    required: i64,
    envelope: AABB<[i128; 2]>,
}

impl RTreeObject for WalkSlot {
    type Envelope = AABB<[i128; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.envelope
    }
}

/// Pre-filtered, pre-inflated obstacle view for a single [`walkaround`]
/// search on one `(walk.net, walk.layers, walk.radius)` inside `window`.
struct WalkObstacles<'a> {
    world: &'a RouteWorld<'a>,
    radius: i64,
    tree: RTree<WalkSlot>,
    keepouts: Vec<&'a KeepoutArea>,
}

impl<'a> WalkObstacles<'a> {
    fn build(world: &'a RouteWorld<'a>, walk: &Walk, window: RectNm) -> Self {
        let template = NewCopper::track(
            PointNm::ORIGIN,
            PointNm::ORIGIN,
            walk.radius,
            walk.net,
            walk.layers,
        )
        .as_item();
        let reach = world
            .clearance(&template, &template)
            .max(world.reach)
            .max(0);
        let radius = walk.radius.max(0);
        let query_box = window.inflate(radius + reach);
        let query_env = envelope_of(&query_box);
        let items = world.items();
        let slots: Vec<WalkSlot> = world
            .index
            .tree
            .locate_in_envelope_intersecting(&query_env)
            .filter_map(|slot| {
                if slot.layers & walk.layers == 0 {
                    return None;
                }
                let other_net = world.effective_net(slot.index);
                if world.is_kin(walk.net, other_net) {
                    return None;
                }
                let other = &items[slot.index];
                let required = world.clearance_with_net(&template, other, other_net);
                let inflated = world.aabb(slot.index).inflate(radius + required.max(0));
                if !inflated.intersects(&window) {
                    return None;
                }
                Some(WalkSlot {
                    index: slot.index,
                    required,
                    envelope: envelope_of(&inflated),
                })
            })
            .collect();

        let keepout_box = window.inflate(radius);
        let keepouts: Vec<&'a KeepoutArea> = world
            .index
            .keepouts
            .iter()
            .filter(|k| {
                k.tracks && k.layers & walk.layers != 0 && k.bounds.intersects(&keepout_box)
            })
            .collect();

        Self {
            world,
            radius: walk.radius,
            tree: RTree::bulk_load(slots),
            keepouts,
        }
    }

    #[inline]
    fn is_clear(&self, a: PointNm, b: PointNm) -> bool {
        let shape = Shape::Capsule {
            a,
            b,
            radius: self.radius,
        };
        if !self.keepouts.is_empty() {
            let aabb = RectNm::new(a, b).inflate(self.radius);
            if self
                .keepouts
                .iter()
                .any(|k| k.forbids_track_shape(&shape, &aabb))
            {
                return false;
            }
        }
        let seg_env = envelope_of(&RectNm::new(a, b));
        let items = self.world.items();
        !self
            .tree
            .locate_in_envelope_intersecting(&seg_env)
            .any(|slot| shape.violates_clearance(&items[slot.index].shape, slot.required))
    }
}

/// The corners of the rule's legs from `from` to `to`, `to` included and
/// `from` not; empty for the same point. `None` for a corner the geometry
/// cannot hold.
pub fn rule_legs(rule: CornerRule, from: PointNm, to: PointNm) -> Option<Vec<PointNm>> {
    if from == to {
        return Some(Vec::new());
    }
    let legs = rule.legs(from.to_mm(), to.to_mm());
    if legs.is_empty() {
        // Closer than the rule's tolerance: one straight leg.
        return Some(vec![to]);
    }
    let mut corners = legs
        .into_iter()
        .map(|(_, end)| PointNm::from_mm(end, "route corner"))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    // The last corner is the target itself, to the nm.
    if let Some(last) = corners.last_mut() {
        *last = to;
    }
    Some(corners)
}

/// A path from `from` to `to`, both included, whose legs keep the
/// clearance; `None` when the search finds none within its budget.
pub fn walkaround(
    world: &RouteWorld,
    from: PointNm,
    to: PointNm,
    walk: &Walk,
) -> Option<Vec<PointNm>> {
    if walk.step <= 0 {
        return None;
    }
    if let Some(path) = direct(walk.rule, from, to, |a, b| is_clear(world, walk, a, b)) {
        return Some(path);
    }
    // An end inside another net's clearance has no way to it: say so
    // before the search spends its budget.
    if !is_clear(world, walk, from, from) || !is_clear(world, walk, to, to) {
        return None;
    }
    let step = walk.step;
    let span = (to.x - from.x).abs().max((to.y - from.y).abs());
    let window = RectNm::new(from, to).inflate(span.max(16 * step));
    let obstacles = WalkObstacles::build(world, walk, window);
    let path = lattice_search(&obstacles, walk, from, to, window)?;
    let path = merge_straight(path);
    Some(if walk.rule.mode == CornerMode::FreeAngle {
        pull_taut(&obstacles, path)
    } else {
        path
    })
}

/// The rule's legs, then the flipped rule's, when they are clear.
fn direct(
    rule: CornerRule,
    from: PointNm,
    to: PointNm,
    mut clear: impl FnMut(PointNm, PointNm) -> bool,
) -> Option<Vec<PointNm>> {
    [rule, rule.flipped()].into_iter().find_map(|rule| {
        let corners = rule_legs(rule, from, to)?;
        let mut path = vec![from];
        path.extend(corners);
        path.windows(2)
            .all(|leg| clear(leg[0], leg[1]))
            .then_some(path)
    })
}

fn is_clear(world: &RouteWorld, walk: &Walk, a: PointNm, b: PointNm) -> bool {
    world.is_clear(&NewCopper::track(a, b, walk.radius, walk.net, walk.layers))
}

/// The lattice moves: axis-aligned first, then the diagonals.
const MOVES: [(i64, i64); 8] = [
    (1, 0),
    (0, 1),
    (-1, 0),
    (0, -1),
    (1, 1),
    (-1, 1),
    (-1, -1),
    (1, -1),
];

/// How often the search tries to join the target from a point farther
/// than the nearest tried: one expansion in this many.
const JOIN_EVERY: usize = 16;

/// The direction a lattice point was reached in; `START` for the anchor.
const START: u8 = 8;

/// A lattice point and (when `max_45` constrains turns) the move that reached it.
type State = (i64, i64, u8);

/// Canonical undirected edge key between two lattice points.
type EdgeKey = ((i64, i64), (i64, i64));

/// Best known path entry for one search state, combining cost, parent and the
/// actual incoming direction (needed for turn penalties even when `State.2` is
/// collapsed to `0` for non-45° modes).
#[derive(Clone, Copy)]
struct Node {
    cost: i64,
    parent: Option<State>,
    dir: u8,
}

#[inline]
fn edge_key(a: (i64, i64), b: (i64, i64)) -> EdgeKey {
    if a <= b { (a, b) } else { (b, a) }
}

fn lattice_search(
    obstacles: &WalkObstacles,
    walk: &Walk,
    from: PointNm,
    to: PointNm,
    window: RectNm,
) -> Option<Vec<PointNm>> {
    let step = walk.step;
    if step <= 0 {
        return None;
    }
    let moves: &[(i64, i64)] = if walk.rule.mode == CornerMode::Ortho90 {
        &MOVES[..4]
    } else {
        &MOVES
    };
    let point = |(i, j): (i64, i64)| PointNm::new(from.x + i * step, from.y + j * step);
    let diagonal = (step as f64 * std::f64::consts::SQRT_2).round() as i64;
    let ortho = walk.rule.mode == CornerMode::Ortho90;
    let estimate = |p: PointNm| {
        let (dx, dy) = ((to.x - p.x).abs(), (to.y - p.y).abs());
        if ortho {
            dx + dy
        } else {
            let (long, short) = (dx.max(dy), dx.min(dy));
            long - short + (short as f64 * std::f64::consts::SQRT_2) as i64
        }
    };
    // In a 45° mode a corner turns 45° at most (#2372).
    let max_45 = matches!(
        walk.rule.mode,
        CornerMode::Angle45Start | CornerMode::Angle45End
    );
    // In non-45° modes, collapse heading out of the state key to cut state
    // count 4×/8× (a bounded approximation under `turn = step / 2`).
    let key = |i: i64, j: i64, dir: u8| -> State { (i, j, if max_45 { dir } else { 0 }) };
    let start: State = key(0, 0, START);
    let mut visited: FastMap<State, Node> = FastMap::default();
    visited.insert(
        start,
        Node {
            cost: 0,
            parent: None,
            dir: START,
        },
    );
    let mut edge_clear: FastMap<EdgeKey, bool> = FastMap::default();
    // Break equal-`f` ties by largest `g` (smallest `h`, closest to target)
    // so open plateaus expand toward the goal instead of BFS-style from start.
    let mut open = BinaryHeap::from([Reverse((estimate(from), Reverse(0_i64), start))]);
    let mut expanded = 0_usize;
    let mut nearest = i64::MAX;
    while let Some(Reverse((_, Reverse(cost), state))) = open.pop() {
        let Some(&node) = visited.get(&state) else {
            continue;
        };
        if cost > node.cost {
            continue;
        }
        expanded += 1;
        if expanded > walk.budget {
            return None;
        }
        let here_ij = (state.0, state.1);
        let here = point(here_ij);
        // Joining the target costs a few clearance checks: try it from a
        // point no farther than any tried yet, and now and then otherwise.
        let left = estimate(here);
        let try_join = left <= nearest || expanded.is_multiple_of(JOIN_EVERY);
        nearest = nearest.min(left);
        if state != start
            && try_join
            && let Some(tail) = direct(walk.rule, here, to, |a, b| obstacles.is_clear(a, b))
            && (!max_45 || joins_45_at_most(MOVES[usize::from(node.dir)], here, &tail))
        {
            let mut path: Vec<PointNm> = trace(&visited, state).into_iter().map(point).collect();
            path.extend(tail.into_iter().skip(1));
            return Some(path);
        }
        for (index, &(dx, dy)) in moves.iter().enumerate() {
            let dir = index as u8;
            let there_ij = (state.0 + dx, state.1 + dy);
            let next: State = key(there_ij.0, there_ij.1, dir);
            let there = point(there_ij);
            if !window.contains_point(there) {
                continue;
            }
            if max_45
                && node.dir != START
                && !turns_45_at_most(MOVES[usize::from(node.dir)], (dx, dy))
            {
                continue;
            }
            let length = if dx != 0 && dy != 0 { diagonal } else { step };
            let turn = if node.dir != START && node.dir != dir {
                step / 2
            } else {
                0
            };
            let next_cost = cost + length + turn;
            if visited.get(&next).is_some_and(|held| held.cost <= next_cost) {
                continue;
            }
            let ek = edge_key(here_ij, there_ij);
            let clear = match edge_clear.get(&ek) {
                Some(&cached) => cached,
                None => {
                    let ok = obstacles.is_clear(here, there);
                    edge_clear.insert(ek, ok);
                    ok
                }
            };
            if !clear {
                continue;
            }
            visited.insert(
                next,
                Node {
                    cost: next_cost,
                    parent: Some(state),
                    dir,
                },
            );
            open.push(Reverse((
                next_cost + estimate(there),
                Reverse(next_cost),
                next,
            )));
        }
    }
    None
}

/// Whether a run going `along` (a lattice move) may turn into `next`: by
/// 45° at most, which for the lattice's eight directions is a positive dot
/// product.
fn turns_45_at_most(along: (i64, i64), next: (i64, i64)) -> bool {
    along.0 * next.0 + along.1 * next.1 > 0
}

/// Whether the path `tail` (starting at `here`) leaves `here` turning 45°
/// at most from a run going `along`. Uses exact integer vector angle
/// (`dot > 0 && 2 * dot^2 >= |along|^2 * |d|^2`) rather than `signum()` so
/// near-axis legs produced by `LEG_TOLERANCE_MM` are classified accurately.
pub(super) fn joins_45_at_most(along: (i64, i64), here: PointNm, tail: &[PointNm]) -> bool {
    tail.get(1).is_none_or(|&next| {
        let d = next.minus(here);
        if d == PointNm::ORIGIN {
            return true;
        }
        let (ax, ay) = (i128::from(along.0), i128::from(along.1));
        let (dx, dy) = (i128::from(d.x), i128::from(d.y));
        let dot = ax * dx + ay * dy;
        if dot <= 0 {
            return false;
        }
        let len_a_sq = ax * ax + ay * ay;
        let len_d_sq = dx * dx + dy * dy;
        2 * dot * dot >= len_a_sq * len_d_sq
    })
}

/// The lattice points from the anchor to `state`.
fn trace(visited: &FastMap<State, Node>, mut state: State) -> Vec<(i64, i64)> {
    let mut cells = vec![(state.0, state.1)];
    while let Some(previous) = visited.get(&state).and_then(|n| n.parent) {
        cells.push((previous.0, previous.1));
        state = previous;
    }
    cells.reverse();
    cells
}

/// The path without repeated points or corners on a straight run. A run
/// merged this way covers exactly the copper of its parts, so it stays
/// clear.
pub(super) fn merge_straight(points: Vec<PointNm>) -> Vec<PointNm> {
    let mut out: Vec<PointNm> = Vec::with_capacity(points.len());
    for p in points {
        if out.last() == Some(&p) {
            continue;
        }
        if let [.., a, b] = out[..] {
            let (ab, bp) = (b.minus(a), p.minus(b));
            if ab.cross(bp) == 0 && ab.dot(bp) > 0 {
                out.pop();
            }
        }
        out.push(p);
    }
    out
}

/// Each corner joined straight to the farthest later one it reaches clear.
fn pull_taut(obstacles: &WalkObstacles, points: Vec<PointNm>) -> Vec<PointNm> {
    let mut out = Vec::with_capacity(points.len());
    let mut i = 0;
    out.extend(points.first().copied());
    while i + 1 < points.len() {
        let mut j = points.len() - 1;
        while j > i + 1 && !obstacles.is_clear(points[i], points[j]) {
            j -= 1;
        }
        out.push(points[j]);
        i = j;
    }
    out
}
