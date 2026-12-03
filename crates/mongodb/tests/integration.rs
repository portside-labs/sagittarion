//! Integration tests against a real server. Set `SAG_TEST_MONGO_URL` (e.g.
//! `mongodb://127.0.0.1:27017/?directConnection=true`); without it every test passes without doing anything.
//!
//! The tests create and drop databases named `sagtest_*`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use sag_core::{
    BrowseRequest, Cell, Change, ConnectionConfig, DbKind, Driver, ExecContext, ListRequest, NetTarget, ObjectKind,
    ObjectRef, Outcome, Run, SortDir, TableRef, Value, ValueKind,
};

fn config(db: &str) -> Option<ConnectionConfig> {
    let url = std::env::var("SAG_TEST_MONGO_URL").ok()?;
    let mut c = ConnectionConfig::new(DbKind::MongoDb);
    c.url = url;
    c.database = db.to_string();
    Some(c)
}

async fn open(db: &str) -> Option<Arc<dyn Driver>> {
    let c = config(db)?;
    let t = NetTarget::direct(&c);
    Some(sag_mongodb::connect(&c, &t).await.expect("connect"))
}

struct Res {
    columns: Vec<String>,
    kinds: Vec<ValueKind>,
    rows: Vec<Vec<String>>,
    truncated: bool,
}

impl Res {
    fn col(&self, name: &str) -> usize {
        self.columns.iter().position(|c| c == name).unwrap_or_else(|| panic!("no column {name} in {:?}", self.columns))
    }
}

fn cell_text(c: Cell<'_>) -> String {
    match c {
        Cell::Null => "NULL".into(),
        other => other.to_plain(),
    }
}

fn rows_of(run: &Run) -> Option<Res> {
    for o in run.outcomes() {
        if let Outcome::Rows(rs) = o {
            let snap = rs.snapshot();
            let mut rows = Vec::new();
            snap.for_each_row(|_, b, r| rows.push((0..b.columns.len()).map(|c| cell_text(b.cell(r, c))).collect()));
            return Some(Res {
                columns: rs.columns.iter().map(|c| c.name.clone()).collect(),
                kinds: rs.columns.iter().map(|c| c.kind).collect(),
                rows,
                truncated: rs.status().truncated,
            });
        }
    }
    None
}

fn done_of(run: &Run) -> Option<(Option<u64>, Option<String>)> {
    run.outcomes().into_iter().find_map(|o| match o {
        Outcome::Done { affected, message, .. } => Some((affected, message)),
        _ => None,
    })
}

async fn exec_with(d: &Arc<dyn Driver>, cmd: &str, max_rows: Option<u64>, read_only: bool) -> anyhow::Result<Arc<Run>> {
    let run = Arc::new(Run::default());
    let mut ctx = ExecContext::new(run.clone(), cmd);
    ctx.max_rows = max_rows;
    ctx.read_only = read_only;
    d.execute(cmd, &ctx).await?;
    Ok(run)
}

async fn rows(d: &Arc<dyn Driver>, cmd: &str) -> Res {
    let run = exec_with(d, cmd, None, false).await.unwrap_or_else(|e| panic!("{cmd}: {e:#}"));
    rows_of(&run).unwrap_or_else(|| panic!("{cmd}: no rows"))
}

async fn done(d: &Arc<dyn Driver>, cmd: &str) -> (Option<u64>, String) {
    let run = exec_with(d, cmd, None, false).await.unwrap_or_else(|e| panic!("{cmd}: {e:#}"));
    let (a, m) = done_of(&run).unwrap_or_else(|| panic!("{cmd}: no message"));
    (a, m.unwrap_or_default())
}

async fn value(d: &Arc<dyn Driver>, cmd: &str) -> String {
    rows(d, cmd).await.rows[0][0].clone()
}

async fn fresh(db: &str) -> Option<Arc<dyn Driver>> {
    let d = open(db).await?;
    done(&d, "db.dropDatabase()").await;
    Some(d)
}

