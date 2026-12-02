use crate::db::exec::{json_i64, ColumnMeta, QueryResult, MAX_ROWS};
use crate::error::{AppError, AppResult};
use base64::{engine::general_purpose::STANDARD, Engine};
use iotdb_client::{Endpoint, SessionConfig, SessionPool, SessionPoolConfig, Value};
use percent_encoding::percent_decode_str;
use serde_json::Value as Json;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use url::Url;

#[derive(Clone)]
pub struct IotdbHandle(Arc<SessionPool>);

const RESULT_BYTES: usize = 16 * 1024 * 1024;
// The synchronous SDK uses a socket for each active RPC. Keep the permit on
// the blocking thread even if the caller times out waiting for that socket.
static RPC_SLOTS: Semaphore = Semaphore::const_new(12);

async fn blocking<T: Send + 'static>(
    timeout: Duration,
    operation: impl FnOnce() -> AppResult<T> + Send + 'static,
) -> AppResult<T> {
    tokio::time::timeout(timeout, async {
        let slot = RPC_SLOTS
            .acquire()
            .await
            .map_err(|e| AppError::msg(e.to_string()))?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            operation()
        })
        .await
        .map_err(|e| AppError::msg(e.to_string()))?
    })
    .await
    .map_err(|_| AppError::msg("IoTDB RPC timed out"))?
}

impl IotdbHandle {
    pub async fn connect(address: &str) -> AppResult<Self> {
        let url = Url::parse(address)?;
        let host = match url
            .host()
            .ok_or_else(|| AppError::msg("Missing IoTDB host"))?
        {
            url::Host::Ipv6(ip) => ip.to_string(),
            host => host.to_string(),
        };
        let decode = |encoded: &str| {
            percent_decode_str(encoded)
                .decode_utf8()
                .map(|s| s.into_owned())
                .map_err(|_| AppError::msg("Invalid UTF-8 in credentials"))
        };
        let session = SessionConfig {
            endpoints: vec![Endpoint::new(host, url.port().unwrap_or(6667))],
            username: decode(url.username())?,
            password: decode(url.password().unwrap_or(""))?,
            zone_id: "UTC".into(),
            fetch_size: 256,
            query_timeout_ms: 30_000,
            connect_timeout: Duration::from_secs(8),
            max_reconnect_attempts: 1,
            ..Default::default()
        };
        blocking(Duration::from_secs(12), move || {
            let pool = SessionPool::new(SessionPoolConfig {
                session,
                min_size: 1,
                max_size: 3,
                acquire_timeout: Duration::from_secs(8),
                ..Default::default()
            })
            .map_err(rpc_error)?;
            Ok(Self(Arc::new(pool)))
        })
        .await
    }

    pub async fn query(&self, sql: &str) -> AppResult<QueryResult> {
        let pool = self.0.clone();
        let sql = sql.to_owned();
        blocking(Duration::from_secs(40), move || {
            let start = Instant::now();
            let mut session = pool.acquire().map_err(rpc_error)?;
            let mut data = session.execute_query(&sql).map_err(rpc_error)?;
            let mut columns = Vec::new();
            if !data.ignore_time_stamp() {
                columns.push(ColumnMeta {
                    name: "Time".into(),
                    data_type: "TIMESTAMP".into(),
                });
            }
            columns.extend(data.columns().iter().zip(data.column_types()).map(
                |(name, data_type)| ColumnMeta {
                    name: name.clone(),
                    data_type: data_type.clone(),
                },
            ));
            let mut rows = Vec::new();
            let mut bytes = 0usize;
            let mut truncated = false;
            while let Some(row) = data.next_row().map_err(rpc_error)? {
                if rows.len() == MAX_ROWS {
                    truncated = true;
                    break;
                }
                let cells: Vec<_> = row
                    .timestamp
                    .into_iter()
                    .map(json_i64)
                    .chain(row.values.into_iter().map(json_cell))
                    .collect();
                bytes = bytes.saturating_add(
                    cells
                        .iter()
                        .map(|v| std::mem::size_of::<Json>() + v.as_str().map_or(0, str::len))
                        .sum::<usize>(),
                );
                if bytes > RESULT_BYTES {
                    truncated = true;
                    break;
                }
                rows.push(cells);
            }
            Ok(QueryResult {
                columns,
                rows,
                rows_affected: None,
                truncated,
                elapsed_ms: start.elapsed().as_millis() as u64,
            })
        })
        .await
    }

    pub async fn list_databases(&self) -> AppResult<Vec<String>> {
        Ok(self
            .query("SHOW DATABASES")
            .await?
            .rows
            .into_iter()
            .filter_map(|r| r.first()?.as_str().map(str::to_owned))
            .collect())
    }

    pub async fn version(&self) -> AppResult<String> {
        let result = self.query("SHOW VERSION").await?;
        result
            .rows
            .first()
            .and_then(|r| r.first())
            .and_then(Json::as_str)
            .map(str::to_owned)
            .ok_or_else(|| AppError::msg("IoTDB did not return a version"))
    }

    pub async fn close(&self) {
        let pool = self.0.clone();
        // Closing an idle session also sends an RPC. An unreachable DataNode
        // must not keep the desktop disconnect operation pending indefinitely.
        let _ = tokio::time::timeout(
            Duration::from_secs(8),
            tokio::task::spawn_blocking(move || pool.close()),
        )
        .await;
    }
}

fn rpc_error(error: iotdb_client::Error) -> AppError {
    AppError::msg(format!("IoTDB: {error}"))
}

fn float_cell(value: f64) -> Json {
    if value.is_finite() {
        Json::from(value)
    } else {
        Json::String(value.to_string())
    }
}

fn json_cell(value: Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Boolean(v) => v.into(),
        Value::Int32(v) | Value::Date(v) => v.into(),
        Value::Int64(v) | Value::Timestamp(v) => json_i64(v),
        Value::Float(v) => float_cell(v.into()),
        Value::Double(v) => float_cell(v),
        Value::Text(v) | Value::String(v) => v.into(),
        Value::Blob(v) => STANDARD.encode(v).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_native_cells_without_losing_precision_or_nulls() {
        assert_eq!(
            json_cell(Value::Int64(i64::MAX)),
            Json::from(i64::MAX.to_string())
        );
        assert_eq!(json_cell(Value::Timestamp(42)), Json::from(42));
        assert_eq!(json_cell(Value::Null), Json::Null);
        assert_eq!(json_cell(Value::Double(f64::NAN)), Json::from("NaN"));
        assert_eq!(json_cell(Value::Blob(vec![0, 255])), Json::from("AP8="));
    }
}
