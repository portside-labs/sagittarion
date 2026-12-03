//! Drives the grid with synthetic input (egui_kittest, no GPU): clicks, keys, wheel, drags, copy,
//! editing, and streaming rows in.
//!
//! `cargo test -p sag-grid --test interaction`

use egui::{
    Event, Key, Modifiers, MouseWheelSource, MouseWheelUnit, OutputCommand, PointerButton, Pos2, TouchPhase, Vec2, vec2,
};
use egui_kittest::Harness;
use sag_grid::synthetic::{EditableModel, SyntheticModel};
use sag_grid::{Grid, GridEvent, GridModel, GridState, GridStyle, RowScroll, selection_to_tsv};

const CMD: Modifiers = Modifiers { mac_cmd: true, command: true, ..Modifiers::NONE };
const ROWS: u64 = 50_000_000;

struct Scene<M> {
    model: M,
    state: GridState,
    style: GridStyle,
    editable: bool,
    events: Vec<GridEvent>,
}

fn harness<M: GridModel + 'static>(model: M, editable: bool) -> Harness<'static, Scene<M>> {
    let scene =
        Scene { model, state: GridState::default(), style: GridStyle::charcoal(), editable, events: Vec::new() };
    let mut h = Harness::builder()
        .with_size(Vec2::new(900.0, 500.0))
        .with_os(egui::os::OperatingSystem::Mac)
        .with_accessibility_check(false)
        // Real frame times, so that press and release make a click and two clicks a double-click.
        .with_step_dt(1.0 / 60.0)
        .with_max_steps(120)
        .build_ui_state(
            |ui, s: &mut Scene<M>| {
                let out = Grid::new(&s.model, &mut s.state, &s.style).editable(s.editable).show(ui, |ui, _| {
                    let _ = ui.button("Copy");
                });
                s.events.extend(out.events);
            },
            scene,
        );
    h.run_ok();
    h
}

fn click<M>(h: &mut Harness<'_, Scene<M>>, pos: Pos2, modifiers: Modifiers) {
    h.hover_at(pos);
    let (button, pressed) = (PointerButton::Primary, true);
    h.event_modifiers(Event::PointerButton { pos, button, pressed, modifiers }, modifiers);
    h.event_modifiers(Event::PointerButton { pos, button, pressed: false, modifiers }, modifiers);
    h.run_ok();
}

fn double_click<M>(h: &mut Harness<'_, Scene<M>>, pos: Pos2) {
    click(h, pos, Modifiers::NONE);
    click(h, pos, Modifiers::NONE);
}

fn key<M>(h: &mut Harness<'_, Scene<M>>, key: Key, modifiers: Modifiers) {
    h.key_press_modifiers(modifiers, key);
    h.run_ok();
}

fn cell_center<M>(h: &Harness<'_, Scene<M>>, row: u64, col: usize) -> Pos2 {
    h.state().state.cell_rect(row, col).unwrap_or_else(|| panic!("cell {row},{col} not in view")).center()
}

fn take_events<M>(h: &mut Harness<'_, Scene<M>>) -> Vec<GridEvent> {
    std::mem::take(&mut h.state_mut().events)
}

/// The text the last frame put on the clipboard.
fn copied<M>(h: &Harness<'_, Scene<M>>) -> Option<String> {
    h.output().platform_output.commands.iter().find_map(|c| match c {
        OutputCommand::CopyText(t) => Some(t.clone()),
        _ => None,
    })
}

