//! VectorXLite embedded benchmarks (issue #16).
//!
//! Measures insert, k-NN search, read-by-id and read-by-payload on seeded
//! random datasets. Criterion reports latency (time per op) and throughput
//! (ops/s); process memory (RSS) is sampled from `/proc/self/status` after each
//! dataset is built and written to `target/criterion/vxl_memory.csv`.
//!
//! Run:   cargo bench -p vector_xlite_tests --bench vector_benchmarks
//! Full:  VXL_BENCH_FULL=1 cargo bench -p vector_xlite_tests --bench vector_benchmarks
//!
//! See docs/BENCHMARKS.md.

use criterion::{BenchmarkId, Criterion, Throughput};
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use std::fs;
use std::hint::black_box;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use vector_xlite::{customizer::SqliteConnectionCustomizer, types::*, VectorXLite};

/// Seed for stored vectors and payload values.
const DATA_SEED: u64 = 42;
/// Seed for query vectors and ids picked for lookups.
const QUERY_SEED: u64 = 7;
/// Number of distinct payload categories (read_by_payload selects ~1/CATEGORIES).
const CATEGORIES: u64 = 16;
/// Extra index capacity reserved for the insert benchmark.
const INSERT_HEADROOM: u64 = 50_000;
const TOP_K: i64 = 10;

// ---------------------------------------------------------------------------
// Deterministic PRNG (splitmix64): no external dependency, stable across
// crate versions so datasets are identical between runs and machines.
// ---------------------------------------------------------------------------

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        SplitMix64(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in [-1, 1).
    fn next_f32(&mut self) -> f32 {
        let unit = (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32;
        unit * 2.0 - 1.0
    }

    /// Uniform in [lo, hi] (inclusive).
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next_u64() % (hi - lo + 1)
    }

    fn vector(&mut self, dim: usize) -> Vec<f32> {
        (0..dim).map(|_| self.next_f32()).collect()
    }
}

// ---------------------------------------------------------------------------
// Memory sampling
// ---------------------------------------------------------------------------

/// Returns (VmRSS, VmHWM) in KiB, or None where /proc is unavailable.
fn rss_kib() -> Option<(u64, u64)> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let field = |key: &str| -> Option<u64> {
        status
            .lines()
            .find(|l| l.starts_with(key))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };
    Some((field("VmRSS:")?, field("VmHWM:")?))
}

fn fmt_kib(v: Option<u64>) -> String {
    v.map(|k| k.to_string()).unwrap_or_else(|| "n/a".to_string())
}

fn memory_csv_path() -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    target.join("criterion").join("vxl_memory.csv")
}

struct MemoryRow {
    label: String,
    n: u64,
    dim: usize,
    rss_before: Option<u64>,
    rss_after: Option<u64>,
    peak: Option<u64>,
    build_secs: f64,
}

fn write_memory_report(rows: &[MemoryRow]) {
    println!();
    println!("VectorXLite memory (KiB; RSS sampled after dataset build)");
    println!(
        "{:<16} {:>12} {:>12} {:>12} {:>12} {:>10}",
        "dataset", "rss_before", "rss_after", "rss_delta", "peak_hwm", "build_s"
    );
    let mut csv = String::from("dataset,n,dim,rss_before_kib,rss_after_kib,rss_delta_kib,peak_hwm_kib,build_secs\n");
    for r in rows {
        let delta = match (r.rss_before, r.rss_after) {
            (Some(b), Some(a)) => Some(a.saturating_sub(b)),
            _ => None,
        };
        println!(
            "{:<16} {:>12} {:>12} {:>12} {:>12} {:>10.2}",
            r.label,
            fmt_kib(r.rss_before),
            fmt_kib(r.rss_after),
            fmt_kib(delta),
            fmt_kib(r.peak),
            r.build_secs
        );
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{:.3}\n",
            r.label,
            r.n,
            r.dim,
            fmt_kib(r.rss_before),
            fmt_kib(r.rss_after),
            fmt_kib(delta),
            fmt_kib(r.peak),
            r.build_secs
        ));
    }

    let path = memory_csv_path();
    let result = path
        .parent()
        .map(fs::create_dir_all)
        .unwrap_or(Ok(()))
        .and_then(|_| fs::File::create(&path))
        .and_then(|mut f| f.write_all(csv.as_bytes()));
    match result {
        Ok(()) => println!("memory report written to {}", path.display()),
        Err(e) => eprintln!("could not write {}: {}", path.display(), e),
    }
}

