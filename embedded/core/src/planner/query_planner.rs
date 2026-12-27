use rusqlite::Connection;

use crate::{
    error::VecXError,
    types::{
        CollectionConfig, DeleteCollection, DeletePoint, InsertPoint, QueryPlan, SearchPoint,
        UpdatePoint,
    },
};

pub(crate) trait QueryPlanner: Send + Sync {
    fn plan_create_collection(
        &self,
        collection_config: CollectionConfig,
    ) -> Result<Vec<QueryPlan>, VecXError>;
    fn plan_insert_query(
        &self,
        conn: &Connection,
        create_point: InsertPoint,
    ) -> Result<Vec<QueryPlan>, VecXError>;
    fn plan_delete_query(&self, delete_point: DeletePoint) -> Result<Vec<QueryPlan>, VecXError>;
    fn plan_update_query(
        &self,
        conn: &Connection,
        update_point: UpdatePoint,
    ) -> Result<UpdateQueryPlan, VecXError>;
    fn plan_delete_collection_query(&self, delete_collection: DeleteCollection) -> Result<Vec<QueryPlan>, VecXError>;
    fn plan_search_query(
        &self,
        conn: &Connection,
        search_point: SearchPoint,
    ) -> Result<QueryPlan, VecXError>;
    fn plan_collection_exists_query(&self, collection_name: &str) -> Result<QueryPlan, VecXError>;
}

/// Statements for an update. Unlike the other operations an update is not a
/// fixed list of statements: the executor reads the old vector first so it can
/// check the dimension and put the vector back if the commit fails.
pub(crate) struct UpdateQueryPlan {
    pub id: u64,
    /// Returns the number of payload rows with rowid `?1`.
    pub exists_sql: String,
    /// Replace the payload row; run inside the transaction.
    pub payload_plans: Vec<QueryPlan>,
    pub vector: Option<VectorUpdatePlan>,
}

pub(crate) struct VectorUpdatePlan {
    /// Returns the current vector of rowid `?1` as JSON.
    pub select_old_sql: String,
    /// Sets the vector of rowid `?2` to the JSON vector `?1`.
    pub update_sql: String,
    pub new_vector_json: String,
    pub dimension: usize,
}
