# Design: several vectors per point (issue #17)

Status: proposal. No code has changed yet.

Goal: store more than one embedding for the same point (for example, one text embedding
and one image embedding), search by either one, and optionally combine them, without breaking
existing collections, clients, or snapshots.

---

## 1. How it works today

All paths below are relative to `embedded/core/src/` unless stated otherwise.

### Storage layout

A collection `<c>` has two SQLite tables:

| Table | Created by | Contents |
|---|---|---|
| `<c>` | `payload_table_schema` given by the user | payload columns; the SQLite `rowid` is the point id |
| `vt_vector_<c>` | `plan_create_collection` (`planner/sqlite_query_planner.rs`) | vectorlite virtual table: one column `vector_embedding float32[dim] <distance>` and one `hnsw(max_elements=…)` index, with an optional index file path as the last argument |

The name comes from `get_vector_table_name` (`helper/names.rs`) and `VECTOR_TABLE_PREFIX = "vt_vector"`
(`constant/constant.rs`).

### Point id = rowid in both tables

- **Insert** (`plan_insert_query`): `inject_rowid` (`helper/sql_helper.rs`) rewrites the
  payload `INSERT` so it uses `rowid = id`, then runs
  `insert into vt_vector_<c>(rowid, vector_embedding) values (?, vector_from_json(?))` with the same id.
- **Delete** (`plan_delete_query`): `DELETE … WHERE rowid = ?` on both tables.
- **Drop** (`plan_delete_collection_query`): `DROP TABLE` on both tables.
- **Search** (`plan_search_query`): `knn_search(vector_embedding, knn_param(vector_from_json(?1), k))`
  on the one virtual table, then joins with the payload on `rowid`. It has three paths:
  1. no payload filter: plain KNN;
  2. filter matching fewer than 10 000 rows: KNN with `rowid IN (<filter ids>)` pushed into vectorlite;
  3. filter matching more rows: KNN with `10 × top_k`, then join and `LIMIT top_k`.

The whole design rests on **one point = one rowid = one vector**.

### Single vector in every layer

| Layer | Where | Single-vector field |
|---|---|---|
| Rust core | `types/collection_config.rs`, `types/insert_point.rs`, `types/search_point.rs` | `dimension`, `distance`, `max_elements`, `index_file_path`; `vector: Vec<f32>` |
| gRPC | `proto/vectorxlite/v1/vectorxlite.proto` | `CollectionConfigPB.vector_dimension`, `InsertPointPB.vector = 3`, `SearchPointPB.vector = 2` |
| Server mapping | `standalone/server/src/conversions.rs` | maps those fields one-to-one |
| Go client | `standalone/clients/go/types/*.go` | `Vector []float32` |
| Raft log | `distributed/cluster/pkg/consensus/commands.go` | `InsertPayload` JSON with one vector |

### Snapshots

- Export (`snapshot/exporter.rs`) calls `sqlite_backup::get_index_files`. That function selects every
  `sqlite_master` row whose SQL contains `vectorlite` and takes the index path from the
  `CREATE VIRTUAL TABLE` statement (`extract_index_path`). The files are written as `index_0.idx`,
  `index_1.idx`, …, numbered **by position**, and the metadata does not record which table each file belongs to.
- Import (`snapshot/importer.rs`, `atomic_restore`) filters files named `index_*` out of a
  `HashMap<String, PathBuf>` and copies the i-th one to `index_file_paths[i]` (from `with_index_paths`).
  The order of `HashMap` iteration is not defined, so with **two or more** index files the files can be
  restored to the wrong places. This bug exists today (two collections with index files are enough to trigger it).
  Any design that adds index tables makes it more likely, so it must be fixed first (see step 5).
- `SNAPSHOT_VERSION = 1` (`snapshot/types.rs`).

### What vectorlite allows

- Each virtual table is declared with one vector column and one `hnsw(...)` clause. The upstream
  vectorlite docs describe only this shape. **Not verified**: whether the bundled build
  (`embedded/core/assets/vectorlite.*`) accepts more than one vector column in a table.
