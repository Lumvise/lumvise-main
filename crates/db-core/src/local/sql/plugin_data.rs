use crate::local::sql::connections::SqlConnections;
use crate::local::sql::validation::require_non_empty;
use crate::{
    DbError, PluginDataMutation, PluginDataMutationResult, PluginDataRowRecord, PluginDataRowsPage,
    PluginDataTableRecord, Result,
};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

pub struct PluginDataRepository<'db> {
    conn: &'db SqlConnections,
}

impl<'db> PluginDataRepository<'db> {
    pub(crate) fn new(conn: &'db SqlConnections) -> Self {
        Self { conn }
    }

    /// Creates or updates one plugin-owned logical data table.
    ///
    /// # Example
    ///
    /// ```
    /// use lumvise_db_core::{LocalPersistence, RelationalOperation, RelationalPersistence, RelationalResult};
    /// use lumvise_resource_routing::InvocationControl;
    ///
    /// let persistence = LocalPersistence::in_memory().unwrap();
    /// let control = InvocationControl::sixty_seconds();
    /// let table = RelationalPersistence::execute(
    ///     &persistence,
    ///     RelationalOperation::EnsurePluginDataTable {
    ///         plugin_id: "builtin.assistant".into(),
    ///         table_name: "cache".into(),
    ///         schema: serde_json::json!({}),
    ///     },
    ///     &control,
    /// ).unwrap();
    /// assert!(matches!(table, RelationalResult::PluginDataTable(table) if table.plugin_id == "builtin.assistant" && table.table_name == "cache"));
    /// ```
    pub fn ensure_table(
        &self,
        plugin_id: &str,
        table_name: &str,
        schema: &Value,
    ) -> Result<PluginDataTableRecord> {
        validate_table_ref(plugin_id, table_name)?;
        // Callers ensure their tables before most operations; an unchanged table needs no write.
        if let Some(table) = table_by_name(&self.conn.read_conn(), plugin_id, table_name)?
            && table.schema == *schema
        {
            return Ok(table);
        }
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.write_conn();
        conn.execute(
            "INSERT INTO plugin_data_tables(plugin_id, table_name, schema_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(plugin_id, table_name) DO UPDATE SET
             schema_json = excluded.schema_json, updated_at = excluded.updated_at",
            params![plugin_id, table_name, serde_json::to_string(schema)?, now],
        )?;
        table_by_name(&conn, plugin_id, table_name)?
            .ok_or_else(|| DbError::invalid_value(table_name, "plugin data table row"))
    }

    /// Lists the invoking plugin's logical tables in deterministic name order.
    pub fn tables(&self, plugin_id: &str) -> Result<Vec<PluginDataTableRecord>> {
        require_non_empty(plugin_id, "non-empty plugin id")?;
        let conn = self.conn.read_conn();
        let mut statement = conn.prepare_cached(
            "SELECT plugin_id, table_name, schema_json, created_at, updated_at
             FROM plugin_data_tables WHERE plugin_id = ?1 ORDER BY table_name",
        )?;
        statement
            .query_map(params![plugin_id], table_from_row)?
            .map(|row| table_record_from_parts(row?))
            .collect()
    }

