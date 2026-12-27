use crate::error::VecXError;
use crate::executor::{QueryExecutor, SqliteQueryExecutor};
use crate::planner::{QueryPlanner, SqliteQueryPlanner};
use crate::types::*;
use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

/// Embedded vector store on top of SQLite and the vectorlite extension.
///
/// # Connection model
///
/// vectorlite keeps each HNSW index in the memory of the SQLite connection
/// that opened the virtual table. It reads the index file when the table is
/// connected and writes it back only when that connection closes. Two
/// connections to the same database therefore hold two separate indexes:
/// a vector inserted through one is invisible to searches through the other.
///
/// To keep a single, consistent index, `VectorXLite` takes one connection
/// out of the pool when it is created and runs every operation on it,
/// one at a time, behind a mutex. The connection goes back to the pool
/// when the `VectorXLite` is dropped, which is also when vectorlite saves
/// file-backed indexes to disk.
///
/// Consequences:
/// - A `VectorXLite` is safe to share between threads (for example in an
///   `Arc`); calls are serialized, so they do not run in parallel.
/// - The instance holds one pool slot for its whole lifetime. Use a pool with
///   `max_size >= 2` if other code also needs connections from the same pool.
/// - Create one `VectorXLite` per database and share it. Separate instances
///   hold separate connections, and so separate HNSW indexes.
pub struct VectorXLite {
    query_planner: Box<dyn QueryPlanner>,
    query_executor: Box<dyn QueryExecutor>,
    connection: Mutex<PooledConnection<SqliteConnectionManager>>,
}

impl VectorXLite {
    /// Creates a store that runs all operations on one connection taken from
    /// `connection_pool`. See the type-level docs for why.
    pub fn new(connection_pool: Pool<SqliteConnectionManager>) -> Result<VectorXLite, VecXError> {
        let connection = connection_pool.get()?;

        Ok(VectorXLite {
            query_planner: SqliteQueryPlanner::new(),
            query_executor: SqliteQueryExecutor::new(),
            connection: Mutex::new(connection),
        })
    }

    /// Locks the shared connection.
    ///
    /// A panic in another thread while it held the lock does not leave the
    /// connection unusable: an open transaction is rolled back when it is
    /// dropped during unwinding, so the poisoned lock is recovered.
    fn connection(&self) -> MutexGuard<'_, PooledConnection<SqliteConnectionManager>> {
        self.connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl VectorXLite {
    pub fn create_collection(&self, collection_config: CollectionConfig) -> Result<(), VecXError> {
        let query_plans = self
            .query_planner
            .plan_create_collection(collection_config)?;

        let mut conn = self.connection();
        self.query_executor
            .execute_create_collection_query(&mut conn, query_plans)
    }

    pub fn insert(&self, create_point: InsertPoint) -> Result<(), VecXError> {
        let mut conn = self.connection();
        let query_plans = self.query_planner.plan_insert_query(&conn, create_point)?;

        self.query_executor.execute_insert_query(&mut conn, query_plans)
    }

    pub fn search(
        &self,
        search_point: SearchPoint,
    ) -> Result<Vec<HashMap<String, String>>, VecXError> {
        let conn = self.connection();
        let query_plan = self.query_planner.plan_search_query(&conn, search_point)?;

        self.query_executor.execute_search_query(&conn, query_plan)
    }

    /// Checks whether a collection with the given name exists.
    ///
    /// This method verifies if a collection exists by checking for the presence of
    /// the associated tables in the database (payload table and/or virtual vector table).
    ///
    /// # Arguments
    ///
    /// * `collection_name` - The name of the collection to check
    ///
    /// # Returns
    ///
    /// * `Ok(true)` - If the collection exists (at least one associated table is found)
    /// * `Ok(false)` - If the collection does not exist
    /// * `Err(VecXError)` - If there's an error querying the database
    ///
    /// # Examples
    ///
    /// ```
    /// # use vector_xlite::{VectorXLite, types::CollectionConfig};
    /// # use r2d2::Pool;
    /// # use r2d2_sqlite::SqliteConnectionManager;
    /// # use vector_xlite::customizer::SqliteConnectionCustomizer;
    /// # let manager = SqliteConnectionManager::memory();
    /// # let pool = Pool::builder()
    /// #     .connection_customizer(SqliteConnectionCustomizer::new())
    /// #     .build(manager)
    /// #     .unwrap();
    /// # let vlite = VectorXLite::new(pool).unwrap();
    /// // Check if a collection exists before creating it
    /// if !vlite.collection_exists("my_collection")? {
    ///     // Create the collection if it doesn't exist
    ///     let config = CollectionConfig::builder()
    ///         .collection_name("my_collection")
    ///         .vector_dimension(128)
    ///         .build()?;
    ///     vlite.create_collection(config)?;
    /// }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn collection_exists(&self, collection_name: &str) -> Result<bool, VecXError> {
        let query_plan = self
            .query_planner
            .plan_collection_exists_query(collection_name)?;

        let conn = self.connection();
        self.query_executor
            .execute_collection_exists_query(&conn, query_plan)
    }

    pub fn delete(&self, delete_point: DeletePoint) -> Result<(), VecXError> {
        let delete_query_plan = self.query_planner.plan_delete_query(delete_point)?;
        let mut conn = self.connection();
        self.query_executor
            .execute_delete_query(&mut conn, delete_query_plan)
    }

    /// Replaces the vector and/or the payload of an existing record.
    ///
    /// The update is atomic across the payload table and the HNSW index: if
    /// any step fails, the old vector and payload stay.
    ///
    /// # Errors
    ///
    /// * [`VecXError::NotFound`] if the collection or the id does not exist.
    ///   Nothing is changed; the record is not created.
    /// * [`VecXError::InvalidQueryError`] if the vector has the wrong dimension.
    /// * [`VecXError::SqlError`] if the payload query or the vector update fails.
    pub fn update(&self, update_point: UpdatePoint) -> Result<(), VecXError> {
        let mut conn = self.connection();
        let update_plan = self.query_planner.plan_update_query(&conn, update_point)?;

        self.query_executor
            .execute_update_query(&mut conn, update_plan)
    }

    pub fn delete_collection(&self, delete_collection: DeleteCollection) -> Result<(), VecXError> {
        let delete_query_plan = self
            .query_planner
            .plan_delete_collection_query(delete_collection)?;
        let mut conn = self.connection();
        self.query_executor
            .execute_delete_collection_query(&mut conn, delete_query_plan)
    }
}
