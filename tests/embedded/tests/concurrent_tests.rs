//! Concurrency tests for VectorXLite
//!
//! These tests verify thread-safety and concurrent access patterns:
//! - Parallel inserts
//! - Parallel searches
//! - Mixed read/write workloads
//! - Connection pool behavior
//!
//! NOTE: These tests use file-based SQLite storage which is more realistic
//! for production use cases and provides better durability than in-memory databases.

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use std::collections::BTreeSet;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use vector_xlite::{customizer::SqliteConnectionCustomizer, types::*, VectorXLite};

/// Global counter for generating unique database names across tests
static DB_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Highest number of extra index files a test may use (see `extra_idx_path`).
const MAX_EXTRA_INDEXES: usize = 64;

/// Files used by one test. Names include the process id so that files left
/// by an aborted earlier run can never be picked up by this run.
struct TestPaths {
    db_path: String,
    idx_path: String,
    prefix: String,
}

impl TestPaths {
    fn new(prefix: &str) -> Self {
        let id = DB_COUNTER.fetch_add(1, AtomicOrdering::SeqCst);
        let prefix = format!(
            "/tmp/vxlite_concurrent_{}_{}_{}",
            prefix,
            std::process::id(),
            id
        );
        Self {
            db_path: format!("{}.db", prefix),
            idx_path: format!("{}.idx", prefix),
            prefix,
        }
    }

    /// Extra index file for tests that need more than one collection.
    fn extra_idx_path(&self, n: usize) -> String {
        assert!(n < MAX_EXTRA_INDEXES, "raise MAX_EXTRA_INDEXES");
        format!("{}_{}.idx", self.prefix, n)
    }

    /// Removes the database, its WAL sidecar files and every index file.
    fn cleanup(&self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(format!("{}{}", self.db_path, suffix));
        }
        let _ = fs::remove_file(&self.idx_path);
        for n in 0..MAX_EXTRA_INDEXES {
            let _ = fs::remove_file(self.extra_idx_path(n));
        }
    }
}

/// A file-backed VectorXLite plus the files it uses.
///
/// Field order matters: `vlite` is dropped before `paths`. Dropping the
/// store closes its SQLite connection, which checkpoints the WAL and makes
/// vectorlite write the index files. Only then are the files removed, so
/// nothing is left behind and no open connection sees its file deleted.
struct TestDb {
    vlite: Arc<VectorXLite>,
    /// Separate pool connections, used only to inspect the payload tables.
    pool: Pool<SqliteConnectionManager>,
    paths: TestPaths,
}

