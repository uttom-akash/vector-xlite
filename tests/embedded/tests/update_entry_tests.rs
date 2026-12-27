//! Tests for `VectorXLite::update`: replacing the vector and/or payload of an
//! existing id.
//!
//! These tests verify:
//! - vector-only, payload-only and combined updates
//! - updating a missing id fails with `NotFound` and changes nothing
//! - a failed update leaves the old vector and payload in place
//! - repeated and concurrent updates leave exactly one consistent record per id
//! - an updated vector survives closing and reopening a file database
//!
//! The collections use L2 distance so that a search at a stored vector finds
//! it at distance 0.

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::thread;
use vector_xlite::{
    customizer::SqliteConnectionCustomizer, error::VecXError, types::*, VectorXLite,
};

const COLLECTION: &str = "person";
const PAYLOAD_QUERY: &str = "select rowid, name from person";

fn memory_vlite() -> VectorXLite {
    let pool = Pool::builder()
        .max_size(1)
        .connection_customizer(SqliteConnectionCustomizer::new())
        .build(SqliteConnectionManager::memory())
        .expect("create pool");
    VectorXLite::new(pool).expect("create VectorXLite")
}

fn create_person_collection(vlite: &VectorXLite, index_file_path: Option<&str>) {
    let mut builder = CollectionConfigBuilder::default()
        .collection_name(COLLECTION)
        .distance(DistanceFunction::L2)
        .vector_dimension(3)
        .payload_table_schema(
            "create table person (rowid integer primary key, name text not null)",
        );
    if let Some(path) = index_file_path {
        builder = builder.index_file_path(path);
    }
    vlite
        .create_collection(builder.build().unwrap())
        .expect("create collection");
}

/// In-memory store with persons 1 ('a', [1,0,0]) and 2 ('b', [0,1,0]).
fn setup() -> VectorXLite {
    let vlite = memory_vlite();
    create_person_collection(&vlite, None);
    insert(&vlite, 1, vec![1.0, 0.0, 0.0], "a");
    insert(&vlite, 2, vec![0.0, 1.0, 0.0], "b");
    vlite
}

fn insert(vlite: &VectorXLite, id: u64, vector: Vec<f32>, name: &str) {
    let point = InsertPoint::builder()
        .collection_name(COLLECTION)
        .id(id)
        .vector(vector)
        .payload_insert_query(payload_query(name))
        .build()
        .unwrap();
    vlite.insert(point).expect("insert");
}

fn payload_query(name: &str) -> String {
    format!("insert into person(rowid, name) values (?1, '{name}')")
}

fn update(
    vlite: &VectorXLite,
    id: u64,
    vector: Option<Vec<f32>>,
    name: Option<&str>,
) -> Result<(), VecXError> {
    let mut builder = UpdatePoint::builder().collection_name(COLLECTION).id(id);
    if let Some(vector) = vector {
        builder = builder.vector(vector);
    }
    if let Some(name) = name {
        builder = builder.payload_insert_query(payload_query(name));
    }
    vlite.update(builder.build().unwrap())
}

/// Every record, with payload, ordered by distance to `query`.
fn search_all(vlite: &VectorXLite, query: Vec<f32>) -> Vec<HashMap<String, String>> {
    let search = SearchPoint::builder()
        .collection_name(COLLECTION)
        .vector(query)
        .top_k(100)
        .payload_search_query(PAYLOAD_QUERY)
        .build()
        .unwrap();
    vlite.search(search).expect("search")
}

fn row(rows: &[HashMap<String, String>], id: u64) -> Option<&HashMap<String, String>> {
    rows.iter().find(|r| r["rowid"] == id.to_string())
}

fn distance(row: &HashMap<String, String>) -> f32 {
    row["distance"].parse().expect("distance")
}

/// Asserts that `id` is stored with exactly `vector` and `name`, and that it is
/// the only record with this id.
fn assert_record(vlite: &VectorXLite, id: u64, vector: Vec<f32>, name: &str) {
    let rows = search_all(vlite, vector.clone());
    let matching: Vec<_> = rows.iter().filter(|r| r["rowid"] == id.to_string()).collect();
    assert_eq!(matching.len(), 1, "id {id} should appear exactly once: {rows:?}");
    let record = matching[0];
    assert!(
        distance(record) < 1e-4,
        "id {id} should be stored at {vector:?}, distance was {}",
        distance(record)
    );
    assert_eq!(record["name"], name, "payload of id {id}");
}

fn assert_not_found(result: Result<(), VecXError>) {
    match result {
        Err(VecXError::NotFound(_)) => {}
        other => panic!("expected NotFound, got {other:?}"),
    }
}

// ============================================================================
// Single updates
// ============================================================================

#[test]
fn update_vector_only_keeps_payload() {
    let vlite = setup();

    update(&vlite, 1, Some(vec![0.0, 0.0, 1.0]), None).expect("update");

    assert_record(&vlite, 1, vec![0.0, 0.0, 1.0], "a");
    assert_record(&vlite, 2, vec![0.0, 1.0, 0.0], "b");

    // The old vector is gone from the index.
    let rows = search_all(&vlite, vec![1.0, 0.0, 0.0]);
    assert!(
        distance(row(&rows, 1).unwrap()) > 0.5,
        "id 1 must not be found at its old vector: {rows:?}"
    );
    assert_eq!(rows.len(), 2);
}