#[test]
fn click_and_keyboard_navigation() {
    let mut h = harness(SyntheticModel::new(ROWS), false);
    let p = cell_center(&h, 3, 2);
    click(&mut h, p, Modifiers::NONE);
    assert_eq!(h.state().state.cursor(), Some((3, 2)));
    assert!(take_events(&mut h).contains(&GridEvent::SelectionChanged));

    key(&mut h, Key::ArrowDown, Modifiers::NONE);
    key(&mut h, Key::ArrowRight, Modifiers::NONE);
    assert_eq!(h.state().state.cursor(), Some((4, 3)));
    key(&mut h, Key::Tab, Modifiers::NONE);
    assert_eq!(h.state().state.cursor(), Some((4, 4)));
    key(&mut h, Key::Tab, Modifiers::SHIFT);
    assert_eq!(h.state().state.cursor(), Some((4, 3)));

    // Shift+arrows stretch the selection from the active cell.
    key(&mut h, Key::ArrowDown, Modifiers::SHIFT);
    key(&mut h, Key::ArrowDown, Modifiers::SHIFT);
    key(&mut h, Key::ArrowLeft, Modifiers::SHIFT);
    let b = h.state().state.selection().bounds().unwrap();
    assert_eq!((b.top, b.bottom, b.left, b.right), (4, 6, 2, 3));
    assert_eq!(h.state().state.cursor(), Some((4, 3)));

    // Cmd+Down: the last of fifty million rows, scrolled into view.
    key(&mut h, Key::ArrowDown, CMD);
    assert_eq!(h.state().state.cursor(), Some((ROWS - 1, 3)));
    assert!(h.state().state.first_visible_row() > ROWS - 30);
    assert!(h.state().state.cell_rect(ROWS - 1, 3).is_some());
    // Cmd+Up: back to the top.
    key(&mut h, Key::ArrowUp, CMD);
    assert_eq!(h.state().state.cursor(), Some((0, 3)));
    assert_eq!(h.state().state.scroll_position(), RowScroll::TOP);

    // Page Down moves the cursor and the view by a page.
    key(&mut h, Key::PageDown, Modifiers::NONE);
    let (row, _) = h.state().state.cursor().unwrap();
    assert!(row > 10, "{row}");
    assert!(h.state().state.first_visible_row() > 0);

    // Cmd+End goes to the last cell; Escape clears.
    key(&mut h, Key::End, CMD);
    assert_eq!(h.state().state.cursor(), Some((ROWS - 1, 29)));
    key(&mut h, Key::Escape, Modifiers::NONE);
    assert_eq!(h.state().state.cursor(), None);
}

#[test]
fn keys_need_focus() {
    let mut h = harness(SyntheticModel::new(1000), false);
    key(&mut h, Key::ArrowDown, Modifiers::NONE);
    key(&mut h, Key::PageDown, Modifiers::NONE);
    assert_eq!(h.state().state.cursor(), None);
    assert_eq!(h.state().state.first_visible_row(), 0);
    // Once clicked, the grid has the keyboard.
    let p = cell_center(&h, 0, 0);
    click(&mut h, p, Modifiers::NONE);
    key(&mut h, Key::ArrowDown, Modifiers::NONE);
    assert_eq!(h.state().state.cursor(), Some((1, 0)));
}

#[test]
fn shift_and_cmd_clicks_and_copy() {
    let mut h = harness(SyntheticModel::new(ROWS), false);
    let a = cell_center(&h, 1, 0);
    let b = cell_center(&h, 2, 2);
    let c = cell_center(&h, 5, 4);
    click(&mut h, a, Modifiers::NONE);
    click(&mut h, b, Modifiers::SHIFT);
    click(&mut h, c, CMD);
    let sel = h.state().state.selection().clone();
    assert_eq!(sel.ranges().len(), 2);
    assert_eq!(sel.cell_count(), 7);
    assert_eq!(h.state().state.cursor(), Some((5, 4)));

    // Cmd+C: tab-separated text of the selected rows and columns, gaps left empty (as the
    // Electron app did).
    h.event(Event::Key { key: Key::C, physical_key: None, pressed: true, repeat: false, modifiers: CMD });
    h.step();
    let text = copied(&h).expect("copied");
    assert_eq!(text, selection_to_tsv(&h.state().model, &sel, false));
    assert_eq!(text.lines().count(), 3);
    assert!(text.lines().all(|l| l.split('\t').count() == 4), "{text}");
    assert!(text.lines().nth(2).unwrap().starts_with("\t\t\t"), "{text}");
    h.run_ok();
    assert!(take_events(&mut h).contains(&GridEvent::Copied { cells: 7, with_header: false }));

    // Cmd+Shift+C adds the column names.
    let m = Modifiers { shift: true, ..CMD };
    h.event(Event::Key { key: Key::C, physical_key: None, pressed: true, repeat: false, modifiers: m });
    h.step();
    let text = copied(&h).expect("copied with header");
    assert!(text.starts_with("id\tuuid\tname\tcity\n"), "{text}");
    h.run_ok();

    // Copying one cell gives its raw text.
    let p = cell_center(&h, 0, 0);
    click(&mut h, p, Modifiers::NONE);
    h.event(Event::Copy);
    h.step();
    assert_eq!(copied(&h).as_deref(), Some("1"));
}

#[test]
fn select_all_is_cheap_and_copy_is_refused() {
    let mut h = harness(SyntheticModel::new(ROWS), false);
    let p = cell_center(&h, 0, 0);
    click(&mut h, p, Modifiers::NONE);
    key(&mut h, Key::A, CMD);
    assert_eq!(h.state().state.selection().cell_count(), ROWS * 30);
    take_events(&mut h);
    h.event(Event::Copy);
    h.run_ok();
    assert!(take_events(&mut h).contains(&GridEvent::CopyTooLarge { cells: ROWS * 30 }));
}

