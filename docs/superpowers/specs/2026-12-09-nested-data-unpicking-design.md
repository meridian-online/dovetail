# Nested Data Unpicking and In-Place Nested Typing

**Date:** 2026-12-09
**Status:** Approved
**Scope:** Two coordinated components: dovetail's nested landing, unpicking, and struct-simplification proposer, and FineType's native in-place typing of DuckDB nested types (`STRUCT`, `LIST`, `MAP`).

---

## 1. Intent and Why

Analysts opening real-world JSON, NDJSON, Parquet, GeoJSON, or XML files hit two immediate barriers before any modelling can begin. First, they often cannot even see a tabular view of the file because DuckDB lands an API envelope or map-of-maps as a single giant row (or explodes a polymorphic event payload into a 15,000-character sparse struct). Second, nested columns vary sharply in ergonomics: some are tidy attributes that belong where they are, while others hide whole child or bridge tables inside a column. Today analysts either live with unusable nested blobs or abandon SQL for bespoke, in-memory Python scripts.

This design solves both problems without introducing a custom reader or exploding every nested column into tables. Every transformation runs in DuckDB SQL, proposals default conservatively toward keeping columns nested unless affirmative evidence supports a split, and FineType preserves DuckDB's native nested types (`STRUCT`, `LIST`, `MAP`) instead of flattening them through lossy text casts.

The boundary between the two tools is value-shaped versus relational:

- **FineType** answers value-shaped questions in place: given a column (including a `STRUCT`, `LIST`, or `MAP`), it types each leaf field or element across rows without reshaping the table.
- **Dovetail** answers relational and shaping questions: it uncovers the centre of mass of wrapped files, proposes which nested columns hide tables and how to unpick them in DuckDB SQL, proposes in-place struct neatening and key-value repacking, and runs its existing role, join, fold, and combination discovery over the resulting views.

---

## 2. Goals, Non-Goals, and Anti-Goals

### Goals

- **See rows immediately on wrapped files:** unwrap common API envelopes (`{meta, results: [...]}`), single-row map-of-lists files (Homebrew `30d.json`), and deeply nested map-of-maps files (SEC EDGAR `facts`), folding single-row header metadata onto rows as a struct.
- **Propose hidden tables conservatively with named evidence:** split out only nested columns backed by clear relational or structural evidence (lists of keys pointing at another table, lists of multi-field records with multiplicity > 1, maps or homogeneous structs whose keys are data values, zipped parallel aligned arrays, and combined identical sibling lists).
- **Hold discriminated unions together:** load polymorphic event payloads as DuckDB `VARIANT` (via `JSON -> VARIANT`) instead of shattering an event stream into sparse per-type tables, while still surfacing genuine child arrays inside subtypes (such as `PushEvent.commits[]`).
- **Neaten structs and repack key-value lists in place:** unwrap single-field and XML `#text` wrapper structs, collapse schema-mandated length-1 lists, and repack `[{key, value}]` lists into a typed `STRUCT` (when keys form a small, stable set) or a `MAP` (when keys are open-ended).
- **Preserve DuckDB native nested fidelity in FineType:** type `STRUCT` fields, `LIST` elements, and `MAP` keys and values natively via DuckDB 2.0's v2 C API (`ANY` parameter + child vector traversal), with clean passthrough on `GEOMETRY` and `"NULL"`.
- **Reversible proposals in the model view:** surface unpick, simplify, and keep-nested decisions inside `dovetail model` (Ossie) and the DuckDB extension (`dovetail_unpick`) alongside roles, joins, folds, and combinations so an analyst can inspect evidence and accept or undo any split.
- **Score against a broad nested corpus:** score against `tests/role-corpus/nested/brewtrend.json` (22 tables, 26 kept nested columns) and expand the corpus with diverse real-world sets spanning keep-nested stress tests, `VARIANT` streams, envelopes, map-of-maps, Parquet, and XML.

### Non-Goals

