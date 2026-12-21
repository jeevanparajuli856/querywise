//! Schema reads: which tables and views exist, and what is in them.
//!
//! These are core functions with no UI in them, so the TUI, the `-e` flag and
//! later the MCP tools all read the schema the same way. Every statement runs
//! through [`Database::run_catalog`], the same read-only transaction, statement
//! timeout and row cap as a user query. Table and schema names reach the
//! database only as bound parameters, never as SQL text, so a name containing
//! `"`, `'`, `;` or `--` is just a name. Nothing here counts rows: the row
//! figure is the planner's estimate (`pg_class.reltuples`,
//! `information_schema.tables.table_rows`) or absent.

use super::connection::{Database, QueryResult};
use super::schema::{ColumnInfo, SchemaInfo, TableInfo, TableKind};
use anyhow::{anyhow, Result};
use std::collections::HashMap;

/// One table or view in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableEntry {
    /// `None` on SQLite, which has no schemas worth naming.
    pub schema: Option<String>,
    pub name: String,
    pub kind: TableKind,
    /// Planner estimate; `None` if the database has none.
    pub estimated_rows: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct TableList {
    pub tables: Vec<TableEntry>,
    /// True if the row cap cut the list short.
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct TableDetail {
    pub schema: Option<String>,
    pub name: String,
    pub columns: Vec<ColumnInfo>,
}

const POSTGRES_LIST: &str = "\
SELECT t.table_schema::text, t.table_name::text, t.table_type::text, \
  CASE WHEN t.table_type = 'BASE TABLE' THEN ( \
    SELECT c.reltuples::bigint::text FROM pg_catalog.pg_class c \
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
    WHERE n.nspname = t.table_schema::text AND c.relname = t.table_name::text) END \
FROM information_schema.tables t \
WHERE t.table_schema::text = ANY (current_schemas(false)::text[]) \
  AND t.table_type IN ('BASE TABLE', 'VIEW') \
ORDER BY array_position(current_schemas(false)::text[], t.table_schema::text), \
  t.table_name::text";

const MYSQL_LIST: &str = "\
SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(table_type AS CHAR), \
  CAST(table_rows AS CHAR) \
FROM information_schema.tables \
WHERE table_schema = DATABASE() AND table_type IN ('BASE TABLE', 'VIEW') \
ORDER BY table_name";

const SQLITE_LIST: &str = "\
SELECT name, type FROM sqlite_master \
WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
ORDER BY name";

/// Lists tables and views. Postgres: those in the current `search_path`, so a
/// bare name from the list works in a query. MySQL: the connected database.
pub async fn list_tables(db: &Database) -> Result<TableList> {
    let (sql, kind) = match db.db_type.as_str() {
        "postgresql" => (POSTGRES_LIST, Kind::Postgres),
        "mysql" => (MYSQL_LIST, Kind::Mysql),
        "sqlite" => (SQLITE_LIST, Kind::Sqlite),
        _ => {
            return Ok(TableList {
                tables: vec![],
                truncated: false,
            })
        }
    };
    let QueryResult {
        rows, truncated, ..
    } = db.run_catalog(sql, &[]).await?;
    let tables = rows
        .into_iter()
        .map(|r| match kind {
            Kind::Sqlite => TableEntry {
                schema: None,
                name: r[0].clone(),
                kind: table_kind(&r[1]),
                estimated_rows: None,
            },
            _ => TableEntry {
                schema: Some(r[0].clone()),
                name: r[1].clone(),
                kind: table_kind(&r[2]),
                estimated_rows: estimate(&r[3]),
            },
        })
        .collect();
    Ok(TableList { tables, truncated })
}

/// Columns by (schema, table); SQLite has no schema, so `""`.
type ColumnMap = HashMap<(String, String), Vec<ColumnInfo>>;

