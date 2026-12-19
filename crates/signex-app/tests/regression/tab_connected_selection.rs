//! Altium-style Connected Object Selection with `Tab` on PCB (tracks, arcs,
//! vias, pads, non-copper arcs/lines) and Schematic (wires, junctions, labels,
//! buses, harness wires).

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use pcb_geom::{ClickMode, ItemRef};
use signex_app::active_bar::SelectionFilter;
use signex_app::app::{FileMsg, Message, Signex, Tool, UiMsg};
use signex_app::diagnostics;
use signex_app::keymap::{KeyStroke, KeyToken, Modifiers};
use signex_app::pcb_canvas::PcbCanvasMsg;
use signex_app::toolbar::ToolMessage;
use signex_types::format::SnxPcb;
use signex_types::pcb::{
    BoardGraphic, Footprint, LayerDef, NetDef, Pad, PadNet, PadShape, PadType, PcbBoard, Point,
    Segment, Via, ViaType,
};
use signex_types::pcb_arc::TrackArc;
use signex_types::pcb_graphic::BoardGraphicKind;
use signex_types::schematic::{
    HAlign, Junction, Label, LabelType, Point as SchPoint, SchematicSheet, SelectedItem,
    SelectedKind, VAlign, Wire,
};
use uuid::Uuid;

use crate::drive::drive;
use crate::menu_support::menu_row;

fn send(app: &mut Signex, message: Message) {
    let task = app.update(message);
    drive(app, task);
}

fn app_with_profile(profile: &str) -> Signex {
    let _ = diagnostics::init_logging();
    let (mut app, _boot) = Signex::new();
    app.ui_state.first_run_tour_open = false;
    app.ui_state.main_window_id = Some(iced::window::Id::unique());
    app.ui_state
        .keymap_profiles
        .set_active_profile(profile)
        .expect("profile");
    app.ui_state.active_keymap = app.ui_state.keymap_profiles.compile_active().into();
    app
}

fn press_tab(app: &mut Signex) {
    let window = app.ui_state.main_window_id;
    send(
        app,
        Message::Ui(UiMsg::KeymapStroke {
            window,
            stroke: KeyStroke {
                modifiers: Modifiers::default(),
                key: KeyToken::Tab,
            },
        }),
    );
}

fn sch_id(n: u128) -> Uuid {
    Uuid::from_u128(0x7AB0_0000 + n)
}

fn sch_item(n: u128, kind: SelectedKind) -> SelectedItem {
    SelectedItem::new(sch_id(n), kind)
}

fn open_schematic(app: &mut Signex, sheet: SchematicSheet) {
    send(
        app,
        Message::File(FileMsg::SchematicOpenFinished {
            path: PathBuf::from("tab_select.snxsch"),
            title: "tab_select".into(),
            result: Ok(Box::new(sheet)),
            disk: None,
        }),
    );
}

