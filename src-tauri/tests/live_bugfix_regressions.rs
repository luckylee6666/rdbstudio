use rdbstudio_lib::db::{
    alter::{self, ColumnEdit, DesignerChange},
    data::{self, Edit, EditBatch},
    design, exec,
    io::{self, ExportFormat, ExportOptions},
    pool::{DbPool, RedisHandle},
    redis_ops,
};
use std::collections::HashMap;

#[tokio::test]
async fn postgres_live_bugfix_regressions() {
    let Ok(url) = std::env::var("RDBSTUDIO_TEST_POSTGRES_SCRATCH_URL") else {
        eprintln!("skip: RDBSTUDIO_TEST_POSTGRES_SCRATCH_URL is not set");
        return;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    let db = DbPool::Postgres(pool.clone());
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let schema = format!("bugfix_{}", &suffix[..8]);
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(&pool)
        .await
        .unwrap();

    // 1. MONEY and non-finite float decoding
    let res = exec::execute(
        &db,
        "SELECT '1234.56'::money AS amt, '-42.05'::money AS neg, \
         'NaN'::float8 AS f_nan, 'Infinity'::float8 AS f_inf, '-Infinity'::float8 AS f_ninf",
    )
    .await
    .unwrap();
    assert_eq!(res.rows[0][0], serde_json::json!("1234.56"));
    assert_eq!(res.rows[0][1], serde_json::json!("-42.05"));
    assert_eq!(res.rows[0][2], serde_json::json!("NaN"));
    assert_eq!(res.rows[0][3], serde_json::json!("Infinity"));
    assert_eq!(res.rows[0][4], serde_json::json!("-Infinity"));

    // 2. Composite PK order preserved
    sqlx::query(&format!(
        "CREATE TABLE \"{schema}\".\"comp_pk\" (a INT NOT NULL, b INT NOT NULL, c TEXT, PRIMARY KEY (b, a))"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let desc = design::describe(&db, Some(&schema), "comp_pk").await.unwrap();
    assert_eq!(desc.primary_key, vec!["b", "a"]);

    // 3. Mixed-case view DDL works
    sqlx::query(&format!(
        "CREATE VIEW \"{schema}\".\"MixedView\" AS SELECT 1 AS id"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let view_ddl = design::ddl(&db, Some(&schema), "MixedView").await.unwrap();
    assert!(view_ddl.contains("CREATE VIEW"));
    assert!(view_ddl.contains("\"MixedView\""));

    // 4. JSONB scalar grid edits (bool + number) succeed
    sqlx::query(&format!(
        "CREATE TABLE \"{schema}\".\"jb\" (id INT PRIMARY KEY, payload JSONB)"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let edit_res = data::apply_edits(
        &db,
        &EditBatch {
            schema: Some(schema.clone()),
            table: "jb".into(),
            edits: vec![
                Edit::Insert {
                    values: vec![
                        ("id".into(), serde_json::json!(1)),
                        ("payload".into(), serde_json::json!(true)),
                    ],
                },
                Edit::Insert {
                    values: vec![
                        ("id".into(), serde_json::json!(2)),
                        ("payload".into(), serde_json::json!(42)),
                    ],
                },
            ],
        },
    )
    .await
    .unwrap();
    assert!(edit_res.ok, "{:?}", edit_res.error);

    // 5. SQL export of BYTEA emits decode(..., 'base64')
    sqlx::query(&format!(
        "CREATE TABLE \"{schema}\".\"bins\" (id INT PRIMARY KEY, raw BYTEA)"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "INSERT INTO \"{schema}\".\"bins\" VALUES (1, E'\\\\x00FF')"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("bins.sql");
    io::export_table(
        &db,
        Some(&schema),
        "bins",
        &ExportOptions {
            format: ExportFormat::Sql,
            path: out.to_string_lossy().into_owned(),
            delimiter: ',',
            include_header: true,
            quote_all: false,
            batch_size: 100,
            include_ddl: false,
            include_data: true,
            column_masks: HashMap::new(),
        },
    )
    .await
    .unwrap();
    let sql_out = std::fs::read_to_string(&out).unwrap();
    assert!(sql_out.contains("decode('AP8=', 'base64')"), "{sql_out}");

    sqlx::query(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
async fn mysql_live_bugfix_regressions() {
    let Ok(url) = std::env::var("RDBSTUDIO_TEST_MYSQL_SCRATCH_URL") else {
        eprintln!("skip: RDBSTUDIO_TEST_MYSQL_SCRATCH_URL is not set");
        return;
    };
    let pool = sqlx::mysql::MySqlPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    let db = DbPool::Mysql(pool.clone());
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tbl_pk = format!("comp_pk_{}", &suffix[..8]);
    let tbl_mod = format!("mod_col_{}", &suffix[..8]);

    // 1. Composite PK order preserved
    sqlx::query(&format!(
        "CREATE TABLE `{tbl_pk}` (a INT NOT NULL, b INT NOT NULL, PRIMARY KEY (b, a))"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let desc = design::describe(&db, None, &tbl_pk).await.unwrap();
    assert_eq!(desc.primary_key, vec!["b", "a"]);

    // 2. MODIFY COLUMN preserves AUTO_INCREMENT, COMMENT, and quotes string default
    sqlx::query(&format!(
        "CREATE TABLE `{tbl_mod}` (\
            id INT NOT NULL AUTO_INCREMENT PRIMARY KEY COMMENT 'pk note', \
            status VARCHAR(32) NOT NULL DEFAULT 'active' COMMENT 'row status'\
        )"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let before = design::describe(&db, None, &tbl_mod).await.unwrap();
    let edits: Vec<ColumnEdit> = before
        .columns
        .iter()
        .map(|c| ColumnEdit {
            original_name: Some(c.name.clone()),
            name: c.name.clone(),
            data_type: if c.name == "id" {
                "bigint".into()
            } else {
                "varchar(64)".into()
            },
            nullable: c.nullable,
            default: c.default.clone(),
            is_primary_key: c.is_primary_key,
        })
        .collect();
    let plan = alter::generate_alter(
        &db,
        None,
        &tbl_mod,
        &DesignerChange {
            columns: edits,
            original_columns: Some(before.columns.iter().map(|c| c.name.clone()).collect()),
        },
    )
    .await
    .unwrap();
    assert_eq!(plan.statements.len(), 2, "{:?}", plan.statements);
    alter::apply_statements(&db, &plan.statements).await.unwrap();
    let after = design::describe(&db, None, &tbl_mod).await.unwrap();
    let id_col = after.columns.iter().find(|c| c.name == "id").unwrap();
    let status_col = after.columns.iter().find(|c| c.name == "status").unwrap();
    assert!(id_col.is_auto_increment, "AUTO_INCREMENT must be preserved");
    assert_eq!(id_col.comment.as_deref(), Some("pk note"));
    assert_eq!(status_col.comment.as_deref(), Some("row status"));
    assert_eq!(status_col.default.as_deref(), Some("active"));

    let _ = sqlx::query(&format!("DROP TABLE IF EXISTS `{tbl_pk}`, `{tbl_mod}`"))
        .execute(&pool)
        .await;
    pool.close().await;
}

#[tokio::test]
async fn redis_live_scan_handles_non_utf8_keys() {
    let Ok(url) = std::env::var("RDBSTUDIO_TEST_REDIS_SCRATCH_URL") else {
        eprintln!("skip: RDBSTUDIO_TEST_REDIS_SCRATCH_URL is not set");
        return;
    };
    let client = redis::Client::open(url.as_str()).unwrap();
    let mgr = client.get_connection_manager().await.unwrap();
    let handle = RedisHandle::new(mgr, 0);
    let mut conn = handle.conn();
    let raw_key: Vec<u8> = vec![b'b', b'i', b'n', b':', 0xff, 0xfe];
    let _: () = redis::cmd("SET")
        .arg(&raw_key)
        .arg("v")
        .query_async(&mut conn)
        .await
        .unwrap();
    let _: () = redis::cmd("SET")
        .arg("utf8:ok")
        .arg("hello")
        .query_async(&mut conn)
        .await
        .unwrap();

    let page = redis_ops::scan_keys(&handle, 0, 100).await.unwrap();
    assert!(page.keys.iter().any(|k| k.name == "utf8:ok"));
    assert!(page.keys.iter().any(|k| k.name.starts_with("bin:")));

    let _: () = redis::cmd("DEL")
        .arg(&raw_key)
        .arg("utf8:ok")
        .query_async(&mut conn)
        .await
        .unwrap();
}
