//! Headless end-to-end test of the window: gpui's test platform lays the
//! views out and hit-tests simulated mouse / key events, while a real
//! worker process serves the data. Needs the worker binary (built on
//! demand) and perl.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{Entity, KeyBinding, Modifiers, MouseButton, TestAppContext, VisualTestContext, WindowHandle, point, px};
use logicnav_protocol::{Anchor, BreakpointSpec, FileKey, Identity, SubRef};

use crate::theme::Theme;
use crate::session::{NodeState, RunState};
use crate::session_file::{SavedCol, SavedTruth, SessionDoc};
use crate::settings::Settings;
use crate::truth_table::{CellStyle, ColState, RowArea};
use crate::truth_view::TruthWindow;
use crate::workspace::{
    ClearSelection, CloseTruthWindow, CursorDown, CursorLeft, CursorRight, CursorUp, CycleIdentity, ExtendDown,
    FocusEval, Launch, NavKey, NavRow, OpTreeMode, OpenTruthTable, Pane, RunOrContinue, SaveSession, StepLine,
    StepOver, ToggleBreakpoint, ToggleOpTreeMode, Workspace,
};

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

/// ctrl-shift-t: a truth-table window for the current selection; returns
/// its handle and a test context for it, once its table has arrived.
fn open_truth_window(
    cx: &mut VisualTestContext,
    ws: &Entity<Workspace>,
) -> (Entity<TruthWindow>, WindowHandle<TruthWindow>, VisualTestContext) {
    let before = cx.update(|_, cx| ws.read(cx).truth_windows.len());
    cx.simulate_keystrokes("ctrl-shift-t");
    cx.run_until_parked();
    let handle = cx.update(|_, cx| {
        let w = ws.read(cx);
        assert_eq!(w.truth_windows.len(), before + 1, "a truth-table window opened");
        *w.truth_windows.last().unwrap()
    });
    // the view is read through its entity: a window's own slot is empty
    // while that window is being updated
    let view = cx.update(|_, cx| handle.root(cx).unwrap());
    let mut tcx = VisualTestContext::from_window(handle.into(), cx);
    wait_until(&mut tcx, "the truth table", |cx| cx.update(|_, cx| view.read(cx).logic.is_some()));
    (view, handle, tcx)
}

