//! Drives the whole app headlessly (egui_kittest + wgpu): connects to an SQLite database, runs a query,
//! opens and edits a table, and (with `SAG_UI_SNAPSHOTS=1`) saves pictures of each step to `app/snapshots/`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Key, Modifiers, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use sag_core::{ConnectionConfig, DbKind, Outcome, Run, opt, run_statements};

use crate::app::SagApp;
use crate::session::Tab;
use crate::store::Store;

const ROWS: u64 = 200_000;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sag-ui-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A database with a `customers` table of [`ROWS`] rows, an `orders` table and a view.
fn make_db(path: &Path) {
    let mut c = ConnectionConfig::new(DbKind::Sqlite);
    c.path = path.to_string_lossy().into_owned();
    c.set_option(opt::CREATE, "true");
    let env = sag_connect::Env {
        known_hosts: path.with_extension("hosts.json"),
        verifier: Arc::new(sag_connect::sag_ssh::TrustedOnly),
        ssh_profiles: Vec::new(),
    };
    let sql = [
        "create table customers(id integer primary key, name text not null, email text, city text, balance real, active integer, created_at text)",
        "create table orders(id integer primary key, customer_id integer references customers(id), total real, status text)",
        "create view big_spenders as select * from customers where balance > 900",
        &format!(
            "with recursive g(i) as (select 1 union all select i+1 from g where i < {ROWS}) \
             insert into customers select i, 'Customer ' || i, 'user' || i || '@example.com', \
             case i % 5 when 0 then 'Amsterdam' when 1 then 'Kraków' when 2 then 'Tōkyō' when 3 then 'Porto' else null end, \
             round((i * 37 % 100000) / 100.0 - 300, 2), i % 3 <> 0, datetime(1700000000 + i * 60, 'unixepoch') from g"
        ),
        "insert into orders select id, id, balance * 2, case id % 3 when 0 then 'paid' when 1 then 'shipped' else 'open' end from customers where id <= 5000",
    ];
    crate::task::runtime().block_on(async {
        let opened = sag_connect::connect(&c, &env).await.expect("open the test database");
        let run = Arc::new(Run::new(None));
        run_statements(opened.driver.clone(), sql.iter().map(|s| s.to_string()).collect(), run.clone(), None, false)
            .await;
        for o in run.outcomes() {
            if let Outcome::Error { error, statement, .. } = o {
                panic!("{statement}: {error}");
            }
        }
        opened.driver.close().await;
    });
}

/// Pictures are rendered (with wgpu, which needs a GPU or a software driver) only when
/// `SAG_UI_SNAPSHOTS=1`; the test itself runs without them.
fn snapshots() -> bool {
    std::env::var("SAG_UI_SNAPSHOTS").is_ok_and(|v| v == "1")
}

/// With snapshots on, every test renders and holds this for its whole run, so they take turns: each
/// harness makes its own Vulkan instance, and the Vulkan loader on Linux crashes when several threads
/// create or drop instances at once.
fn gpu_turn() -> Option<std::sync::MutexGuard<'static, ()>> {
    static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());
    snapshots().then(|| GPU.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
}

fn harness(store: Store) -> Harness<'static, SagApp> {
    let mut b = Harness::builder()
        .with_size(vec2(1360.0, 860.0))
        .with_pixels_per_point(1.0)
        .with_os(egui::os::OperatingSystem::Mac)
        .with_accessibility_check(false);
    if snapshots() {
        b = b.wgpu();
    }
    let mut h = b.build_eframe(move |cc| SagApp::with_store(cc, store));
    h.run_steps(4);
    h
}

