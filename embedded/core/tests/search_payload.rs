//! Search with a payload_search_query that does not select `rowid` (issue #8).

use std::collections::{HashMap, HashSet};

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use vector_xlite::customizer::SqliteConnectionCustomizer;
use vector_xlite::error::VecXError;
use vector_xlite::types::*;
use vector_xlite::VectorXLite;

const NAMES: [&str; 3] = ["Alice", "Bob", "Charlie"];

/// In-memory pool. VectorXLite keeps one connection; the other is for direct payload inserts.
fn new_pool() -> Pool<SqliteConnectionManager> {
    Pool::builder()
        .max_size(2)
        .connection_customizer(SqliteConnectionCustomizer::new())
        .build(SqliteConnectionManager::memory())
        .unwrap()
}

/// Creates collection `person` with the given schema and points 1..=3
/// (Alice, Bob, Charlie) at unit vectors e1, e2, e3.
fn setup(schema: &str) -> (VectorXLite, Pool<SqliteConnectionManager>) {
    let pool = new_pool();
    let vlite = VectorXLite::new(pool.clone()).unwrap();

    let config = CollectionConfigBuilder::default()
        .collection_name("person")
        .distance(DistanceFunction::L2)
        .vector_dimension(4)
        .payload_table_schema(schema)
        .build()
        .unwrap();
    vlite.create_collection(config).unwrap();

    for (i, name) in NAMES.iter().enumerate() {
        let mut vector = vec![0.0f32; 4];
        vector[i] = 1.0;
        let point = InsertPoint::builder()
            .collection_name("person")
            .id(i as u64 + 1)
            .vector(vector)
            .payload_insert_query(format!("insert into person(name) values ('{name}')"))
            .build()
            .unwrap();
        vlite.insert(point).unwrap();
    }

    (vlite, pool)
}

fn search(vlite: &VectorXLite, query: &str) -> Result<Vec<HashMap<String, String>>, VecXError> {
    let search_point = SearchPoint::builder()
        .collection_name("person")
        .vector(vec![1.0, 0.0, 0.0, 0.0])
        .top_k(3)
        .payload_search_query(query)
        .build()
        .unwrap();
    vlite.search(search_point)
}

/// Checks the results: the nearest is Alice, every name belongs to its rowid,
/// the internal join column is not exposed, and exactly `expected_ids` are returned.
fn assert_results(results: &[HashMap<String, String>], expected_ids: &[i64]) {
    assert_eq!(results.len(), expected_ids.len(), "results: {results:?}");

    let mut ids = HashSet::new();
    for row in results {
        assert!(!row.contains_key("__vx_rowid"), "internal column leaked: {row:?}");
        let id: i64 = row["rowid"].parse().unwrap();
        assert_eq!(row["name"], NAMES[(id - 1) as usize], "row: {row:?}");
        ids.insert(id);
    }
    assert_eq!(ids, expected_ids.iter().copied().collect::<HashSet<_>>());
}

#[test]
fn search_rowid_pk_selecting_only_name() {
    let (vlite, _pool) = setup("create table person (rowid integer primary key, name text)");

    let results = search(&vlite, "select name from person").unwrap();

    assert_results(&results, &[1, 2, 3]);
    assert_eq!(results[0]["rowid"], "1");
    assert_eq!(results[0]["name"], "Alice");
}

#[test]
fn search_id_pk_selecting_star() {
    let (vlite, _pool) = setup("create table person (id integer primary key, name text)");

    let results = search(&vlite, "select * from person").unwrap();

    assert_results(&results, &[1, 2, 3]);
    assert_eq!(results[0]["rowid"], "1");
    for row in &results {
        assert_eq!(row["id"], row["rowid"], "row: {row:?}");
    }
}

#[test]
fn search_selecting_rowid_and_name_still_works() {
    let (vlite, _pool) = setup("create table person (rowid integer primary key, name text)");

    let results = search(&vlite, "select rowid, name from person").unwrap();

    assert_results(&results, &[1, 2, 3]);
    assert_eq!(results[0]["name"], "Alice");
}

#[test]
fn search_id_pk_selecting_only_name_with_filter() {
    let (vlite, _pool) = setup("create table person (id integer primary key, name text)");

    let results = search(&vlite, "select name from person where name != 'Alice'").unwrap();

    assert_results(&results, &[2, 3]);
}

#[test]
fn search_large_payload_selecting_only_name() {
    // More than 10,000 matching payload rows takes the non-selective planner path.
    let (vlite, pool) = setup("create table person (rowid integer primary key, name text)");
    {
        let mut conn = pool.get().unwrap();
        let trx = conn.transaction().unwrap();
        {
            let mut stmt = trx
                .prepare("insert into person(rowid, name) values (?1, 'filler')")
                .unwrap();
            for id in 1000..11_000i64 {
                stmt.execute([id]).unwrap();
            }
        }
        trx.commit().unwrap();
    }

    let results = search(&vlite, "select name from person").unwrap();

    assert_results(&results, &[1, 2, 3]);
    assert_eq!(results[0]["name"], "Alice");
}

#[test]
fn search_with_group_by_returns_clear_error() {
    let (vlite, _pool) = setup("create table person (rowid integer primary key, name text)");

    match search(&vlite, "select name from person group by name") {
        Err(VecXError::InvalidQueryError(msg)) => {
            assert!(msg.contains("GROUP BY"), "message: {msg}");
        }
        other => panic!("expected InvalidQueryError, got {other:?}"),
    }
}

#[test]
fn search_filtered_by_one_rowid() {
    for schema in [
        "create table person (rowid integer primary key, name text)",
        "create table person (id integer primary key, name text)",
    ] {
        let (vlite, _pool) = setup(schema);

        let results = search(&vlite, "select * from person where rowid = 2").unwrap();

        assert_results(&results, &[2]);
    }
}