/// A selector built at run time (`debug_bounds` wants a `&'static str`).
fn sel(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// The console entry holding a reference that arrives after the first
/// `before` entries.
fn wait_for_ref_entry(cx: &mut VisualTestContext, ws: &Entity<Workspace>, before: usize) -> u64 {
    let start = Instant::now();
    loop {
        cx.run_until_parked();
        let (found, tail) = cx.update(|_, cx| {
            let s = &ws.read(cx).session;
            let c = &s.console;
            (
                c[before..].iter().any(|e| !e.handles.is_empty()),
                (s.status.clone(), s.run_state, c.iter().map(|e| (e.text.to_string(), e.handles.clone())).collect::<Vec<_>>()),
            )
        });
        if found {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "timed out waiting for an eval result with a reference; console: {tail:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
    cx.update(|_, cx| ws.read(cx).session.console.iter().rev().find(|e| !e.handles.is_empty()).unwrap().id)
}

const NAV_W: f32 = 280.;
const ROW_H: f32 = 18.;
const TITLE_H: f32 = 22.;
const TOOLBAR_H: f32 = 28.;

/// Centre of a source row: the source column has the toolbar above the
/// panel title.
fn source_line_y(line: u32) -> gpui::Pixels {
    px(TOOLBAR_H + TITLE_H + (line as f32 - 1.) * ROW_H + ROW_H / 2.)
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
            KeyBinding::new("ctrl-shift-t", OpenTruthTable, Some("Workspace")),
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

    // navigator: library files hidden by default, shown on toggle, filtered by text
    let file_labels = |cx: &mut VisualTestContext| -> Vec<String> {
        cx.update(|_, cx| {
            ws.read(cx)
                .nav_rows()
                .iter()
                .filter_map(|r| match r {
                    NavRow::File { label, .. } => Some(label.clone()),
                    NavRow::Sub { .. } => None,
                })
                .collect()
        })
    };
    let sub_labels = |cx: &mut VisualTestContext| -> Vec<String> {
        cx.update(|_, cx| {
            ws.read(cx)
                .nav_rows()
                .iter()
                .filter_map(|r| match r {
                    NavRow::Sub { label, .. } => Some(label.clone()),
                    NavRow::File { .. } => None,
                })
                .collect()
        })
    };
    assert_eq!(file_labels(cx), ["guard.pl"], "only the program by default");
    let own_subs = sub_labels(cx);
    cx.update(|_, cx| ws.update(cx, |w, _| w.session.show_libs = true));
    assert!(file_labels(cx).iter().any(|l| l == "strict.pm"), "{:?}", file_labels(cx));
    // other files start folded: their subs appear once the file is unfolded
    assert_eq!(sub_labels(cx), own_subs, "library files are folded");
    let strict = cx.update(|_, cx| {
        ws.read(cx).session.files.iter().find(|f| f.path.ends_with("/strict.pm")).unwrap().path.clone()
    });
    cx.update(|_, cx| ws.update(cx, |w, cx| w.toggle_nav_file(&strict, true, cx)));
    assert!(sub_labels(cx).len() > own_subs.len(), "{:?}", sub_labels(cx));
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.current_file.as_deref(), Some(strict.as_str())));
    cx.update(|_, cx| ws.update(cx, |w, cx| w.toggle_nav_file(&strict, false, cx)));
    assert_eq!(sub_labels(cx), own_subs, "the current file folds too");
    cx.update(|_, cx| ws.update(cx, |w, cx| w.open_file(script.clone(), Some(1), cx)));
    wait_until(cx, "the program's source again", |cx| {
        cx.update(|_, cx| ws.read(cx).session.current_file.as_deref() == Some(script.as_str()))
    });
    assert_eq!(sub_labels(cx), own_subs, "still folded once another file is current");
    cx.update(|_, cx| ws.update(cx, |w, _| w.session.show_libs = false));
    cx.update(|_, cx| ws.update(cx, |w, _| w.session.nav_filter = "CLASS".into()));
    assert_eq!(sub_labels(cx), ["classify  L6"], "case-insensitive sub filter");
    cx.update(|_, cx| ws.update(cx, |w, _| w.session.nav_filter = "guard".into()));
    assert!(sub_labels(cx).len() >= 5, "a file match keeps all its subs: {:?}", sub_labels(cx));
    cx.update(|_, cx| ws.update(cx, |w, _| w.session.nav_filter.clear()));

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

    // ctrl-shift-t opens a truth-table window for the selection
    let (tw, _th, mut tcx) = open_truth_window(cx, &ws);
    tcx.update(|_, cx| {
        let t = tw.read(cx);
        assert_eq!((t.file.as_str(), t.range, t.identity), (script.as_str(), (9, 12), Identity::Strict));
        let r = t.logic.as_ref().unwrap().as_ref().expect("logic result");
        assert_eq!(r.target, SubRef::Named { name: "main::classify".into() });
        assert_eq!(r.range.lines, (9, 11));
        assert!(r.range.snapped);
        assert_eq!(r.range.logic.conds, ["$y"]);
        let kinds: Vec<&str> = r.range.logic.paths.iter().map(|p| p.kind.as_str()).collect();
        assert_eq!(kinds, ["return", "fallthrough"]);
        assert_eq!(t.window_title(), "Truth table: main::classify L9-11 (guard.pl)");
        assert!(t.cells_as_text(), "one short condition: the cells spell it");
        assert_eq!(ws.read(cx).session.ir.as_ref().unwrap().sub_ref, SubRef::Named { name: "main::classify".into() });
    });
    // the outcome cells: the statements on the route, then the outcome;
    // the chip switches them to the outcome alone
    let labels = |cx: &mut VisualTestContext| -> Vec<String> {
        cx.update(|_, cx| {
            tw.update(cx, |t, _| {
                let style = t.cell_style;
                let table = t.truth.as_mut().expect("table");
                (0..2).map(|r| table.cell_label(r, style)).collect()
            })
        })
    };
    assert_eq!(labels(&mut tcx), ["", "note(); return \"both\""], "a plain fall-through is left out");
    tcx.update(|_, cx| assert_eq!(tw.read(cx).truth.as_ref().unwrap().common_text(), ""));
    let chip = tcx.debug_bounds("truth-outcome").expect("outcome chip");
    tcx.simulate_click(chip.center(), Modifiers::default());
    tcx.run_until_parked();
    tcx.update(|_, cx| assert_eq!(tw.read(cx).cell_style, CellStyle::Exit));
    assert_eq!(labels(&mut tcx), ["#1 L11 fallthrough", "#0 L11 return \"both\""]);

    // right-click inside the selection: the context menu keeps the
    // selection; "by variable" opens a second window with that identity
    cx.simulate_mouse_down(point(x, source_line_y(10)), MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(point(x, source_line_y(10)), MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        let w = ws.read(cx);
        assert!(w.context_menu.is_some());
        assert_eq!(w.session.selection_range(), Some((9, 12)));
    });
    let item = cx.debug_bounds("menu-truth-var").expect("menu item laid out");
    cx.simulate_click(item.center(), Modifiers::default());
    cx.run_until_parked();
    let tw2 = cx.update(|_, cx| {
        let w = ws.read(cx);
        assert!(w.context_menu.is_none(), "the menu closes");
        assert_eq!(w.truth_windows.len(), 2);
        *w.truth_windows.last().unwrap()
    });
    cx.update(|_, cx| assert_eq!(tw2.root(cx).unwrap().read(cx).identity, Identity::Var));
    // right-click outside the selection selects that line
    cx.simulate_mouse_down(point(x, source_line_y(7)), MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(point(x, source_line_y(7)), MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.selection_range(), Some((7, 7))));
    cx.simulate_keystrokes("escape");
    cx.update(|_, cx| assert!(ws.read(cx).context_menu.is_none(), "escape closes the menu"));

    // the source title's chip cycles the tab width 4 → 2 → 8
    cx.update(|_, cx| assert_eq!(ws.read(cx).tab_width, 4));
    for want in [2, 8, 4] {
        let chip = cx.debug_bounds("source-tab").expect("tab chip");
        cx.simulate_click(chip.center(), Modifiers::default());
        cx.update(|_, cx| assert_eq!(ws.read(cx).tab_width, want));
    }

    // the OpTree is shown by default; ctrl-t switches it to exec order; the
    // first row is the sub's start op
    cx.update(|_, cx| assert!(ws.read(cx).show_optree));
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

    // escape clears the selection; the windows stay
    cx.simulate_keystrokes("escape");
    cx.update(|_, cx| {
        let w = ws.read(cx);
        assert_eq!(w.session.selection, None);
        assert_eq!(w.truth_windows.len(), 2);
        assert!(tw2.read(cx).is_ok());
    });
}

/// Gutter click → breakpoint, F5 → stop, `perl>` eval of a lexical,
/// F10 → next line, F5 → exit.
#[gpui::test]
fn breakpoint_stop_eval_and_step(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let script = workspace_root().join("examples/perl/guard.pl").to_string_lossy().into_owned();

    cx.executor().allow_parking();
    cx.update(|cx| {
        Theme::install(cx);
        cx.bind_keys([
            KeyBinding::new("f5", RunOrContinue, Some("Workspace")),
            KeyBinding::new("f10", StepOver, Some("Workspace")),
            KeyBinding::new("f11", StepLine, Some("Workspace")),
            KeyBinding::new("f9", ToggleBreakpoint, Some("Workspace")),
            KeyBinding::new("ctrl-e", FocusEval, Some("Workspace")),
            KeyBinding::new("escape", ClearSelection, Some("Workspace")),
            KeyBinding::new("up", CursorUp, Some("Workspace")),
            KeyBinding::new("down", CursorDown, Some("Workspace")),
        ]);
    });
    // classify(1, 1) reaches the `if ($y)` block
    let args = vec![script.clone(), "1".into(), "1".into()];
    let (ws, cx) = cx.add_window_view(|_, cx| Workspace::new(args, cx));
    cx.update(|window, cx| {
        let h = ws.read(cx).focus_handle_for_test();
        window.focus(&h);
    });
    wait_until(cx, "the program to load", |cx| {
        cx.update(|_, cx| {
            let s = &ws.read(cx).session;
            s.current_source().is_some() && !s.subs.is_empty() && s.ir.is_some() && s.run_state == RunState::Loaded
        })
    });

    // click the gutter of line 10 (`note();`)
    let g10 = cx.debug_bounds("gutter-10").expect("gutter of line 10 laid out");
    let p = point(g10.left() + px(20.), source_line_y(10));
    assert!(g10.contains(&p), "gutter click point {p:?} in {g10:?}");
    cx.simulate_mouse_down(p, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(p, MouseButton::Left, Modifiers::default());
    wait_until(cx, "the breakpoint", |cx| cx.update(|_, cx| !ws.read(cx).session.breakpoints.is_empty()));
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert_eq!(s.breakpoints[0].line, 10);
        assert_eq!(s.breakpoints[0].file, script);
        assert_eq!(s.selection, None, "a gutter click does not select the line");
    });
    // F9 on the selected line toggles too: select line 13, F9, F9
    cx.simulate_click(point(px(NAV_W + 200.), source_line_y(13)), Modifiers::default());
    cx.simulate_keystrokes("f9");
    wait_until(cx, "the second breakpoint", |cx| cx.update(|_, cx| ws.read(cx).session.breakpoints.len() == 2));
    cx.simulate_keystrokes("f9");
    wait_until(cx, "its removal", |cx| cx.update(|_, cx| ws.read(cx).session.breakpoints.len() == 1));
    cx.simulate_keystrokes("escape");

    // run → stop at the breakpoint, in classify, with the stack
    cx.simulate_keystrokes("f5");
    wait_until(cx, "the stop", |cx| cx.update(|_, cx| ws.read(cx).session.run_state == RunState::Stopped));
    wait_until(cx, "the stack and IR", |cx| {
        cx.update(|_, cx| {
            let s = &ws.read(cx).session;
            !s.stack.is_empty() && s.ir.as_ref().is_some_and(|ir| ir.sub_ref == SubRef::Named { name: "main::classify".into() })
        })
    });
    // the stack view: the stop, then the caller; clicking a frame shows it
    assert!(cx.debug_bounds("stack-0").is_some(), "the stop frame is listed");
    let caller = cx.debug_bounds("stack-1").expect("the caller is listed");
    cx.simulate_click(caller.center(), Modifiers::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert_eq!(s.current_sub, Some(SubRef::Main), "the caller is the main program");
        assert_eq!(s.current_file.as_deref(), Some(script.as_str()));
        assert_eq!(s.stack[1].line, 26, "the call site: {:?}", s.stack);
    });
    // the click made the stack the cursor pane: up / down walk the frames
    cx.update(|_, cx| assert_eq!(ws.read(cx).pane, Pane::Stack));
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert_eq!(s.current_sub, Some(SubRef::Named { name: "main::classify".into() }), "up: the stop frame");
    });
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.current_sub, Some(SubRef::Main), "down: the caller"));
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.current_sub, Some(SubRef::Main), "down at the end stays"));
    let stop = cx.debug_bounds("stack-0").expect("stop frame");
    cx.simulate_click(stop.center(), Modifiers::default());
    cx.run_until_parked();
    wait_until(cx, "the sub's IR again", |cx| {
        cx.update(|_, cx| {
            let s = &ws.read(cx).session;
            s.ir.as_ref().is_some_and(|ir| ir.sub_ref == SubRef::Named { name: "main::classify".into() })
        })
    });
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        let st = s.stopped.as_ref().expect("stopped params");
        assert_eq!((st.line, st.depth), (10, 1));
        assert_eq!(s.current_sub, Some(SubRef::Named { name: "main::classify".into() }));
        assert_eq!(s.stop_line_here(), Some(10));
        assert_eq!(s.stack.len(), 2);
        assert_eq!(s.stack[1].name, "main");
        assert_eq!(s.selected_op.and_then(|id| s.op_line(id)), Some(10), "the stopped statement's op is selected");
        assert!(s.console_has("log: go"), "program output before the stop: {:?}", s.console);
    });

    // eval `$y` in the stopped frame
    cx.simulate_keystrokes("ctrl-e");
    cx.simulate_input("$y + 41");
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.eval_input, "$y + 41"));
    cx.simulate_keystrokes("enter");
    wait_until(cx, "the eval result", |cx| cx.update(|_, cx| ws.read(cx).session.console_has("=> 42")));
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.eval_input, ""));

    // a reference: one row per value, expandable in place
    let before = cx.update(|_, cx| ws.read(cx).session.console.len());
    cx.simulate_input("{c => undef, a => [1, {b => 2}]}");
    cx.simulate_keystrokes("enter");
    let entry_id = wait_for_ref_entry(cx, &ws, before);
    let top = cx.debug_bounds(sel(format!("value-{entry_id}-0"))).expect("the hash row");
    cx.update(|_, cx| {
        let e = ws.read(cx).session.console.iter().find(|e| e.id == entry_id).unwrap();
        assert!(e.text.starts_with("=> HASH(0x"), "{}", e.text);
        assert!(e.text.ends_with(") {a: […], c: undef}"), "{}", e.text);
        assert_eq!(e.values[0].state, NodeState::Collapsed);
        assert_eq!(e.handles.len(), 1);
    });
    cx.simulate_click(top.center(), Modifiers::default());
    wait_until(cx, "the hash's elements", |cx| {
        cx.update(|_, cx| {
            let e = ws.read(cx).session.console.iter().find(|e| e.id == entry_id).unwrap();
            matches!(&e.values[0].state, NodeState::Expanded { entries, .. } if entries.len() == 2)
        })
    });
    cx.update(|_, cx| {
        let e = ws.read(cx).session.console.iter().find(|e| e.id == entry_id).unwrap();
        let NodeState::Expanded { entries, total, .. } = &e.values[0].state else { panic!() };
        assert_eq!((*total, entries[0].0.as_str(), entries[1].0.as_str()), (2, "a", "c"));
        assert_eq!(e.handles.len(), 2, "the array under `a` is held too");
    });
    // the nested array, then fold the hash: its rows go, its elements stay
    let a_row = cx.debug_bounds(sel(format!("value-{entry_id}-0.0"))).expect("the `a` row");
    cx.simulate_click(a_row.center(), Modifiers::default());
    wait_until(cx, "the array's elements", |cx| {
        cx.update(|_, cx| {
            let e = ws.read(cx).session.console.iter().find(|e| e.id == entry_id).unwrap();
            let NodeState::Expanded { entries, .. } = &e.values[0].state else { return false };
            matches!(&entries[0].1.state, NodeState::Expanded { entries, .. } if entries.len() == 2)
        })
    });
    assert!(cx.debug_bounds(sel(format!("value-{entry_id}-0.0.1"))).is_some(), "the inner hash row");
    cx.simulate_click(top.center(), Modifiers::default());
    cx.update(|_, cx| {
        let e = ws.read(cx).session.console.iter().find(|e| e.id == entry_id).unwrap();
        assert!(matches!(&e.values[0].state, NodeState::Expanded { shown: false, .. }));
        let rows = crate::util::console_rows(&ws.read(cx).session.console);
        assert!(!rows.iter().any(|r| r.key == "a: "), "folded: no element rows");
    });

    // a long array is paged: 100 at a time
    let before = cx.update(|_, cx| ws.read(cx).session.console.len());
    cx.simulate_keystrokes("ctrl-e"); // the clicks took the focus
    cx.simulate_input("[1..250]");
    cx.simulate_keystrokes("enter");
    let big_id = wait_for_ref_entry(cx, &ws, before);
    let row = cx.debug_bounds(sel(format!("value-{big_id}-0"))).expect("the array row");
    cx.simulate_click(row.center(), Modifiers::default());
    let expanded_len = |cx: &mut VisualTestContext, id: u64| {
        cx.update(|_, cx| {
            let e = ws.read(cx).session.console.iter().find(|e| e.id == id).unwrap();
            match &e.values[0].state {
                NodeState::Expanded { entries, loading_more: false, .. } => Some(entries.len()),
                _ => None,
            }
        })
    };
    wait_until(cx, "the first page", |cx| expanded_len(cx, big_id) == Some(100));
    // the row is past the panel's few visible rows: scroll to it
    let reveal_more = |cx: &mut VisualTestContext| {
        let ix = cx.update(|_, cx| {
            let rows = crate::util::console_rows(&ws.read(cx).session.console);
            rows.iter().position(|r| matches!(r.kind, crate::util::RowKind::More { .. })).expect("a more row")
        });
        cx.update(|_, cx| ws.update(cx, |w, cx| w.console_reveal_row(ix, cx)));
        cx.run_until_parked();
    };
    reveal_more(cx);
    let more = cx.debug_bounds(sel(format!("more-{big_id}-0"))).expect("the more row");
    cx.simulate_click(more.center(), Modifiers::default());
    wait_until(cx, "the second page", |cx| expanded_len(cx, big_id) == Some(200));
    reveal_more(cx);
    let more = cx.debug_bounds(sel(format!("more-{big_id}-0"))).expect("the more row again");
    cx.simulate_click(more.center(), Modifiers::default());
    wait_until(cx, "the last page", |cx| expanded_len(cx, big_id) == Some(250));
    cx.update(|_, cx| {
        let rows = crate::util::console_rows(&ws.read(cx).session.console);
        assert!(!rows.iter().any(|r| matches!(r.kind, crate::util::RowKind::More { .. })), "all fetched");
    });

    // the console's title is a sash: dragging it up makes the panel taller
    let sash = cx.debug_bounds("console-sash").expect("the sash");
    let h0 = cx.update(|_, cx| ws.read(cx).console_h);
    let p0 = sash.center();
    cx.simulate_mouse_down(p0, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(point(p0.x, p0.y - px(50.)), MouseButton::Left, Modifiers::default());
    cx.update(|_, cx| assert_eq!(ws.read(cx).console_h, h0 + px(50.)));
    cx.simulate_mouse_up(point(p0.x, p0.y - px(50.)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(point(p0.x, p0.y - px(80.)), None, Modifiers::default());
    cx.update(|_, cx| assert_eq!(ws.read(cx).console_h, h0 + px(50.), "released: no more resizing"));

    // escape leaves the input; F10 steps over note() to line 11
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("f10");
    wait_until(cx, "the next stop", |cx| {
        cx.update(|_, cx| ws.read(cx).session.stopped.as_ref().is_some_and(|s| s.line == 11))
    });
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert_eq!(s.run_state, RunState::Stopped);
        assert_eq!(s.stop_line_here(), Some(11));
    });

    // continue to the end
    cx.simulate_keystrokes("f5");
    wait_until(cx, "the exit", |cx| cx.update(|_, cx| matches!(ws.read(cx).session.run_state, RunState::Exited(_))));
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert_eq!(s.run_state, RunState::Exited(0));
        assert!(s.stopped.is_none());
        assert!(s.console_has("both"), "{:?}", s.console);
    });
}

