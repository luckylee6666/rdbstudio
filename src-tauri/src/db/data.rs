use crate::db::exec::{self, QueryResult};
use crate::db::pool::DbPool;
use crate::error::{AppError, AppResult};
use crate::model::DriverKind;
use serde::{Deserialize, Serialize};
use sqlx::Arguments;
use std::collections::HashMap;
use std::time::Instant;

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDir {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OrderBy {
    pub column: String,
    pub direction: SortDir,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    Eq,
    Neq,
    Contains,
    NotContains,
    StartsWith,
    EndsWith,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
    NotIn,
    IsNull,
    NotNull,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FilterLogic {
    #[default]
    And,
    Or,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Filter {
    pub column: String,
    pub op: FilterOp,
    #[serde(default)]
    pub value: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TableQuery {
    #[serde(default)]
    pub schema: Option<String>,
    pub table: String,
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u32,
    #[serde(default)]
    pub order_by: Option<OrderBy>,
    /// Additional ORDER BY keys after `order_by`. Export uses it to order by
    /// every primary-key column, which keeps LIMIT/OFFSET paging stable for
    /// composite keys.
    #[serde(default)]
    pub order_by_multi: Vec<OrderBy>,
    #[serde(default)]
    pub filters: Vec<Filter>,
    #[serde(default)]
    pub filter_logic: FilterLogic,
    /// Raw WHERE clause (without the WHERE keyword). If present, filters are ignored.
    #[serde(default)]
    pub where_raw: Option<String>,
}

fn default_limit() -> u32 {
    100
}

/// Bound renderer-provided page sizes before interpolating them into a query.
/// Export uses the same effective limit so its offset loop cannot stop early.
pub(crate) const MAX_TABLE_PAGE_SIZE: u32 = 5_000;

pub(crate) fn bounded_table_limit(limit: u32) -> u32 {
    limit.clamp(1, MAX_TABLE_PAGE_SIZE)
}

pub fn quote_ident(driver: DriverKind, ident: &str) -> String {
    match driver {
        DriverKind::Mysql => format!("`{}`", ident.replace('`', "``")),
        _ => format!("\"{}\"", ident.replace('"', "\"\"")),
    }
}

pub(crate) fn qualified(driver: DriverKind, schema: Option<&str>, table: &str) -> String {
    match schema {
        Some(s) if !s.is_empty() => format!(
            "{}.{}",
            quote_ident(driver, s),
            quote_ident(driver, table)
        ),
        _ => quote_ident(driver, table),
    }
}

/// Build a `DROP TABLE`/`DROP VIEW` statement with the identifier quoted for
/// the driver. Used by the `drop_object` command; kept here (next to the other
/// identifier helpers) so it can be unit-tested without a live pool.
pub fn drop_sql(driver: DriverKind, schema: Option<&str>, name: &str, view: bool) -> String {
    let kind = if view { "VIEW" } else { "TABLE" };
    format!("DROP {} {}", kind, qualified(driver, schema, name))
}

/// Rename a table. MySQL renames via `RENAME TABLE a TO b` (both sides
/// qualified); PG/SQLite use `ALTER TABLE ... RENAME TO <bare-name>` — the new
/// name must NOT be schema-qualified there.
pub fn rename_sql(driver: DriverKind, schema: Option<&str>, name: &str, new_name: &str) -> String {
    match driver {
        DriverKind::Mysql => format!(
            "RENAME TABLE {} TO {}",
            qualified(driver, schema, name),
            qualified(driver, schema, new_name)
        ),
        _ => format!(
            "ALTER TABLE {} RENAME TO {}",
            qualified(driver, schema, name),
            quote_ident(driver, new_name)
        ),
    }
}

/// Empty a table. SQLite has no TRUNCATE — `DELETE FROM` is its idiom (we
/// deliberately skip resetting sqlite_sequence: the table only exists when
/// some table uses AUTOINCREMENT, and referencing it when absent errors the
/// whole transaction).
pub fn truncate_sql(driver: DriverKind, schema: Option<&str>, name: &str) -> String {
    let q = qualified(driver, schema, name);
    match driver {
        DriverKind::Sqlite => format!("DELETE FROM {}", q),
        _ => format!("TRUNCATE TABLE {}", q),
    }
}

/// Copy a table's structure (no data) to `new_name` in the same schema.
/// PG copies constraints/indexes via `LIKE ... INCLUDING ALL`; MySQL's
/// `CREATE TABLE ... LIKE` does the same natively. SQLite has neither — a
/// zero-row CTAS copies the column set/types but not PK/constraints.
pub fn copy_structure_sql(
    driver: DriverKind,
    schema: Option<&str>,
    name: &str,
    new_name: &str,
) -> String {
    let from = qualified(driver, schema, name);
    let to = qualified(driver, schema, new_name);
    match driver {
        DriverKind::Postgres => format!("CREATE TABLE {} (LIKE {} INCLUDING ALL)", to, from),
        DriverKind::Mysql => format!("CREATE TABLE {} LIKE {}", to, from),
        _ => format!("CREATE TABLE {} AS SELECT * FROM {} WHERE 0", to, from),
    }
}

fn placeholder(driver: DriverKind, n: usize) -> String {
    match driver {
        DriverKind::Postgres => format!("${}", n),
        _ => "?".into(),
    }
}

struct Where {
    sql: String,
    values: Vec<String>,
}

fn cast_as_text(driver: DriverKind, expr: &str) -> String {
    match driver {
        DriverKind::Mysql => format!("CAST({} AS CHAR)", expr),
        _ => format!("CAST({} AS TEXT)", expr),
    }
}

fn cast_as_float(driver: DriverKind, expr: &str) -> String {
    match driver {
        DriverKind::Sqlite => format!("CAST({} AS REAL)", expr),
        DriverKind::Mysql => format!("CAST({} AS DOUBLE)", expr),
        _ => format!("CAST({} AS DOUBLE PRECISION)", expr),
    }
}

/// Escape `\`, `%`, `_` so a contains/starts/ends filter matches them literally.
fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

fn looks_numeric(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t.parse::<f64>().is_ok_and(|v| v.is_finite())
}

fn build_where(driver: DriverKind, filters: &[Filter], logic: FilterLogic) -> AppResult<Where> {
    if filters.is_empty() {
        return Ok(Where {
            sql: String::new(),
            values: vec![],
        });
    }
    let mut parts = Vec::new();
    let mut values = Vec::new();
    for f in filters {
        let col = quote_ident(driver, &f.column);
        match f.op {
            FilterOp::IsNull => parts.push(format!("{} IS NULL", col)),
            FilterOp::NotNull => parts.push(format!("{} IS NOT NULL", col)),
            FilterOp::In | FilterOp::NotIn => {
                let raw = f
                    .value
                    .clone()
                    .ok_or_else(|| AppError::msg("filter value required"))?;
                let items: Vec<String> = raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect();
                if items.is_empty() {
                    return Err(AppError::msg(
                        "IN filter requires at least one comma-separated value",
                    ));
                }
                if items.len() > 200 {
                    return Err(AppError::msg("IN filter supports at most 200 values"));
                }
                let mut phs = Vec::with_capacity(items.len());
                for item in items {
                    phs.push(placeholder(driver, values.len() + 1));
                    values.push(item);
                }
                let kw = if matches!(f.op, FilterOp::In) {
                    "IN"
                } else {
                    "NOT IN"
                };
                parts.push(format!(
                    "{} {} ({})",
                    cast_as_text(driver, &col),
                    kw,
                    phs.join(", ")
                ));
            }
            _ => {
                let raw = f
                    .value
                    .clone()
                    .ok_or_else(|| AppError::msg("filter value required"))?;
                let ph = placeholder(driver, values.len() + 1);
                match f.op {
                    FilterOp::Eq | FilterOp::Neq => {
                        // Bind as text and compare via CAST so PG integer/uuid
                        // columns don't fail with `integer = text`.
                        let op = if matches!(f.op, FilterOp::Eq) {
                            "="
                        } else {
                            "<>"
                        };
                        parts.push(format!("{} {} {}", cast_as_text(driver, &col), op, ph));
                        values.push(raw);
                    }
                    FilterOp::Gt | FilterOp::Gte | FilterOp::Lt | FilterOp::Lte => {
                        let op = match f.op {
                            FilterOp::Gt => ">",
                            FilterOp::Gte => ">=",
                            FilterOp::Lt => "<",
                            FilterOp::Lte => "<=",
                            _ => unreachable!(),
                        };
                        if looks_numeric(&raw) {
                            // PG has no `text > double precision` operator, so
                            // a numeric-looking value needs both sides cast.
                            // Rows whose text doesn't parse as a number become
                            // NULL and drop out instead of erroring 22P02.
                            let lhs = match driver {
                                DriverKind::Postgres => format!(
                                    "CASE WHEN CAST({col} AS TEXT) ~ '^-?[0-9]+([.][0-9]+)?$' \
                                     THEN CAST(CAST({col} AS TEXT) AS DOUBLE PRECISION) END"
                                ),
                                _ => col.clone(),
                            };
                            parts.push(format!(
                                "{} {} {}",
                                lhs,
                                op,
                                cast_as_float(driver, &ph)
                            ));
                            values.push(raw.trim().to_string());
                        } else {
                            parts.push(format!("{} {} {}", cast_as_text(driver, &col), op, ph));
                            values.push(raw);
                        }
                    }
                    FilterOp::Contains
                    | FilterOp::NotContains
                    | FilterOp::StartsWith
                    | FilterOp::EndsWith => {
                        let escaped = like_escape(&raw);
                        let pat = match f.op {
                            FilterOp::Contains | FilterOp::NotContains => format!("%{escaped}%"),
                            FilterOp::StartsWith => format!("{escaped}%"),
                            FilterOp::EndsWith => format!("%{escaped}"),
                            _ => unreachable!(),
                        };
                        // MySQL parses a lone `\` inside a string literal as an
                        // escape, so `ESCAPE '\'` is a 1064 syntax error there;
                        // the same character has to be written `'\\'`.
                        let esc = match driver {
                            DriverKind::Mysql => "\\\\",
                            _ => "\\",
                        };
                        let kw = if matches!(f.op, FilterOp::NotContains) {
                            "NOT LIKE"
                        } else {
                            "LIKE"
                        };
                        parts.push(format!(
                            "{} {} {} ESCAPE '{}'",
                            cast_as_text(driver, &col),
                            kw,
                            ph,
                            esc
                        ));
                        values.push(pat);
                    }
                    FilterOp::IsNull | FilterOp::NotNull | FilterOp::In | FilterOp::NotIn => {
                        unreachable!()
                    }
                }
            }
        }
    }
    let joiner = match logic {
        FilterLogic::And => " AND ",
        FilterLogic::Or => " OR ",
    };
    Ok(Where {
        sql: format!(" WHERE {}", parts.join(joiner)),
        values,
    })
}

pub async fn fetch(pool: &DbPool, q: &TableQuery) -> AppResult<QueryResult> {
    fetch_with_mode(pool, q, false).await
}

pub async fn fetch_readonly(pool: &DbPool, q: &TableQuery) -> AppResult<QueryResult> {
    fetch_with_mode(pool, q, true).await
}

async fn fetch_with_mode(
    pool: &DbPool,
    q: &TableQuery,
    readonly: bool,
) -> AppResult<QueryResult> {
    let driver = pool.driver();
    let target = qualified(driver, q.schema.as_deref(), &q.table);
    let raw_where = q.where_raw.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let w = match raw_where {
        Some(raw) => Where {
            sql: format!(" WHERE {}", raw),
            values: vec![],
        },
        None => build_where(driver, &q.filters, q.filter_logic)?,
    };
    let mut order_keys: Vec<&OrderBy> = Vec::new();
    if let Some(o) = &q.order_by {
        order_keys.push(o);
    }
    order_keys.extend(q.order_by_multi.iter());
    let order = if order_keys.is_empty() {
        String::new()
    } else {
        let cols = order_keys
            .iter()
            .map(|o| {
                format!(
                    "{} {}",
                    quote_ident(driver, &o.column),
                    match o.direction {
                        SortDir::Asc => "ASC",
                        SortDir::Desc => "DESC",
                    }
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(" ORDER BY {}", cols)
    };
    let limit = bounded_table_limit(q.limit);
    let sql = format!(
        "SELECT * FROM {}{}{} LIMIT {} OFFSET {}",
        target, w.sql, order, limit, q.offset
    );
    if readonly && raw_where.is_some()
        && (!exec::is_single_statement(&sql) || !exec::is_readonly(&sql))
    {
        return Err(AppError::msg(
            "connection is read-only — WHERE clause must be a single read-only predicate",
        ));
    }
    let start = Instant::now();
    let rows = if readonly && raw_where.is_some() {
        run_with_binds_readonly(pool, &sql, &w.values).await?
    } else {
        run_with_binds(pool, &sql, &w.values).await?
    };
    let mut r = rows_to_result(pool, rows, start)?;
    // sqlx decodes columns from the first row, so an empty result loses
    // column metadata. Backfill from the table's schema so freshly-created
    // tables still render headers — but only on the natural "empty table"
    // path (first page, no filters); a filtered query that legitimately
    // matches zero rows doesn't need the extra information_schema round-trip.
    let unfiltered_first_page =
        q.offset == 0 && q.filters.is_empty() && raw_where.is_none();
    if r.columns.is_empty() && unfiltered_first_page {
        if let Ok(cols) =
            crate::db::meta::list_columns(pool, q.schema.as_deref(), &q.table).await
        {
            r.columns = cols
                .into_iter()
                .map(|c| exec::ColumnMeta {
                    name: c.name,
                    data_type: c.data_type,
                })
                .collect();
        }
    }
    r.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(r)
}

pub async fn count(pool: &DbPool, q: &TableQuery) -> AppResult<u64> {
    count_with_mode(pool, q, false).await
}

pub async fn count_readonly(pool: &DbPool, q: &TableQuery) -> AppResult<u64> {
    count_with_mode(pool, q, true).await
}

async fn count_with_mode(pool: &DbPool, q: &TableQuery, readonly: bool) -> AppResult<u64> {
    let driver = pool.driver();
    let target = qualified(driver, q.schema.as_deref(), &q.table);
    let raw_where = q.where_raw.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let w = match raw_where {
        Some(raw) => Where {
            sql: format!(" WHERE {}", raw),
            values: vec![],
        },
        None => build_where(driver, &q.filters, q.filter_logic)?,
    };
    let sql = format!("SELECT count(*) FROM {}{}", target, w.sql);
    if readonly && raw_where.is_some()
        && (!exec::is_single_statement(&sql) || !exec::is_readonly(&sql))
    {
        return Err(AppError::msg(
            "connection is read-only — WHERE clause must be a single read-only predicate",
        ));
    }
    let use_ro_tx = readonly && raw_where.is_some();
    match pool {
        DbPool::Redis(_) | DbPool::Iotdb(_) | DbPool::Mongo(_) => crate::db::relational_only("Count rows"),
        DbPool::Sqlite(p) => {
            if use_ro_tx {
                let mut conn = exec::GuardedConnection::new(p.acquire().await?);
                sqlx::query("PRAGMA query_only = ON")
                    .execute(&mut *conn.inner)
                    .await?;
                let mut query = sqlx::query_scalar::<_, i64>(&sql);
                for v in &w.values {
                    query = query.bind(v);
                }
                let res = query.fetch_one(&mut *conn.inner).await;
                let cleanup = sqlx::query("PRAGMA query_only = OFF")
                    .execute(&mut *conn.inner)
                    .await;
                if cleanup.is_ok() {
                    conn.mark_reusable();
                }
                let n = res?;
                cleanup?;
                Ok(n.max(0) as u64)
            } else {
                let mut query = sqlx::query_scalar::<_, i64>(&sql);
                for v in &w.values {
                    query = query.bind(v);
                }
                let n: i64 = query.fetch_one(p).await?;
                Ok(n.max(0) as u64)
            }
        }
        DbPool::Postgres(p) => {
            if use_ro_tx {
                let mut conn = exec::GuardedConnection::new(p.acquire().await?);
                sqlx::query("BEGIN READ ONLY")
                    .execute(&mut *conn.inner)
                    .await?;
                let mut query = sqlx::query_scalar::<_, i64>(&sql);
                for v in &w.values {
                    query = query.bind(v);
                }
                let res = query.fetch_one(&mut *conn.inner).await;
                let cleanup = sqlx::query("ROLLBACK").execute(&mut *conn.inner).await;
                if cleanup.is_ok() {
                    conn.mark_reusable();
                }
                let n = res?;
                cleanup?;
                Ok(n.max(0) as u64)
            } else {
                let mut query = sqlx::query_scalar::<_, i64>(&sql);
                for v in &w.values {
                    query = query.bind(v);
                }
                let n: i64 = query.fetch_one(p).await?;
                Ok(n.max(0) as u64)
            }
        }
        DbPool::Mysql(p) => {
            if use_ro_tx {
                let mut conn = exec::GuardedConnection::new(p.acquire().await?);
                exec::check_mysql_readonly(&mut conn.inner, &sql).await?;
                sqlx::Executor::execute(&mut *conn.inner, "START TRANSACTION READ ONLY").await?;
                let mut query = sqlx::query_scalar::<_, i64>(&sql);
                for v in &w.values {
                    query = query.bind(v);
                }
                let res = query.fetch_one(&mut *conn.inner).await;
                let cleanup = sqlx::Executor::execute(&mut *conn.inner, "ROLLBACK").await;
                if cleanup.is_ok() {
                    conn.mark_reusable();
                }
                let n = res?;
                cleanup?;
                Ok(n.max(0) as u64)
            } else {
                let mut query = sqlx::query_scalar::<_, i64>(&sql);
                for v in &w.values {
                    query = query.bind(v);
                }
                let n: i64 = query.fetch_one(p).await?;
                Ok(n.max(0) as u64)
            }
        }
    }
}

async fn run_with_binds_readonly(
    pool: &DbPool,
    sql: &str,
    binds: &[String],
) -> AppResult<AnyRows> {
    match pool {
        DbPool::Redis(_) | DbPool::Iotdb(_) | DbPool::Mongo(_) => {
            crate::db::relational_only("Tabular fetch")
        }
        DbPool::Sqlite(p) => {
            let mut conn = exec::GuardedConnection::new(p.acquire().await?);
            sqlx::query("PRAGMA query_only = ON")
                .execute(&mut *conn.inner)
                .await?;
            let mut args = sqlx::sqlite::SqliteArguments::default();
            for v in binds {
                args.add(v.as_str()).map_err(|e| AppError::msg(e.to_string()))?;
            }
            let res = sqlx::query_with(sql, args).fetch_all(&mut *conn.inner).await;
            let cleanup = sqlx::query("PRAGMA query_only = OFF")
                .execute(&mut *conn.inner)
                .await;
            if cleanup.is_ok() {
                conn.mark_reusable();
            }
            let rows = res?;
            cleanup?;
            Ok(AnyRows::Sqlite(rows))
        }
        DbPool::Postgres(p) => {
            let mut conn = exec::GuardedConnection::new(p.acquire().await?);
            sqlx::query("BEGIN READ ONLY")
                .execute(&mut *conn.inner)
                .await?;
            let mut args = sqlx::postgres::PgArguments::default();
            for v in binds {
                args.add(v.as_str()).map_err(|e| AppError::msg(e.to_string()))?;
            }
            let res = sqlx::query_with(sql, args).fetch_all(&mut *conn.inner).await;
            let cleanup = sqlx::query("ROLLBACK").execute(&mut *conn.inner).await;
            if cleanup.is_ok() {
                conn.mark_reusable();
            }
            let rows = res?;
            cleanup?;
            Ok(AnyRows::Postgres(rows))
        }
        DbPool::Mysql(p) => {
            let mut conn = exec::GuardedConnection::new(p.acquire().await?);
            exec::check_mysql_readonly(&mut conn.inner, sql).await?;
            sqlx::Executor::execute(&mut *conn.inner, "START TRANSACTION READ ONLY").await?;
            let mut args = sqlx::mysql::MySqlArguments::default();
            for v in binds {
                args.add(v.as_str()).map_err(|e| AppError::msg(e.to_string()))?;
            }
            let res = sqlx::query_with(sql, args).fetch_all(&mut *conn.inner).await;
            let cleanup = sqlx::Executor::execute(&mut *conn.inner, "ROLLBACK").await;
            if cleanup.is_ok() {
                conn.mark_reusable();
            }
            let rows = res?;
            cleanup?;
            Ok(AnyRows::Mysql(rows))
        }
    }
}

enum AnyRows {
    Sqlite(Vec<sqlx::sqlite::SqliteRow>),
    Postgres(Vec<sqlx::postgres::PgRow>),
    Mysql(Vec<sqlx::mysql::MySqlRow>),
}

async fn run_with_binds(
    pool: &DbPool,
    sql: &str,
    binds: &[String],
) -> AppResult<AnyRows> {
    match pool {
        DbPool::Redis(_) | DbPool::Iotdb(_) | DbPool::Mongo(_) => crate::db::relational_only("Tabular fetch"),
        DbPool::Sqlite(p) => {
            let mut args = sqlx::sqlite::SqliteArguments::default();
            for v in binds {
                args.add(v.as_str()).map_err(|e| AppError::msg(e.to_string()))?;
            }
            let rows = sqlx::query_with(sql, args).fetch_all(p).await?;
            Ok(AnyRows::Sqlite(rows))
        }
        DbPool::Postgres(p) => {
            let mut args = sqlx::postgres::PgArguments::default();
            for v in binds {
                args.add(v.as_str()).map_err(|e| AppError::msg(e.to_string()))?;
            }
            let rows = sqlx::query_with(sql, args).fetch_all(p).await?;
            Ok(AnyRows::Postgres(rows))
        }
        DbPool::Mysql(p) => {
            let mut args = sqlx::mysql::MySqlArguments::default();
            for v in binds {
                args.add(v.as_str()).map_err(|e| AppError::msg(e.to_string()))?;
            }
            let rows = sqlx::query_with(sql, args).fetch_all(p).await?;
            Ok(AnyRows::Mysql(rows))
        }
    }
}

fn rows_to_result(_pool: &DbPool, rows: AnyRows, start: Instant) -> AppResult<QueryResult> {
    match rows {
        AnyRows::Sqlite(rs) => Ok(exec::decode_sqlite(rs, start)),
        AnyRows::Postgres(rs) => Ok(exec::decode_postgres(rs, start)),
        AnyRows::Mysql(rs) => Ok(exec::decode_mysql(rs, start)),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Edit {
    Update {
        pk: Vec<(String, serde_json::Value)>,
        set: Vec<(String, serde_json::Value)>,
    },
    Insert {
        values: Vec<(String, serde_json::Value)>,
    },
    Delete {
        pk: Vec<(String, serde_json::Value)>,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub struct EditBatch {
    #[serde(default)]
    pub schema: Option<String>,
    pub table: String,
    pub edits: Vec<Edit>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EditResult {
    pub ok: bool,
    pub applied: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_at: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum BindValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    Invalid(String),
}

fn column_bind(value: &serde_json::Value, column: &str, types: Option<&HashMap<String, String>>) -> BindValue {
    if value.is_null() {
        return BindValue::Null;
    }
    let col_ty = types
        .and_then(|types| types.get(column))
        .map(|ty| ty.trim().to_ascii_lowercase());
    if matches!(col_ty.as_deref(), Some("json" | "jsonb")) {
        return match value {
            // Grid text editors pass raw JSON text as a String; keep it verbatim.
            // Native JSON scalars (bool/number) must be serialized to text so
            // PostgreSQL `CAST($n AS jsonb)` succeeds instead of raising 42846.
            serde_json::Value::String(s) => BindValue::Str(s.clone()),
            other => BindValue::Str(other.to_string()),
        };
    }
    let is_marker = value.as_object().is_some_and(|object| object.len() == 1 && object.contains_key("$binary"));
    let binary_column = col_ty.is_none_or(|ty| ty == "bytea" || ty.contains("blob") || ty.contains("binary"));
    if is_marker && !binary_column { BindValue::Str(value.to_string()) } else { json_to_bind(value) }
}

pub(crate) async fn column_bind_types(pool: &DbPool, schema: Option<&str>, table: &str) -> AppResult<HashMap<String, String>> {
    if let DbPool::Postgres(pool) = pool { return pg_column_types(pool, schema, table).await; }
    Ok(crate::db::meta::list_columns(pool, schema, table).await?.into_iter().map(|column| (column.name, column.data_type)).collect())
}

fn json_to_bind(v: &serde_json::Value) -> BindValue {
    match v {
        serde_json::Value::Null => BindValue::Null,
        serde_json::Value::Bool(b) => BindValue::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                BindValue::Int(i)
            } else if let Some(u) = n.as_u64() {
                if u <= i64::MAX as u64 {
                    BindValue::Int(u as i64)
                } else {
                    BindValue::Str(u.to_string())
                }
            } else if let Some(f) = n.as_f64() {
                BindValue::Float(f)
            } else {
                BindValue::Str(n.to_string())
            }
        }
        serde_json::Value::Object(object) if object.len() == 1 && object.contains_key("$binary") => {
            use base64::Engine;
            match object.get("$binary").and_then(|v| v.as_str()).and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok()) {
                Some(bytes) if bytes.len() <= 8 * 1024 * 1024 => BindValue::Bytes(bytes),
                _ => BindValue::Invalid("binary values must contain valid base64 and at most 8 MiB".into()),
            }
        }
        serde_json::Value::String(s) => BindValue::Str(s.clone()),
        other => BindValue::Str(other.to_string()),
    }
}

fn build_edit_sql_impl<F>(
    driver: DriverKind,
    schema: Option<&str>,
    table: &str,
    edit: &Edit,
    override_identity: bool,
    mut get_ph_and_bind: F,
) -> String
where
    F: FnMut(usize, &str, &serde_json::Value) -> String,
{
    let target = qualified(driver, schema, table);
    match edit {
        Edit::Update { pk, set } => {
            let mut ph_n = 1usize;
            let set_parts: Vec<String> = set
                .iter()
                .map(|(c, v)| {
                    let ph = get_ph_and_bind(ph_n, c, v);
                    ph_n += 1;
                    format!("{} = {}", quote_ident(driver, c), ph)
                })
                .collect();
            let where_parts: Vec<String> = pk
                .iter()
                .map(|(c, v)| {
                    if v.is_null() {
                        format!("{} IS NULL", quote_ident(driver, c))
                    } else {
                        let ph = get_ph_and_bind(ph_n, c, v);
                        ph_n += 1;
                        format!("{} = {}", quote_ident(driver, c), ph)
                    }
                })
                .collect();
            format!(
                "UPDATE {} SET {} WHERE {}",
                target,
                set_parts.join(", "),
                where_parts.join(" AND ")
            )
        }
        Edit::Insert { values } => {
            if values.is_empty() { return if driver == DriverKind::Mysql { format!("INSERT INTO {target} () VALUES ()") } else { format!("INSERT INTO {target} DEFAULT VALUES") }; }
            let cols: Vec<String> = values
                .iter()
                .map(|(c, _)| quote_ident(driver, c))
                .collect();
            let mut ph_n = 1usize;
            let phs: Vec<String> = values
                .iter()
                .map(|(c, v)| {
                    let ph = get_ph_and_bind(ph_n, c, v);
                    ph_n += 1;
                    ph
                })
                .collect();
            format!(
                "INSERT INTO {} ({}){} VALUES ({})",
                target,
                cols.join(", "),
                if override_identity && driver == DriverKind::Postgres { " OVERRIDING SYSTEM VALUE" } else { "" },
                phs.join(", ")
            )
        }
        Edit::Delete { pk } => {
            let mut ph_n = 1usize;
            let parts: Vec<String> = pk
                .iter()
                .map(|(c, v)| {
                    if v.is_null() {
                        format!("{} IS NULL", quote_ident(driver, c))
                    } else {
                        let ph = get_ph_and_bind(ph_n, c, v);
                        ph_n += 1;
                        format!("{} = {}", quote_ident(driver, c), ph)
                    }
                })
                .collect();
            format!("DELETE FROM {} WHERE {}", target, parts.join(" AND "))
        }
    }
}

pub(crate) fn build_edit_sql(
    driver: DriverKind,
    schema: Option<&str>,
    table: &str,
    edit: &Edit,
    pg_types: Option<&HashMap<String, String>>,
) -> (String, Vec<BindValue>) {
    build_edit_sql_bulk(driver, schema, table, edit, pg_types, false)
}
fn build_edit_sql_bulk(driver: DriverKind, schema: Option<&str>, table: &str, edit: &Edit, pg_types: Option<&HashMap<String,String>>, override_identity: bool) -> (String, Vec<BindValue>) {
    let mut binds = Vec::new();
    let sql = build_edit_sql_impl(driver, schema, table, edit, override_identity, |ph_n, col, v| {
        binds.push(column_bind(v, col, pg_types));
        let ph = placeholder(driver, ph_n);
        // PostgreSQL refuses an assignment from a text-typed parameter to a
        // non-text column (42804). sqlx always declares String binds as TEXT,
        // so every placeholder needs an explicit cast to the column's type.
        match (driver, pg_types.and_then(|m| m.get(col))) {
            (DriverKind::Postgres, Some(ty)) => format!("CAST({ph} AS {ty})"),
            _ => ph,
        }
    });
    (sql, binds)
}

/// Column name → `format_type()` for a PostgreSQL table, used to cast text
/// binds to the target column type. Empty when the lookup fails; callers fall
/// back to uncast placeholders.
pub(crate) async fn pg_column_types(
    pool: &sqlx::PgPool,
    schema: Option<&str>,
    table: &str,
) -> AppResult<HashMap<String, String>> {
    use sqlx::Row as _;
    let schema = schema.filter(|s| !s.is_empty());
    let rows = sqlx::query(
        "SELECT a.attname, format_type(a.atttypid, a.atttypmod) \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname = $1 AND n.nspname = COALESCE($2, current_schema()) \
           AND a.attnum > 0 AND NOT a.attisdropped",
    )
    .bind(table)
    .bind(schema)
    .fetch_all(pool)
    .await?;
    let mut map = HashMap::new();
    for r in rows {
        map.insert(r.get::<String, _>(0), r.get::<String, _>(1));
    }
    Ok(map)
}

pub(crate) fn bind_sqlite(
    args: &mut sqlx::sqlite::SqliteArguments<'_>,
    b: &BindValue,
) -> AppResult<()> {
    match b {
        BindValue::Null => args
            .add(Option::<String>::None)
            .map_err(|e| AppError::msg(e.to_string())),
        BindValue::Bool(v) => args.add(*v).map_err(|e| AppError::msg(e.to_string())),
        BindValue::Int(v) => args.add(*v).map_err(|e| AppError::msg(e.to_string())),
        BindValue::Float(v) => args.add(*v).map_err(|e| AppError::msg(e.to_string())),
        BindValue::Bytes(bytes) => args.add(bytes.clone()).map_err(|e| AppError::msg(e.to_string())),
        BindValue::Invalid(error) => Err(AppError::msg(error.clone())),
        BindValue::Str(s) => args
            .add(s.clone())
            .map_err(|e| AppError::msg(e.to_string())),
    }
}

pub(crate) fn bind_pg(
    args: &mut sqlx::postgres::PgArguments,
    b: &BindValue,
) -> AppResult<()> {
    match b {
        BindValue::Null => args
            .add(Option::<String>::None)
            .map_err(|e| AppError::msg(e.to_string())),
        BindValue::Bool(v) => args.add(*v).map_err(|e| AppError::msg(e.to_string())),
        BindValue::Int(v) => args.add(*v).map_err(|e| AppError::msg(e.to_string())),
        BindValue::Float(v) => args.add(*v).map_err(|e| AppError::msg(e.to_string())),
        BindValue::Bytes(bytes) => args.add(bytes.clone()).map_err(|e| AppError::msg(e.to_string())),
        BindValue::Invalid(error) => Err(AppError::msg(error.clone())),
        BindValue::Str(s) => args
            .add(s.clone())
            .map_err(|e| AppError::msg(e.to_string())),
    }
}

pub(crate) fn bind_mysql(
    args: &mut sqlx::mysql::MySqlArguments,
    b: &BindValue,
) -> AppResult<()> {
    match b {
        BindValue::Null => args
            .add(Option::<String>::None)
            .map_err(|e| AppError::msg(e.to_string())),
        BindValue::Bool(v) => args
            .add(if *v { 1i64 } else { 0i64 })
            .map_err(|e| AppError::msg(e.to_string())),
        BindValue::Int(v) => args.add(*v).map_err(|e| AppError::msg(e.to_string())),
        BindValue::Float(v) => args.add(*v).map_err(|e| AppError::msg(e.to_string())),
        BindValue::Bytes(bytes) => args.add(bytes.clone()).map_err(|e| AppError::msg(e.to_string())),
        BindValue::Invalid(error) => Err(AppError::msg(error.clone())),
        BindValue::Str(s) => args
            .add(s.clone())
            .map_err(|e| AppError::msg(e.to_string())),
    }
}

/// A grid Update/Delete targets exactly one row. If its WHERE matches more
/// than one (e.g. a PK-less table where every column is used as the key and
/// duplicate rows exist), applying it would silently clobber siblings — so we
/// abort and surface the ambiguity instead. Inserts have no such expectation.
fn expects_single_row(edit: &Edit) -> bool {
    matches!(edit, Edit::Update { .. } | Edit::Delete { .. })
}

fn ambiguous_edit_result(idx: usize, n: u64, applied: u64) -> EditResult {
    EditResult {
        ok: false,
        applied,
        failed_at: Some(idx),
        error: Some(format!(
            "edit #{} matched {} rows but expected exactly 1 — aborted to avoid \
             overwriting duplicate rows (this table likely has no unique key)",
            idx + 1,
            n
        )),
    }
}

fn no_match_edit_result(idx: usize, applied: u64) -> EditResult {
    EditResult {
        ok: false,
        applied,
        failed_at: Some(idx),
        error: Some(format!(
            "edit #{} matched 0 rows — the row may have been changed or removed \
             since the grid was loaded. Refresh and try again.",
            idx + 1
        )),
    }
}

/// Classify the affected-row count for a grid Update/Delete (which targets
/// exactly one row). Returns an aborting result when the count is wrong:
/// `0` means the WHERE matched nothing — the row changed/was removed under us,
/// so silently reporting success would mislead the user; `>1` means it would
/// clobber duplicate siblings. `Some(..)` aborts the batch (the open tx rolls
/// back); `None` means the count is fine (exactly 1, or the edit is an Insert).
///
/// Note: sqlx negotiates `CLIENT_FOUND_ROWS` on MySQL (see sqlx-mysql
/// `connection::stream`), so `rows_affected()` reflects *matched* rows on all
/// four drivers — the `n == 0` / `n > 1` checks are reliable everywhere.
fn single_row_violation(edit: &Edit, idx: usize, n: u64, applied: u64) -> Option<EditResult> {
    if !expects_single_row(edit) {
        return None;
    }
    match n {
        0 => Some(no_match_edit_result(idx, applied)),
        1 => None,
        _ => Some(ambiguous_edit_result(idx, n, applied)),
    }
}

async fn lock_pg_sequences(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, schema: Option<&str>, table: &str) -> AppResult<Vec<(String,String)>> {
    let columns: Vec<String> = sqlx::query_scalar("SELECT column_name::text FROM information_schema.columns WHERE table_schema=COALESCE($1,current_schema()) AND table_name=$2 AND (is_identity='YES' OR column_default LIKE 'nextval(%')")
        .bind(schema).bind(table).fetch_all(&mut **tx).await?;
    let target = qualified(DriverKind::Postgres, schema, table);
    let mut sequences = Vec::new();
    for column in columns {
        let sequence: Option<String> = sqlx::query_scalar("SELECT pg_catalog.pg_get_serial_sequence($1,$2)").bind(&target).bind(&column).fetch_one(&mut **tx).await?;
        let sequence = sequence.ok_or_else(|| AppError::msg("an auto-increment column uses a shared or unowned sequence; synchronize it explicitly"))?;
        let increment: i64 = sqlx::query_scalar("SELECT seqincrement FROM pg_catalog.pg_sequence WHERE seqrelid=$1::regclass").bind(&sequence).fetch_one(&mut **tx).await?;
        if increment <= 0 { return Err(AppError::msg("descending PostgreSQL sequences need an explicit transfer plan")); }
        // A no-op ALTER holds PostgreSQL's sequence lock through commit, so
        // concurrent nextval() calls cannot race the counter alignment below.
        sqlx::query(&format!("ALTER SEQUENCE {sequence} INCREMENT BY {increment}")).execute(&mut **tx).await?;
        sequences.push((column, sequence));
    }
    Ok(sequences)
}

pub async fn apply_edits(pool: &DbPool, batch: &EditBatch) -> AppResult<EditResult> {
    apply_edits_internal(pool, batch, false).await
}
pub(crate) async fn apply_synced_edits(pool: &DbPool, batch: &EditBatch) -> AppResult<EditResult> { apply_edits_internal(pool, batch, true).await }
async fn apply_edits_internal(pool: &DbPool, batch: &EditBatch, synchronize_sequences: bool) -> AppResult<EditResult> {
    let driver = pool.driver();
    let mut applied = 0u64;
    let types = column_bind_types(pool, batch.schema.as_deref(), &batch.table).await?;

    match pool {
        DbPool::Redis(_) | DbPool::Iotdb(_) | DbPool::Mongo(_) => return crate::db::relational_only("Apply edits"),
        DbPool::Sqlite(p) => {
            let mut tx = p.begin().await?;
            for (idx, e) in batch.edits.iter().enumerate() {
                let (sql, binds) =
                    build_edit_sql(driver, batch.schema.as_deref(), &batch.table, e, Some(&types));
                let mut args = sqlx::sqlite::SqliteArguments::default();
                for b in &binds {
                    bind_sqlite(&mut args, b)?;
                }
                match sqlx::query_with(&sql, args).execute(&mut *tx).await {
                    Ok(r) => {
                        let n = r.rows_affected();
                        if let Some(res) = single_row_violation(e, idx, n, applied) {
                            // tx is dropped without commit → rollback.
                            return Ok(res);
                        }
                        applied += n;
                    }
                    Err(e) => {
                        return Ok(EditResult {
                            ok: false,
                            applied,
                            failed_at: Some(idx),
                            error: Some(e.to_string()),
                        });
                    }
                }
            }
            tx.commit().await?;
        }
        DbPool::Postgres(p) => {
            let mut tx = p.begin().await?;
            let sequences = if synchronize_sequences && batch.edits.iter().any(|edit| matches!(edit, Edit::Insert { .. })) { lock_pg_sequences(&mut tx, batch.schema.as_deref(), &batch.table).await? } else { vec![] };
            for (idx, e) in batch.edits.iter().enumerate() {
                let (sql, binds) = build_edit_sql_bulk(
                    driver,
                    batch.schema.as_deref(),
                    &batch.table,
                    e,
                    Some(&types),
                    synchronize_sequences,
                );
                let mut args = sqlx::postgres::PgArguments::default();
                for b in &binds {
                    bind_pg(&mut args, b)?;
                }
                match sqlx::query_with(&sql, args).execute(&mut *tx).await {
                    Ok(r) => {
                        let n = r.rows_affected();
                        if let Some(res) = single_row_violation(e, idx, n, applied) {
                            // tx is dropped without commit → rollback.
                            return Ok(res);
                        }
                        applied += n;
                    }
                    Err(e) => {
                        return Ok(EditResult {
                            ok: false,
                            applied,
                            failed_at: Some(idx),
                            error: Some(e.to_string()),
                        });
                    }
                }
            }
            for (column, sequence) in sequences {
                let target = qualified(DriverKind::Postgres, batch.schema.as_deref(), &batch.table);
                let maximum: Option<i64> = sqlx::query_scalar(&format!("SELECT MAX({})::bigint FROM {target}", quote_ident(DriverKind::Postgres, &column))).fetch_one(&mut *tx).await?;
                if let Some(maximum) = maximum {
                    let last: i64 = sqlx::query_scalar(&format!("SELECT last_value FROM {sequence}")).fetch_one(&mut *tx).await?;
                    if maximum >= last { sqlx::query("SELECT pg_catalog.setval($1::regclass, $2, true)").bind(&sequence).bind(maximum).execute(&mut *tx).await?; }
                }
            }
            tx.commit().await?;
        }
        DbPool::Mysql(p) => {
            let mut tx = p.begin().await?;
            for (idx, e) in batch.edits.iter().enumerate() {
                let (sql, binds) =
                    build_edit_sql(driver, batch.schema.as_deref(), &batch.table, e, Some(&types));
                let mut args = sqlx::mysql::MySqlArguments::default();
                for b in &binds {
                    bind_mysql(&mut args, b)?;
                }
                match sqlx::query_with(&sql, args).execute(&mut *tx).await {
                    Ok(r) => {
                        let n = r.rows_affected();
                        if let Some(res) = single_row_violation(e, idx, n, applied) {
                            // tx is dropped without commit → rollback.
                            return Ok(res);
                        }
                        applied += n;
                    }
                    Err(e) => {
                        return Ok(EditResult {
                            ok: false,
                            applied,
                            failed_at: Some(idx),
                            error: Some(e.to_string()),
                        });
                    }
                }
            }
            tx.commit().await?;
        }
    }

    Ok(EditResult {
        ok: true,
        applied,
        failed_at: None,
        error: None,
    })
}

pub fn preview_edit_sql(
    driver: DriverKind,
    schema: Option<&str>,
    table: &str,
    edit: &Edit,
) -> String {
    preview_edit_sql_typed(driver, schema, table, edit, None)
}

pub(crate) fn preview_edit_sql_typed(driver: DriverKind, schema: Option<&str>, table: &str, edit: &Edit, types: Option<&HashMap<String,String>>) -> String {
    build_edit_sql_impl(driver, schema, table, edit, false, |_ph_n, col, v| {
        match column_bind(v, col, types) {
            BindValue::Null => "NULL".into(),
            BindValue::Bool(b) => if b { "TRUE".to_string() } else { "FALSE".to_string() },
            BindValue::Int(v) => v.to_string(),
            BindValue::Float(v) => v.to_string(),
            BindValue::Str(s) => sql_string_literal(driver, &s),
            BindValue::Bytes(bytes) => {
                let hex = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
                match driver { DriverKind::Postgres => format!("decode('{hex}', 'hex')"), _ => format!("X'{hex}'") }
            }
            BindValue::Invalid(_) => "NULL /* invalid binary value */".to_owned(),
        }
    })
}

fn sql_string_literal(driver: DriverKind, s: &str) -> String {
    let mut t = s.replace('\'', "''");
    if driver == DriverKind::Mysql {
        t = t.replace('\\', "\\\\");
    }
    format!("'{t}'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::DriverKind;

    #[test]
    fn table_page_limit_is_bounded() {
        assert_eq!(bounded_table_limit(0), 1);
        assert_eq!(bounded_table_limit(100), 100);
        assert_eq!(bounded_table_limit(u32::MAX), MAX_TABLE_PAGE_SIZE);
    }

    #[test]
    fn quote_ident_mysql_uses_backticks_and_escapes() {
        assert_eq!(quote_ident(DriverKind::Mysql, "users"), "`users`");
        assert_eq!(quote_ident(DriverKind::Mysql, "we`ird"), "`we``ird`");
    }

    #[test]
    fn quote_ident_other_drivers_use_double_quotes_and_escape() {
        assert_eq!(quote_ident(DriverKind::Sqlite, "users"), "\"users\"");
        assert_eq!(quote_ident(DriverKind::Postgres, "users"), "\"users\"");
        assert_eq!(quote_ident(DriverKind::Sqlite, "we\"ird"), "\"we\"\"ird\"");
        assert_eq!(
            quote_ident(DriverKind::Postgres, "we\"ird"),
            "\"we\"\"ird\""
        );
    }

    #[test]
    fn placeholder_postgres_numbered() {
        assert_eq!(placeholder(DriverKind::Postgres, 1), "$1");
        assert_eq!(placeholder(DriverKind::Postgres, 5), "$5");
    }

    #[test]
    fn placeholder_sqlite_mysql_question_mark() {
        assert_eq!(placeholder(DriverKind::Sqlite, 1), "?");
        assert_eq!(placeholder(DriverKind::Sqlite, 9), "?");
        assert_eq!(placeholder(DriverKind::Mysql, 1), "?");
    }

    #[test]
    fn qualified_with_schema() {
        assert_eq!(
            qualified(DriverKind::Postgres, Some("public"), "users"),
            "\"public\".\"users\""
        );
        assert_eq!(
            qualified(DriverKind::Mysql, Some("db1"), "users"),
            "`db1`.`users`"
        );
    }

    #[test]
    fn drop_sql_table_and_view_quote_and_qualify() {
        assert_eq!(
            drop_sql(DriverKind::Postgres, Some("public"), "users", false),
            "DROP TABLE \"public\".\"users\""
        );
        assert_eq!(
            drop_sql(DriverKind::Postgres, Some("public"), "v_users", true),
            "DROP VIEW \"public\".\"v_users\""
        );
        assert_eq!(
            drop_sql(DriverKind::Sqlite, None, "users", false),
            "DROP TABLE \"users\""
        );
        assert_eq!(
            drop_sql(DriverKind::Mysql, Some("db1"), "ord`ers", false),
            "DROP TABLE `db1`.`ord``ers`"
        );
    }

    #[test]
    fn qualified_without_schema() {
        assert_eq!(
            qualified(DriverKind::Sqlite, None, "users"),
            "\"users\""
        );
        assert_eq!(
            qualified(DriverKind::Sqlite, Some(""), "users"),
            "\"users\""
        );
    }

    #[test]
    fn rename_sql_per_driver() {
        assert_eq!(
            rename_sql(DriverKind::Postgres, Some("public"), "users", "users2"),
            "ALTER TABLE \"public\".\"users\" RENAME TO \"users2\""
        );
        assert_eq!(
            rename_sql(DriverKind::Sqlite, None, "users", "users2"),
            "ALTER TABLE \"users\" RENAME TO \"users2\""
        );
        assert_eq!(
            rename_sql(DriverKind::Mysql, Some("db1"), "users", "users2"),
            "RENAME TABLE `db1`.`users` TO `db1`.`users2`"
        );
    }

    #[test]
    fn truncate_sql_per_driver() {
        assert_eq!(
            truncate_sql(DriverKind::Postgres, Some("public"), "users"),
            "TRUNCATE TABLE \"public\".\"users\""
        );
        assert_eq!(
            truncate_sql(DriverKind::Mysql, None, "users"),
            "TRUNCATE TABLE `users`"
        );
        // SQLite has no TRUNCATE.
        assert_eq!(
            truncate_sql(DriverKind::Sqlite, None, "users"),
            "DELETE FROM \"users\""
        );
    }

    #[test]
    fn copy_structure_sql_per_driver() {
        assert_eq!(
            copy_structure_sql(DriverKind::Postgres, Some("public"), "users", "users_copy"),
            "CREATE TABLE \"public\".\"users_copy\" (LIKE \"public\".\"users\" INCLUDING ALL)"
        );
        assert_eq!(
            copy_structure_sql(DriverKind::Mysql, None, "users", "users_copy"),
            "CREATE TABLE `users_copy` LIKE `users`"
        );
        assert_eq!(
            copy_structure_sql(DriverKind::Sqlite, None, "users", "users_copy"),
            "CREATE TABLE \"users_copy\" AS SELECT * FROM \"users\" WHERE 0"
        );
    }

    #[test]
    fn single_row_violation_classifies_affected_count() {
        let update = Edit::Update { pk: vec![], set: vec![] };
        let delete = Edit::Delete { pk: vec![] };
        let insert = Edit::Insert { values: vec![] };

        // Exactly one matched row → fine.
        assert!(single_row_violation(&update, 0, 1, 0).is_none());
        assert!(single_row_violation(&delete, 0, 1, 0).is_none());

        // Zero matched rows → surfaced as a stale-row error (not silent success).
        let zero = single_row_violation(&update, 2, 0, 5).expect("0 rows must abort");
        assert!(!zero.ok);
        assert_eq!(zero.applied, 5);
        assert_eq!(zero.failed_at, Some(2));
        assert!(zero.error.unwrap().contains("0 rows"));

        // More than one matched row → ambiguity guard.
        let many = single_row_violation(&delete, 0, 3, 0).expect(">1 row must abort");
        assert!(!many.ok);
        assert!(many.error.unwrap().contains("matched 3 rows"));

        // Inserts have no single-row expectation, even at 0 or many rows.
        assert!(single_row_violation(&insert, 0, 0, 0).is_none());
        assert!(single_row_violation(&insert, 0, 2, 0).is_none());
    }

    #[test]
    fn like_escape_protects_wildcards() {
        assert_eq!(like_escape(r"a%b_c\d"), r"a\%b\_c\\d");
    }

    #[test]
    fn build_where_eq_casts_to_text() {
        let w = build_where(
            DriverKind::Postgres,
            &[Filter {
                column: "id".into(),
                op: FilterOp::Eq,
                value: Some("12".into()),
            }],
            FilterLogic::And,
        )
        .unwrap();
        assert_eq!(w.sql, " WHERE CAST(\"id\" AS TEXT) = $1");
        assert_eq!(w.values, vec!["12"]);
    }

    #[test]
    fn build_where_numeric_compare_casts_placeholder() {
        let w = build_where(
            DriverKind::Postgres,
            &[Filter {
                column: "id".into(),
                op: FilterOp::Gt,
                value: Some("9".into()),
            }],
            FilterLogic::And,
        )
        .unwrap();
        assert_eq!(
            w.sql,
            " WHERE CASE WHEN CAST(\"id\" AS TEXT) ~ '^-?[0-9]+([.][0-9]+)?$' \
             THEN CAST(CAST(\"id\" AS TEXT) AS DOUBLE PRECISION) END > \
             CAST($1 AS DOUBLE PRECISION)"
        );
    }

    #[test]
    fn build_where_mysql_like_escapes_backslash_for_the_parser() {
        let w = build_where(
            DriverKind::Mysql,
            &[Filter {
                column: "name".into(),
                op: FilterOp::Contains,
                value: Some("50%".into()),
            }],
            FilterLogic::And,
        )
        .unwrap();
        assert_eq!(
            w.sql,
            " WHERE CAST(`name` AS CHAR) LIKE ? ESCAPE '\\\\'"
        );
    }

    #[test]
    fn preview_sql_mysql_doubles_backslashes() {
        let sql = preview_edit_sql(
            DriverKind::Mysql,
            None,
            "t",
            &Edit::Insert {
                values: vec![("p".into(), serde_json::Value::String(r"C:\name".into()))],
            },
        );
        assert!(sql.contains(r"'C:\\name'"), "{sql}");
    }

    #[test]
    fn build_where_contains_escapes_like_metachars() {
        let w = build_where(
            DriverKind::Sqlite,
            &[Filter {
                column: "name".into(),
                op: FilterOp::Contains,
                value: Some("a%b".into()),
            }],
            FilterLogic::And,
        )
        .unwrap();
        assert!(w.sql.contains("LIKE ? ESCAPE '\\'"));
        assert_eq!(w.values, vec![r"%a\%b%"]);
    }

    #[test]
    fn build_where_supports_not_contains_in_not_in_and_or_logic() {
        let w = build_where(
            DriverKind::Postgres,
            &[
                Filter {
                    column: "status".into(),
                    op: FilterOp::In,
                    value: Some("open, pending, closed".into()),
                },
                Filter {
                    column: "note".into(),
                    op: FilterOp::NotContains,
                    value: Some("100%".into()),
                },
            ],
            FilterLogic::Or,
        )
        .unwrap();
        assert_eq!(
            w.sql,
            " WHERE CAST(\"status\" AS TEXT) IN ($1, $2, $3) OR CAST(\"note\" AS TEXT) NOT LIKE $4 ESCAPE '\\'"
        );
        assert_eq!(w.values, vec!["open", "pending", "closed", r"%100\%%"]);

        let not_in = build_where(
            DriverKind::Mysql,
            &[Filter {
                column: "code".into(),
                op: FilterOp::NotIn,
                value: Some("a,b".into()),
            }],
            FilterLogic::And,
        )
        .unwrap();
        assert_eq!(not_in.sql, " WHERE CAST(`code` AS CHAR) NOT IN (?, ?)");
        assert_eq!(not_in.values, vec!["a", "b"]);

        assert!(build_where(
            DriverKind::Sqlite,
            &[Filter {
                column: "code".into(),
                op: FilterOp::In,
                value: Some(" , ".into()),
            }],
            FilterLogic::And,
        )
        .is_err());
    }

    #[test]
    fn looks_numeric_rejects_non_finite_floats() {
        assert!(looks_numeric("42"));
        assert!(looks_numeric(" -3.14 "));
        assert!(!looks_numeric("NaN"));
        assert!(!looks_numeric("inf"));
        assert!(!looks_numeric("-infinity"));
    }

    #[test]
    fn column_bind_serializes_jsonb_scalars_as_text() {
        let mut types = HashMap::new();
        types.insert("payload".into(), "jsonb".into());
        assert!(matches!(
            column_bind(&serde_json::json!(true), "payload", Some(&types)),
            BindValue::Str(ref s) if s == "true"
        ));
        assert!(matches!(
            column_bind(&serde_json::json!(42), "payload", Some(&types)),
            BindValue::Str(ref s) if s == "42"
        ));
        assert!(matches!(
            column_bind(&serde_json::Value::Null, "payload", Some(&types)),
            BindValue::Null
        ));
        assert!(matches!(
            column_bind(&serde_json::json!({"$binary": "AA=="}), "payload", Some(&types)),
            BindValue::Str(ref s) if s.contains("$binary")
        ));
    }

    #[tokio::test]
    async fn readonly_where_raw_rejects_multi_statement_payloads() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE t (id INTEGER PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO t VALUES (1)").execute(&pool).await.unwrap();
        let db = DbPool::Sqlite(pool);
        let q = TableQuery {
            schema: None,
            table: "t".into(),
            limit: 10,
            offset: 0,
            order_by: None,
            order_by_multi: vec![],
            filters: vec![],
            filter_logic: FilterLogic::And,
            where_raw: Some("1=1; DELETE FROM t".into()),
        };
        assert!(fetch_readonly(&db, &q).await.is_err());
        assert!(count_readonly(&db, &q).await.is_err());

        let ok_q = TableQuery {
            where_raw: Some("id = 1".into()),
            ..q
        };
        assert_eq!(count_readonly(&db, &ok_q).await.unwrap(), 1);
        assert_eq!(fetch_readonly(&db, &ok_q).await.unwrap().rows.len(), 1);
    }
}
