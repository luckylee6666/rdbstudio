use crate::{
    db::{
        mongodb::{MongoFindResult, MongoIndexInfo},
        pool::DbPool,
    },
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
#[allow(clippy::too_many_arguments)]
pub async fn mongodb_find(
    state: State<'_, AppState>,
    id: String,
    database: String,
    collection: String,
    filter: String,
    skip: u32,
    limit: u32,
    sort: Option<String>,
    projection: Option<String>,
) -> AppResult<MongoFindResult> {
    mongo(&state, &id)?
        .find_with_options(
            &database,
            &collection,
            &filter,
            skip,
            limit,
            sort.as_deref(),
            projection.as_deref(),
        )
        .await
}

#[tauri::command]
pub async fn mongodb_aggregate(
    state: State<'_, AppState>,
    id: String,
    database: String,
    collection: String,
    pipeline: String,
) -> AppResult<MongoFindResult> {
    let allow_write = crate::commands::ensure_writable(&state, &id).is_ok();
    mongo(&state, &id)?
        .aggregate(&database, &collection, &pipeline, allow_write)
        .await
}

#[tauri::command]
pub async fn mongodb_list_indexes(
    state: State<'_, AppState>,
    id: String,
    database: String,
    collection: String,
) -> AppResult<Vec<MongoIndexInfo>> {
    mongo(&state, &id)?
        .list_indexes(&database, &collection)
        .await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn mongodb_create_index(
    state: State<'_, AppState>,
    id: String,
    database: String,
    collection: String,
    keys: String,
    name: Option<String>,
    unique: Option<bool>,
    sparse: Option<bool>,
) -> AppResult<()> {
    crate::commands::ensure_writable(&state, &id)?;
    mongo(&state, &id)?
        .create_index(
            &database,
            &collection,
            &keys,
            name.as_deref(),
            unique.unwrap_or(false),
            sparse.unwrap_or(false),
        )
        .await
}

#[tauri::command]
pub async fn mongodb_drop_index(
    state: State<'_, AppState>,
    id: String,
    database: String,
    collection: String,
    name: String,
) -> AppResult<()> {
    crate::commands::ensure_writable(&state, &id)?;
    mongo(&state, &id)?
        .drop_index(&database, &collection, &name)
        .await
}

#[tauri::command]
pub async fn mongodb_create_collection(
    state: State<'_, AppState>,
    id: String,
    database: String,
    collection: String,
) -> AppResult<()> {
    crate::commands::ensure_writable(&state, &id)?;
    mongo(&state, &id)?
        .create_collection(&database, &collection)
        .await
}

#[tauri::command]
pub async fn mongodb_drop_collection(
    state: State<'_, AppState>,
    id: String,
    database: String,
    collection: String,
) -> AppResult<()> {
    crate::commands::ensure_writable(&state, &id)?;
    mongo(&state, &id)?
        .drop_collection(&database, &collection)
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
