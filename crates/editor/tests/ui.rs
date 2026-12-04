//! The editor driven through egui_kittest: keys, completion, find, undo; and rendered snapshots,
//! written to `crates/editor/snapshots/*.png` for looking at.

mod support;

use std::ops::Range;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{Event, Id, Key, Modifiers, Pos2, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use sag_core::Dialect;
use sag_editor::{EditorStyle, KeywordCase, RunRequest, SqlEditor};
use support::FakeSource;

struct S {
    text: String,
    dialect: Dialect,
    style: EditorStyle,
    src: FakeSource,
    error: Option<(usize, String)>,
    read_only: bool,
    placeholder: Option<String>,
    runs: Vec<RunRequest>,
    cursor: usize,
    selection: Option<Range<usize>>,
    changed: bool,
    case: KeywordCase,
}

fn id() -> Id {
    Id::unique("test-editor")
}

fn harness_with(text: &str, dialect: Dialect, src: FakeSource, size: egui::Vec2) -> Harness<'static, S> {
    let state = S {
        text: text.to_string(),
        dialect,
        style: EditorStyle::charcoal(),
        src,
        error: None,
        read_only: false,
        placeholder: None,
        runs: Vec::new(),
        cursor: 0,
        selection: None,
        changed: false,
        case: KeywordCase::AsTyped,
    };
    Harness::builder().with_size(size).with_pixels_per_point(2.0).build_ui_state(
        |ui, s: &mut S| {
            let mut ed = SqlEditor::new(id(), &mut s.text, s.dialect, &s.style)
                .completions(&s.src)
                .read_only(s.read_only)
                .keyword_case(s.case);
            if let Some((p, m)) = &s.error {
                ed = ed.error_at(*p, m);
            }
            if let Some(p) = &s.placeholder {
                ed = ed.placeholder(p);
            }
            let out = ed.show(ui);
            if let Some(r) = out.run {
                s.runs.push(r);
            }
            s.cursor = out.cursor;
            s.selection = out.selection;
            s.changed |= out.changed;
        },
        state,
    )
}

fn harness(text: &str, dialect: Dialect) -> Harness<'static, S> {
    harness_with(text, dialect, FakeSource::new(None, None), vec2(640.0, 360.0))
}

/// Puts the caret at byte `at` (focusing the editor) and lets it settle.
fn caret(h: &mut Harness<'static, S>, at: usize) {
    sag_editor::set_cursor(&h.ctx, id(), at);
    h.run_steps(3);
}

fn type_text(h: &mut Harness<'static, S>, s: &str) {
    for c in s.chars() {
        h.event(Event::Text(c.to_string()));
    }
    h.step();
    h.run_steps(1);
}

fn press(h: &mut Harness<'static, S>, mods: Modifiers, key: Key) {
    h.key_press_modifiers(mods, key);
    h.step();
    h.run_steps(1);
}

fn text<'h>(h: &'h Harness<'static, S>) -> &'h str {
    &h.state().text
}

fn snapshot(h: &mut Harness<'static, S>, name: &str) {
    let img = h.render().expect("render");
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("snapshots");
    std::fs::create_dir_all(&dir).unwrap();
    img.save(dir.join(format!("{name}.png"))).unwrap();
}

/// The caret moved to the end of `needle` in the text.
fn after(h: &Harness<'static, S>, needle: &str) -> usize {
    text(h).find(needle).unwrap() + needle.len()
}

// --- Keys ---------------------------------------------------------------------------------------------

/// Types one character per frame, as a person does.
fn type_slowly(h: &mut Harness<'static, S>, s: &str) {
    for c in s.chars() {
        if c == '\n' {
            h.key_press_modifiers(Modifiers::NONE, Key::Enter);
        } else {
            h.event(Event::Text(c.to_string()));
        }
        h.step();
    }
    h.run_steps(2);
}