#[test]
fn update_payload_only_keeps_vector() {
    let vlite = setup();

    update(&vlite, 1, None, Some("a2")).expect("update");

    assert_record(&vlite, 1, vec![1.0, 0.0, 0.0], "a2");
    assert_record(&vlite, 2, vec![0.0, 1.0, 0.0], "b");
    assert_eq!(search_all(&vlite, vec![1.0, 0.0, 0.0]).len(), 2);
}

#[test]
fn update_vector_and_payload() {
    let vlite = setup();

    update(&vlite, 2, Some(vec![0.0, 0.0, 5.0]), Some("b2")).expect("update");

    assert_record(&vlite, 1, vec![1.0, 0.0, 0.0], "a");
    assert_record(&vlite, 2, vec![0.0, 0.0, 5.0], "b2");
    assert_eq!(search_all(&vlite, vec![0.0, 0.0, 5.0]).len(), 2);
}

#[test]
fn update_collection_without_payload_schema() {
    let vlite = memory_vlite();
    let config = CollectionConfigBuilder::default()
        .collection_name("vectors")
        .distance(DistanceFunction::L2)
        .vector_dimension(3)
        .build()
        .unwrap();
    vlite.create_collection(config).expect("create collection");
    let point = InsertPoint::builder()
        .collection_name("vectors")
        .id(1)
        .vector(vec![1.0, 0.0, 0.0])
        .build()
        .unwrap();
    vlite.insert(point).expect("insert");

    let point = UpdatePoint::builder()
        .collection_name("vectors")
        .id(1)
        .vector(vec![0.0, 3.0, 0.0])
        .build()
        .unwrap();
    vlite.update(point).expect("update");

    let search = SearchPoint::builder()
        .collection_name("vectors")
        .vector(vec![0.0, 3.0, 0.0])
        .top_k(10)
        .build()
        .unwrap();
    let rows = vlite.search(search).expect("search");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["rowid"], "1");
    assert!(distance(&rows[0]) < 1e-4, "{rows:?}");
}

// ============================================================================
// Missing id / collection
// ============================================================================

#[test]
fn update_missing_id_returns_not_found_and_changes_nothing() {
    let vlite = setup();

    assert_not_found(update(&vlite, 99, Some(vec![0.0, 0.0, 1.0]), Some("x")));
    assert_not_found(update(&vlite, 99, None, Some("x")));
    assert_not_found(update(&vlite, 99, Some(vec![0.0, 0.0, 1.0]), None));

    // Not an upsert: id 99 was not created.
    let rows = search_all(&vlite, vec![0.0, 0.0, 1.0]);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(row(&rows, 99).is_none());
    assert_record(&vlite, 1, vec![1.0, 0.0, 0.0], "a");
    assert_record(&vlite, 2, vec![0.0, 1.0, 0.0], "b");
}

#[test]
fn update_missing_collection_returns_not_found() {
    let vlite = memory_vlite();
    let point = UpdatePoint::builder()
        .collection_name("nope")
        .id(1)
        .vector(vec![1.0, 0.0, 0.0])
        .build()
        .unwrap();
    assert_not_found(vlite.update(point));
}

// ============================================================================
// Atomicity: a failed update keeps the old data
// ============================================================================

#[test]
fn wrong_dimension_keeps_old_vector_and_payload() {
    let vlite = setup();

    let result = update(&vlite, 1, Some(vec![1.0, 2.0]), Some("changed"));
    assert!(
        matches!(result, Err(VecXError::InvalidQueryError(_))),
        "expected InvalidQueryError, got {result:?}"
    );

    assert_record(&vlite, 1, vec![1.0, 0.0, 0.0], "a");
    assert_record(&vlite, 2, vec![0.0, 1.0, 0.0], "b");
}

#[test]
fn failing_payload_keeps_old_vector_and_payload() {
    let vlite = setup();

    // name is NOT NULL, so the payload insert fails after the old row was deleted.
    let point = UpdatePoint::builder()
        .collection_name(COLLECTION)
        .id(1)
        .vector(vec![0.0, 0.0, 9.0])
        .payload_insert_query("insert into person(rowid, name) values (?1, NULL)")
        .build()
        .unwrap();
    assert!(vlite.update(point).is_err(), "update should fail");

    assert_record(&vlite, 1, vec![1.0, 0.0, 0.0], "a");
    assert_record(&vlite, 2, vec![0.0, 1.0, 0.0], "b");
    assert_eq!(search_all(&vlite, vec![0.0, 0.0, 9.0]).len(), 2);

    // The store still works after the failed update.
    update(&vlite, 1, Some(vec![0.0, 0.0, 9.0]), Some("ok")).expect("update after failure");
    assert_record(&vlite, 1, vec![0.0, 0.0, 9.0], "ok");
}

