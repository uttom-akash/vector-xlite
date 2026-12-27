use crate::error::VecXError;
use crate::helper::*;
use crate::planner::query_planner::{QueryPlanner, UpdateQueryPlan, VectorUpdatePlan};
use crate::types::{
    CollectionConfig, DeleteCollection, DeletePoint, InsertPoint, QueryPlan, SearchPoint,
    UpdatePoint,
};
use rusqlite::Connection;

pub(crate) struct SqliteQueryPlanner;

impl SqliteQueryPlanner {
    pub fn new() -> Box<dyn QueryPlanner> {
        Box::new(SqliteQueryPlanner)
    }
}

impl QueryPlanner for SqliteQueryPlanner {
    fn plan_create_collection(
        &self,
        collection_config: CollectionConfig,
    ) -> Result<Vec<QueryPlan>, VecXError> {
        let mut query_plans: Vec<QueryPlan> = Vec::new();

        if collection_config.payload_table_schema.is_some() {
            query_plans.push(QueryPlan {
                sql: collection_config.payload_table_schema.unwrap(),
                params: vec![],
                post_process: None,
            });
        }

        let virtual_table_name = get_vector_table_name(collection_config.collection_name.as_str());

        let mut virtual_table_query = format!(
            "create virtual table {table_name} using vectorlite(vector_embedding float32[{vector_dimension}] {distance_func}, hnsw(max_elements={max_elements}))",
            table_name = virtual_table_name,
            vector_dimension = collection_config.dimension,
            distance_func = collection_config.distance.as_str(),
            max_elements = collection_config.max_elements
        );

        if let Some(index_path) = collection_config.index_file_path {
            virtual_table_query = format!(
                "{} , {})",
                &virtual_table_query[0..virtual_table_query.len() - 1],
                index_path
            );
        }

        query_plans.push(QueryPlan {
            sql: virtual_table_query,
            params: vec![],
            post_process: None,
        });

        Ok(query_plans)
    }

    fn plan_insert_query(
        &self,
        conn: &Connection,
        create_point: InsertPoint,
    ) -> Result<Vec<QueryPlan>, VecXError> {
        let mut query_plans: Vec<QueryPlan> = Vec::new();

        let mut payload_insert_query = create_point.payload_insert_query;
        if payload_insert_query.is_none() {
            payload_insert_query = Some(
                generate_insert_with_defaults(conn, create_point.collection_name.as_str())?,
            );
        }

        query_plans.push(QueryPlan {
            sql: inject_rowid(
                payload_insert_query.as_ref().unwrap(),
                create_point.id.unwrap(),
            ),
            params: vec![],
            post_process: None,
        });

        let vector_json = format!("{:?}", create_point.vector);

        let virtual_table_name = get_vector_table_name(create_point.collection_name.as_str());

        let insert_query = format!(
            "insert into {}(rowid, vector_embedding) values (?, vector_from_json(?))",
            virtual_table_name
        );

        query_plans.push(QueryPlan {
            sql: insert_query,
            params: vec![Box::new(create_point.id), Box::new(vector_json.clone())],
            post_process: None,
        });

        Ok(query_plans)
    }

    /// Plans a delete operation for removing a vector from the collection.
    ///
    /// This creates query plans to atomically delete:
    /// 1. The row from the payload table
    /// 2. The vector from the HNSW index (virtual table)
    ///
    /// Both operations are executed in a transaction to ensure consistency.
    fn plan_delete_query(&self, delete_point: DeletePoint) -> Result<Vec<QueryPlan>, VecXError> {
        let mut query_plans: Vec<QueryPlan> = Vec::new();

        // Delete from payload table
        let payload_delete_sql = format!(
            "DELETE FROM {} WHERE rowid = ?",
            delete_point.collection_name
        );

        query_plans.push(QueryPlan {
            sql: payload_delete_sql,
            params: vec![Box::new(delete_point.id)],
            post_process: None,
        });

        // Delete from vector table (HNSW index)
        let virtual_table_name = get_vector_table_name(delete_point.collection_name.as_str());
        let vector_delete_sql = format!(
            "DELETE FROM {} WHERE rowid = ?",
            virtual_table_name
        );

        query_plans.push(QueryPlan {
            sql: vector_delete_sql,
            params: vec![Box::new(delete_point.id)],
            post_process: None,
        });

        Ok(query_plans)
    }

    /// Plans replacing the vector and/or payload of an existing id.
    ///
    /// The payload is replaced by deleting the row and running the user's
    /// INSERT with the id injected as rowid, the same way insert does.
    fn plan_update_query(
        &self,
        conn: &Connection,
        update_point: UpdatePoint,
    ) -> Result<UpdateQueryPlan, VecXError> {
        let collection_name = update_point.collection_name.as_str();
        let id = update_point.id;

        // Fail early with a clear error if the collection does not exist.
        let table_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [collection_name],
            |row| row.get(0),
        )?;
        if table_count == 0 {
            return Err(VecXError::NotFound(format!(
                "collection '{collection_name}' does not exist"
            )));
        }

        let mut payload_plans = Vec::new();
        if let Some(payload_insert_query) = update_point.payload_insert_query.as_deref() {
            payload_plans.push(QueryPlan {
                sql: format!("DELETE FROM {collection_name} WHERE rowid = ?"),
                params: vec![Box::new(id)],
                post_process: None,
            });
            payload_plans.push(QueryPlan {
                sql: inject_rowid(payload_insert_query, id),
                params: vec![],
                post_process: None,
            });
        }