fn two_island_schematic() -> SchematicSheet {
    let mut sheet = SchematicSheet {
        uuid: Uuid::now_v7(),
        version: 1,
        generator: "signex-test".into(),
        generator_version: "0.9".into(),
        paper_size: "A4".into(),
        ..Default::default()
    };
    // Island 1: W1 (0,0)-(10,0), W2 (10,0)-(10,10), T-branch W3 (5,0)-(5,5) with J4, Label L11("SDA")
    sheet.wires.push(Wire {
        uuid: sch_id(1),
        start: SchPoint::new(0.0, 0.0),
        end: SchPoint::new(10.0, 0.0),
        ..Default::default()
    });
    sheet.wires.push(Wire {
        uuid: sch_id(2),
        start: SchPoint::new(10.0, 0.0),
        end: SchPoint::new(10.0, 10.0),
        ..Default::default()
    });
    sheet.wires.push(Wire {
        uuid: sch_id(3),
        start: SchPoint::new(5.0, 0.0),
        end: SchPoint::new(5.0, 5.0),
        ..Default::default()
    });
    sheet.junctions.push(Junction {
        uuid: sch_id(4),
        position: SchPoint::new(5.0, 0.0),
        ..Default::default()
    });
    sheet.labels.push(Label {
        uuid: sch_id(11),
        justify: HAlign::default(),
        justify_v: VAlign::default(),
        ..Label::new("SDA", SchPoint::new(2.5, 0.0), LabelType::Net)
    });

    // Island 2: disconnected wire W5 with same-name label L12("SDA")
    sheet.wires.push(Wire {
        uuid: sch_id(5),
        start: SchPoint::new(50.0, 0.0),
        end: SchPoint::new(60.0, 0.0),
        ..Default::default()
    });
    sheet.labels.push(Label {
        uuid: sch_id(12),
        justify: HAlign::default(),
        justify_v: VAlign::default(),
        ..Label::new("SDA", SchPoint::new(55.0, 0.0), LabelType::Net)
    });

    // Unrelated wire W99
    sheet.wires.push(Wire {
        uuid: sch_id(99),
        start: SchPoint::new(0.0, 30.0),
        end: SchPoint::new(10.0, 30.0),
        ..Default::default()
    });
    sheet
}

fn sch_selected(app: &Signex) -> HashSet<SelectedItem> {
    app.interaction_state
        .active_canvas()
        .selected
        .iter()
        .copied()
        .collect()
}

fn sch_set(items: &[SelectedItem]) -> HashSet<SelectedItem> {
    items.iter().copied().collect()
}

#[test]
fn schematic_tab_expands_wire_to_physical_connection_then_logical_net() {
    let mut app = app_with_profile("signex_standard");
    open_schematic(&mut app, two_island_schematic());

    app.interaction_state.active_canvas_mut().selected = vec![sch_item(1, SelectedKind::Wire)];

    // 1st Tab: physically connected wires, junction, and label on Island 1.
    press_tab(&mut app);
    assert_eq!(
        sch_selected(&app),
        sch_set(&[
            sch_item(1, SelectedKind::Wire),
            sch_item(2, SelectedKind::Wire),
            sch_item(3, SelectedKind::Wire),
            sch_item(4, SelectedKind::Junction),
            sch_item(11, SelectedKind::Label),
        ])
    );

    // 2nd Tab: expands to the full logical net on the sheet (including Island 2).
    press_tab(&mut app);
    assert_eq!(
        sch_selected(&app),
        sch_set(&[
            sch_item(1, SelectedKind::Wire),
            sch_item(2, SelectedKind::Wire),
            sch_item(3, SelectedKind::Wire),
            sch_item(4, SelectedKind::Junction),
            sch_item(5, SelectedKind::Wire),
            sch_item(11, SelectedKind::Label),
            sch_item(12, SelectedKind::Label),
        ])
    );
}

#[test]
fn schematic_tab_respects_selection_filters() {
    let mut app = app_with_profile("signex_standard");
    open_schematic(&mut app, two_island_schematic());
    app.interaction_state
        .selection_filters
        .remove(&SelectionFilter::NetLabels);

    app.interaction_state.active_canvas_mut().selected = vec![sch_item(1, SelectedKind::Wire)];
    press_tab(&mut app);

    assert_eq!(
        sch_selected(&app),
        sch_set(&[
            sch_item(1, SelectedKind::Wire),
            sch_item(2, SelectedKind::Wire),
            sch_item(3, SelectedKind::Wire),
            sch_item(4, SelectedKind::Junction),
        ])
    );
}

#[test]
fn schematic_tab_pauses_placement_instead_of_expanding_when_tool_is_armed() {
    let mut app = app_with_profile("signex_standard");
    open_schematic(&mut app, two_island_schematic());
    app.interaction_state.active_canvas_mut().selected = vec![sch_item(1, SelectedKind::Wire)];
    send(&mut app, Message::Tool(ToolMessage::SelectTool(Tool::Wire)));

    press_tab(&mut app);

    assert!(
        app.interaction_state.active_canvas().placement_paused,
        "Tab must pause an armed Wire tool"
    );
    assert_eq!(
        sch_selected(&app),
        sch_set(&[sch_item(1, SelectedKind::Wire)]),
        "selection must stay unchanged while pausing a tool"
    );
}

