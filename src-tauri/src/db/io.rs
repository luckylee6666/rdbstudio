use crate::db::data::{self, quote_ident, TableQuery};
use crate::db::exec::QueryResult;
use crate::db::pool::DbPool;
use crate::error::{AppError, AppResult};
use crate::model::DriverKind;
use serde::{Deserialize, Serialize};
use sqlx::Arguments;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// Preview is deliberately small even when callers pass an untrusted limit.
pub const MAX_CSV_PREVIEW_ROWS: usize = 100;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Csv,
    Json,
    Sql,
    Xlsx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MaskKind {
    Email,
    Phone,
    Name,
    Partial,
    Redact,
    Null,
    Hash,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExportOptions {
    pub format: ExportFormat,
    pub path: String,
    #[serde(default = "default_delim")]
    pub delimiter: char,
    #[serde(default = "default_true")]
    pub include_header: bool,
    #[serde(default)]
    pub quote_all: bool,
    #[serde(default = "default_batch")]
    pub batch_size: u32,
    /// SQL format only: prepend the table's CREATE TABLE DDL so the file is a
    /// self-contained dump rather than bare INSERTs. Ignored for CSV/JSON.
    #[serde(default)]
    pub include_ddl: bool,
    /// SQL format only: include INSERT statements. Set this to false while
    /// `include_ddl` is true for a structure-only export.
    #[serde(default = "default_true")]
    pub include_data: bool,
    /// Optional per-column masking rules applied before writing CSV, JSON, or
    /// SQL INSERT values.
    #[serde(default)]
    pub column_masks: HashMap<String, MaskKind>,
}

fn default_delim() -> char {
    ','
}
fn default_true() -> bool {
    true
}
fn default_batch() -> u32 {
    5000
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportReport {
    pub rows_written: u64,
    pub bytes: u64,
    pub elapsed_ms: u64,
}

fn ascii_csv_delimiter(delimiter: char) -> AppResult<u8> {
    if delimiter.is_ascii() && !matches!(delimiter, '\r' | '\n' | '"') {
        Ok(delimiter as u8)
    } else {
        Err(AppError::msg(
            "CSV delimiter must be a single ASCII character (not quote or newline)",
        ))
    }
}

pub async fn export_table(
    pool: &DbPool,
    schema: Option<&str>,
    table: &str,
    opts: &ExportOptions,
) -> AppResult<ExportReport> {
    let start = std::time::Instant::now();

    if matches!(opts.format, ExportFormat::Csv) {
        let _ = ascii_csv_delimiter(opts.delimiter)?;
    }

    if matches!(opts.format, ExportFormat::Sql) && !opts.include_ddl && !opts.include_data {
        return Err(AppError::msg(
            "SQL export must include table structure, data, or both",
        ));
    }

    // Fetch requested DDL before truncating the destination. In particular, a
    // structure-only failure must not leave an empty file reported as success.
    let ddl = if matches!(opts.format, ExportFormat::Sql) && opts.include_ddl {
        Some(crate::db::design::ddl(pool, schema, table).await?)
    } else {
        None
    };

    // Never write directly to the selected path: a query or disk error must
    // preserve an existing export. This also keeps a SQLite source database
    // from being truncated if a user accidentally chooses it as the target.
    let destination = export_destination(pool, Path::new(&opts.path)).await?;
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::msg("export path has no parent directory"))?;
    let staged = tempfile::Builder::new()
        .prefix(".rdbstudio-export-")
        .tempfile_in(parent)?;
    let file = staged.reopen()?;
    let mut w = BufWriter::new(file);

    let mut offset: u32 = 0;
    let batch_size = data::bounded_table_limit(opts.batch_size);
    let mut rows: u64 = 0;
    let mut first = true;

    if let Some(ddl) = ddl {
        let ddl = ddl.trim_end();
        w.write_all(ddl.as_bytes())?;
        if !ddl.ends_with(';') {
            w.write_all(b";")?;
        }
        w.write_all(b"\n\n")?;
    }

    // Deterministic paging: without a stable ORDER BY, LIMIT/OFFSET batches
    // can overlap or skip rows mid-export. Order by every PK column (a
    // composite key ordered by its first column alone still has ties that
    // can shuffle between pages); a table without a PK keeps the old
    // best-effort scan.
    let order_by = crate::db::meta::list_columns(pool, schema, table)
        .await
        .ok()
        .map(|cols| {
            cols.into_iter()
                .filter(|c| c.is_primary_key)
                .map(|c| data::OrderBy {
                    column: c.name,
                    direction: data::SortDir::Asc,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    if matches!(opts.format, ExportFormat::Xlsx) {
        drop(w);
        let mut xlsx = crate::db::xlsx_writer::XlsxSheetWriter::new(table, opts.include_header);
        loop {
            let q = TableQuery {
                schema: schema.map(String::from),
                table: table.to_string(),
                limit: batch_size,
                offset,
                order_by: None,
                order_by_multi: order_by.clone(),
                filters: vec![],
                filter_logic: data::FilterLogic::And,
                where_raw: None,
            };
            let r = data::fetch(pool, &q).await?;
            if first && !r.columns.is_empty() {
                let headers: Vec<String> = r.columns.iter().map(|c| c.name.clone()).collect();
                xlsx.write_header(&headers);
                first = false;
            }
            if r.rows.is_empty() {
                break;
            }
            let col_masks: Vec<Option<MaskKind>> = r
                .columns
                .iter()
                .map(|c| opts.column_masks.get(&c.name).copied())
                .collect();
            for row in &r.rows {
                let masked: Vec<serde_json::Value> = row
                    .iter()
                    .enumerate()
                    .map(|(idx, v)| match col_masks.get(idx).copied().flatten() {
                        Some(mask) => apply_mask(v, mask),
                        None => v.clone(),
                    })
                    .collect();
                xlsx.write_row(&masked);
            }
            rows += r.rows.len() as u64;
            if r.rows.len() < batch_size as usize {
                break;
            }
            offset = offset
                .checked_add(batch_size)
                .ok_or_else(|| AppError::msg("export offset exceeds supported range"))?;
        }
        let out_file = xlsx.finish(staged.reopen()?)?;
        out_file.sync_all()?;
        drop(out_file);
        let size = staged.as_file().metadata()?.len();
        staged
            .persist(&destination)
            .map_err(|error| AppError::msg(format!("failed to save export: {}", error.error)))?;
        return Ok(ExportReport {
            rows_written: rows,
            bytes: size,
            elapsed_ms: start.elapsed().as_millis() as u64,
        });
    }

    if !matches!(opts.format, ExportFormat::Sql) || opts.include_data {
        if let ExportFormat::Json = opts.format {
            w.write_all(b"[\n")?
        }

        loop {
            let q = TableQuery {
                schema: schema.map(String::from),
                table: table.to_string(),
                limit: batch_size,
                offset,
                order_by: None,
                order_by_multi: order_by.clone(),
                filters: vec![],
                filter_logic: data::FilterLogic::And,
                where_raw: None,
            };
            let r = data::fetch(pool, &q).await?;
            if first && !r.columns.is_empty() {
                write_header(&mut w, &r, opts)?;
                first = false;
            }
            if r.rows.is_empty() {
                break;
            }
            write_rows(&mut w, &r, opts, rows, schema, table, pool.driver())?;
            rows += r.rows.len() as u64;
            if r.rows.len() < batch_size as usize {
                break;
            }
            offset = offset
                .checked_add(batch_size)
                .ok_or_else(|| AppError::msg("export offset exceeds supported range"))?;
        }

        if let ExportFormat::Json = opts.format {
            w.write_all(b"\n]\n")?
        }
    }

    w.flush()?;
    w.get_ref().sync_all()?;
    drop(w);
    let size = staged.as_file().metadata()?.len();
    staged
        .persist(&destination)
        .map_err(|error| AppError::msg(format!("failed to save export: {}", error.error)))?;
    Ok(ExportReport {
        rows_written: rows,
        bytes: size,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

/// Resolve a destination even when the file does not exist yet. Existing
/// targets are canonicalized so a symlink cannot bypass SQLite source checks.
fn resolved_export_destination(path: &Path) -> AppResult<PathBuf> {
    if path.exists() {
        return Ok(path.canonicalize()?);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(parent.canonicalize()?.join(
        path.file_name()
            .ok_or_else(|| AppError::msg("export path has no file name"))?,
    ))
}

pub fn export_result_xlsx(
    path: &str,
    sheet_name: &str,
    columns: &[String],
    rows: &[Vec<serde_json::Value>],
) -> AppResult<ExportReport> {
    let start = std::time::Instant::now();
    let destination = resolved_export_destination(Path::new(path))?;
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::msg("export path has no parent directory"))?;
    let staged = tempfile::Builder::new()
        .prefix(".rdbstudio-result-xlsx-")
        .tempfile_in(parent)?;
    let mut xlsx = crate::db::xlsx_writer::XlsxSheetWriter::new(sheet_name, true);
    xlsx.write_header(columns);
    for row in rows {
        xlsx.write_row(row);
    }
    let out_file = xlsx.finish(staged.reopen()?)?;
    out_file.sync_all()?;
    drop(out_file);
    let size = staged.as_file().metadata()?.len();
    staged
        .persist(&destination)
        .map_err(|error| AppError::msg(format!("failed to save export: {}", error.error)))?;
    Ok(ExportReport {
        rows_written: rows.len() as u64,
        bytes: size,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

pub(crate) async fn export_destination(pool: &DbPool, path: &Path) -> AppResult<PathBuf> {
    let destination = resolved_export_destination(path)?;
    let DbPool::Sqlite(sqlite) = pool else {
        return Ok(destination);
    };

    let databases: Vec<(i64, String, String)> = sqlx::query_as("PRAGMA database_list")
        .fetch_all(sqlite)
        .await?;
    for (_, _, file) in databases {
        if file.is_empty() {
            continue;
        }
        let source = Path::new(&file).canonicalize()?;
        let mut protected = vec![source];
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = protected[0].as_os_str().to_os_string();
            sidecar.push(suffix);
            protected.push(PathBuf::from(sidecar));
        }
        if protected.contains(&destination) {
            return Err(AppError::msg(
                "export destination must not overwrite an open SQLite database or its journal",
            ));
        }
        #[cfg(unix)]
        if let (Ok(source_meta), Ok(destination_meta)) = (
            std::fs::metadata(&protected[0]),
            std::fs::metadata(&destination),
        ) {
            use std::os::unix::fs::MetadataExt;
            if source_meta.dev() == destination_meta.dev()
                && source_meta.ino() == destination_meta.ino()
            {
                return Err(AppError::msg(
                    "export destination must not overwrite an open SQLite database or its journal",
                ));
            }
        }
    }
    Ok(destination)
}

fn write_header(w: &mut BufWriter<File>, r: &QueryResult, opts: &ExportOptions) -> AppResult<()> {
    if !opts.include_header {
        return Ok(());
    }
    if let ExportFormat::Csv = opts.format {
        let line = r
            .columns
            .iter()
            .map(|c| csv_escape(&c.name, opts.delimiter, opts.quote_all))
            .collect::<Vec<_>>()
            .join(&opts.delimiter.to_string());
        w.write_all(line.as_bytes())?;
        w.write_all(b"\n")?;
    }
    Ok(())
}

fn write_rows(
    w: &mut BufWriter<File>,
    r: &QueryResult,
    opts: &ExportOptions,
    prior_rows: u64,
    schema: Option<&str>,
    table: &str,
    driver: DriverKind,
) -> AppResult<()> {
    let col_masks: Vec<Option<MaskKind>> = r
        .columns
        .iter()
        .map(|c| opts.column_masks.get(&c.name).copied())
        .collect();
    let masked_cell = |idx: usize, v: &serde_json::Value| -> serde_json::Value {
        match col_masks.get(idx).copied().flatten() {
            Some(mask) => apply_mask(v, mask),
            None => v.clone(),
        }
    };

    match opts.format {
        ExportFormat::Csv => {
            for row in &r.rows {
                let parts: Vec<String> = row
                    .iter()
                    .enumerate()
                    .map(|(idx, v)| {
                        let cell = masked_cell(idx, v);
                        csv_val(&cell, opts.delimiter, opts.quote_all)
                    })
                    .collect();
                w.write_all(parts.join(&opts.delimiter.to_string()).as_bytes())?;
                w.write_all(b"\n")?;
            }
        }
        ExportFormat::Json => {
            for (i, row) in r.rows.iter().enumerate() {
                if prior_rows + (i as u64) > 0 {
                    w.write_all(b",\n")?;
                }
                let obj: serde_json::Map<String, serde_json::Value> = r
                    .columns
                    .iter()
                    .zip(row.iter())
                    .enumerate()
                    .map(|(idx, (c, v))| (c.name.clone(), masked_cell(idx, v)))
                    .collect();
                let s = serde_json::to_string(&serde_json::Value::Object(obj))?;
                w.write_all(s.as_bytes())?;
            }
        }
        ExportFormat::Sql => {
            if r.columns.is_empty() {
                return Ok(());
            }
            // Quote identifiers in the source pool's dialect (MySQL → backticks,
            // PG/SQLite → double quotes) so a MySQL dump round-trips and its
            // INSERTs match the backtick-quoted CREATE TABLE prepended above.
            let target = match schema {
                Some(s) if !s.is_empty() => format!(
                    "{}.{}",
                    quote_ident(driver, s),
                    quote_ident(driver, table)
                ),
                _ => quote_ident(driver, table),
            };
            let col_list = r
                .columns
                .iter()
                .map(|c| quote_ident(driver, &c.name))
                .collect::<Vec<_>>()
                .join(", ");
            let binary_cols: Vec<bool> = r
                .columns
                .iter()
                .enumerate()
                .map(|(idx, c)| {
                    col_masks.get(idx).copied().flatten().is_none()
                        && is_binary_column_type(&c.data_type)
                })
                .collect();
            for row in &r.rows {
                let vals = row
                    .iter()
                    .enumerate()
                    .map(|(idx, v)| {
                        let cell = masked_cell(idx, v);
                        sql_literal_typed(&cell, driver, binary_cols.get(idx).copied().unwrap_or(false))
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let line = format!("INSERT INTO {} ({}) VALUES ({});\n", target, col_list, vals);
                w.write_all(line.as_bytes())?;
            }
        }
        ExportFormat::Xlsx => {
            unreachable!("Xlsx exports are written by XlsxSheetWriter before write_rows")
        }
    }
    Ok(())
}

pub fn apply_mask(v: &serde_json::Value, mask: MaskKind) -> serde_json::Value {
    if v.is_null() {
        return serde_json::Value::Null;
    }
    match mask {
        MaskKind::Null => serde_json::Value::Null,
        MaskKind::Redact => serde_json::Value::String("[REDACTED]".into()),
        MaskKind::Email | MaskKind::Phone | MaskKind::Name | MaskKind::Partial | MaskKind::Hash => {
            let raw = match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Bool(b) => {
                    if *b {
                        "true".into()
                    } else {
                        "false".into()
                    }
                }
                other => other.to_string(),
            };
            if raw.is_empty() {
                return serde_json::Value::String(String::new());
            }
            let masked = match mask {
                MaskKind::Email => mask_email(&raw),
                MaskKind::Phone => mask_phone(&raw),
                MaskKind::Name => mask_name(&raw),
                MaskKind::Partial => mask_partial(&raw),
                MaskKind::Hash => mask_hash(&raw),
                _ => unreachable!(),
            };
            serde_json::Value::String(masked)
        }
    }
}

fn mask_email(s: &str) -> String {
    if let Some((local, domain)) = s.split_once('@') {
        if let Some(first) = local.chars().next() {
            if !domain.is_empty() {
                return format!("{first}***@{domain}");
            }
        }
    }
    mask_partial(s)
}

fn mask_phone(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() >= 7 {
        let prefix: String = chars[..3].iter().collect();
        let suffix: String = chars[chars.len() - 4..].iter().collect();
        format!("{prefix}****{suffix}")
    } else {
        mask_partial(s)
    }
}

fn mask_name(s: &str) -> String {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let stars = chars.count().clamp(1, 3);
    format!("{}{}", first, "*".repeat(stars))
}

fn mask_partial(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    match chars.len() {
        0 => String::new(),
        1 | 2 => format!("{}***", chars[0]),
        n => format!("{}****{}", chars[0], chars[n - 1]),
    }
}

fn mask_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("mask_{h:016x}")
}

fn csv_val(v: &serde_json::Value, delim: char, quote_all: bool) -> String {
    match v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => csv_escape(s, delim, quote_all),
        serde_json::Value::Bool(b) => csv_escape(if *b { "true" } else { "false" }, delim, quote_all),
        other => csv_escape(&other.to_string(), delim, quote_all),
    }
}

fn csv_escape(s: &str, delim: char, quote_all: bool) -> String {
    let needs_quote = quote_all
        || s.contains(delim)
        || s.contains('"')
        || s.contains('\n')
        || s.contains('\r');
    if needs_quote {
        let escaped = s.replace('"', "\"\"");
        format!("\"{}\"", escaped)
    } else {
        s.to_string()
    }
}

fn is_binary_column_type(data_type: &str) -> bool {
    let ty = data_type.trim().to_ascii_lowercase();
    ty == "bytea" || ty.contains("blob") || ty.contains("binary")
}

fn hex_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
fn sql_literal(v: &serde_json::Value, driver: DriverKind) -> String {
    sql_literal_typed(v, driver, false)
}

fn sql_literal_typed(v: &serde_json::Value, driver: DriverKind, is_binary: bool) -> String {
    if is_binary {
        if let serde_json::Value::String(b64) = v {
            use base64::Engine as _;
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                return match driver {
                    DriverKind::Postgres => {
                        format!("decode('{}', 'base64')", b64.replace('\'', "''"))
                    }
                    DriverKind::Sqlite | DriverKind::Mysql => {
                        format!("X'{}'", hex_upper(&bytes))
                    }
                    _ => format!("X'{}'", hex_upper(&bytes)),
                };
            }
        }
    }
    match v {
        serde_json::Value::Null => "NULL".into(),
        serde_json::Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => {
            let mut t = s.replace('\'', "''");
            if driver == DriverKind::Mysql {
                t = t.replace('\\', "\\\\");
            }
            format!("'{t}'")
        }
        other => {
            let mut t = other.to_string().replace('\'', "''");
            if driver == DriverKind::Mysql {
                t = t.replace('\\', "\\\\");
            }
            format!("'{t}'")
        }
    }
}

// ----- Import CSV -----

#[derive(Debug, Clone, Deserialize)]
pub enum ImportMode {
    #[serde(rename = "append")]
    Append,
    #[serde(rename = "truncate_insert")]
    TruncateInsert,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImportCsvOptions {
    pub path: String,
    pub schema: Option<String>,
    pub table: String,
    #[serde(default = "default_delim")]
    pub delimiter: char,
    #[serde(default = "default_true")]
    pub has_header: bool,
    pub mode: ImportMode,
    /// Optional mapping: index in CSV row -> target column name.
    /// If omitted, headers (if present) are matched to columns by name.
    /// If no headers AND no mapping, columns are used in order.
    #[serde(default)]
    pub column_map: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportReport {
    pub rows_read: u64,
    pub rows_inserted: u64,
    pub errors: Vec<String>,
    pub elapsed_ms: u64,
}

pub async fn import_csv(
    pool: &DbPool,
    opts: &ImportCsvOptions,
) -> AppResult<ImportReport> {
    let driver = pool.driver();
    let start = std::time::Instant::now();
    let target = match opts.schema.as_deref() {
        Some(s) if !s.is_empty() => format!(
            "{}.{}",
            quote_ident(driver, s),
            quote_ident(driver, &opts.table)
        ),
        _ => quote_ident(driver, &opts.table),
    };

    let delimiter = ascii_csv_delimiter(opts.delimiter)?;
    let mut rdr = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(opts.has_header)
        .flexible(true)
        .from_path(Path::new(&opts.path))?;

    let (columns, source_indices): (Vec<String>, Vec<usize>) = if let Some(m) = &opts.column_map {
        let mut seen = HashSet::new();
        let mut columns = Vec::new();
        let mut source_indices = Vec::new();
        for (index, target) in m.iter().enumerate() {
            // The import dialog represents "skip this CSV column" as an empty
            // target. Keep the original source index for every retained field.
            if target.is_empty() {
                continue;
            }
            if !seen.insert(target.clone()) {
                return Err(AppError::msg(format!(
                    "target column is mapped more than once: {}",
                    target
                )));
            }
            columns.push(target.clone());
            source_indices.push(index);
        }
        (columns, source_indices)
    } else if opts.has_header {
        let columns: Vec<String> = rdr.headers()?.iter().map(|s| s.to_string()).collect();
        let source_indices = (0..columns.len()).collect();
        (columns, source_indices)
    } else {
        return Err(AppError::msg(
            "CSV has no headers and no column_map provided",
        ));
    };
    if columns.is_empty() {
        return Err(AppError::msg("no target columns"));
    }

    let col_list = columns
        .iter()
        .map(|c| quote_ident(driver, c))
        .collect::<Vec<_>>()
        .join(", ");
    // PostgreSQL binds are typed: a `String` parameter is declared TEXT, and
    // assigning TEXT to an integer/date/uuid column raises 42804. Import needs
    // the same per-column casts the grid editor uses.
    let pg_types = match pool {
        DbPool::Postgres(p) => {
            Some(crate::db::data::pg_column_types(p, opts.schema.as_deref(), &opts.table).await?)
        }
        _ => None,
    };
    let pg_casts: Option<Vec<String>> = pg_types.as_ref().map(|m| {
        columns
            .iter()
            .map(|c| m.get(c).cloned().unwrap_or_default())
            .collect()
    });
    let placeholders = columns
        .iter()
        .enumerate()
        .map(|(idx, col)| match driver {
            DriverKind::Postgres => {
                let ph = format!("${}", idx + 1);
                match pg_types.as_ref().and_then(|m| m.get(col)) {
                    Some(ty) => format!("CAST({ph} AS {ty})"),
                    None => ph,
                }
            }
            _ => "?".into(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let insert_sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        target, col_list, placeholders
    );

    // Multi-row VALUES batching: hundreds of rows per INSERT instead of one
    // round-trip per row. The bind budget stays under SQLite's classic
    // 999-parameter limit, the lowest across our drivers.
    let rows_per_batch = (900 / columns.len()).max(1);

    let mut rows_read: u64 = 0;
    let mut rows_inserted: u64 = 0;
    let mut errors: Vec<String> = Vec::new();

    match pool {
        DbPool::Redis(_) | DbPool::Iotdb(_) | DbPool::Mongo(_) => return crate::db::relational_only("Import CSV"),
        DbPool::Sqlite(p) => {
            let mut tx = p.begin().await?;
            if matches!(opts.mode, ImportMode::TruncateInsert) {
                sqlx::query(&format!("DELETE FROM {}", target))
                    .execute(&mut *tx)
                    .await?;
            }
            let full_sql =
                multi_insert_sql(&target, &col_list, columns.len(), rows_per_batch, driver, pg_casts.as_deref());
            let mut batch: Vec<csv::StringRecord> = Vec::with_capacity(rows_per_batch);
            let mut first_row: u64 = 0;
            for result in rdr.records() {
                rows_read += 1;
                let rec = match result {
                    Ok(r) => r,
                    Err(e) => {
                        errors.push(format!("row {}: {}", rows_read, e));
                        continue;
                    }
                };
                if batch.is_empty() {
                    first_row = rows_read;
                }
                batch.push(project_csv_record(&rec, &source_indices));
                if batch.len() >= rows_per_batch {
                    flush_batch_sqlite(
                        &mut tx,
                        &full_sql,
                        &insert_sql,
                        columns.len(),
                        &batch,
                        first_row,
                        &mut rows_inserted,
                        &mut errors,
                    )
                    .await?;
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                let tail_sql =
                    multi_insert_sql(&target, &col_list, columns.len(), batch.len(), driver, pg_casts.as_deref());
                flush_batch_sqlite(
                    &mut tx,
                    &tail_sql,
                    &insert_sql,
                    columns.len(),
                    &batch,
                    first_row,
                    &mut rows_inserted,
                    &mut errors,
                )
                .await?;
            }
            tx.commit().await?;
        }
        DbPool::Postgres(p) => {
            let mut tx = p.begin().await?;
            if matches!(opts.mode, ImportMode::TruncateInsert) {
                sqlx::query(&format!("TRUNCATE TABLE {}", target))
                    .execute(&mut *tx)
                    .await?;
            }
            let full_sql =
                multi_insert_sql(&target, &col_list, columns.len(), rows_per_batch, driver, pg_casts.as_deref());
            let mut batch: Vec<csv::StringRecord> = Vec::with_capacity(rows_per_batch);
            let mut first_row: u64 = 0;
            for result in rdr.records() {
                rows_read += 1;
                let rec = match result {
                    Ok(r) => r,
                    Err(e) => {
                        errors.push(format!("row {}: {}", rows_read, e));
                        continue;
                    }
                };
                if batch.is_empty() {
                    first_row = rows_read;
                }
                batch.push(project_csv_record(&rec, &source_indices));
                if batch.len() >= rows_per_batch {
                    flush_batch_pg(
                        &mut tx,
                        &full_sql,
                        &insert_sql,
                        columns.len(),
                        &batch,
                        first_row,
                        &mut rows_inserted,
                        &mut errors,
                    )
                    .await?;
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                let tail_sql =
                    multi_insert_sql(&target, &col_list, columns.len(), batch.len(), driver, pg_casts.as_deref());
                flush_batch_pg(
                    &mut tx,
                    &tail_sql,
                    &insert_sql,
                    columns.len(),
                    &batch,
                    first_row,
                    &mut rows_inserted,
                    &mut errors,
                )
                .await?;
            }
            tx.commit().await?;
        }
        DbPool::Mysql(p) => {
            let mut tx = p.begin().await?;
            if matches!(opts.mode, ImportMode::TruncateInsert) {
                // MySQL TRUNCATE implicitly commits, so a later CSV/connection
                // failure could permanently empty the table despite rollback.
                sqlx::query(&clear_table_sql(driver, &target))
                    .execute(&mut *tx)
                    .await?;
            }
            let full_sql =
                multi_insert_sql(&target, &col_list, columns.len(), rows_per_batch, driver, pg_casts.as_deref());
            let mut batch: Vec<csv::StringRecord> = Vec::with_capacity(rows_per_batch);
            let mut first_row: u64 = 0;
            for result in rdr.records() {
                rows_read += 1;
                let rec = match result {
                    Ok(r) => r,
                    Err(e) => {
                        errors.push(format!("row {}: {}", rows_read, e));
                        continue;
                    }
                };
                if batch.is_empty() {
                    first_row = rows_read;
                }
                batch.push(project_csv_record(&rec, &source_indices));
                if batch.len() >= rows_per_batch {
                    flush_batch_mysql(
                        &mut tx,
                        &full_sql,
                        &insert_sql,
                        columns.len(),
                        &batch,
                        first_row,
                        &mut rows_inserted,
                        &mut errors,
                    )
                    .await?;
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                let tail_sql =
                    multi_insert_sql(&target, &col_list, columns.len(), batch.len(), driver, pg_casts.as_deref());
                flush_batch_mysql(
                    &mut tx,
                    &tail_sql,
                    &insert_sql,
                    columns.len(),
                    &batch,
                    first_row,
                    &mut rows_inserted,
                    &mut errors,
                )
                .await?;
            }
            tx.commit().await?;
        }
    }

    Ok(ImportReport {
        rows_read,
        rows_inserted,
        errors,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

fn project_csv_record(record: &csv::StringRecord, source_indices: &[usize]) -> csv::StringRecord {
    let mut projected = csv::StringRecord::new();
    for index in source_indices {
        projected.push_field(record.get(*index).unwrap_or(""));
    }
    projected
}

fn clear_table_sql(driver: DriverKind, target: &str) -> String {
    match driver {
        DriverKind::Postgres => format!("TRUNCATE TABLE {}", target),
        // SQLite has no TRUNCATE. MySQL's TRUNCATE is DDL and implicitly
        // commits, so DELETE is required to preserve import rollback safety.
        DriverKind::Sqlite | DriverKind::Mysql => format!("DELETE FROM {}", target),
        DriverKind::Redis | DriverKind::Iotdb | DriverKind::Mongodb => String::new(),
    }
}

/// Build a multi-row `INSERT INTO t (cols) VALUES (...), (...)` statement with
/// driver-appropriate placeholders (numbered for PG, `?` elsewhere). For PG,
/// each placeholder can carry an explicit `CAST(... AS type)` so text binds
/// reach non-text columns.
pub(crate) fn multi_insert_sql(
    target: &str,
    col_list: &str,
    ncols: usize,
    nrows: usize,
    driver: DriverKind,
    pg_casts: Option<&[String]>,
) -> String {
    let mut s = format!("INSERT INTO {} ({}) VALUES ", target, col_list);
    for r in 0..nrows {
        if r > 0 {
            s.push_str(", ");
        }
        s.push('(');
        for c in 0..ncols {
            if c > 0 {
                s.push_str(", ");
            }
            match driver {
                DriverKind::Postgres => {
                    let ph = format!("${}", r * ncols + c + 1);
                    match pg_casts
                        .and_then(|cs| cs.get(c))
                        .filter(|t| !t.is_empty())
                    {
                        Some(ty) => s.push_str(&format!("CAST({ph} AS {ty})")),
                        None => s.push_str(&ph),
                    }
                }
                _ => s.push('?'),
            }
        }
        s.push(')');
    }
    s
}

// Insert a batch with one multi-row INSERT; if the batch fails, roll it back
// to a savepoint and replay row-by-row so per-row errors stay precise and the
// good rows still land. Row-level savepoints keep a bad row from aborting the
// surrounding transaction (Postgres in particular poisons the tx otherwise).
macro_rules! flush_batch_impl {
    ($fn_name:ident, $db:ty, $args:ty) => {
        #[allow(clippy::too_many_arguments)]
        async fn $fn_name(
            tx: &mut sqlx::Transaction<'_, $db>,
            batch_sql: &str,
            single_sql: &str,
            ncols: usize,
            batch: &[csv::StringRecord],
            first_row: u64,
            rows_inserted: &mut u64,
            errors: &mut Vec<String>,
        ) -> AppResult<()> {
            let mut args = <$args>::default();
            for rec in batch {
                for i in 0..ncols {
                    let v = rec.get(i).unwrap_or("");
                    let bind: Option<String> = if v.is_empty() { None } else { Some(v.into()) };
                    args.add(bind).map_err(|e| AppError::msg(e.to_string()))?;
                }
            }
            sqlx::query("SAVEPOINT rdb_csv_batch")
                .execute(&mut **tx)
                .await?;
            match sqlx::query_with(batch_sql, args).execute(&mut **tx).await {
                Ok(r) => {
                    *rows_inserted += r.rows_affected();
                    sqlx::query("RELEASE SAVEPOINT rdb_csv_batch")
                        .execute(&mut **tx)
                        .await?;
                }
                Err(_) => {
                    sqlx::query("ROLLBACK TO SAVEPOINT rdb_csv_batch")
                        .execute(&mut **tx)
                        .await?;
                    sqlx::query("RELEASE SAVEPOINT rdb_csv_batch")
                        .execute(&mut **tx)
                        .await?;
                    for (j, rec) in batch.iter().enumerate() {
                        let mut args = <$args>::default();
                        for i in 0..ncols {
                            let v = rec.get(i).unwrap_or("");
                            let bind: Option<String> =
                                if v.is_empty() { None } else { Some(v.into()) };
                            args.add(bind).map_err(|e| AppError::msg(e.to_string()))?;
                        }
                        sqlx::query("SAVEPOINT rdb_csv_row")
                            .execute(&mut **tx)
                            .await?;
                        match sqlx::query_with(single_sql, args).execute(&mut **tx).await {
                            Ok(_) => {
                                *rows_inserted += 1;
                                sqlx::query("RELEASE SAVEPOINT rdb_csv_row")
                                    .execute(&mut **tx)
                                    .await?;
                            }
                            Err(e) => {
                                errors.push(format!("row {}: {}", first_row + j as u64, e));
                                sqlx::query("ROLLBACK TO SAVEPOINT rdb_csv_row")
                                    .execute(&mut **tx)
                                    .await?;
                                sqlx::query("RELEASE SAVEPOINT rdb_csv_row")
                                    .execute(&mut **tx)
                                    .await?;
                            }
                        }
                    }
                }
            }
            Ok(())
        }
    };
}

flush_batch_impl!(flush_batch_sqlite, sqlx::Sqlite, sqlx::sqlite::SqliteArguments);
flush_batch_impl!(flush_batch_pg, sqlx::Postgres, sqlx::postgres::PgArguments);
flush_batch_impl!(flush_batch_mysql, sqlx::MySql, sqlx::mysql::MySqlArguments);

#[derive(Debug, Clone, Serialize)]
pub struct CsvPreview {
    pub headers: Option<Vec<String>>,
    pub sample_rows: Vec<Vec<String>>,
    pub total_sampled: u64,
}

pub fn preview_csv(
    path: &str,
    delimiter: char,
    has_header: bool,
    limit: usize,
) -> AppResult<CsvPreview> {
    let limit = limit.min(MAX_CSV_PREVIEW_ROWS);
    let delimiter = ascii_csv_delimiter(delimiter)?;
    let mut rdr = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(has_header)
        .flexible(true)
        .from_path(Path::new(path))?;
    let headers = if has_header {
        Some(rdr.headers()?.iter().map(|s| s.to_string()).collect())
    } else {
        None
    };
    let mut sample = Vec::new();
    let mut total = 0u64;
    for r in rdr.records() {
        let r = r?;
        total += 1;
        if sample.len() < limit {
            sample.push(r.iter().map(|s| s.to_string()).collect());
        }
    }
    Ok(CsvPreview {
        headers,
        sample_rows: sample,
        total_sampled: total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_insert_sql_numbers_pg_and_uses_qmarks_elsewhere() {
        assert_eq!(
            multi_insert_sql("\"t\"", "\"a\", \"b\"", 2, 2, DriverKind::Postgres, None),
            "INSERT INTO \"t\" (\"a\", \"b\") VALUES ($1, $2), ($3, $4)"
        );
        assert_eq!(
            multi_insert_sql("`t`", "`a`", 1, 3, DriverKind::Mysql, None),
            "INSERT INTO `t` (`a`) VALUES (?), (?), (?)"
        );
        let casts = vec!["integer".to_string(), String::new()];
        assert_eq!(
            multi_insert_sql(
                "\"t\"",
                "\"a\", \"b\"",
                2,
                1,
                DriverKind::Postgres,
                Some(&casts)
            ),
            "INSERT INTO \"t\" (\"a\", \"b\") VALUES (CAST($1 AS integer), $2)"
        );
    }

    #[test]
    fn clear_table_sql_keeps_mysql_transactional() {
        assert_eq!(
            clear_table_sql(DriverKind::Postgres, "\"t\""),
            "TRUNCATE TABLE \"t\""
        );
        assert_eq!(clear_table_sql(DriverKind::Mysql, "`t`"), "DELETE FROM `t`");
        assert_eq!(
            clear_table_sql(DriverKind::Sqlite, "\"t\""),
            "DELETE FROM \"t\""
        );
    }

    #[test]
    fn csv_escape_leaves_plain_unquoted() {
        assert_eq!(csv_escape("hello", ',', false), "hello");
    }

    #[test]
    fn csv_escape_quotes_when_delim_or_special() {
        assert_eq!(csv_escape("a,b", ',', false), "\"a,b\"");
        assert_eq!(csv_escape("line\n2", ',', false), "\"line\n2\"");
    }

    #[test]
    fn csv_escape_escapes_internal_quotes() {
        assert_eq!(csv_escape("say \"hi\"", ',', false), "\"say \"\"hi\"\"\"");
    }

    #[test]
    fn csv_escape_quote_all_forces_quoting() {
        assert_eq!(csv_escape("plain", ',', true), "\"plain\"");
    }

    #[test]
    fn sql_literal_null_bool_numbers_strings() {
        assert_eq!(sql_literal(&serde_json::Value::Null, DriverKind::Postgres), "NULL");
        assert_eq!(sql_literal(&serde_json::Value::Bool(true), DriverKind::Postgres), "TRUE");
        assert_eq!(sql_literal(&serde_json::Value::Bool(false), DriverKind::Postgres), "FALSE");
        assert_eq!(
            sql_literal(&serde_json::Value::from(42i64), DriverKind::Postgres),
            "42"
        );
        assert_eq!(
            sql_literal(&serde_json::Value::String("o'clock".into()), DriverKind::Postgres),
            "'o''clock'"
        );
        assert_eq!(
            sql_literal(
                &serde_json::Value::String(r"C:\name".into()),
                DriverKind::Mysql
            ),
            r"'C:\\name'"
        );
        assert_eq!(
            sql_literal(
                &serde_json::Value::String(r"C:\name".into()),
                DriverKind::Postgres
            ),
            r"'C:\name'"
        );
    }

    #[test]
    fn apply_mask_handles_all_mask_kinds_and_preserves_null() {
        assert_eq!(
            apply_mask(&serde_json::Value::Null, MaskKind::Email),
            serde_json::Value::Null
        );
        assert_eq!(
            apply_mask(&serde_json::Value::String("alice@example.com".into()), MaskKind::Email),
            serde_json::Value::String("a***@example.com".into())
        );
        assert_eq!(
            apply_mask(&serde_json::Value::String("13812345678".into()), MaskKind::Phone),
            serde_json::Value::String("138****5678".into())
        );
        assert_eq!(
            apply_mask(&serde_json::Value::String("张三丰".into()), MaskKind::Name),
            serde_json::Value::String("张**".into())
        );
        assert_eq!(
            apply_mask(&serde_json::Value::String("secret123".into()), MaskKind::Partial),
            serde_json::Value::String("s****3".into())
        );
        assert_eq!(
            apply_mask(&serde_json::Value::String("secret123".into()), MaskKind::Redact),
            serde_json::Value::String("[REDACTED]".into())
        );
        assert_eq!(
            apply_mask(&serde_json::Value::String("secret123".into()), MaskKind::Null),
            serde_json::Value::Null
        );
        let h1 = apply_mask(&serde_json::Value::String("user_42".into()), MaskKind::Hash);
        let h2 = apply_mask(&serde_json::Value::String("user_42".into()), MaskKind::Hash);
        assert_eq!(h1, h2);
        assert!(h1.as_str().unwrap().starts_with("mask_"));
    }

    #[test]
    fn sql_literal_typed_emits_dialect_binary_literals() {
        let b64 = serde_json::Value::String("AP8=".into()); // [0x00, 0xFF]
        assert_eq!(sql_literal_typed(&b64, DriverKind::Sqlite, true), "X'00FF'");
        assert_eq!(sql_literal_typed(&b64, DriverKind::Mysql, true), "X'00FF'");
        assert_eq!(
            sql_literal_typed(&b64, DriverKind::Postgres, true),
            "decode('AP8=', 'base64')"
        );
        // Masked or non-binary text stays a plain SQL string literal.
        assert_eq!(sql_literal_typed(&b64, DriverKind::Sqlite, false), "'AP8='");
        assert_eq!(
            sql_literal_typed(&serde_json::Value::String("[REDACTED]".into()), DriverKind::Sqlite, true),
            "'[REDACTED]'"
        );
    }

    #[test]
    fn ascii_csv_delimiter_rejects_non_ascii_and_quotes() {
        assert_eq!(ascii_csv_delimiter(',').unwrap(), b',');
        assert_eq!(ascii_csv_delimiter('\t').unwrap(), b'\t');
        assert!(ascii_csv_delimiter('，').is_err());
        assert!(ascii_csv_delimiter('"').is_err());
        assert!(ascii_csv_delimiter('\n').is_err());
    }
}
