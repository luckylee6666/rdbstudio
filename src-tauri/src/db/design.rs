use crate::db::data::quote_ident;
use crate::db::pool::DbPool;
use crate::error::{AppError, AppResult};
use crate::model::DriverKind;
use serde::Serialize;
use sqlx::Row;

#[derive(Debug, Clone, Serialize)]
pub struct ColumnDetail {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub comment: Option<String>,
    pub ordinal_position: i32,
    pub char_max_length: Option<i64>,
    pub numeric_precision: Option<i64>,
    pub numeric_scale: Option<i64>,
    pub is_primary_key: bool,
    pub is_auto_increment: bool,
    /// PostgreSQL identity column (`GENERATED ... AS IDENTITY`). Never true
    /// for `serial`, whose default is a `nextval(...)`.
    #[serde(default)]
    pub is_identity: bool,
    /// `ALWAYS` or `BY DEFAULT` for identity columns.
    #[serde(default)]
    pub identity_generation: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckConstraint {
    pub name: String,
    /// Exact text from `pg_get_constraintdef`, e.g. `CHECK ((qty > 0))`.
    pub definition: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub referenced_schema: Option<String>,
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
    pub on_update: Option<String>,
    pub on_delete: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub is_unique: bool,
    pub is_primary: bool,
    pub method: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableDescription {
    pub schema: Option<String>,
    pub name: String,
    pub comment: Option<String>,
    pub columns: Vec<ColumnDetail>,
    pub primary_key: Vec<String>,
    pub foreign_keys: Vec<ForeignKey>,
    pub indexes: Vec<IndexInfo>,
    pub row_estimate: Option<i64>,
    pub size_bytes: Option<i64>,
    #[serde(default)]
    pub check_constraints: Vec<CheckConstraint>,
}

pub async fn describe(
    pool: &DbPool,
    schema: Option<&str>,
    table: &str,
) -> AppResult<TableDescription> {
    match pool {
        DbPool::Sqlite(p) => describe_sqlite(p, table).await,
        DbPool::Postgres(p) => describe_postgres(p, schema, table).await,
        DbPool::Mysql(p) => describe_mysql_in(p, schema, table).await,
        DbPool::Redis(_) | DbPool::Iotdb(_) | DbPool::Mongo(_) => crate::db::relational_only("Describe table"),
    }
}

pub async fn ddl(
    pool: &DbPool,
    schema: Option<&str>,
    table: &str,
) -> AppResult<String> {
    match pool {
        DbPool::Redis(_) | DbPool::Iotdb(_) | DbPool::Mongo(_) => crate::db::relational_only("Show DDL"),
        DbPool::Sqlite(p) => {
            let sql: Option<String> = sqlx::query_scalar(
                "SELECT sql FROM sqlite_master WHERE name = ? AND type IN ('table','view')",
            )
            .bind(table)
            .fetch_optional(p)
            .await?;
            sql.map(|s| format!("{};", s))
                .ok_or_else(|| AppError::msg("object not found"))
        }
        DbPool::Mysql(p) => {
            let qualified = match schema {
                Some(s) if !s.is_empty() => format!(
                    "`{}`.`{}`",
                    s.replace('`', "``"),
                    table.replace('`', "``")
                ),
                _ => format!("`{}`", table.replace('`', "``")),
            };
            let stmt = format!("SHOW CREATE TABLE {}", qualified);
            let row = sqlx::query(&stmt).fetch_one(p).await?;
            let ddl = crate::db::meta::row_string(&row, 1)
                .ok_or_else(|| AppError::msg("could not read SHOW CREATE TABLE output"))?;
            Ok(format!("{};", ddl))
        }
        DbPool::Postgres(p) => synth_pg_ddl(p, schema, table).await,
    }
}

// ----- SQLite -----
async fn describe_sqlite(
    p: &sqlx::SqlitePool,
    table: &str,
) -> AppResult<TableDescription> {
    let quoted = quote_ident(DriverKind::Sqlite, table);
    let info = sqlx::query(&format!("PRAGMA table_info({})", quoted))
        .fetch_all(p)
        .await?;
    let table_definition: Option<String> = sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type='table' AND name=?").bind(table).fetch_optional(p).await?;
    let autoincrement = table_definition.as_deref().is_some_and(|ddl| crate::db::exec::scan_bare_words(ddl, |word| word == "AUTOINCREMENT"));
    let columns: Vec<ColumnDetail> = info
        .iter()
        .map(|r| {
            let name: String = r.try_get("name").unwrap_or_default();
            let ty: String = r.try_get("type").unwrap_or_default();
            let notnull: i64 = r.try_get("notnull").unwrap_or(0);
            let dflt: Option<String> = r.try_get("dflt_value").ok().flatten();
            let pk: i64 = r.try_get("pk").unwrap_or(0);
            let cid: i64 = r.try_get("cid").unwrap_or(0);
            let is_auto_increment = autoincrement && pk > 0 && ty.eq_ignore_ascii_case("INTEGER");
            ColumnDetail {
                name,
                data_type: ty,
                nullable: notnull == 0,
                default: dflt,
                comment: None,
                ordinal_position: cid as i32,
                char_max_length: None,
                numeric_precision: None,
                numeric_scale: None,
                is_primary_key: pk > 0,
                is_auto_increment,
                is_identity: false,
                identity_generation: None,
            }
        })
        .collect();
    let mut pk_ordered: Vec<(i64, String)> = info
        .iter()
        .filter_map(|r| {
            let pk: i64 = r.try_get("pk").unwrap_or(0);
            if pk > 0 {
                Some((pk, r.try_get::<String, _>("name").unwrap_or_default()))
            } else {
                None
            }
        })
        .collect();
    pk_ordered.sort_by_key(|(ord, _)| *ord);
    let pk: Vec<String> = pk_ordered.into_iter().map(|(_, name)| name).collect();

    // foreign keys
    let fk_rows = sqlx::query(&format!("PRAGMA foreign_key_list({})", quoted))
        .fetch_all(p)
        .await?;
    let mut fks: Vec<ForeignKey> = Vec::new();
    for r in &fk_rows {
        let id: i64 = r.try_get("id").unwrap_or(0);
        let col: String = r.try_get("from").unwrap_or_default();
        let ref_tbl: String = r.try_get("table").unwrap_or_default();
        let ref_col: String = r.try_get("to").unwrap_or_default();
        let on_upd: Option<String> = r.try_get("on_update").ok();
        let on_del: Option<String> = r.try_get("on_delete").ok();
        if let Some(existing) = fks.iter_mut().find(|f| f.name == format!("fk_{}", id)) {
            existing.columns.push(col);
            existing.referenced_columns.push(ref_col);
        } else {
            fks.push(ForeignKey {
                name: format!("fk_{}", id),
                columns: vec![col],
                referenced_schema: None,
                referenced_table: ref_tbl,
                referenced_columns: vec![ref_col],
                on_update: on_upd,
                on_delete: on_del,
            });
        }
    }

    // indexes
    let idx_list = sqlx::query(&format!("PRAGMA index_list({})", quoted))
        .fetch_all(p)
        .await?;
    let mut indexes: Vec<IndexInfo> = Vec::new();
    for r in &idx_list {
        let name: String = r.try_get("name").unwrap_or_default();
        let unique: i64 = r.try_get("unique").unwrap_or(0);
        let origin: String = r.try_get("origin").unwrap_or_default();
        let info = sqlx::query(&format!(
            "PRAGMA index_info({})",
            quote_ident(DriverKind::Sqlite, &name)
        ))
        .fetch_all(p)
        .await?;
        let cols: Vec<String> = info
            .iter()
            .filter_map(|ir| ir.try_get::<String, _>("name").ok())
            .collect();
        indexes.push(IndexInfo {
            name,
            columns: cols,
            is_unique: unique == 1,
            is_primary: origin == "pk",
            method: None,
        });
    }

    Ok(TableDescription {
        schema: None,
        name: table.into(),
        comment: None,
        columns,
        primary_key: pk,
        foreign_keys: fks,
        indexes,
        row_estimate: None,
        size_bytes: None,
        check_constraints: Vec::new(),
    })
}

// ----- Postgres -----
async fn describe_postgres(
    p: &sqlx::PgPool,
    schema: Option<&str>,
    table: &str,
) -> AppResult<TableDescription> {
    let schema = schema.unwrap_or("public").to_string();

    let col_rows = sqlx::query(
        "SELECT c.column_name, c.data_type, c.udt_name, c.udt_schema, c.is_nullable, \
                c.column_default, c.character_maximum_length, \
                c.numeric_precision, c.numeric_scale, c.ordinal_position, \
                c.is_identity, c.identity_generation, \
                pgd.description AS comment, \
                EXISTS ( \
                    SELECT 1 FROM information_schema.table_constraints tc \
                    JOIN information_schema.key_column_usage kcu \
                      ON tc.constraint_name = kcu.constraint_name \
                     AND tc.table_schema = kcu.table_schema \
                    WHERE tc.table_schema = c.table_schema \
                      AND tc.table_name = c.table_name \
                      AND tc.constraint_type = 'PRIMARY KEY' \
                      AND kcu.column_name = c.column_name \
                ) AS is_pk \
         FROM information_schema.columns c \
         LEFT JOIN pg_catalog.pg_statio_all_tables st \
           ON st.schemaname = c.table_schema AND st.relname = c.table_name \
         LEFT JOIN pg_catalog.pg_description pgd \
           ON pgd.objoid = st.relid AND pgd.objsubid = c.ordinal_position \
         WHERE c.table_schema = $1 AND c.table_name = $2 \
         ORDER BY c.ordinal_position",
    )
    .bind(&schema)
    .bind(table)
    .fetch_all(p)
    .await?;

    let columns: Vec<ColumnDetail> = col_rows
        .iter()
        .map(|r| {
            let default: Option<String> = r.try_get("column_default").ok().flatten();
            let udt: String = r.try_get("udt_name").unwrap_or_default();
            let udt_schema: String = r.try_get("udt_schema").unwrap_or_default();
            let data_type: String = r.try_get("data_type").unwrap_or_default();
            let is_identity = r
                .try_get::<String, _>("is_identity")
                .map(|s| s == "YES")
                .unwrap_or(false);
            let identity_generation: Option<String> =
                r.try_get("identity_generation").ok().flatten();
            let type_label = if data_type.eq_ignore_ascii_case("ARRAY") {
                // information_schema reports arrays as udt_name `_text`; the
                // creatable spelling is `text[]`.
                format!(
                    "{}[]",
                    pg_qualified_udt(udt.strip_prefix('_').unwrap_or(&udt), &udt_schema)
                )
            } else if data_type.eq_ignore_ascii_case("USER-DEFINED") {
                pg_qualified_udt(&udt, &udt_schema)
            } else {
                data_type
            };
            ColumnDetail {
                name: r.try_get("column_name").unwrap_or_default(),
                data_type: type_label,
                nullable: r
                    .try_get::<String, _>("is_nullable")
                    .map(|s| s == "YES")
                    .unwrap_or(true),
                default: default.clone(),
                comment: r.try_get::<Option<String>, _>("comment").ok().flatten(),
                ordinal_position: r.try_get::<i32, _>("ordinal_position").unwrap_or(0),
                char_max_length: r
                    .try_get::<Option<i32>, _>("character_maximum_length")
                    .ok()
                    .flatten()
                    .map(|v| v as i64),
                numeric_precision: r
                    .try_get::<Option<i32>, _>("numeric_precision")
                    .ok()
                    .flatten()
                    .map(|v| v as i64),
                numeric_scale: r
                    .try_get::<Option<i32>, _>("numeric_scale")
                    .ok()
                    .flatten()
                    .map(|v| v as i64),
                is_primary_key: r.try_get::<bool, _>("is_pk").unwrap_or(false),
                is_auto_increment: is_identity
                    || default
                        .as_deref()
                        .map(|d| d.starts_with("nextval("))
                        .unwrap_or(false),
                is_identity,
                identity_generation,
            }
        })
        .collect();

    let pk_row: Option<Vec<String>> = sqlx::query_scalar(
        "SELECT array_agg(a.attname::text ORDER BY k.ordinality) \
         FROM pg_constraint con \
         JOIN pg_class c ON c.oid = con.conrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN LATERAL unnest(con.conkey) WITH ORDINALITY AS k(attnum, ordinality) ON true \
         JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum \
         WHERE n.nspname = $1 AND c.relname = $2 AND con.contype = 'p' \
         GROUP BY con.oid",
    )
    .bind(&schema)
    .bind(table)
    .fetch_optional(p)
    .await?;
    let pk: Vec<String> = pk_row.filter(|cols| !cols.is_empty()).unwrap_or_else(|| {
        columns
            .iter()
            .filter(|c| c.is_primary_key)
            .map(|c| c.name.clone())
            .collect()
    });

    // Foreign keys
    let fk_rows = sqlx::query(
        "SELECT con.conname::text AS constraint_name, \
                array_agg(a.attname::text ORDER BY pairs.ordinality) AS cols, \
                rn.nspname::text AS ref_schema, rc.relname::text AS ref_table, \
                array_agg(ra.attname::text ORDER BY pairs.ordinality) AS ref_cols, \
                CASE con.confupdtype WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' END AS update_rule, \
                CASE con.confdeltype WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' END AS delete_rule \
         FROM pg_constraint con \
         JOIN pg_class c ON c.oid = con.conrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_class rc ON rc.oid = con.confrelid \
         JOIN pg_namespace rn ON rn.oid = rc.relnamespace \
         JOIN LATERAL unnest(con.conkey, con.confkey) WITH ORDINALITY AS pairs(local_num, ref_num, ordinality) ON true \
         JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = pairs.local_num \
         JOIN pg_attribute ra ON ra.attrelid = con.confrelid AND ra.attnum = pairs.ref_num \
         WHERE n.nspname = $1 AND c.relname = $2 AND con.contype = 'f' \
         GROUP BY con.oid, con.conname, rn.nspname, rc.relname, con.confupdtype, con.confdeltype",
    )
    .bind(&schema)
    .bind(table)
    .fetch_all(p)
    .await?;
    let fks: Vec<ForeignKey> = fk_rows
        .iter()
        .map(|r| ForeignKey {
            name: r.try_get("constraint_name").unwrap_or_default(),
            columns: r
                .try_get::<Vec<String>, _>("cols")
                .unwrap_or_default(),
            referenced_schema: r.try_get("ref_schema").ok(),
            referenced_table: r.try_get("ref_table").unwrap_or_default(),
            referenced_columns: r
                .try_get::<Vec<String>, _>("ref_cols")
                .unwrap_or_default(),
            on_update: r.try_get("update_rule").ok(),
            on_delete: r.try_get("delete_rule").ok(),
        })
        .collect();

    // Check constraints. contype='c' only holds real CHECK constraints, so the
    // synthetic NOT NULL entries (PG 18+) never show up here; pg_get_constraintdef
    // gives the exact expression text, including `NOT VALID` when applicable.
    let check_rows = sqlx::query(
        "SELECT con.conname AS name, pg_get_constraintdef(con.oid) AS definition \
         FROM pg_constraint con \
         JOIN pg_class c ON c.oid = con.conrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relname = $2 AND con.contype = 'c' \
         ORDER BY con.conname",
    )
    .bind(&schema)
    .bind(table)
    .fetch_all(p)
    .await?;
    let check_constraints: Vec<CheckConstraint> = check_rows
        .iter()
        .map(|r| CheckConstraint {
            name: r.try_get("name").unwrap_or_default(),
            definition: r.try_get("definition").unwrap_or_default(),
        })
        .collect();

    // Indexes
    let idx_rows = sqlx::query(
        "SELECT i.relname AS name, ix.indisunique AS is_unique, ix.indisprimary AS is_primary, \
                am.amname AS method, \
                array_agg(a.attname::text ORDER BY array_position(ix.indkey::int[], a.attnum)) AS cols \
         FROM pg_class t \
         JOIN pg_index ix ON t.oid = ix.indrelid \
         JOIN pg_class i ON i.oid = ix.indexrelid \
         JOIN pg_am am ON am.oid = i.relam \
         JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = ANY(ix.indkey) \
         JOIN pg_namespace n ON n.oid = t.relnamespace \
         WHERE n.nspname = $1 AND t.relname = $2 \
         GROUP BY i.relname, ix.indisunique, ix.indisprimary, am.amname \
         ORDER BY ix.indisprimary DESC, i.relname",
    )
    .bind(&schema)
    .bind(table)
    .fetch_all(p)
    .await?;
    let indexes: Vec<IndexInfo> = idx_rows
        .iter()
        .map(|r| IndexInfo {
            name: r.try_get("name").unwrap_or_default(),
            columns: r.try_get::<Vec<String>, _>("cols").unwrap_or_default(),
            is_unique: r.try_get::<bool, _>("is_unique").unwrap_or(false),
            is_primary: r.try_get::<bool, _>("is_primary").unwrap_or(false),
            method: r.try_get("method").ok(),
        })
        .collect();

    // Stats
    let stats = sqlx::query(
        "SELECT reltuples::bigint AS estimate, pg_total_relation_size(c.oid)::bigint AS size \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relname = $2",
    )
    .bind(&schema)
    .bind(table)
    .fetch_optional(p)
    .await?;
    let (row_estimate, size_bytes) = stats
        .map(|r| {
            (
                r.try_get::<i64, _>("estimate").ok(),
                r.try_get::<i64, _>("size").ok(),
            )
        })
        .unwrap_or((None, None));

    // Table comment
    let comment: Option<String> = sqlx::query_scalar(
        "SELECT obj_description(c.oid) FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relname = $2",
    )
    .bind(&schema)
    .bind(table)
    .fetch_optional(p)
    .await?
    .flatten();

    Ok(TableDescription {
        schema: Some(schema),
        name: table.into(),
        comment,
        columns,
        primary_key: pk,
        foreign_keys: fks,
        indexes,
        row_estimate,
        size_bytes,
        check_constraints,
    })
}

async fn synth_pg_ddl(
    p: &sqlx::PgPool,
    schema: Option<&str>,
    table: &str,
) -> AppResult<String> {
    let schema_name = schema.filter(|s| !s.is_empty()).unwrap_or("public");
    let regclass = format!(
        "{}.{}",
        quote_ident(DriverKind::Postgres, schema_name),
        quote_ident(DriverKind::Postgres, table)
    );
    let relkind: Option<String> = sqlx::query_scalar(
        "SELECT c.relkind::text FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relname = $2",
    )
    .bind(schema_name)
    .bind(table)
    .fetch_optional(p)
    .await?;
    match relkind.as_deref() {
        Some("v") | Some("m") => {
            let def: String = sqlx::query_scalar("SELECT pg_get_viewdef($1::regclass, true)")
                .bind(&regclass)
                .fetch_one(p)
                .await?;
            let head = if relkind.as_deref() == Some("m") {
                "CREATE MATERIALIZED VIEW"
            } else {
                "CREATE VIEW"
            };
            let qualified = format!(
                "{}.{}",
                quote_ident(DriverKind::Postgres, schema_name),
                quote_ident(DriverKind::Postgres, table)
            );
            return Ok(format!(
                "{} {} AS\n{};",
                head,
                qualified,
                def.trim_end().trim_end_matches(';')
            ));
        }
        _ => {}
    }

    let desc = describe_postgres(p, schema, table).await?;
    let qualified = match &desc.schema {
        Some(s) => format!(
            "{}.{}",
            quote_ident(DriverKind::Postgres, s),
            quote_ident(DriverKind::Postgres, &desc.name)
        ),
        None => quote_ident(DriverKind::Postgres, &desc.name),
    };
    // A `serial` column's default references a sequence that has to exist
    // before the CREATE TABLE, otherwise a restored dump fails with
    // `relation "…_seq" does not exist`.
    let mut out = String::new();
    for c in &desc.columns {
        if c.is_identity {
            // Identity columns carry an implicit sequence that CREATE TABLE
            // creates itself; the nextval prelude must not touch them.
            continue;
        }
        if let Some(seq) = c.default.as_deref().and_then(pg_sequence_ref) {
            out.push_str(&format!("CREATE SEQUENCE IF NOT EXISTS {};\n", seq));
        }
    }
    out.push_str(&format!("CREATE TABLE {} (\n", qualified));
    let col_lines: Vec<String> = desc
        .columns
        .iter()
        .map(|c| {
            let mut parts = format!(
                "  {} {}",
                quote_ident(DriverKind::Postgres, &c.name),
                fmt_pg_type(c)
            );
            if !c.nullable {
                parts.push_str(" NOT NULL");
            }
            if c.is_identity {
                let generation = match c.identity_generation.as_deref() {
                    Some(g) if g.eq_ignore_ascii_case("BY DEFAULT") => "BY DEFAULT",
                    _ => "ALWAYS",
                };
                parts.push_str(&format!(" GENERATED {} AS IDENTITY", generation));
            } else if let Some(d) = &c.default {
                parts.push_str(&format!(" DEFAULT {}", d));
            }
            parts
        })
        .collect();
    out.push_str(&col_lines.join(",\n"));
    if !desc.primary_key.is_empty() {
        let pk = desc
            .primary_key
            .iter()
            .map(|c| quote_ident(DriverKind::Postgres, c))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(",\n  PRIMARY KEY ({})", pk));
    }
    for fk in &desc.foreign_keys {
        let cols = fk
            .columns
            .iter()
            .map(|c| quote_ident(DriverKind::Postgres, c))
            .collect::<Vec<_>>()
            .join(", ");
        let rcols = fk
            .referenced_columns
            .iter()
            .map(|c| quote_ident(DriverKind::Postgres, c))
            .collect::<Vec<_>>()
            .join(", ");
        let rtbl = match &fk.referenced_schema {
            Some(s) => format!(
                "{}.{}",
                quote_ident(DriverKind::Postgres, s),
                quote_ident(DriverKind::Postgres, &fk.referenced_table)
            ),
            None => quote_ident(DriverKind::Postgres, &fk.referenced_table),
        };
        out.push_str(&format!(
            ",\n  CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
            quote_ident(DriverKind::Postgres, &fk.name),
            cols,
            rtbl,
            rcols
        ));
        if let Some(u) = &fk.on_update {
            out.push_str(&format!(" ON UPDATE {}", u));
        }
        if let Some(d) = &fk.on_delete {
            out.push_str(&format!(" ON DELETE {}", d));
        }
    }
    for check in &desc.check_constraints {
        out.push_str(&format!(
            ",\n  CONSTRAINT {} {}",
            quote_ident(DriverKind::Postgres, &check.name),
            check.definition
        ));
    }
    out.push_str("\n);");

    // Indexes (excluding primary key)
    for ix in desc.indexes.iter().filter(|i| !i.is_primary) {
        let cols = ix
            .columns
            .iter()
            .map(|c| quote_ident(DriverKind::Postgres, c))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "\nCREATE {}INDEX {} ON {} USING {} ({});",
            if ix.is_unique { "UNIQUE " } else { "" },
            quote_ident(DriverKind::Postgres, &ix.name),
            qualified,
            ix.method.as_deref().unwrap_or("btree"),
            cols
        ));
    }

    // Object comments trail the CREATE statements; they can only be attached
    // once the relation and columns exist.
    if let Some(comment) = &desc.comment {
        out.push_str(&format!(
            "\nCOMMENT ON TABLE {} IS {};",
            qualified,
            pg_string_literal(comment)
        ));
    }
    for c in &desc.columns {
        if let Some(comment) = &c.comment {
            out.push_str(&format!(
                "\nCOMMENT ON COLUMN {}.{} IS {};",
                qualified,
                quote_ident(DriverKind::Postgres, &c.name),
                pg_string_literal(comment)
            ));
        }
    }
    Ok(out)
}

