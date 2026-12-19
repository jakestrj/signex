//! #2389 — length tuning: a track becomes an accordion that brings its net
//! to the target, on the side clear of other nets, in one undo step that
//! passes the design rule check.

use pcb_geom::{CopperItem, net_routed_length_mm};
use signex_drc::DrcRules;
use uuid::Uuid;

use super::tests::{board, track};
use super::*;
use crate::pcb::{BoardEngine, BoardItemId};

const TRACK: u128 = 11;

/// Net A's 20 mm track along y = 0 and a net-B track 2 mm above its middle.
fn tuning_board() -> PcbBoard {
    board(
        Vec::new(),
        vec![
            track(TRACK, (0.0, 0.0), (20.0, 0.0), 1),
            track(12, (5.0, 2.0), (15.0, 2.0), 2),
        ],
    )
}

fn tune(
    board: &PcbBoard,
    rules: &DrcRules,
    target_mm: f64,
) -> Result<Vec<BoardCommand>, TuneRefusal> {
    let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
    let meander = Meander {
        clearance: &clearance,
        reach: rules.widest_clearance(),
        pitch_mm: 1.0,
        amplitude_mm: 3.0,
    };
    tune_length(
        board,
        Uuid::from_u128(TRACK),
        target_mm,
        &meander,
        Uuid::now_v7,
    )
}

#[test]
fn tuning_reaches_the_target_on_the_clear_side_in_one_step() {
    let board = tuning_board();
    let before = serde_json::to_string(&board).unwrap();
    let rules = DrcRules::for_board(&board, &[]).unwrap();
    let commands = tune(&board, &rules, 26.0).expect("tuned");
    let mut engine = BoardEngine::new(board, 1);
    engine.execute_batch(commands).unwrap();
    let tuned = engine.board();
    let length = net_routed_length_mm(tuned, 1).unwrap();
    assert!((length - 26.0).abs() < 1.0e-3, "net length {length}");
    let net_a: Vec<_> = tuned.segments.iter().filter(|s| s.net == 1).collect();
    assert_eq!(net_a.len(), 5, "one bump: five tracks");
    assert!(
        net_a.iter().all(|s| s.start.y <= 0.0 && s.end.y <= 0.0),
        "the bump goes down, away from the net-B track"
    );
    let report = signex_drc::run(tuned, &rules);
    assert!(report.is_clean(), "{:?}", report.violations);
    engine.undo().unwrap();
    assert_eq!(serde_json::to_string(engine.board()).unwrap(), before);
}

#[test]
fn tuning_refuses_a_net_long_enough_or_a_track_too_short() {
    let board = tuning_board();
    let rules = DrcRules::for_board(&board, &[]).unwrap();
    let long_enough = tune(&board, &rules, 15.0);
    assert!(
        matches!(
            long_enough,
            Err(TuneRefusal::LongEnough { current_mm }) if (current_mm - 20.0).abs() < 1.0e-9
        ),
        "{long_enough:?}"
    );
    assert_eq!(tune(&board, &rules, 200.0), Err(TuneRefusal::TooShort));
}

#[test]
fn tuning_refuses_a_shortfall_smaller_than_one_meander() {
    // A 1 mm pitch: a bump is at least 0.5 mm tall and adds 1 mm.
    let board = tuning_board();
    let rules = DrcRules::for_board(&board, &[]).unwrap();
    let refused = tune(&board, &rules, 20.05);
    assert!(
        matches!(
            refused,
            Err(TuneRefusal::TooLittle { least_mm }) if (least_mm - 1.0).abs() < 1.0e-9
        ),
        "{refused:?}"
    );
}

/// Net `net` tuned to `target_mm` with [`tune`]'s accordion.
fn tune_whole_net(
    board: &PcbBoard,
    rules: &DrcRules,
    net: u32,
    target_mm: f64,
) -> Result<Vec<BoardCommand>, TuneRefusal> {
    let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
    let meander = Meander {
        clearance: &clearance,
        reach: rules.widest_clearance(),
        pitch_mm: 1.0,
        amplitude_mm: 3.0,
    };
    tune_net(board, net, target_mm, &meander, Uuid::now_v7)
}

#[test]
fn tuning_refuses_a_locked_track() {
    let mut board = tuning_board();
    board.segments[0].locked = true;
    let rules = DrcRules::for_board(&board, &[]).unwrap();
    assert_eq!(
        tune(&board, &rules, 26.0),
        Err(TuneRefusal::Locked(vec![format!(
            "track {}",
            Uuid::from_u128(TRACK)
        )]))
    );
    assert_eq!(
        tune_whole_net(&board, &rules, 1, 26.0),
        Err(TuneRefusal::Locked(vec![format!(
            "track {}",
            Uuid::from_u128(TRACK)
        )])),
        "a net whose only track is locked is refused as locked"
    );
}

