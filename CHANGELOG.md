# Changelog

All notable changes to dovetail are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Every release gets an entry. On release, rename `[Unreleased]` to the version
and date, then open a fresh `[Unreleased]` above it.

## [Unreleased]

### Added

- **`dovetail survey` lands wrapped and nested files** - a JSON, NDJSON, GeoJSON or Parquet file with a nested column or a wrapper is read by DuckDB first, in an in-memory, single-threaded probe of at most 10,000 rows that installs and autoloads nothing, and lands as rows. A `.json` file that is one document opening with `{` and holding a list of objects lands one row per element, with its other fields in a `header` struct on every row (a one-element array, NDJSON and GeoJSON never do), unless it holds a second list of objects with two or more elements, when it lands as its one row and the report and header say why; a struct of 20 or more fields is re-read with `map_inference_threshold = 1`, kept when that shrinks its type at least fourfold, and since the threshold applies to the whole file the step names every column whose shape it changed; a mostly NULL struct whose populated fields a low-cardinality text column predicts is read as `JSON` and cast to `VARIANT`, and several mostly NULL structs such a column predicts are tagged with it and landed as they are; a GeoJSON `FeatureCollection` lands one row per feature, its geometry as DuckDB's core `GEOMETRY`, whether the file is named `.geojson` or `.json`. Every decision is made on the probe's rows, but the emitted load infers over the whole file (`sample_size = -1`), so a key first seen later still lands; the descriptor lists the probe's columns, and the `.sql` header and the report say the table may hold more and that a column's type may differ. The VARIANT load takes only the union column as `JSON`, from a second read of the file joined by position, so its other columns infer over the whole file too; its `.sql` sets `preserve_insertion_order = true` first and its header says the file is read twice. A probe that trips on rows that do not fit the shape of the first 10,000 or cannot be parsed probes again skipping them and says so when the file lands; the load never skips a row, and a file the second probe finds flat is the detector's as before. The header names dovetail's version, DuckDB's version and source id, the source path, each step and these notes; the report prints one line per step and note, and one line when the probe could not read a file the detector then surveyed alone, so a flat JSON or Parquet file the probe cannot read gains that one line in the report and nothing else. In the descriptor a struct, map, JSON or variant column is an `object` and a list an `array`; a scalar column gets the semantic type and format the detector gives it, or its DuckDB type when it has none, and a geometry is `geojson`. A flat file is left to the detector and emits the same SQL as before. An `.xml` file routes to suggest-and-confirm, since reading it needs DuckDB's community `webbed` extension, which no release pins.

- **`dovetail relate` unpicks nested columns** - on a database with a `STRUCT`, `LIST`, `MAP`, `JSON` or `VARIANT` column, `relate`, the role scoring and the DuckDB extension first decide for each nested column whether to extract it into a table, neaten it in place or keep it nested, and relate and score the proposed tables with the rest. The report gains a `Nested columns:` section, one line per decision; the printed SQL makes each proposed table as a view over the file's own tables before the constraints, a table of the file that unpicking rewrote is printed as a commented query, and a join of a proposed table is a comment rather than a constraint. The constraints themselves are unchanged, `ALTER TABLE ... ADD CONSTRAINT ... FOREIGN KEY`, which DuckDB does not accept. In the descriptor, a table unpicking made has neither `path` nor `data` and carries the SQL that makes it in `x-dovetailDerived`, so a strict Frictionless validator rejects that descriptor. `--no-unpick` relates the tables as they landed. The extension gains `dovetail_unpick`, one row per decision, and `dovetail_columns` and `dovetail_relate` gain a last column, `derived`. `derived` is true on every row of a table not as the file holds it, and of a join touching one. A small bag of options stays a map: a map whose commonest key is on most rows, with a handful of entries a row, whose keys point at no table and whose `JSON` values are of more than one kind, or whose values are text, which is kept as a likely bag the explorer may overrule. Sibling lists zip only when enough rows fill both, or, when fewer rows fill either and every one fills both, when their lengths rule chance out or a list of them makes a table alone; never on one row. Two proposed tables wanting one name are both made, the second with a suffix. Only a one-row table holding a long list of records is an envelope; a map of lists names the keys whose list is empty or NULL, which have no rows. A key-value list is repacked only when no key repeats within a row on any row of the session and no field beyond the key and the value is filled; otherwise it stays a list and says why. Sibling lists of records whose field types differ stay apart and say so. A pointer to the table a row was unpicked from is accepted by construction only while that table's key is unique, and is otherwise graded as any join. Names lose a plural `s` on any word of three letters or more (`ids` to `id`), save a short list of singulars (`status`, `gas`, `bus`, `ios`), whose plurals lose `es`. If unpicking fails outright, the tables are related as they landed and a warning says why. Whenever a run has warnings, `dovetail_unpick` returns its decisions and then one `failed` status row per warning. A database with no nested column gives the same output as before, `derived` false on every row. See `docs/nested-unpicking.md`.