/// A PostgreSQL string literal with embedded quotes doubled.
fn pg_string_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Schema-qualify a user-defined type unless it lives in `pg_catalog`: an
/// unqualified name only resolves when its schema is on the restoring
/// session's `search_path`, which a dump cannot rely on.
fn pg_qualified_udt(name: &str, schema: &str) -> String {
    if schema.is_empty() || schema == "pg_catalog" {
        return name.to_string();
    }
    format!(
        "{}.{}",
        quote_ident(DriverKind::Postgres, schema),
        quote_ident(DriverKind::Postgres, name)
    )
}

/// Extract the quoted sequence name from a `nextval('…'::regclass)` default.
fn pg_sequence_ref(default: &str) -> Option<String> {
    let rest = default.strip_prefix("nextval('")?;
    let end = rest.find('\'')?;
    let name = &rest[..end];
    let quoted = name
        .split('.')
        .map(|part| quote_ident(DriverKind::Postgres, part.trim_matches('"')))
        .collect::<Vec<_>>()
        .join(".");
    Some(quoted)
}

fn fmt_pg_type(c: &ColumnDetail) -> String {
    if c.data_type.starts_with('"') {
        // Already schema-qualified by `pg_qualified_udt`; lowercasing here
        // would corrupt mixed-case type/schema names.
        return c.data_type.clone();
    }
    let t = c.data_type.to_lowercase();
    if let Some(len) = c.char_max_length {
        if t == "character varying" || t == "varchar" || t == "character" || t == "char" {
            return format!(
                "{}({})",
                if t.starts_with("character var") {
                    "varchar"
                } else {
                    &t
                },
                len
            );
        }
    }
    if (t == "numeric" || t == "decimal") && c.numeric_precision.is_some() {
        return match (c.numeric_precision, c.numeric_scale) {
            (Some(p), Some(s)) => format!("numeric({},{})", p, s),
            (Some(p), None) => format!("numeric({})", p),
            _ => "numeric".into(),
        };
    }
    t
}

