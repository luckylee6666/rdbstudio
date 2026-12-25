//! Full-stack smoke test on a real on-disk SQLite database.
//!
//! Drives the same code paths the Tauri commands invoke, in the order a user
//! would: connect → list_tables/columns → execute query → fetch_table_data
//! → apply_edits → describe_table / show_ddl → export_table → import_csv
//! → generate_alter_ddl + apply_alter_ddl. If anything regresses end-to-end,
//! this test catches it without needing the GUI.

use rdbstudio_lib::db::{
    self,
    alter::{self, ColumnEdit, DesignerChange},
    data::{self, Edit, EditBatch, FilterOp, TableQuery},
    design,
    exec::{self, is_readonly, ScriptOutcome},
    io::{self, ExportFormat, ExportOptions, ImportCsvOptions, ImportMode},
    meta,
    pool::DbPool,
};
use rdbstudio_lib::model::{ConnectionConfig, DriverKind};
use serde_json::{json, Value};
use tempfile::TempDir;

fn cfg_for(path: &std::path::Path) -> ConnectionConfig {
    ConnectionConfig {
        id: "test".into(),
        name: "test".into(),
        driver: DriverKind::Sqlite,
        host: None,
        port: None,
        database: None,
        username: None,
        file_path: Some(path.to_string_lossy().into()),
        color: None,
        pinned: false,
        group: None,
        ssl_mode: None,
        read_only: false,
        ssh: None,
        password: None,
    }
}

async fn setup() -> (TempDir, DbPool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("e2e.sqlite");
    let cfg = cfg_for(&db_path);
    let url = db::build_url(&cfg).expect("build url");
    let pool = DbPool::connect(DriverKind::Sqlite, &url)
        .await
        .expect("open sqlite file");

    // Bootstrap a small schema. Done via raw SQL through the same
    // execute path the UI uses.
    exec::execute(
        &pool,
        "CREATE TABLE users (\
            id INTEGER PRIMARY KEY, \
            name TEXT NOT NULL, \
            age INTEGER, \
            email TEXT\
         )",
    )
    .await
    .expect("create users");
    exec::execute(
        &pool,
        "INSERT INTO users (id, name, age, email) VALUES \
            (1, 'Alice', 30, 'alice@example.com'), \
            (2, 'Bob', 25, NULL), \
            (3, 'Carol', NULL, 'carol@example.com')",
    )
    .await
    .expect("seed users");

    (dir, pool)
}

#[tokio::test]
async fn server_version_reports_sqlite() {
    let (_dir, pool) = setup().await;
    let v = meta::server_version(&pool).await.expect("version");
    assert!(v.starts_with("SQLite "), "expected SQLite version, got {v}");
}

#[tokio::test]
async fn list_tables_lists_users_with_metadata() {
    let (_dir, pool) = setup().await;
    let tables = meta::list_tables(&pool, None).await.expect("list_tables");
    let users = tables
        .iter()
        .find(|e| e.name == "users")
        .expect("users table");
    assert_eq!(users.kind, "table");

    let cols = meta::list_columns(&pool, None, "users")
        .await
        .expect("list_columns");
    assert_eq!(cols.len(), 4);
    let id = cols.iter().find(|c| c.name == "id").unwrap();
    assert!(id.is_primary_key, "id should be the PK");
    let name = cols.iter().find(|c| c.name == "name").unwrap();
    assert!(!name.nullable, "name was declared NOT NULL");
}

#[tokio::test]
async fn execute_count_returns_integer_not_null() {
    // Regression: SQLite's `count(*)` column has empty/NULL type info; the
    // decoder must still surface the integer value, not Json::Null.
    let (_dir, pool) = setup().await;
    let r = exec::execute(&pool, "SELECT count(*) AS n FROM users")
        .await
        .expect("execute count");
    assert_eq!(r.columns.len(), 1);
    assert_eq!(r.rows.len(), 1);
    let n = &r.rows[0][0];
    assert_eq!(
        n.as_i64(),
        Some(3),
        "expected count=3 but got {:?}",
        n
    );
}

#[tokio::test]
async fn is_readonly_routes_select_to_decoder() {
    assert!(is_readonly("SELECT * FROM users"));
    assert!(!is_readonly("INSERT INTO users (id) VALUES (99)"));
}