/// Steps the app (letting background tasks finish) until `done` holds, or fails after `timeout`.
fn wait_until(
    h: &mut Harness<'static, SagApp>,
    what: &str,
    timeout: Duration,
    mut done: impl FnMut(&mut Harness<'static, SagApp>) -> bool,
) {
    let start = Instant::now();
    loop {
        h.step();
        if done(h) {
            h.run_steps(3);
            return;
        }
        assert!(start.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn save(h: &mut Harness<'static, SagApp>, name: &str) {
    if !snapshots() {
        return;
    }
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("snapshots");
    std::fs::create_dir_all(&dir).unwrap();
    let image = h.render().expect("render");
    image.save(dir.join(format!("{name}.png"))).unwrap();
}

#[test]
fn connect_query_and_browse() {
    let _gpu = gpu_turn();
    let dir = scratch("e2e");
    let db = dir.join("demo.db");
    make_db(&db);

    let store = Store::at(dir.join("config"));
    let mut c = ConnectionConfig::new(DbKind::Sqlite);
    c.id = "demo".into();
    c.name = "Demo shop".into();
    c.path = db.to_string_lossy().into_owned();
    store.save_connections(&[c]).unwrap();

    let mut h = harness(store);
    save(&mut h, "01-connections");
    h.query_all_by_label("New connection").next().expect("the New connection button").click();
    h.run_steps(3);
    save(&mut h, "01-new-connection");

    // Connect: select the saved connection, then press Connect in its form.
    h.get_by_label("Demo shop").click();
    h.run_steps(3);
    save(&mut h, "02-connection-form");
    h.get_by_label("Connect").click();
    wait_until(&mut h, "the session", Duration::from_secs(20), |h| !h.state_mut().sessions_mut().is_empty());
    wait_until(&mut h, "the sidebar", Duration::from_secs(20), |h| h.query_by_label("customers").is_some());
    save(&mut h, "03-connected");

    // Run a query that returns every row.
    {
        let app = h.state_mut();
        let s = &mut app.sessions_mut()[0];
        let Some(Tab::Query(q)) = s.tabs.get_mut(s.active) else { panic!("expected a query tab") };
        q.sql = "select c.*, o.total as order_total, o.status\nfrom customers c\nleft join orders o on o.customer_id = c.id\norder by c.id;".into();
        q.limit = 0;
    }
    h.run_steps(2);
    h.get_by_label("Run").click();
    let start = Instant::now();
    wait_until(&mut h, "the query", Duration::from_secs(60), |h| {
        let app = h.state_mut();
        let s = &mut app.sessions_mut()[0];
        matches!(s.tabs.get(s.active), Some(Tab::Query(q)) if !q.results.is_running() && q.results.has_results())
    });
    let elapsed = start.elapsed();
    let rows = {
        let app = h.state_mut();
        let s = &mut app.sessions_mut()[0];
        let Some(Tab::Query(q)) = s.tabs.get(s.active) else { unreachable!() };
        q.results.total_rows()
    };
    eprintln!("query: {rows} rows in {elapsed:?} (including UI frames)");
    assert_eq!(rows, ROWS);
    save(&mut h, "04-query-results");

    // Sort the results by a column (client side, in the background).
    h.key_press_modifiers(Modifiers::NONE, Key::Escape);
    h.run_steps(2);

    // Open the customers table from the sidebar.
    h.get_by_label("customers").click();
    wait_until(&mut h, "the table tab", Duration::from_secs(20), |h| {
        let app = h.state_mut();
        let s = &mut app.sessions_mut()[0];
        matches!(s.tabs.get(s.active), Some(Tab::Table(t)) if t.is_loaded())
    });
    save(&mut h, "05-table");

    // Edit a cell: select customers.name of the first row, type over it, commit, then apply.
    let cell = table_tab(&mut h).cell_rect(0, 1).expect("the first name cell is visible");
    click_at(&mut h, cell.center());
    for c in "Ada Lovelace".chars() {
        h.event(egui::Event::Text(c.to_string()));
    }
    h.run_steps(2);
    h.key_press_modifiers(Modifiers::NONE, Key::Enter);
    h.run_steps(3);
    save(&mut h, "06-staged-edit");
    h.get_by_label("Apply 1").click();
    h.run_steps(3);
    save(&mut h, "07-confirm-apply");
    h.get_by_label("Apply").click();
    wait_until(&mut h, "the edit to apply", Duration::from_secs(20), |h| !table_tab(h).is_applying());
    let name = crate::task::runtime().block_on(async {
        let mut c = ConnectionConfig::new(DbKind::Sqlite);
        c.path = db.to_string_lossy().into_owned();
        let env = sag_connect::Env {
            known_hosts: dir.join("hosts.json"),
            verifier: Arc::new(sag_connect::sag_ssh::TrustedOnly),
            ssh_profiles: Vec::new(),
        };
        let opened = sag_connect::connect(&c, &env).await.unwrap();
        let rows = sag_core::query_values(&*opened.driver, "select name from customers where id = 1").await.unwrap();
        opened.driver.close().await;
        rows[0][0].clone()
    });
    assert_eq!(name, sag_core::Value::Text("Ada Lovelace".into()));
    save(&mut h, "08-applied");

    // The table's structure.
    h.get_by_label("Structure").click();
    wait_until(&mut h, "the structure view", Duration::from_secs(10), |h| h.query_by_label("Nullable").is_some());
    save(&mut h, "09-structure");

    // A failing statement in a new query tab shows the server's error.
    h.key_press_modifiers(Modifiers::COMMAND, Key::T);
    h.run_steps(3);
    {
        let app = h.state_mut();
        let s = &mut app.sessions_mut()[0];
        let Some(Tab::Query(q)) = s.tabs.get_mut(s.active) else { panic!("expected a new query tab") };
        q.sql = "select id, nmae from customers;".into();
    }
    h.run_steps(2);
    h.get_by_label("Run").click();
    wait_until(&mut h, "the error", Duration::from_secs(10), |h| {
        let app = h.state_mut();
        let s = &mut app.sessions_mut()[0];
        matches!(s.tabs.get(s.active), Some(Tab::Query(q)) if q.results.first_error().is_some())
    });
    save(&mut h, "10-error");

    // Settings.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Comma);
    h.run_steps(4);
    save(&mut h, "11-settings");
    for (section, name) in
        [("Layout", "12-settings-layout"), ("Editor and data", "13-settings-editor"), ("About", "14-settings-about")]
    {
        h.get_by_label(section).click();
        h.run_steps(3);
        save(&mut h, name);
    }
    h.get_by_label("Done").click();
    h.run_steps(3);
    assert!(h.query_by_label("Editor and data").is_none(), "Done closes the settings");
}

/// Light, dark and following the system: the theme follows the Mode setting and, on System, the operating
/// system as it changes. With snapshots on, pictures the app and its settings in light.
#[test]
fn light_dark_and_system() {
    let _gpu = gpu_turn();
    let dir = scratch("modes");
    let db = dir.join("demo.db");
    make_db(&db);
    let store = Store::at(dir.join("config"));
    let mut c = ConnectionConfig::new(DbKind::Sqlite);
    c.id = "demo".into();
    c.name = "Demo shop".into();
    c.path = db.to_string_lossy().into_owned();
    store.save_connections(&[c]).unwrap();
    store.save_settings(&crate::store::Settings { appearance: crate::theme::Appearance::Light, ..Default::default() });

    let mut h = harness(store);
    assert!(h.state().theme().light, "Light mode paints a light theme");
    assert_eq!(h.state().theme().id, crate::theme::ThemeId::Paper);
    save(&mut h, "light-01-connections");

    h.get_by_label("Demo shop").click();
    h.run_steps(3);
    h.get_by_label("Connect").click();
    wait_until(&mut h, "the session", Duration::from_secs(20), |h| !h.state_mut().sessions_mut().is_empty());
    wait_until(&mut h, "the sidebar", Duration::from_secs(20), |h| h.query_by_label("customers").is_some());
    {
        let app = h.state_mut();
        let s = &mut app.sessions_mut()[0];
        let Some(Tab::Query(q)) = s.tabs.get_mut(s.active) else { panic!("expected a query tab") };
        q.sql = "-- Big spenders first\nselect id, name, email, city, balance, active\nfrom customers\nwhere balance > 100 and city is not null\norder by balance desc;".into();
        q.limit = 1000;
    }
    h.run_steps(2);
    h.get_by_label("Run").click();
    wait_until(&mut h, "the query", Duration::from_secs(60), |h| {
        let app = h.state_mut();
        let s = &mut app.sessions_mut()[0];
        matches!(s.tabs.get(s.active), Some(Tab::Query(q)) if !q.results.is_running() && q.results.has_results())
    });
    save(&mut h, "light-02-query");

    h.key_press_modifiers(Modifiers::COMMAND, Key::Comma);
    h.run_steps(4);
    save(&mut h, "light-03-settings");

    // Dark, from the Mode switch.
    h.get_by_label("Dark").click();
    h.run_steps(3);
    assert!(!h.state().theme().light);
    assert_eq!(h.state().theme().id, crate::theme::ThemeId::Charcoal);
    save(&mut h, "light-04-settings-dark");

    // System: follows the operating system, and its changes.
    h.get_by_label("System").click();
    h.input_mut().system_theme = Some(egui::Theme::Light);
    h.run_steps(3);
    assert!(h.state().theme().light, "System follows a light system");
    save(&mut h, "light-05-settings-system");
    h.input_mut().system_theme = Some(egui::Theme::Dark);
    h.run_steps(3);
    assert!(!h.state().theme().light, "System follows the system to dark");

    // Picking a light theme while dark is forced switches to light.
    h.get_by_label("Dark").click();
    h.run_steps(2);
    h.get_by_label("Sand").click();
    h.run_steps(3);
    assert!(h.state().theme().light);
    assert_eq!(h.state().theme().id, crate::theme::ThemeId::Sand);
    h.get_by_label("Done").click();
    h.run_steps(3);
    save(&mut h, "light-06-sand");
}

fn table_tab<'h>(h: &'h mut Harness<'static, SagApp>) -> &'h mut crate::table_tab::TableTab {
    let s = &mut h.state_mut().sessions_mut()[0];
    let active = s.active;
    match s.tabs.get_mut(active) {
        Some(Tab::Table(t)) => t,
        _ => panic!("expected a table tab"),
    }
}

fn click_at(h: &mut Harness<'static, SagApp>, pos: egui::Pos2) {
    h.event(egui::Event::PointerMoved(pos));
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
    }
    h.run_steps(2);
}

/// A sheet of every database's badge at the sizes the app uses, at 1× and 2× (snapshots only).
#[test]
fn kind_badges() {
    let _gpu = gpu_turn();
    if !snapshots() {
        return;
    }
    let theme = crate::app::theme_of(&crate::store::Settings::default(), None);
    for ppp in [1.0, 2.0] {
        let sizes = [18.0, 22.0, 26.0, 28.0, 34.0, 48.0];
        let mut h = Harness::builder()
            .with_size(vec2(24.0 + sizes.iter().sum::<f32>() + 12.0 * sizes.len() as f32, 24.0 + 58.0 * 12.0))
            .with_pixels_per_point(ppp)
            .wgpu()
            .build_ui(|ui| {
                theme.apply(ui.ctx());
                ui.painter().rect_filled(ui.max_rect().expand(20.0), 0.0, theme.p.bg_panel);
                for kind in DbKind::ALL {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        for s in sizes {
                            crate::widgets::kind_badge(ui, kind, s);
                        }
                    });
                    ui.add_space(4.0);
                }
            });
        h.run_steps(2);
        save_ui(&mut h, &format!("badges-{ppp}x"));
    }
}

fn save_ui(h: &mut Harness<'_>, name: &str) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("snapshots");
    std::fs::create_dir_all(&dir).unwrap();
    h.render().expect("render").save(dir.join(format!("{name}.png"))).unwrap();
}

/// The top bar with grouped connections, as on macOS (room for the traffic lights) and elsewhere
/// (snapshots only).
#[test]
fn title_bar() {
    let _gpu = gpu_turn();
    if !snapshots() {
        return;
    }
    let dir = scratch("title-bar");
    let mut list = Vec::new();
    let mut open = Vec::new();
    for (name, group) in [
        ("Callify", Some("Production")),
        ("Shelfcast", Some("Production")),
        ("Santa's Ledger", Some("Production")),
        ("CoreSpec", Some("Staging")),
        ("Scratch", None),
    ] {
        // One DuckDB among the SQLite files, so the tabs show different logos.
        let kind = if name == "CoreSpec" { DbKind::DuckDb } else { DbKind::Sqlite };
        let path = dir.join(format!("{}.{}", list.len(), if kind == DbKind::DuckDb { "duckdb" } else { "db" }));
        let mut c = ConnectionConfig::new(kind);
        c.id = format!("c{}", list.len());
        c.name = name.into();
        c.group = group.map(str::to_string);
        c.path = path.to_string_lossy().into_owned();
        c.set_option(opt::CREATE, "true");
        open.push(crate::store::OpenConnection { connection_id: c.id.clone(), ..Default::default() });
        list.push(c);
    }
    let store = Store::at(dir.join("config"));
    let mut settings = crate::store::Settings::default();
    settings.group_colors.insert("Production".into(), "#ef4444".into());
    settings.group_colors.insert("Staging".into(), "#f59e0b".into());
    store.save_settings(&settings);
    store.save_connections(&list).unwrap();
    store.save_workspace(&crate::store::Workspace { connections: open, active: Some("c2".into()) });

    let mut h = harness(store);
    wait_until(&mut h, "the connections", Duration::from_secs(20), |h| h.state_mut().sessions_mut().len() == 5);
    save(&mut h, "title-bar");
    h.state_mut().chrome_mut().fake_lights = Some(crate::chrome::Lights { right: 66.0, height: 40.0 });
    h.run_steps(3);
    save(&mut h, "title-bar-mac");
    h.get_by_label("Staging").click();
    h.run_steps(3);
    save(&mut h, "title-bar-folded");
    h.state_mut().settings_mut().tabs_vertical = true;
    h.run_steps(3);
    save(&mut h, "title-bar-rail-mac");
}

/// The connection in `SAG_TEST_CRDB=postgres://user[:pass]@host:port/db`, as a CockroachDB connection.
fn cockroach_config() -> Option<ConnectionConfig> {
    let url = std::env::var("SAG_TEST_CRDB").ok()?;
    let rest = url.split_once("://")?.1;
    let (auth, hostdb) = rest.split_once('@')?;
    let (user, pass) = auth.split_once(':').unwrap_or((auth, ""));
    let (hostport, db) = hostdb.split_once('/').unwrap_or((hostdb, ""));
    let (host, port) = hostport.split_once(':').unwrap_or((hostport, "26257"));
    let mut c = ConnectionConfig::new(DbKind::CockroachDb);
    c.host = host.into();
    c.port = port.parse().ok()?;
    c.user = user.into();
    c.database = db.into();
    c.secrets.password = Some(pass.to_string()).filter(|p| !p.is_empty());
    Some(c)
}

/// Runs `sql` on the connection `c`, failing the test on any error.
fn exec(c: &ConnectionConfig, dir: &Path, sql: &[&str]) {
    let env = sag_connect::Env {
        known_hosts: dir.join("hosts.json"),
        verifier: Arc::new(sag_connect::sag_ssh::TrustedOnly),
        ssh_profiles: Vec::new(),
    };
    crate::task::runtime().block_on(async {
        let opened = sag_connect::connect(c, &env).await.expect("connect");
        let run = Arc::new(Run::new(None));
        run_statements(opened.driver.clone(), sql.iter().map(|s| s.to_string()).collect(), run.clone(), None, false)
            .await;
        for o in run.outcomes() {
            if let Outcome::Error { error, statement, .. } = o {
                panic!("{statement}: {error}");
            }
        }
        opened.driver.close().await;
    });
}

/// A CockroachDB connection: its tables show in the sidebar (they didn't while the catalog filtered on a
/// partition flag CockroachDB leaves NULL) and open in a tab. Runs only with `SAG_TEST_CRDB` set (see
/// [`cockroach_config`]); makes and drops a `sag_ui` database there.
#[test]
fn cockroach_sidebar() {
    let _gpu = gpu_turn();
    let Some(server) = cockroach_config() else { return };
    let dir = scratch("cockroach");
    exec(
        &server,
        &dir,
        &[
            "DROP DATABASE IF EXISTS sag_ui CASCADE",
            "CREATE DATABASE sag_ui",
            "CREATE TABLE sag_ui.public.orders (id INT PRIMARY KEY, total DECIMAL)",
            "CREATE TABLE sag_ui.public.customers (name STRING, city STRING)",
            "INSERT INTO sag_ui.public.customers VALUES ('Ann', 'Porto'), ('Bob', 'Kraków')",
        ],
    );
    let mut c = server.clone();
    c.id = "crdb".into();
    c.name = "Roach cluster".into();
    c.database = "sag_ui".into();
    let store = Store::at(dir.join("config"));
    store.save_connections(&[c]).unwrap();

    let mut h = harness(store);
    h.get_by_label("Roach cluster").click();
    h.run_steps(3);
    h.get_by_label("Connect").click();
    wait_until(&mut h, "the tables in the sidebar", Duration::from_secs(30), |h| {
        h.query_by_label("customers").is_some() && h.query_by_label("orders").is_some()
    });
    assert_eq!(h.state_mut().sessions_mut()[0].config.kind, DbKind::CockroachDb);
    save(&mut h, "cockroach-sidebar");

    // A table without a primary key opens (keyed by CockroachDB's hidden rowid).
    h.get_by_label("customers").click();
    wait_until(&mut h, "the table tab", Duration::from_secs(20), |h| {
        let s = &mut h.state_mut().sessions_mut()[0];
        matches!(s.tabs.get(s.active), Some(Tab::Table(t)) if t.is_loaded())
    });
    assert!(table_tab(&mut h).cell_rect(1, 0).is_some(), "both rows are shown");
    save(&mut h, "cockroach-table");
    drop(h);
    exec(&server, &dir, &["DROP DATABASE sag_ui CASCADE"]);
}

/// Frame times of the schema tree over a database with thousands of objects. Runs only with
/// `SAG_STRESS_PG=host:port:user:database` (`docs/stress-schema.sql` builds one).
#[test]
fn big_schema_tree() {
    let _gpu = gpu_turn();
    let Ok(target) = std::env::var("SAG_STRESS_PG") else { return };
    let parts: Vec<&str> = target.split(':').collect();
    let dir = scratch("big-tree");
    let store = Store::at(dir.join("config"));
    let mut c = ConnectionConfig::new(DbKind::Postgres);
    c.id = "big".into();
    c.name = "Big schema".into();
    c.host = parts[0].into();
    c.port = parts[1].parse().unwrap();
    c.user = parts[2].into();
    c.database = parts[3].into();
    store.save_connections(&[c]).unwrap();

    let mut h = harness(store);
    h.get_by_label("Big schema").click();
    h.run_steps(3);
    h.get_by_label("Connect").click();
    wait_until(&mut h, "the sidebar", Duration::from_secs(30), |h| h.query_by_label("app").is_some());

    let frames = |h: &mut Harness<'static, SagApp>, what: &str| {
        let n = 30;
        let mut times = Vec::with_capacity(n);
        for i in 0..n {
            // Scroll the tree a little each frame, as a user flicking through it would.
            h.event(egui::Event::PointerMoved(egui::pos2(120.0, 400.0)));
            h.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, if i % 10 < 5 { -400.0 } else { 400.0 }),
                modifiers: Modifiers::NONE,
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
            });
            let t = Instant::now();
            h.step();
            times.push(t.elapsed());
        }
        times.sort();
        let rows = {
            let s = &mut h.state_mut().sessions_mut()[0];
            s.tree.item_count_for_tests()
        };
        eprintln!(
            "{what:<40} {rows:>7} items   median {:>8.2?}   p90 {:>8.2?}   max {:>8.2?}",
            times[n / 2],
            times[n * 9 / 10],
            times[n - 1]
        );
    };

    frames(&mut h, "connected");
    h.get_by_label("app").click();
    h.run_steps(3);
    frames(&mut h, "app schema open");
    h.get_by_label("Tables").click();
    wait_until(&mut h, "tables", Duration::from_secs(60), |h| {
        !h.state_mut().sessions_mut()[0].tree.is_loading_for_tests()
    });
    frames(&mut h, "first 1,000 tables");
    let start = Instant::now();
    {
        let ctx = h.ctx.clone();
        let s = &mut h.state_mut().sessions_mut()[0];
        s.tree.expand_all_for_tests(&ctx, &s.conn);
    }
    wait_until(&mut h, "everything", Duration::from_secs(120), |h| {
        !h.state_mut().sessions_mut()[0].tree.is_loading_for_tests()
    });
    eprintln!("every group loaded in {:?}", start.elapsed());
    frames(&mut h, "everything loaded");
    {
        let s = &mut h.state_mut().sessions_mut()[0];
        s.tree.filter = "t_04".into();
    }
    h.run_steps(2);
    frames(&mut h, "filter \"t_04\"");
    save(&mut h, "big-tree");
}

