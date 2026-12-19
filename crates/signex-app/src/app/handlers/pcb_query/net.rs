//! Select Net and Highlight Net on a board (#2403, #2405): the net named
//! by a Net Inspector row, else the net of the selection, else of what is
//! under the cursor. Select puts its tracks, vias, pads, copper arcs, free
//! pads and drawn areas in the selection; Highlight draws its copper bright
//! (#2440) until it is pressed again for the same net or Esc is pressed.
//! Neither edits the board.

use pcb_geom::Shape;
use signex_i18n::{ids, t};
use signex_types::pcb::PcbBoard;

use crate::app::state::pcb_query::BoardNetHighlight;
use crate::app::{BoardNetMsg, Signex};

fn net_name(board: &PcbBoard, net: u32) -> String {
    board
        .nets
        .iter()
        .find(|def| def.number == net)
        .map_or_else(|| net.to_string(), |def| def.name.clone())
}

impl Signex {
    pub(crate) fn handle_board_net(&mut self, event: BoardNetMsg) {
        match event {
            BoardNetMsg::SelectRequested(name) => self.select_board_net(name.as_deref()),
            BoardNetMsg::HighlightRequested(name) => self.highlight_board_net(name.as_deref()),
            BoardNetMsg::ClearRequested => {
                if self.clear_board_net_highlight() {
                    self.refresh_pcb_highlight();
                }
            }
            BoardNetMsg::SelectConnectedCopperRequested => {
                self.select_connected_copper(false);
            }
            BoardNetMsg::SelectPhysicalConnectionRequested => {
                self.select_connected_copper(true);
            }
            BoardNetMsg::ToggleRatsnestRequested => {
                if let Some((net, _)) = self.board_net_target(None)
                    && let Some(path) = self.active_tab_path()
                {
                    self.interaction_state.pcb_ratsnest.toggle_net(&path, net);
                    self.sync_pcb_canvas_from_visible_board();
                    self.refresh_panel_ctx();
                }
            }
        }
    }

    /// Select connected routed copper (`include_pads = false`) or physical
    /// connection including endpoint pads (`include_pads = true`) starting from
    /// the current selection (or hovered item when nothing is selected).
    pub(crate) fn select_connected_copper(&mut self, include_pads: bool) {
        let seeds: Vec<pcb_geom::ItemRef> = self
            .with_pcb_selection(|sel, _| {
                let mut items: Vec<_> = sel.selection().items().collect();
                if items.is_empty()
                    && let Some(hover) = sel.hover()
                {
                    items.push(hover);
                }
                items
            })
            .unwrap_or_default();
        if seeds.is_empty() {
            return;
        }
        let Some(found) = self.active_pcb().map(|board| {
            if include_pads {
                pcb_geom::physical_connection_items(board, &seeds)
            } else {
                pcb_geom::connected_copper_items(board, &seeds)
            }
        }) else {
            return;
        };
        if !found.is_empty() {
            self.select_pcb_items(&found);
        }
    }

    /// Altium-style `Tab` progressive selection expansion on a PCB when no tool
    /// is armed: selected track/arc -> contiguous same-layer trace chain (or
    /// connected same-layer non-copper arcs/lines) -> physical connection
    /// (pad-to-pad across vias, including un-netted copper) -> entire net.
    pub(crate) fn expand_pcb_selection_tab(&mut self) -> bool {
        if !self.has_active_pcb()
            || self.own_board_tool().is_some()
            || self.own_board_measure().is_some()
            || self.has_own_pcb_carry()
            || self.interaction_state.pcb_canvas.is_marqueeing()
            || self.interaction_state.pcb_guide_place.is_some()
            || self.interaction_state.pcb_origin_place.is_some()
            || self.interaction_state.pcb_arrange_box.is_some()
            || self.interaction_state.pcb_primitive.net_pick.is_some()
        {
            return false;
        }
        let Some((current, selectable)) = self.with_pcb_selection(|sel, board| {
            let items: Vec<pcb_geom::ItemRef> = sel.selection().items().collect();
            let selectable = if items.is_empty() {
                std::collections::HashSet::new()
            } else {
                sel.selectable_set(board)
            };
            (items, selectable)
        }) else {
            return false;
        };
        if current.is_empty() {
            return false;
        }
        let current_set: std::collections::BTreeSet<pcb_geom::ItemRef> =
            current.iter().copied().collect();
        let expands = |candidate: Vec<pcb_geom::ItemRef>| -> Option<Vec<pcb_geom::ItemRef>> {
            let visible: std::collections::BTreeSet<pcb_geom::ItemRef> = candidate
                .into_iter()
                .filter(|item| selectable.contains(item))
                .collect();
            if visible.len() > current_set.len()
                && current_set.iter().all(|item| visible.contains(item))
            {
                Some(visible.into_iter().collect())
            } else {
                None
            }
        };
        let next = self.active_pcb().and_then(|board| {
            // Stage 1 -> 2: single track/arc expands to its contiguous
            // same-layer trace chain, or connected same-layer non-copper
            // arcs/lines.
            if current.len() == 1 {
                if let Some(items) = expands(pcb_geom::trace_chain_items(board, current[0])) {
                    return Some(items);
                }
                if let Some(items) = expands(pcb_geom::connected_layer_primitives(board, &current))
                {
                    return Some(items);
                }
            }
            // Stage 2 -> 3: expand to physical connection (pad-to-pad across
            // vias, including un-netted copper) or connected same-layer
            // non-copper primitives.
            if let Some(items) = expands(pcb_geom::physical_connection_items(board, &current)) {
                return Some(items);
            }
            if let Some(items) = expands(pcb_geom::connected_layer_primitives(board, &current)) {
                return Some(items);
            }
            // Stage 3 -> 4: expand to all members of the net(s).
            let mut net_all = std::collections::BTreeSet::new();
            for &item in &current {
                if let Some(net) = pcb_geom::item_net(board, item).filter(|&n| n != 0) {
                    net_all.extend(pcb_geom::net_members(board, net));
                }
            }
            expands(net_all.into_iter().collect())
        });
        if let Some(items) = next {
            self.select_pcb_items(&items);
            return true;
        }
        false
    }