- **Unpicking is scored** - a nested `orders` fixture (`tests/role-fixtures/nested-orders/`), built by SQL with its answer key, is scored exactly in CI by `nested_eval`, which scores a run's proposed tables (precision counted twice), kept and neatened columns, keys, pointers and roles against a nested answer key. `nested_corpus_eval`'s `brewtrend_baseline` lands Homebrew's catalogue and install analytics, unpicks them with the weights as built and records the score in `tests/role-corpus/RESULTS.md`; it runs only where the corpus is fetched. `docs/nested-unpicking.md` records the design, its rulings, its limits and what the baseline shows.

- **`dovetail model` unpicks nested columns** - the Ossie model of a database with nested columns holds each table unpicking proposes as a dataset whose `source` is its query over the database's own tables, with `extracted_from`, `extraction_evidence` and `extraction_scores` in Meridian's extension; each dataset lists the nested columns it kept (`kept_nested`) and neatened (`simplified_columns`), each nested field is `Opaque` with its text leaves' labels in `nested_types`, and a join unpicking found says so in its evidence (`unpicked`). The explorer's rulings come back through `--base`: `rejected_extractions` keeps a column nested and is carried forward, and an explorer's dataset with `extracted_from` is measured with the rest and carried as written. The full pass reads each proposed table from its `source`, re-checks its key on every row, and warns on a collapsed list that holds more than one element, or a repacked key-value list whose keys go beyond the struct or repeat in a row, a list repacked into a map included, without moving anything; a pointer to the table it was unpicked from is graded as any join where the full data finds that table's key repeated. `--no-unpick` models the tables as they landed, as does a run whose unpicking fails outright, with a warning saying why. A model's `source` text runs only as one query, in a session that can no longer read, write or load a file. A database with no nested column gives the same model as before.

- **A DuckDB extension** - `LOAD dovetail` adds seven table functions over a
  DuckDB file: `dovetail_columns` (each column measured and typed),
  `dovetail_relate` (each candidate join with its evidence, confidence and
  status), `dovetail_roles` (each table's role, every role's score and the
  evidence), `dovetail_folds`, `dovetail_combinations`, `dovetail_unpick`
  (each nested column's decision) and `dovetail_enrich` (reference-table
  enrichments from a lake). They run the code `dovetail relate` and
  `dovetail enrich` run. `scripts/build-extension.sh` builds and stamps
  `dovetail.duckdb_extension`; it is unsigned for now. See
  `docs/duckdb-extension.md`.

- **A nested answer key** - the role corpus gains its first set of nested data, Homebrew's catalogue and install analytics as arcform's brewtrend example loads them: the 22 related tables they unpick into, each with its role, key and pointers, and the nested columns kept as structs, lists or maps, with why. A reference DuckDB SQL script builds every table, and `nested_corpus` checks the key against itself and, once `scripts/fetch-role-corpus.sh brewtrend` has fetched the files, against the data. Each table names where its rows are unpicked from (`unpicks`), and the key lists the columns neatened in place (`simplified`). See `docs/nested-unpicking.md`.

- **`dovetail model`** - writes an Apache Ossie model across a DuckDB's tables:
  datasets with keys and typed fields, relationships with their keys, and
  Meridian's extension carrying each table's role, folds and combinations and
  each join's grade and evidence. `--pass sample` proposes from a bounded
  sample, measuring a parent's whole key on the full table; `--pass full`
  re-measures on every row and rewrites only grades, evidence and measured
  facts, weakening a join with a warning rather than removing it. `--packages`
  types fields from FineType's data packages, `--base` carries an explorer's
  decisions through byte for byte, and the `dovetail` crate gains a library
  entry point, `cli_main`. See `docs/ossie-model.md`.