#[test]
fn schematic_tab_expands_wire_in_classic_profile_when_no_net_is_highlighted() {
    let mut app = app_with_profile("classic");
    open_schematic(&mut app, two_island_schematic());
    app.interaction_state.active_canvas_mut().selected = vec![sch_item(1, SelectedKind::Wire)];

    press_tab(&mut app);

    assert_eq!(
        sch_selected(&app),
        sch_set(&[
            sch_item(1, SelectedKind::Wire),
            sch_item(2, SelectedKind::Wire),
            sch_item(3, SelectedKind::Wire),
            sch_item(4, SelectedKind::Junction),
            sch_item(11, SelectedKind::Label),
        ])
    );
}

// ── PCB Tab Connected Object Selection ───────────────────────────────

fn layer(id: u8, name: &str) -> LayerDef {
    LayerDef {
        id,
        name: name.to_owned(),
        layer_type: "signal".to_owned(),
        display_name: String::new(),
    }
}

fn seg(n: u128, a: (f64, f64), b: (f64, f64), layer: &str, net: u32) -> Segment {
    Segment {
        uuid: Uuid::from_u128(n),
        start: Point::new(a.0, a.1),
        end: Point::new(b.0, b.1),
        width: 0.25,
        layer: layer.to_owned(),
        net,
        locked: false,
        attributes: Default::default(),
        unknown_columns: Default::default(),
    }
}

fn arc(n: u128, a: (f64, f64), mid: (f64, f64), b: (f64, f64), layer: &str, net: u32) -> TrackArc {
    TrackArc {
        uuid: Uuid::from_u128(n),
        start: Point::new(a.0, a.1),
        mid: Point::new(mid.0, mid.1),
        end: Point::new(b.0, b.1),
        width: 0.25,
        layer: layer.to_owned(),
        net,
        locked: false,
        end_cap: Default::default(),
    }
}

fn via(n: u128, x: f64, y: f64, net: u32) -> Via {
    Via {
        uuid: Uuid::from_u128(n),
        position: Point::new(x, y),
        diameter: 0.6,
        drill: 0.3,
        layers: vec!["TopCopper".into(), "BottomCopper".into()],
        net,
        via_type: ViaType::Through,
        locked: false,
        layer_sizes: None,
        removed_rings: Vec::new(),
        unknown_columns: Default::default(),
        attributes: Default::default(),
    }
}

fn fp_pad(fp_id: u128, pad_id: u128, x: f64, y: f64, net: u32) -> Footprint {
    Footprint {
        uuid: Uuid::from_u128(fp_id),
        reference: format!("U{fp_id}"),
        value: String::new(),
        footprint_id: String::new(),
        position: Point::new(x, y),
        rotation: 0.0,
        layer: "TopCopper".into(),
        locked: false,
        pads: vec![Pad {
            uuid: Uuid::from_u128(pad_id),
            number: "1".into(),
            pad_type: PadType::Smd,
            shape: PadShape::Circle,
            position: Point::new(0.0, 0.0),
            size: Point::new(1.0, 1.0),
            drill: None,
            layers: vec!["TopCopper".into()],
            net: (net != 0).then(|| PadNet {
                number: net,
                name: format!("NET{net}"),
            }),
            roundrect_ratio: 0.0,
            trapezoid_delta: Default::default(),
            custom_outline: Vec::new(),
            rotation: 0.0,
            layer_sizes: None,
            removed_rings: Vec::new(),
            net_locked: false,
            thermal: Default::default(),
            mask: Default::default(),
            unknown: Default::default(),
            unknown_columns: Default::default(),
        }],
        cutouts: Vec::new(),
        graphics: Vec::new(),
        properties: Vec::new(),
        schematic_link: None,
        library_ref: None,
        component: Default::default(),
        unknown: Default::default(),
        unknown_columns: Default::default(),
    }
}

