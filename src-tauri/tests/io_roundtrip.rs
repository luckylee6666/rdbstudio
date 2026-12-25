mod common;

use rdbstudio_lib::db::io::{
    self, ExportFormat, ExportOptions, ImportCsvOptions, ImportMode, MaskKind,
};
use rdbstudio_lib::db::pool::DbPool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::collections::HashMap;

fn csv_opts(path: &str) -> ExportOptions {
    ExportOptions {
        format: ExportFormat::Csv,
        path: path.into(),
        delimiter: ',',
        include_header: true,
        quote_all: false,
        batch_size: 1000,
        include_ddl: false,
        include_data: true,
        column_masks: HashMap::new(),
    }
}

#[tokio::test]
async fn export_csv_and_preview() {
    let pool = common::mem_pool().await;
    common::seed_users(&pool).await;

    let tmp = tempfile::NamedTempFile::new().expect("tmpfile");
    // keep path, drop the handle to avoid Windows-style sharing issues
    let path = tmp.path().to_path_buf();
    drop(tmp);

    let opts = csv_opts(path.to_str().unwrap());
    let report = io::export_table(&pool, None, "users", &opts)
        .await
        .expect("export");
    assert_eq!(report.rows_written, 3, "expected 3 rows");

    let content = std::fs::read_to_string(&path).expect("read csv");
    // header line + 3 data lines -> at least 4 newlines worth of content
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 4, "got lines: {:?}", lines);
    // header should contain id, name, age, email
    let header = lines[0];
    assert!(header.contains("id"));
    assert!(header.contains("name"));
    assert!(header.contains("age"));
    assert!(header.contains("email"));

    // preview_csv reads back
    let preview = io::preview_csv(path.to_str().unwrap(), ',', true, 5).expect("preview");
    let headers = preview.headers.expect("headers");
    assert!(headers.contains(&"name".to_string()));
    assert_eq!(preview.sample_rows.len(), 3);
    assert_eq!(preview.total_sampled, 3);
}

#[tokio::test]
async fn failed_export_preserves_existing_destination() {
    let pool = common::mem_pool().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("existing.csv");
    std::fs::write(&target, b"keep this export").expect("seed target");

    let err = io::export_table(
        &pool,
        None,
        "missing_table",
        &csv_opts(target.to_str().expect("utf8 path")),
    )
    .await
    .expect_err("missing source table should fail");

    assert!(!err.to_string().is_empty());
    assert_eq!(
        std::fs::read(&target).expect("read target"),
        b"keep this export"
    );
}

#[tokio::test]
async fn export_refuses_to_overwrite_open_sqlite_database() {
    let dir = tempfile::tempdir().expect("tempdir");
    let database = dir.path().join("source.db");
    let sqlite = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&database)
                .create_if_missing(true),
        )
        .await
        .expect("connect file database");
    sqlx::query("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
        .execute(&sqlite)
        .await
        .expect("create users");
    let pool = DbPool::Sqlite(sqlite);

    let err = io::export_table(
        &pool,
        None,
        "users",
        &csv_opts(database.to_str().expect("utf8 path")),
    )
    .await
    .expect_err("database path must be rejected as an export target");
    assert!(err.to_string().contains("must not overwrite"));

    let DbPool::Sqlite(sqlite) = &pool else {
        unreachable!();
    };
    let tables: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'users'",
    )
    .fetch_one(sqlite)
    .await
    .expect("database remains readable");
    assert_eq!(tables, 1);
}