#[tokio::test]
async fn shell_commands() {
    let Some(d) = fresh("sagtest_shell").await else { return };
    let (n, msg) = done(
        &d,
        "db.people.insertMany([
            {_id: 1, name: 'Ann', age: 31, tags: ['a', 'b'], joined: ISODate('2024-01-31T12:00:00Z')},
            {_id: 2, name: 'Bob', age: 25, address: {city: 'Oslo'}},
            {_id: 3, name: 'Cid', age: NumberLong(40), score: 2.5}, // comment
        ])",
    )
    .await;
    assert_eq!(n, Some(3));
    assert!(msg.contains("Inserted 3 documents"), "{msg}");

    let r = rows(&d, "db.people.find({age: {$gt: 26}}, {name: 1, age: 1}).sort({age: -1})").await;
    assert_eq!(r.columns, ["_id", "name", "age"]);
    assert_eq!(r.rows, [["3", "Cid", "40"], ["1", "Ann", "31"]]);
    assert_eq!(r.kinds[2], ValueKind::Int);

    let r = rows(&d, "db.getCollection('people').findOne({name: /^b/i})").await;
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][r.col("address")], r#"{"city": "Oslo"}"#);
    assert_eq!(r.kinds[r.col("address")], ValueKind::Json);

    let r = rows(&d, "db.people.find().skip(1).limit(1)").await;
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][0], "2");

    let r = rows(&d, "db.people.aggregate([{$group: {_id: null, total: {$sum: '$age'}, n: {$sum: 1}}}])").await;
    assert_eq!(r.rows[0][r.col("total")], "96");

    assert_eq!(value(&d, "db.people.countDocuments({age: {$gte: 30}})").await, "2");
    assert_eq!(value(&d, "db.people.estimatedDocumentCount()").await, "3");
    assert_eq!(value(&d, "db.people.find({age: 25}).count()").await, "1");
    let r = rows(&d, "db.people.distinct('name', {age: {$lt: 40}})").await;
    assert_eq!(r.rows, [["Ann"], ["Bob"]]);

    let (n, msg) = done(&d, "db.people.updateOne({_id: 2}, {$set: {age: 26}, $push: {tags: 'new'}})").await;
    assert_eq!(n, Some(1));
    assert!(msg.starts_with("Matched 1, modified 1"), "{msg}");
    let (n, _) = done(&d, "db.people.updateMany({}, {$inc: {visits: 1}})").await;
    assert_eq!(n, Some(3));
    let (_, msg) = done(&d, "db.people.updateOne({_id: 9}, {$set: {name: 'Zed'}}, {upsert: true})").await;
    assert!(msg.contains("upserted 9"), "{msg}");
    done(&d, "db.people.replaceOne({_id: 9}, {name: 'Zed', age: 50})").await;
    let r = rows(&d, "db.people.findOneAndUpdate({_id: 9}, {$inc: {age: 1}}, {returnDocument: 'after'})").await;
    assert_eq!(r.rows[0][r.col("age")], "51");
    let (n, _) = done(&d, "db.people.deleteOne({_id: 9})").await;
    assert_eq!(n, Some(1));

    let (_, msg) = done(&d, "db.people.createIndex({name: 1, age: -1}, {unique: true})").await;
    assert_eq!(msg, "Created index: name_1_age_-1");
    let r = rows(&d, "db.people.getIndexes()").await;
    assert_eq!(r.rows.len(), 2);
    done(&d, "db.people.dropIndex('name_1_age_-1')").await;

    // Server errors keep their code name.
    let e = exec_with(&d, "db.people.insertOne({_id: 1})", None, false).await.unwrap_err();
    let dbe = e.downcast_ref::<sag_core::DbError>().expect("DbError");
    assert_eq!(dbe.code.as_deref(), Some("DuplicateKey"));
    assert!(dbe.message.contains("E11000"), "{}", dbe.message);

    // Parse errors point at the text.
    let e = exec_with(&d, "db.people.find({age: {$gt: 30}},, )", None, false).await.unwrap_err();
    assert_eq!(sag_core::error::error_position(&e), Some(33));

    // Database-level commands.
    let r = rows(&d, "show dbs").await;
    assert!(r.rows.iter().any(|row| row[0] == "sagtest_shell"));
    let r = rows(&d, "show collections").await;
    assert_eq!(r.rows, [["people", "collection"]]);
    let r = rows(&d, "db.stats()").await;
    assert!(r.rows.iter().any(|row| row[0] == "collections" && row[1] == "1"));
    assert_eq!(rows(&d, "db.runCommand({ping: 1})").await.rows[0], ["ok", "1.0"]);
    let r = rows(&d, "db.runCommand({find: 'people', filter: {_id: 1}})").await;
    assert_eq!(r.rows.len(), 1);
    let r = rows(&d, "db.people.find({_id: 1}).explain('executionStats')").await;
    assert!(r.rows.iter().any(|row| row[0] == "executionStats"));
    assert!(!value(&d, "db.version()").await.is_empty());

    // `use` switches the database for later statements.
    let (_, msg) = done(&d, "use sagtest_other").await;
    assert_eq!(msg, "switched to db sagtest_other");
    assert_eq!(d.info().database.as_deref(), Some("sagtest_other"));
    assert_eq!(value(&d, "db.getName()").await, "sagtest_other");
    assert_eq!(value(&d, "db.getSiblingDB('sagtest_shell').people.countDocuments({})").await, "3");
    done(&d, "use sagtest_shell").await;

    let (_, msg) = done(&d, "db.people.drop()").await;
    assert_eq!(msg, "Dropped collection people");
    done(&d, "db.dropDatabase()").await;
}