fn open_board(dir: &Path, name: &str, board: PcbBoard) -> (Signex, PathBuf) {
    let path = dir.join(name);
    std::fs::write(&path, SnxPcb::new(board).write_string().unwrap()).unwrap();
    let mut app = app_with_profile("signex_standard");
    send(&mut app, Message::File(FileMsg::Opened(Some(path.clone()))));
    (app, path)
}

fn pcb_click(app: &mut Signex, x: f64, y: f64) {
    send(
        app,
        Message::PcbCanvas(PcbCanvasMsg::Clicked {
            at: Point::new(x, y),
            tolerance_mm: 0.05,
            mode: ClickMode::Replace,
        }),
    );
}

fn pcb_selected(app: &Signex) -> BTreeSet<ItemRef> {
    app.interaction_state
        .pcb_selection
        .selection()
        .items()
        .collect()
}

fn routed_board() -> PcbBoard {
    PcbBoard {
        sketch: None,
        stackup: None,
        rooms: Vec::new(),
        options: Default::default(),
        uuid: Uuid::now_v7(),
        version: 1,
        generator: "signex-test".into(),
        thickness: 1.6,
        outline: Vec::new(),
        layers: vec![layer(0, "TopCopper"), layer(31, "BottomCopper")],
        setup: None,
        nets: vec![
            NetDef {
                number: 0,
                name: String::new(),
            },
            NetDef {
                number: 1,
                name: "NET1".into(),
            },
        ],
        footprints: vec![fp_pad(1, 101, 0.0, 0.0, 1), fp_pad(2, 102, 50.0, 0.0, 1)],
        segments: vec![
            // Chain on TopCopper: T10 -> Arc11 -> T12 -> Via20 -> Bottom T13
            seg(10, (0.0, 0.0), (5.0, 0.0), "TopCopper", 1),
            seg(12, (10.0, 0.0), (15.0, 0.0), "TopCopper", 1),
            seg(13, (15.0, 0.0), (20.0, 0.0), "BottomCopper", 1),
            // Disconnected branch on same NET1 (at Pad2)
            seg(14, (50.0, 0.0), (55.0, 0.0), "TopCopper", 1),
        ],
        vias: vec![via(20, 15.0, 0.0, 1)],
        zones: Vec::new(),
        graphics: Vec::new(),
        texts: Vec::new(),
        free: signex_types::pcb_free::FreePrimitives {
            arcs: vec![arc(11, (5.0, 0.0), (7.5, 1.0), (10.0, 0.0), "TopCopper", 1)],
            pads: Vec::new(),
            dimensions: Vec::new(),
        },
        unknown: Default::default(),
    }
}