// ----- MySQL -----
async fn describe_mysql_in(
    p: &sqlx::MySqlPool,
    schema: Option<&str>,
    table: &str,
) -> AppResult<TableDescription> {
    // Columns via SHOW FULL COLUMNS — ACL-reliable and independent of current database.
    let show_cols = match schema {
        Some(s) => format!(
            "SHOW FULL COLUMNS FROM `{}` FROM `{}`",
            table.replace('`', "``"),
            s.replace('`', "``")
        ),
        None => format!("SHOW FULL COLUMNS FROM `{}`", table.replace('`', "``")),
    };
    let col_rows = sqlx::query(&show_cols).fetch_all(p).await?;

    let columns: Vec<ColumnDetail> = col_rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            // SHOW FULL COLUMNS positions: 0=Field 1=Type 3=Null 4=Key 5=Default 6=Extra 8=Comment.
            // Read via the varbinary-safe helper so servers that expose these as
            // `varbinary` don't yield blank column names / types.
            use crate::db::meta::mysql_show_str;
            let type_str = mysql_show_str(r, "Type", 1).unwrap_or_default();
            let key = mysql_show_str(r, "Key", 4).unwrap_or_default();
            let extra = mysql_show_str(r, "Extra", 6).unwrap_or_default();
            let (char_max, num_prec, num_scale) = parse_mysql_type(&type_str);
            ColumnDetail {
                name: mysql_show_str(r, "Field", 0).unwrap_or_default(),
                data_type: type_str,
                nullable: mysql_show_str(r, "Null", 3)
                    .map(|s| s.eq_ignore_ascii_case("YES"))
                    .unwrap_or(true),
                default: mysql_show_str(r, "Default", 5),
                comment: mysql_show_str(r, "Comment", 8).filter(|s| !s.is_empty()),
                ordinal_position: (i + 1) as i32,
                char_max_length: char_max,
                numeric_precision: num_prec,
                numeric_scale: num_scale,
                is_primary_key: key == "PRI",
                is_auto_increment: extra.to_lowercase().contains("auto_increment"),
                is_identity: false,
                identity_generation: None,
            }
        })
        .collect();

    // Indexes via SHOW INDEX FROM (reliable under ACL)
    let show_idx = match schema {
        Some(s) => format!(
            "SHOW INDEX FROM `{}` FROM `{}`",
            table.replace('`', "``"),
            s.replace('`', "``")
        ),
        None => format!("SHOW INDEX FROM `{}`", table.replace('`', "``")),
    };
    let idx_rows = sqlx::query(&show_idx).fetch_all(p).await?;
    let mut idx_entries: Vec<(IndexInfo, Vec<(u32, String)>)> = Vec::new();
    for r in &idx_rows {
        // SHOW INDEX columns: 0=Table, 1=Non_unique, 2=Key_name, 3=Seq_in_index, 4=Column_name,
        //                    ..., 10=Index_type, ..., 14=Expression
        use crate::db::meta::mysql_show_str;
        let name = mysql_show_str(r, "Key_name", 2).unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        let non_unique: i64 = r.try_get::<i64, _>("Non_unique").unwrap_or(1);
        let seq: u32 = r
            .try_get::<u32, _>("Seq_in_index")
            .or_else(|_| r.try_get::<i64, _>("Seq_in_index").map(|v| v as u32))
            .unwrap_or(0);
        let method = mysql_show_str(r, "Index_type", 10).filter(|s| !s.is_empty());
        // MySQL 8 functional indexes return NULL for Column_name and populate Expression.
        let col = mysql_show_str(r, "Column_name", 4)
            .filter(|s| !s.is_empty())
            .or_else(|| mysql_show_str(r, "Expression", 14).filter(|s| !s.is_empty()));
        if let Some((_, cols)) = idx_entries.iter_mut().find(|(i, _)| i.name == name) {
            if let Some(col) = col {
                cols.push((seq, col));
            }
        } else {
            let mut cols = Vec::new();
            if let Some(col) = col {
                cols.push((seq, col));
            }
            idx_entries.push((
                IndexInfo {
                    name: name.clone(),
                    columns: Vec::new(),
                    is_unique: non_unique == 0,
                    is_primary: name == "PRIMARY",
                    method,
                },
                cols,
            ));
        }
    }
    let idx_map: Vec<IndexInfo> = idx_entries
        .into_iter()
        .map(|(mut info, mut cols)| {
            cols.sort_by_key(|(seq, _)| *seq);
            info.columns = cols.into_iter().map(|(_, c)| c).collect();
            info
        })
        .collect();

    // Preserve composite primary key order from SHOW INDEX (Seq_in_index).
    let pk: Vec<String> = idx_map
        .iter()
        .find(|i| i.is_primary && !i.columns.is_empty())
        .map(|i| i.columns.clone())
        .unwrap_or_else(|| {
            columns
                .iter()
                .filter(|c| c.is_primary_key)
                .map(|c| c.name.clone())
                .collect()
        });

    // Foreign keys via information_schema (best-effort; may be empty under strict ACLs)
    let schema_filter = match schema {
        Some(_) => "kcu.table_schema = ?",
        None => "kcu.table_schema = database()",
    };
    let fk_sql = format!(
        "SELECT kcu.constraint_name, kcu.column_name, kcu.referenced_table_schema, \
                kcu.referenced_table_name, kcu.referenced_column_name, \
                rc.update_rule, rc.delete_rule \
         FROM information_schema.key_column_usage kcu \
         JOIN information_schema.referential_constraints rc \
           ON rc.constraint_name = kcu.constraint_name \
          AND rc.constraint_schema = kcu.constraint_schema \
         WHERE {} AND kcu.table_name = ? \
           AND kcu.referenced_table_name IS NOT NULL \
         ORDER BY kcu.constraint_name, kcu.ordinal_position",
        schema_filter
    );
    let mut fk_q = sqlx::query(&fk_sql);
    if let Some(s) = schema {
        fk_q = fk_q.bind(s);
    }
    fk_q = fk_q.bind(table);
    let fk_rows = fk_q.fetch_all(p).await.unwrap_or_default();
    let mut fks: Vec<ForeignKey> = Vec::new();
    for r in &fk_rows {
        use crate::db::meta::row_string;
        let cname = row_string(r, "constraint_name")
            .or_else(|| row_string(r, "CONSTRAINT_NAME"))
            .unwrap_or_default();
        let col = row_string(r, "column_name")
            .or_else(|| row_string(r, "COLUMN_NAME"))
            .unwrap_or_default();
        let ref_s = row_string(r, "referenced_table_schema")
            .or_else(|| row_string(r, "REFERENCED_TABLE_SCHEMA"));
        let ref_t = row_string(r, "referenced_table_name")
            .or_else(|| row_string(r, "REFERENCED_TABLE_NAME"))
            .unwrap_or_default();
        let ref_c = row_string(r, "referenced_column_name")
            .or_else(|| row_string(r, "REFERENCED_COLUMN_NAME"))
            .unwrap_or_default();
        let upd = row_string(r, "update_rule").or_else(|| row_string(r, "UPDATE_RULE"));
        let del = row_string(r, "delete_rule").or_else(|| row_string(r, "DELETE_RULE"));
        if let Some(existing) = fks.iter_mut().find(|f| f.name == cname) {
            existing.columns.push(col);
            existing.referenced_columns.push(ref_c);
        } else {
            fks.push(ForeignKey {
                name: cname,
                columns: vec![col],
                referenced_schema: ref_s,
                referenced_table: ref_t,
                referenced_columns: vec![ref_c],
                on_update: upd,
                on_delete: del,
            });
        }
    }

    // Stats
    let stats_sql = match schema {
        Some(_) => {
            "SELECT table_rows, data_length + index_length AS total_size, table_comment \
             FROM information_schema.tables \
             WHERE table_schema = ? AND table_name = ?"
        }
        None => {
            "SELECT table_rows, data_length + index_length AS total_size, table_comment \
             FROM information_schema.tables \
             WHERE table_schema = database() AND table_name = ?"
        }
    };
    let mut stats_q = sqlx::query(stats_sql);
    if let Some(s) = schema {
        stats_q = stats_q.bind(s);
    }
    stats_q = stats_q.bind(table);
    let stats = stats_q.fetch_optional(p).await.ok().flatten();
    let (row_estimate, size_bytes, comment) = match stats {
        Some(r) => (
            r.try_get::<Option<i64>, _>("table_rows")
                .or_else(|_| r.try_get::<Option<i64>, _>("TABLE_ROWS"))
                .ok()
                .flatten(),
            r.try_get::<Option<i64>, _>("total_size").ok().flatten(),
            crate::db::meta::row_string(&r, "table_comment")
                .or_else(|| crate::db::meta::row_string(&r, "TABLE_COMMENT"))
                .filter(|s| !s.is_empty()),
        ),
        None => (None, None, None),
    };

    Ok(TableDescription {
        schema: schema.map(String::from),
        name: table.into(),
        comment,
        columns,
        primary_key: pk,
        foreign_keys: fks,
        indexes: idx_map,
        row_estimate,
        size_bytes,
        check_constraints: Vec::new(),
    })
}