/// Twelve conditions: the table is enumerated from the row index, columns
/// fixed or hidden shrink it, a row click colours the source, and the
/// panel survives moving to the right of the source.
#[gpui::test]
fn many_conds_table_shrinks(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let script = workspace_root().join("examples/perl/many_conds.pl").to_string_lossy().into_owned();

    cx.executor().allow_parking();
    cx.update(|cx| {
        Theme::install(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-shift-t", OpenTruthTable, Some("Workspace")),
            KeyBinding::new("escape", ClearSelection, Some("Workspace")),
            KeyBinding::new("ctrl-w", CloseTruthWindow, Some("TruthWindow")),
        ]);
    });
    let (ws, cx) = cx.add_window_view(|_, cx| Workspace::new(vec![script.clone()], cx));
    cx.update(|window, cx| {
        let h = ws.read(cx).focus_handle_for_test();
        window.focus(&h);
    });
    wait_until(cx, "the program to load", |cx| {
        cx.update(|_, cx| {
            let s = &ws.read(cx).session;
            s.current_source().is_some() && !s.subs.is_empty() && s.ir.is_some()
        })
    });

    // select the guards (lines 7-13) and open their table
    let x = px(NAV_W + 160.);
    cx.simulate_mouse_down(point(x, source_line_y(7)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(point(x, source_line_y(7)), MouseButton::Left, Modifiers::default());
    let shift = Modifiers { shift: true, ..Default::default() };
    cx.simulate_mouse_down(point(x, source_line_y(13)), MouseButton::Left, shift);
    cx.simulate_mouse_up(point(x, source_line_y(13)), MouseButton::Left, shift);
    let (tw, th, mut tcx) = open_truth_window(cx, &ws);
    let tw_rows = tw.clone();
    let rows = move |cx: &mut VisualTestContext| -> RowArea {
        cx.update(|_, cx| tw_rows.update(cx, |t, _| t.truth.as_mut().expect("table").rows()))
    };
    let conds = tcx.update(|_, cx| tw.read(cx).truth.as_ref().unwrap().spec().conds.clone());
    assert_eq!(conds.len(), 12, "{conds:?}");
    assert_eq!(rows(&mut tcx), RowArea::Rows(4096));
    assert!(tcx.debug_bounds("truth-row-0").is_some(), "rows are laid out");
    assert!(tcx.debug_bounds("truth-row-4095").is_none(), "only the visible rows exist");

    // header clicks: all → T only → F only → hidden
    let click = |cx: &mut VisualTestContext, selector: &'static str| {
        let b = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is laid out"));
        cx.simulate_mouse_down(b.center(), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(b.center(), MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
    };
    // the diagonal header is one element; a point at its left edge just
    // above the baseline is in the first label's band
    let click_col0 = |cx: &mut VisualTestContext| {
        let b = cx.debug_bounds("truth-header").expect("truth-header is laid out");
        let at = point(b.origin.x + px(4.), b.bottom() - px(4.));
        cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
    };
    let tw_state = tw.clone();
    let state = |cx: &mut VisualTestContext, c: usize| -> ColState {
        cx.update(|_, cx| tw_state.read(cx).truth.as_ref().unwrap().state(c))
    };
    assert!(tcx.debug_bounds("truth-col-0").is_none(), "no per-column cells");
    tcx.update(|_, cx| assert!(!tw.read(cx).cells_as_text(), "twelve conditions: T / F"));
    // the chip forces the texts, and with them the horizontal header
    // (per-column cells; debug bounds are never forgotten, so only their
    // appearance can be checked), and back
    let chip = tcx.debug_bounds("truth-cells").expect("cells chip");
    tcx.simulate_click(chip.center(), Modifiers::default());
    tcx.run_until_parked();
    tcx.update(|_, cx| assert_eq!(tw.read(cx).cell_texts, Some(true)));
    assert!(tcx.debug_bounds("truth-col-0").is_some(), "forced texts: a horizontal header");
    let chip = tcx.debug_bounds("truth-cells").expect("cells chip");
    tcx.simulate_click(chip.center(), Modifiers::default());
    tcx.run_until_parked();
    tcx.update(|_, cx| assert_eq!(tw.read(cx).cell_texts, Some(false)));
    click_col0(&mut tcx);
    assert_eq!(state(&mut tcx, 0), ColState::FixedTrue);
    assert_eq!(rows(&mut tcx), RowArea::Rows(2048));
    // the first column is now the former second one
    click_col0(&mut tcx);
    assert_eq!(state(&mut tcx, 1), ColState::FixedTrue);
    assert_eq!(rows(&mut tcx), RowArea::Rows(1024));
    tcx.update(|_, cx| {
        tw.update(cx, |t, cx| {
            t.truth_set_col(1, ColState::Shown, cx);
            t.truth_set_col(0, ColState::Hidden, cx);
        })
    });
    assert_eq!(rows(&mut tcx), RowArea::Rows(2048));
    tcx.update(|_, cx| {
        tw.update(cx, |t, _| {
            let t = t.truth.as_mut().unwrap();
            // with `active` hidden, every row may also be "skip"
            let c = t.outcome(0).clone();
            assert!(c.is_mixed(), "{c:?}");
        })
    });

    // clicking a row colours its outcome and condition lines in the main window
    click(&mut tcx, "truth-row-0");
    cx.update(|_, cx| {
        let w = ws.read(cx);
        let h = w.session.path_highlight.as_ref().expect("highlight");
        assert!(h.outcome_lines.contains(&7), "{h:?}");
        assert!(h.cond_lines.contains(&7), "{h:?}");
        assert!(tw.read(cx).truth_selected.is_some());
    });
    click(&mut tcx, "truth-row-0");
    cx.update(|_, cx| assert!(ws.read(cx).session.path_highlight.is_none(), "second click deselects"));

    // with eight columns hidden a row's outcome set lists many paths: the
    // selected-row band is capped and scrolls instead of growing
    tcx.update(|_, cx| {
        tw.update(cx, |t, cx| {
            for c in 1..=8 {
                t.truth_set_col(c, ColState::Hidden, cx);
            }
        })
    });
    click(&mut tcx, "truth-row-0");
    tcx.update(|_, cx| {
        let t = tw.read(cx);
        assert!(t.truth_selected.is_some());
        let max = t.truth_sel_scroll.max_offset();
        assert!(max.height > px(0.), "the band overflows and scrolls: {max:?}");
    });

    // a second window for the same selection, by variable
    cx.update(|_, cx| ws.update(cx, |w, cx| w.open_truth_window(Identity::Var, cx)));
    cx.run_until_parked();
    let th2 = cx.update(|_, cx| {
        let w = ws.read(cx);
        assert_eq!(w.truth_windows.len(), 2);
        *w.truth_windows.last().unwrap()
    });
    cx.update(|_, cx| assert_eq!(th2.root(cx).unwrap().read(cx).identity, Identity::Var));

    // closing the first window (ctrl-w) drops its source colouring
    tcx.simulate_keystrokes("ctrl-w");
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(th.read(cx).is_err(), "the window is gone");
        assert!(th2.read(cx).is_ok());
        assert!(ws.read(cx).session.path_highlight.is_none(), "its highlight went with it");
    });
    assert!(cx.debug_bounds("source-line-7").is_some());

    cx.simulate_keystrokes("escape");
    cx.update(|_, cx| assert!(ws.read(cx).session.selection.is_none()));
}

