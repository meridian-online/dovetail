# Lake enrichment (`dovetail enrich`)

You have a local DuckDB table with postal codes, company IDs, or country codes, and you want to know which reference tables in a DuckLake catalogue can enrich it without scanning the entire lake. `dovetail enrich` reads each lake's `meta.descriptors` and `meta.fields` metadata tables, prunes candidate keys locally by FineType label and field constraints, confirms matches with a bounded sampled semi-join, and prints suggested `LEFT JOIN` SQL (ready to run once the lake is attached under the same alias) plus the columns each reference table adds. Discovery is read-only.

## Use it

Create a three-row `shipments.duckdb` database with US ZIP codes and enrich `shipments.dest_zip` against Meridian's public open lake:

```sh
duckdb shipments.duckdb -c "CREATE TABLE shipments AS SELECT * FROM (VALUES (1, '10001'), (2, '94107'), (3, '60601')) t(id, dest_zip);"
dovetail enrich shipments.duckdb \
  --lake https://openlake.meridian.online/catalog/open.ducklake \
  --table shipments --column dest_zip
```

`dovetail enrich` filters indexed lake keys from metadata, confirms the surviving candidates via sampled semi-joins, and prints the matching reference tables with suggested `LEFT JOIN` queries (excerpt):

```text
CONFIRM  shipments.dest_zip -> open.census.acs_zcta.zcta - American Community Survey by ZCTA, 2020 to 2024: population, income, housing and education
       3/3 sampled distinct values (100.0%) found in sole key; matched by constraints of geography.address.postal_code
       adds: population, population_moe, median_age, median_age_moe, households, ...
       sql:  SELECT s.*, r.* EXCLUDE ("zcta") FROM "shipments" s LEFT JOIN "open"."census"."acs_zcta" r ON s."dest_zip" = r."zcta"
CONFIRM  shipments.dest_zip -> open.census.zcta_2020.zcta - ZIP Code Tabulation Areas (ZCTAs), 2020: areas and internal points
       3/3 sampled distinct values (100.0%) found in sole key; matched by constraints of geography.address.postal_code
       adds: geoid, land_area_sq_m, water_area_sq_m, land_area_sq_mi, water_area_sq_mi, latitude, longitude, release
       sql:  SELECT s.*, r.* EXCLUDE ("zcta") FROM "shipments" s LEFT JOIN "open"."census"."zcta_2020" r ON s."dest_zip" = r."zcta"
```

Because `dovetail enrich` attaches the lake only inside its own discovery session, attach the lake under the same alias in your DuckDB session (`duckdb shipments.duckdb`) before running a printed `sql:` query:

```sql
INSTALL ducklake;
LOAD ducklake;
INSTALL httpfs;
LOAD httpfs;
ATTACH 'ducklake:https://openlake.meridian.online/catalog/open.ducklake' AS open (READ_ONLY);

SELECT s.*, r.* EXCLUDE ("zcta")
FROM "shipments" s
LEFT JOIN "open"."census"."acs_zcta" r
  ON s."dest_zip" = r."zcta";
```

Remove the scratch database when you finish:

```sh
rm -f shipments.duckdb
```

Inside DuckDB, `LOAD 'dovetail.duckdb_extension'` exposes the same logic as `dovetail_enrich('<db_path>', '<lake>')`; see [duckdb-extension.md](duckdb-extension.md).

## Command reference

Command template (replace placeholders in `<angle_brackets>`):

```text
dovetail enrich <duckdb_path> --lake <[alias=]path_or_url> [--lake ...]
                [--table <table_name>] [--column <column_name>]
                [--sample <n>] [--min-overlap <0..1>] [--json]
```

| Flag | Purpose |
|---|---|
| `--lake <[alias=]path_or_url>` | DuckLake file, `http(s)://` URL, local `.duckdb` catalogue, or `ducklake:<src>` (repeatable). Prefix with `alias=` (for example `open=https://.../open.ducklake`) to set the SQL catalogue name used in suggested joins. |
| `--table <table_name>` | Profile and enrich only this table. |
| `--column <column_name>` | Profile and enrich only this column. |
| `--sample <n>` | Maximum distinct non-null values sampled per column for semi-join confirmation (default `200`). |
| `--min-overlap <0..1>` | Minimum fraction of sampled distinct values that must match a lake key (default `0.50`). |
| `--json` | Emit the full enrichment run as JSON to stdout. |

## Expected lake metadata

Every DuckLake catalogue that Arcform publishes holds two tables in its reserved `meta` schema, versioned in the same snapshot as the data:

- `meta.descriptors(table_name VARCHAR, descriptor JSON)` - one row per published table, storing its Frictionless `datapackage.json` (`title`, `description`, `homepage`, `primaryKey`).
- `meta.fields(table_name VARCHAR, column_name VARCHAR, ordinal INTEGER, type VARCHAR, finetype_label VARCHAR, description VARCHAR, constraints JSON, is_key BOOLEAN)` - one row per column.