#[tokio::test]
async fn bson_types_become_cells() {
    let Some(d) = fresh("sagtest_types").await else { return };
    done(
        &d,
        r#"db.t.insertOne({
            _id: ObjectId("65a1b2c3d4e5f60718293a4b"),
            s: "text", i: 7, l: NumberLong("9007199254740993"), d: 1.5, whole: 2.0, b: true, n: null,
            dt: ISODate("2024-01-31T12:00:00.123Z"), dec: NumberDecimal("12.340"),
            u: UUID("3b241101-e2bb-4255-8caf-4136c566a962"), bin: BinData(0, "AQID"),
            o: {a: [1, {b: "c"}]}, re: /ab+c/i, ts: Timestamp(5, 1)
        })"#,
    )
    .await;
    let r = rows(&d, "db.t.find()").await;
    let row = &r.rows[0];
    let get = |n: &str| row[r.col(n)].clone();
    let kind = |n: &str| r.kinds[r.col(n)];
    assert_eq!(get("_id"), "65a1b2c3d4e5f60718293a4b");
    assert_eq!(get("s"), "text");
    assert_eq!((get("i"), kind("i")), ("7".into(), ValueKind::Int));
    assert_eq!(get("l"), "9007199254740993");
    assert_eq!((get("d"), kind("d")), ("1.5".into(), ValueKind::Float));
    assert_eq!(get("b"), "true");
    assert_eq!(get("n"), "NULL");
    assert_eq!((get("dt"), kind("dt")), ("2024-01-31T12:00:00.123Z".into(), ValueKind::Timestamp));
    assert_eq!((get("dec"), kind("dec")), ("12.340".into(), ValueKind::Decimal));
    assert_eq!((get("u"), kind("u")), ("3b241101-e2bb-4255-8caf-4136c566a962".into(), ValueKind::Uuid));
    assert_eq!(kind("bin"), ValueKind::Binary);
    assert_eq!(get("o"), r#"{"a": [1, {"b": "c"}]}"#);
    assert_eq!(get("re"), r#"{"$regularExpression": {"pattern": "ab+c", "options": "i"}}"#);
    assert_eq!(get("ts"), r#"{"$timestamp": {"t": 5, "i": 1}}"#);
    // Values typed back in the shell syntax find the document.
    assert_eq!(
        value(&d, "db.t.countDocuments({dt: ISODate('2024-01-31T12:00:00.123Z'), dec: NumberDecimal('12.340')})").await,
        "1"
    );
    done(&d, "db.dropDatabase()").await;
}

#[tokio::test]
async fn late_fields_go_to_other_column() {
    let Some(d) = fresh("sagtest_schemaless").await else { return };
    // Build 1500 documents; one late document has a field the sample does not.
    let mut docs = Vec::new();
    for i in 0..1500 {
        if i == 1400 {
            docs.push(format!("{{_id: {i}, v: {i}, late: 'x'}}"));
        } else {
            docs.push(format!("{{_id: {i}, v: {i}}}"));
        }
    }
    done(&d, &format!("db.c.insertMany([{}])", docs.join(","))).await;
    let r = rows(&d, "db.c.find().sort({_id: 1})").await;
    assert_eq!(r.columns, ["_id", "v", "$other"]);
    assert_eq!(r.rows.len(), 1500);
    assert_eq!(r.rows[1400][2], r#"{"late": "x"}"#);
    assert_eq!(r.rows[0][2], "NULL");
    // A row limit stops reading and says there is more.
    let run = exec_with(&d, "db.c.find()", Some(100), false).await.unwrap();
    let r = rows_of(&run).unwrap();
    assert_eq!(r.rows.len(), 100);
    assert!(r.truncated);
    let run = exec_with(&d, "db.c.aggregate([{$match: {}}])", Some(1500), false).await.unwrap();
    let r = rows_of(&run).unwrap();
    assert_eq!(r.rows.len(), 1500);
    assert!(!r.truncated);
    done(&d, "db.dropDatabase()").await;
}

#[tokio::test]
async fn read_only_refuses_writes() {
    let Some(mut c) = config("sagtest_ro") else { return };
    c.read_only = true;
    let t = NetTarget::direct(&c);
    let d = sag_mongodb::connect(&c, &t).await.unwrap();
    for cmd in [
        "db.c.insertOne({a: 1})",
        "db.c.updateMany({}, {$set: {a: 1}})",
        "db.c.deleteMany({})",
        "db.c.drop()",
        "db.c.aggregate([{$out: 'x'}])",
        "db.runCommand({drop: 'c'})",
        "db.dropDatabase()",
    ] {
        let e = exec_with(&d, cmd, None, false).await.unwrap_err();
        assert!(format!("{e:#}").contains("read-only"), "{cmd}: {e:#}");
    }
    // Reads still work, and a read-only statement context also refuses writes.
    rows(&d, "db.c.find()").await;
    let Some(rw) = open("sagtest_ro").await else { return };
    let e = exec_with(&rw, "db.c.insertOne({a: 1})", None, true).await.unwrap_err();
    assert!(format!("{e:#}").contains("read-only"));
    assert!(d.apply(&[]).await.is_err());
}

#[tokio::test]
async fn browse_count_and_apply() {
    let Some(d) = fresh("sagtest_edit").await else { return };
    done(
        &d,
        "db.items.insertMany([
            {_id: ObjectId('65a1b2c3d4e5f60718293a01'), name: 'a', qty: 1, price: 1.5, at: ISODate('2024-01-01T00:00:00Z'), meta: {x: 1}},
            {_id: ObjectId('65a1b2c3d4e5f60718293a02'), name: 'b', qty: 2, price: 2.5, at: ISODate('2024-01-02T00:00:00Z'), meta: {x: 2}},
            {_id: ObjectId('65a1b2c3d4e5f60718293a03'), name: 'c', qty: 3, price: 3.5, at: ISODate('2024-01-03T00:00:00Z'), meta: {x: 3}},
        ])",
    )
    .await;
    let table = TableRef::new(Some("sagtest_edit"), "items");
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), "");
    let req = BrowseRequest {
        table: table.clone(),
        offset: 1,
        limit: Some(10),
        order_by: vec![("qty".into(), SortDir::Desc)],
        filter: Some("{qty: {$lte: 3}}".into()),
        key_columns: vec!["_id".into()],
        rowid: None,
    };
    let info = d.browse(&req, &ctx).await.unwrap();
    assert_eq!(info.key, vec![("_id".to_string(), 0)]);
    assert!(info.sql.contains(".sort({\"qty\": -1}).skip(1).limit(10)"), "{}", info.sql);
    let r = rows_of(&run).unwrap();
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.rows[0][r.col("name")], "b");
    assert_eq!(d.count(&table, None).await.unwrap(), Some(3));
    assert_eq!(d.count(&table, Some("{qty: {$gt: 1}}")).await.unwrap(), Some(2));
    let e = d.count(&table, Some("{qty: ")).await.unwrap_err();
    assert!(sag_core::error::error_position(&e).is_some());

    // Edit values as the grid holds them: text for ObjectIds, dates, JSON.
    let id = |s: &str| vec![("_id".to_string(), Value::Text(s.to_string()))];
    let changes = vec![
        Change::Update {
            table: table.clone(),
            key: id("65a1b2c3d4e5f60718293a01"),
            values: vec![
                ("qty".into(), Value::Int(10)),
                ("price".into(), Value::Float(9.0)),
                ("at".into(), Value::Text("2025-05-05T05:05:05Z".into())),
                ("meta".into(), Value::Text("{x: 10, y: [1, 2]}".into())),
                ("note".into(), Value::Text("new field".into())),
            ],
        },
        Change::Insert {
            table: table.clone(),
            values: vec![
                ("_id".into(), Value::Default),
                ("name".into(), Value::Text("d".into())),
                ("qty".into(), Value::Int(4)),
                ("at".into(), Value::Text("2024-01-04".into())),
            ],
        },
        Change::Delete { table: table.clone(), key: id("65a1b2c3d4e5f60718293a03") },
    ];
    assert_eq!(d.apply(&changes).await.unwrap(), 3);
    let r = rows(&d, "db.items.find({_id: ObjectId('65a1b2c3d4e5f60718293a01')}, {_id: 0, qty: 1, price: 1, at: 1, meta: 1, note: 1})").await;
    assert_eq!(r.rows[0], ["10", "9.0", "2025-05-05T05:05:05.000Z", r#"{"x": 10, "y": [1, 2]}"#, "new field"]);
    // Types are kept: qty stays an int, price a double, at a date.
    assert_eq!(
        value(&d, "db.items.countDocuments({qty: {$type: 'int'}, price: {$type: 'double'}, at: {$type: 'date'}})")
            .await,
        "2"
    );
    assert_eq!(
        value(&d, "db.items.countDocuments({name: 'd', at: {$type: 'date'}, _id: {$type: 'objectId'}})").await,
        "1"
    );
    assert_eq!(value(&d, "db.items.countDocuments({})").await, "3");

    // A change that matches nothing rolls the whole batch back (replica set) or is refused up front.
    let bad = vec![
        Change::Update {
            table: table.clone(),
            key: id("65a1b2c3d4e5f60718293a02"),
            values: vec![("qty".into(), Value::Int(99))],
        },
        Change::Delete { table: table.clone(), key: id("65a1b2c3d4e5f60718293aff") },
    ];
    let e = d.apply(&bad).await.unwrap_err();
    assert!(format!("{e:#}").contains("No document with _id"), "{e:#}");
    assert_eq!(value(&d, "db.items.countDocuments({qty: 99})").await, "0");
    // Bad values are reported with the field.
    let e = d
        .apply(&[Change::Update {
            table: table.clone(),
            key: id("65a1b2c3d4e5f60718293a02"),
            values: vec![("at".into(), Value::Text("soon".into()))],
        }])
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("at: \"soon\" is not a valid date"), "{e:#}");
    done(&d, "db.dropDatabase()").await;
}