#[test]
fn pcb_tab_progressively_expands_arc_to_chain_physical_connection_then_entire_net() {
    let dir = tempfile::TempDir::new().unwrap();
    let (mut app, _path) = open_board(dir.path(), "routed.snxpcb", routed_board());

    // Click the copper arc at its midpoint (7.5, 1.0).
    let seed = ItemRef::Arc(Uuid::from_u128(11));
    pcb_click(&mut app, 7.5, 1.0);
    assert_eq!(pcb_selected(&app), BTreeSet::from([seed]));

    // 1st Tab: contiguous same-layer trace chain (T10 + Arc11 + T12), stopping at Via20 & Pad1.
    press_tab(&mut app);
    assert_eq!(
        pcb_selected(&app),
        BTreeSet::from([
            ItemRef::Track(Uuid::from_u128(10)),
            ItemRef::Arc(Uuid::from_u128(11)),
            ItemRef::Track(Uuid::from_u128(12)),
        ])
    );

    // 2nd Tab: physical connection across Via20 to BottomCopper T13 + endpoint Pad1.
    press_tab(&mut app);
    assert_eq!(
        pcb_selected(&app),
        BTreeSet::from([
            ItemRef::Pad {
                footprint: Uuid::from_u128(1),
                pad: Uuid::from_u128(101),
            },
            ItemRef::Track(Uuid::from_u128(10)),
            ItemRef::Arc(Uuid::from_u128(11)),
            ItemRef::Track(Uuid::from_u128(12)),
            ItemRef::Via(Uuid::from_u128(20)),
            ItemRef::Track(Uuid::from_u128(13)),
        ])
    );

    // 3rd Tab: entire net NET1, pulling in disconnected branch T14 and Pad2.
    press_tab(&mut app);
    assert_eq!(
        pcb_selected(&app),
        BTreeSet::from([
            ItemRef::Pad {
                footprint: Uuid::from_u128(1),
                pad: Uuid::from_u128(101),
            },
            ItemRef::Pad {
                footprint: Uuid::from_u128(2),
                pad: Uuid::from_u128(102),
            },
            ItemRef::Track(Uuid::from_u128(10)),
            ItemRef::Arc(Uuid::from_u128(11)),
            ItemRef::Track(Uuid::from_u128(12)),
            ItemRef::Via(Uuid::from_u128(20)),
            ItemRef::Track(Uuid::from_u128(13)),
            ItemRef::Track(Uuid::from_u128(14)),
        ])
    );
}

#[test]
fn pcb_tab_advances_past_hidden_layer_items_to_visible_net_members() {
    let dir = tempfile::TempDir::new().unwrap();
    let (mut app, _path) = open_board(dir.path(), "hidden_layer.snxpcb", routed_board());

    // Hide BottomCopper so T13 is not selectable, then return to TopCopper.
    send(&mut app, menu_row("prev_layer"));
    send(&mut app, menu_row("toggle_layer_visibility"));
    send(&mut app, menu_row("next_layer"));

    // Click Track 10 at (2.5, 0.0).
    pcb_click(&mut app, 2.5, 0.0);
    assert_eq!(
        pcb_selected(&app),
        BTreeSet::from([ItemRef::Track(Uuid::from_u128(10))])
    );

    // 1st Tab: trace chain on TopCopper.
    press_tab(&mut app);
    assert_eq!(pcb_selected(&app).len(), 3);

    // 2nd Tab: visible physical connection (Pad1, T10, Arc11, T12, Via20 — T13 hidden).
    press_tab(&mut app);
    assert_eq!(pcb_selected(&app).len(), 5);
    assert!(!pcb_selected(&app).contains(&ItemRef::Track(Uuid::from_u128(13))));

    // 3rd Tab: must NOT stall on Stage 2 because T13 was hidden — advances to visible NET1 items!
    press_tab(&mut app);
    assert!(pcb_selected(&app).contains(&ItemRef::Track(Uuid::from_u128(14))));
    assert!(pcb_selected(&app).contains(&ItemRef::Pad {
        footprint: Uuid::from_u128(2),
        pad: Uuid::from_u128(102),
    }));
}