impl Drop for TestDb {
    /// r2d2 opens connections on background threads, and each of those holds
    /// the pool alive while it connects. If such a thread is still busy when
    /// the test ends, the pool (and with it the store's connection) closes
    /// later on that thread, after the files were removed, and vectorlite
    /// writes the index file again. Wait until every connection is open so
    /// that dropping the fields below closes everything right here.
    fn drop(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.pool.state().connections < self.pool.max_size() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl TestDb {
    /// Number of rows in a collection's payload table.
    fn payload_rows(&self, collection: &str) -> usize {
        let conn = self.pool.get().expect("pool connection");
        let n: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {}", collection), [], |r| r.get(0))
            .expect("count payload rows");
        n as usize
    }

    /// Row ids the HNSW index returns for a search wide enough to see all of them.
    fn indexed_ids(&self, collection: &str, query: Vec<f32>, top_k: i64) -> BTreeSet<u64> {
        let search = SearchPoint::builder()
            .collection_name(collection)
            .vector(query)
            .top_k(top_k)
            .build()
            .unwrap();
        self.vlite
            .search(search)
            .expect("search")
            .iter()
            .map(|row| row["rowid"].parse::<u64>().expect("rowid"))
            .collect()
    }
}

impl Drop for TestPaths {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Creates a file-based SQLite database with connection pooling and HNSW index file.
///
/// This setup uses:
/// - File-based SQLite database for durability
/// - File-based HNSW index for vector persistence
/// - Configurable connection pool size for concurrency testing
fn setup_vlite_with_pool_size(size: u32) -> TestDb {
    let paths = TestPaths::new("test");
    paths.cleanup(); // Ensure clean state

    let manager = SqliteConnectionManager::file(&paths.db_path);
    let pool = Pool::builder()
        .max_size(size)
        .connection_customizer(SqliteConnectionCustomizer::new())
        .build(manager)
        .expect("create pool");

    let vlite = Arc::new(VectorXLite::new(pool.clone()).expect("create VectorXLite"));
    TestDb { vlite, pool, paths }
}

/// Creates a collection with file-based HNSW index
fn create_collection_with_index(vlite: &VectorXLite, name: &str, dimension: u16, idx_path: &str) {
    create_collection_with_distance(vlite, name, dimension, idx_path, DistanceFunction::Cosine);
}

fn create_collection_with_distance(
    vlite: &VectorXLite,
    name: &str,
    dimension: u16,
    idx_path: &str,
    distance: DistanceFunction,
) {
    let config = CollectionConfigBuilder::default()
        .collection_name(name)
        .vector_dimension(dimension)
        .distance(distance)
        .index_file_path(idx_path)
        .build()
        .unwrap();
    vlite.create_collection(config).expect("create collection");
}

// ============================================================================
// Parallel Insert Tests
// ============================================================================

mod parallel_inserts {
    use super::*;

    #[test]
    fn parallel_inserts_same_collection() {
        let db = setup_vlite_with_pool_size(10);

        create_collection_with_index(&db.vlite, "parallel_insert", 8, &db.paths.idx_path);

        let num_threads = 4;
        let inserts_per_thread = 25;

        let handles: Vec<_> = (0..num_threads)
            .map(|thread_id| {
                let vlite_clone = Arc::clone(&db.vlite);
                thread::spawn(move || {
                    for i in 0..inserts_per_thread {
                        let id = (thread_id * 1000 + i) as u64;
                        let vector: Vec<f32> = (0..8).map(|j| (id + j) as f32 / 100.0).collect();

                        let point = InsertPoint::builder()
                            .collection_name("parallel_insert")
                            .id(id)
                            .vector(vector)
                            .build()
                            .unwrap();

                        vlite_clone.insert(point).expect("insert");
                    }
                })
            })
            .collect();

        // Wait for all threads to complete
        for handle in handles {
            handle.join().expect("thread panicked");
        }

        // Verify all inserts succeeded
        let search = SearchPoint::builder()
            .collection_name("parallel_insert")
            .vector(vec![0.5; 8])
            .top_k((num_threads * inserts_per_thread) as i64)
            .build()
            .unwrap();

        let results = db.vlite.search(search).expect("search");
        assert_eq!(
            results.len(),
            (num_threads * inserts_per_thread) as usize,
            "Expected all parallel inserts to succeed"
        );
    }

    #[test]
    fn parallel_inserts_multiple_collections() {
        let db = setup_vlite_with_pool_size(10);

        let num_collections = 4;
        let inserts_per_collection = 20;

        // Create collections first with separate index files
        let idx_paths: Vec<String> = (0..num_collections)
            .map(|i| db.paths.extra_idx_path(i))
            .collect();

        for i in 0..num_collections {
            create_collection_with_index(&db.vlite, &format!("parallel_col_{}", i), 4, &idx_paths[i]);
        }

        let handles: Vec<_> = (0..num_collections)
            .map(|col_id| {
                let vlite_clone = Arc::clone(&db.vlite);
                thread::spawn(move || {
                    let collection_name = format!("parallel_col_{}", col_id);
                    for i in 0..inserts_per_collection {
                        let id = i as u64;
                        let vector = vec![col_id as f32, i as f32, 0.0, 0.0];

                        let point = InsertPoint::builder()
                            .collection_name(&collection_name)
                            .id(id)
                            .vector(vector)
                            .build()
                            .unwrap();

                        vlite_clone.insert(point).expect("insert");
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("thread panicked");
        }

        // Verify each collection has correct number of entries
        for i in 0..num_collections {
            let search = SearchPoint::builder()
                .collection_name(format!("parallel_col_{}", i))
                .vector(vec![i as f32, 10.0, 0.0, 0.0])
                .top_k(100)
                .build()
                .unwrap();

            let results = db.vlite.search(search).expect("search");
            assert_eq!(
                results.len(),
                inserts_per_collection,
                "Expected {} inserts in collection {}",
                inserts_per_collection,
                i
            );
        }
    }
}

// ============================================================================
// Parallel Search Tests
// ============================================================================

mod parallel_searches {
    use super::*;

    #[test]
    fn parallel_searches_same_collection() {
        let db = setup_vlite_with_pool_size(10);

        create_collection_with_index(&db.vlite, "parallel_search", 4, &db.paths.idx_path);

        // Insert some data
        for i in 0..100 {
            let point = InsertPoint::builder()
                .collection_name("parallel_search")
                .id(i)
                .vector(vec![i as f32, 0.0, 0.0, 0.0])
                .build()
                .unwrap();
            db.vlite.insert(point).expect("insert");
        }

        let num_threads = 8;
        let searches_per_thread = 10;

        let handles: Vec<_> = (0..num_threads)
            .map(|thread_id| {
                let vlite_clone = Arc::clone(&db.vlite);
                thread::spawn(move || {
                    let mut results_count = 0;
                    for i in 0..searches_per_thread {
                        let query_val = (thread_id * searches_per_thread + i) as f32;
                        let search = SearchPoint::builder()
                            .collection_name("parallel_search")
                            .vector(vec![query_val, 0.0, 0.0, 0.0])
                            .top_k(5)
                            .build()
                            .unwrap();

                        let results = vlite_clone.search(search).expect("search");
                        results_count += results.len();
                    }
                    results_count
                })
            })
            .collect();

        let total_results: usize = handles
            .into_iter()
            .map(|h| h.join().expect("thread panicked"))
            .sum();

        // Each search should return 5 results
        let expected = num_threads * searches_per_thread * 5;
        assert_eq!(total_results, expected, "Expected {} total results", expected);
    }

    #[test]
    fn high_concurrency_searches() {
        let db = setup_vlite_with_pool_size(20);

        create_collection_with_index(&db.vlite, "high_concurrent", 8, &db.paths.idx_path);

        // Insert data
        for i in 0..50 {
            let vector: Vec<f32> = (0..8).map(|j| (i + j) as f32 / 50.0).collect();
            let point = InsertPoint::builder()
                .collection_name("high_concurrent")
                .id(i)
                .vector(vector)
                .build()
                .unwrap();
            db.vlite.insert(point).expect("insert");
        }

        let num_threads = 16;

        let handles: Vec<_> = (0..num_threads)
            .map(|thread_id| {
                let vlite_clone = Arc::clone(&db.vlite);
                thread::spawn(move || {
                    let query: Vec<f32> = (0..8).map(|j| (thread_id + j) as f32 / 50.0).collect();
                    let search = SearchPoint::builder()
                        .collection_name("high_concurrent")
                        .vector(query)
                        .top_k(10)
                        .build()
                        .unwrap();

                    vlite_clone.search(search).expect("search").len()
                })
            })
            .collect();

        for handle in handles {
            let result_count = handle.join().expect("thread panicked");
            assert_eq!(result_count, 10, "Each search should return 10 results");
        }
    }
}

// ============================================================================
// Mixed Read/Write Tests
// ============================================================================

mod mixed_workload {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn concurrent_read_write() {
        let db = setup_vlite_with_pool_size(15);

        create_collection_with_index(&db.vlite, "mixed_workload", 4, &db.paths.idx_path);

        // Insert initial data
        for i in 0..20 {
            let point = InsertPoint::builder()
                .collection_name("mixed_workload")
                .id(i)
                .vector(vec![i as f32, 0.0, 0.0, 0.0])
                .build()
                .unwrap();
            db.vlite.insert(point).expect("initial insert");
        }

        let insert_counter = Arc::new(AtomicU64::new(100)); // Start new IDs at 100
        let num_writers = 2;
        let num_readers = 4;
        let operations_per_thread = 10;

        let mut handles = Vec::new();

        // Writer threads
        for _ in 0..num_writers {
            let vlite_clone = Arc::clone(&db.vlite);
            let counter = Arc::clone(&insert_counter);
            handles.push(thread::spawn(move || {
                for _ in 0..operations_per_thread {
                    let id = counter.fetch_add(1, Ordering::SeqCst);
                    let point = InsertPoint::builder()
                        .collection_name("mixed_workload")
                        .id(id)
                        .vector(vec![id as f32, 0.0, 0.0, 0.0])
                        .build()
                        .unwrap();
                    vlite_clone.insert(point).expect("concurrent insert");
                }
            }));
        }

        // Reader threads
        for thread_id in 0..num_readers {
            let vlite_clone = Arc::clone(&db.vlite);
            handles.push(thread::spawn(move || {
                for i in 0..operations_per_thread {
                    let query_val = (thread_id * 10 + i) as f32;
                    let search = SearchPoint::builder()
                        .collection_name("mixed_workload")
                        .vector(vec![query_val, 0.0, 0.0, 0.0])
                        .top_k(5)
                        .build()
                        .unwrap();
                    vlite_clone.search(search).expect("concurrent search");
                }
            }));
        }

        for handle in handles {
            handle.join().expect("thread panicked");
        }

        // Verify final state
        let final_count = insert_counter.load(Ordering::SeqCst) - 100;
        let expected_total = 20 + final_count as usize;

        let search = SearchPoint::builder()
            .collection_name("mixed_workload")
            .vector(vec![50.0, 0.0, 0.0, 0.0])
            .top_k(expected_total as i64)
            .build()
            .unwrap();

        let results = db.vlite.search(search).expect("final search");
        assert!(
            results.len() >= 20,
            "Should have at least initial 20 records"
        );
    }

    #[test]
    
    fn stress_test_interleaved_operations() {
        let db = setup_vlite_with_pool_size(10);

        create_collection_with_index(&db.vlite, "stress_test", 4, &db.paths.idx_path);

        let id_counter = Arc::new(AtomicU64::new(1));
        let num_threads = 6;
        let ops_per_thread = 15;

        let handles: Vec<_> = (0..num_threads)
            .map(|_| {
                let vlite_clone = Arc::clone(&db.vlite);
                let counter = Arc::clone(&id_counter);
                thread::spawn(move || {
                    for i in 0..ops_per_thread {
                        // Alternate between insert and search
                        if i % 2 == 0 {
                            let id = counter.fetch_add(1, Ordering::SeqCst);
                            let point = InsertPoint::builder()
                                .collection_name("stress_test")
                                .id(id)
                                .vector(vec![id as f32, i as f32, 0.0, 0.0])
                                .build()
                                .unwrap();
                            let _ = vlite_clone.insert(point);
                        } else {
                            let search = SearchPoint::builder()
                                .collection_name("stress_test")
                                .vector(vec![i as f32, i as f32, 0.0, 0.0])
                                .top_k(5)
                                .build()
                                .unwrap();
                            let _ = vlite_clone.search(search);
                        }
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("thread panicked");
        }

        // Just verify we can still use the database after stress
        let search = SearchPoint::builder()
            .collection_name("stress_test")
            .vector(vec![1.0, 1.0, 0.0, 0.0])
            .top_k(100)
            .build()
            .unwrap();

        let result = db.vlite.search(search);
        assert!(result.is_ok(), "Should be able to search after stress test");
    }
}

// ============================================================================
// Connection Pool Tests
// ============================================================================

mod connection_pool {
    use super::*;

    #[test]
    
    fn pool_exhaustion_handling() {
        // Create a pool with very limited connections
        let db = setup_vlite_with_pool_size(2);

        create_collection_with_index(&db.vlite, "pool_test", 4, &db.paths.idx_path);

        // Insert some data
        for i in 0..10 {
            let point = InsertPoint::builder()
                .collection_name("pool_test")
                .id(i)
                .vector(vec![i as f32, 0.0, 0.0, 0.0])
                .build()
                .unwrap();
            db.vlite.insert(point).expect("insert");
        }

        // Spawn more threads than pool connections
        let num_threads = 5;
        let handles: Vec<_> = (0..num_threads)
            .map(|thread_id| {
                let vlite_clone = Arc::clone(&db.vlite);
                thread::spawn(move || {
                    for _ in 0..5 {
                        let search = SearchPoint::builder()
                            .collection_name("pool_test")
                            .vector(vec![thread_id as f32, 0.0, 0.0, 0.0])
                            .top_k(5)
                            .build()
                            .unwrap();
                        vlite_clone.search(search).expect("search with limited pool");
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("thread should complete despite pool limits");
        }
    }

    #[test]
    fn large_pool_many_operations() {
        let db = setup_vlite_with_pool_size(20);

        // L2, not the default cosine: every vector below is [id, 0, 0, 0], and
        // under cosine they all point the same way (distance 0 to each other),
        // so HNSW cannot reach all of them. Under L2 they are distinct.
        create_collection_with_distance(
            &db.vlite,
            "large_pool",
            4,
            &db.paths.idx_path,
            DistanceFunction::L2,
        );

        let num_threads = 15;
        let ops_per_thread = 20;

        let handles: Vec<_> = (0..num_threads)
            .map(|thread_id| {
                let vlite_clone = Arc::clone(&db.vlite);
                thread::spawn(move || {
                    for i in 0..ops_per_thread {
                        let id = (thread_id * 1000 + i) as u64;
                        let point = InsertPoint::builder()
                            .collection_name("large_pool")
                            .id(id)
                            .vector(vec![id as f32, 0.0, 0.0, 0.0])
                            .build()
                            .unwrap();
                        vlite_clone.insert(point).expect("insert with large pool");
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("thread panicked");
        }

        let search = SearchPoint::builder()
            .collection_name("large_pool")
            .vector(vec![0.0, 0.0, 0.0, 0.0])
            .top_k((num_threads * ops_per_thread) as i64)
            .build()
            .unwrap();

        let results = db.vlite.search(search).expect("search");
        assert_eq!(results.len(), num_threads * ops_per_thread);
    }
}

// ============================================================================
// Many Collections
// ============================================================================

mod many_collections {
    use super::*;

    /// Many collections, each with its own index file, written from several
    /// threads at once. Each collection must hold exactly its own vectors.
    #[test]
    fn many_collections_written_in_parallel() {
        let db = setup_vlite_with_pool_size(4);

        let num_collections = 24;
        let num_threads = 6;
        let points_per_collection = 15u64;

        for c in 0..num_collections {
            create_collection_with_distance(
                &db.vlite,
                &format!("many_col_{}", c),
                3,
                &db.paths.extra_idx_path(c),
                DistanceFunction::L2,
            );
        }

        // Thread t owns collections t, t + num_threads, t + 2 * num_threads, ...
        let handles: Vec<_> = (0..num_threads)
            .map(|t| {
                let vlite = Arc::clone(&db.vlite);
                thread::spawn(move || {
                    for c in (t..num_collections).step_by(num_threads) {
                        for i in 0..points_per_collection {
                            // Ids differ per collection so a mix-up would show.
                            let id = c as u64 * 1000 + i;
                            let point = InsertPoint::builder()
                                .collection_name(format!("many_col_{}", c))
                                .id(id)
                                .vector(vec![c as f32, i as f32, 1.0])
                                .build()
                                .unwrap();
                            vlite.insert(point).expect("insert");
                        }
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("thread panicked");
        }

        for c in 0..num_collections {
            let name = format!("many_col_{}", c);
            assert!(db.vlite.collection_exists(&name).unwrap());

            let expected: BTreeSet<u64> = (0..points_per_collection)
                .map(|i| c as u64 * 1000 + i)
                .collect();
            let found = db.indexed_ids(&name, vec![c as f32, 0.0, 1.0], 100);
            assert_eq!(found, expected, "wrong vectors in {}", name);
            assert_eq!(db.payload_rows(&name), points_per_collection as usize);
        }
    }

    /// Creating and dropping collections from several threads while others
    /// write must leave every surviving collection intact.
    #[test]
    fn create_and_delete_collections_concurrently() {
        let db = setup_vlite_with_pool_size(4);

        let num_threads = 4;
        let rounds = 5;

        let handles: Vec<_> = (0..num_threads)
            .map(|t| {
                let vlite = Arc::clone(&db.vlite);
                let idx_paths: Vec<String> = (0..rounds)
                    .map(|r| db.paths.extra_idx_path(t * rounds + r))
                    .collect();
                thread::spawn(move || {
                    for r in 0..rounds {
                        let name = format!("churn_{}_{}", t, r);
                        let config = CollectionConfigBuilder::default()
                            .collection_name(&name)
                            .vector_dimension(2)
                            .distance(DistanceFunction::L2)
                            .index_file_path(&idx_paths[r])
                            .build()
                            .unwrap();
                        vlite.create_collection(config).expect("create");

                        for i in 0..5u64 {
                            let point = InsertPoint::builder()
                                .collection_name(&name)
                                .id(i)
                                .vector(vec![i as f32, r as f32])
                                .build()
                                .unwrap();
                            vlite.insert(point).expect("insert");
                        }

                        // Keep the last round, drop the others.
                        if r + 1 < rounds {
                            let delete = DeleteCollection::builder()
                                .collection_name(&name)
                                .build()
                                .unwrap();
                            vlite.delete_collection(delete).expect("delete collection");
                        }
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("thread panicked");
        }

        for t in 0..num_threads {
            for r in 0..rounds {
                let name = format!("churn_{}_{}", t, r);
                let exists = db.vlite.collection_exists(&name).unwrap();
                assert_eq!(exists, r + 1 == rounds, "existence of {}", name);
            }
            let name = format!("churn_{}_{}", t, rounds - 1);
            let found = db.indexed_ids(&name, vec![0.0, 0.0], 10);
            assert_eq!(found, (0..5).collect::<BTreeSet<u64>>());
        }
    }
}

// ============================================================================
// Invalid and Extreme Vectors
// ============================================================================

mod invalid_and_extreme_vectors {
    use super::*;

    const DIM: usize = 3;

    fn invalid_vectors() -> Vec<(&'static str, Vec<f32>)> {
        vec![
            ("nan", vec![f32::NAN, 0.0, 0.0]),
            ("+inf", vec![f32::INFINITY, 0.0, 0.0]),
            ("-inf", vec![0.0, f32::NEG_INFINITY, 0.0]),
            ("empty", vec![]),
            ("too short", vec![1.0; DIM - 1]),
            ("too long", vec![1.0; DIM + 1]),
        ]
    }

    /// Invalid inserts fail with an error, even when they race with valid
    /// ones, and leave neither a payload row nor an index entry behind.
    #[test]
    fn invalid_vectors_rejected_under_concurrency() {
        let db = setup_vlite_with_pool_size(4);
        create_collection_with_distance(
            &db.vlite,
            "invalid_vecs",
            DIM as u16,
            &db.paths.idx_path,
            DistanceFunction::L2,
        );

        let num_threads = 4u64;
        let valid_per_thread = 10u64;

        let handles: Vec<_> = (0..num_threads)
            .map(|t| {
                let vlite = Arc::clone(&db.vlite);
                thread::spawn(move || {
                    let invalid = invalid_vectors();
                    for i in 0..valid_per_thread {
                        let id = t * 1000 + i;
                        let point = InsertPoint::builder()
                            .collection_name("invalid_vecs")
                            .id(id)
                            .vector(vec![id as f32, 1.0, 1.0])
                            .build()
                            .unwrap();
                        vlite.insert(point).expect("valid insert");

                        let (label, bad) = &invalid[i as usize % invalid.len()];
                        let point = InsertPoint::builder()
                            .collection_name("invalid_vecs")
                            .id(id + 500)
                            .vector(bad.clone())
                            .build()
                            .unwrap();
                        assert!(
                            vlite.insert(point).is_err(),
                            "insert of {} vector should fail",
                            label
                        );

                        let search = SearchPoint::builder()
                            .collection_name("invalid_vecs")
                            .vector(bad.clone())
                            .top_k(3)
                            .build()
                            .unwrap();
                        assert!(
                            vlite.search(search).is_err(),
                            "search with {} vector should fail",
                            label
                        );
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("thread panicked");
        }

        let expected: BTreeSet<u64> = (0..num_threads)
            .flat_map(|t| (0..valid_per_thread).map(move |i| t * 1000 + i))
            .collect();
        assert_eq!(db.payload_rows("invalid_vecs"), expected.len());
        assert_eq!(
            db.indexed_ids("invalid_vecs", vec![0.0, 1.0, 1.0], 1000),
            expected
        );
    }

    /// Finite extremes (largest, smallest, subnormal) are accepted and can be
    /// found again while other threads use the same collection.
    #[test]
    fn extreme_finite_values_are_stored() {
        let db = setup_vlite_with_pool_size(4);
        create_collection_with_distance(
            &db.vlite,
            "extreme_vecs",
            DIM as u16,
            &db.paths.idx_path,
            DistanceFunction::L2,
        );

        let extremes: Vec<Vec<f32>> = vec![
            vec![f32::MAX, 0.0, 0.0],
            vec![f32::MIN, 0.0, 0.0],
            vec![f32::MAX, f32::MIN, f32::MAX],
            vec![f32::MIN_POSITIVE, 0.0, 0.0],
            vec![f32::MIN_POSITIVE / 2.0, 0.0, 0.0], // subnormal
            vec![-0.0, -0.0, -0.0],
            vec![1e-30, -1e-30, 1e30],
        ];

        let handles: Vec<_> = extremes
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, vector)| {
                let vlite = Arc::clone(&db.vlite);
                thread::spawn(move || {
                    let point = InsertPoint::builder()
                        .collection_name("extreme_vecs")
                        .id(i as u64 + 1)
                        .vector(vector.clone())
                        .build()
                        .unwrap();
                    vlite.insert(point).expect("extreme insert");

                    let search = SearchPoint::builder()
                        .collection_name("extreme_vecs")
                        .vector(vector)
                        .top_k(1)
                        .build()
                        .unwrap();
                    vlite.search(search).expect("extreme search");
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("thread panicked");
        }

        let expected: BTreeSet<u64> = (1..=extremes.len() as u64).collect();
        assert_eq!(db.payload_rows("extreme_vecs"), extremes.len());
        assert_eq!(
            db.indexed_ids("extreme_vecs", vec![0.0, 0.0, 0.0], 100),
            expected
        );
    }
}

// ============================================================================
// Heavy Mixed Load
// ============================================================================

mod heavy_mixed_load {
    use super::*;

    /// Many threads insert, search, delete and check collections at the same
    /// time. Afterwards the index and the payload table must agree exactly
    /// with what was inserted minus what was deleted.
    #[test]
    fn insert_search_delete_under_load() {
        let db = setup_vlite_with_pool_size(8);
        create_collection_with_distance(
            &db.vlite,
            "heavy_load",
            4,
            &db.paths.idx_path,
            DistanceFunction::L2,
        );

        let num_threads = 12u64;
        let ops_per_thread = 60u64;

        let handles: Vec<_> = (0..num_threads)
            .map(|t| {
                let vlite = Arc::clone(&db.vlite);
                thread::spawn(move || {
                    let mut kept = Vec::new();
                    for i in 0..ops_per_thread {
                        let id = t * 10_000 + i;
                        let point = InsertPoint::builder()
                            .collection_name("heavy_load")
                            .id(id)
                            .vector(vec![t as f32, i as f32, (id % 7) as f32, 1.0])
                            .build()
                            .unwrap();
                        vlite.insert(point).expect("insert under load");

                        let search = SearchPoint::builder()
                            .collection_name("heavy_load")
                            .vector(vec![t as f32, i as f32, 0.0, 1.0])
                            .top_k(5)
                            .build()
                            .unwrap();
                        let results = vlite.search(search).expect("search under load");
                        assert!(!results.is_empty(), "own insert must be searchable");

                        // Delete every third point right after inserting it.
                        if i % 3 == 0 {
                            let delete = DeletePoint::builder()
                                .collection_name("heavy_load")
                                .id(id)
                                .build()
                                .unwrap();
                            vlite.delete(delete).expect("delete under load");
                        } else {
                            kept.push(id);
                        }

                        if i % 10 == 0 {
                            assert!(vlite.collection_exists("heavy_load").unwrap());
                        }
                    }
                    kept
                })
            })
            .collect();

        let expected: BTreeSet<u64> = handles
            .into_iter()
            .flat_map(|h| h.join().expect("thread panicked"))
            .collect();

        assert_eq!(db.payload_rows("heavy_load"), expected.len());
        assert_eq!(
            db.indexed_ids("heavy_load", vec![0.0, 0.0, 0.0, 1.0], 10_000),
            expected
        );
    }

    /// A pool with a single connection is enough: the store holds that one
    /// connection and never asks the pool for another.
    #[test]
    fn pool_of_one_connection_serves_all_threads() {
        let db = setup_vlite_with_pool_size(1);
        create_collection_with_distance(
            &db.vlite,
            "single_conn",
            2,
            &db.paths.idx_path,
            DistanceFunction::L2,
        );

        let handles: Vec<_> = (0..4u64)
            .map(|t| {
                let vlite = Arc::clone(&db.vlite);
                thread::spawn(move || {
                    for i in 0..10u64 {
                        let id = t * 100 + i;
                        let point = InsertPoint::builder()
                            .collection_name("single_conn")
                            .id(id)
                            .vector(vec![id as f32, 1.0])
                            .build()
                            .unwrap();
                        vlite.insert(point).expect("insert");
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("thread panicked");
        }

        let expected: BTreeSet<u64> = (0..4u64)
            .flat_map(|t| (0..10u64).map(move |i| t * 100 + i))
            .collect();
        assert_eq!(db.indexed_ids("single_conn", vec![0.0, 1.0], 100), expected);
    }
}
