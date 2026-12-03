//! Renders the grid with wgpu (through egui_kittest) to PNGs in `crates/grid/snapshots/`, to look
//! at. They are pictures, not golden files: nothing is compared.
//!
//! `cargo test -p sag-grid --test render`

mod common;

use std::path::PathBuf;

use egui::{Event, Modifiers, PointerButton, Pos2, Vec2, pos2};
use egui_kittest::Harness;
use sag_grid::synthetic::{EditableModel, SyntheticModel};
use sag_grid::{CellPos, Grid, GridEvent, GridModel, GridState, GridStyle, MenuTarget, RowScroll};

struct Scene {
    model: Box<dyn GridModel>,
    state: GridState,
    style: GridStyle,
    editable: bool,
    sort: Option<(usize, bool)>,
    events: Vec<GridEvent>,
}

impl Scene {
    fn new(model: impl GridModel + 'static) -> Self {
        Self {
            model: Box::new(model),
            state: GridState::default(),
            style: GridStyle::charcoal(),
            editable: false,
            sort: None,
            events: Vec::new(),
        }
    }
}

fn harness(size: Vec2, scene: Scene) -> Harness<'static, Scene> {
    let mut h = Harness::builder()
        .with_size(size)
        .with_pixels_per_point(2.0)
        .with_os(egui::os::OperatingSystem::Mac)
        .with_accessibility_check(false)
        .with_max_steps(12)
        .with_context_setup(|ctx| {
            common::install_fonts(ctx);
        })
        .wgpu()
        .build_ui_state(
            |ui, s: &mut Scene| {
                let out = Grid::new(&*s.model, &mut s.state, &s.style)
                    .editable(s.editable)
                    .sort_indicator(s.sort)
                    .show(ui, |ui, target| match target {
                        MenuTarget::Cell { .. } => {
                            let _ = ui.button("Copy");
                            let _ = ui.button("Copy with header");
                            ui.separator();
                            let _ = ui.button("Set to NULL");
                            let _ = ui.button("Inspect value");
                        }
                        MenuTarget::Header { .. } => {
                            let _ = ui.button("Sort ascending");
                            let _ = ui.button("Sort descending");
                        }
                        MenuTarget::RowNumber { .. } => {
                            let _ = ui.button("Delete row");
                        }
                    });
                s.events.extend(out.events);
            },
            scene,
        );
    h.run_ok();
    h
}

fn save(h: &mut Harness<'_, Scene>, name: &str) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("snapshots");
    std::fs::create_dir_all(&dir).unwrap();
    let image = h.render().expect("render");
    image.save(dir.join(format!("{name}.png"))).unwrap();
}

fn click(h: &mut Harness<'_, Scene>, pos: Pos2, button: PointerButton, modifiers: Modifiers) {
    h.hover_at(pos);
    h.event_modifiers(Event::PointerButton { pos, button, pressed: true, modifiers }, modifiers);
    h.event_modifiers(Event::PointerButton { pos, button, pressed: false, modifiers }, modifiers);
    h.run_ok();
}

#[test]
fn top_of_fifty_million_rows() {
    let _gpu = common::gpu_turn();
    let mut h = harness(Vec2::new(1100.0, 560.0), Scene::new(SyntheticModel::new(50_000_000)));
    // Select a cell (gives the grid focus) and leave the pointer over another row.
    click(&mut h, pos2(330.0, 8.0 + 26.0 + 2.5 * 26.0), PointerButton::Primary, Modifiers::NONE);
    h.hover_at(pos2(500.0, 8.0 + 26.0 + 6.5 * 26.0));
    h.run_ok();
    assert_eq!(h.state().state.cursor().map(|c| c.0), Some(2));
    save(&mut h, "top_50m");
}

#[test]
fn far_down_with_ranges() {
    let _gpu = common::gpu_turn();
    let mut scene = Scene::new(SyntheticModel::new(50_000_000));
    scene.sort = Some((0, true));
    scene.state.set_scroll_position(RowScroll::new(49_999_985, 0.0));
    let sel = scene.state.selection_mut();
    sel.set_column_count(30);
    sel.select_cell(CellPos::new(49_999_988, 2));
    sel.extend_to(CellPos::new(49_999_992, 5));
    sel.click_cell(CellPos::new(49_999_995, 7), false, true);
    sel.extend_to(CellPos::new(49_999_996, 8));
    let mut h = harness(Vec2::new(1100.0, 560.0), scene);
    save(&mut h, "far_down_ranges");
    // Clamped so the last row sits at the bottom.
    assert!(h.state().state.first_visible_row() >= 49_999_975);
}