#[tokio::test]
async fn fetch_with_filter_and_order_returns_subset() {
    let (_dir, pool) = setup().await;
    let q = TableQuery {
        schema: None,
        table: "users".into(),
        limit: 10,
        offset: 0,
        order_by: Some(data::OrderBy {
            column: "id".into(),
            direction: data::SortDir::Desc,
        }),
        order_by_multi: vec![],
        filters: vec![data::Filter {
            column: "age".into(),
            op: FilterOp::Gte,
            value: Some("25".into()),
        }],
        filter_logic: Default::default(),
        where_raw: None,
    };
    let r = data::fetch(&pool, &q).await.expect("fetch");
    assert_eq!(r.rows.len(), 2, "Alice + Bob match age >= 25");
    let first_id = r.rows[0][0].as_i64();
    assert_eq!(first_id, Some(2), "DESC order should put Bob (id=2) first");

    let n = data::count(&pool, &q).await.expect("count");
    assert_eq!(n, 2);
}

#[tokio::test]
async fn apply_edits_inserts_updates_and_deletes_then_persists() {
    let (_dir, pool) = setup().await;
    let batch = EditBatch {
        schema: None,
        table: "users".into(),
        edits: vec![
            Edit::Insert {
                values: vec![
                    ("id".into(), json!(4)),
                    ("name".into(), json!("Dave")),
                    ("age".into(), json!(40)),
                    ("email".into(), Value::Null),
                ],
            },
            Edit::Update {
                pk: vec![("id".into(), json!(2))],
                set: vec![("email".into(), json!("bob@example.com"))],
            },
            Edit::Delete {
                pk: vec![("id".into(), json!(3))],
            },
        ],
    };
    let r = data::apply_edits(&pool, &batch).await.expect("apply_edits");
    assert!(r.ok, "{:?}", r.error);
    assert_eq!(r.applied, 3);

    // Verify persisted state.
    let after = exec::execute(&pool, "SELECT id, name, email FROM users ORDER BY id")
        .await
        .expect("select after edits");
    let ids: Vec<i64> = after
        .rows
        .iter()
        .map(|r| r[0].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![1, 2, 4], "Carol gone, Dave added");
    let bob = after
        .rows
        .iter()
        .find(|r| r[0].as_i64() == Some(2))
        .unwrap();
    assert_eq!(bob[2].as_str(), Some("bob@example.com"));
}

#[tokio::test]
async fn drop_object_removes_table_and_view() {
    // Exercises the exact path the drop_object command uses: build the DROP
    // statement with data::drop_sql, run it through alter::apply_statements.
    let (_dir, pool) = setup().await;
    exec::execute(&pool, "CREATE TABLE tmp_drop (id INTEGER PRIMARY KEY, n INTEGER)")
        .await
        .expect("create tmp_drop");
    exec::execute(&pool, "CREATE VIEW v_tmp AS SELECT id FROM tmp_drop")
        .await
        .expect("create v_tmp");

    let names = |entries: &[rdbstudio_lib::model::TreeEntry]| {
        entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>()
    };
    let before = meta::list_tables(&pool, None).await.expect("list before");
    assert!(names(&before).contains(&"tmp_drop".to_string()));
    assert!(names(&before).contains(&"v_tmp".to_string()));

    // Drop the view first, then the table — same SQL the command emits.
    let drop_view = data::drop_sql(DriverKind::Sqlite, None, "v_tmp", true);
    let drop_table = data::drop_sql(DriverKind::Sqlite, None, "tmp_drop", false);
    assert_eq!(drop_view, "DROP VIEW \"v_tmp\"");
    assert_eq!(drop_table, "DROP TABLE \"tmp_drop\"");
    alter::apply_statements(&pool, &[drop_view, drop_table])
        .await
        .expect("apply drops");

    let after = meta::list_tables(&pool, None).await.expect("list after");
    assert!(
        !names(&after).contains(&"tmp_drop".to_string()),
        "table should be gone"
    );
    assert!(
        !names(&after).contains(&"v_tmp".to_string()),
        "view should be gone"
    );
}

