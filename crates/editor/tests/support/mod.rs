//! A fake schema for completion and sample scripts, shared by the tests and the demo
//! (`examples/demo.rs` includes this file).
#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sag_core::{Dialect, TableRef};
use sag_editor::{CompletionItem, CompletionKind, CompletionSource};

/// (schema, name, is a view, columns with types)
type Table = (Option<&'static str>, &'static str, bool, &'static [(&'static str, &'static str)]);

const TABLES: &[Table] = &[
    (None, "users", false, &[("id", "bigint"), ("email", "text"), ("name", "text"), ("created_at", "timestamptz")]),
    (
        None,
        "orders",
        false,
        &[
            ("id", "bigint"),
            ("user_id", "bigint"),
            ("total", "numeric"),
            ("status", "text"),
            ("created_at", "timestamptz"),
        ],
    ),
    (
        None,
        "order_items",
        false,
        &[("order_id", "bigint"), ("product_id", "bigint"), ("qty", "int"), ("price", "numeric")],
    ),
    (None, "products", false, &[("id", "bigint"), ("name", "text"), ("price", "numeric")]),
    (None, "active_users", true, &[("id", "bigint"), ("email", "text")]),
    (
        Some("analytics"),
        "events",
        false,
        &[("id", "bigint"), ("user_id", "bigint"), ("kind", "text"), ("payload", "jsonb"), ("at", "timestamptz")],
    ),
    (Some("analytics"), "sessions", false, &[("id", "bigint"), ("user_id", "bigint"), ("started", "timestamptz")]),
];

/// Tables and columns from a fixed schema. With a delay, columns arrive that long after they are
/// requested (from another thread, repainting `ctx`), like a real connection.
#[derive(Clone)]
pub struct FakeSource {
    delay: Option<Duration>,
    loaded: Arc<Mutex<HashSet<TableRef>>>,
    pub requests: Arc<Mutex<Vec<TableRef>>>,
    ctx: Option<egui::Context>,
}

impl FakeSource {
    pub fn new(delay: Option<Duration>, ctx: Option<egui::Context>) -> Self {
        FakeSource { delay, loaded: Default::default(), requests: Default::default(), ctx }
    }

    /// Whether the columns of `t` have arrived.
    pub fn has_loaded(&self, t: &TableRef) -> bool {
        self.loaded.lock().unwrap().contains(t)
    }

    fn known(t: &TableRef) -> Option<&'static [(&'static str, &'static str)]> {
        TABLES.iter().find(|(s, n, _, _)| *s == t.schema.as_deref() && *n == t.name).map(|x| x.3)
    }
}

impl CompletionSource for FakeSource {
    fn schemas(&self) -> Vec<String> {
        vec!["public".into(), "analytics".into()]
    }

    fn tables(&self, schema: Option<&str>) -> Vec<CompletionItem> {
        TABLES
            .iter()
            .filter(|(s, ..)| schema.is_none() || *s == schema || (schema == Some("public") && s.is_none()))
            .map(|(s, n, view, _)| {
                let label = match (schema, s) {
                    (None, Some(s)) => format!("{s}.{n}"),
                    _ => n.to_string(),
                };
                let kind = if *view { CompletionKind::View } else { CompletionKind::Table };
                CompletionItem::new(label, kind).with_detail(s.unwrap_or("public"))
            })
            .collect()
    }

    fn columns(&self, t: &TableRef) -> Option<Vec<CompletionItem>> {
        if self.delay.is_some() && !self.loaded.lock().unwrap().contains(t) {
            return None;
        }
        let cols = Self::known(t).unwrap_or(&[]);
        Some(cols.iter().map(|(c, ty)| CompletionItem::column(*c).with_detail(*ty)).collect())
    }

    fn request_columns(&self, t: &TableRef) {
        self.requests.lock().unwrap().push(t.clone());
        let Some(delay) = self.delay else { return };
        let (loaded, t, ctx) = (self.loaded.clone(), t.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            loaded.lock().unwrap().insert(t);
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }
}

pub const SAMPLE: &str = "-- Revenue by customer, last 30 days
SELECT u.email,
       count(*) AS orders,
       sum(o.total) AS revenue
FROM users u
JOIN orders o ON o.user_id = u.id
WHERE o.created_at > now() - interval '30 days'
  AND o.status <> 'cancelled'
GROUP BY u.email
ORDER BY revenue DESC
LIMIT 50;

/* Product mix */
SELECT p.name, sum(i.qty * i.price) AS sold
FROM order_items i
JOIN products p ON p.id = i.product_id
GROUP BY 1;

CREATE FUNCTION touch() RETURNS trigger AS $$
BEGIN
  NEW.updated_at := now(); -- keep it fresh
  RETURN NEW;
END $$ LANGUAGE plpgsql;

SELECT 'naïve café' AS label, 3.14e2 AS n, 0x1F AS hex, $1 AS param;
";

pub fn sample_for(d: Dialect) -> &'static str {
    match d {
        Dialect::MySql => {
            "# Orders by status\nSELECT `status`, COUNT(*) AS n, \"text\" AS s\nFROM orders\nWHERE created_at > NOW() - INTERVAL 7 DAY -- recent\nGROUP BY `status`;\n"
        }
        Dialect::TSql => {
            "SELECT TOP 10 [u].[email], @limit AS l\nFROM [dbo].[users] AS [u]\nWHERE [u].[name] LIKE N'%ann%';\n"
        }
        Dialect::Mongo => {
            "// Recent orders\ndb.orders.find({ status: \"paid\", total: { $gt: 100 } }).sort({ created_at: -1 }).limit(20)\n"
        }
        Dialect::Redis => "# Session keys\nHGETALL session:42\nSET greeting \"hello world\" EX 60\n",
        _ => SAMPLE,
    }
}

/// A script of at least `bytes` bytes made of the sample repeated, numbered so lines differ.
pub fn big_script(bytes: usize) -> String {
    let mut s = String::with_capacity(bytes + SAMPLE.len());
    let mut i = 0;
    while s.len() < bytes {
        s.push_str(&format!("-- part {i}\n"));
        s.push_str(SAMPLE);
        s.push('\n');
        i += 1;
    }
    s
}

/// Tests that render hold this for their whole run, so they take turns: every harness that renders makes
/// its own Vulkan instance, and the Vulkan loader on Linux crashes when several threads create or drop
/// instances at once (seen in CI with Mesa's software driver).
pub fn gpu_turn() -> std::sync::MutexGuard<'static, ()> {
    static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());
    GPU.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
