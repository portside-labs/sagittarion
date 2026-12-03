//! Definitions as scripts that can be edited and run again, and starting points for new routines,
//! triggers and views.

use crate::dialect::Dialect;
use crate::schema::{ObjectKind, TableRef};

/// `def`, the definition of the object `name` (qualified and quoted), as a script that replaces the object
/// when run: `CREATE` becomes `CREATE OR REPLACE` (`CREATE OR ALTER` in T-SQL) where the database allows it,
/// otherwise a `DROP … IF EXISTS` goes first. Only views, routines, triggers and events are changed; tables,
/// indexes and the rest come back as they are, since dropping them would lose data.
pub fn replaceable(dialect: Dialect, kind: ObjectKind, name: &str, def: &str) -> String {
    let def = def.trim();
    let what = match kind {
        ObjectKind::View => "VIEW",
        ObjectKind::Function => "FUNCTION",
        ObjectKind::Procedure => "PROCEDURE",
        ObjectKind::Trigger => "TRIGGER",
        ObjectKind::Other if dialect == Dialect::MySql => "EVENT",
        _ => return def.to_string(),
    };
    let out = match dialect {
        // SQL Server 2016 SP1 and later.
        Dialect::TSql => return create_or(def, "ALTER"),
        Dialect::Postgres | Dialect::DuckDb | Dialect::ClickHouse | Dialect::Snowflake
            if kind != ObjectKind::Trigger =>
        {
            create_or(def, "REPLACE")
        }
        Dialect::MySql if kind == ObjectKind::View => create_or(def, "REPLACE"),
        Dialect::MySql | Dialect::Sqlite => {
            if starts_with_words(def, &["DROP"]) {
                def.to_string()
            } else {
                format!("DROP {what} IF EXISTS {name};\n{def}")
            }
        }
        _ => def.to_string(),
    };
    terminated(out)
}

/// `def` with a `;` at the end.
fn terminated(mut s: String) -> String {
    let t = s.trim_end().len();
    s.truncate(t);
    if !s.ends_with(';') {
        s.push(';');
    }
    s
}

/// Byte offset of the first word of `sql`, past whitespace and comments.
fn first_word(sql: &str) -> usize {
    let b = sql.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
        } else if b[i] == b'-' && b.get(i + 1) == Some(&b'-') {
            i = sql[i..].find('\n').map_or(b.len(), |p| i + p);
        } else if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            i = sql[i + 2..].find("*/").map_or(b.len(), |p| i + 2 + p + 2);
        } else {
            break;
        }
    }
    i
}

/// The words at `at`, upper-cased, as many as `n`.
fn words_at(sql: &str, at: usize, n: usize) -> Vec<String> {
    sql[at..]
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .take(n)
        .map(str::to_ascii_uppercase)
        .collect()
}

fn starts_with_words(sql: &str, words: &[&str]) -> bool {
    let got = words_at(sql, first_word(sql), words.len());
    got.len() == words.len() && got.iter().zip(words).all(|(a, b)| a == b)
}

/// `CREATE …` as `CREATE OR <how> …`; unchanged when it already says `OR`, or doesn't start with `CREATE`.
fn create_or(def: &str, how: &str) -> String {
    let at = first_word(def);
    let words = words_at(def, at, 2);
    if words.first().map(String::as_str) != Some("CREATE") || words.get(1).map(String::as_str) == Some("OR") {
        return def.to_string();
    }
    let end = at + "CREATE".len();
    format!("{} OR {how}{}", &def[..end], &def[end..])
}

/// The kinds of object [`template`] has a starting point for in `dialect`, in menu order.
pub fn template_kinds(dialect: Dialect) -> &'static [ObjectKind] {
    use ObjectKind::*;
    match dialect {
        Dialect::Postgres | Dialect::MySql | Dialect::TSql => &[Function, Procedure, Trigger, View],
        Dialect::Snowflake => &[Function, Procedure, View],
        Dialect::Sqlite => &[Trigger, View],
        Dialect::DuckDb | Dialect::ClickHouse => &[Function, View],
        Dialect::Generic | Dialect::Mongo | Dialect::Redis => &[],
    }
}