/// Reads the schema: the table list, then every column in one more read.
/// Two guarded reads in all, however many tables there are.
pub async fn load_schema(db: &Database) -> Result<SchemaInfo> {
    let list = list_tables(db).await?;
    let cols = all_columns(db).await;
    Ok(assemble(db.db_type.clone(), list, cols))
}

/// Returns the column map and whether the row cap cut it short.
async fn all_columns(db: &Database) -> Result<(ColumnMap, bool)> {
    let sql = match db.db_type.as_str() {
        "postgresql" => POSTGRES_ALL_COLUMNS,
        "mysql" => MYSQL_ALL_COLUMNS,
        "sqlite" => SQLITE_ALL_COLUMNS,
        _ => return Ok((ColumnMap::new(), false)),
    };
    let sqlite = db.db_type == "sqlite";
    let res = db.run_catalog(sql, &[]).await?;
    let mut map = ColumnMap::new();
    for r in &res.rows {
        let (key, col) = if sqlite {
            (
                (String::new(), r[0].clone()),
                ColumnInfo {
                    name: r[1].clone(),
                    data_type: r[2].clone(),
                    is_nullable: r[3] == "0",
                    is_primary_key: r[4].parse::<i64>().unwrap_or(0) > 0,
                },
            )
        } else {
            (
                (r[0].clone(), r[1].clone()),
                ColumnInfo {
                    name: r[2].clone(),
                    data_type: r[3].clone(),
                    is_nullable: r[4] == "YES",
                    is_primary_key: r[5] == "YES",
                },
            )
        };
        map.entry(key).or_default().push(col);
    }
    Ok((map, res.truncated || res.bytes_truncated))
}