    /// Stores one row in a plugin-owned logical table.
    ///
    /// # Example
    ///
    /// ```
    /// use lumvise_db_core::{LocalPersistence, RelationalOperation, RelationalPersistence, RelationalResult};
    /// use lumvise_resource_routing::InvocationControl;
    ///
    /// let persistence = LocalPersistence::in_memory().unwrap();
    /// let control = InvocationControl::sixty_seconds();
    /// let table = RelationalPersistence::execute(
    ///     &persistence,
    ///     RelationalOperation::EnsurePluginDataTable {
    ///         plugin_id: "builtin.assistant".into(),
    ///         table_name: "cache".into(),
    ///         schema: serde_json::json!({}),
    ///     },
    ///     &control,
    /// ).unwrap();
    /// assert!(matches!(table, RelationalResult::PluginDataTable(table) if table.plugin_id == "builtin.assistant" && table.table_name == "cache"));
    /// let result = RelationalPersistence::execute(
    ///     &persistence,
    ///     RelationalOperation::PutPluginData {
    ///         plugin_id: "builtin.assistant".into(),
    ///         table_name: "cache".into(),
    ///         row_key: "latest".into(),
    ///         value: serde_json::json!({"ok": true}),
    ///     },
    ///     &control,
    /// ).unwrap();
    /// assert!(matches!(result, RelationalResult::PluginDataRow(Some(row)) if row.row_key == "latest" && row.value == serde_json::json!({"ok": true})));
    /// ```
    pub fn put_row(
        &self,
        plugin_id: &str,
        table_name: &str,
        row_key: &str,
        value: &Value,
    ) -> Result<PluginDataRowRecord> {
        validate_row_ref(plugin_id, table_name, row_key)?;
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.write_conn();
        conn.execute(
            "INSERT INTO plugin_data_rows(plugin_id, table_name, row_key, value_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(plugin_id, table_name, row_key) DO UPDATE SET
             value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![plugin_id, table_name, row_key, serde_json::to_string(value)?, now],
        )?;
        row_by_key(&conn, plugin_id, table_name, row_key)?
            .ok_or_else(|| DbError::invalid_value(row_key, "plugin data row"))
    }

    /// Reads one row from a plugin-owned logical table.
    ///
    /// # Example
    ///
    /// ```
    /// use lumvise_db_core::{LocalPersistence, RelationalOperation, RelationalPersistence, RelationalResult};
    /// use lumvise_resource_routing::InvocationControl;
    ///
    /// let persistence = LocalPersistence::in_memory().unwrap();
    /// let control = InvocationControl::sixty_seconds();
    /// let result = RelationalPersistence::execute(
    ///     &persistence,
    ///     RelationalOperation::GetPluginData {
    ///         plugin_id: "builtin.assistant".into(),
    ///         table_name: "cache".into(),
    ///         row_key: "missing".into(),
    ///     },
    ///     &control,
    /// ).unwrap();
    /// assert!(matches!(result, RelationalResult::PluginDataRow(None)));
    /// ```
    pub fn row(
        &self,
        plugin_id: &str,
        table_name: &str,
        row_key: &str,
    ) -> Result<Option<PluginDataRowRecord>> {
        validate_row_ref(plugin_id, table_name, row_key)?;
        let conn = self.conn.read_conn();
        row_by_key(&conn, plugin_id, table_name, row_key)
    }