#[tokio::test]
async fn apply_edits_aborts_when_update_matches_multiple_rows() {
    // A PK-less table with duplicate rows: the grid sends every column as the
    // "pk", so a single-row edit's WHERE matches both copies. The backend must
    // refuse to clobber siblings and roll back.
    let (_dir, pool) = setup().await;
    exec::execute(&pool, "CREATE TABLE dup (label TEXT, n INTEGER)")
        .await
        .expect("create dup");
    exec::execute(&pool, "INSERT INTO dup VALUES ('x', 1), ('x', 1)")
        .await
        .expect("seed dup");

    let batch = EditBatch {
        schema: None,
        table: "dup".into(),
        edits: vec![Edit::Update {
            pk: vec![("label".into(), json!("x")), ("n".into(), json!(1))],
            set: vec![("n".into(), json!(99))],
        }],
    };
    let r = data::apply_edits(&pool, &batch).await.expect("apply_edits");
    assert!(!r.ok, "ambiguous edit should be rejected");
    assert_eq!(r.applied, 0);
    assert_eq!(r.failed_at, Some(0));

    // Rolled back: both rows still have n = 1.
    let after = exec::execute(&pool, "SELECT n FROM dup")
        .await
        .expect("select after abort");
    assert!(
        after.rows.iter().all(|row| row[0].as_i64() == Some(1)),
        "no row should have been mutated"
    );
}

#[tokio::test]
async fn describe_and_show_ddl_round_trip() {
    let (_dir, pool) = setup().await;
    let d = design::describe(&pool, None, "users")
        .await
        .expect("describe");
    assert_eq!(d.name, "users");
    assert_eq!(d.primary_key, vec!["id".to_string()]);
    assert!(d.columns.iter().any(|c| c.name == "name" && !c.nullable));

    let ddl = design::ddl(&pool, None, "users").await.expect("ddl");
    assert!(ddl.to_uppercase().contains("CREATE TABLE"));
    assert!(ddl.contains("users"));
    assert!(ddl.trim_end().ends_with(';'));
}

#[tokio::test]
async fn export_csv_then_import_csv_round_trip() {
    let (dir, pool) = setup().await;
    let csv_path = dir.path().join("users.csv");
    let report = io::export_table(
        &pool,
        None,
        "users",
        &ExportOptions {
            format: ExportFormat::Csv,
            path: csv_path.to_string_lossy().into(),
            delimiter: ',',
            include_header: true,
            quote_all: false,
            batch_size: 100,
            include_ddl: false,
            include_data: true,
            column_masks: Default::default(),
        },
    )
    .await
    .expect("export csv");
    assert_eq!(report.rows_written, 3);
    assert!(csv_path.exists());
    let raw = std::fs::read_to_string(&csv_path).unwrap();
    let header = raw.lines().next().expect("header line");
    let header_cols: Vec<&str> = header.split(',').collect();
    for col in ["id", "name", "age", "email"] {
        assert!(
            header_cols.contains(&col),
            "expected '{col}' in CSV header '{header}'"
        );
    }
    let body_lines = raw.lines().skip(1).filter(|l| !l.is_empty()).count();
    assert_eq!(body_lines, 3, "expected 3 data rows in CSV, got: {raw:?}");

    // Now import the same CSV into a fresh sister table to prove parity.
    exec::execute(
        &pool,
        "CREATE TABLE users_copy (\
            id INTEGER PRIMARY KEY, name TEXT, age INTEGER, email TEXT\
         )",
    )
    .await
    .expect("create users_copy");

    let r = io::import_csv(
        &pool,
        &ImportCsvOptions {
            path: csv_path.to_string_lossy().into(),
            schema: None,
            table: "users_copy".into(),
            delimiter: ',',
            has_header: true,
            mode: ImportMode::Append,
            column_map: None,
        },
    )
    .await
    .expect("import csv");
    assert_eq!(r.rows_inserted, 3, "errors: {:?}", r.errors);
    assert!(r.errors.is_empty());

    let after = exec::execute(&pool, "SELECT count(*) FROM users_copy")
        .await
        .expect("count copy");
    assert_eq!(after.rows[0][0].as_i64(), Some(3));
}