/// A sub with a prefix, a loop whose body branches and an eval: the
/// outcome cells trace every statement, the loop body nested and
/// filtered by the row's values of its conditions.
#[gpui::test]
fn trace_loop_rows(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let script = workspace_root().join("examples/perl/trace_loop.pl").to_string_lossy().into_owned();

    cx.executor().allow_parking();
    cx.update(|cx| {
        Theme::install(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-shift-t", OpenTruthTable, Some("Workspace")),
            KeyBinding::new("escape", ClearSelection, Some("Workspace")),
        ]);
    });
    let (ws, cx) = cx.add_window_view(|_, cx| Workspace::new(vec![script.clone()], cx));
    cx.update(|window, cx| {
        let h = ws.read(cx).focus_handle_for_test();
        window.focus(&h);
    });
    wait_until(cx, "the program to load", |cx| {
        cx.update(|_, cx| {
            let s = &ws.read(cx).session;
            s.current_source().is_some() && !s.subs.is_empty() && s.ir.is_some()
        })
    });

    // the body of `count`: lines 8-19
    let x = px(NAV_W + 160.);
    cx.simulate_mouse_down(point(x, source_line_y(8)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(point(x, source_line_y(8)), MouseButton::Left, Modifiers::default());
    let shift = Modifiers { shift: true, ..Default::default() };
    cx.simulate_mouse_down(point(x, source_line_y(19)), MouseButton::Left, shift);
    cx.simulate_mouse_up(point(x, source_line_y(19)), MouseButton::Left, shift);
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.selection_range(), Some((8, 19))));
    let (tw, _th, mut tcx) = open_truth_window(cx, &ws);
    let conds = tcx.update(|_, cx| tw.read(cx).truth.as_ref().unwrap().spec().conds.clone());
    assert_eq!(conds, ["$x", "$it", "$it eq \"stop\""]);
    let label = |cx: &mut VisualTestContext, r: u32| -> String {
        cx.update(|_, cx| {
            tw.update(cx, |t, _| {
                let style = t.cell_style;
                t.truth.as_mut().expect("table").cell_label(r, style)
            })
        })
    };
    // the statements every route starts with are shown once, over the column
    tcx.update(|_, cx| {
        assert_eq!(tw.read(cx).truth.as_ref().unwrap().common_text(), "my ($x, @items) = @_; setup()");
    });
    // $x = T, $it = T, $it eq "stop" = F (first column is the high bit)
    assert_eq!(
        label(&mut tcx, 0b110),
        "my $n = 0; for my $it (@items) { tally($it); ++$n }; eval { risky() }; return $n"
    );
    assert_eq!(label(&mut tcx, 0b100), "my $n = 0; for my $it (@items) { next }; eval { risky() }; return $n");
    assert_eq!(label(&mut tcx, 0b011), "return 0");
    // with $it hidden the body statements that depend on it are unsure
    tcx.update(|_, cx| tw.update(cx, |t, cx| t.truth_set_col(1, ColState::Hidden, cx)));
    assert_eq!(
        label(&mut tcx, 0b10),
        "my $n = 0; for my $it (@items) { ?next; ?tally($it); ?++$n }; eval { risky() }; return $n"
    );
    // clicking the row colours the statement lines, the loop body included
    let b = tcx.debug_bounds("truth-row-2").expect("row 2 is laid out");
    tcx.simulate_mouse_down(b.center(), MouseButton::Left, Modifiers::default());
    tcx.simulate_mouse_up(b.center(), MouseButton::Left, Modifiers::default());
    tcx.run_until_parked();
    cx.update(|_, cx| {
        let w = ws.read(cx);
        let h = w.session.path_highlight.as_ref().expect("highlight");
        for l in [9, 12, 13, 14, 16, 18] {
            assert!(h.stmt_lines.contains(&l), "line {l} in {h:?}");
        }
        assert!(!h.stmt_lines.contains(&15), "`last` contradicts the row: {h:?}");
        assert!(h.outcome_lines.contains(&19), "{h:?}");
    });
}