fn parse_mysql_type(t: &str) -> (Option<i64>, Option<i64>, Option<i64>) {
    // e.g. "varchar(255)" | "decimal(10,2)" | "int(11) unsigned"
    let lower = t.to_lowercase();
    let Some(open) = lower.find('(') else {
        return (None, None, None);
    };
    let Some(close) = lower[open..].find(')') else {
        return (None, None, None);
    };
    let inner = &lower[open + 1..open + close];
    let is_numeric = lower.starts_with("decimal")
        || lower.starts_with("numeric")
        || lower.starts_with("float")
        || lower.starts_with("double");
    if inner.contains(',') && is_numeric {
        let mut parts = inner.split(',');
        let p = parts.next().and_then(|s| s.trim().parse::<i64>().ok());
        let s = parts.next().and_then(|s| s.trim().parse::<i64>().ok());
        return (None, p, s);
    }
    let v: Option<i64> = inner.trim().parse().ok();
    if is_numeric {
        (None, v, None)
    } else {
        (v, None, None)
    }
}

/// Extract the `SELECT ...` query body from a `CREATE ... VIEW ... AS SELECT ...`
/// DDL statement. If the input does not contain a top-level `VIEW ... AS` header
/// (for instance `pg_get_viewdef` output), returns the trimmed query without a
/// trailing semicolon.
pub fn extract_view_select_body(ddl: &str) -> String {
    let bytes = ddl.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut depth = 0i32;
    let mut seen_view = false;
    let mut body_start = None;

    while i < len {
        let b = bytes[i];
        // Line comment
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Quoted strings / identifiers
        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            i += 1;
            while i < len {
                if bytes[i] == quote {
                    if i + 1 < len && bytes[i + 1] == quote {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            depth += 1;
            i += 1;
            continue;
        }
        if b == b')' {
            depth = (depth - 1).max(0);
            i += 1;
            continue;
        }
        if depth == 0 && (b.is_ascii_alphabetic() || b == b'_') {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &ddl[start..i];
            if !seen_view {
                if word.eq_ignore_ascii_case("VIEW") {
                    seen_view = true;
                } else if word.eq_ignore_ascii_case("SELECT")
                    || word.eq_ignore_ascii_case("WITH")
                    || word.eq_ignore_ascii_case("VALUES")
                    || word.eq_ignore_ascii_case("TABLE")
                {
                    break;
                }
            } else if word.eq_ignore_ascii_case("AS") {
                body_start = Some(i);
                break;
            }
            continue;
        }
        i += 1;
    }

    let raw = match body_start {
        Some(pos) => &ddl[pos..],
        None => ddl,
    };
    raw.trim().trim_end_matches(';').trim().to_string()
}

pub async fn get_view_definition(
    pool: &DbPool,
    schema: Option<&str>,
    view: &str,
) -> AppResult<String> {
    match pool {
        DbPool::Redis(_) | DbPool::Iotdb(_) | DbPool::Mongo(_) => crate::db::relational_only("Get view definition"),
        DbPool::Sqlite(p) => {
            let sql: Option<String> = sqlx::query_scalar(
                "SELECT sql FROM sqlite_master WHERE type = 'view' AND name = ?",
            )
            .bind(view)
            .fetch_optional(p)
            .await?;
            let ddl = sql.ok_or_else(|| AppError::msg(format!("view '{view}' not found")))?;
            Ok(extract_view_select_body(&ddl))
        }
        DbPool::Postgres(p) => {
            let schema_name = schema.filter(|s| !s.is_empty()).unwrap_or("public");
            let regclass = format!(
                "{}.{}",
                quote_ident(DriverKind::Postgres, schema_name),
                quote_ident(DriverKind::Postgres, view)
            );
            let def: String = sqlx::query_scalar("SELECT pg_get_viewdef($1::regclass, true)")
                .bind(&regclass)
                .fetch_one(p)
                .await?;
            Ok(extract_view_select_body(&def))
        }
        DbPool::Mysql(p) => {
            let def: Option<String> = match schema.filter(|s| !s.is_empty()) {
                Some(s) => {
                    sqlx::query(
                        "SELECT VIEW_DEFINITION FROM information_schema.VIEWS \
                         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?",
                    )
                    .bind(s)
                    .bind(view)
                    .fetch_optional(p)
                    .await?
                    .and_then(|r| crate::db::meta::row_string(&r, 0))
                }
                None => {
                    sqlx::query(
                        "SELECT VIEW_DEFINITION FROM information_schema.VIEWS \
                         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?",
                    )
                    .bind(view)
                    .fetch_optional(p)
                    .await?
                    .and_then(|r| crate::db::meta::row_string(&r, 0))
                }
            };
            if let Some(d) = def.filter(|s| !s.trim().is_empty()) {
                return Ok(extract_view_select_body(&d));
            }
            let full_ddl = ddl(pool, schema, view).await?;
            Ok(extract_view_select_body(&full_ddl))
        }
    }
}

pub fn build_save_view_statements(
    driver: DriverKind,
    schema: Option<&str>,
    name: &str,
    original_name: Option<&str>,
    select_sql: &str,
) -> AppResult<Vec<String>> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err(AppError::msg("view name is required"));
    }
    let clean_sql = select_sql.trim().trim_end_matches(';').trim();
    if clean_sql.is_empty() {
        return Err(AppError::msg("view SELECT query is required"));
    }
    let kw = crate::db::exec::first_keyword(clean_sql);
    if !matches!(kw.as_str(), "SELECT" | "WITH" | "VALUES" | "TABLE")
        || !crate::db::exec::is_readonly(clean_sql)
        || !crate::db::exec::is_single_statement(clean_sql)
    {
        return Err(AppError::msg(
            "view definition must be a single SELECT or WITH query",
        ));
    }

    let qualify = |ident: &str| match (driver, schema.filter(|s| !s.is_empty())) {
        (DriverKind::Sqlite, _) | (_, None) => quote_ident(driver, ident),
        (_, Some(s)) => format!("{}.{}", quote_ident(driver, s), quote_ident(driver, ident)),
    };

    let target_qualified = qualify(trimmed_name);
    let orig_trimmed = original_name.map(str::trim).filter(|s| !s.is_empty());

    let mut stmts = Vec::new();
    match driver {
        DriverKind::Sqlite => {
            if let Some(orig) = orig_trimmed {
                stmts.push(format!("DROP VIEW IF EXISTS {}", qualify(orig)));
            }
            stmts.push(format!("CREATE VIEW {} AS\n{}", target_qualified, clean_sql));
        }
        DriverKind::Postgres | DriverKind::Mysql => {
            stmts.push(format!(
                "CREATE OR REPLACE VIEW {} AS\n{}",
                target_qualified, clean_sql
            ));
            if let Some(orig) = orig_trimmed {
                if orig != trimmed_name {
                    stmts.push(format!("DROP VIEW IF EXISTS {}", qualify(orig)));
                }
            }
        }
        DriverKind::Redis | DriverKind::Iotdb | DriverKind::Mongodb => {
            return crate::db::relational_only("Save view");
        }
    }
    Ok(stmts)
}

