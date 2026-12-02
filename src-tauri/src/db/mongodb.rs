use crate::error::{AppError, AppResult};
use futures::TryStreamExt;
use mongodb::{
    bson::{doc, Bson, Document},
    options::{ClientOptions, Collation},
    Client,
};
use serde::Serialize;
use std::time::Duration;

pub const MAX_FIND_LIMIT: u32 = 500;
const MAX_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_PAGE_BYTES: usize = 16 * 1024 * 1024;
const QUERY_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_METADATA_ITEMS: usize = 2_000;
const MAX_METADATA_BYTES: usize = 512 * 1024;

#[derive(Clone)]
pub struct MongoHandle(Client);

#[derive(Debug, Clone, Serialize)]
pub struct MongoFindResult {
    pub documents: Vec<String>,
    pub has_more: bool,
}

impl MongoHandle {
    pub async fn connect(url: &str) -> AppResult<Self> {
        let mut options = ClientOptions::parse(url).await.map_err(mongo_error)?;
        // A configured endpoint (notably an SSH-forwarded localhost port) is
        // the complete topology. Do not let discovery redirect traffic to an
        // unreachable or unintended replica-set member.
        options.direct_connection = Some(true);
        let client = Client::with_options(options).map_err(mongo_error)?;
        client
            .database("admin")
            .run_command(doc! { "ping": 1 })
            .await
            .map_err(mongo_error)?;
        Ok(Self(client))
    }

    pub async fn close(&self) {
        self.0.clone().shutdown().await;
    }

    pub async fn version(&self) -> AppResult<String> {
        let reply = self
            .0
            .database("admin")
            .run_command(doc! { "buildInfo": 1 })
            .await
            .map_err(mongo_error)?;
        Ok(reply.get_str("version").unwrap_or("MongoDB").to_owned())
    }

    pub async fn list_databases(&self) -> AppResult<Vec<String>> {
        // MongoDB sends the database-name list in one BSON response, which is
        // server-bounded to 16 MiB. Keep an application IPC budget as well.
        let mut names = tokio::time::timeout(QUERY_TIMEOUT, self.0.list_database_names())
            .await
            .map_err(|_| AppError::msg("MongoDB database list timed out after 15 seconds"))?
            .map_err(mongo_error)?;
        bounded_metadata(&names, "database")?;
        names.sort();
        Ok(names)
    }

    pub async fn list_collections(&self, database: &str) -> AppResult<Vec<String>> {
        tokio::time::timeout(QUERY_TIMEOUT, async {
            let mut cursor = self.0.database(database).run_cursor_command(doc! {
                "listCollections": 1, "nameOnly": true, "authorizedCollections": true, "cursor": {"batchSize": 100},
            })
                .batch_size(100)
                .await
                .map_err(mongo_error)?;
            let mut names = Vec::new();
            let mut bytes = 0usize;
            while let Some(spec) = cursor.try_next().await.map_err(mongo_error)? {
                let name = spec.get_str("name").map_err(|_| AppError::msg("MongoDB returned invalid collection metadata"))?.to_owned();
                if names.len() >= MAX_METADATA_ITEMS
                    || bytes.saturating_add(name.len()) > MAX_METADATA_BYTES
                {
                    return Err(metadata_limit_error("collection"));
                }
                bytes += name.len();
                names.push(name);
            }
            names.sort();
            Ok(names)
        })
        .await
        .map_err(|_| AppError::msg("MongoDB collection list timed out after 15 seconds"))?
    }

    pub async fn find(
        &self,
        database: &str,
        collection: &str,
        filter: &str,
        skip: u32,
        limit: u32,
    ) -> AppResult<MongoFindResult> {
        tokio::time::timeout(
            QUERY_TIMEOUT,
            self.find_inner(database, collection, filter, skip, limit),
        )
        .await
        .map_err(|_| AppError::msg("MongoDB find timed out after 15 seconds"))?
    }

    async fn find_inner(
        &self,
        database: &str,
        collection: &str,
        filter: &str,
        skip: u32,
        limit: u32,
    ) -> AppResult<MongoFindResult> {
        let filter = parse_document(filter)?;
        let take = limit.clamp(1, MAX_FIND_LIMIT);
        let mut cursor = self
            .0
            .database(database)
            .collection::<Document>(collection)
            .find(filter)
            .sort(doc! { "_id": 1 })
            .skip(skip as u64)
            .limit((take + 1) as i64)
            .await
            .map_err(mongo_error)?;
        let mut documents = Vec::with_capacity(take as usize);
        let mut page_bytes = 0usize;
        while let Some(document) = cursor.try_next().await.map_err(mongo_error)? {
            if documents.len() == take as usize {
                return Ok(MongoFindResult {
                    documents,
                    has_more: true,
                });
            }
            let document = canonical(document)?;
            if document.len() > MAX_DOCUMENT_BYTES {
                return Err(AppError::msg(format!(
                    "MongoDB document exceeds the {} MiB IPC limit",
                    MAX_DOCUMENT_BYTES / 1024 / 1024
                )));
            }
            if page_bytes.saturating_add(document.len()) > MAX_PAGE_BYTES {
                return Ok(MongoFindResult {
                    documents,
                    has_more: true,
                });
            }
            page_bytes += document.len();
            documents.push(document);
        }
        Ok(MongoFindResult {
            documents,
            has_more: false,
        })
    }