/// `defined($x = a()) and $x >= 3` / `elsif (defined($x = b()) and $x < 3)`:
/// four conditions strictly, three by expression, two by variable.
#[gpui::test]
fn identity_modes_merge_columns(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let script = workspace_root().join("examples/perl/assign_conds.pl").to_string_lossy().into_owned();

    cx.executor().allow_parking();
    cx.update(|cx| {
        Theme::install(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-shift-t", OpenTruthTable, Some("Workspace")),
            KeyBinding::new("ctrl-i", CycleIdentity, Some("TruthWindow")),
        ]);
    });
    let (ws, cx) = cx.add_window_view(|_, cx| Workspace::new(vec![script.clone()], cx));
    cx.update(|window, cx| {
        let h = ws.read(cx).focus_handle_for_test();
        window.focus(&h);
    });
    wait_until(cx, "the program to load", |cx| {
        cx.update(|_, cx| {
            let s = &ws.read(cx).session;
            s.current_source().is_some() && !s.subs.is_empty() && s.ir.is_some()
        })
    });

    // select the if / elsif and the final return (lines 7-12)
    let x = px(NAV_W + 160.);
    cx.simulate_mouse_down(point(x, source_line_y(7)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(point(x, source_line_y(7)), MouseButton::Left, Modifiers::default());
    let shift = Modifiers { shift: true, ..Default::default() };
    cx.simulate_mouse_down(point(x, source_line_y(12)), MouseButton::Left, shift);
    cx.simulate_mouse_up(point(x, source_line_y(12)), MouseButton::Left, shift);
    let (tw, _th, mut tcx) = open_truth_window(cx, &ws);
    let tw_conds = tw.clone();
    let conds = move |cx: &mut VisualTestContext| -> Vec<String> {
        cx.update(|_, cx| tw_conds.read(cx).truth.as_ref().map(|t| t.spec().conds.clone()).unwrap_or_default())
    };
    assert_eq!(
        conds(&mut tcx),
        ["defined($x = source_a())", "$x >= 3", "defined($x = source_b())", "$x < 3"]
    );
    assert!(tcx.debug_bounds("truth-identity").is_some(), "the identity chip is laid out");

    // ctrl-i in the window cycles the identity and rebuilds the table
    let cycle = |cx: &mut VisualTestContext, expect: &[&str]| {
        cx.simulate_keystrokes("ctrl-i");
        let want: Vec<String> = expect.iter().map(|s| s.to_string()).collect();
        wait_until(cx, "the table to be rebuilt", |cx| conds(cx) == want);
    };
    cycle(&mut tcx, &["defined($x = source_a())", "$x >= 3", "defined($x = source_b())"]);
    tcx.update(|_, cx| assert_eq!(tw.read(cx).identity, Identity::Expr));
    cycle(&mut tcx, &["defined($x)", "$x >= 3"]);
    cycle(&mut tcx, &["defined($x = source_a())", "$x >= 3", "defined($x = source_b())", "$x < 3"]);
    tcx.update(|_, cx| assert_eq!(tw.read(cx).identity, Identity::Strict));
}

/// `--env NAME=VALUE` reaches perl's %ENV through the worker.
#[gpui::test]
fn env_option_reaches_perl(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let script = workspace_root().join("examples/perl/print_env.pl").to_string_lossy().into_owned();
    cx.executor().allow_parking();
    cx.update(|cx| {
        Theme::install(cx);
        cx.bind_keys([KeyBinding::new("f5", RunOrContinue, Some("Workspace"))]);
    });
    let env = vec![("LOGICNAV_GREETING".to_string(), "hi there".to_string())];
    let (ws, cx) = cx.add_window_view(|_, cx| Workspace::with_env(vec![script], env, cx));
    cx.update(|window, cx| {
        let h = ws.read(cx).focus_handle_for_test();
        window.focus(&h);
    });
    wait_until(cx, "the program to load", |cx| {
        cx.update(|_, cx| ws.read(cx).session.run_state == RunState::Loaded)
    });
    cx.simulate_keystrokes("f5");
    wait_until(cx, "the exit", |cx| cx.update(|_, cx| matches!(ws.read(cx).session.run_state, RunState::Exited(_))));
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert!(s.console_has("greeting=hi there"), "{:?}", s.console);
    });
}

/// Cursor keys move the selection of the pane last clicked: source lines
/// (shift extends), navigator rows (left / right fold and unfold), OpTree
/// rows (left / right collapse and expand).
#[gpui::test]
fn cursor_keys_move_the_selection(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let script = workspace_root().join("examples/perl/guard.pl").to_string_lossy().into_owned();

    cx.executor().allow_parking();
    cx.update(|cx| {
        Theme::install(cx);
        cx.bind_keys([
            KeyBinding::new("up", CursorUp, Some("Workspace")),
            KeyBinding::new("down", CursorDown, Some("Workspace")),
            KeyBinding::new("shift-down", ExtendDown, Some("Workspace")),
            KeyBinding::new("left", CursorLeft, Some("Workspace")),
            KeyBinding::new("right", CursorRight, Some("Workspace")),
        ]);
    });
    let (ws, cx) = cx.add_window_view(|_, cx| Workspace::new(vec![script.clone()], cx));
    cx.update(|window, cx| {
        let h = ws.read(cx).focus_handle_for_test();
        window.focus(&h);
    });
    wait_until(cx, "the program to load", |cx| {
        cx.update(|_, cx| {
            let s = &ws.read(cx).session;
            s.current_source().is_some() && !s.subs.is_empty() && s.ir.is_some()
        })
    });
    let classify = SubRef::Named { name: "main::classify".into() };

    // the source pane is active at first: down selects line 1, then 2;
    // shift-down extends to 3; up moves the head and drops the extension
    cx.update(|_, cx| assert_eq!(ws.read(cx).pane, Pane::Source));
    cx.simulate_keystrokes("down");
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.selection, Some((1, 1))));
    cx.simulate_keystrokes("down");
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.selection, Some((2, 2))));
    cx.simulate_keystrokes("shift-down");
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.selection, Some((2, 3)), "shift extends"));
    cx.simulate_keystrokes("up");
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.selection, Some((2, 2)), "up moves from the head"));
    // into classify (line 6): the sub follows the selection
    for _ in 0..4 {
        cx.simulate_keystrokes("down");
    }
    cx.run_until_parked();
    wait_until(cx, "classify's IR", |cx| {
        cx.update(|_, cx| ws.read(cx).session.ir.as_ref().is_some_and(|ir| ir.sub_ref == classify))
    });
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert_eq!(s.selection, Some((6, 6)));
        assert_eq!(s.current_sub, Some(classify.clone()));
    });
    // with the sub's IR in hand, the line's first op is selected too
    cx.simulate_keystrokes("down");
    cx.update(|_, cx| {
        let s = &ws.read(cx).session;
        assert_eq!(s.selection, Some((7, 7)));
        assert_eq!(s.selected_op.and_then(|id| s.op_line(id)), Some(7), "the line's first op is selected");
    });

    // clicking the navigator makes it the pane; the current sub is its
    // row, so down lands on the next sub
    let nav_row = cx.debug_bounds("nav-0").expect("navigator rows are laid out");
    let row_labels = |cx: &mut VisualTestContext| -> Vec<String> {
        cx.update(|_, cx| {
            ws.read(cx)
                .nav_rows()
                .iter()
                .map(|r| match r {
                    NavRow::File { label, .. } => format!("+{label}"),
                    NavRow::Sub { label, .. } => label.clone(),
                })
                .collect()
        })
    };
    let title_y = nav_row.top() - px(1.);
    cx.simulate_mouse_down(point(nav_row.left() + px(40.), title_y - px(30.)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(point(nav_row.left() + px(40.), title_y - px(30.)), MouseButton::Left, Modifiers::default());
    cx.update(|_, cx| assert_eq!(ws.read(cx).pane, Pane::Nav));
    cx.update(|_, cx| assert_eq!(ws.read(cx).nav_highlight(), Some(NavKey::Sub(classify.clone()))));
    assert_eq!(row_labels(cx)[..3], ["+guard.pl", "(main program)", "classify  L6"]);
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    cx.update(|_, cx| {
        let w = ws.read(cx);
        assert_eq!(w.session.current_sub, Some(SubRef::Named { name: "main::log_it".into() }), "down: the next sub");
        assert_eq!(w.nav_highlight(), Some(NavKey::Sub(SubRef::Named { name: "main::log_it".into() })));
    });
    // left on a sub: up to its file; left again folds it; right unfolds;
    // right again enters the first row
    cx.simulate_keystrokes("left");
    cx.update(|_, cx| {
        let w = ws.read(cx);
        assert_eq!(w.nav_highlight(), Some(NavKey::File(script.clone())), "left: the file's row");
        assert_eq!(w.session.current_sub, Some(SubRef::Named { name: "main::log_it".into() }), "the sub stays shown");
    });
    cx.simulate_keystrokes("left");
    assert_eq!(row_labels(cx), ["+guard.pl"], "left again: folded");
    cx.simulate_keystrokes("down");
    cx.update(|_, cx| assert_eq!(ws.read(cx).nav_highlight(), Some(NavKey::File(script.clone())), "nowhere to go"));
    cx.simulate_keystrokes("right");
    assert!(row_labels(cx).len() > 3, "right: unfolded");
    cx.update(|_, cx| assert_eq!(ws.read(cx).nav_highlight(), Some(NavKey::File(script.clone()))));
    cx.simulate_keystrokes("right");
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.current_sub, Some(SubRef::Main), "right again: the first row"));
    wait_until(cx, "main's IR", |cx| {
        cx.update(|_, cx| ws.read(cx).session.ir.as_ref().is_some_and(|ir| ir.sub_ref == SubRef::Main))
    });

    // the OpTree pane: down from nothing selects the first row; left
    // collapses the root, right expands it; down enters the children
    cx.update(|_, cx| ws.update(cx, |w, _| w.pane = Pane::OpTree));
    cx.simulate_keystrokes("down");
    let (root_id, total) = cx.update(|_, cx| {
        let w = ws.read(cx);
        assert_eq!(w.session.selected_op, Some(w.optree_rows[0].id));
        assert!(w.optree_rows[0].has_kids);
        (w.optree_rows[0].id, w.optree_rows.len())
    });
    assert!(total > 1);
    cx.simulate_keystrokes("left");
    cx.update(|_, cx| {
        let w = ws.read(cx);
        assert_eq!(w.optree_rows.len(), 1, "collapsed to the root");
        assert_eq!(w.session.selected_op, Some(root_id));
    });
    cx.simulate_keystrokes("right");
    cx.update(|_, cx| assert_eq!(ws.read(cx).optree_rows.len(), total, "expanded again"));
    cx.simulate_keystrokes("down");
    cx.update(|_, cx| {
        let w = ws.read(cx);
        assert_eq!(w.session.selected_op, Some(w.optree_rows[1].id));
        assert_eq!(w.optree_rows[1].depth, 1);
    });
    cx.simulate_keystrokes("left");
    cx.update(|_, cx| {
        let w = ws.read(cx);
        let r = &w.optree_rows[1];
        if r.has_kids {
            assert!(w.optree_rows[1].collapsed, "left collapses a parent");
        } else {
            assert_eq!(w.session.selected_op, Some(root_id), "left on a leaf: its parent");
        }
    });
    cx.simulate_keystrokes("up");
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.selected_op, Some(root_id)));
    cx.simulate_keystrokes("up");
    cx.update(|_, cx| assert_eq!(ws.read(cx).session.selected_op, Some(root_id), "up at the top stays"));
}

