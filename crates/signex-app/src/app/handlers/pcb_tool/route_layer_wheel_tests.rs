//! Altium-style Ctrl+Shift+mouse wheel layer switching: arms a floating via
//! following the cursor on the current leg layer, places the leg and via only
//! when the user left-clicks (continuing routing on the target signal layer),
//! and steps signal layers when not actively routing.

use std::path::{Path, PathBuf};

use serde_json::json;
use signex_types::pcb::{LayerDef, PcbBoard, Point};
use signex_types::pcb_layer::{CopperLayer, InnerCopper, PcbLayer};
use uuid::Uuid;

use super::tests::{board_of, click, escape, hover, live, run, undo};
use crate::app::handlers::menu::export::tests::app_workspace;
use crate::app::{Message, PcbMsg, PcbViewMsg, Signex};
use crate::pcb_canvas::PcbCanvasMsg;

const TOP: PcbLayer = PcbLayer::Copper(CopperLayer::Top);
const BOTTOM: PcbLayer = PcbLayer::Copper(CopperLayer::Bottom);

fn inner(n: u8) -> PcbLayer {
    PcbLayer::Copper(CopperLayer::Inner(InnerCopper::new(n).expect("inner")))
}

fn layer_def(id: u8, name: &str, kind: &str) -> LayerDef {
    LayerDef {
        id,
        name: name.to_owned(),
        layer_type: kind.to_owned(),
        display_name: String::new(),
    }
}

fn pad(n: u128, x: f64, y: f64, net: Option<(u32, &str)>, layer: &str) -> serde_json::Value {
    let net = net.map(|(number, name)| json!({"number": number, "name": name}));
    json!({
        "uuid": Uuid::from_u128(0x100 + n), "reference": format!("P{n}"), "value": "",
        "footprint_id": "Pad", "layer": layer, "rotation": 0.0,
        "position": {"x": x, "y": y},
        "pads": [{
            "uuid": Uuid::from_u128(0x200 + n), "number": "1", "pad_type": "smd",
            "shape": "circle", "position": {"x": 0.0, "y": 0.0}, "size": {"x": 1.0, "y": 1.0},
            "drill": null, "layers": [layer], "net": net
        }]
    })
}

fn app_with_layers(
    dir: &Path,
    layers: Vec<LayerDef>,
    pads: Vec<serde_json::Value>,
) -> (Signex, PathBuf) {
    let mut board: PcbBoard = serde_json::from_value(json!({
        "uuid": Uuid::from_u128(1),
        "setup": {"grid_size": 0.5, "trace_width": 0.25, "clearance": 0.2},
        "nets": [
            {"number": 1, "name": "A"},
            {"number": 2, "name": "B"}
        ],
        "footprints": pads
    }))
    .unwrap();
    board.layers = layers;
    let mut app = app_workspace(&dir.to_string_lossy(), &[]);
    let path = dir.join("board.snxpcb");
    app.open_pcb_tab(path.clone(), "board".into(), board);
    (app, path)
}

fn four_signal_layers() -> Vec<LayerDef> {
    vec![
        layer_def(0, "TopCopper", "signal"),
        layer_def(1, "Inner1Copper", "signal"),
        layer_def(2, "Inner2Copper", "signal"),
        layer_def(31, "BottomCopper", "signal"),
    ]
}

fn two_signal_two_plane_layers() -> Vec<LayerDef> {
    vec![
        layer_def(0, "TopCopper", "signal"),
        layer_def(1, "Inner1Copper", "power"),
        layer_def(2, "Inner2Copper", "power"),
        layer_def(31, "BottomCopper", "signal"),
    ]
}

fn layer_wheel(app: &mut Signex, x: f64, y: f64, up: bool) {
    let _ = app.update(Message::PcbCanvas(PcbCanvasMsg::LayerWheelScrolled {
        at: Point::new(x, y),
        up,
    }));
}

#[test]
fn scrolling_without_clicking_never_places_an_accidental_via() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    let before = live(&app, &path);
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    hover(&mut app, 5.0, 0.0);

    // Scroll down to arm floating via on Inner1, then Esc without clicking.
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));
    assert!(
        app.own_board_tool().and_then(|s| s.pending_via).is_some(),
        "floating via is armed"
    );
    escape(&mut app);

    let board = board_of(&app, &path);
    assert!(board.vias.is_empty(), "no accidental via placed on Esc");
    assert!(
        board.segments.is_empty(),
        "no accidental track placed on Esc"
    );
    assert_eq!(live(&app, &path), before);
}

