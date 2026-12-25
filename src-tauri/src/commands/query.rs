use crate::db::exec::{execute, execute_readonly, QueryResult, RollbackState, ScriptOutcome};
use crate::error::{AppError, AppResult};
use crate::history::HistoryEntry;
use crate::state::AppState;
use tauri::State;
use std::sync::Arc;

#[tauri::command]
pub async fn execute_query(
    state: State<'_, AppState>,
    id: String,
    sql: String,
    query_id: Option<String>,
    session_id: Option<String>,
    record_history: Option<bool>,
) -> AppResult<QueryResult> {
    let generation = session_id.as_ref().map(|_| state.sessions.lease(&id)).transpose()?;
    let pool = state
        .get_pool(&id)
        .ok_or_else(|| AppError::msg("not connected"))?;
    if matches!(pool, crate::db::pool::DbPool::Iotdb(_)) {
        return Err(AppError::msg("use iotdb_query for IoTDB read-only queries"));
    }
    if matches!(pool, crate::db::pool::DbPool::Mongo(_)) {
        return crate::db::relational_only("SQL query execution");
    }

    // Connection-level read-only mode: classify the statement and reject
    // writes before anything reaches the driver. SQL uses the same detector
    // as the result-shape branch; Redis gets a command whitelist. The
    // classification is the first of two layers — the run below puts the
    // database itself in read-only mode.
    let read_only = state.store.get(&id).map(|c| c.read_only).unwrap_or(false);
    if read_only {
        let readonly_stmt = match &pool {
            crate::db::pool::DbPool::Redis(_) => crate::db::redis_ops::line_is_readonly(&sql),
            // MySQL editor SQL travels unprepared, so one round trip can carry
            // several statements while `is_readonly` only speaks for the
            // first — a trailing statement has to be refused outright.
            _ => crate::db::exec::is_single_statement(&sql) && crate::db::exec::is_readonly(&sql),
        };
        if !readonly_stmt {
            return Err(AppError::msg(
                "connection is read-only — write statements and multi-statement input are blocked",
            ));
        }
    }

    let at = chrono::Utc::now().to_rfc3339();

    // Run the query on its own task so `cancel_query` can abort it mid-flight.
    // Aborting drops the sqlx future; the underlying connection is closed
    // rather than returned to the pool, which is the safe teardown.
    //
    // The task waits on a one-shot gate so it cannot touch the database before
    // its id is registered: a duplicate id is rejected (and aborted) before it
    // starts, and a cancel arriving right after the spawn still lands.
    let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
    let id_for_task = id.clone();
    let task_sql = sql.clone();
    let sessions = Arc::clone(&state.sessions);
    let task = tokio::spawn(async move {
        if start_rx.await.is_err() {
            return Err(AppError::msg("query cancelled"));
        }
        if read_only {
            execute_readonly(&pool, &task_sql).await
        } else if let Some(session_id) = session_id {
            match sessions.execute(&id_for_task, &session_id, generation.expect("session lease"), &pool, &[task_sql], false).await? {
                ScriptOutcome::Ok { result, .. } => Ok(result),
                ScriptOutcome::Failed { error, .. } => Err(AppError::msg(error)),
            }
        } else {
            execute(&pool, &task_sql).await
        }
    });
    if let Some(qid) = query_id.as_deref() {
        if !state.register_query(qid, task.abort_handle()) {
            task.abort();
            return Err(AppError::msg("query id is already in use"));
        }
    }
    let _ = start_tx.send(());
    let result = match task.await {
        Ok(r) => r,
        Err(e) if e.is_cancelled() => Err(AppError::msg("query cancelled")),
        Err(e) => Err(AppError::msg(format!("query task failed: {e}"))),
    };
    if let Some(qid) = query_id.as_deref() {
        state.unregister_query(qid);
    }

    let entry = match &result {
        Ok(r) => HistoryEntry {
            id: uuid::Uuid::new_v4().to_string(),
            connection_id: id.clone(),
            sql: sql.clone(),
            elapsed_ms: r.elapsed_ms,
            row_count: Some(r.rows.len() as u64),
            rows_affected: r.rows_affected,
            error: None,
            at: at.clone(),
        },
        Err(e) => HistoryEntry {
            id: uuid::Uuid::new_v4().to_string(),
            connection_id: id.clone(),
            sql: sql.clone(),
            elapsed_ms: 0,
            row_count: None,
            rows_affected: None,
            error: Some(e.to_string()),
            at: at.clone(),
        },
    };
    // Background reads issued by the UI itself (key viewers, server
    // monitors) are not the user's queries and stay out of the history.
    if record_history.unwrap_or(true) {
        let _ = state.history.push(entry);
    }

    result
}