// ------------------------------------------------------------- sessions

/// A fresh directory for one test, with a copy of `examples/perl/guard.pl`
/// in it; `insert_after` adds two comment lines after that line of the
/// copy. Returns the directory and the copy's path.
fn scratch_guard(name: &str, insert_after: Option<usize>) -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("perl-logicnav-ui-{}-{name}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let text = std::fs::read_to_string(workspace_root().join("examples/perl/guard.pl")).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    if let Some(n) = insert_after {
        lines.insert(n, "# inserted");
        lines.insert(n, "# inserted");
    }
    let script = dir.join("guard.pl");
    std::fs::write(&script, lines.join("\n") + "\n").unwrap();
    (dir, script.to_string_lossy().into_owned())
}

/// A session for guard.pl as written: a breakpoint on `note();` (line
/// 10) and a truth table of the `if ($y)` block (lines 9-12) with `$y`
/// fixed to F and exit-style cells.
fn guard_session(script: &str) -> SessionDoc {
    let lines = |s: &[&str]| s.iter().map(|l| l.to_string()).collect::<Vec<_>>();
    SessionDoc {
        perl_args: vec![script.to_string(), "1".into(), "1".into()],
        breakpoints: vec![BreakpointSpec {
            key: FileKey::Path { path: script.to_string() },
            anchor: Anchor {
                line: 10,
                text: lines(&["        note();"]),
                before: lines(&["    log_it(\"go\");", "    if ($y) {"]),
                after: lines(&["        return \"both\";", "    }"]),
            },
            once: false,
        }],
        truth_tables: vec![SavedTruth {
            key: FileKey::Path { path: script.to_string() },
            anchor: Anchor {
                line: 9,
                text: lines(&["    if ($y) {", "        note();", "        return \"both\";", "    }"]),
                before: lines(&["    return \"none\" unless $x;", "    log_it(\"go\");"]),
                after: lines(&["    done();", "    return \"x-only\";"]),
            },
            identity: Identity::Strict,
            cell_texts: None,
            cell_style: CellStyle::Exit,
            cols: vec![SavedCol { cond: "$y".into(), state: ColState::FixedFalse }],
            order: vec!["$y".into()],
            window: None,
        }],
        ..SessionDoc::default()
    }
}

fn launch_test_workspace(cx: &mut TestAppContext, launch: Launch) -> (Entity<Workspace>, &mut VisualTestContext) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        Theme::install(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-shift-t", OpenTruthTable, Some("Workspace")),
            KeyBinding::new("ctrl-s", SaveSession, Some("Workspace")),
            KeyBinding::new("f5", RunOrContinue, Some("Workspace")),
        ]);
    });
    let (ws, cx) = cx.add_window_view(|_, cx| Workspace::launch(launch, cx));
    cx.update(|window, cx| {
        let h = ws.read(cx).focus_handle_for_test();
        window.focus(&h);
    });
    wait_until(cx, "the program to load", |cx| {
        cx.update(|_, cx| {
            let s = &ws.read(cx).session;
            s.current_source().is_some() && !s.subs.is_empty() && s.run_state == RunState::Loaded
        })
    });
    (ws, cx)
}

#[gpui::test]
fn save_session_writes_anchors_and_cols(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let (dir, script) = scratch_guard("save", None);
    let config = dir.join("config.json");
    let launch = Launch { settings_path: Some(config.clone()), ..Launch::new(vec![script.clone()]) };
    let (ws, cx) = launch_test_workspace(cx, launch);

    cx.update(|_, cx| ws.update(cx, |w, cx| w.toggle_breakpoint(10, cx)));
    wait_until(cx, "the breakpoint", |cx| cx.update(|_, cx| ws.read(cx).session.breakpoints.len() == 1));
    cx.update(|_, cx| ws.update(cx, |w, _| w.session.selection = Some((9, 12))));
    let (tw, _handle, mut tcx) = open_truth_window(cx, &ws);
    tcx.update(|_, cx| tw.update(cx, |t, cx| t.truth_set_col(0, ColState::FixedTrue, cx)));
    cx.update(|_, cx| assert_eq!(ws.read(cx).session_path(), Some(PathBuf::from(format!("{script}.logicnav.json")))));

    cx.simulate_keystrokes("ctrl-s");
    wait_until(cx, "the session to be saved", |cx| {
        cx.update(|_, cx| ws.read(cx).session.status.starts_with("session saved: "))
    });
    let path = PathBuf::from(format!("{script}.logicnav.json"));
    let doc = crate::session_file::load(&path).unwrap();
    assert_eq!(doc.perl_args, vec![script.clone()]);
    assert_eq!(doc.cwd.as_deref(), std::env::current_dir().unwrap().to_str());
    assert_eq!(doc.breakpoints.len(), 1);
    let b = &doc.breakpoints[0];
    assert_eq!(b.key, FileKey::Path { path: script.clone() });
    assert_eq!((b.anchor.line, &b.anchor.text[..]), (10, &["        note();".to_string()][..]));
    assert_eq!(b.anchor.before, vec!["    log_it(\"go\");".to_string(), "    if ($y) {".to_string()]);
    assert_eq!(b.anchor.after.len(), 2);
    assert_eq!(doc.truth_tables.len(), 1);
    let t = &doc.truth_tables[0];
    assert_eq!((t.anchor.line, t.anchor.text.len()), (9, 4));
    assert_eq!(t.cols, vec![SavedCol { cond: "$y".into(), state: ColState::FixedTrue }]);
    assert_eq!(t.order, vec!["$y".to_string()]);
    assert_eq!((t.identity, t.cell_style), (Identity::Strict, CellStyle::Trace));
    assert!(t.window.is_some());
    // the settings now list the session
    let settings = Settings::load_from(Some(&config));
    assert_eq!(settings.recent_sessions.len(), 1);
    assert_eq!(settings.recent_sessions[0].path, path.to_string_lossy());
    std::fs::remove_dir_all(&dir).ok();
}

#[gpui::test]
fn restore_session_reopens_breakpoints_and_truths(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let (dir, script) = scratch_guard("restore", None);
    let doc = guard_session(&script);
    let path = PathBuf::from(format!("{script}.logicnav.json"));
    let launch = Launch { session: Some((path, doc.clone())), ..Launch::new(doc.perl_args.clone()) };
    let (ws, cx) = launch_test_workspace(cx, launch);

    wait_until(cx, "the breakpoint and the truth window", |cx| {
        cx.update(|_, cx| {
            let w = ws.read(cx);
            w.session.breakpoints.len() == 1 && w.truth_windows.len() == 1
        })
    });
    cx.update(|_, cx| {
        let w = ws.read(cx);
        let b = &w.session.breakpoints[0];
        assert_eq!((b.file.as_str(), b.line, b.pending), (script.as_str(), 10, false));
        assert!(b.spec.is_some());
        assert!(w.pending_truths.is_empty());
        assert!(w.session.status.starts_with("session restored from "), "{}", w.session.status);
    });
    let handle = cx.update(|_, cx| ws.read(cx).truth_windows[0]);
    let view = cx.update(|_, cx| handle.root(cx).unwrap());
    let mut tcx = VisualTestContext::from_window(handle.into(), cx);
    wait_until(&mut tcx, "the restored table", |cx| cx.update(|_, cx| view.read(cx).truth.is_some()));
    tcx.update(|_, cx| {
        let v = view.read(cx);
        assert_eq!((v.file.as_str(), v.range, v.cell_style), (script.as_str(), (9, 12), CellStyle::Exit));
        let t = v.truth.as_ref().unwrap();
        assert_eq!(t.column_texts(), vec![("$y".to_string(), ColState::FixedFalse)]);
    });
    std::fs::remove_dir_all(&dir).ok();
}