// ---------------------------------------------------------------------------
// Dataset fixture
// ---------------------------------------------------------------------------

struct Dataset {
    label: String,
    name: String,
    n: u64,
    dim: usize,
    vlite: VectorXLite,
    /// Next id used by the insert benchmark.
    next_id: u64,
    /// Generator for vectors/payloads of points added by the insert benchmark.
    insert_rng: SplitMix64,
}

fn open_vlite() -> VectorXLite {
    // Every in-memory SQLite connection is a separate database, so the pool
    // holds exactly one connection to keep all data in one place.
    let pool = Pool::builder()
        .max_size(1)
        .connection_customizer(SqliteConnectionCustomizer::new())
        .build(SqliteConnectionManager::memory())
        .expect("failed to create connection pool");
    VectorXLite::new(pool).expect("failed to create VectorXLite")
}

fn insert_point(name: &str, id: u64, vector: Vec<f32>, rng: &mut SplitMix64) -> InsertPoint {
    let category = rng.range(0, CATEGORIES - 1);
    let score = rng.range(0, 1000);
    InsertPoint::builder()
        .collection_name(name)
        .id(id)
        .vector(vector)
        .payload_insert_query(format!(
            "insert into {name}(rowid, category, score) values (?1, 'c{category}', {score})"
        ))
        .build()
        .expect("invalid insert point")
}

impl Dataset {
    fn build(n: u64, dim: usize) -> Dataset {
        let label = format!("n{n}_d{dim}");
        let name = format!("bench_{label}");
        let vlite = open_vlite();

        let config = CollectionConfig::builder()
            .collection_name(name.as_str())
            .vector_dimension(dim as u16)
            .distance(DistanceFunction::Cosine)
            .max_elements((n + INSERT_HEADROOM) as u32)
            .payload_table_schema(format!(
                "create table {name} (rowid integer primary key, category text, score integer)"
            ))
            .build()
            .expect("invalid collection config");
        vlite.create_collection(config).expect("create_collection failed");

        let mut rng = SplitMix64::new(DATA_SEED);
        for id in 1..=n {
            let vector = rng.vector(dim);
            let point = insert_point(&name, id, vector, &mut rng);
            vlite.insert(point).expect("prefill insert failed");
        }

        Dataset {
            label,
            name,
            n,
            dim,
            vlite,
            next_id: n + 1,
            insert_rng: SplitMix64::new(DATA_SEED ^ 0xA5A5_A5A5),
        }
    }

    /// Restore the dataset to its freshly built state (used when the insert
    /// benchmark has used up the index headroom).
    fn rebuild(&mut self) {
        *self = Dataset::build(self.n, self.dim);
    }

    fn search(&self, vector: Vec<f32>, top_k: i64, payload: Option<String>) -> SearchPoint {
        let mut builder = SearchPoint::builder()
            .collection_name(self.name.as_str())
            .vector(vector)
            .top_k(top_k);
        if let Some(q) = payload {
            builder = builder.payload_search_query(q);
        }
        builder.build().expect("invalid search point")
    }

    /// Fails loudly if read-by-id / read-by-payload do not return what the
    /// benchmarks assume, so a broken path is never timed silently.
    fn sanity_check(&self) {
        let mut rng = SplitMix64::new(QUERY_SEED);
        let id = rng.range(1, self.n);
        let query = rng.vector(self.dim);
        let rows = self
            .vlite
            .search(self.search(query, 1, Some(format!("select * from {} where rowid = {id}", self.name))))
            .expect("read_by_id failed");
        assert_eq!(rows.len(), 1, "read_by_id must return exactly one row");
        assert_eq!(rows[0].get("rowid").map(String::as_str), Some(id.to_string().as_str()));

        let query = rng.vector(self.dim);
        let rows = self
            .vlite
            .search(self.search(query, TOP_K, Some(format!("select * from {} where category = 'c7'", self.name))))
            .expect("read_by_payload failed");
        assert!(!rows.is_empty(), "read_by_payload returned no rows");
        assert!(rows.iter().all(|r| r.get("category").map(String::as_str) == Some("c7")));
    }
}