#[test]
fn interactive_routing_floating_via_follows_cursor_and_places_on_click_then_continues() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    let before = live(&app, &path);
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    hover(&mut app, 5.0, 0.0);

    // Scroll down at (5, 0): arms floating via targeting Inner1 without placing yet.
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));

    // Move mouse to (7, 0) before clicking: via follows cursor and lands at (7, 0).
    hover(&mut app, 7.0, 0.0);
    click(&mut app, 7.0, 0.0);
    assert!(
        app.is_routing_board_track(),
        "routing continues on Inner1 after clicking to place the via"
    );
    assert!(
        app.own_board_tool().and_then(|s| s.pending_via).is_none(),
        "pending via cleared once placed"
    );

    // Continue routing on Inner1 to (12, 0), then finish.
    hover(&mut app, 12.0, 0.0);
    click(&mut app, 12.0, 0.0);
    escape(&mut app);

    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1, "exactly one transition via");
    assert_eq!(board.vias[0].position, Point::new(7.0, 0.0));
    assert_eq!(board.vias[0].net, 1);
    assert!(
        board
            .segments
            .iter()
            .any(|s| s.layer == "TopCopper" && s.net == 1),
        "first leg on TopCopper: {:?}",
        board.segments
    );
    assert!(
        board
            .segments
            .iter()
            .any(|s| s.layer == "Inner1Copper" && s.net == 1),
        "second leg on Inner1Copper: {:?}",
        board.segments
    );

    undo(&mut app);
    assert_eq!(live(&app, &path), before, "entire route + via is one step");
}

#[test]
fn multiple_scroll_notches_update_target_layer_and_scrolling_back_cancels_floating_via() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    hover(&mut app, 5.0, 0.0);

    // L1 -> L2 -> L3 -> L4 while floating.
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(2));
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), BOTTOM);

    // Scroll back up to L3 -> L2 -> L1: returning to L1 cancels the floating via.
    layer_wheel(&mut app, 5.0, 0.0, true);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(2));
    layer_wheel(&mut app, 5.0, 0.0, true);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));
    layer_wheel(&mut app, 5.0, 0.0, true);
    assert_eq!(app.pcb_layer_view(&path).active(), TOP);
    assert!(
        app.own_board_tool().and_then(|s| s.pending_via).is_none(),
        "returning to origin layer cancels floating via"
    );

    // Finish on Top: no via placed.
    click(&mut app, 10.0, 0.0);
    escape(&mut app);
    let board = board_of(&app, &path);
    assert!(board.vias.is_empty());
    assert!(board.segments.iter().all(|s| s.layer == "TopCopper"));
}

#[test]
fn multi_notch_scroll_down_to_bottom_then_click_places_one_via_and_continues() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    // Scroll 3 notches down: Top -> Inner1 -> Inner2 -> Bottom, then click at (5, 0).
    layer_wheel(&mut app, 5.0, 0.0, false);
    layer_wheel(&mut app, 5.0, 0.0, false);
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), BOTTOM);
    click(&mut app, 5.0, 0.0);
    assert!(app.is_routing_board_track(), "keeps routing on Bottom");

    click(&mut app, 10.0, 0.0);
    escape(&mut app);
    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1, "one via, not three: {:?}", board.vias);
    assert_eq!(board.vias[0].position, Point::new(5.0, 0.0));
    assert!(board.segments.iter().any(|s| s.layer == "TopCopper"));
    assert!(board.segments.iter().any(|s| s.layer == "BottomCopper"));
}

#[test]
fn scroll_skips_plane_layers_and_click_then_escape_lands_fanout_stub_and_via() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        two_signal_two_plane_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    layer_wheel(&mut app, 4.0, 0.0, false);
    assert_eq!(
        app.pcb_layer_view(&path).active(),
        BOTTOM,
        "plane layers Inner1/Inner2 are skipped"
    );

    // Click to drop the fanout via, then Esc to finish.
    click(&mut app, 4.0, 0.0);
    escape(&mut app);
    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1, "fanout via lands after click + Esc");
    assert_eq!(board.vias[0].position, Point::new(4.0, 0.0));
    assert_eq!(board.segments.len(), 1);
    assert_eq!(board.segments[0].layer, "TopCopper");
}

#[test]
fn clicking_at_anchor_while_via_floats_places_via_and_continues_routing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    click(&mut app, 5.0, 0.0);

    // Scroll down right on anchor (5, 0), then click (5, 0) to drop the via.
    layer_wheel(&mut app, 5.0, 0.0, false);
    click(&mut app, 5.0, 0.0);
    assert!(
        app.is_routing_board_track(),
        "clicking anchor with a floating via places it and keeps routing"
    );

    click(&mut app, 10.0, 0.0);
    escape(&mut app);
    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1);
    assert_eq!(board.vias[0].position, Point::new(5.0, 0.0));
    assert!(board.segments.iter().any(|s| s.layer == "TopCopper"));
    assert!(board.segments.iter().any(|s| s.layer == "Inner1Copper"));
}

