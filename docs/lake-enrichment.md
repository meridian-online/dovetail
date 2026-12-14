# Lake enrichment (`dovetail enrich`)

`dovetail enrich` reads one or more DuckLake catalogues' `meta.descriptors` and `meta.fields` tables to suggest reference tables that enrich a database's columns. Discovery is read-only: dovetail reads metadata, confirms candidates with a bounded sampled semi-join, and prints the join SQL and the columns each reference table would add.

```bash
dovetail enrich protocol.duckdb \
  --lake https://openlake.meridian.online/catalog/open.ducklake \
  --table shipments --column dest_zip
```

Pass `--lake` more than once to search across several catalogues, optionally prefixing `[alias=]` (for example `--lake open=https://.../open.ducklake`) to set the SQL catalog name used in the suggested join. Pass `--json` for machine-readable output.

Inside DuckDB, `LOAD 'dovetail.duckdb_extension'` exposes the same logic as `dovetail_enrich(db_path, lake)` (see [duckdb-extension.md](duckdb-extension.md)).

## How it works

Every DuckLake catalogue arc publishes holds two tables in its reserved `meta` schema, versioned in the same snapshot as the data:

- `meta.descriptors(table_name VARCHAR, descriptor JSON)` - one row per published table, holding its Frictionless `datapackage.json` (title, description, homepage, primary key).
- `meta.fields(table_name VARCHAR, column_name VARCHAR, ordinal INTEGER, type VARCHAR, finetype_label VARCHAR, description VARCHAR, constraints JSON, is_key BOOLEAN)` - one row per column.

Enrichment runs in three stages:

1. **Type the source columns.** Each selected column of the database is measured and typed through FineType's DuckDB extension when configured (`DOVETAIL_FINETYPE_EXTENSION` + `FINETYPE_MODEL_DIR`), or through the model-free floor otherwise. When `--table` or `--column` is set, only the named slice is profiled.
2. **Filter candidate keys from `meta.fields` alone (zero lake data reads).** Across all attached lakes, dovetail collects key columns (`is_key = true`, falling back to `primaryKey` from `meta.descriptors` when no column is marked). For each non-empty source column, it draws a deterministic hash-ordered sample of up to `--sample` (default `200`) distinct non-null values and filters lake keys by type compatibility, FineType label agreement, and field constraints (`pattern`, `enum`, `minLength`, `maxLength`):
   - **Exact label match (`label` or `label_and_constraint`):** when both columns carry the same `finetype_label`. If the lake key also declares value constraints, the sample is checked locally first so tables sharing a generic label (such as `representation.identifier.numeric_code` on SOC vs FIPS) are pruned without scanning lake data.
   - **Constraint match (`constraint`):** when either side is unlabelled or carries one of the three generic representation prefixes (`representation.identifier.`, `representation.numeric.`, or `representation.text.`) and the two sides do not hold conflicting domain labels, and the lake key declares a `pattern` or `enum` constraint that fits at least `--min-overlap` of the sample. If a `pattern` uses syntax that DuckDB's RE2 engine rejects, the label-match path falls back to the label signal alone and the constraint-only path skips the key while recording a warning in the run.
   - **Conflicting domain labels** (such as `identity.person.email` against `geography.location.country_code`) are never probed.
3. **Confirm by sampled semi-join.** For each surviving candidate, dovetail loads the small local sample into a temporary probe table cast to the lake key's DuckDB type and runs a `SEMI JOIN` against the lake table's uncast key column, so Parquet row-group statistics still prune over remote storage.

## Verdicts and ranking

- **Confirmed (`CONFIRM`):** overlap `>= 0.80`, at least two distinct sampled values matched, and the target column is the table's sole primary key (`sole_key = true`, so joining cannot fan out rows).
- **Suggested (`SUGGEST`):** overlap clears `--min-overlap` (default `0.50`), but either overlap is partial (`< 0.80`), the target column is part of a composite key (for example a crosswalk table, where joining may duplicate rows), or only one distinct value matched.

Suggestions are sorted deterministically by source table, source column, status (`confirmed` before `suggested`), `sole_key`, overlap descending, match basis, lake alias, target table and target column. Each carries the table title, description, homepage, enrichment columns (`meta.fields` columns other than the join key), evidence counts, and a runnable `LEFT JOIN` query.

## Decisions

- **Fail closed on missing metadata or targets.** A catalogue without `meta.descriptors` or `meta.fields`, a missing file, or a missing `--table`/`--column` returns an error rather than reporting zero matches.
- **No `relate` key-exclusion list.** `relate` excludes address and place labels (including `geography.address.postal_code`) from being treated as internal table primary keys, whereas reference lakes exist specifically to enrich those columns. The lake's own `meta.fields.is_key` decides which columns are joinable keys.
- **Never cast the lake column.** Cross-type matches (such as an integer postal-code column against a string lake key, or a string CIK column against an integer lake key) cast only the small local probe table and the source side of the generated `LEFT JOIN`, keeping remote Parquet pruning intact.
- **Load extensions lazily.** For `.ducklake` paths, `ducklake:` specs and `http(s)://` URLs, dovetail tries `LOAD ducklake` (and `LOAD httpfs` for HTTP URLs) before falling back to `INSTALL`, so offline environments with pre-installed extensions do not hit the network. Plain local `.duckdb` catalogues attach directly without loading `ducklake`.
- **An enrich session keeps DuckDB's extension autoloading.** `enrich` (and `dovetail_enrich`) open their session with `Session::attach_for_lakes`, which leaves `autoinstall_known_extensions` and `autoload_known_extensions` at DuckDB's defaults, since a lake whose metadata is in SQLite or Postgres, or whose data files are on `https` or S3, needs an extension loaded on demand. The discovery sessions of `relate` and `model` turn both off.