        let virtual_table_name = get_vector_table_name(collection_name);
        let vector = update_point.vector.map(|vector| VectorUpdatePlan {
            select_old_sql: format!(
                "SELECT vector_to_json(vector_embedding) FROM {virtual_table_name} WHERE rowid = ?1"
            ),
            update_sql: format!(
                "UPDATE {virtual_table_name} SET vector_embedding = vector_from_json(?1) WHERE rowid = ?2"
            ),
            new_vector_json: format!("{:?}", vector),
            dimension: vector.len(),
        });

        Ok(UpdateQueryPlan {
            id,
            exists_sql: format!("SELECT COUNT(*) FROM {collection_name} WHERE rowid = ?1"),
            payload_plans,
            vector,
        })
    }

    fn plan_delete_collection_query(
        &self,
        delete_collection: DeleteCollection,
    ) -> Result<Vec<QueryPlan>, VecXError> {
        let mut query_plans: Vec<QueryPlan> = Vec::new();

        // Drop payload table
        let payload_drop_sql = format!("DROP TABLE {}", delete_collection.collection_name);

        query_plans.push(QueryPlan {
            sql: payload_drop_sql,
            params: vec![],
            post_process: None,
        });

        // Drop vector table (HNSW index)
        let virtual_table_name =
            get_vector_table_name(delete_collection.collection_name.as_str());
        let vector_drop_sql = format!("DROP TABLE {}", virtual_table_name);

        query_plans.push(QueryPlan {
            sql: vector_drop_sql,
            params: vec![],
            post_process: None,
        });

        Ok(query_plans)
    }

    fn plan_search_query(
        &self,
        conn: &Connection,
        search_point: SearchPoint,
    ) -> Result<QueryPlan, VecXError> {
        let vector_json = format!("{:?}", search_point.vector);
        let virtual_table_name = get_vector_table_name(search_point.collection_name.as_str());

        // --- Case 1: No payload filter ---
        if search_point.payload_search_query.is_none() {
            let sql = format!(
                "SELECT rowid, distance
             FROM {}
             WHERE knn_search(vector_embedding, knn_param(vector_from_json(?1), ?2))
             ORDER BY distance",
                virtual_table_name
            );

            return Ok(QueryPlan {
                sql,
                params: vec![Box::new(vector_json), Box::new(search_point.top_k)],
                post_process: Some(Box::new(parse_row_to_map)),
            });
        }

        let user_payload_query = search_point.payload_search_query.as_ref().unwrap();

        // The payload query is joined with the vector table on rowid. It does not have to
        // select rowid itself, so add a hidden rowid column to join on. This fails with a
        // clear error for queries whose rows cannot be mapped to vector ids (GROUP BY, ...).
        let payload_query =
            inject_hidden_rowid(user_payload_query, search_point.collection_name.as_str())?;

        // The joins below use a unary plus on the vector side. Without it SQLite may use the join
        // as a second rowid constraint on the vector table, which accepts only one (seen with a
        // payload filter such as "where rowid = 5").
        let payload_selection_count: i64 = conn.query_one(
            &replace_select_with_count(user_payload_query),
            (),
            |row| row.get(0),
        )?;

        // --- Case 2: Selective payload (< 10k rows) ---
        if payload_selection_count < 10_000 {
            let payload_query_ids = replace_select_with_row_ids(user_payload_query);

            let sql = format!(
                "SELECT vt.rowid, vt.distance, pt.*
             FROM (
                 SELECT vt_inner.rowid, vt_inner.distance
                 FROM {vt_table_name} as vt_inner
                 WHERE knn_search(vt_inner.vector_embedding, knn_param(vector_from_json(?1), ?2))
                 AND vt_inner.rowid in ({payload_query_ids})
             ) AS vt
             INNER JOIN ({payload_query}) AS pt
                 ON +vt.rowid = pt.{SEARCH_ROWID_ALIAS}
             ORDER BY vt.distance LIMIT ?2",
                payload_query_ids = payload_query_ids,
                vt_table_name = virtual_table_name,
                payload_query = payload_query,
            );

            return Ok(QueryPlan {
                sql,
                params: vec![Box::new(vector_json), Box::new(search_point.top_k)],
                post_process: Some(Box::new(parse_search_row_to_map)),
            });
        }

        // --- Case 3: Non-selective payload (> 10k rows) ---
        let sql = format!(
            "SELECT vt.rowid, vt.distance, pt.*
         FROM (
             SELECT vt_inner.rowid, vt_inner.distance
             FROM {vt_table_name} as vt_inner
             WHERE knn_search(vt_inner.vector_embedding, knn_param(vector_from_json(?1), ?2))
         ) AS vt
         INNER JOIN ({payload_query}) AS pt
             ON +vt.rowid = pt.{SEARCH_ROWID_ALIAS}
         ORDER BY vt.distance LIMIT ?3",
            vt_table_name = virtual_table_name,
            payload_query = payload_query,
        );

        Ok(QueryPlan {
            sql,
            params: vec![
                Box::new(vector_json),
                Box::new(10 * search_point.top_k),
                Box::new(search_point.top_k),
            ],
            post_process: Some(Box::new(parse_search_row_to_map)),
        })
    }

    fn plan_collection_exists_query(&self, collection_name: &str) -> Result<QueryPlan, VecXError> {
        // Check if both the payload table and the virtual vector table exist
        let virtual_table_name = get_vector_table_name(collection_name);

        // Query to check if both tables exist in sqlite_master
        let sql = format!(
            "SELECT COUNT(*) as count FROM sqlite_master WHERE type='table' AND name IN (?, ?)"
        );

        Ok(QueryPlan {
            sql,
            params: vec![
                Box::new(collection_name.to_string()),
                Box::new(virtual_table_name),
            ],
            post_process: None,
        })
    }
}