- **Table roles** - `dovetail relate` calls each table an entity, event,
  reference, bridge, snapshot or unclear, with every role's score and the
  evidence behind the call; proposes folding a lookup into the one table that
  uses it; and combines tables split across files (by year, date, region or
  shard) as a partition, snapshot or duplicate, measuring joins again against
  the combined datasets. Measurement runs in DuckDB as evidence tables, typed
  by FineType's DuckDB extension from the pinned release, with the
  model-free floor as its fallback. A role corpus (a retail fixture in the
  repo, 25 CTU databases and 2,000 GitTables tables fetched locally) and an
  eval harness record the scorer's accuracy in `tests/role-corpus/RESULTS.md`.
  See `docs/table-roles.md`.
- An exact-name join to a unique, key-shaped parent (`transactions.sku` to
  `products.sku`) earns enough key credit to be accepted.

- **Self-assembling descriptor** - one flow now emits a single Frictionless
  descriptor that carries BOTH halves of the model: every field is typed with a
  FineType semantic type (not the coarse SQL family), and the discovered
  `foreignKeys` ride inside each Table Schema with their evidence and confidence.
  `dovetail relate <db> --out` samples each column and types it with FineType's
  deterministic, model-free typer, then attaches the verified relationships - an
  email becomes `string`/`email`, an ISO timestamp `datetime`, a UUID
  `string`/`uuid`, while a plain surrogate key stays `integer`.
- A model-free semantic typing floor (`typing`) built on FineType's
  deterministic value-only classifier, shared by `survey` and `relate` - so
  descriptors carry real semantic types with no neural model or runtime
  `labels/` directory.
- **survey** - detection-first, SQL-native load: detects format and structure,
  emits a standalone `.sql` load plus a Frictionless `datapackage.json`
  descriptor, and routes low-confidence detections to suggest-and-confirm (#1).
- **transform-shim** - embedded jaq passthrough for JSON reshaping (#2).
- **relate** - discovers, verifies, and renders foreign keys across DuckDB
  tables, writing `foreignKeys` into the descriptor (#3).
- CLI `--help` documentation and a size-optimised release profile.
- Frictionless `format` on Table Schema fields, derived from FineType's
  authoritative type map (e.g. `email` for an email column, `%d/%m/%Y` for a
  `dmy_slash` date).

### Changed

- **The bundled DuckDB compiles in `json` and `parquet`** - the `dovetail` crate and dovetail-core's tests build DuckDB with both extensions, so reading nested files, and the tests that do, install nothing at run time.

- **`ModelRequest` has a new required field, `unpick`** - a program that builds a `dovetail_core::ossie::ModelRequest` must set it: `true` to unpick nested columns as `dovetail model` does, `false` for the tables as they landed. A new `dovetail_core::ossie::run_model_with` runs a model with `UnpickOptions` of the caller's; `run_model` is it with the defaults.

- **DuckDB 2.0.1.** dovetail now builds against DuckDB 2.0.1 (the `duckdb`
  crate at `=1.20001.0`), and the DuckDB extension is built against it too. The
  bundled build reports its own version, `v2.0.1`, so the workspace no longer
  sets `CXXFLAGS` to name it.

- The shipped `dovetail survey` now runs the FineType-guided typer by default
  (previously library-only, behind `default-features = false`): a normal survey
  assigns semantic field types via the neural classifier when a model directory
  is configured and the deterministic typing floor otherwise, and prints the
  assembled `datapackage.json`. Build `--no-default-features` for the fast
  structural-only binary.
- **relate** now types fields from the data via FineType instead of mapping the
  coarse DuckDB SQL type family; the SQL family remains the fallback for columns
  FineType cannot conclusively type.
- Field typing now reads FineType's authoritative Frictionless map
  (`frictionless_for`) instead of a hand-rolled guess; `x-dovetailSemanticType`
  is retained as the lossless carrier.
- Frictionless conformance moved from profile 1.0 to the self-contained 2.0
  profile (vendored from FineType). `resource.path` is now emitted relative to
  the descriptor, as 2.0 requires.

### Fixed

- **Nested columns are never join candidates** - `relate` no longer compares a list, struct, map or document column with another column as a possible key, a comparison that failed on a type DuckDB cannot compare.

- `dovetail` no longer panics with "failed printing to stdout: Broken pipe"
  when the reader of its output closes early, as in `dovetail relate … | head`.
  On Unix it now ends by SIGPIPE, quietly, as `cat` does.

[Unreleased]: https://github.com/meridian-online/dovetail/commits/main
