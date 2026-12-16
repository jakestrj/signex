//! Board edits, undo and redo as the app runs them (#661 slice 7).
//!
//! This is the board's mutation gateway, as `mutation_gateway.rs` is the
//! sheet's: no handler writes to a `PcbBoard`, every edit is a
//! `BoardCommand` run by the board's engine (`state/pcb_edit.rs`), and this
//! file repaints what showed the old board.

use std::path::Path;

use pcb_geom::PourDirty;
use signex_engine::pcb::{BoardCommand, BoardItem, BoardItemId, BoardPatch, BoardPatchKind};
use signex_renderer::pcb::PcbSnapshot;
use signex_types::pcb::PcbBoard;
use signex_types::pcb_free::free_pad_frame;

use crate::app::Signex;
use crate::app::document_lease::step_kind;
use crate::app::state::pcb_edit::{BoardEditError, CheckedStep};
use crate::extension::EditKind;

impl Signex {
    /// Run `commands` on the board at `path` as one undo step, all or
    /// nothing. With `checked`, the step is labelled and refused when the board
    /// moved past the revision it was built from.
    pub fn execute_board_commands(
        &mut self,
        path: &Path,
        commands: Vec<BoardCommand>,
        checked: Option<CheckedStep<'_>>,
    ) -> Result<Vec<BoardPatch>, BoardEditError> {
        self.execute_board_commands_then(path, commands, checked, |_| {})
    }

    /// [`Self::execute_board_commands`], running `before_repaint` right after
    /// the edit commits and before [`Self::after_board_change`] rebuilds the
    /// canvas. Callers that end an active route on land use this so the canvas
    /// paints the settled state once instead of twice.
    pub(crate) fn execute_board_commands_then(
        &mut self,
        path: &Path,
        commands: Vec<BoardCommand>,
        checked: Option<CheckedStep<'_>>,
        before_repaint: impl FnOnce(&mut Self),
    ) -> Result<Vec<BoardPatch>, BoardEditError> {
        if let Some(line) = self.refuse_if_leased(path, EditKind::Edit) {
            self.ui_state.command_replay.forget_board_marks();
            return Err(BoardEditError::Leased(line));
        }
        let from_rev = self.document_state.pcb_revisions.get(path).copied();
        let dirty = self
            .document_state
            .pcb_board(path)
            .and_then(|board| pour_dirty_for_commands(board, &commands));
        let recorded = self.board_edit_to_record(path, &commands);
        let patches = match self.document_state.execute_board(path, commands, checked) {
            Ok(patches) => patches,
            Err(error) => {
                self.ui_state.command_replay.forget_board_marks();
                return Err(error);
            }
        };
        if patches.is_empty() {
            self.ui_state.command_replay.forget_board_marks();
        } else {
            self.record_pour_dirty(path, from_rev, dirty, &patches);
            before_repaint(self);
            self.after_board_change(path);
            if let Some(record) = recorded {
                self.note_board_edit(path, record);
            }
        }
        Ok(patches)
    }

    /// [`Self::execute_board_commands`] as a step of undo group `group`.
    pub(crate) fn execute_board_commands_grouped(
        &mut self,
        path: &Path,
        commands: Vec<BoardCommand>,
        step: CheckedStep<'_>,
        group: signex_engine::UndoGroupId,
    ) -> Result<Vec<BoardPatch>, BoardEditError> {
        if let Some(line) = self.refuse_if_leased(path, EditKind::Edit) {
            return Err(BoardEditError::Leased(line));
        }
        let from_rev = self.document_state.pcb_revisions.get(path).copied();
        let dirty = self
            .document_state
            .pcb_board(path)
            .and_then(|board| pour_dirty_for_commands(board, &commands));
        let patches = self
            .document_state
            .execute_board_grouped(path, commands, step, group)?;
        if !patches.is_empty() {
            self.record_pour_dirty(path, from_rev, dirty, &patches);
            self.after_board_change(path);
        }
        Ok(patches)
    }

    fn record_pour_dirty(
        &mut self,
        path: &Path,
        from_rev: Option<u64>,
        dirty: Option<PourDirty>,
        patches: &[BoardPatch],
    ) {
        let to_rev = self.document_state.pcb_revisions.get(path).copied();
        let after = self.document_state.pcb_board(path);
        if let (Some(from), Some(to), Some(after), Some(mut dirty)) =
            (from_rev, to_rev, after, dirty)
            && apply_post_patches_to_dirty(after, patches, &mut dirty)
        {
            self.interaction_state
                .pcb_ratsnest
                .note_pour_dirty(path, from, to, dirty);
        } else {
            self.interaction_state.pcb_ratsnest.clear_pour_dirty();
        }
    }

    /// One undo (`undo`) or redo of the board at `path`. Whether it moved; a
    /// refusal is logged and reads as not moved. A step of an undo group
    /// moves with the sheet steps of that group (#2366).
    pub(crate) fn step_board_history(&mut self, path: &Path, undo: bool) -> bool {
        let group = self.document_state.board_engine(path).and_then(|engine| {
            if undo {
                engine.next_undo_group()
            } else {
                engine.next_redo_group()
            }
        });
        if let Some(group) = group.filter(|g| self.document_state.undo_groups.contains_key(g)) {
            return self.step_board_undo_group(group, undo);
        }
        self.step_board_once(path, undo)
    }

