use crate::db::{build_url_with, pool::DbPool, ssh, target_addr};
use crate::error::{AppError, AppResult};
use crate::model::{ConnectionConfig, ConnectionSummary, DriverKind};
use crate::secret;
use crate::state::AppState;
use crate::store::ConnectionStore;
use std::sync::Arc;
use std::time::Duration;
use tauri::State;

const CONNECTION_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(20);

/// Keychain entry id for a connection's SSH password/passphrase (kept separate
/// from the DB password stored under the bare connection id).
fn ssh_secret_id(id: &str) -> String {
    format!("{id}::ssh")
}

trait SecretBackend {
    fn read(&self, id: &str) -> AppResult<Option<String>>;
    fn write(&self, id: &str, password: &str) -> AppResult<()>;
    fn delete(&self, id: &str) -> AppResult<()>;
}

struct OsSecretBackend;

impl SecretBackend for OsSecretBackend {
    fn read(&self, id: &str) -> AppResult<Option<String>> {
        secret::read_password(id)
    }

    fn write(&self, id: &str, password: &str) -> AppResult<()> {
        secret::store_password(id, password)
    }

    fn delete(&self, id: &str) -> AppResult<()> {
        secret::delete_password(id)
    }
}

fn read_database_password(
    config: &ConnectionConfig,
    backend: &impl SecretBackend,
) -> AppResult<Option<String>> {
    // SQLite opens a local file and never consumes a database password.
    // Do not make local connections depend on an OS credential service.
    if config.driver == DriverKind::Sqlite {
        Ok(None)
    } else {
        backend.read(&config.id)
    }
}

struct SecretChange {
    id: String,
    password: String,
    previous: Option<String>,
}

fn restore_secret(backend: &impl SecretBackend, change: &SecretChange) {
    let _ = match change.previous.as_deref() {
        Some(password) => backend.write(&change.id, password),
        None => backend.delete(&change.id),
    };
}

fn save_connection_inner(
    store: &ConnectionStore,
    mut config: ConnectionConfig,
    backend: &impl SecretBackend,
) -> AppResult<ConnectionConfig> {
    if config.id.is_empty() {
        config.id = uuid::Uuid::new_v4().to_string();
    }
    // SQLite opens a local file and never uses an SSH tunnel; clear any stale
    // tunnel config carried over when switching a connection's driver.
    if config.driver == DriverKind::Sqlite {
        config.ssh = None;
    }

    let mut changes = Vec::new();
    if let Some(password) = config.password.as_deref().filter(|s| !s.is_empty()) {
        changes.push(SecretChange {
            id: config.id.clone(),
            password: password.to_string(),
            previous: backend.read(&config.id)?,
        });
    }
    if let Some(password) = config
        .ssh
        .as_ref()
        .and_then(|ssh| ssh.password.as_deref())
        .filter(|s| !s.is_empty())
    {
        let id = ssh_secret_id(&config.id);
        changes.push(SecretChange {
            previous: backend.read(&id)?,
            id,
            password: password.to_string(),
        });
    }

    for (applied, change) in changes.iter().enumerate() {
        if let Err(error) = backend.write(&change.id, &change.password) {
            for previous in changes[..applied].iter().rev() {
                restore_secret(backend, previous);
            }
            return Err(error);
        }
    }

    match store.upsert(config) {
        Ok(saved) => Ok(saved),
        Err(error) => {
            for change in changes.iter().rev() {
                restore_secret(backend, change);
            }
            Err(error)
        }
    }
}

#[tauri::command]
pub fn list_connections(state: State<'_, AppState>) -> Vec<ConnectionConfig> {
    state.store.list()
}

fn connection_target_signature(config: &ConnectionConfig) -> serde_json::Value {
    let mut value = serde_json::to_value(config).unwrap_or_default();
    if let Some(object) = value.as_object_mut() {
        for key in ["name", "group", "pinned", "color", "password"] {
            object.remove(key);
        }
        if let Some(ssh) = object.get_mut("ssh").and_then(serde_json::Value::as_object_mut) {
            ssh.remove("password");
            let blank_key_path = ssh
                .get("key_path")
                .is_some_and(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()));
            if blank_key_path {
                ssh.remove("key_path");
            }
        }
    }
    value
}