#[tokio::test]
async fn import_csv_append_mode() {
    let pool = common::mem_pool().await;

    // Create an empty target table
    let sqlite = match &pool {
        rdbstudio_lib::db::pool::DbPool::Sqlite(p) => p,
        _ => unreachable!(),
    };
    sqlx::query("CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, age INTEGER)")
        .execute(sqlite)
        .await
        .expect("create table");

    // Write a CSV with header + 2 rows
    let tmp = tempfile::NamedTempFile::new().expect("tmpfile");
    let path = tmp.path().to_path_buf();
    drop(tmp);
    std::fs::write(
        &path,
        "id,name,age\n1,Alice,30\n2,Bob,25\n",
    )
    .expect("write csv");

    let opts = ImportCsvOptions {
        path: path.to_string_lossy().into_owned(),
        schema: None,
        table: "people".into(),
        delimiter: ',',
        has_header: true,
        mode: ImportMode::Append,
        column_map: None,
    };
    let report = io::import_csv(&pool, &opts).await.expect("import");
    assert_eq!(
        report.rows_inserted, 2,
        "expected 2 rows inserted (errors={:?})",
        report.errors
    );
    assert_eq!(report.rows_read, 2);
    assert!(report.errors.is_empty(), "errors: {:?}", report.errors);

    // verify count
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM people")
        .fetch_one(sqlite)
        .await
        .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn import_csv_column_map_can_skip_source_columns() {
    let pool = common::mem_pool().await;
    let sqlite = match &pool {
        rdbstudio_lib::db::pool::DbPool::Sqlite(p) => p,
        _ => unreachable!(),
    };
    sqlx::query("CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)")
        .execute(sqlite)
        .await
        .expect("create table");

    let tmp = tempfile::NamedTempFile::new().expect("tmpfile");
    let path = tmp.path().to_path_buf();
    drop(tmp);
    std::fs::write(
        &path,
        "source_id,ignored,source_name\n1,unused,Alice\n2,unused,Bob\n",
    )
    .expect("write csv");

    let opts = ImportCsvOptions {
        path: path.to_string_lossy().into_owned(),
        schema: None,
        table: "people".into(),
        delimiter: ',',
        has_header: true,
        mode: ImportMode::Append,
        column_map: Some(vec!["id".into(), "".into(), "name".into()]),
    };
    let report = io::import_csv(&pool, &opts).await.expect("import");
    assert_eq!(report.rows_inserted, 2, "errors={:?}", report.errors);
    assert!(report.errors.is_empty(), "errors={:?}", report.errors);

    let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, name FROM people ORDER BY id")
        .fetch_all(sqlite)
        .await
        .expect("select imported rows");
    assert_eq!(rows, vec![(1, "Alice".into()), (2, "Bob".into())]);
}

#[tokio::test]
async fn export_json_parses_back_as_array() {
    let pool = common::mem_pool().await;
    common::seed_users(&pool).await;

    let tmp = tempfile::NamedTempFile::new().expect("tmpfile");
    let path = tmp.path().to_path_buf();
    drop(tmp);

    let opts = ExportOptions {
        format: ExportFormat::Json,
        path: path.to_string_lossy().into_owned(),
        delimiter: ',',
        include_header: true,
        quote_all: false,
        batch_size: 1000,
        include_ddl: false,
        include_data: true,
        column_masks: HashMap::new(),
    };
    io::export_table(&pool, None, "users", &opts)
        .await
        .expect("export");

    let text = std::fs::read_to_string(&path).expect("read json");
    let v: serde_json::Value = serde_json::from_str(&text).expect("parse json");
    let arr = v.as_array().expect("array");
    assert_eq!(arr.len(), 3);
    for item in arr {
        assert!(item.is_object());
        let obj = item.as_object().unwrap();
        assert!(obj.contains_key("id"));
        assert!(obj.contains_key("name"));
    }
}

#[tokio::test]
async fn export_sql_includes_insert_into_users() {
    let pool = common::mem_pool().await;
    common::seed_users(&pool).await;

    let tmp = tempfile::NamedTempFile::new().expect("tmpfile");
    let path = tmp.path().to_path_buf();
    drop(tmp);

    let opts = ExportOptions {
        format: ExportFormat::Sql,
        path: path.to_string_lossy().into_owned(),
        delimiter: ',',
        include_header: false,
        quote_all: false,
        batch_size: 1000,
        include_ddl: true,
        include_data: true,
        column_masks: HashMap::new(),
    };
    io::export_table(&pool, None, "users", &opts)
        .await
        .expect("export");

    let text = std::fs::read_to_string(&path).expect("read sql");
    // include_ddl: true should prepend the CREATE TABLE statement.
    assert!(
        text.contains("CREATE TABLE"),
        "expected CREATE TABLE DDL header, got: {}",
        text
    );
    assert!(
        text.contains("INSERT INTO \"users\""),
        "unexpected SQL: {}",
        text
    );
    // should have 3 insert lines
    let count = text.matches("INSERT INTO").count();
    assert_eq!(count, 3, "expected 3 INSERT lines, got: {}", text);
}

#[tokio::test]
async fn export_sql_structure_only_omits_all_rows() {
    let pool = common::mem_pool().await;
    common::seed_users(&pool).await;

    let tmp = tempfile::NamedTempFile::new().expect("tmpfile");
    let path = tmp.path().to_path_buf();
    drop(tmp);

    let report = io::export_table(
        &pool,
        None,
        "users",
        &ExportOptions {
            format: ExportFormat::Sql,
            path: path.to_string_lossy().into_owned(),
            delimiter: ',',
            include_header: false,
            quote_all: false,
            batch_size: 1000,
            include_ddl: true,
            include_data: false,
            column_masks: HashMap::new(),
        },
    )
    .await
    .expect("export structure");

    let text = std::fs::read_to_string(&path).expect("read sql");
    assert!(text.contains("CREATE TABLE"), "missing DDL: {text}");
    assert!(!text.contains("INSERT INTO"), "unexpected data: {text}");
    assert_eq!(report.rows_written, 0);
}

#[tokio::test]
async fn import_csv_batches_and_reports_bad_rows_precisely() {
    let pool = common::mem_pool().await;
    let sqlite = match &pool {
        rdbstudio_lib::db::pool::DbPool::Sqlite(p) => p,
        _ => unreachable!(),
    };
    sqlx::query("CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)")
        .execute(sqlite)
        .await
        .expect("create table");

    // Row 3 collides with row 1's primary key — the multi-row batch INSERT
    // fails, and the savepoint replay must land rows 1/2/4 while reporting
    // exactly "row 3".
    let tmp = tempfile::NamedTempFile::new().expect("tmpfile");
    let path = tmp.path().to_path_buf();
    drop(tmp);
    std::fs::write(&path, "id,name\n1,Alice\n2,Bob\n1,Dup\n4,Dave\n").expect("write csv");

    let opts = ImportCsvOptions {
        path: path.to_string_lossy().into_owned(),
        schema: None,
        table: "people".into(),
        delimiter: ',',
        has_header: true,
        mode: ImportMode::Append,
        column_map: None,
    };
    let report = io::import_csv(&pool, &opts).await.expect("import");
    assert_eq!(report.rows_read, 4);
    assert_eq!(report.rows_inserted, 3, "errors={:?}", report.errors);
    assert_eq!(report.errors.len(), 1, "errors={:?}", report.errors);
    assert!(
        report.errors[0].starts_with("row 3:"),
        "expected the duplicate to be attributed to row 3, got {:?}",
        report.errors
    );

    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM people")
        .fetch_one(sqlite)
        .await
        .unwrap();
    assert_eq!(n, 3);
}

#[tokio::test]
async fn export_table_applies_column_masks_across_formats() {
    let pool = common::mem_pool().await;
    common::seed_users(&pool).await;

    let tmp = tempfile::NamedTempFile::new().expect("tmpfile");
    let path = tmp.path().to_path_buf();
    drop(tmp);

    let mut masks = HashMap::new();
    masks.insert("email".into(), MaskKind::Email);
    masks.insert("name".into(), MaskKind::Name);
    masks.insert("age".into(), MaskKind::Null);

    let opts = ExportOptions {
        format: ExportFormat::Json,
        path: path.to_string_lossy().into_owned(),
        delimiter: ',',
        include_header: true,
        quote_all: false,
        batch_size: 1000,
        include_ddl: false,
        include_data: true,
        column_masks: masks,
    };
    io::export_table(&pool, None, "users", &opts)
        .await
        .expect("export masked json");

    let text = std::fs::read_to_string(&path).expect("read json");
    let v: serde_json::Value = serde_json::from_str(&text).expect("parse json");
    let arr = v.as_array().expect("array");
    assert_eq!(arr.len(), 3);
    let alice = arr
        .iter()
        .find(|row| row["id"] == 1)
        .expect("alice row");
    assert_eq!(alice["name"], "A***");
    assert_eq!(alice["email"], "a***@example.com");
    assert!(alice["age"].is_null());
}

#[tokio::test]
async fn export_xlsx_roundtrips_with_column_masks_and_result_export() {
    use calamine::{Data, Reader, Xlsx};

    let pool = common::mem_pool().await;
    common::seed_users(&pool).await;

    let dir = tempfile::tempdir().expect("tempdir");
    let table_xlsx = dir.path().join("users.xlsx");
    let mut masks = HashMap::new();
    masks.insert("email".into(), MaskKind::Email);

    let report = io::export_table(
        &pool,
        None,
        "users",
        &ExportOptions {
            format: ExportFormat::Xlsx,
            path: table_xlsx.to_string_lossy().into_owned(),
            delimiter: ',',
            include_header: true,
            quote_all: false,
            batch_size: 2,
            include_ddl: false,
            include_data: true,
            column_masks: masks,
        },
    )
    .await
    .expect("export table xlsx");
    assert_eq!(report.rows_written, 3);
    assert!(report.bytes > 0);

    let mut wb: Xlsx<_> = calamine::open_workbook(&table_xlsx).expect("open xlsx");
    let range = wb.worksheet_range("users").expect("sheet users");
    let rows: Vec<Vec<Data>> = range.rows().map(|r| r.to_vec()).collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0][0], Data::String("id".into()));
    assert_eq!(rows[1][1], Data::String("Alice".into()));
    assert_eq!(rows[1][3], Data::String("a***@example.com".into()));

    let result_xlsx = dir.path().join("query_result.xlsx");
    let res_rep = io::export_result_xlsx(
        result_xlsx.to_str().unwrap(),
        "Query",
        &["k".into(), "v".into()],
        &[vec![serde_json::json!("x"), serde_json::json!(42)]],
    )
    .expect("export result xlsx");
    assert_eq!(res_rep.rows_written, 1);
    let mut wb2: Xlsx<_> = calamine::open_workbook(&result_xlsx).expect("open result xlsx");
    let r2 = wb2.worksheet_range("Query").expect("sheet Query");
    assert_eq!(r2.height(), 2);
}
