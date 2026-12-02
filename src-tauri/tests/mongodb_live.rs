//! Run against a disposable server with RDBSTUDIO_TEST_MONGODB_URL set.
//! Each run uses a new database and removes it afterwards.
use mongodb::{bson::doc, Client};
use rdbstudio_lib::{db::mongodb::MongoHandle, error::AppResult};
use serde_json::Value;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires a writable MongoDB test instance"]
async fn browses_edits_and_guards_against_stale_documents() {
    let uri = std::env::var("RDBSTUDIO_TEST_MONGODB_URL").expect("set RDBSTUDIO_TEST_MONGODB_URL");
    let client = Client::with_uri_str(&uri).await.unwrap();
    let name = format!("rdbstudio_test_{}", Uuid::new_v4().simple());
    let handle = MongoHandle::connect(&uri).await.unwrap();
    let result = exercise(&handle, &client, &name).await;
    client.database(&name).drop().await.unwrap();
    handle.close().await;
    result.unwrap();
}

async fn exercise(handle: &MongoHandle, client: &Client, database: &str) -> AppResult<()> {
    let coll = "records";
    let first = r#"{"_id":{"$numberInt":"1"},"v":{"$numberLong":"9007199254740997"}}"#;
    handle.insert(database, coll, first).await?;
    handle
        .insert(database, coll, r#"{"_id":2,"v":null}"#)
        .await?;
    assert!(handle
        .list_databases()
        .await?
        .iter()
        .any(|name| name == database));
    assert_eq!(handle.list_collections(database).await?, [coll]);

    let page = handle.find(database, coll, "{}", 0, 1).await?;
    assert!(page.has_more);
    let original = &page.documents[0];
    let parsed: Value = serde_json::from_str(original)?;
    assert_eq!(parsed["v"]["$numberLong"], "9007199254740997");
    let next = handle.find(database, coll, "{}", 1, 1).await?;
    assert!(!next.has_more);
    assert_ne!(page.documents, next.documents);

    let mut updated = parsed;
    updated["v"] = Value::from("changed");
    let updated = updated.to_string();
    handle.replace(database, coll, original, &updated).await?;
    assert!(handle
        .replace(database, coll, original, &updated)
        .await
        .is_err());
    assert!(handle.delete(database, coll, original).await.is_err());
    let found = handle
        .find(database, coll, r#"{"v":"changed"}"#, 0, 10)
        .await?;
    assert_eq!(found.documents.len(), 1);
    handle.delete(database, coll, &found.documents[0]).await?;
    assert!(handle
        .find(database, coll, r#"{"v":"changed"}"#, 0, 10)
        .await?
        .documents
        .is_empty());
    // Seed with a different client to exercise field order and type-only changes.
    let raw = client
        .database(database)
        .collection::<mongodb::bson::Document>(coll);
    raw.insert_one(doc! { "_id": "typed", "z": 2i32, "a": { "z": 1, "a": 2 } })
        .await
        .unwrap();
    let read = handle
        .find(database, coll, r#"{"_id":"typed"}"#, 0, 1)
        .await?;
    handle
        .replace(database, coll, &read.documents[0], &read.documents[0])
        .await?;
    raw.update_one(doc! { "_id": "typed" }, doc! { "$set": { "z": 2i64 } })
        .await
        .unwrap();
    assert!(
        handle
            .delete(database, coll, &read.documents[0])
            .await
            .is_err(),
        "a stale editor must not delete a document after its numeric BSON type changed"
    );
    Ok(())
}