#[test]
fn row_numbers_select_whole_rows() {
    let mut h = harness(SyntheticModel::new(100), false);
    let r2 = h.state().state.row_number_rect(2).unwrap().center();
    let r4 = h.state().state.row_number_rect(4).unwrap().center();
    click(&mut h, r2, Modifiers::NONE);
    click(&mut h, r4, Modifiers::SHIFT);
    let sel = h.state().state.selection();
    assert!(sel.is_whole_rows());
    assert_eq!(sel.row_spans(), vec![2..=4]);
    // The corner selects everything.
    let body = h.state().state.body_rect().unwrap();
    click(&mut h, Pos2::new(body.left() - 5.0, body.top() - 5.0), Modifiers::NONE);
    assert_eq!(h.state().state.selection().cell_count(), 100 * 30);
}

#[test]
fn header_click_sorts_and_double_click_activates() {
    let mut h = harness(SyntheticModel::new(ROWS), false);
    let p = cell_center(&h, 4, 1);
    double_click(&mut h, p);
    assert!(take_events(&mut h).contains(&GridEvent::Activate { row: 4, col: 1 }));
    key(&mut h, Key::Enter, Modifiers::NONE);
    assert!(take_events(&mut h).contains(&GridEvent::Activate { row: 4, col: 1 }));

    // Past the double-click delay, a click on a header sorts.
    h.run_steps(30);
    let head = h.state().state.header_rect(2).unwrap().center();
    click(&mut h, head, Modifiers::NONE);
    assert_eq!(take_events(&mut h), vec![GridEvent::HeaderClicked { col: 2 }]);
}

#[test]
fn wheel_scrolls_and_page_keys_without_cursor() {
    let mut h = harness(SyntheticModel::new(ROWS), false);
    let body = h.state().state.body_rect().unwrap();
    h.hover_at(body.center());
    h.event(Event::MouseWheel {
        unit: MouseWheelUnit::Point,
        delta: vec2(0.0, -26.0 * 10.0 - 5.0),
        phase: TouchPhase::Move,
        source: MouseWheelSource::Unknown,
        modifiers: Modifiers::NONE,
    });
    h.run_ok();
    let pos = h.state().state.scroll_position();
    assert_eq!(pos.row, 10, "{pos:?}");
    assert!((pos.offset - 5.0).abs() < 0.01, "{pos:?}");

    // Shift+wheel scrolls sideways.
    h.event(Event::MouseWheel {
        unit: MouseWheelUnit::Point,
        delta: vec2(0.0, -120.0),
        phase: TouchPhase::Move,
        source: MouseWheelSource::Unknown,
        modifiers: Modifiers::SHIFT,
    });
    h.run_ok();
    assert!(h.state().state.scroll_x() > 0.0);
}

