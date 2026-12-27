use rusqlite::Connection;

use crate::{error::VecXError, planner::UpdateQueryPlan, types::QueryPlan};

pub(crate) trait QueryExecutor: Send + Sync {
    fn execute_create_collection_query(
        &self,
        conn: &mut Connection,
        query_plans: Vec<QueryPlan>,
    ) -> Result<(), VecXError>;
    fn execute_insert_query(
        &self,
        conn: &mut Connection,
        query_plans: Vec<QueryPlan>,
    ) -> Result<(), VecXError>;
    fn execute_delete_query(
        &self,
        conn: &mut Connection,
        query_plans: Vec<QueryPlan>,
    ) -> Result<(), VecXError>;
    fn execute_update_query(
        &self,
        conn: &mut Connection,
        update_plan: UpdateQueryPlan,
    ) -> Result<(), VecXError>;
    fn execute_delete_collection_query(
        &self,
        conn: &mut Connection,
        query_plans: Vec<QueryPlan>,
    ) -> Result<(), VecXError>;
    fn execute_search_query(
        &self,
        conn: &Connection,
        query_plan: QueryPlan,
    ) -> Result<Vec<std::collections::HashMap<String, String>>, VecXError>;
    fn execute_collection_exists_query(
        &self,
        conn: &Connection,
        query_plan: QueryPlan,
    ) -> Result<bool, VecXError>;
}
