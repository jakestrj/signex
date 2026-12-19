//! Connected-object selection for non-copper PCB primitives (arcs, lines,
//! non-copper tracks) on the same layer: Altium-style `Tab` expansion over
//! board outlines, silkscreen contours, and mechanical drawings.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use rstar::{AABB, RTree, RTreeObject};
use signex_types::format::parse_pcb_layer;
use signex_types::pcb::PcbBoard;
use signex_types::pcb_graphic::BoardGraphicKind;
use signex_types::pcb_layer::PcbLayer;

use crate::copper::layer_mask;
use crate::free::{arc_is_copper, arc_shapes};
use crate::graphic::board_graphic_placement;
use crate::graphic_index::graphic_strokes;
use crate::index::{ItemRef, track_shape};
use crate::pick_filter::PickKind;
use crate::rect::RectNm;
use crate::shape::Shape;

/// Endpoint touch tolerance in nm (1 µm), matching schematic connectivity and
/// absorbing integer-nm rounding on arc chord endpoints.
const TOUCH_TOLERANCE_NM: i64 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LayerKey {
    Known(PcbLayer),
    Raw(String),
}

impl LayerKey {
    fn of(layer: &str) -> Self {
        match parse_pcb_layer(layer) {
            Some(known) => Self::Known(known),
            None => Self::Raw(layer.trim().to_ascii_lowercase()),
        }
    }
}

struct StrokeNode {
    item: ItemRef,
    layer: LayerKey,
    shapes: Vec<Shape>,
    bounds: RectNm,
}

struct StrokeBox {
    index: usize,
    envelope: AABB<[i128; 2]>,
}

impl StrokeBox {
    fn new(index: usize, bounds: &RectNm) -> Self {
        let pad = i128::from(TOUCH_TOLERANCE_NM);
        Self {
            index,
            envelope: AABB::from_corners(
                [
                    i128::from(bounds.min.x) - pad,
                    i128::from(bounds.min.y) - pad,
                ],
                [
                    i128::from(bounds.max.x) + pad,
                    i128::from(bounds.max.y) + pad,
                ],
            ),
        }
    }
}

impl RTreeObject for StrokeBox {
    type Envelope = AABB<[i128; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.envelope
    }
}

/// Connected same-layer geometric stroke primitives (`BoardGraphic` lines/arcs,
/// non-copper `TrackArc`s, and non-copper `Segment`s) reachable from `seeds`.
///
/// Returns an empty vector if none of `seeds` is an eligible primitive.
pub fn connected_layer_primitives(board: &PcbBoard, seeds: &[ItemRef]) -> Vec<ItemRef> {
    let target_layers: HashSet<LayerKey> = seeds
        .iter()
        .filter_map(|&item| seed_layer(board, item))
        .collect();
    if target_layers.is_empty() {
        return Vec::new();
    }

    let mut nodes = Vec::new();
    for seg in &board.segments {
        if layer_mask(std::iter::once(seg.layer.as_str())) != 0 {
            continue;
        }
        let layer = LayerKey::of(&seg.layer);
        if !target_layers.contains(&layer) {
            continue;
        }
        if let Ok(shape) = track_shape(seg) {
            let bounds = shape.aabb();
            nodes.push(StrokeNode {
                item: ItemRef::Track(seg.uuid),
                layer,
                shapes: vec![shape],
                bounds,
            });
        }
    }
    for arc in &board.free.arcs {
        if arc_is_copper(arc) {
            continue;
        }
        let layer = LayerKey::of(&arc.layer);
        if !target_layers.contains(&layer) {
            continue;
        }
        if let Ok(shapes) = arc_shapes(arc)
            && let Some(bounds) = shapes.iter().map(Shape::aabb).reduce(|a, b| a.union(&b))
        {
            nodes.push(StrokeNode {
                item: ItemRef::Arc(arc.uuid),
                layer,
                shapes,
                bounds,
            });
        }
    }
    for graphic in &board.graphics {
        let Some(kind) = graphic.kind() else {
            continue;
        };
        if !matches!(kind, BoardGraphicKind::Line | BoardGraphicKind::Arc) {
            continue;
        }
        let layer = LayerKey::of(&graphic.layer);
        if !target_layers.contains(&layer) {
            continue;
        }
        let Ok(Some(placed)) = board_graphic_placement(graphic) else {
            continue;
        };
        let shapes = graphic_strokes(&placed);
        if let Some(bounds) = shapes.iter().map(Shape::aabb).reduce(|a, b| a.union(&b)) {
            nodes.push(StrokeNode {
                item: ItemRef::Graphic {
                    graphic: graphic.uuid,
                    kind: PickKind::of_graphic(kind),
                },
                layer,
                shapes,
                bounds,
            });
        }
    }

    let by_item: BTreeMap<ItemRef, usize> =
        nodes.iter().enumerate().map(|(i, n)| (n.item, i)).collect();

    let boxes: Vec<StrokeBox> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| StrokeBox::new(i, &n.bounds))
        .collect();
    let envelopes: Vec<AABB<[i128; 2]>> = boxes.iter().map(|b| b.envelope).collect();
    let tree = RTree::bulk_load(boxes);

    let mut visited = vec![false; nodes.len()];
    let mut queue = VecDeque::new();
    for &seed in seeds {
        if let Some(&idx) = by_item.get(&seed)
            && !visited[idx]
        {
            visited[idx] = true;
            queue.push_back(idx);
        }
    }

    let mut result = BTreeSet::new();
    while let Some(u) = queue.pop_front() {
        result.insert(nodes[u].item);
        for other in tree.locate_in_envelope_intersecting(&envelopes[u]) {
            let v = other.index;
            if visited[v] || nodes[u].layer != nodes[v].layer {
                continue;
            }
            if strokes_touch(&nodes[u], &nodes[v]) {
                visited[v] = true;
                queue.push_back(v);
            }
        }
    }
    result.into_iter().collect()
}

fn seed_layer(board: &PcbBoard, item: ItemRef) -> Option<LayerKey> {
    match item {
        ItemRef::Track(id) => board
            .segments
            .iter()
            .find(|s| s.uuid == id && layer_mask(std::iter::once(s.layer.as_str())) == 0)
            .map(|s| LayerKey::of(&s.layer)),
        ItemRef::Arc(id) => board
            .free
            .arcs
            .iter()
            .find(|a| a.uuid == id && !arc_is_copper(a))
            .map(|a| LayerKey::of(&a.layer)),
        ItemRef::Graphic { graphic, .. } => board
            .graphics
            .iter()
            .find(|g| g.uuid == graphic)
            .filter(|g| {
                matches!(
                    g.kind(),
                    Some(BoardGraphicKind::Line | BoardGraphicKind::Arc)
                )
            })
            .map(|g| LayerKey::of(&g.layer)),
        _ => None,
    }
}

fn strokes_touch(a: &StrokeNode, b: &StrokeNode) -> bool {
    a.shapes.iter().any(|sa| {
        b.shapes
            .iter()
            .any(|sb| sa.separation(sb).distance_nm() <= TOUCH_TOLERANCE_NM)
    })
}
