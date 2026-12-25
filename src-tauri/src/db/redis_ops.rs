//! Redis driver glue: just enough to make rdbstudio's commands work
//! (server_version / list_databases / scan keys / run a single command).
//!
//! The query editor sends a raw Redis command line ("HGETALL session:42")
//! and we render the reply as a 1- or 2-column "table" so the existing
//! DataGrid keeps working without a parallel Redis-only viewer.

use crate::db::exec::{ColumnMeta, QueryResult, MAX_ROWS};
use crate::db::pool::RedisHandle;
use crate::error::{AppError, AppResult};
use crate::model::TreeEntry;
use redis::Value as RVal;
use serde_json::{json, Value as Json};
use std::time::Instant;

const SCAN_PAGE: u32 = 200;
/// Default first-page batch size when callers don't specify one. Tree shows
/// "Load more" to walk further when the cursor is non-zero.
pub const DEFAULT_SCAN_LIMIT: usize = 500;
pub const MAX_SCAN_LIMIT: usize = 1_000;
/// Keep raw Redis command replies within the same row budget as SQL editor
/// queries, and cap their serialized row payload so a few very large values
/// cannot overwhelm the IPC bridge.
pub const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

fn bounded_scan_limit(limit: usize) -> usize {
    limit.clamp(1, MAX_SCAN_LIMIT)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ScanPage {
    pub keys: Vec<crate::model::TreeEntry>,
    pub next_cursor: u64,
    pub done: bool,
}

pub async fn server_version(handle: &RedisHandle) -> AppResult<String> {
    let mut conn = handle.conn();
    let info: String = redis::cmd("INFO")
        .arg("server")
        .query_async(&mut conn)
        .await?;
    let v = info
        .lines()
        .find_map(|l| l.strip_prefix("redis_version:"))
        .unwrap_or("?");
    Ok(format!("Redis {}", v.trim()))
}

pub async fn list_databases(handle: &RedisHandle) -> AppResult<Vec<String>> {
    // Each connection is bound to a single DB index at connect time.
    Ok(vec![format!("db{}", handle.db_index)])
}

pub async fn list_keys(handle: &RedisHandle) -> AppResult<Vec<TreeEntry>> {
    Ok(scan_keys(handle, 0, DEFAULT_SCAN_LIMIT).await?.keys)
}

/// Paginated SCAN with TYPE + PTTL enrichment. Caller drives further reads
/// by passing back `next_cursor` until `done == true`. The actual returned
/// page may exceed `limit` slightly because SCAN's COUNT is advisory.
pub async fn scan_keys(
    handle: &RedisHandle,
    start_cursor: u64,
    limit: usize,
) -> AppResult<ScanPage> {
    let limit = bounded_scan_limit(limit);
    let mut conn = handle.conn();
    let mut cursor = start_cursor;
    let mut out: Vec<TreeEntry> = Vec::new();
    loop {
        // Decode raw key bytes so non-UTF-8 keys in the same Redis DB do not
        // abort the entire SCAN page.
        let (next, batch): (u64, Vec<Vec<u8>>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("COUNT")
            .arg(SCAN_PAGE)
            .query_async(&mut conn)
            .await?;
        if !batch.is_empty() {
            // Pipeline TYPE + PTTL for the entire SCAN batch in one network round-trip.
            let mut pipe = redis::pipe();
            for raw_key in &batch {
                pipe.cmd("TYPE").arg(raw_key).cmd("PTTL").arg(raw_key);
            }
            let replies: Vec<RVal> = pipe.query_async(&mut conn).await?;
            let (pairs, _) = replies.as_chunks::<2>();
            for (raw_key, [kind_val, pttl_val]) in batch.into_iter().zip(pairs) {
                let kind = match kind_val {
                    RVal::SimpleString(s) => s.clone(),
                    RVal::BulkString(b) => String::from_utf8_lossy(b).into_owned(),
                    _ => continue,
                };
                let pttl = match pttl_val {
                    RVal::Int(n) => *n,
                    _ => -1,
                };
                // PTTL: -1 = no expiration, -2 = key gone (race with SCAN); skip -2.
                if pttl == -2 {
                    continue;
                }
                out.push(TreeEntry {
                    name: String::from_utf8_lossy(&raw_key).into_owned(),
                    kind,
                    schema: None,
                    comment: None,
                    ttl_ms: Some(pttl),
                });
            }
        }
        cursor = next;
        if cursor == 0 {
            return Ok(ScanPage { keys: out, next_cursor: 0, done: true });
        }
        if out.len() >= limit {
            return Ok(ScanPage {
                keys: out,
                next_cursor: cursor,
                done: false,
            });
        }
    }
}

/// Atomic member/field rename with existence guards, via a server-side Lua
/// script. The naive delete-then-add pair could silently clobber an existing
/// target, or lose the value if the source vanished between the two commands.
pub async fn rename_member(
    handle: &RedisHandle,
    key: &str,
    kind: &str,
    old: &str,
    new: &str,
) -> AppResult<()> {
    if old == new {
        return Ok(());
    }
    let lua = match kind {
        "hash" => {
            r#"if redis.call('HEXISTS', KEYS[1], ARGV[2]) == 1 then
  return redis.error_reply('target field already exists')
end
local v = redis.call('HGET', KEYS[1], ARGV[1])
if v == false then
  return redis.error_reply('source field no longer exists')
end
redis.call('HDEL', KEYS[1], ARGV[1])
redis.call('HSET', KEYS[1], ARGV[2], v)
return 1"#
        }
        "set" => {
            r#"if redis.call('SISMEMBER', KEYS[1], ARGV[2]) == 1 then
  return redis.error_reply('target member already exists')
end
if redis.call('SREM', KEYS[1], ARGV[1]) == 0 then
  return redis.error_reply('source member no longer exists')
end
redis.call('SADD', KEYS[1], ARGV[2])
return 1"#
        }
        "zset" => {
            r#"if redis.call('ZSCORE', KEYS[1], ARGV[2]) then
  return redis.error_reply('target member already exists')
end
local s = redis.call('ZSCORE', KEYS[1], ARGV[1])
if s == false then
  return redis.error_reply('source member no longer exists')
end
redis.call('ZREM', KEYS[1], ARGV[1])
redis.call('ZADD', KEYS[1], s, ARGV[2])
return 1"#
        }
        other => {
            return Err(AppError::msg(format!(
                "rename is not supported for Redis type {other}"
            )))
        }
    };
    let mut conn = handle.conn();
    let _: i64 = redis::Script::new(lua)
        .key(key)
        .arg(old)
        .arg(new)
        .invoke_async(&mut conn)
        .await?;
    Ok(())
}

/// Create one typed key. String goes through `SET … NX` (atomic). The four
/// collection kinds use a single Lua script that checks EXISTS and creates the
/// value in one server-side step, so two clients racing the same name cannot
/// both succeed. `field` is required for hash, `score` for zset.
pub async fn create_key(
    handle: &RedisHandle,
    key: &str,
    kind: &str,
    value: &str,
    field: Option<&str>,
    score: Option<f64>,
    ttl_secs: Option<i64>,
) -> AppResult<()> {
    if key.is_empty() {
        return Err(AppError::msg("key name is empty"));
    }
    if let Some(n) = ttl_secs {
        if n <= 0 {
            return Err(AppError::msg("TTL must be greater than 0 seconds"));
        }
    }
    let mut conn = handle.conn();
    match kind {
        "string" => {
            let mut cmd = redis::cmd("SET");
            cmd.arg(key).arg(value).arg("NX");
            if let Some(n) = ttl_secs {
                cmd.arg("EX").arg(n);
            }
            let reply: Option<String> = cmd.query_async(&mut conn).await?;
            if reply.is_none() {
                return Err(AppError::msg(format!("key \"{key}\" already exists")));
            }
            Ok(())
        }
        "hash" | "list" | "set" | "zset" => {
            let ttl = ttl_secs.map(|n| n.to_string()).unwrap_or_default();
            let (a, b) = match kind {
                "hash" => {
                    let field = field
                        .ok_or_else(|| AppError::msg("hash keys require a field name"))?;
                    (field.to_string(), value.to_string())
                }
                "zset" => {
                    let score = score
                        .ok_or_else(|| AppError::msg("zset keys require a score"))?;
                    (score.to_string(), value.to_string())
                }
                // list / set: only the value matters; the second slot is unused.
                _ => (value.to_string(), String::new()),
            };
            let lua = r#"if redis.call('EXISTS', KEYS[1]) == 1 then
  return redis.error_reply('key already exists')
end
local kind = ARGV[1]
if kind == 'hash' then
  redis.call('HSET', KEYS[1], ARGV[2], ARGV[3])
elseif kind == 'list' then
  redis.call('RPUSH', KEYS[1], ARGV[2])
elseif kind == 'set' then
  redis.call('SADD', KEYS[1], ARGV[2])
else
  redis.call('ZADD', KEYS[1], ARGV[2], ARGV[3])
end
if ARGV[4] ~= '' then
  redis.call('EXPIRE', KEYS[1], ARGV[4])
end
return 1"#;
            let _: i64 = redis::Script::new(lua)
                .key(key)
                .arg(kind)
                .arg(a)
                .arg(b)
                .arg(ttl)
                .invoke_async(&mut conn)
                .await?;
            Ok(())
        }
        other => Err(AppError::msg(format!(
            "unsupported Redis key type {other}"
        ))),
    }
}

/// Rename a key without clobbering an existing destination. RENAMENX is
/// atomic; a zero reply is disambiguated into "destination exists" vs "source
/// vanished" so the UI can say which one happened.
pub async fn rename_key(handle: &RedisHandle, key: &str, new_key: &str) -> AppResult<()> {
    if key == new_key {
        return Ok(());
    }
    if key.is_empty() || new_key.is_empty() {
        return Err(AppError::msg("key name is empty"));
    }
    let mut conn = handle.conn();
    let renamed: i64 = redis::cmd("RENAMENX")
        .arg(key)
        .arg(new_key)
        .query_async(&mut conn)
        .await?;
    if renamed == 0 {
        let dest_exists: i64 = redis::cmd("EXISTS")
            .arg(new_key)
            .query_async(&mut conn)
            .await?;
        if dest_exists == 1 {
            return Err(AppError::msg(format!(
                "destination key \"{new_key}\" already exists"
            )));
        }
        return Err(AppError::msg("source key no longer exists"));
    }
    Ok(())
}

/// Set or clear a key's expiry. `Some(n)` runs EXPIRE (n must be positive);
/// `None` runs PERSIST. Returns whether the key existed when we looked.
/// Delete a key outright (`DEL`); returns how many keys were removed (0/1).
pub async fn delete_key(handle: &RedisHandle, key: &str) -> AppResult<i64> {
    if key.is_empty() {
        return Err(AppError::msg("key name is empty"));
    }
    let mut conn = handle.conn();
    let deleted: i64 = redis::cmd("DEL").arg(key).query_async(&mut conn).await?;
    Ok(deleted)
}

pub async fn set_ttl(handle: &RedisHandle, key: &str, ttl_secs: Option<i64>) -> AppResult<bool> {
    let mut conn = handle.conn();
    match ttl_secs {
        Some(n) => {
            if n <= 0 {
                return Err(AppError::msg("TTL must be greater than 0 seconds"));
            }
            let set: i64 = redis::cmd("EXPIRE")
                .arg(key)
                .arg(n)
                .query_async(&mut conn)
                .await?;
            Ok(set == 1)
        }
        None => {
            let existed: i64 = redis::cmd("EXISTS")
                .arg(key)
                .query_async(&mut conn)
                .await?;
            let _: i64 = redis::cmd("PERSIST")
                .arg(key)
                .query_async(&mut conn)
                .await?;
            Ok(existed == 1)
        }
    }
}

/// Delete one field/member from a hash, set or zset. Returns the deleted count
/// (0 when it was already gone). Other key types are refused up front.
pub async fn delete_member(
    handle: &RedisHandle,
    key: &str,
    kind: &str,
    member: &str,
) -> AppResult<i64> {
    let mut conn = handle.conn();
    let deleted: i64 = match kind {
        "hash" => {
            redis::cmd("HDEL")
                .arg(key)
                .arg(member)
                .query_async(&mut conn)
                .await?
        }
        "set" => {
            redis::cmd("SREM")
                .arg(key)
                .arg(member)
                .query_async(&mut conn)
                .await?
        }
        "zset" => {
            redis::cmd("ZREM")
                .arg(key)
                .arg(member)
                .query_async(&mut conn)
                .await?
        }
        other => {
            return Err(AppError::msg(format!(
                "member deletion is not supported for Redis type {other}"
            )))
        }
    };
    Ok(deleted)
}

pub async fn execute(handle: &RedisHandle, command_line: &str) -> AppResult<QueryResult> {
    let start = Instant::now();
    // One command per call. `parse_args` treats a newline like any other
    // separator, so a two-line buffer would quietly become one command with
    // the second line as its arguments (`PING\nPING` → "PING"). Callers split
    // by line; anything else is refused rather than silently reinterpreted.
    if !is_single_command(command_line) {
        return Err(AppError::msg(
            "one Redis command per call — send each line separately",
        ));
    }
    let args = parse_args(command_line)?;
    if args.is_empty() {
        return Err(AppError::msg("empty Redis command"));
    }
    let mut cmd = redis::cmd(&args[0]);
    for a in &args[1..] {
        cmd.arg(a.as_str());
    }
    let mut conn = handle.conn();
    let reply: RVal = cmd.query_async(&mut conn).await?;
    Ok(reply_to_table(&args, reply, start))
}

fn reply_to_table(args: &[String], v: RVal, start: Instant) -> QueryResult {
    let cmd_name = args.first().map(|s| s.as_str()).unwrap_or("");
    let elapsed = start.elapsed().as_millis() as u64;
    match v {
        // Status / Okay / Nil → single-cell "result" column so the user
        // always sees the verb's outcome instead of a blank table.
        RVal::Okay => single_cell("result", json!("OK"), elapsed),
        RVal::Nil => single_cell("result", Json::Null, elapsed),
        RVal::SimpleString(s) => single_cell("result", json!(s), elapsed),
        RVal::Int(i) => single_cell("result", json!(i), elapsed),
        RVal::BulkString(bytes) => {
            let binary = std::str::from_utf8(&bytes).is_err() || bytes.contains(&0);
            let mut result = single_cell("result", if binary { Json::String(base64_like(&bytes)) } else { bytes_to_json(&bytes) }, elapsed);
            if binary { result.columns[0].data_type = "redis-binary-base64".into(); }
            result
        }
        RVal::Array(items) => {
            if is_stream_reply(cmd_name) {
                return stream_to_table(items, elapsed);
            }
            // HGETALL / CONFIG GET return a flat array of [k, v, k, v, …];
            // surface as a key/value table when the command is known to be
            // map-shaped, otherwise as a 1-col positional list.
            if is_map_reply(cmd_name, args) && items.len() % 2 == 0 {
                let (rows, truncated) = bounded_rows(
                    items
                        .chunks(2)
                        .map(|p| vec![rval_to_json(&p[0]), rval_to_json(&p[1])]),
                    MAX_ROWS,
                    MAX_REPLY_BYTES,
                );
                QueryResult {
                    columns: vec![
                        ColumnMeta {
                            name: "field".into(),
                            data_type: "redis".into(),
                        },
                        ColumnMeta {
                            name: "value".into(),
                            data_type: "redis".into(),
                        },
                    ],
                    rows,
                    rows_affected: None,
                    elapsed_ms: elapsed,
                    truncated,
                }
            } else {
                let (rows, truncated) = bounded_rows(
                    items.iter().map(|x| vec![rval_to_json(x)]),
                    MAX_ROWS,
                    MAX_REPLY_BYTES,
                );
                QueryResult {
                    columns: vec![ColumnMeta {
                        name: "value".into(),
                        data_type: "redis".into(),
                    }],
                    rows,
                    rows_affected: None,
                    elapsed_ms: elapsed,
                    truncated,
                }
            }
        }
        // Newer redis-rs reply types; render via a single JSON cell.
        other => single_cell("result", rval_to_json(&other), elapsed),
    }
}

fn single_cell(col: &str, v: Json, elapsed_ms: u64) -> QueryResult {
    single_cell_with_limits(col, v, elapsed_ms, MAX_ROWS, MAX_REPLY_BYTES)
}

fn single_cell_with_limits(
    col: &str,
    v: Json,
    elapsed_ms: u64,
    max_rows: usize,
    max_bytes: usize,
) -> QueryResult {
    let (rows, truncated) = bounded_rows([vec![v]], max_rows, max_bytes);
    QueryResult {
        columns: vec![ColumnMeta {
            name: col.into(),
            data_type: "redis".into(),
        }],
        rows,
        rows_affected: None,
        elapsed_ms,
        truncated,
    }
}

fn rval_to_json(v: &RVal) -> Json {
    match v {
        RVal::Nil => Json::Null,
        RVal::Int(i) => crate::db::exec::json_i64(*i),
        RVal::Okay => json!("OK"),
        RVal::SimpleString(s) => json!(s),
        RVal::BulkString(b) => bytes_to_json(b),
        RVal::Array(items) => Json::Array(items.iter().map(rval_to_json).collect()),
        // Fallback for less-common variants — keep them debuggable.
        other => json!(format!("{:?}", other)),
    }
}

fn bytes_to_json(b: &[u8]) -> Json {
    match std::str::from_utf8(b) {
        Ok(s) => json!(s),
        // Binary blob — base64-ish so it survives JSON transport.
        Err(_) => json!(crate::db::redis_ops::base64_like(b)),
    }
}

fn is_map_reply(cmd: &str, args: &[String]) -> bool {
    let cmd_upper = cmd.to_ascii_uppercase();
    let cmd_str = cmd_upper.as_str();
    if cmd_str == "ZRANGE" || cmd_str == "ZREVRANGE" {
        args.iter().any(|a| a.eq_ignore_ascii_case("WITHSCORES"))
    } else {
        matches!(cmd_str, "HGETALL" | "CONFIG" | "CLIENT")
    }
}

fn is_stream_reply(cmd: &str) -> bool {
    matches!(
        cmd.to_ascii_uppercase().as_str(),
        "XRANGE" | "XREVRANGE"
    )
}

/// Keep complete rows within the editor's count and serialized-byte budgets.
fn bounded_rows<I>(rows: I, max_rows: usize, max_bytes: usize) -> (Vec<Vec<Json>>, bool)
where
    I: IntoIterator<Item = Vec<Json>>,
{
    let mut out = Vec::new();
    let mut used_bytes = 0usize;
    let mut truncated = false;
    for row in rows {
        if out.len() >= max_rows {
            truncated = true;
            break;
        }
        let mut counter = ByteCounter::default();
        if serde_json::to_writer(&mut counter, &row).is_err() {
            truncated = true;
            break;
        }
        let row_bytes = counter.0;
        if row_bytes > max_bytes.saturating_sub(used_bytes) {
            truncated = true;
            break;
        }
        used_bytes += row_bytes;
        out.push(row);
    }
    (out, truncated)
}

#[derive(Default)]
struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_add(buf.len())
            .ok_or_else(|| {
                std::io::Error::other("serialized row size overflow")
            })?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// XRANGE returns `[[id, [f, v, …]], …]`; keep each entry as id | fields.
fn stream_to_table(items: Vec<RVal>, elapsed: u64) -> QueryResult {
    let (rows, truncated) = bounded_rows(
        items.into_iter().map(|item| match item {
            RVal::Array(pair) if pair.len() >= 2 => {
                let id = rval_to_json(&pair[0]);
                let fields = match &pair[1] {
                    RVal::Array(kv) => {
                        let mut obj = serde_json::Map::new();
                        for chunk in kv.chunks(2) {
                            if chunk.len() < 2 {
                                continue;
                            }
                            let k = match &chunk[0] {
                                RVal::BulkString(b) => String::from_utf8_lossy(b).into_owned(),
                                RVal::SimpleString(s) => s.clone(),
                                other => format!("{other:?}"),
                            };
                            obj.insert(k, rval_to_json(&chunk[1]));
                        }
                        Json::Object(obj)
                    }
                    other => rval_to_json(other),
                };
                vec![id, fields]
            }
            other => vec![rval_to_json(&other), Json::Null],
        }),
        MAX_ROWS,
        MAX_REPLY_BYTES,
    );
    QueryResult {
        columns: vec![
            ColumnMeta {
                name: "id".into(),
                data_type: "redis".into(),
            },
            ColumnMeta {
                name: "fields".into(),
                data_type: "json".into(),
            },
        ],
        rows,
        rows_affected: None,
        elapsed_ms: elapsed,
        truncated,
    }
}

/// Whitespace-split with simple "double-quoted" literal support so users
/// can paste e.g. `SET greeting "hello world"` without shell-escaping.
fn parse_args(line: &str) -> AppResult<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut in_quote = false;
    let mut chars = line.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if !in_quote => in_quote = true,
            '"' if in_quote => {
                in_quote = false;
                out.push(std::mem::take(&mut buf));
            }
            '\\' if in_quote => {
                if let Some(&n) = chars.peek() {
                    chars.next();
                    buf.push(match n {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '"' => '"',
                        '\\' => '\\',
                        other => other,
                    });
                }
            }
            c if c.is_whitespace() && !in_quote => {
                if !buf.is_empty() {
                    out.push(std::mem::take(&mut buf));
                }
            }
            c => buf.push(c),
        }
    }
    if in_quote {
        return Err(AppError::msg("unterminated quoted argument"));
    }
    if !buf.is_empty() {
        out.push(buf);
    }
    Ok(out)
}