#[test]
fn net_tuning_passes_over_a_locked_track_and_the_meander_is_unlocked() {
    // Net A: a locked 20 mm track and an unlocked 15 mm one below it.
    let mut board = board(
        Vec::new(),
        vec![
            track(TRACK, (0.0, 0.0), (20.0, 0.0), 1),
            track(13, (0.0, -10.0), (15.0, -10.0), 1),
        ],
    );
    board.segments[0].locked = true;
    let locked = board.segments[0].clone();
    let rules = DrcRules::for_board(&board, &[]).unwrap();
    let commands = tune_whole_net(&board, &rules, 1, 41.0).expect("the unlocked track is tuned");
    for command in &commands {
        match command {
            BoardCommand::DeleteItems { items } => {
                assert_eq!(items, &[BoardItemId::Segment(Uuid::from_u128(13))]);
            }
            BoardCommand::AddItems { items } => assert!(
                items
                    .iter()
                    .all(|item| matches!(item, BoardItem::Segment(s) if !s.locked && s.net == 1))
            ),
            other => panic!("unexpected {other:?}"),
        }
    }
    let mut engine = BoardEngine::new(board, 1);
    engine.execute_batch(commands).unwrap();
    assert!(
        engine.board().segments.contains(&locked),
        "the locked track stays as it was"
    );
}

#[test]
fn tuning_counts_via_barrel_z_length() {
    // 10 mm on TopCopper + through via (1.6 mm barrel) + 10 mm on BottomCopper
    // has matched length 21.6 mm, so targeting 21.0 mm is already long enough.
    let mut top = track(TRACK, (0.0, 0.0), (10.0, 0.0), 1);
    top["layer"] = serde_json::json!("TopCopper");
    let mut bot = track(14, (10.0, 0.0), (20.0, 0.0), 1);
    bot["layer"] = serde_json::json!("BottomCopper");
    let mut board = board(Vec::new(), vec![top, bot]);
    board.thickness = 1.6;
    board.vias.push(
        serde_json::from_value(serde_json::json!({
            "uuid": Uuid::from_u128(99),
            "position": {"x": 10.0, "y": 0.0},
            "diameter": 0.6,
            "drill": 0.3,
            "layers": ["TopCopper", "BottomCopper"],
            "net": 1
        }))
        .unwrap(),
    );
    let rules = DrcRules::for_board(&board, &[]).unwrap();
    match tune_whole_net(&board, &rules, 1, 21.0) {
        Err(TuneRefusal::LongEnough { current_mm }) => {
            assert!(
                current_mm > 21.4 && current_mm < 21.7,
                "expected ~21.55 mm (20 mm copper + via barrel Z), got {current_mm}"
            );
        }
        other => panic!("expected LongEnough, got {other:?}"),
    }
}

#[test]
fn tune_nets_skips_a_net_with_no_tracks() {
    let board = tuning_board();
    let rules = DrcRules::for_board(&board, &[]).unwrap();
    let clearance = |a: &CopperItem, b: &CopperItem| rules.clearance_between(a, b);
    let meander = Meander {
        clearance: &clearance,
        reach: rules.widest_clearance(),
        pitch_mm: 1.0,
        amplitude_mm: 3.0,
    };
    let tuned = tune_nets(&board, &[99, 1], 26.0, &meander, Uuid::now_v7).expect("net 1 tuned");
    assert_eq!(tuned.skipped, vec![(99, TuneRefusal::NoTrack)]);
    let mut engine = BoardEngine::new(board, 1);
    engine.execute_batch(tuned.commands).unwrap();
    let length = net_routed_length_mm(engine.board(), 1).unwrap();
    assert!((length - 26.0).abs() < 1.0e-3, "net length {length}");
}

#[test]
fn tune_length_retries_with_more_lower_bumps_when_tall_bump_is_blocked() {
    // Net A's 20 mm track along y = 0; net B rails at y = ±2.0 mm leave room
    // for 1.5 mm bumps (2 bumps add 6 mm) but block the default 1-bump 3 mm
    // tall meander.
    let board = board(
        Vec::new(),
        vec![
            track(TRACK, (0.0, 0.0), (20.0, 0.0), 1),
            track(12, (0.0, 2.0), (20.0, 2.0), 2),
            track(13, (0.0, -2.0), (20.0, -2.0), 2),
        ],
    );
    let rules = DrcRules::for_board(&board, &[]).unwrap();
    let commands = tune(&board, &rules, 26.0).expect("fits with lower bumps");
    let mut engine = BoardEngine::new(board, 1);
    engine.execute_batch(commands).unwrap();
    let tuned = engine.board();
    let length = net_routed_length_mm(tuned, 1).unwrap();
    assert!((length - 26.0).abs() < 1.0e-3, "net length {length}");
    let report = signex_drc::run(tuned, &rules);
    assert!(report.is_clean(), "{:?}", report.violations);
}