- The bundled library contains the error string *"only one knn_search constraint is allowed"*, so a
  single SQL statement cannot run two KNN searches on the same table. Combining results from
  several vectors therefore takes either one query per index or a `UNION`/CTE across different tables.
- **Not verified**: whether a rowid may exist in the payload table but be absent from a virtual table.
  Nothing in the current code depends on that, but sparse named vectors would. Today's
  joins (`INNER JOIN … ON vt.rowid = pt.rowid`) already handle it correctly.

---

## 2. Designs

### A. Named vectors, one virtual table and HNSW index per name (recommended)

```
<c>                          payload, rowid = point id
vt_vector_<c>                the "default" vector (existing table, unchanged)
vt_vector_<c>__text          float32[768]  cosine
vt_vector_<c>__image         float32[512]  cosine
_vx_vectors                  (collection, name, table_name, dimension, distance, max_elements, index_path)
```

- Every named vector table uses the **same rowid = point id**. Insert, delete, and the payload join keep
  their current shape; each one just repeats for each table.
- Each name has its own dimension, distance, `max_elements`, and index file.
- Points with only some vectors are allowed: a point simply has no row in the tables for the vectors it lacks.
- `_vx_vectors` is the catalogue, so the code never has to parse table names. The `__`
  separator is reserved: collection and vector names must not contain it (validate both).

Pros: fits vectorlite's one-index-per-table model; no rowid translation; filters
still push down with `rowid IN (…)`; per-name settings; migration costs nothing.
Cons: one HNSW in memory per name; inserting N vectors means N+1 statements (they share one transaction);
snapshots must handle several index files per collection.

### B. One virtual table with several vector columns

`create virtual table vt_vector_<c> using vectorlite(text float32[768] cosine, image float32[512] cosine, hnsw(...))`

Only possible if vectorlite supports it (not verified; the upstream docs only show one column). Even if it
does, every column would share one `hnsw(...)` setting and one index file, and the single-`knn_search`
limit still applies. It offers nothing over A, and the risk is higher. **Rejected unless confirmed
upstream.**

### C. Many vectors in one shared index

All of a point's vectors go into the one `vt_vector_<c>`, under synthetic rowids:

- either `vec_rowid = point_id * K + slot` (K = the most slots allowed; reduces the id range), or
- a mapping table `<c>_vectors(vec_rowid INTEGER PRIMARY KEY, point_id, name)`.

Pros: one index; "find the best match among any chunk" (multi-chunk text) falls out naturally.
Cons: **all vectors must have the same dimension and distance**, so it cannot hold the
text+image case from the issue. It breaks rowid = point id everywhere (the payload join, delete, the filter
`rowid IN (…)` pushdown has to translate ids). One point can appear in the results several times, so it
needs de-duplication and over-fetching. Deleting a point means finding all its vector rows first.

Useful later, as an option for *several vectors with the same name* (chunks) on top of A, but not as the base design.

### Summary

| | A. named, index per name | B. multi-column table | C. shared index |
|---|---|---|---|
| Different dimension/distance | yes | yes (if supported) | no |
| rowid = point id kept | yes | yes | no |
| Filter pushdown unchanged | yes | yes | no |
| Points with only some vectors | yes | depends on vectorlite | yes |
| Index files per collection | one per name | one | one |
| Depends on unverified vectorlite features | sparse rows (low risk) | yes | no |

---

## 3. How search merges results

### Searching one named vector (the default)

`SearchPoint { vector_name: Option<String>, vector, top_k, payload_search_query }`.
Look up `vector_name` in `_vx_vectors` (`None` means the default vector), then run today's three
paths against that table. The rest stays the same.

### Searching several vectors with fusion

`SearchPoint { queries: [{ vector_name, vector, weight }], fusion, top_k, … }`