// Tiny base64 helper — pulled in here so we don't take a public dep just
// to print binary Redis values; matches db/exec.rs::base64_like behavior.
fn base64_like(bytes: &[u8]) -> String {
    const CHARS: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3) + 4);
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | bytes[i + 2] as u32;
        out.push(CHARS[((n >> 18) & 63) as usize] as char);
        out.push(CHARS[((n >> 12) & 63) as usize] as char);
        out.push(CHARS[((n >> 6) & 63) as usize] as char);
        out.push(CHARS[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let n = (bytes[i] as u32) << 16;
        out.push(CHARS[((n >> 18) & 63) as usize] as char);
        out.push(CHARS[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
        out.push(CHARS[((n >> 18) & 63) as usize] as char);
        out.push(CHARS[((n >> 12) & 63) as usize] as char);
        out.push(CHARS[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

/// Adapt the SQL-side helpers to gracefully decline on Redis pools.
pub fn unsupported<T>(action: &str) -> AppResult<T> {
    Err(AppError::msg(format!(
        "{} is not supported on Redis connections",
        action
    )))
}

/// True when a raw editor command line is a read-only Redis command. Used by
/// the connection-level read-only guard. Unknown or unparsable commands are
/// treated as writes — deny by default.
/// True when `line` holds a single command: no bare newline outside a quoted
/// argument. Quoted values keep their newlines — the parser accepts those.
pub fn is_single_command(line: &str) -> bool {
    let mut quoted = false;
    let mut chars = line.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if quoted => {
                chars.next();
            }
            '"' => quoted = !quoted,
            '\n' | '\r' if !quoted => return false,
            _ => {}
        }
    }
    true
}

pub fn line_is_readonly(line: &str) -> bool {
    // Fail closed on multi-line input: the verdict below only speaks for the
    // first command.
    if !is_single_command(line) {
        return false;
    }
    let args = match parse_args(line) {
        Ok(a) => a,
        Err(_) => return false,
    };
    let Some(cmd) = args.first() else {
        return false;
    };
    match cmd.to_uppercase().as_str() {
        // strings / generic
        "GET" | "MGET" | "GETRANGE" | "STRLEN" | "EXISTS" | "TYPE" | "TTL" | "PTTL"
        | "SCAN" | "KEYS" | "RANDOMKEY" | "DBSIZE" | "DUMP" | "OBJECT"
        // hash
        | "HGET" | "HGETALL" | "HMGET" | "HLEN" | "HKEYS" | "HVALS" | "HSCAN" | "HEXISTS"
        | "HSTRLEN" | "HRANDFIELD"
        // list
        | "LRANGE" | "LLEN" | "LINDEX" | "LPOS"
        // set
        | "SMEMBERS" | "SCARD" | "SISMEMBER" | "SMISMEMBER" | "SSCAN" | "SRANDMEMBER"
        // sorted set
        | "ZRANGE" | "ZRANGEBYSCORE" | "ZRANGEBYLEX" | "ZREVRANGE" | "ZCARD" | "ZCOUNT"
        | "ZSCORE" | "ZMSCORE" | "ZRANK" | "ZREVRANK" | "ZSCAN" | "ZRANDMEMBER"
        // stream
        | "XRANGE" | "XREVRANGE" | "XLEN" | "XINFO" | "XREAD"
        // bit / hll
        | "BITCOUNT" | "BITPOS" | "GETBIT" | "PFCOUNT"
        // server / introspection
        | "INFO" | "PING" | "ECHO" | "TIME" | "COMMAND" | "LASTSAVE"
        // RedisJSON reads
        | "JSON.GET" | "JSON.MGET" | "JSON.TYPE" | "JSON.STRLEN" | "JSON.ARRLEN"
        | "JSON.OBJKEYS" | "JSON.OBJLEN" => true,
        // Mixed-mode commands: only their read subcommands pass.
        "CONFIG" => matches!(
            args.get(1).map(|s| s.to_uppercase()).as_deref(),
            Some("GET")
        ),
        "CLIENT" => matches!(
            args.get(1).map(|s| s.to_uppercase()).as_deref(),
            Some("LIST") | Some("INFO") | Some("GETNAME") | Some("ID")
        ),
        "MEMORY" => matches!(
            args.get(1).map(|s| s.to_uppercase()).as_deref(),
            Some("USAGE") | Some("STATS") | Some("DOCTOR") | Some("MALLOC-STATS")
        ),
        "SLOWLOG" => matches!(
            args.get(1).map(|s| s.to_uppercase()).as_deref(),
            Some("GET") | Some("LEN")
        ),
        _ => false,
    }
}

/// A deliberately narrower allowlist for temporary MCP authorizations.
///
/// The editor's connection-level read-only mode may expose operational
/// introspection such as `CONFIG GET`, `CLIENT LIST`, `INFO`, or `SLOWLOG` to
/// a human operator. Those commands are inappropriate for an AI bridge:
/// configuration output can contain credentials and server topology, while
/// commands such as KEYS/DUMP/XREAD BLOCK can also create avoidable load.
/// Unknown commands and every administrative namespace fail closed.
pub fn line_is_mcp_safe(line: &str) -> bool {
    let args = match parse_args(line) {
        Ok(args) => args,
        Err(_) => return false,
    };
    let Some(command) = args.first() else {
        return false;
    };
    matches!(
        command.to_uppercase().as_str(),
        // strings / generic key inspection
        "GET"
            | "MGET"
            | "GETRANGE"
            | "STRLEN"
            | "EXISTS"
            | "TYPE"
            | "TTL"
            | "PTTL"
            | "SCAN"
            | "RANDOMKEY"
            | "DBSIZE"
            // hash
            | "HGET"
            | "HGETALL"
            | "HMGET"
            | "HLEN"
            | "HKEYS"
            | "HVALS"
            | "HSCAN"
            | "HEXISTS"
            | "HSTRLEN"
            | "HRANDFIELD"
            // list
            | "LRANGE"
            | "LLEN"
            | "LINDEX"
            | "LPOS"
            // set
            | "SMEMBERS"
            | "SCARD"
            | "SISMEMBER"
            | "SMISMEMBER"
            | "SSCAN"
            | "SRANDMEMBER"
            // sorted set
            | "ZRANGE"
            | "ZRANGEBYSCORE"
            | "ZRANGEBYLEX"
            | "ZREVRANGE"
            | "ZCARD"
            | "ZCOUNT"
            | "ZSCORE"
            | "ZMSCORE"
            | "ZRANK"
            | "ZREVRANK"
            | "ZSCAN"
            | "ZRANDMEMBER"
            // stream (non-blocking forms only)
            | "XRANGE"
            | "XREVRANGE"
            | "XLEN"
            // bit / HyperLogLog
            | "BITCOUNT"
            | "BITPOS"
            | "GETBIT"
            | "PFCOUNT"
            // health check
            | "PING"
            // RedisJSON reads
            | "JSON.GET"
            | "JSON.MGET"
            | "JSON.TYPE"
            | "JSON.STRLEN"
            | "JSON.ARRLEN"
            | "JSON.OBJKEYS"
            | "JSON.OBJLEN"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_limit_is_bounded() {
        assert_eq!(bounded_scan_limit(0), 1);
        assert_eq!(bounded_scan_limit(DEFAULT_SCAN_LIMIT), DEFAULT_SCAN_LIMIT);
        assert_eq!(bounded_scan_limit(usize::MAX), MAX_SCAN_LIMIT);
    }

    #[test]
    fn redis_reply_rows_are_bounded_by_count_and_serialized_bytes() {
        let (rows, truncated) = bounded_rows((0..3).map(|n| vec![json!(n)]), 2, usize::MAX);
        assert_eq!(rows, vec![vec![json!(0)], vec![json!(1)]]);
        assert!(truncated);

        let (rows, truncated) =
            bounded_rows([vec![json!("abc")], vec![json!("def")]], usize::MAX, 10);
        assert_eq!(rows, vec![vec![json!("abc")]]);
        assert!(truncated);

        let (rows, truncated) = bounded_rows([vec![json!("abc")]], usize::MAX, 1);
        assert!(rows.is_empty());
        assert!(truncated);
    }

    #[test]
    fn scalar_reply_obeys_exact_serialized_byte_boundary() {
        let accepted = single_cell_with_limits("value", json!("abc"), 0, 1, 7);
        assert_eq!(accepted.rows, vec![vec![json!("abc")]]);
        assert!(!accepted.truncated);

        let rejected = single_cell_with_limits("value", json!("abc"), 0, 1, 6);
        assert!(rejected.rows.is_empty());
        assert!(rejected.truncated);
    }

    #[test]
    fn map_reply_budget_counts_utf8_serialized_bytes_at_boundary() {
        let row = vec![json!("é"), json!("x")];
        let serialized_bytes = serde_json::to_string(&row).unwrap().len();
        let (rows, truncated) = bounded_rows([row.clone()], 1, serialized_bytes);
        assert_eq!(rows, vec![row.clone()]);
        assert!(!truncated);

        let (rows, truncated) = bounded_rows([row], 1, serialized_bytes - 1);
        assert!(rows.is_empty());
        assert!(truncated);
    }

    #[test]
    fn redis_array_reply_sets_query_truncated_flag_when_over_row_cap() {
        let items = (0..=MAX_ROWS)
            .map(|n| RVal::Int(n as i64))
            .collect();
        let result = reply_to_table(&["LRANGE".into()], RVal::Array(items), Instant::now());
        assert_eq!(result.rows.len(), MAX_ROWS);
        assert!(result.truncated);
    }

    #[test]
    fn single_command_rejects_a_second_line() {
        assert!(is_single_command("GET foo"));
        assert!(is_single_command("  GET foo  \n"));
        // A newline inside a quoted value is data, not a separator.
        assert!(is_single_command("SET k \"line1\nline2\""));
        assert!(!is_single_command("GET foo\nDEL bar"));
        assert!(!is_single_command("PING\nPING"));
    }

    #[test]
    fn readonly_verdict_fails_closed_on_multiple_commands() {
        assert!(line_is_readonly("GET foo"));
        // The verdict only speaks for the first command, so refuse the rest.
        assert!(!line_is_readonly("GET foo\nDEL bar"));
    }

    #[test]
    fn parse_args_splits_on_whitespace() {
        assert_eq!(parse_args("GET foo").unwrap(), vec!["GET", "foo"]);
        assert_eq!(
            parse_args("HSET user:1 name Alice").unwrap(),
            vec!["HSET", "user:1", "name", "Alice"]
        );
    }

    #[test]
    fn parse_args_keeps_quoted_string_intact() {
        assert_eq!(
            parse_args(r#"SET greeting "hello world""#).unwrap(),
            vec!["SET", "greeting", "hello world"]
        );
    }

    #[test]
    fn parse_args_handles_escapes_in_quotes() {
        assert_eq!(
            parse_args(r#"SET note "line1\nline2""#).unwrap(),
            vec!["SET", "note", "line1\nline2"]
        );
    }

    #[test]
    fn parse_args_unterminated_quote_errors() {
        assert!(parse_args(r#"SET k "open"#).is_err());
    }

    #[test]
    fn parse_args_empty_input_returns_empty_vec() {
        assert!(parse_args("").unwrap().is_empty());
        assert!(parse_args("   ").unwrap().is_empty());
    }

    #[test]
    fn line_is_readonly_allows_reads_denies_writes() {
        assert!(line_is_readonly("GET foo"));
        assert!(line_is_readonly("get foo"));
        assert!(line_is_readonly("HGETALL user:1"));
        assert!(line_is_readonly("SCAN 0 MATCH * COUNT 100"));
        assert!(line_is_readonly("CONFIG GET maxmemory"));
        assert!(line_is_readonly("CLIENT LIST"));
        assert!(line_is_readonly("JSON.GET doc $"));

        assert!(!line_is_readonly("SET foo bar"));
        assert!(!line_is_readonly("DEL foo"));
        assert!(!line_is_readonly("HSET user:1 name x"));
        assert!(!line_is_readonly("FLUSHALL"));
        assert!(!line_is_readonly("EXPIRE foo 10"));
        assert!(!line_is_readonly("CONFIG SET maxmemory 0"));
        assert!(!line_is_readonly("CLIENT KILL ID 5"));
        assert!(line_is_readonly("MEMORY USAGE foo"));
        assert!(line_is_readonly("SLOWLOG GET 10"));
        assert!(!line_is_readonly("MEMORY PURGE"));
        assert!(!line_is_readonly("SLOWLOG RESET"));
        // Unknown / unparsable → treated as writes.
        assert!(!line_is_readonly("SOMEFUTURECMD foo"));
        assert!(!line_is_readonly("GET \"unterminated"));
        assert!(!line_is_readonly(""));
    }

    #[test]
    fn mcp_allowlist_rejects_sensitive_and_expensive_introspection() {
        assert!(line_is_mcp_safe("GET profile:1"));
        assert!(line_is_mcp_safe("HGETALL profile:1"));
        assert!(line_is_mcp_safe("SCAN 0 MATCH profile:* COUNT 100"));
        assert!(line_is_mcp_safe("JSON.GET profile:1 $"));

        assert!(!line_is_mcp_safe("CONFIG GET requirepass"));
        assert!(!line_is_mcp_safe("CLIENT LIST"));
        assert!(!line_is_mcp_safe("INFO replication"));
        assert!(!line_is_mcp_safe("SLOWLOG GET 10"));
        assert!(!line_is_mcp_safe("MEMORY STATS"));
        assert!(!line_is_mcp_safe("KEYS *"));
        assert!(!line_is_mcp_safe("DUMP profile:1"));
        assert!(!line_is_mcp_safe("XREAD BLOCK 0 STREAMS events $"));
        assert!(!line_is_mcp_safe("SET profile:1 value"));
    }

    #[test]
    fn reply_to_table_okay_yields_single_ok_cell() {
        let r = reply_to_table(&["SET".into()], RVal::Okay, Instant::now());
        assert_eq!(r.columns.len(), 1);
        assert_eq!(r.rows[0][0].as_str(), Some("OK"));
    }

    #[test]
    fn reply_to_table_int_yields_single_int_cell() {
        let r = reply_to_table(&["INCR".into()], RVal::Int(7), Instant::now());
        assert_eq!(r.rows[0][0].as_i64(), Some(7));
    }

    #[test]
    fn reply_to_table_hgetall_pivots_to_field_value_table() {
        let arr = RVal::Array(vec![
            RVal::BulkString(b"name".to_vec()),
            RVal::BulkString(b"Alice".to_vec()),
            RVal::BulkString(b"age".to_vec()),
            RVal::BulkString(b"30".to_vec()),
        ]);
        let r = reply_to_table(&["HGETALL".into()], arr, Instant::now());
        assert_eq!(r.columns.len(), 2);
        assert_eq!(r.columns[0].name, "field");
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[0][0].as_str(), Some("name"));
        assert_eq!(r.rows[1][1].as_str(), Some("30"));
    }

    #[test]
    fn reply_to_table_keys_array_renders_as_one_column() {
        let arr = RVal::Array(vec![
            RVal::BulkString(b"a".to_vec()),
            RVal::BulkString(b"b".to_vec()),
        ]);
        let r = reply_to_table(&["KEYS".into()], arr, Instant::now());
        assert_eq!(r.columns.len(), 1);
        assert_eq!(r.rows.len(), 2);
    }

    #[test]
    fn reply_to_table_nil_yields_null_cell() {
        let r = reply_to_table(&["GET".into()], RVal::Nil, Instant::now());
        assert!(r.rows[0][0].is_null());
    }

    #[test]
    fn reply_to_table_xrange_flattens_entries() {
        let arr = RVal::Array(vec![
            RVal::Array(vec![
                RVal::BulkString(b"1609459200000-0".to_vec()),
                RVal::Array(vec![
                    RVal::BulkString(b"temp".to_vec()),
                    RVal::BulkString(b"21".to_vec()),
                    RVal::BulkString(b"hum".to_vec()),
                    RVal::BulkString(b"40".to_vec()),
                ]),
            ]),
            RVal::Array(vec![
                RVal::BulkString(b"1609459200001-0".to_vec()),
                RVal::Array(vec![
                    RVal::BulkString(b"temp".to_vec()),
                    RVal::BulkString(b"22".to_vec()),
                ]),
            ]),
        ]);
        let r = reply_to_table(&["XRANGE".into()], arr, Instant::now());
        assert_eq!(r.columns.len(), 2);
        assert_eq!(r.columns[0].name, "id");
        assert_eq!(r.columns[1].name, "fields");
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[0][0].as_str(), Some("1609459200000-0"));
        assert_eq!(r.rows[0][1]["temp"], json!("21"));
        assert_eq!(r.rows[1][1]["temp"], json!("22"));
    }

    #[test]
    fn reply_to_table_zrange_withscores_pivots_to_member_score_table() {
        let arr = RVal::Array(vec![
            RVal::BulkString(b"Alice".to_vec()),
            RVal::BulkString(b"100".to_vec()),
            RVal::BulkString(b"Bob".to_vec()),
            RVal::BulkString(b"95".to_vec()),
        ]);
        let r = reply_to_table(
            &["ZRANGE".into(), "key".into(), "0".into(), "-1".into(), "WITHSCORES".into()],
            arr,
            Instant::now()
        );
        assert_eq!(r.columns.len(), 2);
        assert_eq!(r.columns[0].name, "field");
        assert_eq!(r.rows.len(), 2);
        assert_eq!(r.rows[0][0].as_str(), Some("Alice"));
        assert_eq!(r.rows[0][1].as_str(), Some("100"));
    }
}