#[test]
fn interactive_routing_refuses_blocked_via_click_and_keeps_floating_for_clear_spot() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![
            pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper"),
            // Pad of another net at (5, 0) blocks the via there.
            pad(2, 5.0, 0.0, Some((2, "B")), "BottomCopper"),
        ],
    );
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    layer_wheel(&mut app, 5.0, 0.0, false);
    // Click on the blocked spot: refused, floating via stays armed.
    click(&mut app, 5.0, 0.0);
    assert!(
        app.own_board_tool().and_then(|s| s.pending_via).is_some(),
        "floating via stays armed after a blocked click"
    );

    // Move to a clear spot (5, 4) and click: succeeds and continues on Inner1.
    click(&mut app, 5.0, 4.0);
    assert!(app.is_routing_board_track());
    click(&mut app, 10.0, 4.0);
    escape(&mut app);

    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1);
    assert_eq!(board.vias[0].position, Point::new(5.0, 4.0));
    assert!(board.segments.iter().any(|s| s.layer == "Inner1Copper"));
}

#[test]
fn track_tool_places_via_only_on_click_and_continues_on_target_layer() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    let before = live(&app, &path);
    run(&mut app, "place_board_track");
    click(&mut app, 0.0, 0.0);

    // Scroll down twice (Top -> Inner1 -> Inner2): nothing on board yet.
    layer_wheel(&mut app, 4.0, 0.0, false);
    layer_wheel(&mut app, 4.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(2));
    assert_eq!(live(&app, &path), before, "no via or track until click");

    // Click at (6, 0): places Top leg + via in one undo step and keeps routing on Inner2.
    click(&mut app, 6.0, 0.0);
    assert!(app.is_routing_board_track());
    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1);
    assert_eq!(board.vias[0].position, Point::new(6.0, 0.0));
    assert_eq!(board.vias[0].net, 1);
    assert!(board.segments.iter().all(|s| s.layer == "TopCopper"));

    // Next click routes on Inner2.
    click(&mut app, 10.0, 0.0);
    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1);
    assert!(board.segments.iter().any(|s| s.layer == "Inner2Copper"));

    // Undo removes Inner2 leg, then second undo removes Top leg + via together.
    undo(&mut app);
    undo(&mut app);
    assert_eq!(live(&app, &path), before, "track and via are one undo step");
}

#[test]
fn quick_route_places_via_only_on_click_and_continues_on_target_layer() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    let before = live(&app, &path);
    run(&mut app, "place_board_quick_route");
    click(&mut app, 0.0, 0.0);
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));
    assert_eq!(live(&app, &path), before, "nothing placed before click");

    // Click places Top leg + via into draft and continues routing on Inner1.
    click(&mut app, 5.0, 0.0);
    assert!(app.is_routing_board_track(), "continues on Inner1");

    // Next click finishes the quick route on Inner1.
    click(&mut app, 10.0, 0.0);
    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1);
    assert_eq!(board.vias[0].position, Point::new(5.0, 0.0));
    assert!(board.segments.iter().any(|s| s.layer == "TopCopper"));
    assert!(board.segments.iter().any(|s| s.layer == "Inner1Copper"));
}

#[test]
fn ctrl_shift_scroll_outside_routing_steps_signal_layers_up_and_down() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(dir.path(), four_signal_layers(), Vec::new());

    assert_eq!(app.pcb_layer_view(&path).active(), TOP);
    layer_wheel(&mut app, 0.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));
    layer_wheel(&mut app, 0.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(2));
    layer_wheel(&mut app, 0.0, 0.0, true);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));
    layer_wheel(&mut app, 0.0, 0.0, true);
    assert_eq!(app.pcb_layer_view(&path).active(), TOP);
    assert!(board_of(&app, &path).vias.is_empty());
}

#[test]
fn layer_tab_updates_floating_via_target_before_click() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));

    // User clicks Bottom layer tab before clicking to place the via.
    let _ = app.update(Message::Pcb(PcbMsg::View(PcbViewMsg::ActiveLayerPicked(
        BOTTOM,
    ))));
    click(&mut app, 5.0, 0.0);
    assert!(app.is_routing_board_track());
    click(&mut app, 10.0, 0.0);
    escape(&mut app);

    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1);
    assert!(board.segments.iter().any(|s| s.layer == "TopCopper"));
    assert!(board.segments.iter().any(|s| s.layer == "BottomCopper"));
}

#[test]
fn quick_route_pending_via_refuses_other_net_pad() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![
            pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper"),
            pad(2, 5.0, 0.0, Some((2, "B")), "BottomCopper"),
        ],
    );
    let before = live(&app, &path);
    run(&mut app, "place_board_quick_route");
    click(&mut app, 0.0, 0.0);
    layer_wheel(&mut app, 5.0, 0.0, false);
    click(&mut app, 5.0, 0.0);
    assert_eq!(live(&app, &path), before, "no via placed on another net");
    let note = app
        .interaction_state
        .pcb_tool
        .as_ref()
        .and_then(|s| s.note.as_deref())
        .unwrap_or_default();
    assert!(!note.is_empty(), "status bar explains the refusal");
}