#[test]
fn scrollbar_thumb_drag_reaches_the_end() {
    let mut h = harness(SyntheticModel::new(ROWS), false);
    let body = h.state().state.body_rect().unwrap();
    // The vertical scrollbar sits just right of the body; its thumb starts at the top.
    let x = body.right() + 5.0;
    let start = Pos2::new(x, body.top() + 8.0);
    h.hover_at(start);
    h.run_ok();
    h.event(Event::PointerButton {
        pos: start,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.run_ok();
    for y in [body.top() + 100.0, body.center().y, body.bottom() + 40.0] {
        h.hover_at(Pos2::new(x, y));
        h.run_ok();
    }
    h.event(Event::PointerButton {
        pos: Pos2::new(x, body.bottom() + 40.0),
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.run_ok();
    let row = h.state().state.first_visible_row();
    assert!(row > ROWS - 30, "{row}");
    assert!(h.state().state.selection().is_empty());

    // A click on the track above the thumb pages up.
    let above = Pos2::new(x, body.top() + 40.0);
    click(&mut h, above, Modifiers::NONE);
    let after = h.state().state.first_visible_row();
    assert!(after < row && after > ROWS - 100, "{after}");
}

#[test]
fn drag_selects_and_autoscrolls() {
    let mut h = harness(SyntheticModel::new(ROWS), false);
    let start = cell_center(&h, 2, 1);
    let body = h.state().state.body_rect().unwrap();
    h.hover_at(start);
    h.event(Event::PointerButton {
        pos: start,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.run_ok();
    let end = cell_center(&h, 6, 3);
    h.hover_at(end);
    h.run_ok();
    let b = h.state().state.selection().bounds().unwrap();
    assert_eq!((b.top, b.bottom, b.left, b.right), (2, 6, 1, 3));
    // Hold below the body: the view scrolls and the selection follows.
    let below = Pos2::new(end.x, body.bottom() + 30.0);
    h.hover_at(below);
    for _ in 0..10 {
        h.step();
    }
    h.event(Event::PointerButton {
        pos: below,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.run_ok();
    let b = h.state().state.selection().bounds().unwrap();
    assert!(h.state().state.first_visible_row() > 0);
    assert!(b.bottom > 20, "{b:?}");
    assert_eq!(b.top, 2);
}

#[test]
fn resize_and_fit_columns() {
    let mut h = harness(SyntheticModel::new(1000), false);
    let w0 = h.state().state.column_widths()[1];
    let head = h.state().state.header_rect(1).unwrap();
    let edge = Pos2::new(head.right() - 1.0, head.center().y);
    h.hover_at(edge);
    h.run_ok();
    assert_eq!(h.output().platform_output.cursor_icon, egui::CursorIcon::ResizeColumn);
    h.event(Event::PointerButton {
        pos: edge,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.run_ok();
    h.hover_at(edge + vec2(80.0, 0.0));
    h.run_ok();
    h.event(Event::PointerButton {
        pos: edge + vec2(80.0, 0.0),
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.run_ok();
    let w1 = h.state().state.column_widths()[1];
    assert!((w1 - (w0 + 80.0)).abs() < 1.0, "{w0} -> {w1}");
    assert!(take_events(&mut h).iter().all(|e| !matches!(e, GridEvent::HeaderClicked { .. })));

    // Double-click on the edge fits the column to its content again.
    let head = h.state().state.header_rect(1).unwrap();
    let edge = Pos2::new(head.right() - 1.0, head.center().y);
    double_click(&mut h, edge);
    let w2 = h.state().state.column_widths()[1];
    assert!((w2 - w0).abs() < 2.0, "{w0} {w2}");
}

#[test]
fn streaming_rows_keep_position_and_widths() {
    let mut h = harness(SyntheticModel::new(300), false);
    h.state_mut().state.set_scroll_position(RowScroll::new(120, 7.0));
    h.run_ok();
    let widths = h.state().state.column_widths().to_vec();
    for n in [10_000, 1_000_000, ROWS] {
        h.state_mut().model.set_row_count(n);
        h.run_ok();
        assert_eq!(h.state().state.scroll_position(), RowScroll::new(120, 7.0));
        assert_eq!(h.state().state.column_widths(), &widths[..]);
    }
    // Fewer rows (a new, shorter result in the same state): clamped.
    h.state_mut().model.set_row_count(50);
    h.run_ok();
    assert!(h.state().state.first_visible_row() < 50);
}

#[test]
fn editing_events() {
    let mut h = harness(EditableModel::new(), true);
    // Double-click opens the editor on the cell's text; typing then Enter commits.
    let p = cell_center(&h, 2, 1);
    double_click(&mut h, p);
    assert_eq!(h.state().state.editing(), Some((2, 1)));
    h.key_press_modifiers(CMD, Key::A);
    h.event(Event::Text("Grace Hopper".into()));
    h.run_ok();
    key(&mut h, Key::Enter, Modifiers::NONE);
    let events = take_events(&mut h);
    assert!(events.contains(&GridEvent::CommitEdit { row: 2, col: 1, text: "Grace Hopper".into() }), "{events:?}");
    assert_eq!(h.state().state.cursor(), Some((3, 1)));

    // Tab commits and moves right; unchanged text commits nothing.
    key(&mut h, Key::F2, Modifiers::NONE);
    assert_eq!(h.state().state.editing(), Some((3, 1)));
    key(&mut h, Key::Tab, Modifiers::NONE);
    assert_eq!(h.state().state.editing(), None);
    assert_eq!(h.state().state.cursor(), Some((3, 2)));
    assert!(!take_events(&mut h).iter().any(|e| matches!(e, GridEvent::CommitEdit { .. })));

    // Clicking elsewhere commits.
    h.event(Event::Text("z".into()));
    h.run_ok();
    assert_eq!(h.state().state.editing(), Some((3, 2)));
    let other = cell_center(&h, 6, 5);
    click(&mut h, other, Modifiers::NONE);
    let events = take_events(&mut h);
    assert!(events.contains(&GridEvent::CommitEdit { row: 3, col: 2, text: "z".into() }), "{events:?}");
    assert_eq!(h.state().state.editing(), None);
    assert_eq!(h.state().state.cursor(), Some((6, 5)));

    // The key column is not editable: typing there does nothing, Enter activates.
    let key_cell = cell_center(&h, 0, 0);
    click(&mut h, key_cell, Modifiers::NONE);
    h.event(Event::Text("9".into()));
    h.run_ok();
    assert_eq!(h.state().state.editing(), None);

    // Cmd+Backspace sets the selected editable cells to NULL.
    let a = cell_center(&h, 1, 1);
    let b = cell_center(&h, 2, 2);
    click(&mut h, a, Modifiers::NONE);
    click(&mut h, b, Modifiers::SHIFT);
    take_events(&mut h);
    key(&mut h, Key::Backspace, CMD);
    let nulls: Vec<_> = take_events(&mut h).into_iter().filter(|e| matches!(e, GridEvent::SetNull { .. })).collect();
    assert_eq!(nulls.len(), 4);

    // Backspace with whole rows selected deletes them.
    let r1 = h.state().state.row_number_rect(1).unwrap().center();
    let r3 = h.state().state.row_number_rect(3).unwrap().center();
    click(&mut h, r1, Modifiers::NONE);
    click(&mut h, r3, Modifiers::SHIFT);
    key(&mut h, Key::Backspace, Modifiers::NONE);
    assert!(take_events(&mut h).contains(&GridEvent::DeleteRows { rows: vec![1, 2, 3] }));

    // Escape in the editor cancels.
    let p = cell_center(&h, 5, 1);
    double_click(&mut h, p);
    h.event(Event::Text("xyz".into()));
    h.run_ok();
    key(&mut h, Key::Escape, Modifiers::NONE);
    assert_eq!(h.state().state.editing(), None);
    assert!(!take_events(&mut h).iter().any(|e| matches!(e, GridEvent::CommitEdit { .. })));
    // ...and the grid has the keyboard again.
    key(&mut h, Key::ArrowDown, Modifiers::NONE);
    assert_eq!(h.state().state.cursor(), Some((6, 1)));
}

#[test]
fn read_only_grid_never_edits() {
    let mut h = harness(EditableModel::new(), false);
    let p = cell_center(&h, 2, 1);
    click(&mut h, p, Modifiers::NONE);
    h.event(Event::Text("x".into()));
    h.run_ok();
    key(&mut h, Key::Backspace, CMD);
    assert_eq!(h.state().state.editing(), None);
    assert!(!take_events(&mut h).iter().any(|e| matches!(e, GridEvent::SetNull { .. } | GridEvent::CommitEdit { .. })));
}

#[test]
fn multi_line_values_go_to_the_inspector() {
    let model = SyntheticModel::new(1000);
    let row = (0..1000)
        .find(|&r| matches!(model.cell(r, 12), sag_core::Cell::Text(t) if t.contains('\n')))
        .expect("a note with a line break");
    let one_line = (0..1000)
        .find(|&r| matches!(model.cell(r, 12), sag_core::Cell::Text(t) if !t.is_empty() && !t.contains('\n')))
        .expect("a one-line note");
    let mut h = harness(model, true);
    let p = cell_center(&h, 0, 0);
    click(&mut h, p, Modifiers::NONE);
    h.state_mut().state.select_cell(row, 12);
    h.run_ok();
    take_events(&mut h);
    key(&mut h, Key::Enter, Modifiers::NONE);
    assert_eq!(h.state().state.editing(), None);
    assert!(take_events(&mut h).contains(&GridEvent::Activate { row, col: 12 }));
    h.state_mut().state.select_cell(one_line, 12);
    h.run_ok();
    key(&mut h, Key::Enter, Modifiers::NONE);
    assert_eq!(h.state().state.editing(), Some((one_line, 12)));
}

#[test]
fn header_tooltip_sits_by_its_header() {
    use egui_kittest::kittest::Queryable;
    let mut h = harness(EditableModel::new(), false);
    let header = h.state().state.header_rect(3).expect("the balance header in view");
    h.hover_at(header.center());
    // Past the tooltip delay.
    h.run_steps(60);
    let tip = h.get_by_label("double precision").rect();
    assert!(
        tip.left() >= header.left() - 8.0 && tip.left() <= header.right(),
        "the tooltip starts under its header: tooltip {tip:?}, header {header:?}"
    );
    assert!(tip.top() >= header.bottom() - 1.0, "below the header: tooltip {tip:?}, header {header:?}");
}