    /// The net an action is for, with its name; says why in the Messages
    /// panel when there is none.
    fn board_net_target(&mut self, named: Option<&str>) -> Option<(u32, String)> {
        let i18n = self.ui_state.i18n.clone();
        let found = match named {
            Some(name) => {
                let found = self
                    .active_pcb()
                    .and_then(|board| pcb_geom::net_named(board, name));
                if found.is_none() {
                    let line = t!(i18n, ids::BOARD_NET_UNKNOWN, "net" => name);
                    crate::diagnostics::log_info(line.into_string());
                    return None;
                }
                found
            }
            None => self
                .with_pcb_selection(|sel, board| {
                    sel.selection()
                        .items()
                        .chain(sel.hover())
                        .find_map(|item| pcb_geom::item_net(board, item))
                })
                .flatten(),
        };
        let Some(net) = found else {
            crate::diagnostics::log_info(t!(i18n, ids::BOARD_NET_NOTHING).into_string());
            return None;
        };
        let name = self.active_pcb().map(|board| net_name(board, net))?;
        Some((net, name))
    }

    /// Select Net: select every member of the net.
    pub(crate) fn select_board_net(&mut self, named: Option<&str>) {
        let Some((net, name)) = self.board_net_target(named) else {
            return;
        };
        let Some(items) = self
            .active_pcb()
            .map(|board| pcb_geom::net_members(board, net))
        else {
            return;
        };
        self.select_pcb_items(&items);
        let line = t!(
            self.ui_state.i18n,
            ids::BOARD_NET_SELECTED,
            "net" => name.as_str(),
            "count" => items.len()
        );
        crate::diagnostics::log_info(line.into_string());
    }

    /// Highlight Net: draw the net bright, or no longer when it already is.
    pub(crate) fn highlight_board_net(&mut self, named: Option<&str>) {
        let Some(path) = self.active_tab_path().filter(|_| self.has_active_pcb()) else {
            return;
        };
        let Some((net, name)) = self.board_net_target(named) else {
            return;
        };
        let highlight = BoardNetHighlight {
            path,
            net,
            name: name.clone(),
        };
        let lit = self
            .interaction_state
            .pcb_query
            .set_single_persistent(highlight);
        let id = if lit {
            ids::BOARD_NET_HIGHLIGHTED
        } else {
            ids::BOARD_NET_UNHIGHLIGHTED
        };
        let line = t!(self.ui_state.i18n, id, "net" => name.as_str());
        crate::diagnostics::log_info(line.into_string());
        self.refresh_pcb_highlight();
    }

    /// `Shift` pressed/released over the PCB canvas: enter or leave momentary
    /// live same-net hover highlight.
    pub(crate) fn handle_shift_hover_changed(
        &mut self,
        held: bool,
        at: Option<signex_types::pcb::Point>,
        tolerance_mm: f64,
    ) {
        let changed = self.interaction_state.pcb_query.shift_hover_active != held;
        self.interaction_state.pcb_query.shift_hover_active = held;
        if !held {
            let had_hover = self
                .interaction_state
                .pcb_query
                .hover_net_highlight
                .take()
                .is_some();
            if had_hover || changed {
                self.refresh_pcb_highlight();
            }
            return;
        }
        if let Some(at) = at {
            self.update_shift_hover_at(at, tolerance_mm);
        } else if changed {
            self.refresh_pcb_highlight();
        }
    }

