//! #2514 — a drag or Move keeps the nets of what it carries bright and dims
//! the others, the board under the drag preview too; a highlighted net
//! wins over a tool; the scene is drawn again when the carry starts and
//! ends, Esc included.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use signex_types::pcb::{PcbBoard, Point};
use uuid::Uuid;

use crate::app::Signex;
use crate::app::handlers::menu::export::tests::app_workspace;
use crate::app::pcb_tools::BoardPlaceTool;
use crate::pcb_canvas::{CarryKind, PcbCarry};

const U1: Uuid = Uuid::from_u128(0x10);
const TRACK: Uuid = Uuid::from_u128(0x40);
const VIA: Uuid = Uuid::from_u128(0x50);

/// U1 at (10, 10) with a pad on net 1 and one on net 2, a net-3 track and
/// a via on net 2.
fn board() -> PcbBoard {
    let pad = |n: u128, x: f64, net: u32| {
        serde_json::json!({
            "uuid": Uuid::from_u128(n), "number": n.to_string(), "pad_type": "smd",
            "shape": "rect", "position": {"x": x, "y": 0.0}, "size": {"x": 1.0, "y": 1.0},
            "drill": null, "layers": ["TopCopper"], "net": {"number": net, "name": net.to_string()}
        })
    };
    serde_json::from_value(serde_json::json!({
        "uuid": Uuid::from_u128(1),
        "nets": [{"number": 1, "name": "1"}, {"number": 2, "name": "2"},
                 {"number": 3, "name": "3"}],
        "footprints": [{
            "uuid": U1, "reference": "U1", "position": {"x": 10.0, "y": 10.0},
            "rotation": 0.0, "layer": "TopCopper",
            "pads": [pad(0x11, -2.0, 1), pad(0x12, 2.0, 2)]
        }],
        "segments": [{"uuid": TRACK, "start": {"x": 0.0, "y": 20.0},
                      "end": {"x": 10.0, "y": 20.0}, "width": 0.25,
                      "layer": "TopCopper", "net": 3}],
        "vias": [{"uuid": VIA, "position": {"x": 20.0, "y": 30.0},
                  "diameter": 0.6, "drill": 0.3, "net": 2}]
    }))
    .unwrap()
}

fn app_with_board(dir: &Path) -> (Signex, PathBuf) {
    let mut app = app_workspace(&dir.to_string_lossy(), &[]);
    let path = dir.join("board.snxpcb");
    app.open_pcb_tab(path.clone(), "board".into(), board());
    (app, path)
}

fn drawn_nets(app: &Signex) -> Vec<u32> {
    app.interaction_state
        .pcb_canvas
        .active_renderer_snapshot()
        .and_then(|snapshot| snapshot.paint.net_focus())
        .map(|focus| focus.nets.clone())
        .unwrap_or_default()
}

/// A drag of `kind` started at (10, 10) carrying `footprints`, `vias` and
/// `items`, moved 1 mm: what the press and the first move leave.
fn start_carry(
    app: &mut Signex,
    path: &Path,
    kind: CarryKind,
    footprints: &[Uuid],
    vias: &[Uuid],
    items: &[Uuid],
) {
    let set = |ids: &[Uuid]| ids.iter().copied().collect::<BTreeSet<_>>();
    let mut carry = PcbCarry::new(kind, path.to_path_buf(), None, set(footprints));
    carry.vias = set(vias);
    carry.items = set(items);
    carry.anchor = Some(Point::new(10.0, 10.0));
    carry.delta = Point::new(1.0, 0.0);
    app.interaction_state.pcb_carry = Some(carry);
    app.refresh_pcb_highlight();
}

#[test]
fn a_footprint_drag_keeps_its_pads_nets_bright_under_the_preview_until_esc() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_board(dir.path());
    assert!(drawn_nets(&app).is_empty());

    start_carry(&mut app, &path, CarryKind::Drag, &[U1], &[], &[]);
    assert!(app.interaction_state.pcb_canvas.previews_drag());
    assert_eq!(drawn_nets(&app), [1, 2], "the board under the preview");

    app.clear_pcb_selection();
    assert!(app.interaction_state.pcb_carry.is_none(), "Esc drops it");
    assert!(!app.interaction_state.pcb_canvas.previews_drag());
    assert!(drawn_nets(&app).is_empty(), "and the board comes back");
}

#[test]
fn a_move_of_a_track_and_a_via_keeps_their_nets_bright_until_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_board(dir.path());
    start_carry(&mut app, &path, CarryKind::Move, &[], &[VIA], &[TRACK]);
    assert_eq!(drawn_nets(&app), [2, 3]);

    app.end_pcb_carry();
    assert!(drawn_nets(&app).is_empty());
}

#[test]
fn a_highlighted_net_wins_over_a_tool_in_hand() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_board(dir.path());
    app.interaction_state.pcb_tool_defaults.via_net = Some(2);
    app.interaction_state.pcb_query.net_highlight =
        Some(crate::app::state::pcb_query::BoardNetHighlight {
            path: path.clone(),
            net: 3,
            name: "3".into(),
        });
    app.arm_board_tool(BoardPlaceTool::Via);
    assert_eq!(drawn_nets(&app), [3]);

    app.interaction_state.pcb_query.net_highlight = None;
    app.refresh_pcb_highlight();
    assert_eq!(
        drawn_nets(&app),
        [2],
        "the via's net once the highlight ends"
    );
    app.end_board_tool();
    assert!(drawn_nets(&app).is_empty());
}

