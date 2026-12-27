use crate::conversions::*;
use crate::proto::{self as pb, vector_x_lite_pb_server::VectorXLitePb};
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use std::path::{Path, PathBuf};
use tonic::{Request, Response, Status};
use tokio_stream::wrappers::ReceiverStream;
use vector_xlite::VectorXLite;
use vector_xlite::snapshot::{SnapshotChunk, SnapshotConfig, SnapshotExporter, SnapshotImporter};
use vector_xlite::types::{CollectionConfig, DeleteCollection, DeletePoint, InsertPoint, SearchPoint};

/// Prefix vector_xlite gives a collection's vectorlite table
/// (`VECTOR_TABLE_PREFIX` in vector_xlite, which is crate-private).
const VECTOR_TABLE_PREFIX: &str = "vt_vector_";

pub struct VectorXLiteGrpc {
    vxlite: VectorXLite,
    pool: Pool<SqliteConnectionManager>,
    index_file_paths: Vec<String>,
    index_dir: PathBuf,
}

impl VectorXLiteGrpc {
    /// Creates the service. Each collection's HNSW index is stored in
    /// `index_dir/<collection name in lowercase>.idx`.
    pub fn new(connection_pool: Pool<SqliteConnectionManager>, index_dir: PathBuf) -> Self {
        Self::with_index_paths(connection_pool, index_dir, Vec::new())
    }

    /// Creates a new VectorXLiteGrpc with specified index file paths for snapshot restore.
    pub fn with_index_paths(
        connection_pool: Pool<SqliteConnectionManager>,
        index_dir: PathBuf,
        index_paths: Vec<String>,
    ) -> Self {
        let inner = VectorXLite::new(connection_pool.clone()).expect("failed to setup vector db.");

        VectorXLiteGrpc {
            vxlite: inner,
            pool: connection_pool,
            index_file_paths: index_paths,
            index_dir,
        }
    }

    /// The index file the server assigns to `collection_name`.
    ///
    /// SQLite table names are case-insensitive, so two collections can never
    /// differ only by case; lowercasing keeps one file per collection on
    /// case-sensitive and case-insensitive file systems alike.
    fn index_file_for(&self, collection_name: &str) -> PathBuf {
        index_file_path(&self.index_dir, collection_name)
    }

    /// `CREATE` statements of all vectorlite tables in the database.
    fn vector_table_sqls(&self) -> Result<Vec<(String, String)>, Status> {
        // A separate pooled connection only reads sqlite_master here; it never
        // touches a vectorlite table, so it never loads or writes an index.
        let conn = self
            .pool
            .get()
            .map_err(|e| Status::internal(e.to_string()))?;
        let mut stmt = conn
            .prepare(
                "SELECT name, sql FROM sqlite_master \
                 WHERE type = 'table' AND sql LIKE '%vectorlite%'",
            )
            .map_err(|e| Status::internal(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(|e| Status::internal(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(rows)
    }
}

/// `index_dir/<collection name in lowercase>.idx`
pub fn index_file_path(index_dir: &Path, collection_name: &str) -> PathBuf {
    index_dir.join(format!("{}.idx", collection_name.to_lowercase()))
}

/// Accepts only plain SQL identifiers, so a collection name maps to exactly
/// one index file name and cannot inject anything into the generated SQL.
pub fn validate_collection_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let valid = match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid collection name '{}': use letters, digits and '_', not starting with a digit",
            name
        ))
    }
}

/// Whether a vectorlite `CREATE VIRTUAL TABLE` statement uses `path` as its
/// index file (the path is the last, unquoted argument).
fn sql_uses_index_file(sql: &str, path: &str) -> bool {
    let trimmed = sql.trim_end().trim_end_matches(';').trim_end();
    match trimmed.strip_suffix(')') {
        Some(rest) => rest
            .rsplit(',')
            .next()
            .map(|last| last.trim().trim_matches(|c| c == '\'' || c == '"') == path)
            .unwrap_or(false),
        None => false,
    }
}