    /// One undo or redo of the board at `path` alone.
    pub(crate) fn step_board_once(&mut self, path: &Path, undo: bool) -> bool {
        if self.refuse_if_leased(path, step_kind(undo)).is_some() {
            return false;
        }
        let before = self.drc_waiver_step_start(path);
        let result = if undo {
            self.document_state.undo_board(path)
        } else {
            self.document_state.redo_board(path)
        };
        match result {
            Ok(true) => {
                self.carry_drc_over_waiver_step(path, before);
                self.drop_pcb_footprint_draft_of(path);
                self.interaction_state.pcb_primitive.drop_drafts_of(path);
                self.interaction_state.pcb_ratsnest.clear_pour_dirty();
                self.after_board_change(path);
                true
            }
            Ok(false) => false,
            Err(error) => {
                crate::diagnostics::log_warning(error.to_string());
                false
            }
        }
    }

    /// The board at `path` changed: repaint every window that shows it. The
    /// main window's canvas, ratsnest and pick index follow the revision when
    /// it is the active tab; an undocked window keeps its own camera and
    /// repaints its own selection. This repaints only: it does not touch the
    /// tool or the placement in progress.
    fn after_board_change(&mut self, path: &Path) {
        let polygons = &mut self.document_view.panel_ctx.pcb_panel.polygons;
        polygons.drop_drafts_of(path);
        let active = self.active_tab_path().as_deref() == Some(path);
        if active {
            // Also repaints the undocked windows that show the active tab.
            self.sync_pcb_canvas_from_visible_board();
            let canvas = &mut self.interaction_state.pcb_canvas;
            canvas.clear_bg_cache();
            canvas.clear_content_cache();
            self.sync_panel_ctx_from_visible_document();
            self.refresh_pcb_layers_panel();
            self.document_view.panel_ctx.pcb_nets = self.pcb_nets_summary();
            self.document_view.panel_ctx.layer_stack = self.layer_stack_facts();
            self.refresh_polygon_facts();
            self.document_view.panel_ctx.length_matching = self.length_matching_facts();
        } else {
            self.repaint_undocked_boards(path);
        }
        // The DRC panel says its results are stale as soon as the board
        // changes (#2399).
        self.document_view.panel_ctx.pcb_drc = self.pcb_drc_panel();
        // The undocked windows' selections follow the new geometry too (#2240).
        self.refresh_undocked_pcb_highlights(path);
        // So do the panels of a window showing this board (net table, Layer
        // Stack): each keeps its own context. No-op inside a window's swap,
        // where the branch above already refreshed that window's context.
        self.refresh_window_panel_ctxs(None);
    }

    /// Give each undocked window, and the unfocused tile pane (#2249), that
    /// shows the board at `path` its new geometry.
    pub(crate) fn repaint_undocked_boards(&mut self, path: &Path) {
        let Some(board) = self.document_state.pcb_board(path) else {
            return;
        };
        let snapshot = self.undocked_pcb_snapshot(path, board);
        let board_grid = Some(signex_engine::pcb::placement::grid_step_mm(board));
        let view = self.pcb_layer_view(path);
        let (origin_marker, flipped) = (view.origin_marker_visible(), view.flipped());
        let marks = crate::pcb_canvas::BoardMarks::of(board).shown_in(&view);
        // Each window dims for its own tool or carry (#2514); the tile pane
        // sits in the main window.
        let ids = self
            .interaction_state
            .pcb_canvases
            .keys()
            .map(|id| Some(*id));
        let focused: std::collections::HashMap<Option<iced::window::Id>, PcbSnapshot> = ids
            .chain([None])
            .map(|window| {
                let nets = self.board_focus_nets(path, window);
                (window, self.with_focus_on(snapshot.clone(), &nets))
            })
            .collect();
        let windows = &self.ui_state.windows;
        // Every unfocused pane on the board (#3251).
        let panes = self.interaction_state.tile_panes.board.all_mut(path);
        let canvases = self
            .interaction_state
            .pcb_canvases
            .iter_mut()
            .filter(|(id, _)| {
                matches!(
                    windows.get(id),
                    Some(crate::app::state::WindowKind::UndockedTab { path: shown, .. })
                        if shown == path
                )
            })
            .map(|(id, canvas)| (Some(*id), canvas))
            .chain(panes.map(|canvas| (None, canvas)));
        for (window, canvas) in canvases {
            canvas.set_renderer_snapshot(focused.get(&window).cloned());
            canvas.set_board_grid(board_grid);
            canvas.set_board_marks(marks.clone());
            canvas.set_origin_marker_visible(origin_marker);
            canvas.set_view_flipped(flipped);
            canvas.clear_content_cache();
        }
    }
}