#[tokio::test]
async fn metadata() {
    let Some(d) = fresh("sagtest_meta").await else { return };
    done(&d, "db.orders.insertMany([{_id: 1, total: 5, items: [{sku: 'a'}]}, {_id: 2, total: 7.5, note: 'gift'}])")
        .await;
    done(&d, "db.orders.createIndex({total: -1})").await;
    done(&d, "db.createView('big_orders', 'orders', [{$match: {total: {$gt: 6}}}])").await;
    done(&d, "db.createCollection('capped', {capped: true, size: 4096})").await;

    let cat = d.catalog().await.unwrap();
    assert_eq!(cat.default_schema.as_deref(), Some("sagtest_meta"));
    assert_eq!(cat.schemas[0].name, "sagtest_meta");
    assert_eq!(cat.schemas[0].count(ObjectKind::Collection), Some(2));
    assert_eq!(cat.schemas[0].count(ObjectKind::View), Some(1));
    assert!(cat.schemas.iter().any(|s| s.name == "admin" && s.system));

    let objs = d
        .list_objects(&ListRequest {
            schema: Some("sagtest_meta".into()),
            kind: Some(ObjectKind::Collection),
            filter: None,
            limit: None,
        })
        .await
        .unwrap();
    let names: Vec<&str> = objs.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, ["capped", "orders"]);
    assert_eq!(objs[1].row_estimate, Some(2));
    assert_eq!(objs[0].detail.as_deref(), Some("capped"));
    let views = d
        .list_objects(&ListRequest {
            schema: Some("sagtest_meta".into()),
            kind: Some(ObjectKind::View),
            filter: Some("BIG".into()),
            limit: None,
        })
        .await
        .unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].detail.as_deref(), Some("view on orders"));

    let t = d.table_details(&TableRef::new(Some("sagtest_meta"), "orders")).await.unwrap();
    let cols: Vec<(&str, &str)> = t.columns.iter().map(|c| (c.name.as_str(), c.data_type.as_str())).collect();
    assert_eq!(cols[0], ("_id", "int"));
    assert!(cols.contains(&("total", "int | double")));
    assert!(cols.contains(&("items", "array")));
    assert!(t.columns.iter().find(|c| c.name == "note").unwrap().nullable);
    assert_eq!(t.primary_key, ["_id"]);
    assert_eq!(t.indexes.len(), 2);
    assert!(t.indexes.iter().any(|i| i.name == "total_-1" && i.columns == ["total DESC"]));
    assert_eq!(t.row_estimate, Some(2));

    let v = d.table_details(&TableRef::new(Some("sagtest_meta"), "big_orders")).await.unwrap();
    assert_eq!(v.kind, Some(ObjectKind::View));
    assert!(v.ddl.unwrap().starts_with("db.createView(\"big_orders\", \"orders\""));
    let def = d
        .definition(&ObjectRef {
            kind: Some(ObjectKind::View),
            schema: Some("sagtest_meta".into()),
            name: "big_orders".into(),
            table: None,
            detail: None,
        })
        .await
        .unwrap()
        .unwrap();
    assert!(def.contains("\"$match\""), "{def}");
    done(&d, "db.dropDatabase()").await;
}