#[tokio::test]
async fn alter_ddl_adds_column_and_applies_cleanly() {
    let (_dir, pool) = setup().await;

    // Plan adding a `bio` column without changing existing ones.
    let mut edits: Vec<ColumnEdit> = vec![
        ColumnEdit {
            original_name: Some("id".into()),
            name: "id".into(),
            data_type: "INTEGER".into(),
            nullable: false,
            default: None,
            is_primary_key: true,
        },
        ColumnEdit {
            original_name: Some("name".into()),
            name: "name".into(),
            data_type: "TEXT".into(),
            nullable: false,
            default: None,
            is_primary_key: false,
        },
        ColumnEdit {
            original_name: Some("age".into()),
            name: "age".into(),
            data_type: "INTEGER".into(),
            nullable: true,
            default: None,
            is_primary_key: false,
        },
        ColumnEdit {
            original_name: Some("email".into()),
            name: "email".into(),
            data_type: "TEXT".into(),
            nullable: true,
            default: None,
            is_primary_key: false,
        },
    ];
    edits.push(ColumnEdit {
        original_name: None,
        name: "bio".into(),
        data_type: "TEXT".into(),
        nullable: true,
        default: None,
        is_primary_key: false,
    });

    let plan = alter::generate_alter(&pool, None, "users", &DesignerChange { columns: edits, original_columns: None })
        .await
        .expect("plan alter");
    assert!(
        !plan.statements.is_empty(),
        "expected at least one ALTER statement"
    );
    let executed = alter::apply_statements(&pool, &plan.statements)
        .await
        .expect("apply alter");
    assert_eq!(executed.len(), plan.statements.len());

    // Confirm the column landed.
    let cols = meta::list_columns(&pool, None, "users")
        .await
        .expect("list_columns after alter");
    assert!(
        cols.iter().any(|c| c.name == "bio"),
        "bio column should exist after ALTER, got {:?}",
        cols.iter().map(|c| &c.name).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn self_managed_script_failure_leaves_no_open_transaction() {
    // A single-connection pool makes the recycled connection deterministic.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("txn.sqlite");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .expect("open sqlite");
    let db = DbPool::Sqlite(pool);

    exec::execute(&db, "CREATE TABLE t (id INTEGER)")
        .await
        .expect("create table");

    let outcome = exec::execute_script(
        &db,
        &[
            "BEGIN",
            "INSERT INTO t VALUES (99)",
            "SELECT * FROM table_that_does_not_exist",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>(),
        false,
    )
    .await
    .expect("execute_script returns Failed, not Err");
    assert!(
        matches!(outcome, ScriptOutcome::Failed { .. }),
        "expected Failed, got {outcome:?}"
    );

    // The borrowed connection must go back to the pool without the script's
    // transaction still open: a fresh BEGIN has to work, and the aborted
    // INSERT must not be visible.
    exec::execute(&db, "BEGIN")
        .await
        .expect("pool connection still holds an open transaction");
    exec::execute(&db, "ROLLBACK").await.expect("rollback");

    let r = exec::execute(&db, "SELECT COUNT(*) FROM t")
        .await
        .expect("count");
    assert_eq!(r.rows[0][0], json!(0), "aborted insert leaked: {:?}", r.rows);
}

#[tokio::test]
async fn bigint_beyond_js_safe_integer_survives_as_string() {
    let (_dir, pool) = setup().await;

    let r = exec::execute(&pool, "SELECT 9223372036854775807 AS big")
        .await
        .expect("query");
    assert_eq!(
        r.rows[0][0],
        json!("9223372036854775807"),
        "JSON numbers round in the webview past 2^53"
    );

    let r = exec::execute(&pool, "SELECT 9007199254740991 AS safe")
        .await
        .expect("query");
    assert_eq!(r.rows[0][0], json!(9007199254740991i64));
}

#[tokio::test]
async fn export_pages_composite_primary_keys_without_gaps() {
    let (dir, pool) = setup().await;
    exec::execute(
        &pool,
        "CREATE TABLE ck (tenant INTEGER, id INTEGER, payload TEXT, PRIMARY KEY (tenant, id))",
    )
    .await
    .expect("create ck");
    let mut values = Vec::new();
    for tenant in 1..=5 {
        for id in 1..=20 {
            values.push(format!("({tenant},{id},'row-{tenant}-{id}')"));
        }
    }
    exec::execute(&pool, &format!("INSERT INTO ck VALUES {}", values.join(",")))
        .await
        .expect("seed ck");

    let path = dir.path().join("ck.csv");
    let opts = ExportOptions {
        format: ExportFormat::Csv,
        path: path.to_string_lossy().into_owned(),
        delimiter: ',',
        include_header: true,
        quote_all: false,
        // Small batches force many LIMIT/OFFSET pages with ties on the first
        // PK column; ordering by the full key is what keeps them stable.
        batch_size: 7,
        include_ddl: false,
        include_data: true,
        column_masks: Default::default(),
    };
    let report = io::export_table(&pool, None, "ck", &opts)
        .await
        .expect("export ck");
    assert_eq!(report.rows_written, 100);

    let content = std::fs::read_to_string(&path).expect("read csv");
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 101, "header + 100 rows");
    let unique: std::collections::HashSet<&&str> = lines[1..].iter().collect();
    assert_eq!(unique.len(), 100, "no duplicated or skipped rows");
}

#[tokio::test]
async fn sqlite_dump_then_restore_reverts_later_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("app.sqlite");
    let backup_path = dir.path().join("app-backup.db");
    let cfg = cfg_for(&db_path);
    let url = db::build_url(&cfg).expect("build url");

    // Seed, then take a binary snapshot with the same statement the dump
    // command issues for SQLite.
    {
        let pool = DbPool::connect(DriverKind::Sqlite, &url)
            .await
            .expect("open sqlite");
        exec::execute(
            &pool,
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
        )
        .await
        .expect("create users");
        exec::execute(
            &pool,
            "INSERT INTO users (id, name) VALUES (1, 'Alice'), (2, 'Bob')",
        )
        .await
        .expect("seed users");
        exec::execute(
            &pool,
            &format!("VACUUM INTO '{}'", backup_path.to_string_lossy()),
        )
        .await
        .expect("vacuum into backup");
        pool.close().await;
    }

    // Mutate after the snapshot, then close the pool: the restore path refuses
    // to replace a database that is still open.
    {
        let pool = DbPool::connect(DriverKind::Sqlite, &url)
            .await
            .expect("reopen sqlite");
        exec::execute(&pool, "INSERT INTO users (id, name) VALUES (3, 'Carol')")
            .await
            .expect("post-backup insert");
        pool.close().await;
    }

    rdbstudio_lib::restore_sqlite_file(&db_path, &backup_path)
        .await
        .expect("restore backup");

    let pool = DbPool::connect(DriverKind::Sqlite, &url)
        .await
        .expect("reopen restored sqlite");
    let r = exec::execute(&pool, "SELECT id, name FROM users ORDER BY id")
        .await
        .expect("select restored rows");
    assert_eq!(r.rows.len(), 2, "the post-backup row must be gone");
    assert_eq!(r.rows[0][1].as_str(), Some("Alice"));
    assert_eq!(r.rows[1][1].as_str(), Some("Bob"));
    drop(pool);

    let bytes = std::fs::read(&db_path).expect("read restored file");
    assert_eq!(&bytes[..16], b"SQLite format 3\0");
}

#[tokio::test]
async fn sqlite_restore_rejects_non_database_source_and_keeps_target() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("app.sqlite");
    std::fs::write(&target, b"original-database-bytes").expect("seed target");
    let src = dir.path().join("dump.sql");
    std::fs::write(&src, b"CREATE TABLE nope (id INTEGER);").expect("seed source");

    let err = rdbstudio_lib::restore_sqlite_file(&target, &src)
        .await
        .expect_err("must reject");
    assert!(
        err.to_string().contains("SQLite format 3"),
        "unexpected error: {err}"
    );
    assert_eq!(
        std::fs::read(&target).expect("read target"),
        b"original-database-bytes",
        "an invalid source must not touch the existing database"
    );
}