#[test]
fn keywords_are_recased_as_typed() {
    let mut h = harness("", Dialect::Postgres);
    h.state_mut().case = KeywordCase::Upper;
    caret(&mut h, 0);
    type_slowly(
        &mut h,
        "select name, type, count(*) from users u \nwhere u.status = 'select from' and u.id in (1) -- or not\norder by name",
    );
    assert_eq!(
        text(&h),
        "SELECT name, type, count(*) FROM users u\nWHERE u.status = 'select from' AND u.id IN (1) -- or not\nORDER BY name"
    );
    // Undo takes back the recasing with the typing around it.
    press(&mut h, Modifiers::COMMAND, Key::Z);
    assert!(text(&h).ends_with("\nORDER by"), "{}", text(&h));

    let mut h = harness("", Dialect::Postgres);
    h.state_mut().case = KeywordCase::Lower;
    caret(&mut h, 0);
    type_slowly(&mut h, "SELECT 1 AS x;\nCREATE TABLE t (id int PRIMARY KEY);");
    assert_eq!(text(&h), "select 1 as x;\ncreate table t (id int primary key);");

    // Off: left alone.
    let mut h = harness("", Dialect::Postgres);
    caret(&mut h, 0);
    type_slowly(&mut h, "select 1 from t ");
    assert_eq!(text(&h), "select 1 from t ");
}

#[test]
fn function_bodies_are_code() {
    let src =
        "create function f() returns int as $$\nbegin\n  return 'x';\nend;\n$$ language plpgsql;\nselect $$a string$$;";
    let kinds = sag_editor::highlight(src, Dialect::Postgres);
    let kind_of = |needle: &str| {
        let at = src.find(needle).unwrap();
        kinds.iter().find(|(r, _)| r.start <= at && at < r.end).map(|(_, k)| *k)
    };
    assert_eq!(kind_of("begin"), Some(sag_editor::TokenKind::Keyword));
    assert_eq!(kind_of("return"), Some(sag_editor::TokenKind::Keyword));
    assert_eq!(kind_of("'x'"), Some(sag_editor::TokenKind::String));
    assert_eq!(kind_of("language"), Some(sag_editor::TokenKind::Keyword));
    assert_eq!(kind_of("a string"), Some(sag_editor::TokenKind::String));
}

#[test]
fn run_keys_report_ranges_and_insert_nothing() {
    let src = "select 1;\nselect 2\n  from t;\n\nselect 3;";
    let mut h = harness(src, Dialect::Postgres);
    caret(&mut h, src.find("2").unwrap());
    press(&mut h, Modifiers::COMMAND, Key::Enter);
    assert_eq!(text(&h), src, "no newline inserted");
    assert_eq!(h.state().runs, vec![RunRequest::Range(0..src.find("\n\n").unwrap())]);

    press(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::Enter);
    press(&mut h, Modifiers::COMMAND, Key::E);
    assert_eq!(h.state().runs[1], RunRequest::All);
    assert_eq!(h.state().runs[2], RunRequest::Explain(0..src.find("\n\n").unwrap()));
    assert_eq!(text(&h), src);

    // With a selection: the selection.
    press(&mut h, Modifiers::SHIFT, Key::End);
    press(&mut h, Modifiers::COMMAND, Key::Enter);
    let start = src.find("2").unwrap();
    assert_eq!(h.state().runs[3], RunRequest::Range(start..start + 1));
}

