//! Altium-style Ctrl+Shift+mouse wheel layer switching: drops a via and
//! continues routing on the upper or lower signal layer mid-route, and steps
//! signal layers when not actively routing.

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
fn interactive_routing_ctrl_shift_scroll_down_adds_via_and_routes_on_lower_layer() {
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

    // Scroll down at (5, 0) without clicking first: commits Top leg, drops via,
    // switches active layer to Inner1.
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));

    // Continue routing on Inner1 to (10, 0), then finish.
    hover(&mut app, 10.0, 0.0);
    click(&mut app, 10.0, 0.0);
    escape(&mut app);

    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1, "exactly one transition via");
    assert_eq!(board.vias[0].position, Point::new(5.0, 0.0));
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
fn multiple_scroll_notches_at_same_point_never_stack_vias_and_returning_removes_via() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    hover(&mut app, 5.0, 0.0);

    // L1 -> L2 -> L3 -> L4 at (5, 0): still only 1 via in draft.
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(2));
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), BOTTOM);

    // Scroll back up to L3 -> L2 -> L1: returning to L1 removes the via.
    layer_wheel(&mut app, 5.0, 0.0, true);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(2));
    layer_wheel(&mut app, 5.0, 0.0, true);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));
    layer_wheel(&mut app, 5.0, 0.0, true);
    assert_eq!(app.pcb_layer_view(&path).active(), TOP);

    // Finish on Top: no orphaned via at (5, 0).
    click(&mut app, 10.0, 0.0);
    escape(&mut app);
    let board = board_of(&app, &path);
    assert!(
        board.vias.is_empty(),
        "returning to origin layer removes via"
    );
    assert!(board.segments.iter().all(|s| s.layer == "TopCopper"));
}

#[test]
fn multi_notch_scroll_down_to_bottom_then_route_leaves_exactly_one_via() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    // Scroll 3 notches down: Top -> Inner1 -> Inner2 -> Bottom.
    layer_wheel(&mut app, 5.0, 0.0, false);
    layer_wheel(&mut app, 5.0, 0.0, false);
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), BOTTOM);

    click(&mut app, 10.0, 0.0);
    escape(&mut app);
    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1, "one via, not three: {:?}", board.vias);
    assert_eq!(board.vias[0].position, Point::new(5.0, 0.0));
    assert!(board.segments.iter().any(|s| s.layer == "TopCopper"));
    assert!(board.segments.iter().any(|s| s.layer == "BottomCopper"));
}

#[test]
fn scroll_skips_plane_layers_and_fanout_escape_lands_stub_and_via() {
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

    // End immediately without routing further (SMD fanout pattern).
    escape(&mut app);
    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1, "fanout via lands on Esc");
    assert_eq!(board.vias[0].position, Point::new(4.0, 0.0));
    assert_eq!(board.segments.len(), 1);
    assert_eq!(board.segments[0].layer, "TopCopper");
}

#[test]
fn interactive_routing_refuses_blocked_via_without_switching_layer() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![
            pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper"),
            // Pad of another net right where the via would land.
            pad(2, 5.0, 0.0, Some((2, "B")), "BottomCopper"),
        ],
    );
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    layer_wheel(&mut app, 5.0, 0.0, false);

    assert_eq!(
        app.pcb_layer_view(&path).active(),
        TOP,
        "refused via keeps original layer"
    );
    escape(&mut app);
    let board = board_of(&app, &path);
    assert!(board.vias.is_empty(), "blocked via was not placed");
    assert!(board.segments.is_empty(), "refused leg was not committed");
}