#[tokio::test]
async fn sqlite_restore_rejects_truncated_source() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("app.sqlite");
    let src = dir.path().join("short.db");
    std::fs::write(&src, b"SQLite").expect("seed source");

    let err = rdbstudio_lib::restore_sqlite_file(&target, &src)
        .await
        .expect_err("must reject");
    assert!(err.to_string().contains("too short"), "unexpected: {err}");
    assert!(!target.exists());
}

#[tokio::test]
async fn sqlite_restore_rejects_corrupt_source_with_valid_magic_and_keeps_target() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("app.sqlite");
    let target_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&target)
                .create_if_missing(true),
        )
        .await
        .expect("create target database");
    sqlx::query("CREATE TABLE keep_me (value TEXT)")
        .execute(&target_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO keep_me VALUES ('original')")
        .execute(&target_pool)
        .await
        .unwrap();
    target_pool.close().await;

    let src = dir.path().join("corrupt.db");
    std::fs::write(&src, b"SQLite format 3\0\0\0\0\0\0\0\0\0\0\0\0\0\0")
        .expect("write corrupt source with valid magic");
    let err = rdbstudio_lib::restore_sqlite_file(&target, &src)
        .await
        .expect_err("corrupt SQLite source must be rejected");
    assert!(err.to_string().contains("SQLite"), "unexpected: {err}");

    let check_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&target)
                .read_only(true),
        )
        .await
        .expect("original target remains readable");
    let value: String = sqlx::query_scalar("SELECT value FROM keep_me")
        .fetch_one(&check_pool)
        .await
        .unwrap();
    assert_eq!(value, "original");
    check_pool.close().await;
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn sqlite_restore_creates_missing_parent_and_replaces_target() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("backup.db");
    let source_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&src)
                .create_if_missing(true),
        )
        .await
        .expect("create source database");
    sqlx::query("CREATE TABLE restored (value TEXT)")
        .execute(&source_pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO restored VALUES ('backup')")
        .execute(&source_pool)
        .await
        .unwrap();
    source_pool.close().await;

    let target = dir.path().join("nested/deeper/app.sqlite");
    rdbstudio_lib::restore_sqlite_file(&target, &src)
        .await
        .expect("restore into missing dir");

    assert!(target.is_file(), "target should have been created");
    let restored_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&target)
                .read_only(true),
        )
        .await
        .expect("open restored database");
    let value: String = sqlx::query_scalar("SELECT value FROM restored")
        .fetch_one(&restored_pool)
        .await
        .unwrap();
    assert_eq!(value, "backup");
    restored_pool.close().await;
}