#[test]
fn enter_indents_and_brackets_pair() {
    let mut h = harness("  select", Dialect::Postgres);
    caret(&mut h, 8);
    type_text(&mut h, " count(");
    assert_eq!(text(&h), "  select count()");
    press(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(text(&h), "  select count(\n    \n  )");
    type_text(&mut h, "'x");
    assert_eq!(text(&h), "  select count(\n    'x'\n  )");
    // Typing the closer steps over the one that was inserted.
    type_text(&mut h, "'");
    assert_eq!(text(&h), "  select count(\n    'x'\n  )");
    assert_eq!(h.state().cursor, after(&h, "'x'"));
    // Backspace in an empty pair deletes both halves.
    type_text(&mut h, " [");
    assert_eq!(text(&h), "  select count(\n    'x' []\n  )");
    press(&mut h, Modifiers::NONE, Key::Backspace);
    assert_eq!(text(&h), "  select count(\n    'x' \n  )");
}

#[test]
fn tab_comment_and_undo() {
    let src = "select a,\n  b\nfrom t";
    let mut h = harness(src, Dialect::Postgres);
    caret(&mut h, 0);
    press(&mut h, Modifiers::SHIFT, Key::ArrowDown);
    press(&mut h, Modifiers::SHIFT, Key::ArrowDown);
    press(&mut h, Modifiers::NONE, Key::Tab);
    assert_eq!(text(&h), "  select a,\n    b\nfrom t");
    press(&mut h, Modifiers::SHIFT, Key::Tab);
    press(&mut h, Modifiers::SHIFT, Key::Tab);
    assert_eq!(text(&h), "select a,\nb\nfrom t");
    press(&mut h, Modifiers::COMMAND, Key::Slash);
    assert_eq!(text(&h), "-- select a,\n-- b\nfrom t");
    press(&mut h, Modifiers::COMMAND, Key::Slash);
    assert_eq!(text(&h), "select a,\nb\nfrom t");

    // Undo walks back through each step, redo forward again.
    press(&mut h, Modifiers::COMMAND, Key::Z);
    assert_eq!(text(&h), "-- select a,\n-- b\nfrom t");
    press(&mut h, Modifiers::COMMAND, Key::Z);
    press(&mut h, Modifiers::COMMAND, Key::Z);
    press(&mut h, Modifiers::COMMAND, Key::Z);
    assert_eq!(text(&h), "  select a,\n    b\nfrom t");
    press(&mut h, Modifiers::COMMAND, Key::Z);
    assert_eq!(text(&h), src);
    press(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
    assert_eq!(text(&h), "  select a,\n    b\nfrom t");
    assert!(h.state().changed);
}

#[test]
fn typing_undoes_as_one_step_and_mongo_comments_use_slashes() {
    let mut h = harness("", Dialect::Mongo);
    caret(&mut h, 0);
    type_text(&mut h, "db.users");
    press(&mut h, Modifiers::COMMAND, Key::Slash);
    assert_eq!(text(&h), "// db.users");
    press(&mut h, Modifiers::COMMAND, Key::Z);
    press(&mut h, Modifiers::COMMAND, Key::Z);
    assert_eq!(text(&h), "");
}

#[test]
fn non_ascii_offsets_are_bytes() {
    let src = "select 'café' as naïve, Ωμέγα from t";
    let mut h = harness(src, Dialect::Postgres);
    let at = src.find(" as").unwrap();
    caret(&mut h, at);
    assert_eq!(h.state().cursor, at);
    type_text(&mut h, "x");
    assert_eq!(text(&h), "select 'café'x as naïve, Ωμέγα from t");
    press(&mut h, Modifiers::NONE, Key::End);
    press(&mut h, Modifiers::SHIFT, Key::Home);
    assert_eq!(h.state().selection, Some(0..text(&h).len()));
    press(&mut h, Modifiers::COMMAND, Key::Enter);
    assert_eq!(h.state().runs, vec![RunRequest::Range(0..text(&h).len())]);
}

#[test]
fn insert_at_cursor_and_set_cursor() {
    let mut h = harness("select  from t", Dialect::Postgres);
    caret(&mut h, 7);
    let ctx = h.ctx.clone();
    sag_editor::insert_at_cursor(&ctx, id(), &mut h.state_mut().text, "a, b");
    h.run_steps(2);
    assert_eq!(text(&h), "select a, b from t");
    assert_eq!(h.state().cursor, 11);
    type_text(&mut h, "c");
    assert_eq!(text(&h), "select a, bc from t");
    press(&mut h, Modifiers::COMMAND, Key::Z);
    press(&mut h, Modifiers::COMMAND, Key::Z);
    assert_eq!(text(&h), "select  from t");
}

#[test]
fn read_only_ignores_edits_but_runs() {
    let mut h = harness("select 1", Dialect::Sqlite);
    h.state_mut().read_only = true;
    caret(&mut h, 8);
    type_text(&mut h, "x(");
    press(&mut h, Modifiers::NONE, Key::Enter);
    press(&mut h, Modifiers::COMMAND, Key::Slash);
    assert_eq!(text(&h), "select 1");
    press(&mut h, Modifiers::COMMAND, Key::Enter);
    assert_eq!(h.state().runs, vec![RunRequest::Range(0..8)]);
    assert!(!h.state().changed);
}

// --- Completion ---------------------------------------------------------------------------------------

#[test]
fn completion_columns_after_alias_dot() {
    let src = "select  from users u join orders o on o.user_id = u.id";
    let mut h = harness(src, Dialect::Postgres);
    caret(&mut h, 7);
    type_text(&mut h, "u.em");
    press(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(text(&h), src.replacen("select ", "select u.email", 1));
    assert_eq!(h.state().cursor, after(&h, "u.email"));
    // Undo takes the completion back to what was typed.
    press(&mut h, Modifiers::COMMAND, Key::Z);
    assert_eq!(text(&h), src.replacen("select ", "select u.em", 1));
}

#[test]
fn completion_tables_qualified_and_keyboard() {
    let mut h = harness("select * from ", Dialect::Postgres);
    caret(&mut h, 14);
    type_text(&mut h, "ev");
    press(&mut h, Modifiers::NONE, Key::Tab);
    assert_eq!(text(&h), "select * from analytics.events");

    // Down picks the next suggestion; Escape closes without inserting.
    let mut h = harness("select * from ", Dialect::Postgres);
    caret(&mut h, 14);
    type_text(&mut h, "o");
    // Prefix matches come first, alphabetically: order_items, orders.
    press(&mut h, Modifiers::NONE, Key::ArrowDown);
    press(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(text(&h), "select * from orders");
    type_text(&mut h, " p");
    press(&mut h, Modifiers::NONE, Key::Escape);
    press(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(text(&h), "select * from orders p\n");
}

#[test]
fn ctrl_space_opens_keywords() {
    let mut h = harness("select a from t ", Dialect::Postgres);
    caret(&mut h, 16);
    press(&mut h, Modifiers::CTRL, Key::Space);
    press(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(text(&h), "select a from t WHERE");
}

#[test]
fn columns_load_on_demand() {
    let mut h = harness_with(
        "select  from users",
        Dialect::Postgres,
        FakeSource::new(Some(Duration::from_millis(50)), None),
        vec2(640.0, 360.0),
    );
    caret(&mut h, 7);
    type_text(&mut h, "em");
    let users = sag_core::TableRef::bare("users");
    let requested = h.state().src.requests.lock().unwrap().clone();
    assert_eq!(requested, vec![users.clone()]);
    // Wait for the columns to arrive rather than for a fixed time: a busy CI runner can start the loading
    // thread late.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !h.state().src.has_loaded(&users) {
        assert!(Instant::now() < deadline, "the columns never arrived");
        std::thread::sleep(Duration::from_millis(10));
    }
    h.run_steps(3);
    press(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(text(&h), "select email from users");
    assert_eq!(h.state().src.requests.lock().unwrap().len(), 1, "asked once");
}

// --- Find ---------------------------------------------------------------------------------------------

#[test]
fn find_and_replace() {
    let src = "select id from users;\nselect ID, name from users where id > 1;";
    let mut h = harness(src, Dialect::Postgres);
    caret(&mut h, 0);
    press(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::F);
    type_text(&mut h, "id");
    // Typing searches: the first match is selected.
    assert_eq!(text(&h), src);
    assert_eq!(h.state().selection, Some(7..9));
    press(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(h.state().selection, Some(29..31), "case-insensitive: ID");
    press(&mut h, Modifiers::SHIFT, Key::Enter);
    assert_eq!(h.state().selection, Some(7..9));
    h.check_accessibility();

    // Replace all, one undo step.
    h.get_by_label("Replace with").click();
    h.run_steps(2);
    type_text(&mut h, "uid");
    h.get_by_label("Replace all").click();
    h.run_steps(2);
    assert_eq!(text(&h), "select uid from users;\nselect uid, name from users where uid > 1;");
    press(&mut h, Modifiers::NONE, Key::Escape);
    press(&mut h, Modifiers::COMMAND, Key::Z);
    assert_eq!(text(&h), src);
}

// --- Snapshots ----------------------------------------------------------------------------------------

#[test]
fn snapshot_postgres() {
    let _gpu = support::gpu_turn();
    let mut h = harness_with(support::SAMPLE, Dialect::Postgres, FakeSource::new(None, None), vec2(760.0, 640.0));
    caret(&mut h, support::SAMPLE.find("JOIN orders").unwrap() + 3);
    snapshot(&mut h, "postgres");
}

#[test]
fn snapshot_dialects() {
    let _gpu = support::gpu_turn();
    for d in [Dialect::MySql, Dialect::TSql, Dialect::Mongo, Dialect::Redis] {
        let src = support::sample_for(d);
        let mut h = harness_with(src, d, FakeSource::new(None, None), vec2(620.0, 160.0));
        caret(&mut h, 0);
        snapshot(&mut h, &format!("dialect_{d:?}").to_lowercase());
    }
}

#[test]
fn snapshot_completion_popup() {
    let _gpu = support::gpu_turn();
    let src = "select  from users u join orders o on o.user_id = u.id";
    let mut h = harness_with(src, Dialect::Postgres, FakeSource::new(None, None), vec2(640.0, 300.0));
    caret(&mut h, 7);
    type_text(&mut h, "u.");
    snapshot(&mut h, "completion_columns");

    // Near the bottom the popup opens above the line.
    let src = format!("{}select * from ", "\n".repeat(12));
    let mut h = harness_with(&src, Dialect::Postgres, FakeSource::new(None, None), vec2(640.0, 320.0));
    caret(&mut h, src.len());
    type_text(&mut h, "o");
    snapshot(&mut h, "completion_above");
}

#[test]
fn snapshot_error_marker() {
    let _gpu = support::gpu_turn();
    let src = "select *\nfrom users\nwher id = 1;";
    let mut h = harness_with(src, Dialect::Postgres, FakeSource::new(None, None), vec2(520.0, 200.0));
    let pos = src.chars().count() - "wher id = 1;".chars().count();
    h.state_mut().error = Some((pos, "syntax error at or near \"wher\"".into()));
    caret(&mut h, 0);
    // Hover the marked word: its message shows.
    let word_x = 2.0 * 0.0 + 60.0; // inside "wher" on line 3 (gutter ~40pt)
    h.event(Event::PointerMoved(Pos2::new(word_x, 6.0 + 2.5 * 19.0)));
    h.run_steps(3);
    snapshot(&mut h, "error_marker");
}

#[test]
fn snapshot_find_bar() {
    let _gpu = support::gpu_turn();
    let src = support::SAMPLE;
    let mut h = harness_with(src, Dialect::Postgres, FakeSource::new(None, None), vec2(760.0, 420.0));
    caret(&mut h, 0);
    press(&mut h, Modifiers::COMMAND | Modifiers::ALT, Key::F);
    type_text(&mut h, "o.");
    snapshot(&mut h, "find_bar");
}

#[test]
fn snapshot_placeholder_and_big_script() {
    let _gpu = support::gpu_turn();
    let mut h = harness_with("", Dialect::Postgres, FakeSource::new(None, None), vec2(480.0, 120.0));
    h.state_mut().placeholder = Some("Write a query… (Cmd/Ctrl+Enter runs it)".into());
    h.run_steps(2);
    snapshot(&mut h, "placeholder");

    let big = support::big_script(1 << 20);
    let mut h = harness_with(&big, Dialect::Postgres, FakeSource::new(None, None), vec2(640.0, 360.0));
    let mid = big[big.len() / 2..].find("SELECT u.email").unwrap() + big.len() / 2;
    caret(&mut h, mid);
    snapshot(&mut h, "big_script");
}
