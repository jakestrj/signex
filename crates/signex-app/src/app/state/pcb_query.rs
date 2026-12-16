//! What the board's Measure tool and net highlight hold (#2403).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use pcb_geom::{ItemRef, Shape, Span};
use signex_types::pcb::Point;

/// Cached copper shapes for the highlighted nets of `(board_path, revision, nets)`.
/// Excluded from `PartialEq` so state equality compares logical highlights only.
#[derive(Debug, Clone, Default)]
pub struct NetShapesCache(pub Option<((PathBuf, u64, Vec<u32>), Arc<[Shape]>)>);

impl PartialEq for NetShapesCache {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// The board Measure tool and the highlighted board net.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PcbQueryState {
    /// Measure, armed on one board in one window.
    pub measure: Option<BoardMeasure>,
    /// The primary net the board shows bright (persistent highlight).
    pub net_highlight: Option<BoardNetHighlight>,
    /// Additional persistently highlighted nets (`Alt+Shift+Click`).
    pub extra_net_highlights: Vec<BoardNetHighlight>,
    /// Momentary net highlighted while holding `Shift` and hovering copper.
    pub hover_net_highlight: Option<BoardNetHighlight>,
    /// Whether `Shift` (alone) is currently held over the PCB canvas.
    pub shift_hover_active: bool,
    /// Memoized `pcb_geom::net_copper` shapes for the active highlighted nets.
    pub net_shapes_cache: NetShapesCache,
}

impl PcbQueryState {
    /// Persistently highlighted nets for `path`, sorted and deduplicated.
    pub fn persistent_nets_for(&self, path: &Path) -> Vec<u32> {
        let mut nets: Vec<u32> = self
            .net_highlight
            .iter()
            .chain(&self.extra_net_highlights)
            .filter(|h| h.path == path)
            .map(|h| h.net)
            .collect();
        nets.sort_unstable();
        nets.dedup();
        nets
    }

    /// The momentary `Shift+Hover` net for `path`, if active.
    pub fn hover_net_for(&self, path: &Path) -> Option<u32> {
        self.shift_hover_active
            .then_some(self.hover_net_highlight.as_ref())
            .flatten()
            .filter(|h| h.path == path)
            .map(|h| h.net)
    }

    /// Clear all persistent highlights for `path`, returning their names.
    pub fn clear_persistent_for(&mut self, path: &Path) -> Vec<String> {
        let mut cleared = Vec::new();
        if let Some(h) = self.net_highlight.take_if(|h| h.path == path) {
            cleared.push(h.name);
        }
        let mut kept = Vec::new();
        for h in self.extra_net_highlights.drain(..) {
            if h.path == path {
                cleared.push(h.name);
            } else {
                kept.push(h);
            }
        }
        self.extra_net_highlights = kept;
        cleared
    }

    /// Replace persistent highlights on `highlight.path` with `highlight`, or
    /// clear it if it is already the sole persistent highlight there.
    /// Returns `true` if now highlighted, `false` if cleared.
    pub fn set_single_persistent(&mut self, highlight: BoardNetHighlight) -> bool {
        let path = highlight.path.as_path();
        let has_extras = self.extra_net_highlights.iter().any(|h| h.path == path);
        let is_sole = !has_extras
            && self
                .net_highlight
                .as_ref()
                .is_some_and(|h| h.path == path && h.net == highlight.net);
        if is_sole {
            self.net_highlight = None;
            false
        } else {
            self.clear_persistent_for(path);
            self.net_highlight = Some(highlight);
            true
        }
    }

    /// Toggle `highlight` in the persistent multi-net set (`Alt+Shift+Click`).
    /// Returns `true` if added, `false` if removed.
    pub fn toggle_multi_persistent(&mut self, highlight: BoardNetHighlight) -> bool {
        let path = highlight.path.clone();
        let net = highlight.net;
        if self
            .net_highlight
            .as_ref()
            .is_some_and(|h| h.path == path && h.net == net)
        {
            self.net_highlight = None;
            if let Some(pos) = self
                .extra_net_highlights
                .iter()
                .position(|h| h.path == path)
            {
                self.net_highlight = Some(self.extra_net_highlights.remove(pos));
            }
            return false;
        }
        if let Some(pos) = self
            .extra_net_highlights
            .iter()
            .position(|h| h.path == path && h.net == net)
        {
            self.extra_net_highlights.remove(pos);
            return false;
        }
        if self.net_highlight.as_ref().is_none_or(|h| h.path != path) {
            self.extra_net_highlights.retain(|h| h.path == path);
            self.net_highlight = Some(highlight);
        } else {
            self.extra_net_highlights.push(highlight);
        }
        true
    }
}

/// Measure armed on a board: the first click once it has one, and the last
/// measurement until the next first click.
#[derive(Debug, Clone, PartialEq)]
pub struct BoardMeasure {
    pub path: PathBuf,
    /// The undocked window it was armed in (`None`: the main window).
    pub window: Option<iced::window::Id>,
    pub first: Option<MeasureMark>,
    /// Where the pointer is after the first click, snapped: the ruler's
    /// other end until the second click.
    pub cursor: Option<Point>,
    pub result: Option<BoardMeasurement>,
}

impl BoardMeasure {
    /// Whether the tool belongs to the board at `path` shown in `window`.
    pub fn is_for(&self, path: Option<&Path>, window: Option<iced::window::Id>) -> bool {
        path == Some(self.path.as_path()) && window == self.window
    }
}

/// One Measure click: the snapped point, and the object under it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasureMark {
    pub at: Point,
    pub item: Option<ItemRef>,
}

/// What two Measure clicks read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoardMeasurement {
    /// From the first point to the second.
    pub span: Span,
    /// Edge to edge, when both clicks landed on an object.
    pub gap: Option<Span>,
}

/// A board net drawn bright.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardNetHighlight {
    pub path: PathBuf,
    pub net: u32,
    pub name: String,
}