1. For each query, run the matching single-vector path with `k' = oversample × top_k`
   (default oversample 3; this mirrors the existing `10 × top_k` used for non-selective filters).
   The filter decision (fewer or more than 10 000 rows) is made **once** and applied to every query.
2. Merge in Rust (not SQL, because of the single-`knn_search` limit):
   - **RRF (default)**: `score(p) = Σ_i weight_i / (60 + rank_i(p))`. Uses ranks only, so mixing
     cosine with L2 needs no normalisation.
   - **Weighted distance** (optional): `Σ weight_i · norm_i(distance_i)`, where `norm_i` is min-max
     over the candidates of each query. A point missing from one list gets the worst value seen in that list.
3. Sort, keep `top_k`, then load the payload once for the remaining rowids.
4. The result keeps `rowid` and `payload`. `distance` becomes the fused score (a higher score is better
   for RRF; the doc and API must say so). Optionally add per-vector distances.

Queries can run one after another on one pooled connection; running them in parallel is an optimisation for later.

---

## 4. API changes

### Rust core (only additions; the old builder calls keep working)

```rust
pub struct VectorSpec { name: String, dimension: u16, distance: DistanceFunction,
                        max_elements: u32, index_file_path: Option<String> }

CollectionConfig::builder()
    .collection_name("docs")
    .vector_dimension(768)          // old style: becomes the default vector
    .named_vector(VectorSpec { name: "image".into(), dimension: 512, .. })
    .build()

InsertPoint::builder().id(1)
    .vector(v)                      // default vector
    .named_vector("image", img)     // HashMap<String, Vec<f32>>
    .build()                        // fails if no vector at all, or if a name/dimension is unknown

SearchPoint::builder().vector_name("image").vector(q).top_k(10).build()
SearchPoint::builder().query("text", t, 1.0).query("image", i, 0.5).fusion(Fusion::Rrf).build()
```

Planner: `plan_create_collection` emits one `CREATE VIRTUAL TABLE` per spec plus the `_vx_vectors`
rows. `plan_insert_query`, `plan_delete_query`, and `plan_delete_collection_query` loop over the
catalogue entries of the collection. The executor already runs a `Vec<QueryPlan>` in one transaction,
so a failure in any vector rolls back the whole point. `plan_collection_exists_query` keeps checking only
the payload table and the default table.

Checks: the dimension of every vector matches its spec; vector names match `[A-Za-z0-9_]+` and do not
contain `__` (names are interpolated into SQL, as table names already are).

## 5. gRPC, Go client, Raft

Only new field numbers; nothing is renumbered or removed:

```proto
message VectorSpecPB { string name = 1; uint32 dimension = 2; string distance = 3;
                       uint32 max_elements = 4; string index_file_path = 5; }
message NamedVectorPB { string name = 1; repeated float vector = 2; }
message VectorQueryPB { string name = 1; repeated float vector = 2; float weight = 3; }

message CollectionConfigPB { ... ; repeated VectorSpecPB vectors = 6; }
message InsertPointPB      { ... ; repeated NamedVectorPB vectors = 5; }
message SearchPointPB      { ... ; string vector_name = 5; repeated VectorQueryPB queries = 6;
                                   string fusion = 7; }           // "rrf" | "weighted"
message SearchResultItemPB { ... ; repeated NamedDistancePB distances = 4; }   // optional
```

The old `vector` fields keep meaning "the default vector", so old clients behave exactly as before.
A server that does not understand a request with only `vectors` set sees an empty `vector`.
Today's builders do not reject that (`conversions.rs` passes `Some(vec![])`, so the
"Vector must be provided." check does not fire). The request would only fail later, inside vectorlite,
on the dimension mismatch. Step 4 should add an explicit "vector must not be empty" check so the
failure is clear.
`standalone/server/src/conversions.rs`, the Go `types` and `client` packages, and
`distributed/cluster/pkg/consensus/commands.go` (add `vectors map[string][]float32` to `InsertPayload`
and `CreateCollectionPayload`) are updated to match. Raft log entries already written lack the new
field, so they are replayed as default-vector entries.