#[tokio::test]
async fn datagen_view_editor_and_monitor_work_end_to_end() {
    use rdbstudio_lib::db::datagen::{
        self, ColumnGeneratorConfig, DataGenOptions, DataGenRule,
    };
    use rdbstudio_lib::db::monitor;

    let (_dir, pool) = setup().await;

    // 1. Generate 15 rows into `users` starting at id=100
    let gen_opts = DataGenOptions {
        schema: None,
        table: "users".into(),
        row_count: 15,
        truncate_first: false,
        seed: Some(99),
        columns: vec![
            ColumnGeneratorConfig {
                column: "id".into(),
                rule: DataGenRule::Sequence,
                null_percent: 0,
                start: Some(100),
                step: Some(1),
                min: None,
                max: None,
                values: None,
            },
            ColumnGeneratorConfig {
                column: "name".into(),
                rule: DataGenRule::FullName,
                null_percent: 0,
                start: None,
                step: None,
                min: None,
                max: None,
                values: None,
            },
            ColumnGeneratorConfig {
                column: "age".into(),
                rule: DataGenRule::RandomInt,
                null_percent: 0,
                start: None,
                step: None,
                min: Some(18.0),
                max: Some(65.0),
                values: None,
            },
            ColumnGeneratorConfig {
                column: "email".into(),
                rule: DataGenRule::Email,
                null_percent: 0,
                start: None,
                step: None,
                min: None,
                max: None,
                values: None,
            },
        ],
    };
    let report = datagen::generate_table_data(&pool, &gen_opts)
        .await
        .expect("generate data");
    assert_eq!(report.rows_inserted, 15);

    let count_res = exec::execute(&pool, "SELECT count(*) FROM users")
        .await
        .expect("count users");
    assert_eq!(count_res.rows[0][0].as_i64(), Some(18));

    // 2. Create and edit a view via design::save_view_definition & get_view_definition
    design::save_view_definition(
        &pool,
        None,
        "v_adult_users",
        None,
        "SELECT id, name, email FROM users WHERE age >= 21",
    )
    .await
    .expect("create view");

    let view_sql = design::get_view_definition(&pool, None, "v_adult_users")
        .await
        .expect("get view definition");
    assert_eq!(
        view_sql,
        "SELECT id, name, email FROM users WHERE age >= 21"
    );

    // Rename + update view definition
    design::save_view_definition(
        &pool,
        None,
        "v_senior_users",
        Some("v_adult_users"),
        "SELECT id, name FROM users WHERE age >= 30",
    )
    .await
    .expect("update and rename view");

    let renamed_sql = design::get_view_definition(&pool, None, "v_senior_users")
        .await
        .expect("get renamed view definition");
    assert_eq!(renamed_sql, "SELECT id, name FROM users WHERE age >= 30");

    // 3. Server monitor snapshot on SQLite
    let snap = monitor::server_monitor_snapshot(&pool)
        .await
        .expect("monitor snapshot");
    assert_eq!(snap.driver, DriverKind::Sqlite);
    assert!(!snap.metrics.is_empty());
    assert!(!snap.processes.is_empty());
}
