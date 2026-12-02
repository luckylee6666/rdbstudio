use crate::{
    db::{mongodb::MongoFindResult, pool::DbPool},
    error::{AppError, AppResult},
    state::AppState,
};
use tauri::State;

fn mongo(state: &AppState, id: &str) -> AppResult<crate::db::mongodb::MongoHandle> {
    match state
        .get_pool(id)
        .ok_or_else(|| AppError::msg("not connected"))?
    {
        DbPool::Mongo(handle) => Ok(handle),
        _ => Err(AppError::msg(
            "MongoDB command requires a MongoDB connection",
        )),
    }
}

#[tauri::command]
pub async fn mongodb_list_collections(
    state: State<'_, AppState>,
    id: String,
    database: String,
) -> AppResult<Vec<String>> {
    mongo(&state, &id)?.list_collections(&database).await
}

#[tauri::command]
pub async fn mongodb_find(
    state: State<'_, AppState>,
    id: String,
    database: String,
    collection: String,
    filter: String,
    skip: u32,
    limit: u32,
) -> AppResult<MongoFindResult> {
    mongo(&state, &id)?
        .find(&database, &collection, &filter, skip, limit)
        .await
}

#[tauri::command]
pub async fn mongodb_insert(
    state: State<'_, AppState>,
    id: String,
    database: String,
    collection: String,
    document: String,
) -> AppResult<()> {
    crate::commands::ensure_writable(&state, &id)?;
    mongo(&state, &id)?
        .insert(&database, &collection, &document)
        .await
}

#[tauri::command]
pub async fn mongodb_replace(
    state: State<'_, AppState>,
    id: String,
    database: String,
    collection: String,
    original: String,
    document: String,
) -> AppResult<()> {
    crate::commands::ensure_writable(&state, &id)?;
    mongo(&state, &id)?
        .replace(&database, &collection, &original, &document)
        .await
}

#[tauri::command]
pub async fn mongodb_delete(
    state: State<'_, AppState>,
    id: String,
    database: String,
    collection: String,
    original: String,
) -> AppResult<()> {
    crate::commands::ensure_writable(&state, &id)?;
    mongo(&state, &id)?
        .delete(&database, &collection, &original)
        .await
}