// ---------------------------------------------------------------------------
// Benchmarks
// ---------------------------------------------------------------------------

fn bench_dataset(c: &mut Criterion, ds: &mut Dataset) {
    let id = BenchmarkId::from_parameter(&ds.label);

    // Pre-generate query inputs so generation is not timed.
    let mut qrng = SplitMix64::new(QUERY_SEED);
    let queries: Vec<Vec<f32>> = (0..256).map(|_| qrng.vector(ds.dim)).collect();
    let lookup_ids: Vec<u64> = (0..256).map(|_| qrng.range(1, ds.n)).collect();

    {
        let mut g = c.benchmark_group("search_knn");
        g.throughput(Throughput::Elements(1));
        let mut i = 0usize;
        g.bench_function(id.clone(), |b| {
            b.iter(|| {
                let q = ds.search(queries[i % queries.len()].clone(), TOP_K, None);
                i += 1;
                black_box(ds.vlite.search(q).expect("search failed"))
            })
        });
        g.finish();
    }

    {
        let mut g = c.benchmark_group("read_by_id");
        g.throughput(Throughput::Elements(1));
        let mut i = 0usize;
        g.bench_function(id.clone(), |b| {
            b.iter(|| {
                let k = i % lookup_ids.len();
                i += 1;
                let q = ds.search(
                    queries[k].clone(),
                    1,
                    Some(format!("select * from {} where rowid = {}", ds.name, lookup_ids[k])),
                );
                black_box(ds.vlite.search(q).expect("read_by_id failed"))
            })
        });
        g.finish();
    }

    {
        let mut g = c.benchmark_group("read_by_payload");
        g.throughput(Throughput::Elements(1));
        let mut i = 0usize;
        g.bench_function(id.clone(), |b| {
            b.iter(|| {
                let k = i % queries.len();
                i += 1;
                let category = k as u64 % CATEGORIES;
                let q = ds.search(
                    queries[k].clone(),
                    TOP_K,
                    Some(format!("select * from {} where category = 'c{category}'", ds.name)),
                );
                black_box(ds.vlite.search(q).expect("read_by_payload failed"))
            })
        });
        g.finish();
    }

    // Insert runs last: it grows the collection, which would skew the reads.
    {
        let mut g = c.benchmark_group("insert");
        g.throughput(Throughput::Elements(1));
        g.bench_function(id, |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    if ds.next_id > ds.n + INSERT_HEADROOM {
                        ds.rebuild(); // untimed
                    }
                    let vector = ds.insert_rng.vector(ds.dim);
                    let point = insert_point(&ds.name, ds.next_id, vector, &mut ds.insert_rng);
                    ds.next_id += 1;
                    let start = Instant::now();
                    ds.vlite.insert(point).expect("insert failed");
                    total += start.elapsed();
                }
                total
            })
        });
        g.finish();
    }
}

fn matrix() -> Vec<(u64, usize)> {
    let full = std::env::var("VXL_BENCH_FULL").map(|v| v == "1").unwrap_or(false);
    let (sizes, dims): (Vec<u64>, Vec<usize>) = if full {
        (vec![1_000, 10_000, 100_000], vec![32, 128, 384])
    } else {
        (vec![1_000, 10_000], vec![32, 128])
    };
    let mut m = Vec::new();
    for &n in &sizes {
        for &d in &dims {
            m.push((n, d));
        }
    }
    m
}

fn main() {
    // Short defaults keep the default run under ~2 minutes; CLI flags
    // (e.g. --measurement-time) still override them.
    let mut c = Criterion::default()
        .sample_size(10)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2))
        .configure_from_args();

    let mut memory = Vec::new();
    for (n, dim) in matrix() {
        let rss_before = rss_kib().map(|(rss, _)| rss);
        let start = Instant::now();
        let mut ds = Dataset::build(n, dim);
        let build_secs = start.elapsed().as_secs_f64();
        let after = rss_kib();
        ds.sanity_check();

        memory.push(MemoryRow {
            label: ds.label.clone(),
            n,
            dim,
            rss_before,
            rss_after: after.map(|(rss, _)| rss),
            peak: after.map(|(_, hwm)| hwm),
            build_secs,
        });

        bench_dataset(&mut c, &mut ds);
        drop(ds);
    }

    c.final_summary();
    write_memory_report(&memory);
}