    /// Lists rows for one plugin-owned logical table.
    ///
    /// # Example
    ///
    /// ```
    /// use lumvise_db_core::{LocalPersistence, RelationalOperation, RelationalPersistence, RelationalResult};
    /// use lumvise_resource_routing::InvocationControl;
    ///
    /// let persistence = LocalPersistence::in_memory().unwrap();
    /// let control = InvocationControl::sixty_seconds();
    /// let result = RelationalPersistence::execute(
    ///     &persistence,
    ///     RelationalOperation::ListPluginData {
    ///         plugin_id: "builtin.assistant".into(),
    ///         table_name: "cache".into(),
    ///     },
    ///     &control,
    /// ).unwrap();
    /// assert!(matches!(result, RelationalResult::PluginDataRows(rows) if rows.is_empty()));
    /// ```
    pub fn rows(&self, plugin_id: &str, table_name: &str) -> Result<Vec<PluginDataRowRecord>> {
        validate_table_ref(plugin_id, table_name)?;
        let conn = self.conn.read_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT plugin_id, table_name, row_key, value_json, created_at, updated_at
             FROM plugin_data_rows WHERE plugin_id = ?1 AND table_name = ?2 ORDER BY row_key",
        )?;
        let rows = stmt.query_map(params![plugin_id, table_name], row_from_row)?;
        rows.map(|row| row_record_from_parts(row?)).collect()
    }

    /// Lists a bounded row-key page with optional literal prefix filtering.
    ///
    /// `after_key` is exclusive. `next_after_key` is the cursor for the next
    /// request and is absent when the page exhausts the matching rows.
    ///
    /// # Example
    /// ```
    /// use lumvise_db_core::{LocalPersistence, RelationalOperation, RelationalPersistence, RelationalResult};
    /// use lumvise_resource_routing::InvocationControl;
    ///
    /// let persistence = LocalPersistence::in_memory().unwrap();
    /// let control = InvocationControl::sixty_seconds();
    /// let result = RelationalPersistence::execute(
    ///     &persistence,
    ///     RelationalOperation::PagePluginData {
    ///         plugin_id: "plugin.example".into(),
    ///         table_name: "records".into(),
    ///         key_prefix: Some("element:".into()),
    ///         after_key: None,
    ///         limit: 100,
    ///     },
    ///     &control,
    /// ).unwrap();
    /// assert!(matches!(result, RelationalResult::PluginDataPage(page) if page.rows.is_empty() && page.next_after_key.is_none()));
    /// ```
    pub fn rows_page(
        &self,
        plugin_id: &str,
        table_name: &str,
        key_prefix: Option<&str>,
        after_key: Option<&str>,
        limit: usize,
    ) -> Result<PluginDataRowsPage> {
        validate_table_ref(plugin_id, table_name)?;
        if !(1..=1_000).contains(&limit) {
            return Err(DbError::invalid_value(
                limit.to_string(),
                "plugin data page limit from 1 through 1000",
            ));
        }
        let prefix = key_prefix.unwrap_or_default();
        let after = after_key.unwrap_or_default();
        let prefix_end = prefix_end(prefix);
        let fetch_limit = i64::try_from(limit + 1)
            .map_err(|_| DbError::invalid_value(limit.to_string(), "SQLite page limit"))?;
        let conn = self.conn.read_conn();
        // SQLite TEXT length stops at NUL; opaque row keys require the same byte prefixes as Hub.
        let mut stmt = conn.prepare_cached(
            "SELECT plugin_id, table_name, row_key, value_json, created_at, updated_at
             FROM plugin_data_rows
             WHERE plugin_id = ?1 AND table_name = ?2
               AND row_key > ?3 AND row_key >= ?4 AND row_key < COALESCE(?6, x'')
               AND substr(CAST(row_key AS BLOB), 1, length(CAST(?4 AS BLOB))) = CAST(?4 AS BLOB)
             ORDER BY row_key LIMIT ?5",
        )?;
        let mapped = stmt.query_map(
            params![
                plugin_id,
                table_name,
                after,
                prefix,
                fetch_limit,
                prefix_end
            ],
            row_from_row,
        )?;
        let mut rows = mapped
            .map(|row| row_record_from_parts(row?))
            .collect::<Result<Vec<_>>>()?;
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        let next_after_key = has_more.then(|| rows[rows.len() - 1].row_key.clone());
        Ok(PluginDataRowsPage {
            rows,
            next_after_key,
        })
    }

    /// Retains only the newest lexicographic row keys in one logical table.
    pub fn trim_rows_by_key(
        &self,
        plugin_id: &str,
        table_name: &str,
        retained_rows: usize,
    ) -> Result<usize> {
        validate_table_ref(plugin_id, table_name)?;
        if !(1..=1_000_000).contains(&retained_rows) {
            return Err(DbError::invalid_value(
                retained_rows.to_string(),
                "retained plugin row count from 1 through 1000000",
            ));
        }
        let retained_rows = i64::try_from(retained_rows)
            .map_err(|_| DbError::invalid_value(retained_rows.to_string(), "SQLite row limit"))?;
        let conn = self.conn.write_conn();
        Ok(conn.execute(
            "DELETE FROM plugin_data_rows
             WHERE plugin_id = ?1 AND table_name = ?2 AND row_key NOT IN (
                 SELECT row_key FROM plugin_data_rows
                 WHERE plugin_id = ?1 AND table_name = ?2
                 ORDER BY row_key DESC LIMIT ?3
             )",
            params![plugin_id, table_name, retained_rows],
        )?)
    }

    /// Applies a bounded set of plugin-owned row changes in one transaction.
    ///
    /// Every referenced table must already exist under `plugin_id`. Validation
    /// or persistence failure rolls back the complete batch across all tables.
    ///
    /// # Example
    /// ```
    /// use lumvise_db_core::{LocalPersistence, RelationalOperation, RelationalPersistence, RelationalResult, PluginDataMutation};
    /// use lumvise_resource_routing::InvocationControl;
    ///
    /// let persistence = LocalPersistence::in_memory().unwrap();
    /// let control = InvocationControl::sixty_seconds();
    /// let table = RelationalPersistence::execute(
    ///     &persistence,
    ///     RelationalOperation::EnsurePluginDataTable {
    ///         plugin_id: "plugin.example".into(),
    ///         table_name: "records".into(),
    ///         schema: serde_json::json!({}),
    ///     },
    ///     &control,
    /// ).unwrap();
    /// assert!(matches!(table, RelationalResult::PluginDataTable(table) if table.plugin_id == "plugin.example" && table.table_name == "records"));
    /// let result = RelationalPersistence::execute(
    ///     &persistence,
    ///     RelationalOperation::ApplyMutations {
    ///         plugin_id: "plugin.example".into(),
    ///         mutations: vec![PluginDataMutation::Put {
    ///             table_name: "records".into(),
    ///             row_key: "a".into(),
    ///             value: serde_json::json!({"ok": true}),
    ///         }],
    ///     },
    ///     &control,
    /// ).unwrap();
    /// assert!(matches!(result, RelationalResult::PluginDataMutations(result) if result.rows_put == 1));
    /// ```
    pub fn apply_mutations(
        &self,
        plugin_id: &str,
        mutations: &[PluginDataMutation],
    ) -> Result<PluginDataMutationResult> {
        validate_mutation_batch(plugin_id, mutations)?;
        let now = Utc::now().to_rfc3339();
        let mut conn = self.conn.write_conn();
        let transaction = conn.transaction()?;
        require_mutation_tables(&transaction, plugin_id, mutations)?;
        require_mutation_values(&transaction, plugin_id, mutations)?;
        let result = execute_mutations(&transaction, plugin_id, mutations, &now)?;
        transaction.commit()?;
        Ok(result)
    }
}