    pub async fn insert(&self, database: &str, collection: &str, document: &str) -> AppResult<()> {
        self.0
            .database(database)
            .collection::<Document>(collection)
            .insert_one(parse_document(document)?)
            .await
            .map_err(mongo_error)?;
        Ok(())
    }

    pub async fn replace(
        &self,
        database: &str,
        collection: &str,
        original: &str,
        document: &str,
    ) -> AppResult<()> {
        let original = parse_canonical_document(original)?;
        let replacement = parse_document(document)?;
        let id = original
            .get("_id")
            .cloned()
            .ok_or_else(|| AppError::msg("MongoDB document must contain _id"))?;
        if replacement.get("_id") != Some(&id) {
            return Err(AppError::msg(
                "MongoDB replacement must retain the original _id",
            ));
        }
        let coll = self.0.database(database).collection::<Document>(collection);
        let result = coll
            .replace_one(cas_filter(id, original)?, replacement)
            .collation(simple_collation())
            .await
            .map_err(mongo_error)?;
        if result.matched_count != 1 {
            return Err(AppError::msg(
                "MongoDB document changed or was removed; refresh and retry",
            ));
        }
        Ok(())
    }

    pub async fn delete(&self, database: &str, collection: &str, original: &str) -> AppResult<()> {
        let original = parse_canonical_document(original)?;
        let id = original
            .get("_id")
            .cloned()
            .ok_or_else(|| AppError::msg("MongoDB document must contain _id"))?;
        let result = self
            .0
            .database(database)
            .collection::<Document>(collection)
            .delete_one(cas_filter(id, original)?)
            .collation(simple_collation())
            .await
            .map_err(mongo_error)?;
        if result.deleted_count != 1 {
            return Err(AppError::msg(
                "MongoDB document changed or was removed; refresh and retry",
            ));
        }
        Ok(())
    }
}

fn parse_document(input: &str) -> AppResult<Document> {
    if input.len() > MAX_DOCUMENT_BYTES {
        return Err(AppError::msg("MongoDB input exceeds 8 MiB"));
    }
    let value: serde_json::Value = serde_json::from_str(input)
        .map_err(|e| AppError::msg(format!("invalid MongoDB Extended JSON: {e}")))?;
    let bson = Bson::try_from(value)
        .map_err(|e| AppError::msg(format!("invalid MongoDB Extended JSON: {e}")))?;
    bson.as_document()
        .cloned()
        .ok_or_else(|| AppError::msg("MongoDB input must be a JSON object"))
}

/// Writes accept only canonical Extended JSON emitted by `find`. This avoids
/// silently changing ambiguous JSON/BSON representations or document key order
/// before the server-side compare-and-swap predicate runs.
fn parse_canonical_document(input: &str) -> AppResult<Document> {
    let document = parse_document(input)?;
    if canonical(document.clone())? != input {
        return Err(AppError::msg(
            "MongoDB writes require the unchanged canonical Extended JSON returned by find",
        ));
    }
    Ok(document)
}

/// MongoDB compares equal numeric values across BSON storage types. Guard the
/// types as well as the value, including leaves inside documents and arrays.
/// Object equality already verifies the field names and their order, so a
/// positional lookup works even for keys containing a dot or dollar sign.
fn storage_type_guard(
    value: &Bson,
    input: Bson,
    count: &mut usize,
    depth: usize,
) -> AppResult<Option<Bson>> {
    if depth > 20 || *count > 4096 {
        return Err(AppError::msg("Document is too complex for a guarded edit"));
    }
    *count += 1;
    let kind = match value {
        Bson::Int32(_) => "int",
        Bson::Int64(_) => "long",
        Bson::Double(_) => "double",
        Bson::Decimal128(_) => "decimal",
        Bson::String(_) => "string",
        Bson::Symbol(_) => "symbol",
        Bson::Document(_) | Bson::Array(_) => {
            let mut checks = Vec::new();
            let elements = match value {
                Bson::Document(fields) => {
                    for (index, (_, child)) in fields.iter().enumerate() {
                        if let Some(check) =
                            storage_type_guard(child, "$$field.v".into(), count, depth + 1)?
                        {
                            checks.push(Bson::Document(doc! { "$let": {
                                "vars": { "field": { "$arrayElemAt": ["$$parts", index as i32] } },
                                "in": check,
                            }}));
                        }
                    }
                    Bson::Document(doc! { "$objectToArray": input })
                }
                Bson::Array(array) => {
                    for (index, child) in array.iter().enumerate() {
                        let item = doc! { "$arrayElemAt": ["$$parts", index as i32] };
                        if let Some(check) =
                            storage_type_guard(child, item.into(), count, depth + 1)?
                        {
                            checks.push(check);
                        }
                    }
                    input
                }
                _ => unreachable!(),
            };
            if checks.is_empty() {
                return Ok(None);
            }
            return Ok(Some(
                doc! { "$let": {
                    "vars": { "parts": elements }, "in": { "$and": checks },
                }}
                .into(),
            ));
        }
        _ => return Ok(None),
    };
    Ok(Some(doc! { "$eq": [{ "$type": input }, kind] }.into()))
}

