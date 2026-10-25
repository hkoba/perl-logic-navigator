//! Headless end-to-end test of the window: gpui's test platform lays the
//! views out and hit-tests simulated mouse / key events, while a real
//! worker process serves the data. Needs the worker binary (built on
//! demand) and perl.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{KeyBinding, Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px};
use logicnav_protocol::SubRef;

use crate::theme::Theme;
use crate::workspace::{ClearSelection, OpTreeMode, ToggleOpTreeMode, Workspace};

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

/// `target/debug/perl-logicnav-worker`, built if it is missing.
fn worker_binary() -> PathBuf {
    let root = workspace_root();
    let bin = root.join("target/debug/perl-logicnav-worker");
    if !bin.exists() {
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "-p", "perl-logicnav-worker"])
            .current_dir(&root)
            .status()
            .expect("run cargo");
        assert!(status.success(), "building the worker failed");
    }
    bin
}

/// Pump the executor until `cond` holds (the worker answers on real
/// threads, so wall-clock waiting is needed).
fn wait_until(cx: &mut VisualTestContext, what: &str, mut cond: impl FnMut(&mut VisualTestContext) -> bool) {
    let start = Instant::now();
    loop {
        cx.run_until_parked();
        if cond(cx) {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

const NAV_W: f32 = 280.;
const ROW_H: f32 = 18.;
const TITLE_H: f32 = 22.;

fn source_line_y(line: u32) -> gpui::Pixels {
    px(TITLE_H + (line as f32 - 1.) * ROW_H + ROW_H / 2.)
}

#[gpui::test]
fn select_if_block_shows_truth_table(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let script = workspace_root().join("examples/perl/guard.pl").to_string_lossy().into_owned();

    cx.executor().allow_parking();
    cx.update(|cx| {
        Theme::install(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-t", ToggleOpTreeMode, Some("Workspace")),
            KeyBinding::new("escape", ClearSelection, Some("Workspace")),
        ]);
    });
    let (ws, cx) = cx.add_window_view(|_, cx| Workspace::new(vec![script.clone()], cx));
    cx.update(|window, cx| {
        let h = ws.read(cx).focus_handle_for_test();
        window.focus(&h);
    });

    // hello → load → source, subs, main IR
    wait_until(cx, "the program to load", |cx| {
        cx.update(|_, cx| {
            let s = &ws.read(cx).session;
            s.current_source().is_some() && !s.subs.is_empty() && s.ir.is_some()
        })
    });
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert_eq!(s.current_file.as_deref(), Some(script.as_str()));
        assert_eq!(s.current_sub, Some(SubRef::Main));
        assert!(s.subs.iter().any(|x| x.name == "classify"));
        assert!(s.current_source().unwrap().cop_lines.contains(&7));
        assert!(!s.subs.iter().any(|x| x.package == "DB" && x.name == "DB"), "DB::DB stub hidden");
    });

    // click line 9 (`if ($y) {`), shift-click line 12 (`}`)
    let x = px(NAV_W + 160.);
    let b9 = cx.debug_bounds("source-line-9").expect("line 9 was laid out");
    assert!(b9.contains(&point(x, source_line_y(9))), "click lands on line 9: {b9:?}");
    cx.simulate_mouse_down(point(x, source_line_y(9)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(point(x, source_line_y(9)), MouseButton::Left, Modifiers::default());
    let shift = Modifiers { shift: true, ..Default::default() };
    cx.simulate_mouse_down(point(x, source_line_y(12)), MouseButton::Left, shift);
    cx.simulate_mouse_up(point(x, source_line_y(12)), MouseButton::Left, shift);
    cx.run_until_parked();
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert_eq!(s.selection_range(), Some((9, 12)));
        assert_eq!(s.current_sub, Some(SubRef::Named { name: "main::classify".into() }), "sub under the selection");
    });

    // the truth table arrives after the debounce
    cx.executor().advance_clock(Duration::from_millis(300));
    wait_until(cx, "the truth table", |cx| cx.update(|_, cx| ws.read(cx).session.logic.is_some()));
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        let r = s.logic.as_ref().unwrap().as_ref().expect("logic result");
        assert_eq!(r.target, SubRef::Named { name: "main::classify".into() });
        assert_eq!(r.range.lines, (9, 11));
        assert!(r.range.snapped);
        assert_eq!(r.range.logic.conds, ["$y"]);
        let kinds: Vec<&str> = r.range.logic.paths.iter().map(|p| p.kind.as_str()).collect();
        assert_eq!(kinds, ["return", "fallthrough"]);
        assert_eq!(s.ir.as_ref().unwrap().sub_ref, SubRef::Named { name: "main::classify".into() });
    });

    // ctrl-t switches the OpTree to exec order; the first row is the sub's start op
    cx.simulate_keystrokes("ctrl-t");
    cx.update(|_, cx| {
        let w = ws.read(cx);
        assert_eq!(w.optree_mode, OpTreeMode::Exec);
        let ir = w.session.ir.as_ref().unwrap();
        assert_eq!(w.optree_rows.first().map(|r| r.id), ir.ir.start_id);
        assert!(w.optree_rows.iter().any(|r| r.other.is_some()), "a branch (and/or) shows its target");
    });

    // clicking an OpTree row selects that op and highlights its line
    let width = cx.update(|window, _| window.bounds().size.width);
    let row_ix = cx.update(|_, cx| {
        ws.read(cx).optree_rows.iter().position(|r| r.line.is_some()).unwrap()
    });
    let (row_id, row_line) = cx.update(|_, cx| {
        let r = &ws.read(cx).optree_rows[row_ix];
        (r.id, r.line.unwrap())
    });
    cx.simulate_click(
        point(width - px(420. - 60.), px(TITLE_H + row_ix as f32 * ROW_H + ROW_H / 2.)),
        Modifiers::default(),
    );
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert_eq!(s.selected_op, Some(row_id));
        assert_eq!(s.op_line(row_id), Some(row_line));
    });

    // escape clears the selection and the table
    cx.simulate_keystrokes("escape");
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert_eq!(s.selection, None);
        assert!(s.logic.is_none());
    });
}
