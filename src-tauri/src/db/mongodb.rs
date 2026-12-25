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
const MAX_PIPELINE_STAGES: usize = 50;

#[derive(Clone)]
pub struct MongoHandle(Client);

#[derive(Debug, Clone, Serialize)]
pub struct MongoFindResult {
    pub documents: Vec<String>,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_count: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MongoIndexInfo {
    pub name: String,
    pub keys: String,
    pub unique: bool,
    pub sparse: bool,
    pub ttl_seconds: Option<i64>,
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

    pub async fn admin_command(&self, command: Document) -> AppResult<Document> {
        tokio::time::timeout(
            QUERY_TIMEOUT,
            self.0.database("admin").run_command(command),
        )
        .await
        .map_err(|_| AppError::msg("MongoDB admin command timed out after 15 seconds"))?
        .map_err(mongo_error)
    }

    pub async fn find(
        &self,
        database: &str,
        collection: &str,
        filter: &str,
        skip: u32,
        limit: u32,
    ) -> AppResult<MongoFindResult> {
        self.find_with_options(database, collection, filter, skip, limit, None, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn find_with_options(
        &self,
        database: &str,
        collection: &str,
        filter: &str,
        skip: u32,
        limit: u32,
        sort: Option<&str>,
        projection: Option<&str>,
    ) -> AppResult<MongoFindResult> {
        tokio::time::timeout(
            QUERY_TIMEOUT,
            self.find_inner(database, collection, filter, skip, limit, sort, projection),
        )
        .await
        .map_err(|_| AppError::msg("MongoDB find timed out after 15 seconds"))?
    }

    #[allow(clippy::too_many_arguments)]
    async fn find_inner(
        &self,
        database: &str,
        collection: &str,
        filter: &str,
        skip: u32,
        limit: u32,
        sort: Option<&str>,
        projection: Option<&str>,
    ) -> AppResult<MongoFindResult> {
        let filter_doc = parse_document(filter)?;
        let sort_doc = match sort.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => parse_document(s)?,
            None => doc! { "_id": 1 },
        };
        let proj_doc = match projection.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => Some(parse_document(p)?),
            None => None,
        };
        let take = limit.clamp(1, MAX_FIND_LIMIT);
        let coll = self.0.database(database).collection::<Document>(collection);

        // Best-effort total count so pagination displays total documents when permitted.
        let total_count = if filter_doc.is_empty() {
            coll.estimated_document_count().await.ok()
        } else {
            coll.count_documents(filter_doc.clone()).await.ok()
        };

        let mut action = coll
            .find(filter_doc)
            .sort(sort_doc)
            .skip(skip as u64)
            .limit((take + 1) as i64);
        if let Some(proj) = proj_doc {
            action = action.projection(proj);
        }
        let mut cursor = action.await.map_err(mongo_error)?;
        let mut documents = Vec::with_capacity(take as usize);
        let mut page_bytes = 0usize;
        while let Some(document) = cursor.try_next().await.map_err(mongo_error)? {
            if documents.len() == take as usize {
                return Ok(MongoFindResult {
                    documents,
                    has_more: true,
                    total_count,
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
                    total_count,
                });
            }
            page_bytes += document.len();
            documents.push(document);
        }
        Ok(MongoFindResult {
            documents,
            has_more: false,
            total_count,
        })
    }

    pub async fn aggregate(
        &self,
        database: &str,
        collection: &str,
        pipeline: &str,
        allow_write: bool,
    ) -> AppResult<MongoFindResult> {
        let stages = parse_pipeline(pipeline, allow_write)?;
        tokio::time::timeout(QUERY_TIMEOUT, async {
            let mut cursor = self
                .0
                .database(database)
                .collection::<Document>(collection)
                .aggregate(stages)
                .await
                .map_err(mongo_error)?;
            let mut documents = Vec::new();
            let mut page_bytes = 0usize;
            while let Some(document) = cursor.try_next().await.map_err(mongo_error)? {
                if documents.len() == MAX_FIND_LIMIT as usize {
                    return Ok(MongoFindResult {
                        documents,
                        has_more: true,
                        total_count: None,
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
                        total_count: None,
                    });
                }
                page_bytes += document.len();
                documents.push(document);
            }
            Ok(MongoFindResult {
                documents,
                has_more: false,
                total_count: None,
            })
        })
        .await
        .map_err(|_| AppError::msg("MongoDB aggregation timed out after 15 seconds"))?
    }

    pub async fn list_indexes(
        &self,
        database: &str,
        collection: &str,
    ) -> AppResult<Vec<MongoIndexInfo>> {
        tokio::time::timeout(QUERY_TIMEOUT, async {
            let mut cursor = self
                .0
                .database(database)
                .run_cursor_command(doc! { "listIndexes": collection })
                .await
                .map_err(mongo_error)?;
            let mut indexes = Vec::new();
            while let Some(spec) = cursor.try_next().await.map_err(mongo_error)? {
                let name = spec
                    .get_str("name")
                    .unwrap_or_default()
                    .to_owned();
                let keys = spec
                    .get_document("key")
                    .ok()
                    .and_then(|d| serde_json::to_string(&Bson::Document(d.clone()).into_relaxed_extjson()).ok())
                    .unwrap_or_else(|| "{}".into());
                let unique = spec.get_bool("unique").unwrap_or(false);
                let sparse = spec.get_bool("sparse").unwrap_or(false);
                let ttl_seconds = spec
                    .get("expireAfterSeconds")
                    .and_then(|v| v.as_i64().or_else(|| v.as_i32().map(i64::from)));
                indexes.push(MongoIndexInfo {
                    name,
                    keys,
                    unique,
                    sparse,
                    ttl_seconds,
                });
            }
            Ok(indexes)
        })
        .await
        .map_err(|_| AppError::msg("MongoDB listIndexes timed out after 15 seconds"))?
    }

    pub async fn create_index(
        &self,
        database: &str,
        collection: &str,
        keys_json: &str,
        name: Option<&str>,
        unique: bool,
        sparse: bool,
    ) -> AppResult<()> {
        let key_doc = parse_document(keys_json)?;
        if key_doc.is_empty() {
            return Err(AppError::msg("MongoDB index keys must not be empty"));
        }
        let mut spec = doc! { "key": key_doc };
        let index_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| default_index_name(spec.get_document("key").unwrap()));
        spec.insert("name", index_name);
        if unique {
            spec.insert("unique", true);
        }
        if sparse {
            spec.insert("sparse", true);
        }
        tokio::time::timeout(
            QUERY_TIMEOUT,
            self.0.database(database).run_command(doc! {
                "createIndexes": collection,
                "indexes": [spec],
            }),
        )
        .await
        .map_err(|_| AppError::msg("MongoDB createIndex timed out after 15 seconds"))?
        .map_err(mongo_error)?;
        Ok(())
    }

