//! Opt in with RDBSTUDIO_TEST_IOTDB_URL and `cargo test --test iotdb_live -- --ignored`.
use rdbstudio_lib::db::iotdb::IotdbHandle;

#[tokio::test]
#[ignore = "requires a real Apache IoTDB tree-model endpoint"]
async fn queries_native_version_metadata_and_timeseries() {
    let address = std::env::var("RDBSTUDIO_TEST_IOTDB_URL").expect("set RDBSTUDIO_TEST_IOTDB_URL");
    let handle = IotdbHandle::connect(&address).await.unwrap();
    assert!(!handle.version().await.unwrap().is_empty());
    handle.list_databases().await.unwrap();
    for statement in [
        "SHOW DEVICES LIMIT 1",
        "SHOW TIMESERIES LIMIT 1",
        "SELECT * FROM root.** LIMIT 1 SLIMIT 1",
    ] {
        let result = handle.query(statement).await.unwrap();
        assert!(result.rows.len() <= 1);
        for row in &result.rows {
            assert_eq!(row.len(), result.columns.len());
        }
    }
    handle.close().await;
}