/// Atomic multi-statement execution: the whole script runs inside one backend
/// transaction (the editor's per-statement loop each autocommitted, so a
/// mid-script failure left earlier statements applied). Cancel/read-only/history
/// semantics mirror `execute_query`.
#[tauri::command]
pub async fn execute_script(
    state: State<'_, AppState>,
    id: String,
    sqls: Vec<String>,
    query_id: Option<String>,
    session_id: Option<String>,
    // False when the script drives its own BEGIN/COMMIT: it still runs on one
    // connection, but rdbstudio must not wrap (or roll back) it.
    atomic: bool,
    source_script: Option<bool>,
) -> AppResult<ScriptOutcome> {
    if matches!(state.get_pool(&id), Some(crate::db::pool::DbPool::Iotdb(_))) {
        return Err(AppError::msg("IoTDB only supports one read-only query through iotdb_query"));
    }
    if matches!(state.get_pool(&id), Some(crate::db::pool::DbPool::Mongo(_))) {
        return crate::db::relational_only("SQL script execution");
    }
    if source_script.unwrap_or(false) {
        return crate::commands::parameters::execute_parameter_query(state, id,
            crate::commands::parameters::ParameterRequest {
                sqls, parameters: vec![], query_id, session_id, atomic, generation: None, source_script: true,
            }).await;
    }
    if sqls.is_empty() || sqls.len() > 128 { return Err(AppError::msg("scripts must contain 1 to 128 statements")); }
    let generation = session_id.as_ref().map(|_| state.sessions.lease(&id)).transpose()?;
    let pool = state
        .get_pool(&id)
        .ok_or_else(|| AppError::msg("not connected"))?;

    let read_only = state.store.get(&id).map(|c| c.read_only).unwrap_or(false);
    if read_only {
        let all_readonly = match &pool {
            crate::db::pool::DbPool::Redis(_) => sqls
                .iter()
                .all(|s| crate::db::redis_ops::line_is_readonly(s)),
            _ => sqls.iter().all(|s| {
                crate::db::exec::is_single_statement(s) && crate::db::exec::is_readonly(s)
            }),
        };
        if !all_readonly {
            return Err(AppError::msg(
                "connection is read-only — write statements and multi-statement input are blocked",
            ));
        }
    }

    let at = chrono::Utc::now().to_rfc3339();
    let joined = sqls.join(";\n");

    let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
    let task_sqls = sqls.clone();
    let sessions = Arc::clone(&state.sessions);
    let id_for_task = id.clone();
    let task = tokio::spawn(async move {
        if start_rx.await.is_err() {
            return Err(AppError::msg("query cancelled"));
        }
        if read_only {
            // Nothing writes, so each statement runs behind the database's own
            // read-only mode instead of inside a transaction of ours.
            crate::db::exec::execute_script_readonly(&pool, &task_sqls).await
        } else if let Some(session_id) = session_id {
            sessions.execute(&id_for_task, &session_id, generation.expect("session lease"), &pool, &task_sqls, atomic).await
        } else {
            crate::db::exec::execute_script(&pool, &task_sqls, atomic).await
        }
    });
    if let Some(qid) = query_id.as_deref() {
        if !state.register_query(qid, task.abort_handle()) {
            task.abort();
            return Err(AppError::msg("query id is already in use"));
        }
    }
    let _ = start_tx.send(());
    let result = match task.await {
        Ok(r) => r,
        Err(e) if e.is_cancelled() => Err(AppError::msg("query cancelled")),
        Err(e) => Err(AppError::msg(format!("query task failed: {e}"))),
    };
    if let Some(qid) = query_id.as_deref() {
        state.unregister_query(qid);
    }

    // One history entry for the whole script.
    let entry = match &result {
        Ok(ScriptOutcome::Ok {
            result: r,
            total_affected,
            ..
        }) => HistoryEntry {
            id: uuid::Uuid::new_v4().to_string(),
            connection_id: id.clone(),
            sql: joined.clone(),
            elapsed_ms: r.elapsed_ms,
            row_count: Some(r.rows.len() as u64),
            rows_affected: Some(*total_affected),
            error: None,
            at: at.clone(),
        },
        Ok(ScriptOutcome::Failed {
            failed_index,
            statements,
            error,
            rollback,
        }) => HistoryEntry {
            id: uuid::Uuid::new_v4().to_string(),
            connection_id: id.clone(),
            sql: joined.clone(),
            elapsed_ms: 0,
            row_count: None,
            rows_affected: None,
            error: Some(format!(
                "statement {}/{}: {} ({})",
                failed_index + 1,
                statements,
                error,
                match rollback {
                    RollbackState::Complete => "rolled back",
                    RollbackState::Partial => "rollback incomplete — DDL committed implicitly",
                    RollbackState::SelfManaged => "script manages its own transaction",
                }
            )),
            at: at.clone(),
        },
        Err(e) => HistoryEntry {
            id: uuid::Uuid::new_v4().to_string(),
            connection_id: id.clone(),
            sql: joined.clone(),
            elapsed_ms: 0,
            row_count: None,
            rows_affected: None,
            error: Some(e.to_string()),
            at: at.clone(),
        },
    };
    let _ = state.history.push(entry);

    result
}