#[test]
fn track_tool_ctrl_shift_scroll_places_leg_and_via_in_one_step_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    let before = live(&app, &path);
    run(&mut app, "place_board_track");
    click(&mut app, 0.0, 0.0);

    // Scroll down to Inner1, then down again to Inner2 at the same point.
    layer_wheel(&mut app, 4.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));
    layer_wheel(&mut app, 4.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(2));

    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1, "one via placed on board");
    assert_eq!(board.vias[0].position, Point::new(4.0, 0.0));
    assert_eq!(board.vias[0].net, 1);
    assert!(board.segments.iter().all(|s| s.layer == "TopCopper"));

    // Undo removes both the Top track and the via together.
    undo(&mut app);
    assert_eq!(live(&app, &path), before, "track and via are one undo step");
}

#[test]
fn quick_route_ctrl_shift_scroll_inserts_via_and_continues_on_new_layer() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    run(&mut app, "place_board_quick_route");
    click(&mut app, 0.0, 0.0);
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));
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
fn layer_tab_after_ctrl_shift_scroll_does_not_stack_duplicate_via() {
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

    // User clicks Bottom layer tab before moving mouse.
    let _ = app.update(Message::Pcb(PcbMsg::View(PcbViewMsg::ActiveLayerPicked(
        BOTTOM,
    ))));
    click(&mut app, 10.0, 0.0);
    escape(&mut app);

    let board = board_of(&app, &path);
    assert_eq!(
        board.vias.len(),
        1,
        "switching layer via tab reuses anchor via: {:?}",
        board.vias
    );
    assert!(board.segments.iter().any(|s| s.layer == "TopCopper"));
    assert!(board.segments.iter().any(|s| s.layer == "BottomCopper"));
}

#[test]
fn clicking_on_the_via_after_ctrl_shift_scroll_continues_routing_on_target_layer() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    run(&mut app, "place_board_route");
    click(&mut app, 0.0, 0.0);
    hover(&mut app, 5.0, 0.0);

    // Scroll down to Inner1 at (5, 0), then click at (5, 0) to confirm the via.
    layer_wheel(&mut app, 5.0, 0.0, false);
    assert_eq!(app.pcb_layer_view(&path).active(), inner(1));
    click(&mut app, 5.0, 0.0);
    assert!(
        app.is_routing_board_track(),
        "clicking the newly dropped via must keep routing active on the target layer"
    );

    // Continue routing on Inner1 to (10, 0) and finish.
    click(&mut app, 10.0, 0.0);
    escape(&mut app);

    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1);
    assert_eq!(board.vias[0].position, Point::new(5.0, 0.0));
    assert!(board.segments.iter().any(|s| s.layer == "TopCopper"));
    assert!(board.segments.iter().any(|s| s.layer == "Inner1Copper"));
}

#[test]
fn track_and_quick_route_continue_when_clicking_via_after_ctrl_shift_scroll() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, path) = app_with_layers(
        dir.path(),
        four_signal_layers(),
        vec![pad(1, 0.0, 0.0, Some((1, "A")), "TopCopper")],
    );
    // Track tool: scroll down, click via, keep routing on Inner1.
    run(&mut app, "place_board_track");
    click(&mut app, 0.0, 0.0);
    layer_wheel(&mut app, 4.0, 0.0, false);
    click(&mut app, 4.0, 0.0);
    assert!(
        app.is_routing_board_track(),
        "Track keeps routing after clicking the via"
    );
    click(&mut app, 8.0, 0.0);
    escape(&mut app);
    let board = board_of(&app, &path);
    assert_eq!(board.vias.len(), 1);
    assert!(board.segments.iter().any(|s| s.layer == "Inner1Copper"));

    // Quick Route: scroll down from Inner1 to Inner2, click via, keep routing.
    run(&mut app, "place_board_quick_route");
    click(&mut app, 0.0, 0.0);
    layer_wheel(&mut app, 4.0, 4.0, false);
    click(&mut app, 4.0, 4.0);
    assert!(
        app.is_routing_board_track(),
        "Quick Route keeps routing after clicking the via"
    );
    click(&mut app, 8.0, 4.0);
    let board = board_of(&app, &path);
    assert!(board.segments.iter().any(|s| s.layer == "Inner2Copper"));
}