#[test]
fn shift_hover_momentarily_highlights_net_under_pointer_and_restores_on_release() {
    use crate::app::{Message, PcbViewMsg};
    use crate::pcb_canvas::PcbCanvasMsg;

    let dir = tempfile::tempdir().unwrap();
    let (mut app, _path) = app_with_board(dir.path());
    assert!(drawn_nets(&app).is_empty());

    // Hovering over the net-3 track at (5, 20) while Shift is held highlights net 3
    // in place without forcing a full snapshot rebuild.
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::ShiftHoverChanged {
        held: true,
        at: Some(Point::new(5.0, 20.0)),
        tolerance_mm: 1.0,
    }));
    assert_eq!(drawn_nets(&app), [3]);

    // Moving the pointer while Shift is held switches the live hover net to via's net 2.
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::PointerMoved {
        at: Point::new(20.0, 30.0),
        zoom_pct: 100.0,
        tolerance_mm: 1.0,
    }));
    assert_eq!(drawn_nets(&app), [2]);

    // Moving over empty space clears the momentary hover highlight.
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::PointerMoved {
        at: Point::new(80.0, 80.0),
        zoom_pct: 100.0,
        tolerance_mm: 1.0,
    }));
    assert!(drawn_nets(&app).is_empty());

    // Re-hovering over net 3 then releasing Shift clears it.
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::PointerMoved {
        at: Point::new(5.0, 20.0),
        zoom_pct: 100.0,
        tolerance_mm: 1.0,
    }));
    assert_eq!(drawn_nets(&app), [3]);
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::ShiftHoverChanged {
        held: false,
        at: None,
        tolerance_mm: 1.0,
    }));
    assert!(drawn_nets(&app).is_empty());

    // Mask & Dim sliders update BoardPaint and ui_state live.
    app.apply_pcb_view_event(None, PcbViewMsg::DimmedPercentSet(20));
    app.apply_pcb_view_event(None, PcbViewMsg::HighlightedPercentSet(80));
    app.apply_pcb_view_event(None, PcbViewMsg::MaskedPercentSet(30));
    let snap = app
        .interaction_state
        .pcb_canvas
        .active_renderer_snapshot()
        .expect("snapshot");
    assert_eq!(snap.paint.dimmed_percent(), 20);
    assert_eq!(snap.paint.highlighted_percent(), 80);
    assert_eq!(app.ui_state.pcb_dim_others_percent, 70);
}

#[test]
fn alt_click_toggles_persistent_highlight_and_alt_shift_click_accumulates() {
    use crate::app::{BoardNetMsg, Message};
    use crate::pcb_canvas::PcbCanvasMsg;

    let dir = tempfile::tempdir().unwrap();
    let (mut app, _path) = app_with_board(dir.path());

    // Alt+Click on net 3 track highlights net 3 persistently.
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::NetHighlightClicked {
        at: Point::new(5.0, 20.0),
        tolerance_mm: 1.0,
        multi: false,
    }));
    assert_eq!(drawn_nets(&app), [3]);

    // Alt+Shift+Click on net 2 via adds net 2 so both 2 and 3 are highlighted.
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::NetHighlightClicked {
        at: Point::new(20.0, 30.0),
        tolerance_mm: 1.0,
        multi: true,
    }));
    assert_eq!(drawn_nets(&app), [2, 3]);

    // Alt+Shift+Click on net 3 again removes just net 3, leaving net 2.
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::NetHighlightClicked {
        at: Point::new(5.0, 20.0),
        tolerance_mm: 1.0,
        multi: true,
    }));
    assert_eq!(drawn_nets(&app), [2]);

    // Shift+Hover temporarily overrides persistent highlight and restores net 2 on release.
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::ShiftHoverChanged {
        held: true,
        at: Some(Point::new(5.0, 20.0)),
        tolerance_mm: 1.0,
    }));
    assert_eq!(drawn_nets(&app), [3]);
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::ShiftHoverChanged {
        held: false,
        at: None,
        tolerance_mm: 1.0,
    }));
    assert_eq!(drawn_nets(&app), [2]);

    // ClearRequested (Shift+C / ~) clears all persistent net highlights.
    let _ = app.update(Message::Pcb(crate::app::PcbMsg::Net(
        BoardNetMsg::ClearRequested,
    )));
    assert!(drawn_nets(&app).is_empty());

    // Alt+Click on empty space clears a single persistent highlight too.
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::NetHighlightClicked {
        at: Point::new(5.0, 20.0),
        tolerance_mm: 1.0,
        multi: false,
    }));
    assert_eq!(drawn_nets(&app), [3]);
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::NetHighlightClicked {
        at: Point::new(80.0, 80.0),
        tolerance_mm: 1.0,
        multi: false,
    }));
    assert!(drawn_nets(&app).is_empty());
}

#[test]
fn active_routing_focus_wins_over_stale_persistent_highlight() {
    use crate::app::Message;
    use crate::pcb_canvas::PcbCanvasMsg;

    let dir = tempfile::tempdir().unwrap();
    let (mut app, _path) = app_with_board(dir.path());

    // Highlight net 3 persistently.
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::NetHighlightClicked {
        at: Point::new(5.0, 20.0),
        tolerance_mm: 1.0,
        multi: false,
    }));
    assert_eq!(drawn_nets(&app), [3]);

    // Start actively routing from U1's pad on net 1 at (8, 10): active route wins.
    app.arm_board_tool(BoardPlaceTool::InteractiveRouting);
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::Clicked {
        at: Point::new(8.0, 10.0),
        mode: pcb_geom::ClickMode::Replace,
        tolerance_mm: 1.0,
    }));
    assert_eq!(drawn_nets(&app), [1]);

    // Ending routing returns focus to the persistent net-3 highlight.
    app.end_board_tool();
    assert_eq!(drawn_nets(&app), [3]);
}