#[test]
fn editable_with_staged_changes() {
    let _gpu = common::gpu_turn();
    let mut model = EditableModel::new();
    model.apply(&GridEvent::CommitEdit { row: 1, col: 3, text: "1520.75".into() });
    model.apply(&GridEvent::CommitEdit { row: 2, col: 4, text: "maybe".into() });
    model.apply(&GridEvent::SetNull { row: 4, col: 5 });
    model.apply(&GridEvent::DeleteRows { rows: vec![6] });
    let new = model.insert_row();
    model.apply(&GridEvent::CommitEdit { row: new, col: 1, text: "New Customer".into() });
    let mut scene = Scene::new(model);
    scene.editable = true;
    scene.state.start_edit(3, 1, "Edsger Wirth".into());
    let mut h = harness(Vec2::new(900.0, 420.0), scene);
    h.remove_cursor();
    h.run_ok();
    save(&mut h, "editable_states");
    assert_eq!(h.state().state.editing(), Some((3, 1)));

    // Escape cancels and gives the focus back to the grid.
    h.key_press(egui::Key::Escape);
    h.run_ok();
    assert_eq!(h.state().state.editing(), None);
    assert!(h.state().events.is_empty());

    // Enter opens the editor on the existing text.
    h.state_mut().state.select_cell(0, 2);
    h.key_press(egui::Key::Enter);
    h.run_ok();
    assert_eq!(h.state().state.editing(), Some((0, 2)));
    h.key_press(egui::Key::Escape);
    h.run_ok();

    // Typing on a selected cell replaces its text; Enter commits and moves down.
    h.event(Event::Text("a".into()));
    h.run_ok();
    h.event(Event::Text("da@sagittarion.dev".into()));
    h.run_ok();
    assert_eq!(h.state().state.editing(), Some((0, 2)));
    save(&mut h, "editor_typing");
    h.key_press(egui::Key::Enter);
    h.run_ok();
    assert_eq!(h.state().state.editing(), None);
    assert_eq!(h.state().state.cursor(), Some((1, 2)));
    let commits: Vec<_> =
        h.state().events.iter().filter(|e| matches!(e, GridEvent::CommitEdit { .. })).cloned().collect();
    assert_eq!(commits, vec![GridEvent::CommitEdit { row: 0, col: 2, text: "ada@sagittarion.dev".into() }]);
}

#[test]
fn horizontal_scroll_and_whole_rows() {
    let _gpu = common::gpu_turn();
    let mut scene = Scene::new(SyntheticModel::new(1_234_567));
    scene.state.set_scroll_x(1400.0);
    scene.state.set_scroll_position(RowScroll::new(400, 13.0));
    let mut h = harness(Vec2::new(1000.0, 480.0), scene);
    // Whole rows from the row numbers: click, then Shift+click three rows down.
    let y = |i: f32| 8.0 + 26.0 + (i + 0.5) * 26.0;
    click(&mut h, pos2(20.0, y(2.0)), PointerButton::Primary, Modifiers::NONE);
    click(&mut h, pos2(20.0, y(5.0)), PointerButton::Primary, Modifiers::SHIFT);
    assert!(h.state().state.selection().is_whole_rows());
    // Hover a header edge: the resize handle shows (found by the pointer turning into a resize cursor).
    let header_y = 8.0 + 13.0;
    let mut found = false;
    for x in (300..700).step_by(2) {
        h.hover_at(pos2(x as f32, header_y));
        h.step();
        if h.output().platform_output.cursor_icon == egui::CursorIcon::ResizeColumn {
            found = true;
            break;
        }
    }
    assert!(found, "no column edge under the pointer");
    h.run_ok();
    save(&mut h, "horizontal_whole_rows");
}

#[test]
fn context_menu_and_small_result() {
    let _gpu = common::gpu_turn();
    let mut scene = Scene::new(SyntheticModel::with_columns(9, 300));
    scene.sort = Some((2, false));
    let mut h = harness(Vec2::new(1000.0, 420.0), scene);
    click(&mut h, pos2(300.0, 8.0 + 26.0 + 3.5 * 26.0), PointerButton::Secondary, Modifiers::NONE);
    h.run_ok();
    save(&mut h, "context_menu");
    assert_eq!(h.state().state.cursor().map(|c| c.0), Some(3));
}

#[test]
fn empty_result() {
    let _gpu = common::gpu_turn();
    let mut h = harness(Vec2::new(700.0, 240.0), Scene::new(SyntheticModel::new(0)));
    save(&mut h, "empty");
}