#[tonic::async_trait]
impl VectorXLitePb for VectorXLiteGrpc {
    async fn create_collection(
        &self,
        req: Request<pb::CollectionConfigPb>,
    ) -> Result<Response<pb::EmptyPb>, Status> {
        let mut cfg = req.into_inner();
        validate_collection_name(&cfg.collection_name).map_err(Status::invalid_argument)?;

        // The server owns index file placement, so that the index lands in the
        // persistent INDEX_PATH and no two collections share one file.
        let index_path = self.index_file_for(&cfg.collection_name);
        let index_path_str = index_path
            .to_str()
            .ok_or_else(|| Status::internal("index path is not valid UTF-8"))?
            .to_string();
        if !cfg.index_file_path.is_empty() && cfg.index_file_path != index_path_str {
            return Err(Status::invalid_argument(format!(
                "index_file_path is assigned by the server; leave it empty (would be '{}')",
                index_path_str
            )));
        }
        cfg.index_file_path = index_path_str.clone();

        let exists = self
            .vxlite
            .collection_exists(&cfg.collection_name)
            .map_err(|e| Status::internal(e.to_string()))?;
        if exists {
            return Err(Status::already_exists(format!(
                "collection '{}' already exists",
                cfg.collection_name
            )));
        }

        // Collections created before the server assigned index files may use
        // any path; never let a new collection share one.
        if let Some((table, _)) = self
            .vector_table_sqls()?
            .into_iter()
            .find(|(_, sql)| sql_uses_index_file(sql, &index_path_str))
        {
            return Err(Status::already_exists(format!(
                "index file '{}' is already used by table '{}'",
                index_path_str, table
            )));
        }

        // A file left by a collection that no longer exists would be loaded by
        // vectorlite and bring back its old vectors.
        if index_path.exists() {
            std::fs::remove_file(&index_path).map_err(|e| {
                Status::internal(format!(
                    "failed to remove stale index file '{}': {}",
                    index_path_str, e
                ))
            })?;
        }

        let cfg = CollectionConfig::try_from(cfg).map_err(|e| Status::invalid_argument(e))?;

        self.vxlite
            .create_collection(cfg)
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(pb::EmptyPb {}))
    }

    async fn insert(
        &self,
        req: Request<pb::InsertPointPb>,
    ) -> Result<Response<pb::EmptyPb>, Status> {
        let ip = req.into_inner();
        let point = InsertPoint::try_from(ip).map_err(|e| Status::invalid_argument(e))?;

        self.vxlite
            .insert(point)
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(pb::EmptyPb {}))
    }

    async fn delete(
        &self,
        req: Request<pb::DeleteRequestPb>,
    ) -> Result<Response<pb::DeleteResponsePb>, Status> {
        let dr = req.into_inner();
        let delete_point = DeletePoint::try_from(dr).map_err(|e| Status::invalid_argument(e))?;

        self.vxlite
            .delete(delete_point)
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(pb::DeleteResponsePb {
            success: true,
            message: "Delete operation successful".to_string(),
        }))
    }

    async fn delete_collection(
        &self,
        req: Request<pb::DeleteCollectionRequestPb>,
    ) -> Result<Response<pb::DeleteResponsePb>, Status> {
        let dcr = req.into_inner();
        let collection_name = dcr.collection_name.clone();
        let delete_collection =
            DeleteCollection::try_from(dcr).map_err(|e| Status::invalid_argument(e))?;

        // Only remove the server-assigned file, and only if this collection's
        // vector table really uses it.
        let index_path = self.index_file_for(&collection_name);
        let owned_index_file = match index_path.to_str() {
            Some(path) if validate_collection_name(&collection_name).is_ok() => {
                let table = format!("{}{}", VECTOR_TABLE_PREFIX, collection_name);
                self.vector_table_sqls()?.into_iter().any(|(name, sql)| {
                    name.eq_ignore_ascii_case(&table) && sql_uses_index_file(&sql, path)
                })
            }
            _ => false,
        };

        self.vxlite
            .delete_collection(delete_collection)
            .map_err(|e| Status::internal(e.to_string()))?;

        if owned_index_file && index_path.exists() {
            std::fs::remove_file(&index_path).map_err(|e| {
                Status::internal(format!(
                    "collection deleted, but failed to remove index file '{}': {}",
                    index_path.display(),
                    e
                ))
            })?;
        }

        Ok(Response::new(pb::DeleteResponsePb {
            success: true,
            message: "Delete collection operation successful".to_string(),
        }))
    }

    async fn search(
        &self,
        req: Request<pb::SearchPointPb>,
    ) -> Result<Response<pb::SearchResponsePb>, Status> {
        let sp = req.into_inner();
        let search_point = SearchPoint::try_from(sp).map_err(|e| Status::invalid_argument(e))?;

        let results = self
            .vxlite
            .search(search_point)
            .map_err(|e| Status::internal(e.to_string()))?;

        let pb_results = results
            .into_iter()
            .map(|row_map| {
                // expect rowid and distance presence (planner/executor should provide names)
                let rowid = row_map
                    .get("rowid")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                let distance = row_map
                    .get("distance")
                    .and_then(|s| s.parse::<f32>().ok())
                    .unwrap_or(0.0);
                build_search_item(rowid, distance, row_map)
            })
            .collect();

        Ok(Response::new(pb::SearchResponsePb {
            results: pb_results,
        }))
    }

    async fn collection_exists(
        &self,
        req: Request<pb::CollectionExistsRequestPb>,
    ) -> Result<Response<pb::CollectionExistsResponsePb>, Status> {
        let collection_name = req.into_inner().collection_name;

        let exists = self
            .vxlite
            .collection_exists(&collection_name)
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(pb::CollectionExistsResponsePb { exists }))
    }

    /// Streaming response type for export_snapshot
    type ExportSnapshotStream = ReceiverStream<Result<pb::SnapshotChunkPb, Status>>;

    /// Export a consistent snapshot of the database and index files.
    ///
    /// Streams snapshot chunks for Raft FSM to persist. The first chunk contains
    /// metadata about the snapshot, followed by file data chunks.
    async fn export_snapshot(
        &self,
        req: Request<pb::ExportSnapshotRequestPb>,
    ) -> Result<Response<Self::ExportSnapshotStream>, Status> {
        let request = req.into_inner();
        let config: SnapshotConfig = request.into();

        // Create exporter
        let exporter = SnapshotExporter::new(self.pool.clone(), config);

        // Create a channel for streaming chunks
        let (tx, rx) = tokio::sync::mpsc::channel(32);

        // Spawn task to export and send chunks
        let export_result = exporter.export();
        tokio::spawn(async move {
            match export_result {
                Ok(chunk_iter) => {
                    for chunk in chunk_iter {
                        let pb_chunk: pb::SnapshotChunkPb = chunk.into();
                        if tx.send(Ok(pb_chunk)).await.is_err() {
                            break; // Client disconnected
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(Status::internal(e.to_string()))).await;
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    /// Import a snapshot and restore the database and index files.
    ///
    /// Accepts streamed snapshot chunks and atomically restores the database.
    /// Uses a temp-file-then-replace strategy to ensure data integrity.
    async fn import_snapshot(
        &self,
        req: Request<tonic::Streaming<pb::SnapshotChunkPb>>,
    ) -> Result<Response<pb::ImportSnapshotResponsePb>, Status> {
        let mut stream = req.into_inner();

        // Collect all chunks
        let mut chunks: Vec<SnapshotChunk> = Vec::new();
        while let Some(chunk_result) = stream.message().await? {
            chunks.push(chunk_result.into());
        }

        // Create importer and restore
        let importer = SnapshotImporter::with_defaults(self.pool.clone())
            .with_index_paths(self.index_file_paths.clone());

        let result = importer
            .import(chunks.into_iter())
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(result.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_names_must_be_identifiers() {
        assert!(validate_collection_name("items").is_ok());
        assert!(validate_collection_name("_Items_2").is_ok());
        for bad in ["", "2items", "my items", "a/b", "a,b", "../x", "a.b", "a)"] {
            assert!(validate_collection_name(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn each_collection_gets_its_own_file() {
        let dir = Path::new("/data/indexes");
        assert_eq!(index_file_path(dir, "Items"), dir.join("items.idx"));
        assert_ne!(index_file_path(dir, "a"), index_file_path(dir, "b"));
    }

    #[test]
    fn detects_index_file_in_create_sql() {
        let sql = "CREATE VIRTUAL TABLE vt_vector_a USING vectorlite(vector_embedding float32[3] cosine, hnsw(max_elements=100000) , /data/indexes/a.idx)";
        assert!(sql_uses_index_file(sql, "/data/indexes/a.idx"));
        assert!(!sql_uses_index_file(sql, "/data/indexes/b.idx"));
        assert!(!sql_uses_index_file(sql, "a.idx"));

        let no_file = "CREATE VIRTUAL TABLE vt_vector_a USING vectorlite(vector_embedding float32[3] cosine, hnsw(max_elements=100000))";
        assert!(!sql_uses_index_file(no_file, "/data/indexes/a.idx"));
    }
}