#[tokio::test]
async fn tunneled_connection_string() {
    // A tunnel target: dial 127.0.0.1:<port> while the URL names another host.
    let Some(mut c) = config("sagtest_tunnel") else { return };
    let url = c.url.clone();
    let hostport = url.split("://").nth(1).unwrap().split(['/', '?']).next().unwrap().to_string();
    let (_, port) = hostport.rsplit_once(':').unwrap();
    c.url = url.replace(&hostport, &format!("db.invalid:{port}"));
    c.host = "db.invalid".into();
    let t = NetTarget { host: "127.0.0.1".into(), port: port.parse().unwrap(), tls_host: "db.invalid".into() };
    let d = sag_mongodb::connect(&c, &t).await.expect("connect through the tunnel target");
    assert_eq!(value(&d, "db.runCommand({ping: 1})").await, "ok");
}

#[tokio::test]
async fn cancel_a_slow_query() {
    let Some(d) = fresh("sagtest_cancel").await else { return };
    done(&d, "db.c.insertMany([{a: 1}, {a: 2}, {a: 3}])").await;
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), "");
    let cancel = run.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    let t0 = Instant::now();
    let r = d.execute("db.c.find({$where: 'sleep(3000) || true'})", &ctx).await;
    assert!(t0.elapsed() < Duration::from_secs(2), "took {:?}", t0.elapsed());
    assert_eq!(format!("{:#}", r.unwrap_err()), "Cancelled");
    assert_eq!(value(&d, "db.c.countDocuments({})").await, "3");
    done(&d, "db.dropDatabase()").await;
}

