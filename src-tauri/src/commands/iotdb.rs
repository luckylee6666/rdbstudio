use crate::db::exec::QueryResult;
use crate::db::pool::DbPool;
use crate::error::{AppError, AppResult};
use crate::state::AppState;
use tauri::State;

/// IoTDB is deliberately exposed through a narrow command rather than the
/// relational editor/session pipeline. Tree RPC accepts a different grammar
/// and this integration is read-only by design.
#[tauri::command]
pub async fn iotdb_query(
    state: State<'_, AppState>,
    connection_id: String,
    sql: String,
) -> AppResult<QueryResult> {
    if sql.len() > 256 * 1024 {
        return Err(AppError::msg("IoTDB query exceeds the 256 KiB limit"));
    }
    if !iotdb_readonly_sql(&sql) {
        return Err(AppError::msg(
            "IoTDB supports one read-only SHOW or SELECT statement; writes and SELECT INTO are blocked",
        ));
    }
    let pool = state
        .get_pool(&connection_id)
        .ok_or_else(|| AppError::msg("not connected"))?;
    let DbPool::Iotdb(handle) = pool else {
        return Err(AppError::msg("iotdb_query requires an IoTDB connection"));
    };
    handle.query(&sql).await
}

fn iotdb_readonly_sql(sql: &str) -> bool {
    if !crate::db::exec::is_single_statement(sql) || !crate::db::exec::is_readonly(sql) {
        return false;
    }
    matches!(
        crate::db::exec::first_keyword(sql).as_str(),
        "SELECT" | "SHOW"
    )
}

#[cfg(test)]
mod tests {
    use super::iotdb_readonly_sql;

    #[test]
    fn accepts_only_single_safe_show_or_select() {
        for sql in [
            "SHOW DATABASES",
            "/* inspect */ SELECT * FROM root.**",
            "SELECT s1 FROM root.sg.d",
        ] {
            assert!(iotdb_readonly_sql(sql), "{sql}");
        }
        for sql in [
            "INSERT INTO root.sg.d(time,s1) VALUES(1,1)",
            "SELECT * INTO root.sg.copy FROM root.sg.d",
            "SHOW DATABASES; DELETE FROM root.sg.d",
            "CREATE DATABASE root.sg",
            "EXPLAIN SELECT * FROM root.sg.d",
        ] {
            assert!(!iotdb_readonly_sql(sql), "{sql}");
        }
    }
}
