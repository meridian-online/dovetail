# The Ossie model

`dovetail model` compiles what Dovetail discovers about a DuckDB database into one Apache Ossie semantic model (`0.2.0.dev0`): datasets with primary keys and typed fields, relationships with their join columns, and Meridian's vendor extension carrying table roles, join grades, evidence, folds, combinations, and nested-column decisions.

It runs in two passes so interactive exploration stays responsive without shifting under you. A fast `sample` pass proposes the model over a bounded sample; a `full` pass re-measures that proposal on every row, rewriting only grades, row counts, and evidence. Decisions you recorded in a base model are carried through untouched.

Implementation lives in `crates/dovetail-core/src/ossie/` (`wire.rs`, `project.rs`, `run.rs`, `verify.rs`, `carry.rs`), `crates/dovetail-core/src/packages.rs` (data packages and typing), and the `model` subcommand in `crates/dovetail`. Role scoring is documented in [table-roles.md](table-roles.md).

## Use it

From the repository root, load the 15-table retail fixture into a local DuckDB database, generate a sample proposal, and verify it on every row:

```sh
duckdb retail.duckdb < tests/role-fixtures/retail/build.sql
dovetail model --db retail.duckdb --pass sample --out retail.sample.ossie.yaml
dovetail model --db retail.duckdb --pass full --verify retail.sample.ossie.yaml --out retail.full.ossie.yaml
```

Remove the scratch files when you finish:

```sh
rm -f retail.duckdb retail.sample.ossie.yaml retail.full.ossie.yaml
```

When a host application (such as Brightfield) has already loaded tables under `raw_<name>` and profiled them into Frictionless data packages, pass `--packages <packages_dir>` so `model` reads the dataset list and FineType labels from those packages instead of profiling `--db` directly.

## Schema and wire contract

The output conforms to Apache Ossie `0.2.0.dev0`, core schema at `apache/ossie` commit `d13bb6a534a100e792a048dd7a14d4d37c723b2c`, vendored under `vendor/ossie/` with its licence for conformance testing.

- `from` is the many side; `from_columns` and `to_columns` name declared fields.
- All Meridian-specific metadata sits in `custom_extensions` entries shaped `{vendor_name: MERIDIAN, data: <JSON string>}`.
- The Ossie model is a direct projection of the discovery run, just as the Frictionless descriptor from `dovetail relate --out` is; neither is derived from the other.

Brightfield links Dovetail into its binary and invokes `dovetail model` as a child process over explicit file paths: data packages go in, an Ossie model comes out. The `dovetail` crate exposes `pub fn cli_main() -> ExitCode` for that host integration. Built with `default-features = false`, everything `dovetail model` does works without the candle classifier.

## Command reference

Command template (replace placeholders in `<angle_brackets>`):

```text
dovetail model --db <duckdb_path> --pass <sample|full> --out <output_yaml>
               [--packages <packages_dir>] [--base <model.ossie.yaml>]
               [--verify <sample_proposal_yaml>] [--name <model_name>]
               [--no-unpick]
```

