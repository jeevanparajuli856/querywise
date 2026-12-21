use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct SchemaInfo {
    pub tables: Vec<TableInfo>,
    pub db_type: String,
    /// True when the table list is incomplete: the catalog row cap cut the
    /// list, or cut the per-table fallback reads short.
    #[serde(default)]
    pub truncated: bool,
    /// How many tables could not be read in full: columns missing or partial,
    /// or the table skipped because its own read failed.
    #[serde(default)]
    pub warnings: usize,
    /// The first error message behind `warnings`, for the notice.
    #[serde(default)]
    pub first_error: Option<String>,
}

/// `s` as it can appear in SQL: bare when it is a plain lowercase identifier,
/// else double-quoted with embedded quotes doubled.
fn ident(s: &str) -> String {
    let mut chars = s.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if plain {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('"', "\"\""))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TableInfo {
    pub name: String,
    /// Schema the table lives in; `None` on SQLite.
    pub schema: Option<String>,
    pub kind: TableKind,
    pub columns: Vec<ColumnInfo>,
    /// The planner's estimate, never a `COUNT(*)`. `None` when the database
    /// has no estimate (SQLite, views, tables never analyzed).
    pub row_count: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TableKind {
    Table,
    View,
}

#[derive(Debug, Clone, Serialize)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub is_nullable: bool,
    pub is_primary_key: bool,
}

impl SchemaInfo {
    /// The name to show for `table`: bare when it is unambiguous, `schema.name`
    /// when its schema is not the first in the list (the list is in
    /// `search_path` order) or the same name exists in more than one schema.
    pub fn display_name(&self, table: &TableInfo) -> String {
        let Some(schema) = &table.schema else {
            return ident(&table.name);
        };
        let first = self.tables.first().and_then(|t| t.schema.as_ref());
        let dup = self.tables.iter().filter(|t| t.name == table.name).count() > 1;
        if dup || first != Some(schema) {
            format!("{}.{}", ident(schema), ident(&table.name))
        } else {
            ident(&table.name)
        }
    }

    /// A line for the schema panel when the list or its columns are incomplete.
    pub fn notice(&self) -> Option<String> {
        let mut parts = vec![];
        if self.truncated {
            parts.push("Table list incomplete (catalog row cap reached)".to_string());
        }
        if self.warnings > 0 {
            let mut m = format!(
                "{} table(s) have incomplete or missing columns",
                self.warnings
            );
            if let Some(e) = &self.first_error {
                m.push_str(&format!(" ({e})"));
            }
            parts.push(m);
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    pub fn to_ddl(&self) -> String {
        let mut ddl = String::new();
        if self.truncated {
            ddl.push_str(
                "-- NOTE: the table list is incomplete (the catalog row cap was reached)\n",
            );
        }
        if self.warnings > 0 {
            ddl.push_str(&format!(
                "-- NOTE: {} table(s) have incomplete or missing columns\n",
                self.warnings
            ));
        }
        if !ddl.is_empty() {
            ddl.push('\n');
        }
        for table in &self.tables {
            let name = self.display_name(table);
            let what = match table.kind {
                TableKind::Table => "Table",
                TableKind::View => "View (read only)",
            };
            match table.row_count {
                Some(n) => ddl.push_str(&format!("-- {what}: {name} (~{n} rows)\n")),
                None => ddl.push_str(&format!("-- {what}: {name}\n")),
            }
            ddl.push_str(&format!("CREATE TABLE {name} (\n"));
            let cols: Vec<String> = table
                .columns
                .iter()
                .map(|c| {
                    let mut parts = format!("  {} {}", c.name, c.data_type);
                    if c.is_primary_key {
                        parts.push_str(" PRIMARY KEY");
                    }
                    if !c.is_nullable {
                        parts.push_str(" NOT NULL");
                    }
                    parts
                })
                .collect();
            ddl.push_str(&cols.join(",\n"));
            ddl.push_str("\n);\n\n");
        }
        ddl
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(schema: Option<&str>, name: &str, kind: TableKind) -> TableInfo {
        TableInfo {
            name: name.into(),
            schema: schema.map(Into::into),
            kind,
            columns: vec![],
            row_count: None,
        }
    }

    fn info(tables: Vec<TableInfo>, truncated: bool) -> SchemaInfo {
        SchemaInfo {
            tables,
            db_type: "postgresql".into(),
            truncated,
            warnings: 0,
            first_error: None,
        }
    }

    #[test]
    fn same_name_in_two_schemas_is_qualified() {
        let s = info(
            vec![
                t(Some("public"), "users", TableKind::Table),
                t(Some("public"), "orders", TableKind::Table),
                t(Some("app"), "users", TableKind::Table),
                t(Some("app"), "logs", TableKind::Table),
            ],
            false,
        );
        let ddl = s.to_ddl();
        assert!(ddl.contains("CREATE TABLE public.users ("), "{ddl}");
        assert!(ddl.contains("CREATE TABLE app.users ("), "{ddl}");
        assert!(ddl.contains("CREATE TABLE app.logs ("), "{ddl}");
        assert!(ddl.contains("CREATE TABLE orders ("), "{ddl}");
        assert_eq!(s.display_name(&s.tables[1]), "orders");
        assert_eq!(s.display_name(&s.tables[2]), "app.users");
    }

    #[test]
    fn single_schema_and_sqlite_stay_bare() {
        let s = info(vec![t(Some("public"), "a", TableKind::Table)], false);
        assert_eq!(s.display_name(&s.tables[0]), "a");
        let s = info(vec![t(None, "a", TableKind::Table)], false);
        assert_eq!(s.display_name(&s.tables[0]), "a");
    }

    #[test]
    fn notice_reports_truncation_and_warnings() {
        let mut s = info(vec![], false);
        assert_eq!(s.notice(), None);
        s.warnings = 2;
        assert_eq!(
            s.notice().unwrap(),
            "2 table(s) have incomplete or missing columns"
        );
        s.truncated = true;
        let n = s.notice().unwrap();
        assert!(
            n.contains("Table list incomplete (catalog row cap reached)"),
            "{n}"
        );
        assert!(
            n.contains("2 table(s) have incomplete or missing columns"),
            "{n}"
        );
        s.first_error = Some("no such table: main.t".into());
        assert!(s.notice().unwrap().contains("no such table: main.t"));
    }

    #[test]
    fn ddl_marks_views_and_truncation() {
        let s = info(vec![t(None, "v", TableKind::View)], true);
        let ddl = s.to_ddl();
        assert!(ddl.contains("-- View (read only): v"), "{ddl}");
        assert!(ddl.contains("incomplete"), "{ddl}");
        assert!(!info(vec![], false).to_ddl().contains("incomplete"));
        let mut s = info(vec![t(None, "v", TableKind::View)], false);
        s.warnings = 3;
        assert!(
            s.to_ddl()
                .contains("-- NOTE: 3 table(s) have incomplete or missing columns"),
            "{}",
            s.to_ddl()
        );
    }

    #[test]
    fn odd_names_are_quoted() {
        let s = info(
            vec![
                t(Some("public"), "a", TableKind::Table),
                t(Some("Foo"), "bar", TableKind::Table),
                t(Some("Foo"), "we\"ird", TableKind::Table),
            ],
            false,
        );
        assert_eq!(s.display_name(&s.tables[1]), "\"Foo\".bar");
        assert_eq!(s.display_name(&s.tables[2]), "\"Foo\".\"we\"\"ird\"");
        let s = info(vec![t(None, "My Table", TableKind::Table)], false);
        assert_eq!(s.display_name(&s.tables[0]), "\"My Table\"");
    }
}