#[tauri::command]
pub async fn save_connection(
    state: State<'_, AppState>,
    mut config: ConnectionConfig,
) -> AppResult<ConnectionConfig> {
    let _file_lifecycle_guard = crate::state::sqlite_file_operation_lock().lock().await;
    if config.driver == DriverKind::Sqlite {
        config.ssh = None;
    }
    let before = state.store.get(&config.id);
    let credentials_changed = config.password.as_deref().is_some_and(|s| !s.is_empty()) || config.ssh.as_ref().and_then(|s| s.password.as_deref()).is_some_and(|s| !s.is_empty());
    let target_changed = before.as_ref().is_some_and(|old| credentials_changed || connection_target_signature(old) != connection_target_signature(&config));
    // Persist secrets first and roll them back if a later keychain or config
    // write fails. A failed Save must never leave a changed config on disk.
    let saved = save_connection_inner(&state.store, config, &OsSecretBackend)?;
    if before.as_ref().is_some_and(|old| old.ssh.is_some()) && saved.ssh.is_none() {
        let _ = secret::delete_password(&ssh_secret_id(&saved.id));
    }
    // An MCP grant authorizes the exact target the user reviewed. Any edit to
    // that connection must require a fresh authorization rather than letting
    // an older token silently inherit a different host/database/identity.
    state.mcp.revoke_connection(&saved.id);
    if target_changed {
        crate::commands::redis_tools::stop_redis_subscriptions_for_connection(&saved.id);
        state.sessions.close_connection(&saved.id).await;
        if let Some(pool) = state.remove_pool(&saved.id) { pool.close().await; }
        state.remove_tunnel(&saved.id);
    }
    Ok(saved)
}

#[tauri::command]
pub async fn delete_connection(state: State<'_, AppState>, id: String) -> AppResult<bool> {
    let _file_lifecycle_guard = crate::state::sqlite_file_operation_lock().lock().await;
    state.mcp.revoke_connection(&id);
    crate::commands::redis_tools::stop_redis_subscriptions_for_connection(&id);
    state.sessions.close_connection(&id).await;
    let _ = secret::delete_password(&id);
    let _ = secret::delete_password(&ssh_secret_id(&id));
    if let Some(pool) = state.remove_pool(&id) {
        pool.close().await;
    }
    // Drop any live tunnel for this connection.
    let _ = state.remove_tunnel(&id);
    state.store.remove(&id)
}

/// Fill blank password fields from the keychain when the config already has
/// an id (edit-dialog "test" leaves the boxes empty to mean "keep stored").
fn hydrate_secrets_for_test(config: &mut ConnectionConfig) -> AppResult<()> {
    hydrate_secrets_for_test_with_backend(config, &OsSecretBackend)
}