#[tokio::test]
async fn stream_many_documents() {
    let Some(d) = fresh("sagtest_bulk").await else { return };
    const N: usize = 500_000;
    let t0 = Instant::now();
    // Populate on the server: $documents + $range, written with $out.
    exec_with(
        &d,
        &format!(
            "db.aggregate([{{$documents: [{{}}]}}, {{$project: {{i: {{$range: [0, {N}]}}}}}}, {{$unwind: '$i'}},
              {{$project: {{_id: '$i', name: {{$concat: ['user ', {{$toString: '$i'}}]}}, score: {{$multiply: ['$i', 0.5]}},
                           active: {{$eq: [{{$mod: ['$i', 2]}}, 0]}}, at: '$$NOW', tags: ['a', 'b']}}}},
              {{$out: 'big'}}])"
        ),
        None,
        false,
    )
    .await
    .unwrap();
    let populated = t0.elapsed();
    assert_eq!(value(&d, "db.big.estimatedDocumentCount()").await, N.to_string());
    let t0 = Instant::now();
    let run = exec_with(&d, "db.big.find()", None, false).await.unwrap();
    let elapsed = t0.elapsed();
    let Outcome::Rows(rs) = run.outcomes().into_iter().find(|o| matches!(o, Outcome::Rows(_))).unwrap() else {
        unreachable!()
    };
    assert_eq!(rs.row_count(), N as u64);
    println!(
        "find: {} documents in {elapsed:?} ({:.0} rows/s; populated in {populated:?})",
        sag_core::format::group_digits(N as u64),
        N as f64 / elapsed.as_secs_f64()
    );
    let t0 = Instant::now();
    let run = Arc::new(Run::default());
    let ctx = ExecContext::new(run.clone(), "");
    let req = BrowseRequest {
        table: TableRef::new(Some("sagtest_bulk"), "big"),
        offset: 250_000,
        limit: Some(1000),
        order_by: vec![("_id".into(), SortDir::Asc)],
        ..Default::default()
    };
    d.browse(&req, &ctx).await.unwrap();
    let r = rows_of(&run).unwrap();
    assert_eq!(r.rows.len(), 1000);
    assert_eq!(r.rows[0][0], "250000");
    println!("browse page at offset 250k: {:?}", t0.elapsed());
    done(&d, "db.dropDatabase()").await;
}