    pub async fn drop_index(
        &self,
        database: &str,
        collection: &str,
        name: &str,
    ) -> AppResult<()> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(AppError::msg("Index name is required"));
        }
        if trimmed == "_id_" {
            return Err(AppError::msg("Cannot drop the default _id_ index"));
        }
        tokio::time::timeout(
            QUERY_TIMEOUT,
            self.0.database(database).run_command(doc! {
                "dropIndexes": collection,
                "index": trimmed,
            }),
        )
        .await
        .map_err(|_| AppError::msg("MongoDB dropIndex timed out after 15 seconds"))?
        .map_err(mongo_error)?;
        Ok(())
    }

    pub async fn create_collection(&self, database: &str, collection: &str) -> AppResult<()> {
        let trimmed = collection.trim();
        if trimmed.is_empty() {
            return Err(AppError::msg("Collection name is required"));
        }
        tokio::time::timeout(
            QUERY_TIMEOUT,
            self.0.database(database).create_collection(trimmed),
        )
        .await
        .map_err(|_| AppError::msg("MongoDB createCollection timed out after 15 seconds"))?
        .map_err(mongo_error)?;
        Ok(())
    }

    pub async fn drop_collection(&self, database: &str, collection: &str) -> AppResult<()> {
        let trimmed = collection.trim();
        if trimmed.is_empty() {
            return Err(AppError::msg("Collection name is required"));
        }
        tokio::time::timeout(
            QUERY_TIMEOUT,
            self.0
                .database(database)
                .collection::<Document>(trimmed)
                .drop(),
        )
        .await
        .map_err(|_| AppError::msg("MongoDB dropCollection timed out after 15 seconds"))?
        .map_err(mongo_error)?;
        Ok(())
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

fn parse_pipeline(input: &str, allow_write: bool) -> AppResult<Vec<Document>> {
    if input.len() > MAX_DOCUMENT_BYTES {
        return Err(AppError::msg("MongoDB pipeline exceeds 8 MiB"));
    }
    let value: serde_json::Value = serde_json::from_str(input)
        .map_err(|e| AppError::msg(format!("invalid MongoDB pipeline JSON: {e}")))?;
    let bson = Bson::try_from(value)
        .map_err(|e| AppError::msg(format!("invalid MongoDB pipeline Extended JSON: {e}")))?;
    let Bson::Array(items) = bson else {
        return Err(AppError::msg("MongoDB aggregation pipeline must be a JSON array"));
    };
    if items.len() > MAX_PIPELINE_STAGES {
        return Err(AppError::msg(format!(
            "MongoDB aggregation pipeline supports at most {MAX_PIPELINE_STAGES} stages"
        )));
    }
    let mut stages = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        let Some(doc) = item.as_document().cloned() else {
            return Err(AppError::msg(format!(
                "MongoDB pipeline stage #{} must be a JSON object",
                idx + 1
            )));
        };
        if !allow_write && (doc.contains_key("$out") || doc.contains_key("$merge")) {
            return Err(AppError::msg(
                "Connection is read-only — $out and $merge stages are blocked",
            ));
        }
        stages.push(doc);
    }
    Ok(stages)
}

fn default_index_name(keys: &Document) -> String {
    keys.iter()
        .map(|(k, v)| match v {
            Bson::Int32(n) => format!("{k}_{n}"),
            Bson::Int64(n) => format!("{k}_{n}"),
            Bson::Double(n) => format!("{k}_{}", *n as i64),
            Bson::String(s) => format!("{k}_{s}"),
            _ => format!("{k}_1"),
        })
        .collect::<Vec<_>>()
        .join("_")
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

    #[test]
    fn parse_pipeline_blocks_out_and_merge_when_readonly() {
        assert!(parse_pipeline(r#"[{"$match":{"status":"ok"}},{"$limit":10}]"#, false).is_ok());
        assert!(parse_pipeline(r#"[{"$out":"archive"}]"#, false).is_err());
        assert!(parse_pipeline(r#"[{"$merge":{"into":"archive"}}]"#, false).is_err());
        assert!(parse_pipeline(r#"[{"$out":"archive"}]"#, true).is_ok());
        assert!(parse_pipeline(r#"{"$match":{}}"#, true).is_err());
    }

    #[test]
    fn default_index_name_matches_mongodb_convention() {
        let name = default_index_name(&doc! { "email": 1, "created_at": -1 });
        assert_eq!(name, "email_1_created_at_-1");
    }
}