fn cas_filter(id: Bson, original: Document) -> AppResult<Document> {
    let original = Bson::Document(original);
    let types = storage_type_guard(&original, "$$ROOT".into(), &mut 0, 0)?;
    let same = doc! { "$eq": ["$$ROOT", { "$literal": original }] };
    // Only navigate the previous shape after confirming it is still present.
    let expression = match types {
        Some(types) => doc! { "$cond": [same, types, false] },
        None => same,
    };
    Ok(doc! { "_id": { "$eq": id }, "$expr": expression })
}

fn simple_collation() -> Collation {
    Collation::builder().locale("simple").build()
}

fn canonical(document: Document) -> AppResult<String> {
    serde_json::to_string(&Bson::Document(document).into_canonical_extjson()).map_err(Into::into)
}

fn bounded_metadata(names: &[String], kind: &str) -> AppResult<()> {
    let mut bytes = 0usize;
    for name in names {
        if name.len() > MAX_METADATA_BYTES.saturating_sub(bytes) {
            return Err(metadata_limit_error(kind));
        }
        bytes += name.len();
    }
    if names.len() > MAX_METADATA_ITEMS {
        return Err(metadata_limit_error(kind));
    }
    Ok(())
}

fn metadata_limit_error(kind: &str) -> AppError {
    AppError::msg(format!(
        "MongoDB {kind} list exceeds the browser limit; enter the {kind} name manually"
    ))
}

fn mongo_error(error: mongodb::error::Error) -> AppError {
    AppError::msg(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cas_filter_matches_id_and_whole_document() {
        let original = doc! { "_id": 7, "name": "before" };
        let filter = cas_filter(Bson::Int32(7), original.clone()).unwrap();
        assert_eq!(
            filter.get_document("_id").unwrap().get_i32("$eq").unwrap(),
            7
        );
        assert_eq!(
            filter
                .get_document("$expr")
                .unwrap()
                .get_array("$cond")
                .unwrap()[0]
                .as_document()
                .unwrap()
                .get_array("$eq")
                .unwrap()[0],
            Bson::String("$$ROOT".into())
        );
    }

    #[test]
    fn write_requires_exact_canonical_document() {
        let canonical = canonical(doc! { "_id": 1, "n": 2 }).unwrap();
        assert!(parse_canonical_document(&canonical).is_ok());
        assert!(parse_canonical_document(r#"{\"_id\":1,\"n\":2}"#).is_err());
    }

    #[test]
    fn canonical_round_trip_preserves_document_and_nested_key_order() {
        let original = doc! {
            "z": 1,
            "a": { "nested_z": 2, "nested_a": 3 },
            "_id": "ordered",
        };
        let text = canonical(original.clone()).unwrap();
        let parsed = parse_canonical_document(&text).unwrap();
        assert_eq!(parsed, original);
        assert_eq!(parsed.keys().collect::<Vec<_>>(), ["z", "a", "_id"]);
        let nested = parsed.get_document("a").unwrap();
        assert_eq!(nested.keys().collect::<Vec<_>>(), ["nested_z", "nested_a"]);
    }

    #[test]
    fn metadata_budget_rejects_excess_count_and_size() {
        assert!(bounded_metadata(&["test".into()], "database").is_ok());
        assert!(bounded_metadata(&vec!["a".into(); MAX_METADATA_ITEMS + 1], "database").is_err());
        assert!(bounded_metadata(&["a".repeat(MAX_METADATA_BYTES + 1)], "collection").is_err());
    }

    #[test]
    fn numeric_type_checks_distinguish_equal_values() {
        let guard = |v| storage_type_guard(&v, "$field".into(), &mut 0, 0).unwrap();
        assert_ne!(guard(Bson::Int32(7)), guard(Bson::Int64(7)));
        assert_ne!(guard(Bson::Double(7.0)), guard(Bson::Int64(7)));
    }
}
