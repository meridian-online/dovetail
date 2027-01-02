# The DuckDB extension

Dovetail builds as a loadable DuckDB extension so you can inspect table roles, candidate joins, nested-column decisions, and lake enrichments directly from DuckDB, Python, or a notebook without leaving SQL. Loading `dovetail.duckdb_extension` registers seven table functions backed by the same discovery code as `dovetail relate` and `dovetail enrich`.

## Build and run

From the repository root, build the extension and load the nested orders fixture into a local DuckDB database:

```sh
scripts/build-extension.sh
duckdb nested-orders.duckdb < tests/role-fixtures/nested-orders/build.sql
```

`scripts/build-extension.sh` writes `crates/dovetail-duckdb/target/dovetail.duckdb_extension` and prints its path. Start a DuckDB session with unsigned extensions enabled (`duckdb -unsigned`) and query the database:

```sql
LOAD 'crates/dovetail-duckdb/target/dovetail.duckdb_extension';

SELECT table_name, role, score
FROM dovetail_roles('nested-orders.duckdb');

SELECT child_table, child_column, parent_table, parent_column, status, derived
FROM dovetail_relate('nested-orders.duckdb')
WHERE status = 'accepted';

SELECT column_path, action, proposed_table, kind
FROM dovetail_unpick('nested-orders.duckdb');
```

To test `dovetail_enrich` against Meridian's public open lake, create a small database with US ZIP codes and query it from `duckdb -unsigned`:

```sh
duckdb shipments.duckdb -c "CREATE TABLE shipments AS SELECT * FROM (VALUES (1, '10001'), (2, '94107'), (3, '60601')) t(id, dest_zip);"
```

```sql
LOAD 'crates/dovetail-duckdb/target/dovetail.duckdb_extension';

SELECT source_column, target_table, overlap, status
FROM dovetail_enrich(
  'shipments.duckdb',
  'https://openlake.meridian.online/catalog/open.ducklake'
)
WHERE source_column = 'dest_zip';
```

Remove the scratch databases when you finish:

```sh
rm -f nested-orders.duckdb shipments.duckdb
```

## Table functions

| Function | One row per | Columns |
|---|---|---|
| `dovetail_columns(path)` | Column of every table read (file tables and unpicked tables) | `table_name`, `column_name`, `duckdb_type`, `row_count`, `non_null`, `distinct_values`, `finetype`, `audit_name`, `typing`, `derived` |
| `dovetail_relate(path)` | Candidate join between read tables, every status | `child_table`, `child_column`, `parent_table`, `parent_column`, `status`, `confidence`, `name_similarity`, `semantic_similarity`, `value_overlap`, `parent_key_likeness`, `child_finetype`, `parent_finetype`, `semantic_mismatch`, `orphan_rows`, `child_rows`, `parent_unique`, `reason`, `derived` |
| `dovetail_roles(path)` | Dataset after combining | `table_name`, `role`, `score` (winning role score; `NULL` for `unclear`), `entity`, `event`, `reference`, `bridge`, `snapshot`, `primary_key`, `time_field`, `audit_time_fields`, `evidence`, `typing` |
| `dovetail_folds(path)` | Reference table proposed folded into its single host | `reference`, `host`, `child_column`, `parent_column`, `struct_column` |
| `dovetail_combinations(path)` | Set of split tables proposed combined | `name`, `kind`, `parts`, `token_column`, `key`, `source_sql`, `evidence` |
| `dovetail_unpick(path)` | Nested-column decision across all rounds (sorted by table and path), followed by one status row per warning; empty for flat databases | `table_name`, `column_path`, `duckdb_type`, `action` (`extract_table`, `simplify_or_repack`, `keep_nested`, or `failed` on warning rows), `proposed_table` (`NULL` unless extracted), `kind` (extraction or neatening kind, or how the column is kept; `NULL` on `keep_nested` when the path was dropped by an enclosing `#text` struct unwrapping, as its first `evidence` entry says), `score`, `extract_score`, `simplify_score`, `keep_score`, `evidence`, `sql` (query or neatening expression; `NULL` when kept), `typing` (`profiled`, `floor`, or `untyped` on leaf-typing failure) |
| `dovetail_enrich(path, lake)` | Confirmed or suggested reference-table enrichment from a DuckLake catalogue | `source_table`, `source_column`, `source_finetype`, `source_distinct`, `lake_alias`, `target_table`, `target_column`, `target_finetype`, `table_title`, `sole_key`, `enrichment_columns`, `match_basis`, `constraint_fit`, `sample_distinct`, `matched_distinct`, `overlap`, `status`, `join_sql`, `reason`, `typing` |

### Shared engine and derived rows

The extension runs the same Rust core as the CLI without forking it. Each of the six discovery functions (`dovetail_columns`, `dovetail_relate`, `dovetail_roles`, `dovetail_folds`, `dovetail_combinations`, and `dovetail_unpick`) attaches the database file read-only to a private in-memory DuckDB, unpicks nested columns ([nested-unpicking.md](nested-unpicking.md)), measures and types columns, discovers joins and combinations, and scores roles ([table-roles.md](table-roles.md)). `dovetail_enrich` runs the `dovetail enrich` path instead: it types the source columns as they stand, attaches the lake catalogue, and probes lake keys without unpicking, join discovery, or role scoring ([lake-enrichment.md](lake-enrichment.md)). Writing artefacts (descriptors, SQL files, and Ossie models) stays in the CLI.