/// Atomic rename of a hash field / set member / zset member. The old frontend
/// flow issued delete-then-add command pairs, which could clobber an existing
/// target or drop the value on a race — this goes through a guarded Lua script.
#[tauri::command]
pub async fn redis_rename_member(
    state: State<'_, AppState>,
    id: String,
    key: String,
    kind: String,
    old_name: String,
    new_name: String,
) -> AppResult<()> {
    crate::commands::ensure_writable(&state, &id)?;
    let pool = state
        .get_pool(&id)
        .ok_or_else(|| AppError::msg("not connected"))?;
    match &pool {
        crate::db::pool::DbPool::Redis(h) => {
            crate::db::redis_ops::rename_member(h, &key, &kind, &old_name, &new_name).await
        }
        _ => Err(AppError::msg("not a Redis connection")),
    }
}

/// Resolve the connection to a Redis handle, rejecting non-Redis pools with a
/// clear error. Pairs with `ensure_writable` for every Redis write command.
fn redis_handle(state: &AppState, id: &str) -> AppResult<crate::db::pool::RedisHandle> {
    let pool = state
        .get_pool(id)
        .ok_or_else(|| AppError::msg("not connected"))?;
    match &pool {
        crate::db::pool::DbPool::Redis(h) => Ok(h.clone()),
        _ => Err(AppError::msg("not a Redis connection")),
    }
}