## How enrichment works

Enrichment runs in three stages:

1. **Type source columns.** Each selected column is measured and typed via FineType's DuckDB extension when configured (`DOVETAIL_FINETYPE_EXTENSION` + `FINETYPE_MODEL_DIR`), or via Dovetail's deterministic model-free floor otherwise. When `--table` or `--column` is set, only that slice is profiled.
2. **Filter candidate keys from `meta.fields` alone (zero lake data reads).** Across all attached lakes, Dovetail collects key columns (`is_key = true`, falling back to `primaryKey` in `meta.descriptors` when no column is marked). For each non-empty source column, it draws a deterministic hash-ordered sample of up to `--sample` (default `200`) distinct non-null values and filters lake keys by type compatibility, FineType label agreement, and field constraints (`pattern`, `enum`, `minLength`, `maxLength`):
   - **Exact label match (`label` or `label_and_constraint`):** both columns carry the same `finetype_label`. If the lake key also declares value constraints, the sample is checked locally first so tables sharing a generic label (such as `representation.identifier.numeric_code` on SOC versus FIPS) are pruned without scanning lake data.
   - **Constraint match (`constraint`):** either side is unlabelled or carries one of the three generic representation prefixes (`representation.identifier.`, `representation.numeric.`, or `representation.text.`), the two sides do not hold conflicting domain labels, and the lake key declares a `pattern` or `enum` constraint fitting at least `--min-overlap` of the sample. If a `pattern` uses syntax rejected by DuckDB's RE2 engine, the label-match path falls back to the label signal alone and the constraint-only path skips the key with a run warning.
   - **Conflicting domain labels** (such as `identity.person.email` against `geography.location.country_code`) are never probed.
3. **Confirm by sampled semi-join.** For each surviving candidate, Dovetail loads the local sample into a temporary probe table cast to the lake key's DuckDB type and runs a `SEMI JOIN` against the lake table's uncast key column, preserving Parquet row-group pruning over remote storage.

## Verdicts and ranking

- **Confirmed (`CONFIRM`):** overlap `>= 0.80`, at least two distinct sampled values matched, and the target column is the table's sole primary key (`sole_key = true`, so joining cannot fan out rows).
- **Suggested (`SUGGEST`):** overlap clears `--min-overlap` (default `0.50`), but overlap is below `0.80`, the target column belongs to a composite key (such as a crosswalk table where joining may duplicate rows), or only one distinct value matched.

Suggestions are sorted deterministically by `source_table`, `source_column`, `status` (`confirmed` before `suggested`), `sole_key`, `overlap` descending, `match_basis`, `lake_alias`, `target_table`, and `target_column`. Default text output prints the table title, evidence counts, enrichment columns (`meta.fields` columns other than the join key), and a suggested `LEFT JOIN` query that runs once the lake is attached under the printed alias; `--json` also includes the table description and homepage.

## Design decisions

- **Fail closed on missing metadata or targets.** A catalogue without `meta.descriptors` or `meta.fields`, a missing database file, or an unknown `--table`/`--column` returns an error rather than reporting zero matches.
- **No `relate` key-exclusion list.** `dovetail relate` excludes address and place labels (including `geography.address.postal_code`) from internal table primary keys, whereas reference lakes exist specifically to enrich those columns. Each lake's `meta.fields.is_key` decides which columns are joinable keys.
- **Never cast the lake column.** Cross-type matches (such as an integer postal-code column against a string lake key, or a string CIK column against an integer lake key) cast only the small local probe table and the source side of the generated `LEFT JOIN`, keeping remote Parquet pruning intact.
- **Load DuckDB extensions lazily.** For `.ducklake` paths, `ducklake:` specs, and `http(s)://` URLs, Dovetail runs `LOAD ducklake` (and `LOAD httpfs` for HTTP URLs) before falling back to `INSTALL`, so offline environments with pre-installed extensions do not hit the network. Local `.duckdb` catalogues attach directly without loading `ducklake`.
- **Keep DuckDB extension autoloading on in enrich sessions.** `enrich` and `dovetail_enrich` open their session with `Session::attach_for_lakes`, leaving `autoinstall_known_extensions` and `autoload_known_extensions` at DuckDB's defaults because a lake backed by SQLite, Postgres, `https`, or S3 may require on-demand extensions. Discovery sessions in `relate` and `model` turn both off.

## See also

- [Dovetail README](../README.md) for installation, quick start, and command summary
- [The DuckDB extension](duckdb-extension.md) for querying `dovetail_enrich(db_path, lake)` from SQL
- [Table roles](table-roles.md) for local database role scoring and foreign-key discovery
- [meridian.online/docs/dovetail](https://meridian.online/docs/dovetail) for the product overview and walkthrough
