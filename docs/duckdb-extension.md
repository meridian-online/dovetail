# The DuckDB extension

dovetail ships as a DuckDB extension, so an explorer working in DuckDB, Python or a notebook can ask what `dovetail relate` and `dovetail enrich` decide without leaving SQL. `LOAD dovetail`, then seven table functions return the column evidence, the candidate joins, the scored roles, folds and combinations, what was decided for each nested column, and reference-table enrichments across an attached lake:

```sql
LOAD 'dovetail.duckdb_extension';   -- the session must allow unsigned extensions
SELECT table_name, role, score, evidence FROM dovetail_roles('shop.duckdb');
SELECT * FROM dovetail_relate('shop.duckdb') WHERE status = 'accepted';
SELECT column_path, action, proposed_table, sql FROM dovetail_unpick('shop.duckdb');
SELECT source_column, target_table, overlap, status FROM dovetail_enrich('shop.duckdb', 'open.ducklake');
```

| Function | One row per | Columns |
|---|---|---|
| `dovetail_columns(path)` | column of the tables the run read: the file's, and those unpicking made | `table_name`, `column_name`, `duckdb_type`, `row_count`, `non_null`, `distinct_values`, `finetype`, `audit_name`, `typing`, `derived` |
| `dovetail_relate(path)` | candidate join between the tables the run read, every status | `child_table`, `child_column`, `parent_table`, `parent_column`, `status`, `confidence`, `name_similarity`, `semantic_similarity`, `value_overlap`, `parent_key_likeness`, `child_finetype`, `parent_finetype`, `semantic_mismatch`, `orphan_rows`, `child_rows`, `parent_unique`, `reason`, `derived` |
| `dovetail_roles(path)` | dataset, after combining | `table_name`, `role`, `score` (the chosen role's; NULL for `unclear`), one score column per role, `primary_key`, `time_field`, `audit_time_fields`, `evidence`, `typing` |
| `dovetail_folds(path)` | lookup proposed folded into the one table that uses it | `reference`, `host`, `child_column`, `parent_column`, `struct_column` |
| `dovetail_combinations(path)` | set of tables proposed combined | `name`, `kind`, `parts`, `token_column`, `key`, `source_sql`, `evidence` |
| `dovetail_unpick(path)` | nested column decision, every round, sorted by table and path; none for a file with no nested column | `table_name`, `column_path`, `duckdb_type`, `action` (`extract_table`, `simplify_or_repack` or `keep_nested`, or `failed` on the one status row of a run whose unpicking failed), `proposed_table` (NULL unless extracted), `kind` (the extraction or neatening kind, or how the column is kept), `score` (the chosen action's), `extract_score`, `simplify_score`, `keep_score`, `evidence`, `sql` (the proposed table's query over the file's own tables, or the expression neatening the column; NULL when kept), `typing` (how nested leaves were typed, or `untyped` when typing them failed) |
| `dovetail_enrich(path, lake)` | confirmed or suggested reference-table enrichment from a lake catalogue | `source_table`, `source_column`, `source_finetype`, `source_distinct`, `lake_alias`, `target_table`, `target_column`, `target_finetype`, `table_title`, `sole_key`, `enrichment_columns`, `match_basis`, `constraint_fit`, `sample_distinct`, `matched_distinct`, `overlap`, `status`, `join_sql`, `reason`, `typing` |

The extension runs the code the CLI runs and does not fork it. Each call attaches the file read-only to a private in-memory DuckDB, unpicks its nested columns ([nested-unpicking.md](nested-unpicking.md)), measures and types its columns, finds the joins and combinations and scores the roles, exactly as `dovetail relate` does ([table-roles.md](table-roles.md)). On a file with a `STRUCT`, `LIST`, `MAP`, `JSON` or `VARIANT` column the rows of `dovetail_columns` and `dovetail_relate` cover the tables unpicking proposed and the file's tables as it rewrote them. `derived` is true on every row of a table that is not as the file holds it (a table unpicking proposed, an envelope's rows, or one of the file's tables it rewrote), and on every join with such a table at either end, so filter on `NOT derived` to keep only what the file holds as it is; it is the same test that marks a resource `x-dovetailDerived` in `dovetail relate`'s descriptor. On a file with no nested column it is false on every row, and the rows are otherwise those of a run that never unpicks. In `dovetail_unpick`, a decision whose rewrite failed is kept nested with `failed` in its evidence; the rows are the run's evidence, so a failure to record that evidence in the session does not touch them. If unpicking errors outright, the run falls back to the tables as they landed: every other function returns the rows of a run that never unpicks (`dovetail relate` says why on one warning line), and `dovetail_unpick` returns one status row, `action` `failed` with the run's warnings in `evidence` and every other column NULL. It returns the same row when unpicking stopped before deciding anything, so a failed run is never mistaken for a file with no nested column, which returns no rows. A join unpicking measured says so in its `reason`: a pointer to the table a row was unpicked from is `unpicked from <table>`, and a column unpicked from a list of another table's key values ends `unpicked from a list of <table>.<column> values`. Typing is FineType's extension when `DOVETAIL_FINETYPE_EXTENSION` and `FINETYPE_MODEL_DIR` name the pinned release (`scripts/fetch-finetype.sh` fetches both), else the model-free floor, and every row's `typing` says which. Writing artefacts (the descriptor, SQL, the Ossie model) stays in the CLI.

What each function returns is decided in `crates/dovetail-core/src/sql_tables.rs`, which the core's tests check over the retail role fixture and the nested orders fixture; `crates/dovetail-duckdb` only registers the functions and copies those rows into DuckDB's vectors.

## Building it

```bash
scripts/build-extension.sh            # prints the path of dovetail.duckdb_extension
DOVETAIL_EXTENSION=<that path> cargo test -p dovetail-core --test duckdb_extension
```

The script builds `crates/dovetail-duckdb` in release and appends the footer DuckDB reads from an extension file: platform, extension version, the C API version (`v1.2.0`, the stable API, as FineType's extension asks for) and an empty signature. Keep the file name `dovetail.duckdb_extension`, since DuckDB derives the entry point (`dovetail_init_c_api`) from it. The test loads the file into the DuckDB the workspace pins and checks that every function returns exactly the rows `sql_tables` computes, over a flat file and a nested one; CI builds the extension on Linux and runs it.

`crates/dovetail-duckdb` is a Cargo workspace of its own, listed under the root workspace's `exclude`. It builds `duckdb` with `loadable-extension`, which calls the DuckDB that loads it, and that cannot share a build with the `bundled` DuckDB the CLI and tests compile in. So dovetail-core names no way to reach DuckDB: the `dovetail` crate and dovetail-core's own tests bring `bundled`, and the extension brings `loadable-extension`. Its `Cargo.lock` must resolve finetype to the same commit as the root's; the script builds `--locked`, so a stale lock fails.

On macOS the system linker can leave the library's symbol string table at an offset that is a multiple of 4 but not 8, and the loader then refuses the file ("mis-aligned LINKEDIT string pool"). The script pads the table and signs the copy ad hoc again; on Linux it does nothing.

## Decisions

- **A file path, not an attached database's name.** The first shape had the functions run over a session's attached databases. A table function gets no connection to the database that called it, and the database handle DuckDB gives an extension is valid only while it loads: connecting through it from a function fails. So each function takes the path of a DuckDB file, as the CLI does. A file this process already has open is refused: DuckDB locks a database file with POSIX record locks, which belong to the process, and the run's own open and close of the file would release the session's lock and let another process write to it. Detach it first, or pass a copy. A database held only in memory has no file to read.
- **Each call is one full run.** The run happens when the query is bound and its rows are held until the query ends. Calling two functions on one file runs twice; nothing is cached between calls, so nothing can be stale.
- **Brightfield's boundary is unchanged.** Brightfield runs dovetail as a child process over files, for crash isolation and with the Ossie model as the contract. The extension is for explorers in DuckDB, Python and notebooks.
- **Distribution is still open.** The build is local and unsigned, so it loads only where unsigned extensions are allowed. Whether dovetail goes to DuckDB's community extension repository or ships as Meridian's own signed builds is not decided here. The community repository builds one version per DuckDB release and never rebuilds an older one, which matters for a pinned FineType version.
- **Tested on DuckDB 2.0.** The extension asks for the stable C API at `v1.2.0`, but it is built and tested only against DuckDB 2.0 (the pinned 2.0.1). How far one build carries across DuckDB versions is unmeasured.