| Flag | Purpose |
|---|---|
| `--db <duckdb_path>` | DuckDB database holding the tables, attached read-only. |
| `--pass <sample\|full>` | Run a bounded sample proposal (`sample`) or full-table verification (`full`). |
| `--out <output_yaml>` | Output path. Written atomically via `<output_yaml>.writing` and renamed into place so readers never see a partial file. Failed writes remove `<output_yaml>.writing`; if killed mid-write, the next run overwrites any stale `.writing` file. |
| `--packages <packages_dir>` | Directory of data packages (`<packages_dir>/*/datapackage.json`). When supplied, packages name the datasets and type their fields. |
| `--base <model.ossie.yaml>` | Existing model holding explorer decisions. Both passes carry those decisions through untouched and read nothing else from `--base`. |
| `--verify <sample_proposal_yaml>` | Sample pass proposal for `--pass full` to verify. Ignored with a warning under `--pass sample`. |
| `--name <model_name>` | Model name in the output YAML. Defaults to the `--db` file stem. |
| `--no-unpick` | Model tables as they landed, without unpicking nested columns (see [Nested columns](#nested-columns)). |

### Exit codes and warnings

- `0`: model written successfully.
- `1`: execution failed; the reason is printed to stderr prefixed `dovetail model:`.
- `2`: invalid CLI usage.

Run warnings go to stderr prefixed `dovetail model:` without changing the exit code. They cover typing fallback to the model-free floor, a package resource with no matching table, `--verify` passed to `--pass sample`, unpicking stopping short or leaving nested leaves untyped, and an explorer-defined extracted dataset that could not be measured.

## Datasets and typing

### With `--packages`

When `--packages` is provided, the packages define the dataset list. Each package resource becomes one dataset:

- `name` is the resource's `name`.
- `source` is `raw_<name>`, which must exist as a table in `--db`. A resource without a matching table is skipped with a warning. The `raw_` prefix is a single constant (`RAW_PREFIX` in `crates/dovetail-core/src/packages.rs`) reflecting Brightfield's loading convention.
- `source_file` is the resource's `path` resolved against its package directory (made relative to the directory holding `packages/` when inside it); `source_part` is the resource's `x-part`, naming a sheet or database table.
- Other tables in `--db` (such as silver or failed tables) are ignored and not measured.

Each field's FineType label comes from its `x-finetype-label`. The run records its typing source as `packages` (alongside `profiled` and `floor`), and every role's evidence names the typing source used.

### Without `--packages`

Every table in `--db` becomes a dataset named and sourced as itself. Columns are typed just as `dovetail relate` types them: FineType's DuckDB extension when the pin, model, and probe all pass, or the deterministic model-free floor otherwise.

### Lineage columns, fields, and SQL quoting

- **Lineage columns are never measured.** `__source_file`, `__source_part`, and `__source_row` are dropped before any evidence is collected in both modes and never appear as fields.
- **Fields** appear in table order with `expression.sql` set to the column name and the Meridian extension `{finetype?, decided_by: dovetail}`. `datatype` is emitted only for fields with a FineType label, mapped from the Frictionless package `type` (or from `frictionless_for` on the FineType label when `--packages` is omitted):

| Package type | Ossie `datatype` |
|---|---|
| `string` | `String` |
| `integer` | `Integer` |
| `number` | `Decimal` when the DuckDB column is `DECIMAL`, else `Float` |
| `boolean` | `Boolean` |
| `date` | `Date` |
| `time` | `Time` |
| `datetime` | `DateTime`, or `DateTimeTz` when the DuckDB column is `TIMESTAMP WITH TIME ZONE` |
| anything else | omitted |

- **Time fields:** A role's event time or snapshot date receives `dimension: {is_time: true}`; each audit time field receives `dimension: {is_time: false}`. Other fields omit `dimension`, leaving Ossie's default.
- **SQL quoting:** Any identifier that is a DuckDB keyword (in any category except unreserved) or is not a plain identifier is double-quoted in `source` and `expression.sql`.

## The Meridian extension on each element

Dovetail writes every key defined by Brightfield's `brightfield-ossie` crate with matching names, plus newer keys marked *new* below (which Brightfield ignores until it reads them). Wire field order matches the crate:

- **Model:** `version, name, description, datasets, relationships, metrics, custom_extensions`
- **Dataset:** `name, source, description, primary_key, fields, metrics, custom_extensions`
- **Field:** `name, expression, datatype, custom_extensions`
- **Relationship:** `name, from, to, from_columns, to_columns, custom_extensions`

### Dataset extension keys

Standard keys: `role`, `role_evidence` (the role call's evidence sentences), `folded_into` (host dataset for a folded reference), `excluded: false`, `decided_by: dovetail`, `source_file`, `source_part`, and `rows`. `primary_key` is core Ossie (not inside the extension) and carries the role call's key.

Additional (*new*) role and combination keys:

- `role_scores`: scores for all six roles in enum order.
- `fold_column`: struct column name into which a folded reference folds.
- `combined_into`: combined dataset name on a part dataset.
- `combination`: `{kind, parts, token_column}` on a combined dataset.

Additional (*new*) nested-column keys, written only when relevant:

- `extracted_from`: `{dataset, column_path, kind}` on a table unpicking made (source dataset, sorted consumed column paths, and extraction kind such as `list_of_records`).
- `extraction_evidence`: evidence sentences behind the extraction, deciding sentence first.
- `extraction_scores`: `{extract, simplify, keep}`.
- `kept_nested`: `[{column, kept_as, reason}]` where `kept_as` is `struct`, `list`, `map`, or `variant`.
- `simplified_columns`: `[{column, action, sql, reason, warning?}]` where `action` is the neatening kind (`unwrap_struct`, `unwrap_text`, `collapse_singleton`, `repack_struct`, or `repack_map`) and `sql` is the expression over the dataset's own columns.
- `warnings`: notes on how the dataset is built or what full-table verification found.

### Field extension keys

- `finetype`, `decided_by`, and (*new*) `nested_types`: for a nested field, each text leaf's path (`city`, `[*].sku`, or a map's `[*].key`) and its FineType label.

### Relationship extension keys

- `grade`, `evidence` (`{value_overlap, orphans, child_rows, child_type?, parent_type?, types_agree, name_similarity, parent_duplicates, unpicked?}`), `cardinality`, `verified` (`sample` or `full`), `decided_by: dovetail`, and `warning`.
- `child_type` and `parent_type` carry FineType labels (omitted when untyped). `types_agree` is true when both share the same FineType label, or when both are untyped with the same DuckDB type.
- `cardinality` is `N:1`, or `1:1` when the child column is also unique.
- `name_similarity` matches `relate`. `parent_duplicates` counts parent key values held by more than one row.
- *new* `unpicked`: `parent` for a pointer back to the table a row was unpicked from (holds by construction while the parent's key is unique; graded normally otherwise), or `target` for a column unpicked from a list of another table's key values.
- Relationship names follow `<from>_<to>`; when one table pair has multiple joins, each appends `_<from_column>`.

### Model extension keys

- Brightfield's `ModelMeta` (`generator`, `rejected`, `skipped_sources`). `generator` is `dovetail <version>`.
- *new* provenance keys: `pass`, `typing` (source, plus FineType tag and model hash when profiled), and `sample_rows` (`50000` on a sample pass, retained when a full pass verifies that sample because its roles were scored on that sample, and omitted when a full pass discovers afresh on every row).
- *new* `rejected_extractions` (`[{dataset, column_path}]`): nested columns the explorer refused to extract.

## Combinations and folds

- **Combined datasets:** A combined dataset is emitted as its own dataset. Its `source` is the combination's `UNION ALL BY NAME` query over the parts' `raw_` tables (never over sampled copies), carrying through whichever lineage columns (`__source_file`, `__source_part`, `__source_row`) each part holds so downstream readers can trace rows back to source files. Its fields are the combined columns plus the token column (excluding lineage columns), its role and key come from the combined call, and `source_file` joins the parts' files with `, ` in part order.
- **Combination parts:** Each part stays a dataset with `combined_into` set, its own fields, and the combined dataset's role with the evidence sentence `"combined into <name>"`. Relationships target the combined dataset, never a part, because joining to one part alone measures half the keys as missing.
- **Folded references:** A folded reference remains a dataset with `folded_into` and `fold_column` set, and keeps its relationship to its host.
- **Carried keys:** A child carrying a snapshot's entity key has no relationship edge; its evidence sentence appears in both datasets' `role_evidence`.

## Nested columns

A database containing a `STRUCT`, `LIST`, `MAP`, `JSON`, or `VARIANT` column is unpicked before discovery, matching `dovetail relate` ([nested-unpicking.md](nested-unpicking.md)): each nested column is extracted into its own table, neatened in place, or kept nested, and roles and joins run over the result.

- **Proposed tables** appear as datasets with roles, keys, fields, and joins. Each `source` is a query over the database's own quoted table names (even for second-round tables derived from another proposed table), so it runs directly against `--db`. `extracted_from`, `extraction_evidence`, and `extraction_scores` record provenance, and `source_file` inherits from the ultimate source table.
- **Rewritten tables** (tables that lost an extracted column or had a column neatened) keep their original name, with `source` set to their rewrite query and `fields` set to their rewritten columns. An envelope (a one-row table holding one long list of records) rewrites into its elements under its own name, with `extracted_from` naming itself.
- **Kept and neatened columns** are listed on every dataset in `kept_nested` and `simplified_columns`, each with its deciding sentence.
- **Nested fields** take `datatype: Opaque`, with text leaf labels in `nested_types`. Leaves are typed by FineType's extension when loaded, and by the floor otherwise (including all `--packages` runs).
- **Keyless parents** give their children a `parent_row` pointer. When the parent is a base table of `--db`, `parent_row` uses its `rowid` and repeats identically across runs; otherwise it is numbered afresh per query run and the dataset carries a `warnings` entry noting that.
- **Partial and failed unpicking:** Rolled-back rounds, untyped leaves, or unrecorded evidence appear as run warnings. If unpicking errors outright, Dovetail models the tables as they landed and emits a warning, while still carrying forward rejected extractions and explorer-defined datasets from `--base`.
- **Explorer-defined extracted datasets** (`decided_by: analyst` with `extracted_from`) are materialised in the run from their `source`, binding every table name they reference. The sample pass binds those names to sampled rows so measurement stays bounded and aligned with sampled targets; the full pass binds them to full tables. A `source` reading `rowid` as a standalone word (not inside `parent_rowid`) binds to the full database table even in the sample pass, with a run warning: `"the explorer's dataset <name> reads rowid, so the sample pass reads it on every row of the database"`. Datasets can depend on proposed tables or on other explorer datasets regardless of listing order; unbindable or cyclic definitions are reported as not measured.

With `--no-unpick`, or on a flat database, none of these keys are written and nested fields are typed like any other column. Nested columns are never measured as join keys, with or without unpicking.

## How the two passes work

### The sample pass

The sample pass draws at most `SAMPLE_ROWS` (`50,000`) rows per table using DuckDB's reservoir sampler at a fixed seed on one thread, so identical inputs produce identical models. Tables at or below `50,000` rows are read whole. Every emitted relationship carries `verified: sample`.

Sampling a parent key would make a child's valid keys look orphaned, so the sample pass splits measurement:

- **Sampled:** row-by-row column evidence, combinations, and the child side of every candidate join.
- **Full table:** parent distinct key sets for overlap and orphans, parent uniqueness, and every dataset's row count. A combined parent is measured through a second view over its parts' full tables.

Probing the full parent column with sampled child values scans the parent once rather than hashing the whole parent. A table's own primary key is still discovered on its sample and later checked by the full pass.

### The full pass

Given `--verify <sample_proposal>`, the full pass verifies that proposal against every row of `--db` and rewrites only measured facts:

- **Relationships with `decided_by: dovetail`:** re-measured on every row for `evidence`, `cardinality`, `grade` (from `relate`'s status on full data), and `verified: full`. Joins the full data weakens remain in the model, graded `possible`, with a `warning` naming each cause (for example `"on the full data, 12 of 4,812 rows of orders point at no row of customers"`).
- **Datasets with `decided_by: dovetail`:** `rows` updated to the full count and `primary_key` checked on every row. Any key that repeats or contains an empty value on the full data is removed from `primary_key`, with an explanatory sentence appended to `role_evidence`.
- **Nested datasets and neatenings:** proposed, rewritten, and explorer-extracted datasets are evaluated over full tables, joins with `unpicked` set are re-measured with unpicking evidence, and proposed-table keys that repeat or contain empty values are removed with a `warnings` entry. Sample-based neatenings on base tables are checked against full data and warned on `simplified_columns[].warning` when violated:
  - Collapsed singleton lists holding multiple elements (`"3 rows hold more than one element on the full data"`, or `"1 row holds ..."`).
  - Repacked structs seeing keys beyond the sampled set (`"the full data holds 2 keys beyond the sampled set: weight, width; a MAP would hold them"`, or `"1 key ...; a MAP would hold it"`).
  - Repacked structs or maps with duplicate keys inside one row (`"1 row repeats a key within one list on the full data; the first value was kept"`, or `"3 rows repeat ..."`). Multiple applicable sentences join with `"; "`.
  - Repacked structs or maps where full data populates a field beyond key and value (`"on the full data, beyond the key and the value, type is filled on 1 row, which the repack dropped"`).
  - Neatenings inside proposed tables are not re-checked yet, and their dataset `warnings` say so.

Nothing else changes during verification: roles, folds, combinations, fields, sources, explorer-decided elements, `excluded` flags, `rejected`, `rejected_extractions`, `skipped_sources`, and unknown keys stay untouched.

#### When the full pass discovers afresh

The full pass verifies Dovetail's own sample proposal, never the caller's held model. It discovers afresh on every row (with `verified: full`) whenever no current sample proposal can be verified:

- `--verify` is omitted, unreadable, not written by Dovetail (`generator` not `dovetail ...`), or already a full-pass model.
- The proposal's dataset set does not match the run's tables (a proposed dataset with `extracted_from` belongs to the run when its source chain leads to one of the run's tables).
- The proposal rejects a join that the current `--base` no longer rejects, combines a dataset that `--base` keeps apart, carries an explorer-decided element that `--base` no longer holds identically (or any explorer element when `--base` is omitted), or differs from `--base` on `rejected_extractions`.

## Query safety guards

Because `--base` and `--verify` contain SQL `source` text written outside the current run, reading a model must never write, attach, or load files. Two independent guards enforce this:

- **Single `SELECT` validation.** Every `source` from a model (explorer datasets, proposed tables, and combinations) is turned into a view only after DuckDB's `query()` table function parses it as a single `SELECT` statement in the view's own catalogue and schema (restoring prior settings whether or not parsing succeeds). Multi-statement injections (`...; COPY ... TO ...`) are rejected: an explorer dataset is reported as not measured among run warnings, and a proposal dataset is recorded as not checked in `role_evidence`. Prepared statements are not used for this check because the `duckdb` crate executes preceding statements when preparing multi-statement text. Sources are wrapped with a trailing newline before the closing parenthesis so trailing `--` comments stay contained.
- **External access sealed.** Once `model` attaches `--db` read-only and loads FineType's extension, it executes `SET enable_external_access = false`. DuckDB does not allow re-enabling external access in a running session, blocking `read_csv`, `COPY`, `ATTACH`, and `LOAD` from any query text. (`lock_configuration` is left unset because sampling and typing adjust `threads`.) Neither `relate` (which reads no model SQL) nor `enrich` (which attaches remote lakes) sets this seal.

## Carrying explorer decisions through (`--base`)

When `--base` is supplied, both passes:

- Write every explorer-decided dataset, field, and relationship (`decided_by: analyst` in the wire format) back byte-identically in place, preserving unknown keys. Explorer elements override proposed elements of the same name or key columns.
- Suppress any proposed relationship matching `(from, from_columns, to, to_columns)` in `meta.rejected`.
- Copy `meta.rejected`, `meta.rejected_extractions`, and `meta.skipped_sources` through unchanged.
- Honour `meta.rejected_extractions` before discovery, keeping each rejected column nested in its dataset with no extracted table or downstream joins.
- Materialise explorer-defined extracted datasets (`decided_by: analyst` with `extracted_from`) before role and join discovery so proposals account for them, then write them back verbatim.

## Design decisions

- **Dovetail owns its Ossie wire types.** Wire types live in `dovetail-core`, checked against the vendored schema and golden files. Depending on Brightfield's crate would create a repo cycle; a shared crate waits until a third reader exists.
- **Paths are explicit.** Dovetail never infers a Brightfield project directory layout; callers pass every path so the same CLI works on any standalone DuckDB file.
- **Unlabelled package fields stay untyped.** When a caller omits `x-finetype-label` because the data contradicts a label, Dovetail never substitutes a floor guess. Combined datasets inherit their parts' package labels; their synthetic token column gets its label from the token kind (`datetime.component.year` for an integer year, `datetime.date.iso` for a date) and maps its `datatype` through FineType's map (`Date` for ISO dates; omitted for `year`, which has no Ossie datatype).
- **`datatype` is emitted only for typed fields.** An untyped field would otherwise guess a type. For Frictionless `number`, the DuckDB column type disambiguates `Decimal` from `Float`.
- **Lineage columns are excluded before measurement.** `__source_row` is unique and dense in every table and would otherwise look like every table's primary key.
- **Colliding package resource names fail loudly.** DuckDB resolves table names case-insensitively, so collisions report both package files rather than landing two datasets on one table.
- **Grades map directly from `relate` statuses.** `Accepted` maps to `likely`, `Suggested` to `possible`, and `Rejected` is omitted. Only edges with a unique parent key are written.
- **`child_type` and `parent_type` carry FineType labels**, matching what explorers see in column profiles rather than raw DuckDB types.
- **Relationship names are deterministic.** Explorer joins keep their name on collision; proposed joins append a suffix.
- **An explorer's join outranks `meta.rejected`.** If `--base` explicitly includes a join that also appears in `meta.rejected`, the explicit join is kept.
- **Combination parts stay datasets.** Keeping each source table as a dataset makes splitting a part back out a single edit.
- **Kept-apart explorer datasets are never re-combined.** Any `--base` dataset with `decided_by: analyst` and `combined_into` unset (and any explorer-extracted dataset) stays out of combinations while reserving its name. An explorer-decided source part that still carries `combined_into` stays eligible so its combination is not orphaned.
- **Combined dataset sources query `raw_` tables and carry lineage columns.** Each arm selects whichever of `__source_file`, `__source_part`, and `__source_row` the part table holds (omitting them on plain DuckDB tables without lineage) while excluding them from measurement and fields.
- **Sampled runs report full row counts and mark sampled evidence.** Evidence sentences state `"in a sample of N of M rows"` whenever a measurement came from a sample, and parent keys are always measured on full tables.
- **Reservoir sampling is deterministic.** A fixed seed on one thread yields byte-identical output across repeated runs.
- **Full-pass verification weakens rather than removes.** Weakened joins stay `possible` with a warning, and violated neatenings stay with a warning, so models do not jump around while someone is working on them. Invalid primary keys are dropped with an evidence sentence because a non-unique primary key is worse than none.
- **Verification checks Dovetail's own sample proposal, not the held model.** A host application's merged model carries its own `generator` and may strip unknown Meridian keys, so `--verify` always points to Dovetail's sample output while `--base` carries explorer decisions.
- **Golden fixtures come from `run_model`, not hand edits.** `retail.sample.ossie.yaml` and `retail.full.ossie.yaml` are generated directly over the retail packages fixture; no floor-typed retail golden is kept because floor labels move with FineType pins.
- **Model provenance is stamped on every artefact.** `generator`, `pass`, `typing`, and `sample_rows` travel inside the model's `MERIDIAN` extension.
- **Nested fields become `Opaque` only when unpicking runs**, keeping `--no-unpick` output unchanged.
- **Explorer extracted datasets bind by CTE, not `USE`.** Because DuckDB views bind names in their own catalogue, each referenced table is bound via a CTE of that name. `rowid` warnings are emitted as run warnings rather than dataset `warnings` because carry writes explorer datasets verbatim.
- **Atomic writes prevent partial reads.** Writing to `<out>.writing` and renaming ensures readers see either the previous model or the complete new one.

## Downstream integration contract

Items required on Brightfield's side to consume the full wire format (not implemented in this repo):

1. **Read newer role and provenance keys:** `role_scores`, `fold_column`, `combined_into`, `combination`, and model provenance (`pass`, `typing`, `sample_rows`).
2. **Build combined datasets in silver:** build any dataset whose `source` is a query from that query rather than `raw_<name>`, skip building separate silver tables for parts with `combined_into`, and measure joins against the combined table.
3. **Materialise folds as one struct column:** use `fold_column` instead of flat `<reference>_<field>` columns.
4. **Invoke `dovetail model` as a child process:** pass `--db`, `--packages <protocol>/packages`, `--base <protocol>/model.ossie.yaml` (when present), `--pass`, `--out`, and `--verify <protocol>/.discovery/sample.ossie.yaml` for the full pass; kill the child on cancel.
5. **Reconcile full-pass and silver warnings:** decide which `warning` takes precedence when both `dovetail model --pass full` and silver materialisation emit one.
6. **Consume nested-column metadata:** read `extracted_from`, `extraction_evidence`, `extraction_scores`, `kept_nested`, `simplified_columns`, `warnings`, `nested_types`, and `unpicked`; build query-sourced datasets from `source`; surface `simplified_columns[].warning` and dataset `warnings`.
7. **Persist explorer unpicking decisions:** record refused extractions in `rejected_extractions` (`[{dataset, column_path}]`), mark explorer-added or edited extracted datasets with `decided_by: analyst` and `extracted_from`, and pass `--no-unpick` only when requested.

## Tests

Run the model test suite without the candle classifier:

```sh
cargo test -p dovetail-core --no-default-features --test ossie_golden --test ossie_wire --test ossie_session --test ossie_sample --test ossie_project --test ossie_carry --test ossie_passes --test ossie_unpick
cargo test -p dovetail --no-default-features --test model_cli
```

CI runs the full workspace with both default features and `--no-default-features`.

| Test file | Coverage |
|---|---|
| `crates/dovetail-core/tests/ossie_golden.rs` | Validates `tests/ossie-fixtures/retail.sample.ossie.yaml` and `retail.full.ossie.yaml` against the vendored Ossie schema and checks every Brightfield-required and optional `MERIDIAN` JSON key and type. |
| `crates/dovetail-core/tests/ossie_wire.rs` | Round-trip identity on Brightfield's fixture, unknown-key preservation, and wire key ordering. |
| `crates/dovetail-core/tests/ossie_session.rs` | Package dataset naming and typing, lineage exclusion, unlabelled fields staying untyped, collision errors, and repeatable sampling. |
| `crates/dovetail-core/tests/ossie_sample.rs` | Bounded sampling (50 to 500 rows) with full-table parent key, duplicate, combination-parent, and row-count checks. |
| `crates/dovetail-core/tests/ossie_project.rs` | Projection over the retail fixture: datasets, executable combination `source` queries, time fields, datatypes, SQL quoting, and unique relationship names. |
| `crates/dovetail-core/tests/ossie_carry.rs` | Byte-identical explorer element carry-through, rejected-join suppression, and `excluded`/`rejected`/`skipped_sources` preservation. |
| `crates/dovetail-core/tests/ossie_passes.rs` | Full-pass verification invariants, cardinality updates, key drops, fresh-discovery triggers, kept-apart vs combined explorer datasets, and run-to-run determinism. |
| `crates/dovetail-core/tests/ossie_unpick.rs` | Nested orders sample golden (`tests/ossie-fixtures/nested-orders.yaml`), executable derived `source` queries across rounds and envelopes, `rejected_extractions` and explorer extracted dataset carry, full-pass neatening and key warnings, `--no-unpick` and failure fallbacks, and query-safety guards (`COPY` refusal, external-access seal, trailing line comments). |
| `crates/dovetail/tests/model_cli.rs` | End-to-end CLI sample and full passes, exit codes (`0`, `1`, `2`), atomic writes leaving no stale `.writing` on error, `--base` immutability, `--verify` warning on sample pass, `--help`, and default `--name`. |

## See also

- [Dovetail README](../README.md) for installation, quick start, and command summary
- [Table roles](table-roles.md) for role scoring, folds, and combinations
- [Nested unpicking](nested-unpicking.md) for landing and shredding nested columns
- [The DuckDB extension](duckdb-extension.md) for querying Dovetail's analysis from SQL
- [meridian.online/docs/dovetail](https://meridian.online/docs/dovetail) for the product overview and walkthrough