#[gpui::test]
fn session_relocates_after_line_shift(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    // two lines inserted after line 4: everything below moved down by 2
    let (dir, script) = scratch_guard("shift", Some(4));
    let doc = guard_session(&script);
    let path = PathBuf::from(format!("{script}.logicnav.json"));
    let launch = Launch { session: Some((path, doc.clone())), ..Launch::new(doc.perl_args.clone()) };
    let (ws, cx) = launch_test_workspace(cx, launch);
    wait_until(cx, "the breakpoint and the truth window", |cx| {
        cx.update(|_, cx| {
            let w = ws.read(cx);
            w.session.breakpoints.len() == 1 && w.truth_windows.len() == 1
        })
    });
    let handle = cx.update(|_, cx| {
        let w = ws.read(cx);
        assert_eq!((w.session.breakpoints[0].line, w.session.breakpoints[0].pending), (12, false));
        w.truth_windows[0]
    });
    cx.update(|_, cx| {
        let v = handle.root(cx).unwrap();
        assert_eq!(v.read(cx).range, (11, 14));
    });
    std::fs::remove_dir_all(&dir).ok();
}

/// A breakpoint in a file the program `require`s while running is
/// pending until then, placed by the worker when the file is compiled,
/// and the program stops on it; a truth table in a string eval opens
/// once the eval has run.
#[gpui::test]
fn dynamic_breakpoint_resolves_at_require(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let root = workspace_root();
    let script = root.join("examples/perl/dynamic.pl").to_string_lossy().into_owned();
    let dyn_pm = root.join("examples/perl/lib/Dyn.pm").to_string_lossy().into_owned();
    let lines = |s: &[&str]| s.iter().map(|l| l.to_string()).collect::<Vec<_>>();
    let doc = SessionDoc {
        perl_args: vec![script.clone()],
        breakpoints: vec![BreakpointSpec {
            key: FileKey::Path { path: dyn_pm.clone() },
            anchor: Anchor { line: 7, text: lines(&["    my $m = $n * 2;"]), before: vec![], after: vec![] },
            once: false,
        }],
        truth_tables: vec![SavedTruth {
            key: FileKey::Eval { host: script.clone(), line: 32, sub: Some("main::evsub".into()) },
            anchor: Anchor {
                line: 2,
                text: lines(&["    my ($v) = @_;", "    my $w = $v + 1;", "    return $w * 2;"]),
                before: lines(&["sub evsub {"]),
                after: lines(&["}", "1;"]),
            },
            identity: Identity::Strict,
            cell_texts: None,
            cell_style: CellStyle::Trace,
            cols: vec![],
            order: vec![],
            window: None,
        }],
        ..SessionDoc::default()
    };
    let dir = std::env::temp_dir().join(format!("perl-logicnav-ui-{}-dynamic", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("dynamic.pl.logicnav.json");
    let launch = Launch { session: Some((path, doc)), ..Launch::new(vec![script.clone()]) };
    let (ws, cx) = launch_test_workspace(cx, launch);
    wait_until(cx, "the pending breakpoint", |cx| cx.update(|_, cx| ws.read(cx).session.breakpoints.len() == 1));
    cx.update(|_, cx| {
        let w = ws.read(cx);
        let b = &w.session.breakpoints[0];
        assert!(b.pending, "{b:?}");
        assert_eq!(b.line, 7);
        assert_eq!(w.session.pending_breakpoints(), 1);
        assert_eq!(w.pending_truths.len(), 1, "the eval has not run");
    });

    cx.simulate_keystrokes("f5");
    wait_until(cx, "the stop in Dyn.pm", |cx| cx.update(|_, cx| ws.read(cx).session.run_state == RunState::Stopped));
    cx.update(|_, cx| {
        let w = ws.read(cx);
        let s = w.session.stopped.as_ref().unwrap();
        assert!(s.file.ends_with("/lib/Dyn.pm"), "{s:?}");
        assert_eq!(s.line, 7);
        let b = &w.session.breakpoints[0];
        assert_eq!((b.file.as_str(), b.line, b.pending), (s.file.as_str(), 7, false));
        assert_eq!(w.session.current_file.as_deref(), Some(s.file.as_str()));
    });
    let g7 = cx.debug_bounds("gutter-7").expect("the stop line's gutter");
    assert!(g7.size.width > px(0.));

    // to the end: the eval runs, its file appears, the table opens on it
    cx.simulate_keystrokes("f5");
    wait_until(cx, "the exit and the eval's truth window", |cx| {
        cx.update(|_, cx| {
            let w = ws.read(cx);
            matches!(w.session.run_state, RunState::Exited(_)) && w.truth_windows.len() == 1
        })
    });
    let handle = cx.update(|_, cx| {
        let w = ws.read(cx);
        assert!(w.pending_truths.is_empty());
        w.truth_windows[0]
    });
    cx.update(|_, cx| {
        let v = handle.root(cx).unwrap();
        let v = v.read(cx);
        assert!(v.file.starts_with("(eval ") && v.file.ends_with(&format!(")[{script}:32]")), "{}", v.file);
        assert_eq!(v.range, (2, 4));
    });
    std::fs::remove_dir_all(&dir).ok();
}


/// A saved truth table in a sub made by a string eval waits for that
/// eval: another eval of the same text (here one run at compile time)
/// must not open it with "no sub covers".
#[gpui::test]
fn eval_truth_table_waits_for_its_sub(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let script = workspace_root().join("examples/perl/eval_subs.pl").to_string_lossy().into_owned();
    let lines = |s: &[&str]| s.iter().map(|l| l.to_string()).collect::<Vec<_>>();
    let doc = SessionDoc {
        perl_args: vec![script.clone()],
        truth_tables: vec![SavedTruth {
            key: FileKey::Eval { host: script.clone(), line: 17, sub: Some("main::late".into()) },
            anchor: Anchor {
                line: 3,
                text: lines(&["    if ($x) {", "        return \"yes\";", "    }"]),
                before: lines(&["sub late {", "    my ($x) = @_;"]),
                after: lines(&["    return \"no\";", "}"]),
            },
            identity: Identity::Strict,
            cell_texts: None,
            cell_style: CellStyle::Trace,
            cols: vec![],
            order: vec![],
            window: None,
        }],
        ..SessionDoc::default()
    };
    let dir = std::env::temp_dir().join(format!("perl-logicnav-ui-{}-evalsubs", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let launch = Launch { session: Some((dir.join("s.logicnav.json"), doc)), ..Launch::new(vec![script.clone()]) };
    let (ws, cx) = launch_test_workspace(cx, launch);
    wait_until(cx, "the subs", |cx| cx.update(|_, cx| ws.read(cx).session.subs.iter().any(|s| s.name == "early")));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let w = ws.read(cx);
        assert!(w.truth_windows.is_empty(), "no window on the compile-time eval");
        assert_eq!(w.pending_truths.len(), 1);
    });

    cx.simulate_keystrokes("f5");
    wait_until(cx, "the exit and the window on `late`", |cx| {
        cx.update(|_, cx| {
            let w = ws.read(cx);
            matches!(w.session.run_state, RunState::Exited(_)) && w.truth_windows.len() == 1
        })
    });
    let (handle, late_file) = cx.update(|_, cx| {
        let w = ws.read(cx);
        let late = w.session.subs.iter().find(|s| s.name == "late").unwrap();
        (w.truth_windows[0], late.file.clone().unwrap())
    });
    let view = cx.update(|_, cx| handle.root(cx).unwrap());
    let mut tcx = VisualTestContext::from_window(handle.into(), cx);
    wait_until(&mut tcx, "the table", |cx| cx.update(|_, cx| view.read(cx).logic.is_some()));
    tcx.update(|_, cx| {
        let v = view.read(cx);
        assert_eq!((v.file.as_str(), v.range), (late_file.as_str(), (3, 5)));
        assert!(matches!(&v.logic, Some(Ok(r)) if r.target_name == "main::late"), "{:?}", v.logic.as_ref().map(|r| r.as_ref().err()));
    });
    std::fs::remove_dir_all(&dir).ok();
}

/// A session saved while stopped in an anonymous sub made by a string
/// eval: the saved stop is a one-shot breakpoint, the run stops there
/// (`resume`), and only then does the table saved in that sub open — the
/// worker knows an anonymous sub while it is on the stack.
#[gpui::test]
fn saved_stop_resumes_into_the_eval_and_opens_its_table(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let script = workspace_root().join("examples/perl/eval_anon.pl").to_string_lossy().into_owned();
    let lines = |s: &[&str]| s.iter().map(|l| l.to_string()).collect::<Vec<_>>();
    let key = || FileKey::Eval { host: script.clone(), line: 9, sub: None };
    let doc = SessionDoc {
        perl_args: vec![script.clone()],
        stop: Some(BreakpointSpec {
            key: key(),
            anchor: Anchor { line: 3, text: lines(&["    my ($x) = @_;"]), before: lines(&["package Alpha;", "sub {"]), after: vec![] },
            once: true,
        }),
        truth_tables: vec![SavedTruth {
            key: key(),
            anchor: Anchor {
                line: 4,
                text: lines(&["    if ($x > 1) {", "        return 'big';", "    }"]),
                before: lines(&["sub {", "    my ($x) = @_;"]),
                after: lines(&["    return 'small';", "}"]),
            },
            identity: Identity::Strict,
            cell_texts: None,
            cell_style: CellStyle::Trace,
            cols: vec![],
            order: vec![],
            window: None,
        }],
        ..SessionDoc::default()
    };
    let dir = std::env::temp_dir().join(format!("perl-logicnav-ui-{}-evalanon", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let launch = Launch { session: Some((dir.join("s.logicnav.json"), doc)), ..Launch::new(vec![script.clone()]) };
    let (ws, cx) = launch_test_workspace(cx, launch);
    wait_until(cx, "the saved stop to be sent", |cx| cx.update(|_, cx| ws.read(cx).resume_bp.is_some()));
    cx.update(|_, cx| {
        let w = ws.read(cx);
        assert!(w.truth_windows.is_empty() && w.pending_truths.len() == 1, "nothing opens before the stop");
        assert!(w.session.breakpoints.is_empty(), "the saved stop is not a user breakpoint");
        assert!(w.session.status.ends_with("a run stops where it was saved"), "{}", w.session.status);
    });

    cx.simulate_keystrokes("f5");
    let start = Instant::now();
    loop {
        cx.run_until_parked();
        let (done, state) = cx.update(|_, cx| {
            let w = ws.read(cx);
            (
                w.session.run_state == RunState::Stopped && w.truth_windows.len() == 1,
                format!(
                    "{:?} status={:?} pending={} windows={} stack={}",
                    w.session.run_state,
                    w.session.status,
                    w.pending_truths.len(),
                    w.truth_windows.len(),
                    w.session.stack.len()
                ),
            )
        });
        if done {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "timed out waiting for the resume stop and the table: {state}");
        std::thread::sleep(Duration::from_millis(20));
    }
    let (handle, stop_file) = cx.update(|_, cx| {
        let w = ws.read(cx);
        let s = w.session.stopped.as_ref().unwrap();
        assert_eq!((s.reason, s.line), (logicnav_protocol::StopReason::Resume, 3));
        assert!(w.resume_bp.is_none() && w.pending_truths.is_empty());
        assert!(w.session.status.contains("where the session was saved"), "{}", w.session.status);
        (w.truth_windows[0], s.file.clone())
    });
    let view = cx.update(|_, cx| handle.root(cx).unwrap());
    let mut tcx = VisualTestContext::from_window(handle.into(), cx);
    wait_until(&mut tcx, "the table", |cx| cx.update(|_, cx| view.read(cx).logic.is_some()));
    tcx.update(|_, cx| {
        let v = view.read(cx);
        assert_eq!((v.file.as_str(), v.range), (stop_file.as_str(), (4, 6)));
        match &v.logic {
            Some(Ok(r)) => {
                assert!(matches!(r.target, SubRef::Cv { .. }), "{:?}", r.target);
                assert_eq!(r.range.logic.conds, vec!["$x > 1".to_string()]);
            }
            other => panic!("{other:?}"),
        }
    });
    std::fs::remove_dir_all(&dir).ok();
}

/// signatures.pl: the main program's flagged calls carry a `!` (hover
/// text from the callee's spec); selecting a sub puts its argument spec
/// at the end of its first line.
#[gpui::test]
fn signature_hint_and_call_marks(cx: &mut TestAppContext) {
    // SAFETY: single-threaded test setup before the worker is spawned
    unsafe { std::env::set_var("LOGICNAV_WORKER", worker_binary()) };
    let script = workspace_root().join("examples/perl/signatures.pl").to_string_lossy().into_owned();
    let (ws, cx) = launch_test_workspace(cx, Launch::new(vec![script.clone()]));
    wait_until(cx, "the main program's calls", |cx| {
        cx.update(|_, cx| ws.read(cx).session.ir.as_ref().is_some_and(|ir| !ir.calls.is_empty()))
    });
    let marks = cx.update(|_, cx| ws.read(cx).call_marks());
    let mut lines: Vec<(u32, char)> = marks.iter().map(|(l, (m, _))| (*l, *m)).collect();
    lines.sort();
    assert_eq!(lines, [(62, '!'), (65, '!'), (67, '!')], "{marks:?}");
    assert!(!marks.contains_key(&69), "fwd('x', 1, 2) has a constant count: the callee's forwarding is its own business");
    assert!(marks[&67].1.iter().any(|l| l.starts_with("too_few:")), "{:?}", marks[&67]);
    assert_eq!(cx.update(|_, cx| ws.read(cx).signature_hint()), None, "the main program has no spec");
    // the marks are elements of their lines, hover targets apart from the gutter
    cx.update(|_, cx| ws.update(cx, |w, cx| { w.reveal_line(67); cx.notify(); }));
    cx.run_until_parked();
    let m67 = cx.debug_bounds("call-mark-67").expect("the mark of strict2(1)");
    let g67 = cx.debug_bounds("gutter-67").expect("its gutter");
    assert!(m67.left() >= g67.right(), "{m67:?} {g67:?}");
    assert!(cx.debug_bounds("call-mark-66").is_none(), "strict2(2, 3) fits");
    assert!(cx.debug_bounds("sig-hint-17").is_none(), "no hint while the main program is current");

    // select `opts`: the hint goes on its first line
    cx.update(|_, cx| ws.update(cx, |w, cx| w.select_sub(SubRef::Named { name: "main::opts".into() }, cx)));
    wait_until(cx, "the ir of opts", |cx| {
        cx.update(|_, cx| ws.read(cx).session.ir.as_ref().is_some_and(|ir| ir.sub_ref == SubRef::Named { name: "main::opts".into() }))
    });
    let (line, short, details) = cx.update(|_, cx| ws.read(cx).signature_hint()).expect("a hint");
    assert_eq!((line, short.as_str()), (17, "⟨$self, %args{foo = \"dflt\", bar, baz?}⟩"));
    assert!(details.iter().any(|l| l == "%args{bar} (required)  L20"), "{details:?}");
    cx.update(|_, cx| ws.update(cx, |w, cx| { w.reveal_line(17); cx.notify(); }));
    cx.run_until_parked();
    let hint = cx.debug_bounds("sig-hint-17").expect("the hint is laid out");
    let text = cx.debug_bounds("source-line-17").unwrap();
    assert!(hint.left() > text.left() + px(64.), "after the text: {hint:?} in {text:?}");
    assert!(cx.update(|_, cx| ws.read(cx).call_marks()).is_empty(), "opts makes no flagged call");
    // a call passing the sub's own @_ on cannot be counted: `?`
    cx.update(|_, cx| ws.update(cx, |w, cx| w.select_sub(SubRef::Named { name: "main::fwd".into() }, cx)));
    wait_until(cx, "the ir of fwd", |cx| {
        cx.update(|_, cx| ws.read(cx).session.ir.as_ref().is_some_and(|ir| ir.sub_ref == SubRef::Named { name: "main::fwd".into() }))
    });
    let marks = cx.update(|_, cx| ws.read(cx).call_marks());
    assert_eq!(marks.get(&36).map(|(m, _)| *m), Some('?'), "{marks:?}");
    assert_eq!(cx.update(|_, cx| ws.read(cx).signature_hint()).map(|(l, s, _)| (l, s)), Some((34, "⟨$self⟩ → other(@_)".into())));
    cx.update(|_, cx| ws.update(cx, |w, cx| w.select_sub(SubRef::Named { name: "main::opts".into() }, cx)));
    wait_until(cx, "the ir of opts again", |cx| {
        cx.update(|_, cx| ws.read(cx).session.ir.as_ref().is_some_and(|ir| ir.sub_ref == SubRef::Named { name: "main::opts".into() }))
    });
    // off with the setting
    cx.update(|_, cx| ws.update(cx, |w, cx| { w.settings.show_signatures = false; cx.notify(); }));
    cx.run_until_parked();
    assert!(cx.update(|_, cx| ws.read(cx).signature_hint()).is_none());
    assert!(cx.update(|_, cx| ws.read(cx).call_marks()).is_empty());
}