- **No bespoke JSON/XML parser in Rust.** All file reading and shredding runs in DuckDB SQL (`read_json`, `read_parquet`, `read_xml` via `webbed`, `unnest`, `map_entries`, `UNPIVOT`, `list_zip`, `struct_pack`, `map_from_entries`, `::VARIANT`).
- **No automatic hoisting of repeated embedded dimension structs** (such as GitHub `actor`/`repo` or StatsBomb's 25+ `STRUCT(id, name)` stubs) into deduplicated entity tables in v1. These stay nested structs; explicit hoisting is a later analyst-driven action because deduplicating point-in-time event snapshots requires choosing a history rule.
- **No wide column pivoting of open-ended `{key, value}` lists** directly into parent table columns. Repacking stays inside a single `STRUCT` (for small, stable key sets) or `MAP` (for open-ended key sets) so new keys never silently widen the parent table.
- **No direct C-API child traversal of `VARIANT` in FineType v1.** DuckDB 2.0's v2 C API does not yet expose a vector view or child-value traversal for `VARIANT`. `VARIANT` paths use DuckDB SQL extraction until DuckDB adds v2 C-API support.
- **No UI implementation in Brightfield here.** This design defines the Ossie wire contract Brightfield will read; rendering and interactive toggles live in Brightfield.

### Anti-Goals (Failure Modes to Prevent)

- **Over-splitting ("splitting too much is worse").** Turning schema-mandated length-1 lists (FHIR `telecom[]`, `address[]`, `code.coding[]`; Overture `addresses[]`, `websites[]`, `phones[]`), coordinate tuples (`DOUBLE[2..3]`), XML `#text` structs (`PMID`, `ArticleTitle`), inverted indexes (`abstract_inverted_index`), or denormalised code bags (`package_ndc[]`, up to 3,921 entries on one row) into child tables is a worse failure than leaving a borderline column nested.
- **Homebrew overfitting.** Tuning heuristics solely to `brewtrend.json` (which has only one kept list of structs and no `VARIANT` event streams or Parquet files) would pass Homebrew while failing on real business, geospatial, healthcare, and event datasets.
- **Silent data loss or unrunnable SQL.** Every emitted landing, unpick, and simplification SQL query must execute cleanly in DuckDB 2.0 and preserve row lineage back to the parent key (or list `position` when an item has no natural key).
- **Coupling dovetail's build or tests to an unreleased FineType binary.** Dovetail must keep its model-free floor fallback so its core tests and CLI work cleanly before and alongside FineType's nested-typing release.

---

## 3. Empirical Constraints (DuckDB 2.0.1 & v2 C API)

**Baseline.** dovetail bundles DuckDB 2.0.1 (the `duckdb` crate at `=1.20001.0`), the version these measurements were taken on. Both DuckDB extensions, dovetail's and FineType's pinned release, are built today against the stable C API at `v1.2.0`, and FineType's functions take `VARCHAR` only. Taking `ANY` and walking child vectors (constraint 6) is new FineType work, and whether that API holds across DuckDB patch versions or ties the extension to one DuckDB build is for FineType's plan to measure before it adopts it. No test pins constraints 1, 2 and 3 yet; the build adds one on the bundled engine (the plan's landing task), so that a DuckDB bump that changes one fails the build.

Measurements against DuckDB `v2.0.1` across ten diverse real datasets (GitHub Archive, OpenFDA FAERS, SMART-on-FHIR R4, SEC EDGAR Apple Company Facts, OpenAlex Works, USGS Earthquakes GeoJSON, StatsBomb Events, ClinicalTrials.gov v2, Overture Maps Places + SQuAD Parquet, and PubMed XML) and DuckDB's `duckdb_v2.h` establish six hard constraints:

1. **`VARIANT` cannot be read directly from `read_json`.** `read_json(..., columns={..., payload: 'VARIANT'})` passes `DESCRIBE` at bind time and fails at execution (`Cannot read a value of type VARIANT from a json file`). Casting the default inferred wide `STRUCT` to `VARIANT` bakes all NULL-padded union keys into every row. The only clean path in DuckDB 2.0.1 is `columns={..., payload: 'JSON'}` followed by `payload::VARIANT`, which preserves each row's native key set (1 to 8 keys per GitHub event) and supports dot-path extraction (`payload.commits`).
2. **Bottom-up cliff in JSON `MAP` inference.** DuckDB will not infer an outer `MAP` when sibling objects have differing inner `STRUCT` schemas. On Apple's SEC EDGAR JSON (512 `us-gaap` concepts whose inner `units` objects have only 1 to 2 keys), `map_inference_threshold` at 200, 50, and 10 all explode into a 122,898-character, 1,567-`STRUCT` column. Re-probing at `map_inference_threshold := 1` flips `units` to `MAP` first and collapses the entire column 563x into a 218-character 3-level `MAP`.
3. **GeoJSON extension auto-unwrapping and core `GEOMETRY`.** `read_json('file.geojson')` automatically unwraps `FeatureCollection` into flat rows with DuckDB 2.0 core `GEOMETRY` without `LOAD spatial`, whereas identical bytes named `.json` load as a 1-row envelope. Even `format := 'unstructured'` on `.geojson` still converts `features[].geometry` to core `GEOMETRY`.
4. **XML via DuckDB's `webbed` community extension works natively, with three structural idioms.** `read_xml` auto-detects the record element (for example `<PubmedArticle>`), but: (a) attributed scalar leaves become `STRUCT("#text" <T>, <attr> VARCHAR)` (`PMID`), (b) mixed-content inline markup turns prose into `STRUCT("#text" VARCHAR, sup ..., i ...)` (`ArticleTitle`), and (c) wrapper elements (`<AuthorList><Author>...`) insert a single-list `STRUCT` layer above every child table.
5. **Parquet preserves exact types on all-null slices; JSON degrades them.** Parquet retains `MAP(VARCHAR, VARCHAR)`, `VARCHAR[]`, and `GEOMETRY('OGC:CRS84')` even when 100% NULL in a sample, while JSON infers all-null fields as DuckDB's literal `"NULL"` type and empty arrays as `JSON[]`.
6. **DuckDB v2 C API supports `STRUCT`/`LIST`/`MAP` natively, not `VARIANT`.** `DUCKDB_V2_LOGICAL_TYPE_ID_ANY` accepts any column type without casting; `logical_type_get_param` and `vector_get_child` / `vector_get_view` walk `STRUCT`, `LIST`, `ARRAY`, `MAP`, and `UNION` children directly. `DUCKDB_V2_LOGICAL_TYPE_ID_VARIANT` has no committed vector view layout and `duckdb_v2_value_get_child_count` returns 0 for it.

---

## 4. Approaches Considered

| Approach | Summary | Trade-offs |
|---|---|---|
| **A: Two-stage DuckDB pipeline in `dovetail` (`survey` landing + `relate`/`model` scored proposals) + FineType v2 C-API `ANY` typing** *(Selected)* | Stage 1 lands messy files sanely in DuckDB (centre of mass, `map_inference_threshold` re-probe, `JSON -> VARIANT`, XML). Stage 2 runs FineType native nested typing, measures nested evidence in DuckDB, runs a pure-Rust scored proposer (`ExtractTable`, `SimplifyOrRepack`, `KeepNested`), runs existing `relate`/`roles`/`combine`/`folds` over the resulting views, and projects into Ossie and `dovetail_unpick`. | Fits Meridian's existing architecture (`evidence.rs` -> pure-Rust scorer -> Ossie + extension), preserves DuckDB native nested fidelity in FineType, gives Brightfield reversible proposals, and works independently behind the floor fallback while FineType's half lands. More upfront plumbing across `survey`, `model`, `ossie/`, and `finetype-duckdb`. |
| **B: Standalone `dovetail unpick` CLI preprocessor** | A separate command reads files, materialises flat/neatened tables via emitted SQL, and hands them to unchanged `finetype`, `relate`, and `model`. | Fastest initial build with zero Ossie or FineType changes, but kept nested columns and repacked structs stay opaque to FineType, `model` cannot surface or toggle unpick proposals in Brightfield, and key-overlap bridge detection duplicates `relate`. |
| **C: Keep FineType `VARCHAR`-only with SQL path-unwrapping macros** | Same two-stage dovetail pipeline as A, except dovetail casts every nested leaf to text in generated SQL before calling `ft_profile`. | Avoids v2 C-API changes in FineType, but throws away DuckDB's native nested type fidelity via text casts and pushes recursive nested traversal and `GEOMETRY`/`MAP`/`#text` handling into complex dynamic SQL. |

**Chosen:** **Approach A**, because it preserves DuckDB's native nested fidelity in FineType, keeps value-shaped typing cleanly separated from relational shaping, and surfaces reversible, evidence-backed proposals in the model view rather than running a black-box preprocessor.

---

## 5. Architecture and Design

### 5.1 FineType / Dovetail Contract (`finetype-duckdb`)

FineType's DuckDB extension (built today on the stable C API `v1.2.0` and taking `VARCHAR` only; dovetail's pinned FineType release and DuckDB spec move together with Brightfield's pin) will extend `ft_profile` and `ft_detail` to accept `DUCKDB_V2_LOGICAL_TYPE_ID_ANY` in place of `VARCHAR`-only, leaving values in place:

- **Return signatures stay backwards-compatible:** `ft_profile(col)` keeps its fixed 3-field `STRUCT(type VARCHAR, confidence DOUBLE, duckdb_type VARCHAR)` return type (returning the top-level container summary such as `container.struct`, `container.list`, or `container.map` for nested columns so no existing SQL caller breaks). `ft_detail(col)` keeps its JSON `VARCHAR` return over the exact same aggregate state and sample, adding a recursive nested profile tree (`fields` for `STRUCT`, `element` for `LIST`/`ARRAY`, `keys` and `values` for `MAP`) while keeping all existing top-level JSON keys unchanged. Dovetail reads `ft_detail` for nested columns and `ft_profile`/`ft_detail` as today for scalars.
- **Scalar types (non-`VARCHAR` primitives and `VARCHAR`):** preserve existing behaviour and leverage DuckDB's native physical type (e.g. `DATE`, `UUID`, `TIMESTAMPTZ`, `INTEGER`, `DOUBLE`) instead of forcing a lossy SQL text cast before profiling.
- **`STRUCT`:** recursively inspect field names and child vectors via `logical_type_get_param` and `vector_get_child`, maintaining one reservoir sample per leaf path across all non-null rows (never penalising sparse fields inside a struct for parent rows where that field is NULL). Special-case XML `STRUCT("#text", ...)` so the `#text` leaf carries the primary semantic type while sibling attributes are typed beside it.
- **`LIST` / `ARRAY`:** traverse the child element vector (`vector_get_child(vec, 0)`) and profile elements across all rows (sampling non-empty lists), returning the container kind (`list` / `array`) plus the element's semantic type (or recursive field types for `LIST<STRUCT>`).
- **`MAP`:** traverse `vector_get_child(vec, 0)` (entries `STRUCT(key, value)`) to profile keys and values separately, giving dovetail direct evidence on whether a map's keys are domain values (e.g. file paths, platform names, language codes) and whether its values share a semantic type (e.g. SHA-256 checksums, URLs, integer positions).
- **Passthrough types:** DuckDB 2.0 core `GEOMETRY` (including CRS-parameterised `GEOMETRY('OGC:CRS84')`) returns a geometry classification without casting to text; `"NULL"` (from all-null JSON inference) returns `unknown` with 0 samples cleanly; `JSON` / `JSON[]` falls back cleanly to FineType's container classification without failing.
- **`VARIANT`:** because DuckDB 2.0's v2 C API does not yet expose `VARIANT` child vectors, FineType reports a `VARIANT` column as container `variant` when passed directly, while dovetail's Stage 2 uses DuckDB SQL (`variant_keys`, `variant_typeof`, `variant_extract`) conditioned on a discriminator column (such as `type`) to extract typed leaf paths for profiling when needed. Once DuckDB adds `VARIANT` child traversal to the v2 C API, FineType can adopt it behind the same `ANY` signature without changing callers.
- **Typing under `--packages` and floor fallback:** when `dovetail model --packages` runs, top-level scalar columns stay governed strictly by `datapackage.json` (never contradicting what the analyst already saw). For nested columns and newly extracted child views, dovetail reads any nested leaf profiles a package already provides first, and otherwise runs FineType's pinned DuckDB extension. The pinned release takes `VARCHAR` only until the pin moves to FineType's nested release, and passing it a `STRUCT`, `LIST` or `MAP` fails at bind time. So dovetail probes once, when the extension loads, whether `ft_detail` binds over a `STRUCT` literal. Where it does not, or the extension is absent, nested leaves are typed by DuckDB's physical types plus the model-free floor and their proposals record typing `floor`, while scalar columns keep `profiled`. Every proposal records its typing source (`packages`, `profiled`, or `floor`).

### 5.2 Stage 1: Landing (Centre of Mass and DuckDB Load Shaping)

Stage 1 lives in `dovetail survey` (layering DuckDB-backed nested probing on top of `survey`'s existing flat detector), keeping `dovetail model` strictly `--db`-only. Brightfield, arcform, or a CLI analyst runs `dovetail survey` before loading raw nested files into DuckDB, and executes the emitted landing SQL. Separately, Stage 2 inside `dovetail model` also detects and unwraps 1-row envelope tables already sitting inside `--db` so a file loaded naively as one wrapper row (such as `{meta, results}` or `30d.json`) still uncovers its centre of mass.

For each input file (`.json`, `.jsonl`/`.ndjson`, `.geojson`, `.parquet`, `.xml`), Stage 1 runs a bounded DuckDB 2.0 probe (in memory, single-threaded, read-only). Discovery never installs an extension from the network. The bundled DuckDB has neither `json` nor `parquet` compiled in today; the build adds both features (the plan's fixture task), so they are the engine's own version. XML needs the community `webbed` extension, which no release tag pins, so the copy discovery used could differ from the one the emitted SQL loads later: that conflicts with the commitments to discovery-to-execution parity and stamped provenance. Until the author rules between pinning `webbed` as FineType is pinned and recording XML as an exception, an `.xml` input routes to `SuggestConfirm` with that reason and no `read_xml` SQL is emitted. Stage 2's handling of the `#text` structs `read_xml` produces is built regardless, since a table an explorer loaded themselves can hold them:

1. **Format reader selection:**
   - `.parquet` -> `read_parquet(...)` (native nested types preserved verbatim).
   - `.geojson` -> `read_json(...)` (relying on DuckDB 2.0's native `FeatureCollection` unwrapping and core `GEOMETRY`); if a `.json` file has top-level `{type: 'FeatureCollection', features: [...]}`, unwrap `features[]` explicitly so `.json` and `.geojson` copies behave identically.
   - `.ndjson` / `.jsonl` -> `read_json(..., format = 'newline_delimited')`.
   - `.json` -> `read_json(..., format = 'auto')` (or `format = 'array'` for top-level JSON arrays).
   - `.xml` -> held, as above. Once ruled: `read_xml(...)` via `webbed`, with the extension's version stamped into the SQL's provenance.
2. **Centre-of-mass envelope detection:**
   - Triggered when the initial read produces a tiny row count (typically 1 row per file, or a handful of wrapper objects) while one nested column expands to many rows (for example `workspaces[]`, `results[]`, `studies[]`, `features[]`, Homebrew `30d.json`'s `formulae` map-of-lists, or OpenTelemetry `resourceSpans[].scopeSpans[].spans[]`).
   - Dovetail walks down single-child wrapper chains until reaching the bulk repeating collection, emits SQL that unnests it into the primary table, and folds non-bulk scalar header fields from the envelope onto every row as a single named header `STRUCT` (matching `brewtrend.sql`'s `install_window` pattern) or drops pagination cursors (`nextPageToken`, `meta.last_updated`) into that header struct rather than losing them.
3. **JSON `STRUCT` explosion recovery (`map_inference_threshold`):**
   - If default `read_json` produces any `STRUCT` with a large number of fields (e.g. >= 20 fields) or deeply repeated identical sibling sub-structs (SEC EDGAR's 1,567-`STRUCT` explosion, or Homebrew's `bottle.stable.files` / `variations`), Stage 1 re-probes with `map_inference_threshold := 1`.
   - If the column collapses dramatically into a `MAP` (or multi-level `MAP` with homogeneous value shapes, such as SEC EDGAR's 563x collapse from 122,898 chars to 218 chars), Stage 1 emits `map_inference_threshold = 1` (scoped cleanly to that file or column load) so downstream stages see a real `MAP` instead of hundreds of fake columns.
4. **Discriminated union detection (`JSON -> VARIANT`):**
   - If a top-level `STRUCT` column (such as GitHub Archive `payload`) is wide and ultra-sparse (most fields >80% NULL) and a low-cardinality sibling string/enum column (`type`, `event_type`, `schema`, `kind`) partitions which fields are non-null with high mutual exclusivity, Stage 1 emits `read_json(..., columns = {..., <col>: 'JSON'})` plus `<col>::VARIANT` rather than materialising a 15,000-character NULL-padded `STRUCT`.
   - Where polymorphic subtypes sit as many mutually exclusive top-level structs beside a discriminator (like StatsBomb's 18 event-type structs), Stage 1 keeps the landed table intact and tags those columns with their discriminator for Stage 2.

### 5.3 Stage 2: Measuring Nested Evidence in DuckDB

Following `crates/dovetail-core/src/evidence.rs`, Stage 2 attaches the landed views/tables inside dovetail's private in-memory DuckDB and writes a new `nested_evidence` measurement table (bounded by the same deterministic 50,000-row reservoir sample on the sample pass, with full-table key checks on the full pass). Only summary rows leave DuckDB for the pure-Rust scorer.

For each nested column (and recursively through kept wrapper structs up to a bounded depth, stepping transparently through XML `*List.*[]` containers), DuckDB measures:

- **Container shape:** `STRUCT`, `LIST<scalar>`, `LIST<STRUCT>`, `LIST<MAP>`, `LIST<JSON>`, `MAP`, `VARIANT`, or XML `#text` struct (`STRUCT("#text", ...)`).
- **Population and cardinality (always measured on non-null values):**
  - `non_null_rows`, `fill_rate` (so sparse subtypes like StatsBomb `tactics.lineup[]` at 0.16% are measured accurately on their populated rows rather than drowned by NULLs),
  - for lists/maps: `len_min`, `len_median`, `len_p95`, `len_max`, `total_elements`, `distinct_elements`, `fixed_length` (all non-null lists share one length, e.g. 2 or 3),
  - for structs: `field_count`, `all_fields_same_type` (homogeneous struct-of-structs like `bottle.stable.files`), `field_names_look_like_values` (FineType / pattern signal on field names), `has_text_field` (`#text` XML marker).
- **Relational key signals:**
  - `list_key_overlap`: for scalar lists (and `JSON[]` mixed name/object lists like Homebrew `recommended_dependencies`), value overlap against every candidate unique key column across all loaded tables (including self-links like `formula.name` and `cask.token`), reusing `relate.rs`'s overlap and FineType type-agreement logic.
  - `inner_id_field`: for `LIST<STRUCT>`, whether an inner field is unique globally or within each parent row (`id`, `sha`, `url`, etc.) and whether any inner field overlaps another table's key.
- **Alignment and sibling signals:**
  - `parallel_array_group`: sibling list columns (top-level or inside one `STRUCT`, such as SQuAD `answers`, SEC EDGAR `filings.recent`, or Homebrew `conflicts_with` + `conflicts_with_reasons`) whose per-row lengths match on >= 98% of non-null rows.
  - `sibling_list_group`: sibling list columns within the same parent table (or sub-struct, such as `dependencies`, `build_dependencies`, `head_dependencies.*`, or `vulnerabilities.{open,patched}`) that share identical element shapes and target key (if any).
- **Key-value repacking signals:**
  - `kv_pair_shape`: for `LIST<STRUCT>` whose struct has 2 fields (or 2 primary fields plus trivial XML/type metadata) matching key-value roles (`key`/`name`/`IdType`/`url`/`lang` + `value`/`#text`/`text`), measure `distinct_keys`, `max_duplicate_keys_per_row`, and `key_reuse_across_rows`.
- **Discriminator signals:**
  - `discriminator_column`: low-cardinality sibling column (`type`, `schema`, `kind`) that explains >= 90% of presence/absence of a sparse struct, sparse child array, or `VARIANT` key set.

### 5.4 Pure-Rust Scored Proposer (`crates/dovetail-core/src/unpick.rs`)

Matching `crates/dovetail-core/src/roles.rs`, the proposer is a pure Rust module taking `&[NestedColumnEvidence]` + table keys and returning deterministic, evidence-backed decisions with competing scores (never hidden heuristics).

Every nested column is scored against three actions (`ExtractTable`, `SimplifyOrRepack`, `KeepNested`), with **conservative bias**: `KeepNested` starts with a positive prior and wins all ties or marginal leads (requiring a clear score margin before `ExtractTable` is proposed, honouring "splitting too much is worse").

#### The Six v1 Operations

1. **Uncover centre of mass (Stage 1 -> recorded on the root dataset):** unwraps 1-row/wrapper payloads into the primary table, folding 1-row scalar header fields into a header `STRUCT`.
2. **Split hidden tables out (`ExtractTable`):**
   - **List of keys (Bridge):** `LIST<scalar>` (or mixed `JSON[]` of strings/1-key objects) whose non-null elements have high value overlap with a unique key column in the dataset (same or another table). Emits `(parent_key, item_key)` with a pointer to the parent and a pointer to the target table.
   - **List of multi-field records (Child Entity / Event / Bridge):** `LIST<STRUCT>` or `LIST<MAP>` (stepping transparently through XML `*List.*[]` containers) where non-null `len_max > 1` (or `len_p95 > 1`), the element is a substantial record (multiple fields or an inner identifier/key), and no keep-nested guard fires. Keyed by `(parent_key, inner_key)` when unique, or `(parent_key, position)` (1-based) when items have no natural key.
   - **Map or homogeneous struct with data values as keys (Child Entity / Snapshot):** `MAP(K, V)` or a homogeneous `STRUCT` whose field names are data values (for example `bottle.stable.files`, `local_patch_checksums`, `variations`, SEC EDGAR `facts.<taxonomy>.<concept>.units.<unit>[]`), excluding inverted indexes and small heterogeneous option bags. Unpivots keys into a value column (`platform`, `path`, `concept`, `unit`) alongside `parent_key`; irregular per-key value bags (such as `variations`'s `overrides`) remain a `MAP` column inside the extracted child table rather than exploding into sparse columns.
3. **Zip parallel aligned arrays (`ExtractTable`, kind `zipped`):** when two or more sibling lists (or lists inside one struct) match lengths row-for-row (Homebrew `conflicts_with` + `conflicts_with_reasons`, SQuAD `answers`, SEC EDGAR `filings.recent`), emit ONE child table using lockstep `unnest` rather than splitting them into separate tables.
4. **Combine identical sibling lists (`ExtractTable`, kind `combined_siblings`):** when multiple extracted child/bridge lists from the same parent table share identical element structure and target table (Homebrew's 10 dependency lists -> `formula_dependency` with `kind` and `spec`; `vulnerabilities.{open,patched}` -> `formula_vulnerability` with `status`; ClinicalTrials `primaryOutcomes`/`secondaryOutcomes`), propose ONE combined child table with a discriminator column naming the source list.
5. **Hold discriminated unions together (`KeepNested` as `VARIANT` + optional subtype `ExtractTable`):** keep polymorphic `VARIANT` payloads (GitHub Archive `payload`) and mutually exclusive sparse event structs (StatsBomb's 18 event structs) on the unified event table. When a single subtype inside a discriminated union contains a substantial child array (such as `PushEvent.commits[]`, `StatsBomb tactics.lineup[]`, `shot.freeze_frame[]`), propose extracting that child array scoped by `WHERE <discriminator> = ...` (or `WHERE <col> IS NOT NULL`).
6. **Simplify and repack in place (`SimplifyOrRepack`):**
   - **Unwrap 1-field and XML `#text` wrapper structs:** collapse `STRUCT(reference VARCHAR)` (`subject.reference`), `STRUCT(sha256 VARCHAR)` (`ruby_source_checksum`), and `STRUCT("#text" <T>, ...)` (`PMID`, `ArticleTitle`) cleanly without creating a table.
   - **Collapse schema-mandated singleton lists:** when a `LIST` has `len_max == 1` across every non-null row (FHIR `telecom[]`, `address[]`, `code.coding[]`; Overture `addresses[]`), keep it in place and optionally propose neatening to its element (`col[1]`) rather than splitting out a 1-to-1 child table.
   - **Repack `{key, value}` lists:** when a `LIST<STRUCT>` has key-value pair shape (`[{"key": "color", "value": "blue"}, {"key": "size", "value": "L"}]`, PubMed `ArticleId[]`, FHIR `extension[]`, OpenTelemetry `attributes[]`):
     - **Repack to `STRUCT`** when distinct keys are small and stable (e.g. <= 20 distinct keys, no duplicate keys within a row, keys repeat across rows) using `struct_pack(...)`, so FineType types each field independently and the grid stays neat.
     - **Repack to `MAP`** when keys are open-ended (> 20 distinct keys or high churn) using `map_from_entries(...)`, keeping schema stability without creating a noisy EAV child table.

#### Explicit Keep-Nested Guards (Never Auto-Split)

These conditions veto `ExtractTable` (scoring strongly for `KeepNested` or `SimplifyOrRepack` with a named reason):

- **Schema-mandated singleton lists:** `len_max <= 1` on non-null rows (FHIR `telecom[]`/`address[]`/`coding[]`, Overture `addresses[]`/`websites[]`).
- **Fixed-length numeric tuples / coordinates:** `LIST<DOUBLE|FLOAT|INTEGER>` with constant length 2 to 4 (StatsBomb `location`, USGS `coordinates`, Overture `between` ranges).
- **XML `#text` pseudo-structs:** any `STRUCT` carrying `#text` alongside XML attributes or inline markup tags (`PMID`, `ArticleTitle`, `AbstractText`).
- **Inverted-index maps:** `MAP(VARCHAR, BIGINT[])` or `MAP(VARCHAR, INTEGER[])` with high key cardinality (OpenAlex `abstract_inverted_index`).
- **High-cardinality denormalised code bags:** `LIST<scalar>` with no matching target table in the dataset (Homebrew `aliases`, `oldnames`, `executables`; OpenFDA `package_ndc[]`, `rxcui[]`; Overture `socials[]`).
- **Tiny non-pointing pairs and key-value bags:** 2-field `LIST<STRUCT>` with no target table overlap (Homebrew `formula_patch.resolves`, OpenTelemetry `attributes[]`, FHIR `extension[]`) -> routed to `KeepNested` or `SimplifyOrRepack`, never `ExtractTable`.
- **Fixed-field attribute structs and embedded dimension stubs:** non-homogeneous `STRUCT`s (`versions`, `urls`, `deprecate_args`, `actor`, `repo`, StatsBomb `STRUCT(id, name)` stubs) -> stay `STRUCT` (or unwrap if 1-field).

### 5.5 Downstream Composition, SQL Emission, and Model Surfaces

- **In-memory view materialisation during discovery:** once the proposer produces its landing, unpick, and simplification SQL, dovetail creates temporary views in its in-memory session (exactly as `crates/dovetail-core/src/combine.rs` evaluates combined datasets today) and runs the existing `relate`, `roles`, `combine`, and `folds` pipeline across the parent and extracted views. Extracted tables automatically get scored roles (`bridge`, `entity`, `event`, `snapshot`), keys, and joins to their parents and targets, and multi-file snapshots (like Homebrew `30d.json` + `90d.json`) flow directly into existing `combine.rs`!
- **Ossie projection (`crates/dovetail-core/src/ossie/`):**
  - Each proposed extracted table is written as a normal Ossie `Dataset` whose `source` is its self-contained DuckDB SQL query over the landed source table(s), with `MERIDIAN` extension keys on `DatasetMeta`:
    - `extracted_from`: `{dataset, column_path, kind}` (`envelope`, `list_of_keys`, `list_of_records`, `map_keys`, `homogeneous_struct`, `zipped_arrays`, `combined_siblings`, `subtype_array`)
    - `extraction_evidence`: list of plain-English evidence sentences
    - `extraction_scores`: `{extract, simplify, keep}`
    - `warnings`: optional list of full-pass drift warning strings
  - Each parent dataset carries `kept_nested` (list of `{column, kept_as, reason}`) and `simplified_columns` (list of `{column, action, sql, reason, warning?}` for unwraps, singleton collapses, and `{key, value}` repacks) on `DatasetMeta`, and its projected `source` excludes extracted columns while keeping kept and repacked ones.
  - Each kept or repacked nested `Field` carries optional `nested_types` (per-path FineType labels from `ft_detail`, omitted for plain scalars) on `FieldMeta`.
  - **Analyst overrides (`--base`) and full-pass verification (`--verify`):** `ModelMeta` gains `rejected_extractions: Vec<{dataset, column_path}>` (mirroring `rejected` for relationships). Unlike relationship `carry`, discovery reads `rejected_extractions` and any `decided_by: analyst` extracted datasets from `--base` **before** Stage 2 view materialisation: a rejected extraction is suppressed, its column stays in the parent dataset's projected `source` and `fields`, and its virtual joins are never emitted; an analyst-added `extracted_from` dataset is materialised as a view and included in `relate`/`roles`. On the full pass, extracted keys, singleton-list assumptions, and repacked `STRUCT` key-set stability are re-checked on every row; if a full scan discovers a list with `len_max > 1` or new `{key, value}` keys not seen in the sample, the full pass attaches a warning (`DatasetMeta.warnings` / `simplified_columns[].warning`) rather than rearranging the analyst's model.
- **CLI & DuckDB extension (`crates/dovetail` and `crates/dovetail-duckdb`):**
  - `dovetail survey <paths...>` emits Stage 1 landing SQL (centre-of-mass unwrapping, `map_inference_threshold`, `JSON -> VARIANT`, XML `read_xml`).
  - `dovetail relate` and `dovetail model` run Stage 2 nested proposals automatically whenever attached tables contain `STRUCT`, `LIST`, `MAP`, `JSON`, or `VARIANT` columns (with a `--no-unpick` escape hatch if an analyst wants flat measurement only). `dovetail_roles` already returns one row per dataset after combining; `dovetail_relate` and `dovetail_columns` return rows for the file's own tables only today. This changes what those two return for a database with nested columns: all three run over the proposed unpicked views, and `dovetail_columns` and `dovetail_relate` gain a `derived` BOOLEAN column, true on a row for a table dovetail proposes and false on a row for a table of the file, so a caller can tell them apart (and `dovetail relate`'s emitted SQL creates those views before constraints rather than emitting unrunnable `ALTER TABLE` DDL against virtual tables).
  - `dovetail-duckdb` adds one new table function, `dovetail_unpick(path)`, computed from `crates/dovetail-core/src/sql_tables.rs` (one row per nested column decision: `table_name`, `column_path`, `duckdb_type`, `action`, `proposed_table`, `kind`, `score`, `evidence`, `sql`, `typing`).

### 5.6 Evaluation Harness and Expanded Nested Corpus

1. **Nested eval scorer (`crates/dovetail-core/src/nested_eval.rs` + integration test):** scores dovetail's end-to-end proposals against `tests/role-corpus/nested/<set>.json` on five metrics:
   - **Tables precision & recall** (did dovetail find the expected extracted tables without hallucinating extra tables? Precision is weighted heavily to enforce "splitting too much is worse"),
   - **Kept-nested retention rate** (what fraction of `kept_nested` columns stayed nested rather than being over-split?),
   - **Key accuracy** (natural key vs `(parent, position)`),
   - **Pointer accuracy** (parent pointers and cross-table bridge targets),
   - **Downstream role & combination accuracy** (reusing `role_eval.rs`).
2. **Corpus expansion (before tuning thresholds):**
   - **Tier 1 (committed in repo, runs in CI):** a small nested `orders` fixture (`orders`, `customers`, `products` with `line_items[]`, kept `shipping_address` struct, kept `tags` list, kept/repackable `attributes[{key, value}]`, and a length-1 `billing_contacts[]` trap).
   - **Tier 2 (fetched real datasets beside `brewtrend`):** add 5 to 6 curated real sets from our empirical sweep: **Overture Maps Places** (Parquet keep-nested stress test), **SMART-on-FHIR Bulk** (multi-file singleton-list anti-over-splitting + nested `subject.reference`), **GitHub Archive** (`VARIANT` discriminated event stream + `PushEvent.commits[]`), **OpenFDA FAERS** (`{meta, results}` envelope + `patient.drug[]`/`reaction[]` + `package_ndc[]` bag trap), **SEC EDGAR Company Facts** (deep `map_inference_threshold` map-of-maps), and **PubMed or Discogs XML** (`webbed` `#text` and `*List.*[]` wrappers). Every new answer key is reviewed by the author before any scoring weights are tuned.

---

## 6. Calls Made on the Author's Behalf

The following design choices were filled in to make the spec self-contained; flag any you want changed:

1. **Repack `STRUCT` vs `MAP` threshold starting point:** default to `STRUCT` when a `{key, value}` list has <= 20 distinct keys, no duplicate keys within a row, and keys repeat across rows; otherwise `MAP`. (Tunable once the expanded nested corpus keys are reviewed.)
2. **Escape hatch flag:** `dovetail model` and `dovetail relate` run Stage 2 unpicking by default on tables containing nested columns, with `--no-unpick` available to disable it.
3. **Header metadata folding on unwrapped envelopes:** single-row outer metadata fields (like `meta` in OpenFDA/OpenAlex or header fields in `30d.json`) fold onto rows as one named `STRUCT` column rather than being dropped or flattened into top-level scalars.
4. **Full-pass stability on repacked `STRUCT`s:** if a sample pass repacked a `{key, value}` list into a `STRUCT` and the full pass finds additional keys beyond the sampled set, the full pass adds a warning (`DatasetMeta.warnings` / `simplified_columns[].warning`, suggesting `MAP`) rather than mutating the analyst's schema underneath them, matching the existing full-pass "weaken, never rearrange" contract.
5. **Single new DuckDB extension table function (`dovetail_unpick`) and virtual-view parity:** `dovetail_unpick(path)` surfaces all `ExtractTable`, `SimplifyOrRepack`, and `KeepNested` calls with their SQL and evidence in one function, while `dovetail_roles`, `dovetail_relate`, and `dovetail_columns` include the proposed unpicked views (new for the last two, which mark those rows `derived`), with `--no-unpick` on the CLI to measure physical tables only.
6. **Ossie `--base` wire keys for unpick overrides and nested leaf types:** `ModelMeta.rejected_extractions` (`[{dataset, column_path}]`) and `decided_by: analyst` extracted datasets are read **before** Stage 2 view materialisation so rejecting an extraction keeps its column in the parent dataset cleanly; kept and repacked nested leaf FineType profiles sit in `FieldMeta.nested_types`.

7. **XML is held for a ruling.** Reading `.xml` through `webbed` waits on the author choosing between a pinned extension file and a recorded exception to the parity and provenance commitments; until then survey proposes rather than emits for `.xml`.
8. **Nested leaves are floor-typed until FineType's nested release.** dovetail does not parse a nested `ft_detail` tree in this build, because no released extension produces one to test against; the capability probe is built so the pin move switches it on.
9. **Tier 2 corpus follows.** The six real nested sets and their answer keys are separate work, since each key needs the author's review before any weight is tuned. This build ships the committed `orders` fixture, scored exactly in CI, and a recorded brewtrend baseline with untuned weights.

---

## 7. Left to the Builder

The builder owns these details during planning and implementation without coming back to the author:

- Exact Rust module breakdown inside `crates/dovetail-core/src/` (e.g. `landing.rs`, `nested_evidence.rs`, `unpick.rs`, `nested_eval.rs`) and helper types.
- Initial numeric weights and score-margin constants in `unpick.rs` (must be named constants at the top of the module, unit-tested on hand-built evidence rows, and tuned only after answer keys are reviewed).
- Exact DuckDB SQL templates and identifier quoting details for `unnest`, `map_entries`, `UNPIVOT`, `list_zip`, `struct_pack`, `map_from_entries`, and `UNION ALL BY NAME`.
- Exact JSON wire format returned by FineType's nested `ft_profile` / `ft_detail` over `ANY` (as long as it carries per-path FineType label, confidence, DuckDB type, sample count, and container kind cleanly, and `dovetail-core/src/finetype_ext.rs` parses both nested and legacy scalar outputs).
- Exact fetch commands and bounded-slice definitions in `scripts/fetch-role-corpus.sh` for the expanded Tier-2 nested corpus sets.
- Splitting the implementation into clean staged pull requests across `dovetail` and `finetype` (dovetail's Stage 1 + Stage 2 + floor fallback can land and be scored without blocking on FineType's v2 C-API release).
