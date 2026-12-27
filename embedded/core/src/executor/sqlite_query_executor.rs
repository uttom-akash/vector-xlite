use crate::{error::VecXError, executor::query_executor::QueryExecutor, types::QueryPlan};
use rusqlite::{Connection, Result};
use std::collections::HashMap;

pub(crate) struct SqliteQueryExecutor;

impl SqliteQueryExecutor {
    pub fn new() -> Box<dyn QueryExecutor> {
        Box::new(SqliteQueryExecutor)
    }

    /// Runs all plans in one transaction; a failure rolls every statement back.
    fn execute_in_transaction(
        conn: &mut Connection,
        query_plans: &[QueryPlan],
    ) -> Result<(), VecXError> {
        let trx = conn.transaction()?;

        for plan in query_plans {
            trx.execute(&plan.sql, rusqlite::params_from_iter(plan.params.iter()))?;
        }

        trx.commit()?;
        Ok(())
    }
}

impl QueryExecutor for SqliteQueryExecutor {
    fn execute_create_collection_query(
        &self,
        conn: &mut Connection,
        query_plans: Vec<QueryPlan>,
    ) -> Result<(), VecXError> {
        Self::execute_in_transaction(conn, &query_plans)
    }

    fn execute_insert_query(
        &self,
        conn: &mut Connection,
        query_plans: Vec<QueryPlan>,
    ) -> Result<(), VecXError> {
        Self::execute_in_transaction(conn, &query_plans)
    }

    /// Executes a delete operation atomically.
    ///
    /// Removes the vector from both the payload table and the HNSW index
    /// within a single transaction, ensuring consistency.
    fn execute_delete_query(
        &self,
        conn: &mut Connection,
        query_plans: Vec<QueryPlan>,
    ) -> Result<(), VecXError> {
        Self::execute_in_transaction(conn, &query_plans)
    }

    fn execute_delete_collection_query(
        &self,
        conn: &mut Connection,
        query_plans: Vec<QueryPlan>,
    ) -> Result<(), VecXError> {
        Self::execute_in_transaction(conn, &query_plans)
    }

    fn execute_search_query(
        &self,
        conn: &Connection,
        query_plan: QueryPlan,
    ) -> Result<Vec<HashMap<String, String>>, VecXError> {
        let post_process = query_plan.post_process.ok_or_else(|| {
            VecXError::Other("search query plan has no row parser".to_string())
        })?;

        let mut stmt = conn.prepare(&query_plan.sql)?;

        let rows = stmt
            .query_map(rusqlite::params_from_iter(query_plan.params), post_process)?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(rows)
    }

    fn execute_collection_exists_query(
        &self,
        conn: &Connection,
        query_plan: QueryPlan,
    ) -> Result<bool, VecXError> {
        let count: i64 = conn.query_row(
            &query_plan.sql,
            rusqlite::params_from_iter(query_plan.params),
            |row| row.get(0),
        )?;

        // If any table exists (count >= 1), the collection is considered to exist
        Ok(count >= 1)
    }
}