fn validate_mutation_batch(plugin_id: &str, mutations: &[PluginDataMutation]) -> Result<()> {
    require_non_empty(plugin_id, "non-empty plugin id")?;
    if mutations.is_empty() {
        return Err(DbError::invalid_value(
            mutations.len().to_string(),
            "at least one plugin data mutation",
        ));
    }
    mutations.iter().try_for_each(validate_mutation)
}

fn validate_mutation(mutation: &PluginDataMutation) -> Result<()> {
    let (table_name, row_key) = match mutation {
        PluginDataMutation::Put {
            table_name,
            row_key,
            ..
        }
        | PluginDataMutation::Delete {
            table_name,
            row_key,
        }
        | PluginDataMutation::RequireValue {
            table_name,
            row_key,
            ..
        } => (table_name, row_key),
    };
    validate_row_ref("batch-owner", table_name, row_key)
}

fn require_mutation_tables(
    conn: &Connection,
    plugin_id: &str,
    mutations: &[PluginDataMutation],
) -> Result<()> {
    for mutation in mutations {
        let table_name = mutation_table(mutation);
        if table_by_name(conn, plugin_id, table_name)?.is_none() {
            return Err(DbError::invalid_value(
                table_name,
                format!("existing plugin data table owned by `{plugin_id}`"),
            ));
        }
    }
    Ok(())
}