pub async fn save_view_definition(
    pool: &DbPool,
    schema: Option<&str>,
    name: &str,
    original_name: Option<&str>,
    select_sql: &str,
) -> AppResult<Vec<String>> {
    let stmts = build_save_view_statements(
        pool.driver(),
        schema,
        name,
        original_name,
        select_sql,
    )?;
    crate::db::alter::apply_statements(pool, &stmts).await
}

#[cfg(test)]
mod view_tests {
    use super::*;

    #[test]
    fn extract_view_select_body_strips_create_view_header() {
        let ddl = "CREATE VIEW \"active_users\" (id, name) AS\nSELECT id, name FROM users WHERE active = 1;";
        assert_eq!(
            extract_view_select_body(ddl),
            "SELECT id, name FROM users WHERE active = 1"
        );
    }

    #[test]
    fn extract_view_select_body_preserves_plain_select_with_column_aliases() {
        let raw = "SELECT view, id AS user_id, name AS display_name FROM users;";
        assert_eq!(
            extract_view_select_body(raw),
            "SELECT view, id AS user_id, name AS display_name FROM users"
        );
    }

    #[test]
    fn build_save_view_statements_handles_sqlite_and_postgres_and_rejects_non_select() {
        let sqlite_stmts = build_save_view_statements(
            DriverKind::Sqlite,
            None,
            "v_users",
            Some("v_old"),
            "SELECT id, name FROM users;",
        )
        .unwrap();
        assert_eq!(
            sqlite_stmts,
            vec![
                "DROP VIEW IF EXISTS \"v_old\"",
                "CREATE VIEW \"v_users\" AS\nSELECT id, name FROM users"
            ]
        );

        let pg_stmts = build_save_view_statements(
            DriverKind::Postgres,
            Some("public"),
            "v_users",
            Some("v_users"),
            "SELECT id FROM users",
        )
        .unwrap();
        assert_eq!(
            pg_stmts,
            vec!["CREATE OR REPLACE VIEW \"public\".\"v_users\" AS\nSELECT id FROM users"]
        );

        let mysql_rename_stmts = build_save_view_statements(
            DriverKind::Mysql,
            Some("app"),
            "v_new",
            Some("v_old"),
            "SELECT id FROM users",
        )
        .unwrap();
        assert_eq!(
            mysql_rename_stmts,
            vec![
                "CREATE OR REPLACE VIEW `app`.`v_new` AS\nSELECT id FROM users",
                "DROP VIEW IF EXISTS `app`.`v_old`"
            ]
        );

        assert!(build_save_view_statements(
            DriverKind::Sqlite,
            None,
            "v_bad",
            None,
            "DELETE FROM users"
        )
        .is_err());

        assert!(build_save_view_statements(
            DriverKind::Sqlite,
            None,
            "v_multi",
            None,
            "SELECT 1; SELECT 2"
        )
        .is_err());
    }

    #[tokio::test]
    async fn sqlite_describe_preserves_composite_primary_key_order() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE pair_keys (first_col INT, second_col INT, third_col INT, PRIMARY KEY (third_col, first_col))",
        )
        .execute(&pool)
        .await
        .unwrap();
        let desc = describe(&DbPool::Sqlite(pool), None, "pair_keys")
            .await
            .unwrap();
        assert_eq!(desc.primary_key, vec!["third_col", "first_col"]);
    }
}