/// Create a new string/hash/list/set/zset key. Fails when the key already
/// exists; optional TTL is applied atomically with the creation.
// Tauri flattens each parameter into its own IPC argument; the shape is the
// frontend contract, so grouping them into a struct isn't worth the churn.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn redis_create_key(
    state: State<'_, AppState>,
    id: String,
    key: String,
    kind: String,
    value: String,
    field: Option<String>,
    score: Option<f64>,
    ttl_secs: Option<i64>,
) -> AppResult<()> {
    crate::commands::ensure_writable(&state, &id)?;
    let handle = redis_handle(&state, &id)?;
    crate::db::redis_ops::create_key(
        &handle,
        &key,
        &kind,
        &value,
        field.as_deref(),
        score,
        ttl_secs,
    )
    .await
}

/// Rename a key atomically, refusing to overwrite an existing destination.
#[tauri::command]
pub async fn redis_rename_key(
    state: State<'_, AppState>,
    id: String,
    key: String,
    new_key: String,
) -> AppResult<()> {
    crate::commands::ensure_writable(&state, &id)?;
    let handle = redis_handle(&state, &id)?;
    crate::db::redis_ops::rename_key(&handle, &key, &new_key).await
}

/// Set (`Some(seconds)`) or clear (`None`) a key's expiry. Returns whether the
/// key existed.
#[tauri::command]
pub async fn redis_set_ttl(
    state: State<'_, AppState>,
    id: String,
    key: String,
    ttl_secs: Option<i64>,
) -> AppResult<bool> {
    crate::commands::ensure_writable(&state, &id)?;
    let handle = redis_handle(&state, &id)?;
    crate::db::redis_ops::set_ttl(&handle, &key, ttl_secs).await
}

/// Delete one hash field / set member / zset member; returns the deleted count.
#[tauri::command]
pub async fn redis_delete_member(
    state: State<'_, AppState>,
    id: String,
    key: String,
    kind: String,
    member: String,
) -> AppResult<i64> {
    crate::commands::ensure_writable(&state, &id)?;
    let handle = redis_handle(&state, &id)?;
    crate::db::redis_ops::delete_member(&handle, &key, &kind, &member).await
}

/// Delete a key outright (`DEL`); returns 1 when it existed, 0 otherwise.
#[tauri::command]
pub async fn redis_delete_key(
    state: State<'_, AppState>,
    id: String,
    key: String,
) -> AppResult<i64> {
    crate::commands::ensure_writable(&state, &id)?;
    let handle = redis_handle(&state, &id)?;
    crate::db::redis_ops::delete_key(&handle, &key).await
}

#[tauri::command]
pub fn cancel_query(state: State<'_, AppState>, query_id: String) -> bool {
    state.cancel_query(&query_id)
}

#[tauri::command]
pub fn list_history(state: State<'_, AppState>, limit: Option<usize>) -> Vec<HistoryEntry> {
    state.history.list(limit.unwrap_or(100))
}

#[tauri::command]
pub fn clear_history(state: State<'_, AppState>) -> AppResult<()> {
    state.history.clear()
}

#[tauri::command]
pub async fn close_editor_session(state: State<'_, AppState>, session_id: String) -> AppResult<()> {
    state.sessions.close(&session_id).await;
    Ok(())
}

#[tauri::command]
pub async fn editor_session_status(state: State<'_, AppState>, session_id: String) -> AppResult<crate::db::sessions::SessionStatus> {
    Ok(state.sessions.status(&session_id).await)
}

#[tauri::command]
pub fn attach_editor_plan(state: State<'_, AppState>, id: String, source_session_id: String, plan_session_id: String, source_identity: String) -> AppResult<()> {
    let generation = state.sessions.lease(&id)?;
    state.get_pool(&id).ok_or_else(|| AppError::msg("not connected"))?;
    state.sessions.attach_plan(&id, &source_session_id, &plan_session_id, generation, &source_identity)
}

#[tauri::command]
pub fn editor_session_identity(state: State<'_, AppState>, id: String, session_id: String) -> AppResult<String> {
    let generation = state.sessions.lease(&id)?;
    state.get_pool(&id).ok_or_else(|| AppError::msg("not connected"))?;
    state.sessions.identity(&id, &session_id, generation)
}