fn mutation_table(mutation: &PluginDataMutation) -> &str {
    match mutation {
        PluginDataMutation::Put { table_name, .. }
        | PluginDataMutation::Delete { table_name, .. }
        | PluginDataMutation::RequireValue { table_name, .. } => table_name,
    }
}

fn require_mutation_values(
    conn: &Connection,
    plugin_id: &str,
    mutations: &[PluginDataMutation],
) -> Result<()> {
    for mutation in mutations {
        let PluginDataMutation::RequireValue {
            table_name,
            row_key,
            expected,
        } = mutation
        else {
            continue;
        };
        let actual = row_by_key(conn, plugin_id, table_name, row_key)?.map(|row| row.value);
        if actual.map_or(
            crate::PluginDataExpectedValue::Absent,
            crate::PluginDataExpectedValue::Present,
        ) != *expected
        {
            return Err(DbError::invalid_value(
                format!("{plugin_id}/{table_name}/{row_key}"),
                "the required pre-batch row value; re-read before retrying",
            ));
        }
    }
    Ok(())
}

fn execute_mutations(
    conn: &Connection,
    plugin_id: &str,
    mutations: &[PluginDataMutation],
    now: &str,
) -> Result<PluginDataMutationResult> {
    let mut result = PluginDataMutationResult {
        rows_put: 0,
        rows_deleted: 0,
    };
    for mutation in mutations {
        execute_mutation(conn, plugin_id, mutation, now, &mut result)?;
    }
    Ok(result)
}

fn execute_mutation(
    conn: &Connection,
    plugin_id: &str,
    mutation: &PluginDataMutation,
    now: &str,
    result: &mut PluginDataMutationResult,
) -> Result<()> {
    match mutation {
        PluginDataMutation::RequireValue { .. } => {}
        PluginDataMutation::Put {
            table_name,
            row_key,
            value,
        } => {
            conn.execute(
                "INSERT INTO plugin_data_rows(plugin_id, table_name, row_key, value_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT(plugin_id, table_name, row_key) DO UPDATE SET
                 value_json = excluded.value_json, updated_at = excluded.updated_at",
                params![plugin_id, table_name, row_key, serde_json::to_string(value)?, now],
            )?;
            result.rows_put += 1;
        }
        PluginDataMutation::Delete {
            table_name,
            row_key,
        } => {
            result.rows_deleted += conn.execute(
                "DELETE FROM plugin_data_rows WHERE plugin_id = ?1 AND table_name = ?2 AND row_key = ?3",
                params![plugin_id, table_name, row_key],
            )?;
        }
    }
    Ok(())
}

/// The first text that sorts after every key with this prefix. `None` means no upper bound:
/// the query then compares with an empty BLOB, which SQLite sorts after all text.
fn prefix_end(prefix: &str) -> Option<String> {
    let mut end = prefix.to_owned();
    while let Some(last) = end.pop() {
        // `char` ranges skip the surrogate gap, so the result stays valid UTF-8.
        if let Some(next) = (last..=char::MAX).nth(1) {
            end.push(next);
            return Some(end);
        }
    }
    None
}

fn table_by_name(
    conn: &Connection,
    plugin_id: &str,
    table_name: &str,
) -> Result<Option<PluginDataTableRecord>> {
    let mut statement = conn.prepare_cached(
        "SELECT plugin_id, table_name, schema_json, created_at, updated_at
         FROM plugin_data_tables WHERE plugin_id = ?1 AND table_name = ?2",
    )?;
    statement
        .query_row(params![plugin_id, table_name], table_from_row)
        .optional()?
        .map(table_record_from_parts)
        .transpose()
}