/// Joins the table list and the columns. A table with no columns read is
/// skipped when the read was complete (it was dropped, or hidden, between the
/// two reads). If the column read failed or was cut short, tables are kept with
/// whatever columns arrived (possibly none) and the problem is counted, so one
/// bad table never stops the schema from loading.
fn assemble(db_type: String, list: TableList, cols: Result<(ColumnMap, bool)>) -> SchemaInfo {
    let (mut map, cols_cut, failed) = match cols {
        Ok((m, cut)) => (m, cut, false),
        Err(_) => (ColumnMap::new(), false, true),
    };
    let mut warnings = 0;
    let mut tables = Vec::with_capacity(list.tables.len());
    for entry in list.tables {
        let key = (entry.schema.clone().unwrap_or_default(), entry.name.clone());
        let columns = map.remove(&key);
        if columns.is_none() {
            warnings += 1;
            if !failed && !cols_cut {
                continue;
            }
        }
        tables.push(TableInfo {
            name: entry.name,
            schema: entry.schema,
            kind: entry.kind,
            columns: columns.unwrap_or_default(),
            row_count: entry.estimated_rows,
        });
    }
    SchemaInfo {
        tables,
        db_type,
        truncated: list.truncated || cols_cut,
        warnings,
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Postgres,
    Mysql,
    Sqlite,
}

fn table_kind(s: &str) -> TableKind {
    if s.eq_ignore_ascii_case("view") {
        TableKind::View
    } else {
        TableKind::Table
    }
}

/// A planner estimate as text; `NULL`, unparsable and negative (Postgres uses
/// -1 for "never analyzed") all mean "no estimate".
fn estimate(s: &str) -> Option<i64> {
    s.parse::<i64>().ok().filter(|n| *n >= 0)
}

const POSTGRES_RESOLVE: &str = "\
SELECT table_schema::text FROM information_schema.tables \
WHERE table_name::text = $1 AND table_type IN ('BASE TABLE', 'VIEW') \
  AND table_schema::text = ANY (current_schemas(false)::text[]) \
ORDER BY array_position(current_schemas(false)::text[], table_schema::text) LIMIT 1";

const POSTGRES_EXISTS: &str = "\
SELECT 1 FROM information_schema.tables \
WHERE table_schema::text = $1 AND table_name::text = $2 \
  AND table_type IN ('BASE TABLE', 'VIEW')";

const POSTGRES_COLUMNS: &str = "\
SELECT c.column_name::text, c.data_type::text, c.is_nullable::text, \
  CASE WHEN pk.c IS NULL THEN 'NO' ELSE 'YES' END \
FROM information_schema.columns c \
LEFT JOIN (SELECT DISTINCT kcu.table_schema AS s, kcu.table_name AS t, kcu.column_name AS c \
  FROM information_schema.table_constraints tc \
  JOIN information_schema.key_column_usage kcu \
    ON kcu.constraint_name = tc.constraint_name \
   AND kcu.constraint_schema = tc.constraint_schema \
   AND kcu.table_schema = tc.table_schema \
   AND kcu.table_name = tc.table_name \
  WHERE tc.constraint_type = 'PRIMARY KEY' \
    AND tc.table_schema::text = $1 AND tc.table_name::text = $2) pk \
  ON pk.s = c.table_schema AND pk.t = c.table_name AND pk.c = c.column_name \
WHERE c.table_schema::text = $1 AND c.table_name::text = $2 \
ORDER BY c.ordinal_position";

/// Every column of every listed table in one read. Row layout:
/// schema, table, column, type, nullable (YES/NO), primary key (YES/NO).
const POSTGRES_ALL_COLUMNS: &str = "\
SELECT c.table_schema::text, c.table_name::text, c.column_name::text, c.data_type::text, \
  c.is_nullable::text, CASE WHEN pk.c IS NULL THEN 'NO' ELSE 'YES' END \
FROM information_schema.columns c \
LEFT JOIN (SELECT DISTINCT kcu.table_schema AS s, kcu.table_name AS t, kcu.column_name AS c \
  FROM information_schema.table_constraints tc \
  JOIN information_schema.key_column_usage kcu \
    ON kcu.constraint_name = tc.constraint_name \
   AND kcu.constraint_schema = tc.constraint_schema \
   AND kcu.table_schema = tc.table_schema \
   AND kcu.table_name = tc.table_name \
  WHERE tc.constraint_type = 'PRIMARY KEY' \
    AND tc.table_schema::text = ANY (current_schemas(false)::text[])) pk \
  ON pk.s = c.table_schema AND pk.t = c.table_name AND pk.c = c.column_name \
WHERE c.table_schema::text = ANY (current_schemas(false)::text[]) \
ORDER BY c.table_schema::text, c.table_name::text, c.ordinal_position";

const MYSQL_ALL_COLUMNS: &str = "\
SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(column_name AS CHAR), \
  CAST(data_type AS CHAR), CAST(is_nullable AS CHAR), \
  CASE WHEN column_key = 'PRI' THEN 'YES' ELSE 'NO' END \
FROM information_schema.columns \
WHERE table_schema = DATABASE() \
ORDER BY table_name, ordinal_position";

/// SQLite: table-valued `pragma_table_info` joined to the table list, so one
/// statement (and one snapshot) covers every table. Layout: table, column,
/// type, notnull, pk position.
const SQLITE_ALL_COLUMNS: &str = "\
SELECT m.name, p.name, p.type, p.\"notnull\", p.pk \
FROM sqlite_master m, pragma_table_info(m.name) p \
WHERE m.type IN ('table', 'view') AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
ORDER BY m.name, p.cid";

const MYSQL_EXISTS: &str = "\
SELECT 1 FROM information_schema.tables \
WHERE table_schema = ? AND table_name = ? \
  AND table_type IN ('BASE TABLE', 'VIEW')";

const MYSQL_COLUMNS: &str = "\
SELECT CAST(column_name AS CHAR), CAST(data_type AS CHAR), CAST(is_nullable AS CHAR), \
  CAST(column_key AS CHAR) \
FROM information_schema.columns \
WHERE table_schema = ? AND table_name = ? \
ORDER BY ordinal_position";

const SQLITE_EXISTS: &str = "\
SELECT 1 FROM sqlite_master WHERE type IN ('table', 'view') AND name = ?1 COLLATE NOCASE";

const SQLITE_COLUMNS: &str = "\
SELECT name, type, \"notnull\", pk FROM pragma_table_info(?1) ORDER BY cid";

/// Describes one table or view. `schema` of `None` means the current one
/// (Postgres: the first schema on the `search_path` that has the table;
/// MySQL: the connected database). An unknown table is an error and its name
/// never becomes SQL text.
pub async fn describe_table(
    db: &Database,
    schema: Option<&str>,
    table: &str,
) -> Result<TableDetail> {
    let no_such = || match schema {
        Some(s) => anyhow!("no such table: {s}.{table}"),
        None => anyhow!("no such table: {table}"),
    };
    let s = |v: &str| v.to_string();
    match db.db_type.as_str() {
        "postgresql" => {
            let schema = match schema {
                Some(s) => s.to_string(),
                None => {
                    let r = db.run_catalog(POSTGRES_RESOLVE, &[s(table)]).await?;
                    r.rows.first().ok_or_else(no_such)?[0].clone()
                }
            };
            let binds = [schema.clone(), s(table)];
            if db
                .run_catalog(POSTGRES_EXISTS, &binds)
                .await?
                .rows
                .is_empty()
            {
                return Err(no_such());
            }
            let cols = db.run_catalog(POSTGRES_COLUMNS, &binds).await?;
            Ok(detail(Some(schema), table, cols, |r| r[3] == "YES"))
        }
        "mysql" => {
            // An absent schema is the connected database.
            let schema = match schema {
                Some(s) => s.to_string(),
                None => db.run_catalog("SELECT DATABASE()", &[]).await?.rows[0][0].clone(),
            };
            let binds = [schema.clone(), s(table)];
            if db.run_catalog(MYSQL_EXISTS, &binds).await?.rows.is_empty() {
                return Err(no_such());
            }
            let cols = db.run_catalog(MYSQL_COLUMNS, &binds).await?;
            Ok(detail(Some(schema), table, cols, |r| r[3] == "PRI"))
        }
        "sqlite" => {
            if schema.is_some_and(|s| !s.eq_ignore_ascii_case("main")) {
                return Err(no_such());
            }
            let binds = [s(table)];
            if db.run_catalog(SQLITE_EXISTS, &binds).await?.rows.is_empty() {
                return Err(no_such());
            }
            let cols = db.run_catalog(SQLITE_COLUMNS, &binds).await?;
            let columns = cols
                .rows
                .iter()
                .map(|r| ColumnInfo {
                    name: r[0].clone(),
                    data_type: r[1].clone(),
                    is_nullable: r[2] == "0",
                    is_primary_key: r[3].parse::<i64>().unwrap_or(0) > 0,
                })
                .collect();
            Ok(TableDetail {
                schema: None,
                name: s(table),
                columns,
            })
        }
        _ => Err(no_such()),
    }
}

fn detail(
    schema: Option<String>,
    table: &str,
    cols: QueryResult,
    is_pk: impl Fn(&[String]) -> bool,
) -> TableDetail {
    let columns = cols
        .rows
        .iter()
        .map(|r| ColumnInfo {
            name: r[0].clone(),
            data_type: r[1].clone(),
            is_nullable: r[2] == "YES",
            is_primary_key: is_pk(r),
        })
        .collect();
    TableDetail {
        schema,
        name: table.to_string(),
        columns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::QueryError;
    use std::time::Duration;

    const SLOW: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 50000000) SELECT count(*) FROM c";

    async fn mem() -> Database {
        Database::connect("sqlite::memory:").await.unwrap()
    }

    #[tokio::test]
    async fn schema_reads_respect_the_timeout() {
        // A file database: a timed-out run closes its connection. (The single
        // in-memory connection cannot be closed and may still be busy.)
        let path =
            std::env::temp_dir().join(format!("querywise-catalog-{}.db", std::process::id()));
        let db = Database::connect(&format!("sqlite:{}?mode=rwc", path.display()))
            .await
            .unwrap();
        db.set_limits(1000, Duration::from_millis(50));
        let err = db.run_catalog(SLOW, &[]).await.unwrap_err();
        assert!(QueryError::is_timeout(&err), "{err:#}");
        // The database is still usable afterwards.
        db.set_limits(1000, Duration::from_secs(30));
        assert!(list_tables(&db).await.is_ok());
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn schema_reads_are_read_only_even_with_safe_mode_off() {
        let db = mem().await;
        db.set_read_only(false);
        assert!(db
            .run_catalog("CREATE TABLE sneaky (id INTEGER)", &[])
            .await
            .is_err());
        assert!(list_tables(&db).await.unwrap().tables.is_empty());
    }

    #[tokio::test]
    async fn hostile_table_names_are_data_not_sql() {
        let db = mem().await;
        db.execute_query("CREATE TABLE keep (id INTEGER PRIMARY KEY)")
            .await
            .unwrap();
        let names = [
            "we\"ird",
            "it's",
            "semi;colon",
            "dash--dash",
            "x'; DROP TABLE keep; --",
        ];
        for n in names {
            let q = n.replace('"', "\"\"");
            db.execute_query(&format!("CREATE TABLE \"{q}\" (a INTEGER, b TEXT)"))
                .await
                .unwrap();
        }
        let list = list_tables(&db).await.unwrap();
        for n in names {
            assert!(list.tables.iter().any(|t| t.name == n), "{n} not listed");
            let d = describe_table(&db, None, n).await.unwrap();
            assert_eq!(d.name, n);
            assert_eq!(d.columns.len(), 2, "{n}");
        }
        // A name that is not a table never reaches SQL as text.
        let err = describe_table(&db, None, "keep'; DROP TABLE keep; --")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no such table"), "{err}");
        assert!(db.introspect().await.unwrap().tables.len() == names.len() + 1);
        assert_eq!(
            db.execute_query("SELECT count(*) FROM keep")
                .await
                .unwrap()
                .rows[0][0],
            "0"
        );
    }

    #[tokio::test]
    async fn views_and_composite_primary_keys_are_listed() {
        let db = mem().await;
        for sql in [
            "CREATE TABLE line (order_id INTEGER, n INTEGER, note TEXT NOT NULL, PRIMARY KEY (order_id, n))",
            "CREATE VIEW notes AS SELECT note FROM line",
        ] {
            db.execute_query(sql).await.unwrap();
        }
        let list = list_tables(&db).await.unwrap();
        let kinds: Vec<_> = list
            .tables
            .iter()
            .map(|t| (t.name.as_str(), t.kind))
            .collect();
        assert_eq!(
            kinds,
            [("line", TableKind::Table), ("notes", TableKind::View)]
        );
        let d = describe_table(&db, None, "line").await.unwrap();
        let pk: Vec<_> = d
            .columns
            .iter()
            .filter(|c| c.is_primary_key)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(pk, ["order_id", "n"]);
        assert!(!d.columns[2].is_nullable);
        let v = describe_table(&db, None, "notes").await.unwrap();
        assert_eq!(v.columns[0].name, "note");
    }

    #[tokio::test]
    async fn no_count_star_is_issued() {
        // Every catalog statement is a constant in this module; none counts
        // rows, and none is built from a name.
        for sql in [
            POSTGRES_LIST,
            MYSQL_LIST,
            SQLITE_LIST,
            POSTGRES_RESOLVE,
            POSTGRES_EXISTS,
            POSTGRES_COLUMNS,
            POSTGRES_ALL_COLUMNS,
            MYSQL_ALL_COLUMNS,
            SQLITE_ALL_COLUMNS,
            MYSQL_EXISTS,
            MYSQL_COLUMNS,
            SQLITE_EXISTS,
            SQLITE_COLUMNS,
        ] {
            assert!(!sql.to_lowercase().contains("count("), "{sql}");
        }
        // A big table is not read to list it: a CHECK-free table whose rows
        // would take long to count still lists with no estimate.
        let db = mem().await;
        db.execute_query("CREATE TABLE big (id INTEGER PRIMARY KEY)")
            .await
            .unwrap();
        db.execute_query(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 200000) \
             INSERT INTO big SELECT x FROM c",
        )
        .await
        .unwrap();
        let schema = db.introspect().await.unwrap();
        assert_eq!(schema.tables[0].row_count, None);
    }

    fn entry(schema: Option<&str>, name: &str) -> TableEntry {
        TableEntry {
            schema: schema.map(Into::into),
            name: name.into(),
            kind: TableKind::Table,
            estimated_rows: None,
        }
    }

    fn col(name: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: "int".into(),
            is_nullable: true,
            is_primary_key: false,
        }
    }

    fn list(entries: Vec<TableEntry>) -> TableList {
        TableList {
            tables: entries,
            truncated: false,
        }
    }

    #[test]
    fn table_dropped_between_list_and_columns_is_skipped() {
        let mut m = ColumnMap::new();
        m.insert(("public".into(), "kept".into()), vec![col("id")]);
        let s = assemble(
            "postgresql".into(),
            list(vec![
                entry(Some("public"), "kept"),
                entry(Some("public"), "gone"),
            ]),
            Ok((m, false)),
        );
        assert_eq!(s.tables.len(), 1);
        assert_eq!(s.tables[0].name, "kept");
        assert_eq!(s.warnings, 1);
        assert!(!s.truncated);
    }

    #[test]
    fn failed_column_read_keeps_tables_without_columns() {
        let s = assemble(
            "postgresql".into(),
            list(vec![entry(Some("public"), "a"), entry(Some("public"), "b")]),
            Err(anyhow!("permission denied")),
        );
        assert_eq!(s.tables.len(), 2);
        assert!(s.tables.iter().all(|t| t.columns.is_empty()));
        assert_eq!(s.warnings, 2);
    }

    #[test]
    fn cut_short_column_read_marks_truncated_and_keeps_tables() {
        let s = assemble(
            "mysql".into(),
            list(vec![entry(Some("d"), "a")]),
            Ok((ColumnMap::new(), true)),
        );
        assert_eq!(s.tables.len(), 1);
        assert!(s.truncated);
    }

    #[tokio::test]
    async fn catalog_reads_are_not_cut_by_the_query_row_cap() {
        let db = mem().await;
        for i in 0..5 {
            db.execute_query(&format!("CREATE TABLE t{i} (a INTEGER, b TEXT)"))
                .await
                .unwrap();
        }
        db.set_limits(2, Duration::from_secs(30));
        let s = db.introspect().await.unwrap();
        assert_eq!(s.tables.len(), 5);
        assert!(s.tables.iter().all(|t| t.columns.len() == 2));
        assert!(!s.truncated);
        assert_eq!(s.warnings, 0);
    }

    #[tokio::test]
    async fn introspect_reads_columns_in_one_statement() {
        let db = mem().await;
        db.execute_query("CREATE TABLE a (id INTEGER PRIMARY KEY, n TEXT NOT NULL)")
            .await
            .unwrap();
        db.execute_query("CREATE VIEW v AS SELECT id FROM a")
            .await
            .unwrap();
        let s = db.introspect().await.unwrap();
        assert_eq!(s.tables[0].columns.len(), 2);
        assert!(s.tables[0].columns[0].is_primary_key);
        assert!(!s.tables[0].columns[1].is_nullable);
        assert_eq!(s.tables[1].columns[0].name, "id");
    }

    #[test]
    fn estimates_ignore_unknowns() {
        assert_eq!(estimate("42"), Some(42));
        assert_eq!(estimate("-1"), None);
        assert_eq!(estimate("NULL"), None);
        assert_eq!(estimate(""), None);
    }
}