On a database with a `STRUCT`, `LIST`, `MAP`, `JSON`, or `VARIANT` column, `dovetail_columns` and `dovetail_relate` cover both proposed tables and rewritten base tables:

- `derived` is `true` on every row of a table not held verbatim in the file (a proposed table, an unwrapped envelope, or a rewritten base table) and on every join touching one. Filter on `WHERE NOT derived` to keep only original file tables and joins. This matches `x-dovetailDerived` in `dovetail relate --out`.
- On a flat database with no nested columns, `derived` is `false` on every row.

### Unpicking warnings and failures

- A column whose rewrite fails stays nested with `failed` in its `evidence`.
- Whenever a run emits warnings (a later round rolled back, leaf typing failed, or evidence recording failed), `dovetail_unpick` appends one status row per warning after its decision rows: `action = 'failed'`, the warning as the single entry in `evidence`, and every other column `NULL`.
- If unpicking errors outright, discovery falls back to the tables as they landed: all other functions return flat-run rows, and `dovetail_unpick` returns only the status row so a failed run is never mistaken for a flat database (which returns zero rows).

### Unpicked join reasons

Joins discovered via unpicking record their provenance in `reason`:

- A parent pointer reports `unpicked from <table>` while that parent's key is unique, or grades normally with `unpicked from <table>, but its key <column> is not unique`.
- A column unpicked from a list of another table's keys ends with `unpicked from a list of <table>.<column> values`.

### FineType typing

Columns are typed by FineType's DuckDB extension when `DOVETAIL_FINETYPE_EXTENSION` and `FINETYPE_MODEL_DIR` point to the pinned release (`scripts/fetch-finetype.sh` fetches both), and by Dovetail's deterministic model-free floor otherwise. The `typing` column on `dovetail_columns`, `dovetail_roles`, `dovetail_unpick` (`NULL` on warning rows), and `dovetail_enrich` records which ran; to see which typing ran for `dovetail_relate`, `dovetail_folds`, or `dovetail_combinations`, query `dovetail_columns` or `dovetail_roles` on the same file.

## How the build works

Table schemas and row construction live in `crates/dovetail-core/src/sql_tables.rs` (tested over both the retail fixture and nested orders fixture). `crates/dovetail-duckdb` only registers the seven table functions and copies rows into DuckDB vectors.

Run the extension integration test after building:

```sh
DOVETAIL_EXTENSION="$(scripts/build-extension.sh)" cargo test -p dovetail-core --test duckdb_extension
```

Key build details:

- **Separate Cargo workspace.** `crates/dovetail-duckdb` is listed under the root workspace's `exclude`. It compiles `duckdb` with `loadable-extension` (calling the host DuckDB), which cannot share a build with the `bundled` DuckDB compiled into the CLI and core tests. `dovetail-core` carries neither feature; the root `Cargo.lock` and `crates/dovetail-duckdb/Cargo.lock` must pin the same FineType commit because `scripts/build-extension.sh` builds with `--locked`.
- **Extension footer and file name.** `scripts/build-extension.sh` builds in release mode and appends DuckDB's 534-byte extension footer: platform, extension version, C API version (`v1.2.0`, the stable C API also used by FineType), and an empty signature. Keep the file name `dovetail.duckdb_extension` because DuckDB derives the entry point (`dovetail_init_c_api`) from the filename.
- **macOS linker alignment.** On macOS, the system linker can leave the symbol string table 4-byte aligned instead of 8-byte aligned, causing `dyld` to reject the binary with `"mis-aligned LINKEDIT string pool"`. `scripts/build-extension.sh` pads the string table on a copy and ad-hoc re-signs it; on Linux this step is a no-op. CI builds and tests the extension on Linux.

## Design decisions and limits

- **Takes a file path, not an attached database name.** A DuckDB table function receives no connection to its caller's database, and the handle supplied at load time is invalid after initialisation. Functions also refuse any file already open in the current process: DuckDB uses POSIX record locks, so opening and closing an already-attached file inside the same process would release the host session's lock. Detach the file first or pass a copy; pure in-memory databases have no file path to read.
- **Each call is a full run.** Discovery executes at query bind time and holds its rows until the query finishes. Calling two functions on the same file runs twice, avoiding stale caches.
- **Brightfield's boundary is unchanged.** Brightfield runs `dovetail model` as a child process over files for crash isolation, using the Ossie model as its contract ([ossie-model.md](ossie-model.md)). The extension targets interactive SQL, Python, and notebook workflows.
- **Local unsigned builds only.** Distribution via DuckDB's community extension repository versus Meridian-signed releases is still open. The community repository builds one extension version per DuckDB release and never rebuilds older ones, which conflicts with pinning FineType releases.
- **Tested on DuckDB 2.0.1.** Although the extension requests DuckDB's stable C API at `v1.2.0`, it is built and tested only against DuckDB 2.0.1; compatibility across other DuckDB versions is unmeasured.

## See also

- [Dovetail README](../README.md) for installation, quick start, and command summary
- [Nested unpicking](nested-unpicking.md) for how nested columns are measured and rewritten
- [Table roles](table-roles.md) for role scoring, folds, and combinations
- [Lake enrichment](lake-enrichment.md) for DuckLake metadata filtering and `dovetail enrich`
- [meridian.online/docs/dovetail](https://meridian.online/docs/dovetail) for the product overview and walkthrough