fn row_by_key(
    conn: &Connection,
    plugin_id: &str,
    table_name: &str,
    row_key: &str,
) -> Result<Option<PluginDataRowRecord>> {
    let mut statement = conn.prepare_cached(
        "SELECT plugin_id, table_name, row_key, value_json, created_at, updated_at
         FROM plugin_data_rows WHERE plugin_id = ?1 AND table_name = ?2 AND row_key = ?3",
    )?;
    statement
        .query_row(params![plugin_id, table_name, row_key], row_from_row)
        .optional()?
        .map(row_record_from_parts)
        .transpose()
}

fn validate_table_ref(plugin_id: &str, table_name: &str) -> Result<()> {
    require_non_empty(plugin_id, "non-empty plugin id")?;
    require_non_empty(table_name, "non-empty plugin data table name")
}

fn validate_row_ref(plugin_id: &str, table_name: &str, row_key: &str) -> Result<()> {
    validate_table_ref(plugin_id, table_name)?;
    require_non_empty(row_key, "non-empty plugin data row key")
}

fn table_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(String, String, String, String, String)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

fn table_record_from_parts(
    parts: (String, String, String, String, String),
) -> Result<PluginDataTableRecord> {
    Ok(PluginDataTableRecord {
        plugin_id: parts.0,
        table_name: parts.1,
        schema: serde_json::from_str(&parts.2)?,
        created_at: parts.3,
        updated_at: parts.4,
    })
}

type PluginDataRowParts = (String, String, String, String, String, String);

fn row_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PluginDataRowParts> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

fn row_record_from_parts(parts: PluginDataRowParts) -> Result<PluginDataRowRecord> {
    Ok(PluginDataRowRecord {
        plugin_id: parts.0,
        table_name: parts.1,
        row_key: parts.2,
        value: serde_json::from_str(&parts.3)?,
        created_at: parts.4,
        updated_at: parts.5,
    })
}

#[cfg(test)]
mod tests {
    use crate::PluginDataMutation;
    use crate::local::runtime::DbCore;
    use serde_json::json;

    #[test]
    fn rows_page_filters_literal_prefix_and_advances_exclusive_cursor() {
        let db = DbCore::in_memory().expect("database");
        let repository = db.plugin_data();
        repository
            .ensure_table("plugin.alpha", "records", &json!({}))
            .expect("table");
        for key in ["element:a", "element:b", "element:c", "relation:a"] {
            repository
                .put_row("plugin.alpha", "records", key, &json!({"key": key}))
                .expect("row");
        }

        let first = repository
            .rows_page("plugin.alpha", "records", Some("element:"), None, 2)
            .expect("first page");
        let second = repository
            .rows_page(
                "plugin.alpha",
                "records",
                Some("element:"),
                first.next_after_key.as_deref(),
                2,
            )
            .expect("second page");

        assert_eq!(
            first
                .rows
                .iter()
                .map(|row| row.row_key.as_str())
                .collect::<Vec<_>>(),
            vec!["element:a", "element:b"]
        );
        assert_eq!(first.next_after_key.as_deref(), Some("element:b"));
        assert_eq!(second.rows[0].row_key, "element:c");
        assert!(second.next_after_key.is_none());
    }

    #[test]
    fn rows_page_prefix_bounds_keep_the_last_key_and_exclude_neighbours() {
        let db = DbCore::in_memory().expect("database");
        let repository = db.plugin_data();
        repository
            .ensure_table("plugin.alpha", "records", &json!({}))
            .expect("table");
        // The highest character has no successor, so its bound must carry to the one before it.
        let prefix = "a\u{10FFFF}";
        let last = "a\u{10FFFF}\u{10FFFF}z";
        for key in ["a", prefix, last, "b"] {
            repository
                .put_row("plugin.alpha", "records", key, &json!({}))
                .expect("row");
        }
        for (prefix, expected) in [
            (Some(prefix), vec![prefix, last]),
            (Some("\u{10FFFF}"), vec![]),
            (None, vec!["a", prefix, last, "b"]),
        ] {
            let page = repository
                .rows_page("plugin.alpha", "records", prefix, None, 10)
                .expect("page");
            let keys = page
                .rows
                .iter()
                .map(|row| row.row_key.as_str())
                .collect::<Vec<_>>();
            assert_eq!(keys, expected, "{prefix:?}");
        }
    }