fn hydrate_secrets_for_test_with_backend(
    config: &mut ConnectionConfig,
    backend: &impl SecretBackend,
) -> AppResult<()> {
    if config.id.is_empty() {
        return Ok(());
    }
    let db_blank = config
        .password
        .as_deref()
        .map(str::is_empty)
        .unwrap_or(true);
    if db_blank {
        if let Some(pw) = read_database_password(config, backend)? {
            config.password = Some(pw);
        }
    }
    if let Some(ssh) = config.ssh.as_mut() {
        let ssh_blank = ssh.password.as_deref().map(str::is_empty).unwrap_or(true);
        if ssh_blank {
            if let Some(pw) = backend.read(&ssh_secret_id(&config.id))? {
                ssh.password = Some(pw);
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn test_connection(mut config: ConnectionConfig) -> AppResult<String> {
    let _sqlite_file_guard = if config.driver == DriverKind::Sqlite {
        config.ssh = None;
        Some(crate::state::sqlite_file_operation_lock().lock().await)
    } else {
        None
    };
    hydrate_secrets_for_test(&mut config)?;
    tokio::time::timeout(CONNECTION_ATTEMPT_TIMEOUT, test_connection_inner(&config))
        .await
        .map_err(|_| connection_timeout_error())?
}

async fn test_connection_inner(config: &ConnectionConfig) -> AppResult<String> {
    // If an SSH tunnel is configured, stand it up for the duration of the test
    // (the secret travels inline on the test request). `_tunnel` holds the
    // forward open; dropping it at scope end tears it down.
    let _tunnel;
    let url = if let Some(ssh_cfg) = config
        .ssh
        .as_ref()
        .filter(|_| config.driver != DriverKind::Sqlite)
    {
        let (db_host, db_port) = target_addr(config);
        let secret = ssh_cfg.password.as_deref().filter(|s| !s.is_empty());
        let tunnel = ssh::open(ssh_cfg, &db_host, db_port, secret).await?;
        let local = (tunnel.local_host.clone(), tunnel.local_port);
        _tunnel = tunnel;
        build_url_with(config, Some((local.0.as_str(), local.1)))?
    } else {
        build_url_with(config, None)?
    };
    let pool = DbPool::connect(config.driver, &url).await?;
    let v = crate::db::meta::server_version(&pool).await?;
    pool.close().await;
    Ok(v)
}

#[tauri::command]
pub async fn connect(state: State<'_, AppState>, id: String) -> AppResult<ConnectionSummary> {
    connect_stored(&state, &id).await
}

struct ConnectAttemptGuard<'a> {
    state: &'a AppState,
    id: &'a str,
}

impl Drop for ConnectAttemptGuard<'_> {
    fn drop(&mut self) {
        self.state.end_connect(self.id);
    }
}

/// Connect using the persisted configuration and keychain secrets. Shared by
/// the renderer command and the local MCP bridge so credentials never need to
/// cross either IPC boundary.
pub(crate) async fn connect_stored(state: &AppState, id: &str) -> AppResult<ConnectionSummary> {
    // Preserve the duplicate-attempt rejection while waiting for the global
    // lifecycle lock. The guard also clears the marker if this future is
    // cancelled during the wait or while connecting.
    if !state.begin_connect(id) {
        return Err(AppError::msg("a connection attempt is already in progress"));
    }
    let _attempt = ConnectAttemptGuard { state, id };
    let _file_lifecycle_guard = crate::state::sqlite_file_operation_lock().lock().await;
    // A second connect for the same id while one is in flight (double-click,
    // impatient retry during a slow SSH handshake) would stack a duplicate
    // tunnel/pool and race the state inserts — reject it instead.
    tokio::time::timeout(CONNECTION_ATTEMPT_TIMEOUT, connect_inner(state, id))
        .await
        .unwrap_or_else(|_| Err(connection_timeout_error()))
}

fn connection_timeout_error() -> AppError {
    AppError::msg(format!(
        "Connection attempt timed out after {} seconds",
        CONNECTION_ATTEMPT_TIMEOUT.as_secs()
    ))
}

async fn connect_inner(state: &AppState, id: &str) -> AppResult<ConnectionSummary> {
    let mut cfg = state
        .store
        .get(id)
        .ok_or_else(|| AppError::msg(format!("connection {} not found", id)))?;
    cfg.password = read_database_password(&cfg, &OsSecretBackend)?;

    // If this id is already connected (frontend double-click, retry, or a
    // reconnect that didn't go through `disconnect`), tear down the existing
    // pool/tunnel first. A plain re-insert would drop the old DbPool without
    // running its async `close()`, leaking sqlx connections / server sessions,
    // and would stack a second SSH forward. Mirrors `disconnect`'s ordering.
    crate::commands::redis_tools::stop_redis_subscriptions_for_connection(id);
    state.sessions.close_connection(id).await;
    if let Some(old) = state.remove_pool(id) {
        old.close().await;
    }
    let _ = state.remove_tunnel(id);

    // Establish an SSH tunnel first if configured, then point the pool at the
    // local forwarded endpoint. The tunnel is stored alongside the pool so it
    // lives exactly as long as the connection.
    let mut tunnel: Option<Arc<ssh::Tunnel>> = None;
    let url = if let Some(ssh_cfg) = cfg
        .ssh
        .clone()
        .filter(|_| cfg.driver != DriverKind::Sqlite)
    {
        let secret = secret::read_password(&ssh_secret_id(id))?;
        let (db_host, db_port) = target_addr(&cfg);
        let t = ssh::open(&ssh_cfg, &db_host, db_port, secret.as_deref()).await?;
        let local = (t.local_host.clone(), t.local_port);
        tunnel = Some(Arc::new(t));
        build_url_with(&cfg, Some((local.0.as_str(), local.1)))?
    } else {
        build_url_with(&cfg, None)?
    };

    // On pool failure the `tunnel` binding drops here, closing the forward.
    let pool = DbPool::connect(cfg.driver, &url).await?;
    let version = crate::db::meta::server_version(&pool).await.ok();
    if let Some(t) = tunnel {
        state.insert_tunnel(id.to_string(), t);
    }
    state.insert_pool(id.to_string(), pool);
    state.sessions.mark_connected(id);
    Ok(ConnectionSummary {
        id: id.to_string(),
        connected: true,
        server_version: version,
    })
}

#[tauri::command]
pub async fn disconnect(state: State<'_, AppState>, id: String) -> AppResult<()> {
    let _file_lifecycle_guard = crate::state::sqlite_file_operation_lock().lock().await;
    crate::commands::redis_tools::stop_redis_subscriptions_for_connection(&id);
    state.sessions.close_connection(&id).await;
    if let Some(pool) = state.remove_pool(&id) {
        pool.close().await;
    }
    // Tear down the tunnel after the pool is closed.
    let _ = state.remove_tunnel(&id);
    Ok(())
}

#[tauri::command]
pub async fn connection_status(
    state: State<'_, AppState>,
    id: String,
) -> AppResult<ConnectionSummary> {
    let pool = state.get_pool(&id);
    Ok(connection_summary(id, pool).await)
}

async fn connection_summary(id: String, pool: Option<DbPool>) -> ConnectionSummary {
    let connected = pool.is_some();
    let server_version = match pool {
        Some(pool) => tokio::time::timeout(
            Duration::from_secs(3),
            crate::db::meta::server_version(&pool),
        )
        .await
        .ok()
        .and_then(Result::ok),
        None => None,
    };
    ConnectionSummary {
        id,
        connected,
        server_version,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DriverKind, SshConfig};
    use parking_lot::Mutex;
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeSecrets {
        values: Mutex<HashMap<String, String>>,
        reads: Mutex<Vec<String>>,
        fail_read: Mutex<Option<String>>,
        fail_write: Mutex<Option<String>>,
    }

    impl SecretBackend for FakeSecrets {
        fn read(&self, id: &str) -> AppResult<Option<String>> {
            self.reads.lock().push(id.to_owned());
            if self.fail_read.lock().as_deref() == Some(id) {
                return Err(AppError::msg("injected keychain read failure"));
            }
            Ok(self.values.lock().get(id).cloned())
        }

        fn write(&self, id: &str, password: &str) -> AppResult<()> {
            if self.fail_write.lock().as_deref() == Some(id) {
                return Err(AppError::msg("injected keychain failure"));
            }
            self.values
                .lock()
                .insert(id.to_string(), password.to_string());
            Ok(())
        }

        fn delete(&self, id: &str) -> AppResult<()> {
            self.values.lock().remove(id);
            Ok(())
        }
    }

    fn config(id: &str, name: &str) -> ConnectionConfig {
        ConnectionConfig {
            id: id.into(),
            name: name.into(),
            driver: DriverKind::Postgres,
            host: Some("localhost".into()),
            port: Some(5432),
            database: Some("postgres".into()),
            username: Some("user".into()),
            file_path: None,
            color: None,
            pinned: false,
            group: None,
            ssl_mode: Some("disable".into()),
            read_only: false,
            ssh: None,
            password: None,
        }
    }

    #[test]
    fn sqlite_database_password_does_not_access_the_keychain() {
        let mut cfg = config("sqlite-no-keychain", "SQLite");
        cfg.driver = DriverKind::Sqlite;
        let backend = FakeSecrets::default();
        *backend.fail_read.lock() = Some(cfg.id.clone());

        assert!(read_database_password(&cfg, &backend).unwrap().is_none());
        hydrate_secrets_for_test_with_backend(&mut cfg, &backend).unwrap();
        assert!(cfg.password.is_none());
        assert!(backend.reads.lock().is_empty());
    }

    #[test]
    fn network_database_passwords_still_load_and_propagate_keychain_failures() {
        for driver in [DriverKind::Postgres, DriverKind::Mysql, DriverKind::Redis] {
            let mut cfg = config("network-db", "Network DB");
            cfg.driver = driver;
            let backend = FakeSecrets::default();
            backend
                .values
                .lock()
                .insert(cfg.id.clone(), "fixture-password".into());
            assert_eq!(
                read_database_password(&cfg, &backend).unwrap().as_deref(),
                Some("fixture-password")
            );
            hydrate_secrets_for_test_with_backend(&mut cfg, &backend).unwrap();
            assert_eq!(cfg.password.as_deref(), Some("fixture-password"));

            *backend.fail_read.lock() = Some(cfg.id.clone());
            assert!(read_database_password(&cfg, &backend).is_err());
            // A user-provided password stays usable without consulting a
            // stored credential; a blank edit still requires the keychain.
            hydrate_secrets_for_test_with_backend(&mut cfg, &backend).unwrap();
            cfg.password = Some(String::new());
            assert!(hydrate_secrets_for_test_with_backend(&mut cfg, &backend).is_err());
        }
    }

    #[test]
    fn sqlite_database_password_skip_does_not_skip_separate_ssh_credentials() {
        let mut cfg = config("sqlite-with-ssh", "SQLite SSH");
        cfg.driver = DriverKind::Sqlite;
        cfg.ssh = Some(SshConfig {
            host: "bastion.example.invalid".into(),
            port: 22,
            username: "fixture-user".into(),
            auth: Some("password".into()),
            key_path: None,
            password: None,
        });
        let backend = FakeSecrets::default();
        *backend.fail_read.lock() = Some(cfg.id.clone());
        let ssh_id = ssh_secret_id(&cfg.id);
        backend
            .values
            .lock()
            .insert(ssh_id.clone(), "fixture-ssh-password".into());

        hydrate_secrets_for_test_with_backend(&mut cfg, &backend).unwrap();
        assert!(cfg.password.is_none());
        assert_eq!(
            cfg.ssh.as_ref().unwrap().password.as_deref(),
            Some("fixture-ssh-password")
        );
        assert_eq!(*backend.reads.lock(), vec![ssh_id.clone()]);

        cfg.ssh.as_mut().unwrap().password = None;
        *backend.fail_read.lock() = Some(ssh_id);
        assert!(hydrate_secrets_for_test_with_backend(&mut cfg, &backend).is_err());
    }

    #[tokio::test]
    async fn connection_summary_includes_live_sqlite_version() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();

        let summary = connection_summary(
            "sqlite-1".into(),
            Some(DbPool::Sqlite(pool.clone())),
        )
        .await;

        assert!(summary.connected);
        assert!(summary
            .server_version
            .as_deref()
            .is_some_and(|version| version.starts_with("SQLite ")));
        pool.close().await;
    }

    #[tokio::test]
    async fn connection_summary_without_pool_is_disconnected_without_version() {
        let summary = connection_summary("sqlite-1".into(), None).await;

        assert!(!summary.connected);
        assert!(summary.server_version.is_none());
    }

    #[test]
    fn failed_ssh_secret_write_rolls_back_db_secret_and_config() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::load(dir.path()).unwrap();
        store.upsert(config("conn-1", "before")).unwrap();

        let backend = FakeSecrets::default();
        backend
            .values
            .lock()
            .insert("conn-1".into(), "old-db".into());
        backend
            .values
            .lock()
            .insert("conn-1::ssh".into(), "old-ssh".into());
        *backend.fail_write.lock() = Some("conn-1::ssh".into());

        let mut edited = config("conn-1", "after");
        edited.password = Some("new-db".into());
        edited.ssh = Some(SshConfig {
            host: "bastion".into(),
            port: 22,
            username: "ssh-user".into(),
            auth: Some("password".into()),
            key_path: None,
            password: Some("new-ssh".into()),
        });

        assert!(save_connection_inner(&store, edited, &backend).is_err());
        assert_eq!(store.get("conn-1").unwrap().name, "before");
        assert_eq!(backend.values.lock().get("conn-1").unwrap(), "old-db");
        assert_eq!(backend.values.lock().get("conn-1::ssh").unwrap(), "old-ssh");
    }

    #[test]
    fn new_connection_gets_one_id_for_config_and_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::load(dir.path()).unwrap();
        let backend = FakeSecrets::default();
        let mut new_config = config("", "new");
        new_config.password = Some("db-secret".into());

        let saved = save_connection_inner(&store, new_config, &backend).unwrap();
        assert!(!saved.id.is_empty());
        assert!(store.get(&saved.id).is_some());
        assert_eq!(backend.values.lock().get(&saved.id).unwrap(), "db-secret");
    }

    #[tokio::test]
    async fn connect_stored_waits_for_sqlite_file_lifecycle_lock() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("connect-after-restore.db");
        let store = ConnectionStore::load(dir.path()).unwrap();
        let mut cfg = config("restore-race-test", "SQLite race test");
        cfg.driver = DriverKind::Sqlite;
        cfg.file_path = Some(database.to_string_lossy().into_owned());
        cfg.host = None;
        cfg.port = None;
        cfg.database = None;
        cfg.username = None;
        store.upsert(cfg).unwrap();
        let state = Arc::new(AppState::new(
            store,
            crate::history::HistoryStore::load(dir.path()).unwrap(),
            crate::store::SnippetStore::load(dir.path()).unwrap(),
        ));

        let lifecycle_guard = crate::state::sqlite_file_operation_lock().lock().await;
        let task_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            connect_stored(&task_state, "restore-race-test").await
        });
        while !state.connecting.read().contains("restore-race-test") {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "connect must wait for restore's lock");
        assert!(
            !database.exists(),
            "the SQLite file must not be opened before restore releases the lock"
        );

        drop(lifecycle_guard);
        task.await.unwrap().unwrap();
        let pool = state
            .remove_pool("restore-race-test")
            .expect("successful connect registers its pool");
        pool.close().await;
    }

    #[test]
    fn save_sqlite_connection_clears_stale_ssh_without_writing_ssh_secret() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::load(dir.path()).unwrap();
        let backend = FakeSecrets::default();
        let mut cfg = config("sqlite-stale-ssh", "Local DB");
        cfg.driver = DriverKind::Sqlite;
        cfg.file_path = Some(dir.path().join("local.db").to_string_lossy().into_owned());
        cfg.ssh = Some(SshConfig {
            host: "bastion.example.invalid".into(),
            port: 22,
            username: "ops".into(),
            auth: Some("password".into()),
            key_path: None,
            password: Some("ssh-secret".into()),
        });

        let saved = save_connection_inner(&store, cfg, &backend).unwrap();
        assert!(saved.ssh.is_none());
        assert!(store.get("sqlite-stale-ssh").unwrap().ssh.is_none());
        assert!(backend.values.lock().is_empty());
        assert!(backend.reads.lock().is_empty());
    }

    #[tokio::test]
    async fn connect_sqlite_ignores_legacy_ssh_field_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("legacy-ssh.db");
        let store = ConnectionStore::load(dir.path()).unwrap();
        let mut cfg = config("sqlite-legacy-ssh", "Legacy SQLite");
        cfg.driver = DriverKind::Sqlite;
        cfg.file_path = Some(database.to_string_lossy().into_owned());
        cfg.ssh = Some(SshConfig {
            host: "127.0.0.1".into(),
            port: 1,
            username: "nobody".into(),
            auth: Some("key".into()),
            key_path: None,
            password: None,
        });
        store.upsert(cfg).unwrap();
        let state = Arc::new(AppState::new(
            store,
            crate::history::HistoryStore::load(dir.path()).unwrap(),
            crate::store::SnippetStore::load(dir.path()).unwrap(),
        ));

        let summary = connect_stored(&state, "sqlite-legacy-ssh").await.unwrap();
        assert!(summary.connected);
        assert!(state.remove_tunnel("sqlite-legacy-ssh").is_none());
        state.remove_pool("sqlite-legacy-ssh").unwrap().close().await;
    }

    #[test]
    fn target_signature_ignores_blank_ssh_password_and_key_path_but_tracks_real_changes() {
        let mut stored = config("pg-ssh", "Before");
        stored.ssh = Some(SshConfig {
            host: "bastion.example".into(),
            port: 22,
            username: "ops".into(),
            auth: Some("key".into()),
            key_path: None,
            password: None,
        });
        let mut renamed = stored.clone();
        renamed.name = "After".into();
        renamed.ssh.as_mut().unwrap().password = Some(String::new());
        renamed.ssh.as_mut().unwrap().key_path = Some("   ".into());
        assert_eq!(
            connection_target_signature(&stored),
            connection_target_signature(&renamed)
        );

        let mut port_changed = stored.clone();
        port_changed.ssh.as_mut().unwrap().port = 2222;
        assert_ne!(
            connection_target_signature(&stored),
            connection_target_signature(&port_changed)
        );

        let mut auth_changed = stored.clone();
        auth_changed.ssh.as_mut().unwrap().auth = Some("password".into());
        assert_ne!(
            connection_target_signature(&stored),
            connection_target_signature(&auth_changed)
        );

        let mut key_changed = stored.clone();
        key_changed.ssh.as_mut().unwrap().key_path = Some("/tmp/id_ed25519".into());
        assert_ne!(
            connection_target_signature(&stored),
            connection_target_signature(&key_changed)
        );
    }
}