/// Conservatively compute the dirty copper footprint of `commands` applied to
/// `before`. Returns `None` for any board-global, zone, footprint, text, or
/// graphic command so the caller falls back to a full repour.
fn pour_dirty_for_commands(before: &PcbBoard, commands: &[BoardCommand]) -> Option<PourDirty> {
    let mut dirty = PourDirty::default();
    for cmd in commands {
        match cmd {
            BoardCommand::AddItems { items } => {
                for item in items {
                    match item {
                        BoardItem::Segment(s) => dirty.add_segment(s),
                        BoardItem::Via(v) => dirty.add_via(v),
                        BoardItem::Arc(a) => dirty.add_arc(a),
                        BoardItem::Dimension(_) => {}
                        _ => return None,
                    }
                }
            }
            BoardCommand::DeleteItems { items } => {
                for id in items {
                    match id {
                        BoardItemId::Segment(uuid) => {
                            let seg = before.segments.iter().find(|s| s.uuid == *uuid)?;
                            dirty.add_segment(seg);
                        }
                        BoardItemId::Via(uuid) => {
                            let via = before.vias.iter().find(|v| v.uuid == *uuid)?;
                            dirty.add_via(via);
                        }
                        BoardItemId::Arc(uuid) => {
                            let arc = before.free.arcs.iter().find(|a| a.uuid == *uuid)?;
                            dirty.add_arc(arc);
                        }
                        BoardItemId::Dimension(_) => {}
                        _ => return None,
                    }
                }
            }
            BoardCommand::ReplaceItems { items } | BoardCommand::RestoreReplacedItems { items } => {
                for item in items {
                    match item {
                        BoardItem::Segment(new_s) => {
                            let old_s = before.segments.iter().find(|s| s.uuid == new_s.uuid)?;
                            dirty.add_segment(old_s);
                            dirty.add_segment(new_s);
                        }
                        BoardItem::Via(new_v) => {
                            let old_v = before.vias.iter().find(|v| v.uuid == new_v.uuid)?;
                            dirty.add_via(old_v);
                            dirty.add_via(new_v);
                        }
                        BoardItem::Arc(new_a) => {
                            let old_a = before.free.arcs.iter().find(|a| a.uuid == new_a.uuid)?;
                            dirty.add_arc(old_a);
                            dirty.add_arc(new_a);
                        }
                        BoardItem::Dimension(_) => {}
                        _ => return None,
                    }
                }
            }
            BoardCommand::ReplacePads { pads } | BoardCommand::RestoreReplacedPads { pads } => {
                for fp_pad in pads {
                    let fp = before
                        .footprints
                        .iter()
                        .find(|f| f.uuid == fp_pad.footprint)?;
                    let old_pad = fp.pads.iter().find(|p| p.uuid == fp_pad.pad.uuid)?;
                    dirty.add_pad_layers(fp, old_pad);
                    dirty.add_pad_layers(fp, &fp_pad.pad);
                }
            }
            BoardCommand::SetItemsLocked { .. }
            | BoardCommand::SetGridSize { .. }
            | BoardCommand::SetFootprintLocked { .. }
            | BoardCommand::SetFootprintLink { .. }
            | BoardCommand::SetFootprintComponent { .. } => {}
            _ => return None,
        }
    }
    Some(dirty)
}

/// Account for any engine-synthesized post-command patches (such as
/// `dimension_refit` and `restore_touched_rings`) and verify no unexpected
/// patch kind occurred. Returns `false` if a full repour is required.
fn apply_post_patches_to_dirty(
    after: &PcbBoard,
    patches: &[BoardPatch],
    dirty: &mut PourDirty,
) -> bool {
    let free_frame = free_pad_frame();
    for patch in patches {
        match patch.kind {
            BoardPatchKind::ItemsAdded
            | BoardPatchKind::ItemsDeleted
            | BoardPatchKind::ItemsReplaced => {
                if patch.items.iter().any(|id| {
                    !matches!(
                        id,
                        BoardItemId::Segment(_)
                            | BoardItemId::Via(_)
                            | BoardItemId::Arc(_)
                            | BoardItemId::Dimension(_)
                    )
                }) {
                    return false;
                }
            }
            BoardPatchKind::PadsReplaced
            | BoardPatchKind::ItemsLockSet
            | BoardPatchKind::GridChanged
            | BoardPatchKind::FootprintLockSet
            | BoardPatchKind::FootprintLinkSet
            | BoardPatchKind::FootprintComponentSet => {}
            BoardPatchKind::RingsSet => {
                for id in &patch.items {
                    match id {
                        BoardItemId::Via(uuid) => {
                            let Some(via) = after.vias.iter().find(|v| v.uuid == *uuid) else {
                                return false;
                            };
                            dirty.add_via(via);
                        }
                        BoardItemId::Footprint(uuid) => {
                            let Some(fp) = after.footprints.iter().find(|f| f.uuid == *uuid) else {
                                return false;
                            };
                            for pad in &fp.pads {
                                dirty.add_pad_layers(fp, pad);
                            }
                        }
                        BoardItemId::FreePad(uuid) => {
                            let Some(pad) = after.free.pads.iter().find(|p| p.uuid == *uuid) else {
                                return false;
                            };
                            dirty.add_pad_layers(&free_frame, pad);
                        }
                        _ => return false,
                    }
                }
            }
            _ => return false,
        }
    }
    true
}