    /// While `Shift` is held over the PCB canvas, highlight the net under `at`
    /// without altering persistent highlights or selection.
    pub(crate) fn update_shift_hover_at(
        &mut self,
        at: signex_types::pcb::Point,
        tolerance_mm: f64,
    ) {
        if !self.interaction_state.pcb_query.shift_hover_active {
            return;
        }
        if self.interaction_state.pcb_canvas.is_marqueeing()
            || self.interaction_state.pcb_canvas.is_carrying()
        {
            if self
                .interaction_state
                .pcb_query
                .hover_net_highlight
                .take()
                .is_some()
            {
                self.refresh_pcb_highlight();
            }
            return;
        }
        let Some(path) = self.active_tab_path().filter(|_| self.has_active_pcb()) else {
            return;
        };
        let next = self
            .with_pcb_selection(|sel, board| {
                let net = sel.net_at(board, at, tolerance_mm)?;
                Some(BoardNetHighlight {
                    path: path.clone(),
                    net,
                    name: net_name(board, net),
                })
            })
            .flatten();
        if self.interaction_state.pcb_query.hover_net_highlight != next {
            self.interaction_state.pcb_query.hover_net_highlight = next;
            self.refresh_pcb_highlight();
        }
    }

    /// `Alt+Click` (single) or `Alt+Shift+Click` (`multi: true`) on a PCB:
    /// persistently toggle the net under `at`; plain `Alt+Click` on empty space
    /// clears persistent net highlights.
    pub(crate) fn handle_net_highlight_click(
        &mut self,
        at: signex_types::pcb::Point,
        tolerance_mm: f64,
        multi: bool,
    ) {
        let Some(path) = self.active_tab_path().filter(|_| self.has_active_pcb()) else {
            return;
        };
        let hit = self
            .with_pcb_selection(|sel, board| {
                let net = sel.net_at(board, at, tolerance_mm)?;
                Some((net, net_name(board, net)))
            })
            .flatten();
        let Some((net, name)) = hit else {
            if !multi && self.clear_board_net_highlight() {
                self.refresh_pcb_highlight();
            }
            return;
        };
        let highlight = BoardNetHighlight {
            path,
            net,
            name: name.clone(),
        };
        let lit = if multi {
            self.interaction_state
                .pcb_query
                .toggle_multi_persistent(highlight)
        } else {
            self.interaction_state
                .pcb_query
                .set_single_persistent(highlight)
        };
        let id = if lit {
            ids::BOARD_NET_HIGHLIGHTED
        } else {
            ids::BOARD_NET_UNHIGHLIGHTED
        };
        let line = t!(self.ui_state.i18n, id, "net" => name.as_str());
        crate::diagnostics::log_info(line.into_string());
        self.refresh_pcb_highlight();
    }

    /// Esc or Clear Net Highlight on a board: drop all persistent net
    /// highlights of the board in view. Whether any were cleared; the caller
    /// repaints the board.
    pub(crate) fn clear_board_net_highlight(&mut self) -> bool {
        let Some(path) = self.active_tab_path() else {
            return false;
        };
        let cleared = self.interaction_state.pcb_query.clear_persistent_for(&path);
        if cleared.is_empty() {
            return false;
        }
        for name in cleared {
            let line = t!(self.ui_state.i18n, ids::BOARD_NET_UNHIGHLIGHTED, "net" => name.as_str());
            crate::diagnostics::log_info(line.into_string());
        }
        true
    }

    /// The copper the canvas of the board in view draws bright, cached per
    /// `(board_path, board_revision, active_nets)` so hovers and repaints are
    /// zero-copy `Arc` clones instead of re-scanning the board.
    pub(crate) fn board_net_shapes(&mut self) -> std::sync::Arc<[Shape]> {
        let Some(path) = self.active_tab_path() else {
            return std::sync::Arc::from([]);
        };
        let query = &self.interaction_state.pcb_query;
        let nets = if let Some(hover_net) = query.hover_net_for(&path) {
            vec![hover_net]
        } else {
            query.persistent_nets_for(&path)
        };
        if nets.is_empty() {
            return std::sync::Arc::from([]);
        }
        let revision = self
            .document_state
            .pcb_revisions
            .get(&path)
            .copied()
            .unwrap_or(0);
        if let Some(((cached_path, cached_rev, cached_nets), cached_shapes)) =
            self.interaction_state.pcb_query.net_shapes_cache.0.as_ref()
            && *cached_path == path
            && *cached_rev == revision
            && *cached_nets == nets
        {
            return std::sync::Arc::clone(cached_shapes);
        }
        let Some(board) = self.document_state.pcb_board(&path) else {
            return std::sync::Arc::from([]);
        };
        let mut shapes = Vec::new();
        for &net in &nets {
            shapes.extend(pcb_geom::net_copper(board, net));
        }
        let shared: std::sync::Arc<[Shape]> = shapes.into();
        self.interaction_state.pcb_query.net_shapes_cache.0 =
            Some(((path, revision, nets), std::sync::Arc::clone(&shared)));
        shared
    }
}