/// A starting point for a new object of `kind` in `schema`: a script that creates it, written to be run
/// again as it is edited.
pub fn template(dialect: Dialect, kind: ObjectKind, schema: Option<&str>) -> Option<String> {
    if !template_kinds(dialect).contains(&kind) {
        return None;
    }
    // SQLite's main database needs no prefix.
    let schema = schema.filter(|s| !s.is_empty() && !(dialect == Dialect::Sqlite && *s == "main")).or(match dialect {
        Dialect::TSql => Some("dbo"),
        _ => None,
    });
    let name = |n: &str| dialect.qualified(&TableRef::new(schema, n));
    let table = name("table_name");
    use ObjectKind::*;
    let sql = match (dialect, kind) {
        (Dialect::Postgres, Function) => format!(
            "CREATE OR REPLACE FUNCTION {}(p_id integer)\nRETURNS integer\nLANGUAGE plpgsql\nAS $$\nBEGIN\n    \
             RETURN p_id;\nEND;\n$$;\n",
            name("new_function")
        ),
        (Dialect::Postgres, Procedure) => format!(
            "CREATE OR REPLACE PROCEDURE {}(p_id integer)\nLANGUAGE plpgsql\nAS $$\nBEGIN\n    \
             RAISE NOTICE 'Running for %', p_id;\nEND;\n$$;\n\n-- CALL {0}(1);\n",
            name("new_procedure")
        ),
        (Dialect::Postgres, Trigger) => format!(
            "-- The function the trigger runs.\nCREATE OR REPLACE FUNCTION {f}()\nRETURNS trigger\n\
             LANGUAGE plpgsql\nAS $$\nBEGIN\n    NEW.updated_at := now();\n    RETURN NEW;\nEND;\n$$;\n\n\
             -- The trigger (PostgreSQL 14 and later can replace it in place).\n\
             CREATE OR REPLACE TRIGGER new_trigger\n    BEFORE UPDATE ON {table}\n    FOR EACH ROW\n    \
             EXECUTE FUNCTION {f}();\n",
            f = name("new_trigger_fn")
        ),
        (Dialect::MySql, Function) => format!(
            "DROP FUNCTION IF EXISTS {n};\nCREATE FUNCTION {n}(p_id INT)\nRETURNS INT\nDETERMINISTIC\nBEGIN\n    \
             RETURN p_id;\nEND;\n",
            n = name("new_function")
        ),
        (Dialect::MySql, Procedure) => format!(
            "DROP PROCEDURE IF EXISTS {n};\nCREATE PROCEDURE {n}(IN p_id INT)\nBEGIN\n    \
             SELECT p_id;\nEND;\n\n-- CALL {n}(1);\n",
            n = name("new_procedure")
        ),
        (Dialect::MySql, Trigger) => format!(
            "DROP TRIGGER IF EXISTS {n};\nCREATE TRIGGER {n}\nBEFORE UPDATE ON {table}\nFOR EACH ROW\nBEGIN\n    \
             SET NEW.updated_at = NOW();\nEND;\n",
            n = name("new_trigger")
        ),
        (Dialect::TSql, Function) => format!(
            "CREATE OR ALTER FUNCTION {} (@id int)\nRETURNS int\nAS\nBEGIN\n    RETURN @id;\nEND\nGO\n",
            name("new_function")
        ),
        (Dialect::TSql, Procedure) => format!(
            "CREATE OR ALTER PROCEDURE {n}\n    @id int\nAS\nBEGIN\n    SET NOCOUNT ON;\n    \
             SELECT @id AS id;\nEND\nGO\n\n-- EXEC {n} @id = 1;\n",
            n = name("new_procedure")
        ),
        (Dialect::TSql, Trigger) => format!(
            "CREATE OR ALTER TRIGGER {}\nON {table}\nAFTER INSERT, UPDATE\nAS\nBEGIN\n    SET NOCOUNT ON;\n    \
             -- inserted and deleted hold the rows that changed.\nEND\nGO\n",
            name("new_trigger")
        ),
        (Dialect::TSql, View) => format!("CREATE OR ALTER VIEW {} AS\nSELECT 1 AS one;\nGO\n", name("new_view")),
        (Dialect::Snowflake, Function) => format!(
            "CREATE OR REPLACE FUNCTION {}(x NUMBER)\nRETURNS NUMBER\nAS\n$$\n    x + 1\n$$;\n",
            name("new_function")
        ),
        (Dialect::Snowflake, Procedure) => format!(
            "CREATE OR REPLACE PROCEDURE {n}(id NUMBER)\nRETURNS VARCHAR\nLANGUAGE SQL\nAS\n$$\nBEGIN\n    \
             RETURN 'Ran for ' || id;\nEND;\n$$;\n\n-- CALL {n}(1);\n",
            n = name("new_procedure")
        ),
        (Dialect::Sqlite, Trigger) => format!(
            "DROP TRIGGER IF EXISTS {n};\nCREATE TRIGGER {n}\nAFTER UPDATE ON {table}\nFOR EACH ROW\nBEGIN\n    \
             UPDATE {table} SET updated_at = CURRENT_TIMESTAMP WHERE rowid = NEW.rowid;\nEND;\n",
            n = name("new_trigger")
        ),
        (Dialect::Sqlite, View) => {
            format!("DROP VIEW IF EXISTS {n};\nCREATE VIEW {n} AS\nSELECT 1 AS one;\n", n = name("new_view"))
        }
        (Dialect::DuckDb, Function) => {
            format!("CREATE OR REPLACE MACRO {}(x) AS x + 1;\n\n-- SELECT new_function(41);\n", name("new_function"))
        }
        (Dialect::ClickHouse, Function) => {
            "CREATE OR REPLACE FUNCTION new_function AS (x) -> x + 1;\n\n-- SELECT new_function(41);\n".to_string()
        }
        (_, View) => format!("CREATE OR REPLACE VIEW {} AS\nSELECT 1 AS one;\n", name("new_view")),
        _ => return None,
    };
    Some(sql)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::split::split;

    #[test]
    fn definitions_become_replaceable() {
        let tsql = "-- Author: me\n/* notes */\ncreate procedure dbo.p as select 1";
        assert_eq!(
            replaceable(Dialect::TSql, ObjectKind::Procedure, "dbo.p", tsql),
            "-- Author: me\n/* notes */\ncreate OR ALTER procedure dbo.p as select 1"
        );
        let already = "CREATE OR ALTER VIEW v AS SELECT 1";
        assert_eq!(replaceable(Dialect::TSql, ObjectKind::View, "v", already), already);

        let view = "CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `v` AS select 1";
        assert_eq!(
            replaceable(Dialect::MySql, ObjectKind::View, "`v`", view),
            "CREATE OR REPLACE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `v` AS select 1;"
        );
        let proc = "CREATE DEFINER=`root`@`%` PROCEDURE `p`()\nBEGIN\n  SELECT 1;\nEND";
        let out = replaceable(Dialect::MySql, ObjectKind::Procedure, "`db`.`p`", proc);
        assert_eq!(out, format!("DROP PROCEDURE IF EXISTS `db`.`p`;\n{proc};"));
        assert_eq!(split(&out, Dialect::MySql).len(), 2, "the drop, then the whole procedure");

        let f = "CREATE OR REPLACE FUNCTION public.f()\n RETURNS integer\nAS $function$select 1$function$\n";
        assert_eq!(
            replaceable(Dialect::Postgres, ObjectKind::Function, "public.f", f),
            "CREATE OR REPLACE FUNCTION public.f()\n RETURNS integer\nAS $function$select 1$function$;"
        );
        assert_eq!(
            replaceable(Dialect::Postgres, ObjectKind::View, "v", "CREATE VIEW v AS\n SELECT 1;"),
            "CREATE OR REPLACE VIEW v AS\n SELECT 1;"
        );
        assert_eq!(
            replaceable(
                Dialect::Sqlite,
                ObjectKind::Trigger,
                "\"t\"",
                "CREATE TRIGGER t AFTER INSERT ON x BEGIN SELECT 1; END;"
            ),
            "DROP TRIGGER IF EXISTS \"t\";\nCREATE TRIGGER t AFTER INSERT ON x BEGIN SELECT 1; END;"
        );
        // Tables are never dropped.
        let table = "CREATE TABLE t (a int);";
        assert_eq!(replaceable(Dialect::MySql, ObjectKind::Table, "t", table), table);
    }

    #[test]
    fn templates_split_into_whole_statements() {
        for d in [
            Dialect::Postgres,
            Dialect::MySql,
            Dialect::TSql,
            Dialect::Snowflake,
            Dialect::Sqlite,
            Dialect::DuckDb,
            Dialect::ClickHouse,
        ] {
            for &k in template_kinds(d) {
                let sql = template(d, k, Some("app")).unwrap();
                let stmts: Vec<_> = split(&sql, d).iter().map(|s| s.text(&sql).to_string()).collect();
                let creates = stmts.iter().filter(|s| starts_with_words(s, &["CREATE"])).count();
                let expected = if d == Dialect::Postgres && k == ObjectKind::Trigger { 2 } else { 1 };
                assert_eq!(creates, expected, "{d:?} {k:?}: {stmts:#?}");
                for s in &stmts {
                    assert!(
                        starts_with_words(s, &["CREATE"]) || starts_with_words(s, &["DROP"]),
                        "{d:?} {k:?}: a statement cut out of a body: {s:?}"
                    );
                }
            }
        }
        assert!(template(Dialect::Sqlite, ObjectKind::Function, None).is_none());
        assert!(template(Dialect::TSql, ObjectKind::Procedure, None).unwrap().contains("dbo.new_procedure"));
    }
}
