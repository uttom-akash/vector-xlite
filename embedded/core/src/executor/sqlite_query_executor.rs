use crate::{
    error::VecXError, executor::query_executor::QueryExecutor, planner::UpdateQueryPlan,
    types::QueryPlan,
};
use rusqlite::{params, Connection, OptionalExtension, Result};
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

/// Number of elements in a JSON array of numbers such as `[1.0,2.5]`.
fn json_array_len(json: &str) -> usize {
    let inner = json.trim().trim_start_matches('[').trim_end_matches(']').trim();
    if inner.is_empty() {
        0
    } else {
        inner.split(',').count()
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

    /// Executes an update atomically across the payload table and the HNSW index.
    ///
    /// Changes to the payload table are undone by the SQLite transaction, but
    /// vectorlite does not roll back changes to its in-memory HNSW index. So:
    /// 1. every check that can fail (id exists, vector dimension) runs first;
    /// 2. the payload is replaced inside the transaction;
    /// 3. the vector is replaced last, so if it fails only the payload has
    ///    changed and the transaction rolls it back;
    /// 4. if the commit fails after the vector was replaced, the old vector is
    ///    written back.
    fn execute_update_query(
        &self,
        conn: &mut Connection,
        update_plan: UpdateQueryPlan,
    ) -> Result<(), VecXError> {
        let id = update_plan.id;
        let trx = conn.transaction()?;

        let payload_rows: i64 =
            trx.query_row(&update_plan.exists_sql, params![id], |row| row.get(0))?;
        if payload_rows == 0 {
            return Err(VecXError::NotFound(format!("no record with id {id}")));
        }

        let old_vector_json = match &update_plan.vector {
            Some(vector_plan) => {
                let old: Option<String> = trx
                    .query_row(&vector_plan.select_old_sql, params![id], |row| row.get(0))
                    .optional()?;
                let old = old.ok_or_else(|| {
                    VecXError::NotFound(format!("no vector with id {id}"))
                })?;

                let old_dimension = json_array_len(&old);
                if old_dimension != vector_plan.dimension {
                    return Err(VecXError::InvalidQueryError(format!(
                        "vector has dimension {}, but the collection uses dimension {}",
                        vector_plan.dimension, old_dimension
                    )));
                }
                Some(old)
            }
            None => None,
        };

        for plan in &update_plan.payload_plans {
            trx.execute(&plan.sql, rusqlite::params_from_iter(plan.params.iter()))?;
        }

        if let Some(vector_plan) = &update_plan.vector {
            trx.execute(
                &vector_plan.update_sql,
                params![vector_plan.new_vector_json, id],
            )?;
        }

        if let Err(commit_error) = trx.commit() {
            // The payload changes were rolled back; put the old vector back too.
            if let (Some(vector_plan), Some(old)) = (&update_plan.vector, &old_vector_json) {
                if let Err(restore_error) =
                    conn.execute(&vector_plan.update_sql, params![old, id])
                {
                    return Err(VecXError::SqlError(format!(
                        "update of id {id} failed to commit ({commit_error}) and the old \
                         vector could not be restored ({restore_error})"
                    )));
                }
            }
            return Err(commit_error.into());
        }

        Ok(())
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