#[test]
fn pcb_tab_expands_unnetted_tracks_and_non_copper_silkscreen_arcs() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut b = routed_board();
    b.footprints.clear();
    b.segments = vec![
        seg(50, (0.0, 0.0), (5.0, 0.0), "TopCopper", 0),
        seg(52, (10.0, 0.0), (15.0, 0.0), "TopCopper", 0),
        seg(53, (15.0, 0.0), (20.0, 0.0), "BottomCopper", 0),
        seg(59, (40.0, 40.0), (45.0, 40.0), "TopCopper", 0),
    ];
    b.vias = vec![via(54, 15.0, 0.0, 0)];
    b.free.arcs = vec![
        arc(51, (5.0, 0.0), (7.5, 1.0), (10.0, 0.0), "TopCopper", 0),
        arc(
            60,
            (0.0, 20.0),
            (5.0, 22.0),
            (10.0, 20.0),
            "TopSilkscreen",
            0,
        ),
    ];
    b.graphics = vec![BoardGraphic {
        uuid: Uuid::from_u128(61),
        graphic_type: "line".into(),
        layer: "TopSilkscreen".into(),
        width: 0.15,
        start: Some(Point::new(10.0, 20.0)),
        end: Some(Point::new(10.0, 30.0)),
        center: None,
        radius: 0.0,
        points: Vec::new(),
        text: String::new(),
        font_size: 0.0,
        locked: false,
        end_cap: Default::default(),
    }];

    let (mut app, _path) = open_board(dir.path(), "unnetted.snxpcb", b);

    // Un-netted copper track: 1st Tab -> chain, 2nd Tab -> physical connection across via.
    pcb_click(&mut app, 2.5, 0.0);
    assert_eq!(
        pcb_selected(&app),
        BTreeSet::from([ItemRef::Track(Uuid::from_u128(50))])
    );
    press_tab(&mut app);
    assert_eq!(
        pcb_selected(&app),
        BTreeSet::from([
            ItemRef::Track(Uuid::from_u128(50)),
            ItemRef::Arc(Uuid::from_u128(51)),
            ItemRef::Track(Uuid::from_u128(52)),
        ])
    );
    press_tab(&mut app);
    assert_eq!(
        pcb_selected(&app),
        BTreeSet::from([
            ItemRef::Track(Uuid::from_u128(50)),
            ItemRef::Arc(Uuid::from_u128(51)),
            ItemRef::Track(Uuid::from_u128(52)),
            ItemRef::Via(Uuid::from_u128(54)),
            ItemRef::Track(Uuid::from_u128(53)),
        ])
    );

    // Non-copper silkscreen arc: Tab selects connected silkscreen graphic line too.
    let silk_arc = ItemRef::Arc(Uuid::from_u128(60));
    pcb_click(&mut app, 5.0, 22.0);
    assert_eq!(pcb_selected(&app), BTreeSet::from([silk_arc]));
    press_tab(&mut app);
    assert_eq!(
        pcb_selected(&app),
        BTreeSet::from([
            silk_arc,
            ItemRef::Graphic {
                graphic: Uuid::from_u128(61),
                kind: pcb_geom::PickKind::of_graphic(BoardGraphicKind::Line),
            },
        ])
    );
}

#[test]
fn pcb_tab_expands_even_when_tab_is_bound_to_next_highlighted_net_item() {
    let dir = tempfile::TempDir::new().unwrap();
    let (mut app, _path) = open_board(dir.path(), "classic_tab.snxpcb", routed_board());

    // Click Track 10, then dispatch `next_highlighted_net_item` (what a
    // Classic-derived custom profile without a PCB Tab override sends on Tab).
    pcb_click(&mut app, 2.5, 0.0);
    assert_eq!(
        pcb_selected(&app),
        BTreeSet::from([ItemRef::Track(Uuid::from_u128(10))])
    );

    send(&mut app, menu_row("next_highlighted_net_item"));
    assert_eq!(
        pcb_selected(&app),
        BTreeSet::from([
            ItemRef::Track(Uuid::from_u128(10)),
            ItemRef::Arc(Uuid::from_u128(11)),
            ItemRef::Track(Uuid::from_u128(12)),
        ])
    );

    send(&mut app, menu_row("next_highlighted_net_item"));
    assert_eq!(
        pcb_selected(&app),
        BTreeSet::from([
            ItemRef::Pad {
                footprint: Uuid::from_u128(1),
                pad: Uuid::from_u128(101),
            },
            ItemRef::Track(Uuid::from_u128(10)),
            ItemRef::Arc(Uuid::from_u128(11)),
            ItemRef::Track(Uuid::from_u128(12)),
            ItemRef::Via(Uuid::from_u128(20)),
            ItemRef::Track(Uuid::from_u128(13)),
        ])
    );
}