/// Saving a query to the library, finding it in the Saved view, opening it and saving changes.
#[test]
fn saved_queries() {
    let _gpu = gpu_turn();
    let dir = scratch("saved");
    let db = dir.join("demo.db");
    make_db(&db);
    let store = Store::at(dir.join("config"));
    let mut c = ConnectionConfig::new(DbKind::Sqlite);
    c.id = "demo".into();
    c.name = "Demo shop".into();
    c.path = db.to_string_lossy().into_owned();
    store.save_connections(&[c]).unwrap();
    let mut library = Vec::new();
    for (name, folder) in [
        ("Weekly signups", "Marketing"),
        ("Spring promo results", "Marketing/Programs"),
        ("Referral program payouts", "Marketing/Programs"),
        ("Churned customers", "Product"),
    ] {
        library.push(crate::library::SavedQuery {
            name: name.into(),
            folder: folder.into(),
            sql: format!("select count(*)\nfrom customers -- {name}\nwhere active = 1;"),
            kind: Some(DbKind::Sqlite),
            ..Default::default()
        });
    }
    store.save_library(&library).unwrap();

    let mut h = harness(store);
    h.get_by_label("Demo shop").click();
    h.run_steps(3);
    h.get_by_label("Connect").click();
    wait_until(&mut h, "the sidebar", Duration::from_secs(20), |h| h.query_by_label("customers").is_some());

    // Write a query and save it with ⌘S.
    {
        let s = &mut h.state_mut().sessions_mut()[0];
        let Some(Tab::Query(q)) = s.tabs.get_mut(s.active) else { panic!("expected a query tab") };
        q.sql = "select city, count(*) as customers, round(avg(balance), 2) as avg_balance\nfrom customers\ngroup by city\norder by customers desc;".into();
    }
    h.run_steps(2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    h.run_steps(3);
    assert!(h.query_by_label("Rename or move query").is_none());
    for c in "Customers by city".chars() {
        h.event(egui::Event::Text(c.to_string()));
    }
    h.run_steps(2);
    h.get_by_label("Marketing/Programs").click();
    h.run_steps(2);
    save(&mut h, "20-save-query");
    h.key_press_modifiers(Modifiers::NONE, Key::Enter);
    h.run_steps(3);
    let (title, linked) = {
        let s = &mut h.state_mut().sessions_mut()[0];
        let Some(Tab::Query(q)) = s.tabs.get(s.active) else { panic!() };
        (q.title.clone(), q.saved.clone())
    };
    assert_eq!(title, "Customers by city");
    let id = linked.expect("the tab is linked to the saved query");

    // The Saved view lists it in its folder.
    h.get_by_label("Saved  5").click();
    h.run_steps(3);
    // The tab and the list item.
    assert_eq!(h.query_all_by_label("Customers by city").count(), 2);
    save(&mut h, "21-saved-view");

    // Changing the text and saving again updates it in place.
    {
        let s = &mut h.state_mut().sessions_mut()[0];
        let Some(Tab::Query(q)) = s.tabs.get_mut(s.active) else { panic!() };
        q.sql.push_str("\n-- top cities");
    }
    h.run_steps(2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    h.run_steps(3);
    let saved = Store::at(dir.join("config")).load_library();
    assert_eq!(saved.len(), 5);
    assert!(saved.iter().find(|q| q.id == id).unwrap().sql.ends_with("-- top cities"));

    // Search, then open another saved query from the list in a tab of its own.
    {
        let s = &mut h.state_mut().sessions_mut()[0];
        s.library_view.search = "promo".into();
    }
    h.run_steps(2);
    save(&mut h, "22-saved-search");
    h.get_by_label("Spring promo results").click();
    h.run_steps(3);
    let s = &mut h.state_mut().sessions_mut()[0];
    let Some(Tab::Query(q)) = s.tabs.get(s.active) else { panic!() };
    assert_eq!(q.title, "Spring promo results");
    assert_eq!(s.tabs.len(), 2);
}

/// A trigger from the New menu's starting point, run from inside its body, then its definition opened from
/// the sidebar as a script that replaces it, in the same tab each time.
#[test]
fn routines_and_triggers() {
    let _gpu = gpu_turn();
    let dir = scratch("defs");
    let db = dir.join("demo.db");
    make_db(&db);
    let store = Store::at(dir.join("config"));
    let mut c = ConnectionConfig::new(DbKind::Sqlite);
    c.id = "demo".into();
    c.name = "Demo shop".into();
    c.path = db.to_string_lossy().into_owned();
    store.save_connections(&[c]).unwrap();

    let mut h = harness(store);
    h.get_by_label("Demo shop").click();
    h.run_steps(3);
    h.get_by_label("Connect").click();
    // Wait for the groups' contents too: rows that arrive after the right-click's position was taken push
    // "Views" down, the click lands on another row, and no menu opens (seen on loaded CI runners).
    wait_until(&mut h, "the sidebar", Duration::from_secs(20), |h| {
        h.query_by_label("Views").is_some() && !h.state_mut().sessions_mut()[0].tree.is_loading_for_tests()
    });

    // Right-click a group: a new one from its starting point.
    h.get_by_label("Views").click_secondary();
    h.run_steps(2);
    save(&mut h, "23-new-menu");
    h.get_by_label("New view").click();
    h.run_steps(3);
    let editor_id = {
        let s = &mut h.state_mut().sessions_mut()[0];
        let Some(Tab::Query(q)) = s.tabs.get_mut(s.active) else { panic!("expected a query tab") };
        assert_eq!(q.title, "New view");
        assert!(q.sql.starts_with("DROP VIEW IF EXISTS new_view;\nCREATE VIEW new_view AS"), "{}", q.sql);
        // A trigger with a blank line in its body; Run with the caret in its second half runs all of it.
        q.sql = "CREATE TRIGGER order_paid\nAFTER UPDATE OF status ON orders\nFOR EACH ROW WHEN NEW.status = 'paid'\n\
                 BEGIN\n    UPDATE customers SET balance = balance - NEW.total WHERE id = NEW.customer_id;\n\n    \
                 UPDATE customers SET active = 1 WHERE id = NEW.customer_id;\nEND;\n"
            .into();
        q.editor_id
    };
    h.run_steps(2);
    let at = {
        let s = &mut h.state_mut().sessions_mut()[0];
        let Some(Tab::Query(q)) = s.tabs.get(s.active) else { panic!() };
        q.sql.find("SET active").unwrap()
    };
    sag_editor::set_cursor(&h.ctx, editor_id, at);
    h.run_steps(3);
    h.get_by_label("Run").click();
    wait_until(&mut h, "the trigger in the sidebar", Duration::from_secs(20), |h| {
        h.query_by_label("Triggers").is_some()
    });
    h.get_by_label("Triggers").click();
    wait_until(&mut h, "the trigger", Duration::from_secs(20), |h| h.query_by_label("order_paid").is_some());

    // Its definition, written to replace it.
    h.get_by_label("order_paid").click();
    wait_until(&mut h, "the definition", Duration::from_secs(20), |h| {
        let s = &mut h.state_mut().sessions_mut()[0];
        matches!(s.tabs.get(s.active), Some(Tab::Query(q)) if q.definition.is_some())
    });
    {
        let s = &mut h.state_mut().sessions_mut()[0];
        let Some(Tab::Query(q)) = s.tabs.get(s.active) else { panic!() };
        assert_eq!(q.title, "order_paid");
        assert!(q.sql.starts_with("DROP TRIGGER IF EXISTS order_paid;\nCREATE TRIGGER order_paid"), "{}", q.sql);
        assert!(q.sql.contains("SET active = 1"), "the whole body ran: {}", q.sql);
    }
    assert!(h.query_by_label("Editing trigger").is_some());
    save(&mut h, "24-trigger-definition");

    // Showing it again comes back to the same tab.
    let tabs = {
        let s = &mut h.state_mut().sessions_mut()[0];
        s.active = 0;
        s.tabs.len()
    };
    h.run_steps(2);
    h.query_all_by_label("order_paid")
        .find(|n| egui_kittest::kittest::NodeT::accesskit_node(n).role() != egui::accesskit::Role::Tab)
        .expect("the trigger in the sidebar")
        .click();
    h.run_steps(3);
    let s = &mut h.state_mut().sessions_mut()[0];
    assert_eq!(s.tabs.len(), tabs);
    assert!(matches!(s.tabs.get(s.active), Some(Tab::Query(q)) if q.title == "order_paid"));
}

/// Long column names beside long types in the schema tree: shortened types, both cut with "…" rather
/// than drawn over each other, and the whole story in the tooltip.
#[test]
fn long_columns_in_the_tree() {
    let _gpu = gpu_turn();
    let dir = scratch("long-columns");
    let db = dir.join("videos.db");
    let mut c = ConnectionConfig::new(DbKind::Sqlite);
    c.path = db.to_string_lossy().into_owned();
    c.set_option(opt::CREATE, "true");
    let env = sag_connect::Env {
        known_hosts: db.with_extension("hosts.json"),
        verifier: Arc::new(sag_connect::sag_ssh::TrustedOnly),
        ssh_profiles: Vec::new(),
    };
    crate::task::runtime().block_on(async {
        let opened = sag_connect::connect(&c, &env).await.expect("open the test database");
        let run = Arc::new(Run::new(None));
        let sql = "create table videos(id character varying(26) primary key, organization_id character varying(26) not null, \
                   collection_id character varying(26), uploaded_by character varying(26), title character varying(255), \
                   description text, storage_disk character varying(255), original_filename character varying(255), \
                   size_bytes bigint, duration_seconds integer, feedback_due_at timestamp without time zone, \
                   published_at timestamp with time zone, feedback_reminder_sent_at timestamp without time zone default null)";
        run_statements(opened.driver.clone(), vec![sql.to_string()], run.clone(), None, false).await;
        for o in run.outcomes() {
            if let Outcome::Error { error, statement, .. } = o {
                panic!("{statement}: {error}");
            }
        }
        opened.driver.close().await;
    });
    let store = Store::at(dir.join("config"));
    let mut c = ConnectionConfig::new(DbKind::Sqlite);
    c.id = "videos".into();
    c.name = "Videos".into();
    c.path = db.to_string_lossy().into_owned();
    store.save_connections(&[c]).unwrap();

    let mut h = harness(store);
    h.get_by_label("Videos").click();
    h.run_steps(3);
    h.get_by_label("Connect").click();
    wait_until(&mut h, "the table", Duration::from_secs(20), |h| h.query_by_label("videos").is_some());
    h.get_by_label("videos").click_secondary();
    h.run_steps(2);
    h.get_by_label("Show columns").click();
    wait_until(&mut h, "the columns", Duration::from_secs(20), |h| {
        h.query_by_label("feedback_reminder_sent_at").is_some()
    });
    h.get_by_label("feedback_reminder_sent_at").hover();
    h.run_steps(40);
    assert!(h.query_by_label("timestamp without time zone").is_some(), "the full type in the tooltip");
    save(&mut h, "25-long-columns");
}

/// Frames of the running-query constellation, side by side (snapshots only).
#[test]
fn constellation_frames() {
    if !snapshots() {
        return;
    }
    let theme = crate::app::theme_of(&crate::store::Settings::default(), None);
    let times = [0.25_f32, 1.2, 2.6, 4.2, 5.4];
    let (w, h) = (520.0, 360.0);
    let mut harness =
        Harness::builder().with_size(vec2(w * times.len() as f32, h)).with_pixels_per_point(2.0).wgpu().build_ui(
            |ui| {
                theme.apply(ui.ctx());
                for (i, t) in times.iter().enumerate() {
                    let r = egui::Rect::from_min_size(egui::pos2(i as f32 * w, 0.0), vec2(w, h));
                    ui.painter().rect_filled(r, 0.0, theme.p.bg);
                    if let Some(fig) = crate::stars::figure_rect(r) {
                        crate::stars::paint(&ui.painter_at(r), fig, *t, &theme);
                        ui.painter().text(
                            egui::pos2(r.center().x, fig.bottom() + 34.0),
                            egui::Align2::CENTER_CENTER,
                            format!("Running · {t:.1} s"),
                            theme.ui_font(),
                            theme.p.text_muted,
                        );
                    }
                }
            },
        );
    harness.run_steps(2);
    save_ui(&mut harness, "constellation");
}