// ============================================================================
// Repeated updates
// ============================================================================

#[test]
fn repeated_updates_of_same_id_last_one_wins() {
    let vlite = setup();

    for i in 0..50u64 {
        let v = vec![i as f32, 0.0, 1.0];
        let name = format!("v{i}");
        let result = match i % 3 {
            0 => update(&vlite, 1, Some(v), Some(&name)),
            1 => update(&vlite, 1, Some(v), None),
            _ => update(&vlite, 1, None, Some(&name)),
        };
        result.unwrap_or_else(|e| panic!("update {i} failed: {e}"));
    }

    // i = 49 updates only the vector; the last payload came from i = 48.
    assert_record(&vlite, 1, vec![49.0, 0.0, 1.0], "v48");
    assert_record(&vlite, 2, vec![0.0, 1.0, 0.0], "b");
    assert_eq!(search_all(&vlite, vec![0.0, 0.0, 0.0]).len(), 2);
}

// ============================================================================
// Concurrent updates
// ============================================================================

#[test]
fn concurrent_updates_of_different_ids() {
    const THREADS: u64 = 8;
    const ROUNDS: u64 = 20;

    let vlite = Arc::new(memory_vlite());
    create_person_collection(&vlite, None);
    for id in 0..THREADS {
        insert(&vlite, id, vec![id as f32, 0.0, 0.0], "start");
    }

    let handles: Vec<_> = (0..THREADS)
        .map(|id| {
            let vlite = Arc::clone(&vlite);
            thread::spawn(move || {
                for round in 0..ROUNDS {
                    let v = vec![id as f32, round as f32, 0.0];
                    let name = format!("t{id}r{round}");
                    update(&vlite, id, Some(v), Some(&name))
                        .unwrap_or_else(|e| panic!("update {id}/{round} failed: {e}"));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread panicked");
    }

    assert_eq!(search_all(&vlite, vec![0.0, 0.0, 0.0]).len(), THREADS as usize);
    for id in 0..THREADS {
        let last = ROUNDS - 1;
        assert_record(
            &vlite,
            id,
            vec![id as f32, last as f32, 0.0],
            &format!("t{id}r{last}"),
        );
    }
}

#[test]
fn concurrent_updates_of_same_id_stay_consistent() {
    const THREADS: u64 = 8;
    const ROUNDS: u64 = 20;

    let vlite = Arc::new(setup());

    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let vlite = Arc::clone(&vlite);
            thread::spawn(move || {
                for round in 0..ROUNDS {
                    // Thread and round are encoded in both the vector and the
                    // name, so the final record shows whether they match.
                    let v = vec![t as f32, round as f32, 7.0];
                    let name = format!("t{t}r{round}");
                    update(&vlite, 1, Some(v), Some(&name))
                        .unwrap_or_else(|e| panic!("update {t}/{round} failed: {e}"));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread panicked");
    }

    let rows = search_all(&vlite, vec![0.0, 0.0, 7.0]);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let name = row(&rows, 1).expect("id 1")["name"].clone();

    // The vector of id 1 must be the one written together with its name.
    let (t, round) = name
        .strip_prefix('t')
        .and_then(|s| s.split_once('r'))
        .map(|(t, r)| (t.parse::<f32>().unwrap(), r.parse::<f32>().unwrap()))
        .unwrap_or_else(|| panic!("unexpected name {name}"));
    assert_record(&vlite, 1, vec![t, round, 7.0], &name);
    assert_record(&vlite, 2, vec![0.0, 1.0, 0.0], "b");
}

// ============================================================================
// Persistence
// ============================================================================

#[test]
fn updated_vector_and_payload_persist_after_reopen() {
    let prefix = format!("/tmp/vxlite_update_persist_{}", std::process::id());
    let db_path = format!("{prefix}.db");
    let idx_path = format!("{prefix}.idx");
    let cleanup = || {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(format!("{db_path}{suffix}"));
        }
        let _ = fs::remove_file(&idx_path);
    };
    cleanup();

    let open = || {
        let pool = Pool::builder()
            .max_size(1)
            .connection_customizer(SqliteConnectionCustomizer::new())
            .build(SqliteConnectionManager::file(&db_path))
            .expect("create pool");
        VectorXLite::new(pool).expect("create VectorXLite")
    };

    {
        let vlite = open();
        create_person_collection(&vlite, Some(&idx_path));
        insert(&vlite, 1, vec![1.0, 0.0, 0.0], "a");
        insert(&vlite, 2, vec![0.0, 1.0, 0.0], "b");
        update(&vlite, 1, Some(vec![0.0, 0.0, 4.0]), Some("a2")).expect("update");
    }
    // Dropping the store closes its connection, which writes the index file.

    {
        let vlite = open();
        assert_record(&vlite, 1, vec![0.0, 0.0, 4.0], "a2");
        assert_record(&vlite, 2, vec![0.0, 1.0, 0.0], "b");
        assert_eq!(search_all(&vlite, vec![0.0, 0.0, 4.0]).len(), 2);
    }

    cleanup();
}