## 6. Snapshots

- Export: get the index files from `_vx_vectors` (fall back to parsing `sqlite_master` for tables
  not in the catalogue). Name each file `index/<table_name>.idx`. Add `table_name` to
  `SnapshotFileInfo` / `SnapshotFileInfoPB` (new field 5).
- Import: look up the target path by `table_name` (from the restored `_vx_vectors` / `sqlite_master`
  of the restored database) instead of by position. Fails loudly if a file has no target.
- Bump `SNAPSHOT_VERSION` to 2. A v1 snapshot is still imported. If it has exactly one index file,
  restore it as before; with more, sort the names (`index_0`, `index_1`, …) before matching them to
  paths, instead of relying on `HashMap` order. This also fixes the existing ordering bug.

## 7. Migrating existing data

- No data is rewritten. An existing `vt_vector_<c>` **is** the default vector.
- `_vx_vectors` is created with `CREATE TABLE IF NOT EXISTS` when `VectorXLite::new` runs. A collection
  with no catalogue row is treated as having only the default vector, using `dimension`/`distance` read
  from its `CREATE VIRTUAL TABLE` SQL. The row is written lazily the first time a named vector is added.
- Adding a named vector to an existing collection (an `AddVector` operation, later) creates the new table;
  old points simply have no vector there until they are re-inserted or a backfill is run.
- Downgrading: an old binary still sees the payload and default table and works; it ignores the
  extra tables (it will export their index files positionally, with the v1 ordering problem).

---

## 8. Recommendation: design A, in small steps

Each step can be merged on its own and keeps the old behaviour working.

1. **Catalogue**: `_vx_vectors` table, created at start-up; a helper to resolve
   `(collection, name) -> table/spec`; the default name maps to `vt_vector_<c>`. No API change.
   Tests: new and existing databases resolve the default vector correctly.
2. **Named vectors in the core**: `VectorSpec`, `named_vector` on the collection and insert builders;
   create, insert, delete, and drop loop over the catalogue in one transaction. Tests: create with 2 names
   of different dimension; insert all or some vectors; a wrong dimension rolls back the whole point
   (payload row included); delete and drop remove every table.
3. **Search one named vector**: `SearchPoint.vector_name`, all three filter paths. Tests: each name
   returns its own neighbours; filters behave as they do today; an unknown name is an error.
4. **Wire it through**: proto fields, `conversions.rs`, Go client, Raft payloads. Tests: old clients
   unchanged; round-trip of named vectors through gRPC and the Go builder.
5. **Snapshots by name**: `table_name` in the file info, v2 format, sorted v1 fallback. Tests:
   export/import round-trip with 2 collections × 2 vectors, all with index files; import of a v1 snapshot.
   (Can be done before step 2, since it also fixes the existing ordering bug.)
6. **Fusion search**: `queries[]`, RRF and weighted fusion, optional per-vector distances. Tests: ordering on a
   small hand-built example where each list alone gives a different winner; a point missing one vector
   still ranks.
7. **Docs and examples**: README, `embedded/examples/rust`, `standalone/examples/go`.

Later and optional: several vectors under one name (chunks) via design C, inside a single named table.

## 9. Risks and open questions

- Two vectorlite behaviours are **unverified**: more than one vector column per table (affects only B), and
  rows present in the payload but missing from a virtual table (affects sparse vectors in A). Both must be
  checked against the bundled build before step 2.
- Memory: each named vector reserves its own HNSW, sized by `max_elements`. Document this, and give each
  name its own `max_elements`.
- Snapshot index restore already depends on `HashMap` order; until step 5 ships, collections with
  more than one index file can be restored wrongly.
- Names go into SQL: strict validation of vector names is needed (collection names already have the same
  exposure).
- A fused result's `distance` means something different (a score where higher is better). Clients must
  know which mode they asked for.
