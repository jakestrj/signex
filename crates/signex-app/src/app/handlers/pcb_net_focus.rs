//! The nets a board keeps bright while the rest of its copper dims by the
//! Preferences ▸ PCB ▸ Display amount (#2514): a highlighted net, else the
//! nets of a route being drawn, of a drag, Move or paste under way, or of
//! what a placement puts down. A highlight is board-wide; a tool or a carry
//! belongs to the window it runs in and dims only that window's canvas.
//! The board scene is drawn again only when that set changes: a tool or a
//! carry starting or ending, Esc included.

use std::path::Path;

use signex_renderer::pcb::PcbSnapshot;

use crate::app::Signex;
use crate::app::pcb_tools::BoardPlaceTool;

use super::pcb_tool::BoardToolSession;

impl Signex {
    /// The nets persistently highlighted on the board at `path`, in every
    /// window that shows it; empty without any.
    pub(crate) fn board_highlight_nets(&self, path: &Path) -> Vec<u32> {
        self.interaction_state.pcb_query.persistent_nets_for(path)
    }

    /// The nets the board at `path` keeps bright in `window` (`None`: the
    /// main window), ascending; empty when no copper dims there. A tool or
    /// carry of another window does not count.
    ///
    /// Precedence:
    /// 1. Momentary `Shift+Hover` live net inspection on this board.
    /// 2. An active routing session (`session.is_routing()`) in `window`.
    /// 3. Persistent net highlights (`Alt+Click`, `Alt+Shift+Click`, panel/command).
    /// 4. An active drag / Move / paste / placement carry in `window`.
    /// 5. A passive armed placement tool (e.g. Via / Pad with a default net).
    pub(crate) fn board_focus_nets(
        &self,
        path: &Path,
        window: Option<iced::window::Id>,
    ) -> Vec<u32> {
        if let Some(hover_net) = self.interaction_state.pcb_query.hover_net_for(path) {
            return vec![hover_net];
        }
        let own_tool = self
            .interaction_state
            .pcb_tool
            .as_ref()
            .filter(|session| session.is_for(Some(path), window));
        if let Some(session) = own_tool.filter(|session| session.is_routing()) {
            let nets = self.tool_focus_nets(session);
            if !nets.is_empty() {
                return nets;
            }
        }
        let highlight = self.board_highlight_nets(path);
        if !highlight.is_empty() {
            return highlight;
        }
        let Some(board) = self.document_state.pcb_board(path) else {
            return Vec::new();
        };
        let carry =
            (self.interaction_state.pcb_carry.as_ref()).filter(|c| c.is_for(Some(path), window));
        if let Some(carry) = carry {
            if let Some(paste) = &carry.paste {
                return pcb_geom::nets_of(&paste.copy.preview_board(board), |_| true);
            }
            if let Some(part) = &carry.part {
                return carry.anchor.map_or_else(Vec::new, |at| {
                    pcb_geom::nets_of(&part.preview_board(board, at), |_| true)
                });
            }
            let carried = carry.carried();
            return pcb_geom::nets_of(board, |id| carried.contains(&id));
        }
        own_tool
            .map(|session| self.tool_focus_nets(session))
            .unwrap_or_default()
    }

    /// `snapshot` with copper off `nets` dimmed by the preference amount.
    pub(crate) fn with_focus_on(&self, mut snapshot: PcbSnapshot, nets: &[u32]) -> PcbSnapshot {
        let dim = self.ui_state.pcb_dim_others_percent;
        snapshot.paint = snapshot.paint.with_net_focus(nets, dim);
        snapshot
    }

    /// The nets of a route being drawn on the board at `path`, in whichever
    /// window it is drawn; empty while nothing is routed there. Length
    /// Matching marks their members "routing" (#3462).
    pub(crate) fn board_routing_nets(&self, path: &Path) -> Vec<u32> {
        (self.interaction_state.pcb_tool.as_ref())
            .filter(|session| session.path == path && session.is_routing())
            .map(|session| self.tool_focus_nets(session))
            .unwrap_or_default()
    }

    /// The nets of a route being drawn, else the net a copper placement
    /// tool puts down; no net (0) is never in focus.
    fn tool_focus_nets(&self, session: &BoardToolSession) -> Vec<u32> {
        let mut nets: Vec<u32> = match session.router.as_ref().and_then(|r| r.bus.as_ref()) {
            Some(bus) if session.is_routing() => bus.members.iter().map(|m| m.net).collect(),
            _ if session.is_routing() => session.route.iter().map(|style| style.net).collect(),
            _ => self.placement_net(session.tool).into_iter().collect(),
        };
        nets.retain(|&net| net != 0);
        nets.sort_unstable();
        nets.dedup();
        nets
    }

    /// The net the placement form gives what `tool` places, if one is set.
    fn placement_net(&self, tool: BoardPlaceTool) -> Option<u32> {
        let defaults = &self.interaction_state.pcb_tool_defaults;
        match tool {
            BoardPlaceTool::Via => defaults.via_net,
            BoardPlaceTool::Pad => defaults.pad_net,
            BoardPlaceTool::Arc => defaults.arc_net,
            BoardPlaceTool::Track => defaults.track_net,
            BoardPlaceTool::Fill | BoardPlaceTool::SolidRegion | BoardPlaceTool::PolygonPour => {
                defaults.area_net
            }
            _ => None,
        }
    }

    /// Bring the board in view (and any undocked windows showing it) in step
    /// with the current net focus and dim amount. Mutates the existing snapshot
    /// in place so hover/highlight transitions avoid rebuilding geometry,
    /// pours, or ratsnest; falls back to a full sync only when a drag preview
    /// is active or no snapshot exists yet. Returns `true` only when a full
    /// sync ran (which already calls `refresh_pcb_highlight`).
    pub(crate) fn sync_board_net_focus(&mut self) -> bool {
        let Some(path) = self.active_tab_path().filter(|_| self.has_active_pcb()) else {
            return false;
        };
        // The canvas in the main slot is the acting window's.
        let nets = self.board_focus_nets(&path, self.interaction_state.acting_window);
        let dim = self.ui_state.pcb_dim_others_percent;
        let wanted = signex_renderer::pcb::BoardPaint::default().with_net_focus(&nets, dim);
        let needs_full_sync = {
            let canvas = &self.interaction_state.pcb_canvas;
            let current = canvas
                .active_renderer_snapshot()
                .and_then(|s| s.paint.net_focus());
            current != wanted.net_focus()
                && (canvas.active_renderer_snapshot().is_none() || canvas.previews_drag())
        };
        if needs_full_sync {
            self.sync_pcb_canvas_from_visible_board();
            return true;
        }
        self.interaction_state
            .pcb_canvas
            .set_net_focus_in_place(&nets, dim);

        // Keep every undocked window showing the same board in sync too.
        let undocked: Vec<(iced::window::Id, Vec<u32>)> = self
            .interaction_state
            .pcb_canvases
            .keys()
            .copied()
            .filter(|id| {
                matches!(
                    self.ui_state.windows.get(id),
                    Some(crate::app::state::WindowKind::UndockedTab { path: shown, .. })
                        if shown == &path
                )
            })
            .map(|id| (id, self.board_focus_nets(&path, Some(id))))
            .collect();
        for (id, win_nets) in undocked {
            if let Some(canvas) = self.interaction_state.pcb_canvases.get_mut(&id) {
                canvas.set_net_focus_in_place(&win_nets, dim);
            }
        }
        false
    }
}