    #[test]
    fn ensure_table_writes_only_a_new_or_changed_schema() {
        let db = DbCore::in_memory().expect("database");
        let repository = db.plugin_data();
        let ensure = |schema| {
            repository
                .ensure_table("plugin.alpha", "records", &schema)
                .expect("table")
        };
        let created = ensure(json!({"version": 1}));
        assert_eq!(ensure(json!({"version": 1})), created);
        let changed = ensure(json!({"version": 2}));
        assert_eq!(changed.schema, json!({"version": 2}));
        assert_ne!(changed.updated_at, created.updated_at);
    }

    #[test]
    fn rows_page_rejects_unbounded_limit() {
        let db = DbCore::in_memory().expect("database");
        let error = db
            .plugin_data()
            .rows_page("plugin.alpha", "records", None, None, 0)
            .expect_err("zero limit rejected");

        assert!(error.to_string().contains("1 through 1000"));
    }

    #[test]
    fn apply_mutations_rolls_back_all_tables_when_one_table_is_missing() {
        let db = DbCore::in_memory().expect("database");
        let repository = db.plugin_data();
        repository
            .ensure_table("plugin.alpha", "elements", &json!({}))
            .expect("elements table");
        repository
            .put_row("plugin.alpha", "elements", "old", &json!({"version": 1}))
            .expect("old row");
        let mutations = vec![
            PluginDataMutation::Put {
                table_name: "elements".into(),
                row_key: "new".into(),
                value: json!({"version": 2}),
            },
            PluginDataMutation::Put {
                table_name: "missing".into(),
                row_key: "invalid".into(),
                value: json!({}),
            },
        ];

        repository
            .apply_mutations("plugin.alpha", &mutations)
            .expect_err("missing table must reject batch");

        assert!(
            repository
                .row("plugin.alpha", "elements", "new")
                .expect("read new")
                .is_none()
        );
    }

    #[test]
    fn apply_mutations_deletes_only_invoking_plugin_rows() {
        let db = DbCore::in_memory().expect("database");
        let repository = db.plugin_data();
        for plugin_id in ["plugin.alpha", "plugin.beta"] {
            repository
                .ensure_table(plugin_id, "records", &json!({}))
                .expect("table");
            repository
                .put_row(plugin_id, "records", "same", &json!({"owner": plugin_id}))
                .expect("row");
        }
        let result = repository
            .apply_mutations(
                "plugin.alpha",
                &[PluginDataMutation::Delete {
                    table_name: "records".into(),
                    row_key: "same".into(),
                }],
            )
            .expect("delete alpha");

        assert_eq!(result.rows_deleted, 1);
        assert!(
            repository
                .row("plugin.beta", "records", "same")
                .expect("beta row")
                .is_some()
        );
    }

    #[test]
    fn apply_mutations_accepts_a_valid_initial_checkpoint_above_the_former_row_quota() {
        let db = DbCore::in_memory().expect("database");
        let repository = db.plugin_data();
        repository
            .ensure_table("plugin.alpha", "records", &json!({}))
            .expect("table");
        let mutations = (0..250_001)
            .map(|index| PluginDataMutation::Delete {
                table_name: "records".into(),
                row_key: format!("row-{index}"),
            })
            .collect::<Vec<_>>();

        let result = repository
            .apply_mutations("plugin.alpha", &mutations)
            .expect("valid checkpoint row count is not a transport quota");
        assert_eq!(result.rows_put, 0);
        assert_eq!(result.rows_deleted, 0);
    }
}
