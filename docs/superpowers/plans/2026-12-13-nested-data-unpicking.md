# Nested Data Unpicking Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** dovetail lands nested files as rows, proposes which nested columns hide tables, which neaten in place and which stay nested, and runs its existing roles, joins, folds and combinations over the result, scored against nested answer keys.

**Architecture:** Unpicking is a rewrite of the session's `src` catalogue. A session is built as today; `unpick::apply` measures each nested column in DuckDB (`memory.nested_evidence`), a pure-Rust proposer scores three actions per column, and each accepted proposal becomes a view in `src` (parents lose their extracted columns, children appear as tables). `run_parts`, `run_roles`, `project` and the SQL table functions then run unchanged over `src`, so a database with no nested column behaves exactly as before. Stage 1 (landing) is a bounded DuckDB probe in `survey` that emits the load SQL.

**Tech Stack:** Rust 1.94, DuckDB 2.0.1 through `duckdb = "=1.20001.0"`, serde, the existing `evidence`/`relate`/`roles`/`combine`/`ossie` modules.

**Spec:** `docs/superpowers/specs/2026-12-09-nested-data-unpicking-design.md`. Executors read both. This plan covers dovetail's half; FineType's in-place nested typing is planned in FineType's repo.

## Global Constraints

- All reading and shredding runs in DuckDB SQL. No JSON or XML parser in Rust.
- `KeepNested` wins every tie and every marginal lead. Weights and margins are named `pub const`s at the top of `unpick.rs`, unit-tested on hand-built evidence rows, and are not tuned against brewtrend in this build.
- A database with no `STRUCT`, `LIST`, `MAP`, `JSON` or `VARIANT` column produces byte-identical output to `main` from every command and golden file, and from every table function but for the new `derived` column on `dovetail_columns` and `dovetail_relate`, false on every row.
- Every emitted SQL statement runs in the bundled DuckDB 2.0.1 and keeps row lineage: the parent's key, or the parent's key plus a 1-based `position`.
- Discovery never installs a DuckDB extension. Task 2 compiles `json` and `parquet` into the bundled engine (today it has neither, and `nested_corpus.rs` installs `json`). `.xml` routes to `SuggestConfirm`.
- Deterministic output: no `HashMap` on an order-bearing path; decisions sort by `(table, column_path)`.
- An error is never reported as empty state: a failed measurement is an `EvidenceError`, not zero rows.
- No test skips silently in CI. A test that needs fetched data says so on stderr and is named in the plan as local-only; everything else runs in `cargo test --workspace`.
- New prose calls the person using dovetail an explorer. The wire value `decided_by: analyst` and the `DecidedBy::Analyst` variant are unchanged.
- This is a public repo: no planning ids, private repo names or local paths in code, commits, docs or PR text. A commit message names no other company's product as the one this follows.
- British English. No em dashes. Markdown paragraphs on one line.
- Quote identifiers with `relate::quote`; quote string literals by doubling `'`.

## Review Focus

1. **An identifier needing quotes** (`"from"`, `"#text"`, a field with a space or a `"`): every emitted statement still runs. Test in Task 5.
2. **A nested column that is NULL or empty on every sampled row:** it is kept nested with the reason "no populated rows", never extracted, and nothing divides by zero. Tests in Tasks 3 and 4.
3. **A parent table with no unique key:** children are keyed by a synthetic `parent_row` (the parent's row number, added to the parent view) rather than dropped or joined on a repeating column. Test in Task 6.
4. **A proposed table's name that a table already has:** the proposal takes a `_2` suffix; it never hides or replaces the explorer's table. Test in Task 6.
5. **A struct with over a thousand fields, or a parent with dozens of sibling lists:** measurement stays bounded (`NESTED_MAX_FIELDS`, `PARALLEL_MAX_SIBLINGS`) and returns a `KeepNested` decision with the bound as its reason; a very long list is measured on a sample of its elements and decided as any other. Test in Task 3.

## File Structure

| File | Responsibility |
|---|---|
| `crates/dovetail-core/src/nested_type.rs` (new) | Parse a DuckDB type string into a tree; enumerate the nested paths of a column. Pure. |
| `crates/dovetail-core/src/nested_evidence.rs` (new) | Measure each nested path in DuckDB; write `memory.nested_evidence`. |
| `crates/dovetail-core/src/unpick.rs` (new) | The pure scored proposer: constants, `Decision`, `propose`. |
| `crates/dovetail-core/src/unpick_sql.rs` (new) | SQL for each extraction and simplification kind, over a named base relation. |
| `crates/dovetail-core/src/unpick_run.rs` (new) | `apply`: evidence, proposals, views in `src`, the `UnpickRun` record. |
| `crates/dovetail-core/src/landing.rs` (new) | Stage 1: the bounded probe and the landing SQL. |
| `crates/dovetail-core/src/nested_eval.rs` (new) | Score an `UnpickRun` and its `RoleModel` against a nested answer key. |
| `crates/dovetail-core/src/nested_key.rs` | Gains `unpicks`, `simplified`, `KeptAs::Variant`. |
| `crates/dovetail-core/src/evidence.rs` | `Session` gains derived relations and `attach_unpicked`. |
| `crates/dovetail-core/src/{roles,relate,sql_tables,survey,emit}.rs`, `ossie/*`, `crates/dovetail/src/lib.rs`, `crates/dovetail-duckdb/src/lib.rs` | Surfaces. |
| `tests/role-fixtures/nested-orders/{build.sql,answer.sql,answer-key.json}` (new) | The Tier 1 fixture. |
| `tests/fixtures/nested/*` (new) | Small landing inputs. |

Task order: 1 to 11 in sequence. What each needs: 3 needs 1 and 2; 4 needs 3; 5 needs 4; 6 needs 3, 4 and 5; 7 needs 2 and 6; 8, 9 and 10 each need 6; 9 follows 8 because both edit `crates/dovetail/src/lib.rs` and the changelog; 11 needs 7 and 10.

---

### Task 1: Nested type tree

**Files:** Create `crates/dovetail-core/src/nested_type.rs`; modify `crates/dovetail-core/src/lib.rs` (`pub mod nested_type;`).

**Interfaces — Produces:**

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestedType {
    Scalar(String),                       // the type as DuckDB writes it, e.g. "VARCHAR", "DECIMAL(18,3)", "GEOMETRY('OGC:CRS84')", "\"NULL\""
    Struct(Vec<(String, NestedType)>),    // field names unquoted
    List(Box<NestedType>),                // T[]
    Array(Box<NestedType>, usize),        // T[n]
    Map(Box<NestedType>, Box<NestedType>),
    Union(Vec<(String, NestedType)>),
    Json,
    Variant,
}
pub fn parse_type(duckdb_type: &str) -> Result<NestedType, String>;
impl NestedType {
    pub fn is_nested(&self) -> bool;      // everything but Scalar
    pub fn to_sql(&self) -> String;       // valid DuckDB SQL that parses back to the same tree; field names always quoted
}
/// One nested place in a column: the column itself, and each nested member reached through
/// STRUCT fields only (never through a list or map), to `max_depth` struct levels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestedPath { pub path: Vec<String>, pub ty: NestedType }
pub fn nested_paths(column: &str, ty: &NestedType, max_depth: usize) -> Vec<NestedPath>;
pub fn path_sql(path: &[String]) -> String;      // "a"."b"."c"
pub fn path_text(path: &[String]) -> String;     // a.b.c, the form `column_path` takes everywhere
```

- [ ] **Step 1: Write the failing tests** in `nested_type.rs`'s `tests` module:

```rust
#[test]
fn parses_what_duckdb_describes() {
    use NestedType::*;
    let s = |t: &str| Scalar(t.to_string());
    assert_eq!(parse_type("STRUCT(sku VARCHAR, qty INTEGER)[]").unwrap(),
        List(Box::new(Struct(vec![("sku".into(), s("VARCHAR")), ("qty".into(), s("INTEGER"))]))));
    assert_eq!(parse_type("STRUCT(\"key\" VARCHAR, \"#text\" DECIMAL(18,3), \"a \"\"b\" JSON)").unwrap(),
        Struct(vec![("key".into(), s("VARCHAR")), ("#text".into(), s("DECIMAL(18,3)")), ("a \"b".into(), Json)]));
    assert_eq!(parse_type("MAP(VARCHAR, BIGINT[])").unwrap(),
        Map(Box::new(s("VARCHAR")), Box::new(List(Box::new(s("BIGINT"))))));
    assert_eq!(parse_type("DOUBLE[3]").unwrap(), Array(Box::new(s("DOUBLE")), 3));
    assert_eq!(parse_type("VARIANT").unwrap(), Variant);
    assert_eq!(parse_type("GEOMETRY('OGC:CRS84')").unwrap(), s("GEOMETRY('OGC:CRS84')"));
    assert_eq!(parse_type("\"NULL\"").unwrap(), s("\"NULL\""));
    assert!(parse_type("STRUCT(a VARCHAR").is_err());
}
#[test]
fn round_trips() { /* for each string above that parses: parse_type(&parse_type(s).unwrap().to_sql()) == parse_type(s) */ }
#[test]
fn paths_stop_at_lists_and_maps() {
    let ty = parse_type("STRUCT(stable STRUCT(files STRUCT(a VARCHAR, b VARCHAR), rebuild INTEGER), tags VARCHAR[])").unwrap();
    let got: Vec<String> = nested_paths("bottle", &ty, 4).iter().map(|p| path_text(&p.path)).collect();
    assert_eq!(got, ["bottle", "bottle.stable", "bottle.stable.files", "bottle.tags"]);
    assert_eq!(nested_paths("bottle", &ty, 1).len(), 3); // bottle, bottle.stable, bottle.tags
    assert_eq!(path_sql(&["a".into(), "#text".into()]), "\"a\".\"#text\"");
}
```

A fourth test, `parses_every_type_the_engine_prints`, opens an in-memory DuckDB, runs `SELECT typeof(x)` over a `UNION`, an `ARRAY`, a nested `MAP(VARCHAR, STRUCT(...)[])`, a `TIMESTAMP WITH TIME ZONE` and a `DECIMAL`, and asserts each parses and round-trips.

- [ ] **Step 2:** Run `cargo test -p dovetail-core --no-default-features nested_type`. Expected: fails to compile, `nested_type` not found.
- [ ] **Step 3:** Implement. A recursive-descent parser over the string: a quoted identifier doubles `"`; a scalar is everything up to the next top-level `,` `)` or `[`, parentheses inside it balanced.
- [ ] **Step 4:** Run the same command. Expected: 4 passed.
- [ ] **Step 5:** `cargo fmt --all && cargo clippy -p dovetail-core --all-targets --no-default-features -- -D warnings`, then commit `Parse DuckDB's nested type strings into a tree`.

---

### Task 2: The orders fixture and the nested key's machine-readable parts

**Files:** Modify `crates/dovetail-core/Cargo.toml` and `crates/dovetail/Cargo.toml` (the bundled `duckdb` spec gains `"json", "parquet"`), `crates/dovetail-core/src/nested_key.rs`, `tests/role-corpus/nested/brewtrend.json`, `crates/dovetail-core/tests/nested_corpus.rs`. Create `tests/role-fixtures/nested-orders/{build.sql,answer.sql,answer-key.json}`, `crates/dovetail-core/tests/nested_fixture.rs`.

**Interfaces — Produces** (in `nested_key.rs`):

```rust
/// Where a table's rows are unpicked from, for a scorer: the landed table and the column paths.
/// An empty `paths` is the landed table itself.
pub struct Unpicks { pub table: String, #[serde(default)] pub paths: Vec<String> }
pub struct NestedTable { /* existing fields */ #[serde(default)] pub unpicks: Option<Unpicks> }
pub enum KeptAs { Struct, List, Map, Variant }
/// A column neatened in place. `action` is one of unwrap_struct, unwrap_text, collapse_singleton, repack_struct, repack_map.
pub struct Simplified { pub table: String, pub column: String, pub action: String }
pub struct NestedKey { /* existing */ #[serde(default)] pub simplified: Vec<Simplified> }
```

`consistency_problems` gains: an `unpicks.table` that is neither a table of the key nor, for a root, equal to the table's own landed name is a problem; a `simplified.table` not in the key is a problem.

The fixture. `build.sql` creates what an explorer would have loaded, with `struct_pack`, list and map literals (no file reads): `customers(customer_id, name, email)` 40 rows; `products(sku, title, price)` 25 rows; `orders` 200 rows with `order_id`, `customer_id`, `placed_at`, `line_items STRUCT(sku VARCHAR, qty INTEGER, unit_price DECIMAL(9,2))[]` (1 to 5 per order, `sku` drawn from `products`), `shipping_address STRUCT(street VARCHAR, city VARCHAR, postcode VARCHAR)`, `tags VARCHAR[]` (0 to 3 free words, no table), `attributes STRUCT("key" VARCHAR, "value" VARCHAR)[]` (keys from the six `colour, size, gift, channel, promo, source`, never repeated within a row), `billing_contacts STRUCT("name" VARCHAR, email VARCHAR)[]` (always exactly one), `related_skus VARCHAR[]` (0 to 3, every value a `products.sku`), `note STRUCT("#text" VARCHAR, lang VARCHAR)`. Rows are generated with `range()` and `hash()` arithmetic so the build is deterministic. `answer.sql` builds the answer's tables from those. `answer-key.json`:

| Table | Role | Key | Points at | `unpicks` |
|---|---|---|---|---|
| `customers` | entity | `customer_id` | | `{table: customers}` |
| `products` | entity | `sku` | | `{table: products}` |
| `orders` | event | `order_id` | `customer_id → customers` | `{table: orders}` |
| `orders_line_items` | bridge | `order_id, position` | `order_id → orders`, `sku → products` | `{table: orders, paths: [line_items]}` |
| `orders_related_skus` | bridge | `order_id, related_sku` | `order_id → orders`, `related_sku → products` | `{table: orders, paths: [related_skus]}` |

`kept_nested`: `orders.shipping_address` struct, `orders.tags` list. `simplified`: `orders.attributes` `repack_struct`, `orders.billing_contacts` `collapse_singleton`, `orders.note` `unwrap_text`.

brewtrend.json gains `unpicks` on all 22 tables, read off each table's existing `path` and `from`. Landed table names are `formula`, `cask`, `formula_30d`, `formula_90d`, `cask_30d`, `cask_90d`. For example `formula_patch` → `{table: formula, paths: [patches]}`; `formula_dependency` → `{table: formula, paths: [dependencies, build_dependencies, test_dependencies, no_linkage_dependencies, recommended_dependencies, optional_dependencies, head_dependencies.dependencies, head_dependencies.build_dependencies, head_dependencies.test_dependencies, head_dependencies.no_linkage_dependencies]}`; `bottle_file` → `{table: formula, paths: [bottle.stable.files]}`; `formula_uses_from_macos` → `[uses_from_macos, uses_from_macos_bounds]`; `formula_vulnerability` → `[vulnerabilities.open, vulnerabilities.patched]`; `formula_install` → `{table: formula_install, paths: [formulae]}` (the combination of the two landed files). No existing claim in the key changes.

- [ ] **Step 1:** Write `nested_fixture.rs`: `the_orders_key_is_consistent` (as `nested_keys_are_consistent`, over the fixture) and `the_orders_key_holds_on_its_data` (run `build.sql` then `answer.sql` in an in-memory DuckDB; assert the answer builds exactly the key's tables, each key unique and filled, each pointer finds its parent on 100% of rows, each kept and simplified column exists). Add to `nested_corpus.rs`'s `nested_keys_are_consistent` an assertion that every brewtrend table has `unpicks`. Add a `nested_key` unit test that a key with `unpicks.table: "ghost"` reports `` `child` unpicks `ghost`, not a table of the key ``.
- [ ] **Step 2:** Run `cargo test -p dovetail-core --no-default-features --test nested_fixture --test nested_corpus`. Expected: FAIL, missing files and fields.
- [ ] **Step 3:** Add the features, the key fields, the three fixture files and brewtrend's `unpicks`. Move the shared key checks out of `nested_corpus.rs` into `crates/dovetail-core/tests/common/` so both tests call one function. Drop `INSTALL json; LOAD json;` from `nested_corpus.rs`, since the engine now has it.
- [ ] **Step 4:** Run the same command, then `cargo test -p dovetail-core --no-default-features nested_key`. Expected: all pass; `nested_keys_hold_on_the_data` prints its skip line (local-only).
- [ ] **Step 5:** Commit `Add a nested orders fixture and name where each answer table is unpicked from`.

---

### Task 3: Nested evidence

**Files:** Create `crates/dovetail-core/src/nested_evidence.rs`, `crates/dovetail-core/tests/nested_evidence.rs`; modify `lib.rs`.

**Interfaces — Consumes:** `nested_type::{parse_type, nested_paths, path_sql, path_text, NestedType}`, `evidence::{Session, list_columns, SESSION_PREFIX, EvidenceError}`, `typing::deterministic_semantic_type`.

**Produces:**

```rust
pub const NESTED_MAX_DEPTH: usize = 4;        // struct levels walked below a column
pub const NESTED_MAX_FIELDS: usize = 1000;    // a wider struct is measured as a whole, not per field
pub const ELEMENT_SAMPLE: u64 = 100_000;      // elements read per path for overlap and distinct counts
pub const PARALLEL_MIN_AGREEMENT: f64 = 0.98; // spec 5.3
pub const DISCRIMINATOR_MIN_EXPLAINED: f64 = 0.90;
pub const DISCRIMINATOR_MAX_DISTINCT: i64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape { Struct, TextStruct, ListScalar, ListStruct, ListMap, ListJson, ListList, Map, Json, Variant, Union }
impl Shape { pub fn as_str(self) -> &'static str; }  // snake_case of the variant

#[derive(Debug, Clone, PartialEq)]
pub struct Lengths { pub min: i64, pub median: f64, pub p95: f64, pub max: i64,
                     pub total_elements: i64, pub distinct_elements: Option<i64>, pub fixed: Option<i64> }
#[derive(Debug, Clone, PartialEq)]
pub struct KeyOverlap { pub table: String, pub column: String,
                        pub matched: i64, pub distinct: i64, pub overlap: f64, pub types_agree: bool }
#[derive(Debug, Clone, PartialEq)]
pub struct InnerId { pub field: String, pub unique_overall: bool, pub unique_in_parent: bool, pub points_at: Option<KeyOverlap> }
#[derive(Debug, Clone, PartialEq)]
pub struct KeyValue { pub key_field: String, pub value_field: String,
                      pub distinct_keys: i64, pub max_duplicate_keys_per_row: i64, pub key_reuse: f64 }
#[derive(Debug, Clone, PartialEq)]
pub struct Discriminator { pub column: String, pub explained: f64 }

#[derive(Debug, Clone, PartialEq)]
pub struct NestedColumnEvidence {
    pub table: String,
    pub column_path: String,              // path_text
    pub duckdb_type: String,
    pub shape: Shape,
    pub rows: i64,
    pub non_null_rows: i64,               // non-null, and for a list or map non-empty
    pub lengths: Option<Lengths>,         // lists, arrays and maps
    pub element_type: Option<String>,     // a list's element, a map's value
    pub key_type: Option<String>,         // a map's key
    pub fields: Vec<(String, String)>,    // a struct's, or a list element struct's, (name, type)
    pub all_fields_same_type: bool,
    pub field_names_look_like_values: bool,
    pub key_overlaps: Vec<KeyOverlap>,    // best first; scalar lists, JSON lists, map keys
    pub inner_ids: Vec<InnerId>,          // list of structs
    pub parallel_group: Vec<String>,      // sibling paths whose lengths agree, self included, sorted; empty when alone
    pub sibling_group: Vec<String>,       // sibling lists of one element type and target, self included, sorted
    pub key_value: Option<KeyValue>,
    pub discriminator: Option<Discriminator>,
    pub bounded: Option<String>,          // why measurement stopped short, when it did
}
/// A table's candidate key: one scalar column, filled and distinct on every row measured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableKey { pub table: String, pub column: String, pub duckdb_type: String }

pub fn table_keys(s: &Session) -> Result<Vec<TableKey>, EvidenceError>;
/// Measure every nested path of every table of `src`, sorted by (table, column_path), and
/// write the rows to `memory.nested_evidence`. Empty when `src` has no nested column.
pub fn nested_evidence(s: &Session, keys: &[TableKey]) -> Result<Vec<NestedColumnEvidence>, EvidenceError>;
```

Rules the signature does not settle:
- `field_names_look_like_values` is true for a struct when `all_fields_same_type`, it has at least 3 fields, and its fields' type is itself nested or the floor types the field names (`deterministic_semantic_type` over the names) as anything but plain text; and for every `Map`.
- `key_overlaps` reads at most `ELEMENT_SAMPLE` distinct elements and compares them with each `TableKey` of an agreeing type family (text with text, integer with integer), the element's own table included. `overlap = matched / distinct`. A `JSON[]` element is read as its string when `json_type` is `VARCHAR`, else as its first key (`json_keys(x)[1]`).
- `parallel_group` compares `len()` row by row among list siblings under one parent path, both non-null.
- `key_value` is set when a list's element struct has exactly two fields, or two plus fields named `type`/`lang`, and one is named `key`, `name`, `IdType`, `url` or `lang` and the other `value`, `#text` or `text`, case ignored. `key_reuse` is the share of distinct keys seen on more than one row.
- `discriminator` looks for a sibling scalar column with at most `DISCRIMINATOR_MAX_DISTINCT` values; `explained` is the share of rows where the path's null-or-not equals the majority null-or-not of the row's discriminator value. Set only at or above `DISCRIMINATOR_MIN_EXPLAINED`, and only when the path is null on at least 20% of rows.
- Only a struct of more than `NESTED_MAX_FIELDS` fields, or a parent with more than `PARALLEL_MAX_SIBLINGS` sibling lists, sets `bounded`. A path whose `total_elements` exceeds `ELEMENT_SAMPLE` is not bounded: its elements are sampled with `USING SAMPLE reservoir(... ROWS) REPEATABLE (42)` under `with_one_thread`, and it is decided as any other.

- [ ] **Step 1:** Write `tests/nested_evidence.rs`. Each test builds a session with `Session::from_sql(sql, TypingRequest::Floor)`.

```rust
#[test] fn orders_fixture_measures_as_expected() {
    // from tests/role-fixtures/nested-orders/build.sql
    let ev = by_path(&run(FIXTURE));
    let li = &ev["orders.line_items"];
    assert_eq!(li.shape, Shape::ListStruct);
    assert_eq!((li.lengths.as_ref().unwrap().min, li.lengths.as_ref().unwrap().max), (1, 5));
    assert!(li.inner_ids.iter().any(|i| i.field == "sku" && i.points_at.as_ref().is_some_and(|k| k.table == "products" && k.overlap == 1.0)));
    let rs = &ev["orders.related_skus"];
    assert_eq!(rs.shape, Shape::ListScalar);
    assert_eq!(rs.key_overlaps[0].table, "products"); assert_eq!(rs.key_overlaps[0].overlap, 1.0);
    assert!(ev["orders.tags"].key_overlaps.iter().all(|k| k.overlap < 0.5));
    assert_eq!(ev["orders.billing_contacts"].lengths.as_ref().unwrap().fixed, Some(1));
    let kv = ev["orders.attributes"].key_value.as_ref().unwrap();
    assert_eq!((kv.distinct_keys, kv.max_duplicate_keys_per_row), (6, 1)); assert!(kv.key_reuse > 0.9);
    assert_eq!(ev["orders.note"].shape, Shape::TextStruct);
    assert_eq!(ev["orders.shipping_address"].shape, Shape::Struct);
    assert!(!ev["orders.shipping_address"].field_names_look_like_values);
}
#[test] fn struct_fields_that_are_values_and_maps() { /* STRUCT(arm64 STRUCT(url VARCHAR), x86 STRUCT(url VARCHAR), linux STRUCT(url VARCHAR)) -> all_fields_same_type && field_names_look_like_values; STRUCT(stable VARCHAR, head VARCHAR, bottle BOOLEAN) -> neither; MAP(VARCHAR, VARCHAR) -> Shape::Map, key_type Some("VARCHAR") */ }
#[test] fn parallel_and_sibling_lists() { /* names VARCHAR[], reasons VARCHAR[] same length every row -> each parallel_group == ["t.names","t.reasons"]; a third list of other lengths is in neither. deps VARCHAR[] and build_deps VARCHAR[] both overlapping t.name -> sibling_group of both */ }
#[test] fn a_discriminator_explains_a_sparse_struct() { /* kind in ('a','b'), shot STRUCT non-null iff kind='a' -> discriminator column "kind", explained 1.0 */ }
#[test] fn all_null_and_empty_columns_measure_without_error() { /* a STRUCT column all NULL, a list column all [] -> non_null_rows 0, lengths None or total_elements 0, no error */ }
#[test] fn a_wide_struct_is_bounded() { /* build a STRUCT with NESTED_MAX_FIELDS + 1 fields via struct_pack over range -> one row for the column, bounded is Some, no per-field rows */ }
#[test] fn a_flat_database_measures_nothing() { /* the retail fixture's build.sql -> nested_evidence(...) is empty and memory.nested_evidence has 0 rows */ }
#[test] fn evidence_is_written_to_duckdb() { /* count(*) FROM memory.nested_evidence equals the returned length; column names match the struct's fields */ }
```

- [ ] **Step 2:** Run `cargo test -p dovetail-core --no-default-features --test nested_evidence`. Expected: fails to compile.
- [ ] **Step 3:** Implement. One measuring query per table for lengths and counts (as `counts_sql` does), then one per path for overlaps and inner ids. Follow `evidence.rs`'s `write_column_evidence` for the `memory.nested_evidence` table.
- [ ] **Step 4:** Run the same command. Expected: 8 passed.
- [ ] **Step 5:** fmt, clippy, commit `Measure nested columns in DuckDB`.

---

### Task 4: The scored proposer

**Files:** Create `crates/dovetail-core/src/unpick.rs`; modify `lib.rs`.

**Interfaces — Consumes:** `nested_evidence::{NestedColumnEvidence, Shape, TableKey, ...}`, `nested_key::KeptAs`.

**Produces:**

```rust
pub const KEEP_PRIOR: f64 = 0.35;             // what KeepNested starts with
pub const EXTRACT_MARGIN: f64 = 0.20;         // extract must lead both others by this
pub const SIMPLIFY_MARGIN: f64 = 0.10;        // simplify must lead keep by this
pub const KEY_OVERLAP_MIN: f64 = 0.80;        // a list's elements are another table's keys
pub const REPACK_STRUCT_MAX_KEYS: i64 = 20;   // spec 6.1
pub const TUPLE_MAX_LEN: i64 = 4;             // fixed-length numeric lists up to this are tuples
pub const INVERTED_INDEX_MIN_KEYS: i64 = 100;
// weights, each a pub const with a doc line: EXTRACT_KEYS, EXTRACT_RECORDS, EXTRACT_INNER_ID,
// EXTRACT_MULTIPLE, EXTRACT_VALUE_NAMES, EXTRACT_PARALLEL (lists that zip), SIMPLIFY_WRAPPER, SIMPLIFY_SINGLETON, SIMPLIFY_KEY_VALUE,
// KEEP_GUARD (added to keep when a guard fires; large enough that no extract score beats it)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action { ExtractTable, SimplifyOrRepack, KeepNested }
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExtractKind { Envelope, ListOfKeys, ListOfRecords, MapKeys, HomogeneousStruct, ZippedArrays, CombinedSiblings, SubtypeArray }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimplifyKind { UnwrapStruct, UnwrapText, CollapseSingleton, RepackStruct, RepackMap }
// each of the three has as_str() -> the snake_case wire name

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scores { pub extract: f64, pub simplify: f64, pub keep: f64 }

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Target {
    pub column: String,                   // the extracted table's column that points
    pub table: String,                    // the table it points at
    pub key: String,                      // that table's key column
}
#[derive(Debug, Clone, PartialEq)]
pub struct Extraction {
    pub name: String,                     // the proposed table, before collision renaming
    pub kind: ExtractKind,
    pub parent: String,
    pub paths: Vec<String>,               // every column_path it consumes, sorted
    pub key: Vec<String>,                 // parent pointer column(s), then the item key or "position"
    pub parent_key: Vec<String>,          // the parent's own key column(s) the pointer reads; empty for parent_row
    pub targets: Vec<Target>,             // every pointing column, sorted by column: a list of keys' item,
                                          // a list of records' pointing fields, every member's when zipped or combined
    pub item_column: Option<String>,      // the name the item takes: the singular of the path's last segment
    pub source_column: Option<String>,    // combined siblings: the column naming the source list
    pub filter: Option<String>,           // subtype arrays: the discriminator column
}
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub table: String, pub column_path: String, pub duckdb_type: String,
    pub action: Action,
    pub extraction: Option<Extraction>,   // shared by every path the extraction consumes
    pub simplify: Option<SimplifyKind>,
    pub kept_as: Option<KeptAs>,
    pub scores: Scores,
    pub evidence: Vec<String>,            // plain-English sentences, the deciding one first
    pub guard: Option<&'static str>,      // the keep-nested guard that fired
}
/// One decision per evidence row, sorted by (table, column_path). `rejected` names
/// (table, column_path) pairs the explorer has refused: each is kept, its evidence saying so.
pub fn propose(evidence: &[NestedColumnEvidence], keys: &[TableKey], rejected: &[(String, String)]) -> Vec<Decision>;
pub fn singular(word: &str) -> String;    // dependencies -> dependency, files -> file, line_items -> line_item
pub fn pointer_name(parent: &str, key: &str) -> String; // orders.order_id -> order_id, orders.id -> order_id, issues.number -> issue_number
```

Rules:
- Names: `<parent>_<last segment>` for a single path (`orders_line_items`); for combined siblings, `<parent>_<the segments' longest common suffix word, singular>` or `<parent>_<parent path's last segment, singular>` when the lists share a struct (`formula_vulnerability`). The scorer matches by `unpicks`, never by name.
- Guards, each setting `guard` to its name and adding `KEEP_GUARD`: `no_populated_rows`, `bounded`, `singleton_list` (`lengths.max <= 1`; scores simplify `CollapseSingleton` instead when the element is a struct), `numeric_tuple` (list or array of a numeric type, `fixed` in `2..=TUPLE_MAX_LEN`), `text_struct` (scores simplify `UnwrapText`), `inverted_index` (map to an integer list with `distinct_elements >= INVERTED_INDEX_MIN_KEYS`), `code_bag` (scalar list, best overlap below `KEY_OVERLAP_MIN`), `small_pair` (key-value shaped or two-field list of structs with no inner id pointing at a table; scores simplify by the repack rule), `attribute_struct` (a struct that is not `field_names_look_like_values`; a one-field struct scores simplify `UnwrapStruct`), `discriminated_union` (`Variant`, or a struct with a discriminator and no list beneath it), `rejected`.
- Repack: `RepackStruct` when `distinct_keys <= REPACK_STRUCT_MAX_KEYS`, `max_duplicate_keys_per_row <= 1` and `key_reuse >= 0.5`; else `RepackMap`.
- A parallel group zips into one `ZippedArrays` extraction when one member makes a table alone (a list of keys or of records clearing its margin), or when the group has at least two lists, a 95th-percentile length above one, and is not all fixed-length tuples of at most `TUPLE_MAX_LEN`. Members that zip shed the `code_bag` guard and gain `EXTRACT_PARALLEL` (and `EXTRACT_MULTIPLE` where absent); a `SubtypeArray` never zips. A zipped table is keyed `[parent key..., "position"]` and keeps every member's targets. A sibling group of two or more `ListOfKeys` or `ListOfRecords` extractions becomes one `CombinedSiblings` with `source_column: Some("kind")`, keeping every member's targets. Zipping is decided before combining.
- A list of records under a path with a discriminator becomes `SubtypeArray` with `filter` set.
- A list of records scores `EXTRACT_RECORDS` when its element has two or more fields, or an inner id that is unique or a real pointer.
- Integer overlaps are pointers only when the name shares a whole word (split on `_` and any non-alphanumeric character, and on case changes such as `userId`) (singular, less `id`, `ids`, `key`, `keys`, `code`, `no`, `num`) with the target key column or table name.
- `key` for a list of records is `[parent key..., inner id]` when an `InnerId` is `unique_in_parent`, `[inner id]` alone when `unique_overall`, else `[parent key..., "position"]`. For a list of keys, `[parent key..., item_column]` (its SQL is `SELECT DISTINCT`, so the pair stays a key). For map keys and homogeneous structs, `[parent key..., "key"]` with `item_column` naming the key column.
- A table's parent key is its preferred `TableKey`: rank 0 a column `id` or `<singular table>_id`, rank 1 a name whose last word is `id` or `key`, rank 2 the rest, ties going to schema order (the order `table_keys` returns, part of `propose`'s contract). The child's pointer column is `pointer_name(parent, key)`: `<singular parent>_<key>`, or the key unchanged when its words already hold the parent's singular name. A table with no `TableKey` gives its children the parent pointer `parent_row` and an empty `parent_key`.
- The columns a table adds (its pointers, `position`, a map's key, a combined table's `kind`, `parent_row`) take their names first. A record field of one of those names is renamed `<name>_2` by the SQL, so it is left out before scoring: it is never an inner-id key or a target, and the evidence says its name is taken. An item column of one of those names (a lone or zipped list of keys, a combined list of keys) is renamed by the proposer to the list's unsingularised last segment, or `<item>_item` when that is taken too, and keeps its key and target. A key entry naming an added column is that column, so it never fails to build.
- A key-value list whose key repeats within a row (`max_duplicate_keys_per_row > 1`) is never repacked; it falls to the other rules (a list of records if it qualifies, else kept).

- [ ] **Step 1:** Write the unit tests, each over hand-built rows from a `row(shape) -> NestedColumnEvidence` helper with neutral defaults. One test per guard, named for the spec's example and asserting `action`, `guard` and that `scores.keep` is the largest: `fhir_telecom_singleton_list_is_collapsed_not_split`, `coordinates_stay_a_list`, `pmid_text_struct_is_unwrapped`, `abstract_inverted_index_stays_a_map`, `package_ndc_code_bag_stays_a_list`, `otel_attributes_are_repacked_not_split`, `versions_attribute_struct_stays`, `ruby_source_checksum_one_field_struct_is_unwrapped`, `github_payload_variant_stays`, `an_empty_column_is_kept`, `a_bounded_column_is_kept`. Then: `a_list_of_keys_becomes_a_bridge` (path `formula.versioned_formulae` with overlap 0.95 on `formula.name` → `ListOfKeys`, name `formula_versioned_formulae`, `item_column` `versioned_formula`, key `["formula_name", "versioned_formula"]`, targets `[{versioned_formula → formula.name}]`), `a_list_of_records_becomes_a_child_keyed_by_position`, `an_inner_id_unique_overall_is_the_key`, `value_named_struct_fields_become_rows`, `a_map_becomes_rows`, `parallel_lists_zip_into_one_table`, `sibling_lists_combine_with_a_kind_column`, `a_subtype_array_is_filtered_by_its_discriminator`, `twenty_keys_repack_to_a_struct_twenty_one_to_a_map`, `a_marginal_lead_keeps_nested` (extract leading keep by less than `EXTRACT_MARGIN`), `a_rejected_extraction_is_kept_and_says_so`, `a_keyless_parent_points_by_row`, `decisions_are_sorted_and_deterministic` (shuffled input, same output), `singular_handles_ies_es_s`.
- [ ] **Step 2:** `cargo test -p dovetail-core --no-default-features unpick::`. Expected: fails to compile.
- [ ] **Step 3:** Implement `propose` as: score every row alone, then group (zip, combine), then apply the margins. Every score change pushes its sentence onto `evidence`.
- [ ] **Step 4:** Same command. Expected: 25 passed.
- [ ] **Step 5:** fmt, clippy, commit `Score each nested column: extract a table, neaten in place, or keep nested`.

---

### Task 5: Unpicking SQL

**Files:** Create `crates/dovetail-core/src/unpick_sql.rs`, `crates/dovetail-core/tests/unpick_sql.rs`; modify `lib.rs`.

**Interfaces — Consumes:** `unpick::{Decision, Extraction, ExtractKind, SimplifyKind}`, `nested_type`, `relate::quote`.

**Produces:**

```rust
/// A query over named base relations. `{{name}}` in `text` stands for the relation `name`;
/// `{{}}` stands for a literal `{`, and a relation name holding a brace is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template { pub text: String }
impl Template {
    pub fn tables(&self) -> Vec<String>;                              // the names it reads, sorted, deduplicated
    pub fn render(&self, relation: &dyn Fn(&str) -> String) -> String;
}
/// The column a map's or a struct's values land in when they do not spread.
pub const VALUE_COLUMN: &str = "value";
/// The child table of an extraction: a SELECT over the parent. Its pointer columns are each of
/// `e.parent_key` named by `unpick::pointer_name`, or `parent_row` when `e.parent_key` is empty.
/// An element column whose name is taken takes `_2`; one named in `e.key` or `e.targets` is an error.
pub fn extraction_sql(e: &Extraction, path_types: &BTreeMap<String, NestedType>) -> Result<Template, String>;
/// The parent after its decisions: every column kept as it is, except extracted paths removed
/// (a struct losing fields is rebuilt with struct_pack over the rest; a struct left with no
/// field is dropped) and simplified paths rewritten. With `with_row`, `parent_row` comes first,
/// read from the relation `numbered_sql` made. `repack_keys` holds each RepackStruct path's keys.
pub fn parent_sql(table: &str, columns: &[(String, NestedType)], decisions: &[Decision], with_row: bool, repack_keys: &BTreeMap<String, Vec<String>>) -> Result<Template, String>;
/// The expression that neatens one path in place. RepackStruct fields are sorted by name.
pub fn simplify_expr(path: &[String], ty: &NestedType, kind: SimplifyKind, keys: &[String]) -> Result<String, String>;
/// `SELECT row_number() OVER () AS parent_row, *` over `table`; held once, read by parent and children.
/// An error when `columns` already has `parent_row`. Stable only within one materialisation.
pub fn numbered_sql(table: &str, columns: &[(String, NestedType)]) -> Result<Template, String>;
/// The sorted distinct keys (as text) of the key-value list at `path`: RepackStruct's fields.
pub fn repack_keys_sql(table: &str, path: &[String], ty: &NestedType) -> Result<Template, String>;
/// One row, `repeated_rows`: rows whose key-value list at `path` repeats a key, for the full pass's warning.
pub fn repack_duplicates_sql(table: &str, path: &[String], ty: &NestedType) -> Result<Template, String>;
```

SQL per kind (the implementer writes the exact text; each must run on DuckDB 2.0.1):
- `ListOfKeys`: `SELECT DISTINCT <parent key>, unnest(<path>) AS <item>`; a `JSON[]` list maps elements through the string-or-first-key expression of Task 3 first.
- `ListOfRecords`: `SELECT <parent key>, generate_subscripts(<path>, 1) AS position, unnest(<path>, max_depth := 2)`; a `LIST<MAP>` or `LIST<JSON>` element stays one column named by `item_column`.
- `MapKeys`: `unnest(map_entries(<path>))`, key as `key`, a struct value's fields spread, any other value as `value`.
- `HomogeneousStruct`: `UNPIVOT (SELECT <parent key>, unnest(<path>) FROM … WHERE <path> IS NOT NULL) ON COLUMNS(* EXCLUDE (<parent key>)) INTO NAME key VALUE value`, then the value struct's fields spread.
- `ZippedArrays`: lockstep `unnest` of each list in one SELECT with `generate_subscripts` of the first as `position`.
- `CombinedSiblings`: `UNION ALL BY NAME` of each list's SELECT with `'<segment>' AS kind`.
- `SubtypeArray`: `ListOfRecords` with `WHERE <path> IS NOT NULL` and the `filter` column carried.
- `UnwrapStruct`: `<path>.<only field>`. `UnwrapText`: `<path>."#text"`. `CollapseSingleton`: `<path>[1]`. `RepackMap`: `map_from_entries(<path>)` with the element's key and value fields named. `RepackStruct`: `struct_pack(<k> := list_extract(list_filter(<path>, x -> x.<key> = '<k>'), 1).<value>, …)` over the sampled keys, sorted.

- [ ] **Step 1:** Write `tests/unpick_sql.rs`. Each test builds a small table in an in-memory DuckDB, renders the template with `|t| quote(t)`, runs it and compares rows with the hand-written equivalent using `EXCEPT` both ways (zero rows each way and equal counts): one per `ExtractKind` (except `Envelope`, Task 6) and per `SimplifyKind`; `parent_sql_drops_extracted_fields_and_keeps_the_rest` (a struct `bottle` losing `stable.files` keeps `stable.rebuild`); `identifiers_needing_quotes_survive` (table `"my orders"`, columns `"from"`, `"#text"`, `"a ""b"`, a key value `it's`); `a_composite_parent_key_is_carried`; `template_names_and_renders_its_tables`.
- [ ] **Step 2:** `cargo test -p dovetail-core --no-default-features --test unpick_sql`. Expected: fails to compile.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Same command. Expected: 21 passed.
- [ ] **Step 5:** fmt, clippy, commit `Emit the SQL that unpicks or neatens a nested column`.

---

### Task 6: Apply unpicking to a session

**Files:** Create `crates/dovetail-core/src/unpick_run/` (`mod.rs`, `envelope.rs`, `leaves.rs`), `crates/dovetail-core/tests/unpick_run.rs`; modify `crates/dovetail-core/src/evidence.rs`, `roles.rs`, `relate.rs`, `lib.rs`, and the earlier stages as listed under "Additions to earlier stages".

**Interfaces — Consumes:** Tasks 3 to 5; `evidence::Session`. From Task 5: `unpick_sql::{Template, VALUE_COLUMN, extraction_sql, parent_sql, simplify_expr, numbered_sql, repack_keys_sql, repack_duplicates_sql}` with the signatures in Task 5's block. A keyless parent that is a table of the attached file is numbered by its `rowid` in a view (`rowid_numbered_sql`), with no copy, reproducibly; any other keyless parent's numbering (`numbered_sql`) is materialised once, and both the parent and its children are rendered over that one relation; repacked struct fields come out sorted by name, so a comparison with `answer.sql`'s `orders.attributes` goes field by field.

**Produces:**

```rust
// evidence.rs
impl Session {
    /// As `attach`, but `src` is an in-memory catalogue of one view per table of the file,
    /// which is attached read-only as "full", so views can be added beside them.
    pub fn attach_unpicked(db_path: &Path, typing: TypingRequest) -> Result<Session, EvidenceError>;
    /// Replace or add the `src` relation `name` with the query `sql` renders to: once over the
    /// session's own relations, and for a session with full relations once over those, which
    /// becomes `name`'s full relation and full row count. Refuses a session whose `src` is the
    /// attached file.
    pub(crate) fn define_derived(&mut self, name: &str, sql: &Template) -> Result<(), EvidenceError>;
    pub fn is_derived(&self, name: &str) -> bool;
    /// One transaction over `src`; on error it is rolled back and the session's records restored.
    pub(crate) fn rewrite<T>(&mut self, body: impl FnOnce(&mut Session) -> Result<T, EvidenceError>) -> Result<T, EvidenceError>;
    pub(crate) fn move_to_base(&mut self, name: &str, numbered: Option<Numbering>) -> Result<(), EvidenceError>;
    pub(crate) fn numbers_by_rowid(&self, name: &str) -> bool;
    pub(crate) fn record_shape(&mut self, name: &str, shape: DerivedShape);
    pub fn derived_shape(&self, name: &str) -> Option<&DerivedShape>;
    pub fn known_pointers(&self) -> Vec<&KnownPointer>;
    /// The pointers relate takes as evidence: the one parent pointer as Parent, each target as Target.
    pub fn known_edges(&self) -> BTreeMap<(ColumnRef, ColumnRef), relate::Unpicked>;
}
pub struct DerivedShape { pub key: Vec<String>, pub pointers: Vec<KnownPointer> }
pub struct KnownPointer { pub child: ColumnRef, pub parent: ColumnRef, pub to_parent: bool }
// unpick_run.rs
pub const UNPICK_ROUNDS: usize = 2;
pub const ENVELOPE_MAX_ROWS: i64 = 1;
pub const ENVELOPE_MIN_RATIO: i64 = 20;
pub const HEADER_COLUMN: &str = "header";
pub const LEAF_SAMPLE: usize = 1000;
pub const NESTED_LEAVES_MAX: usize = 200;
pub const FAILED: &str = "failed";          // the guard on a decision whose rewrite failed
#[derive(Debug, Clone, PartialEq)]
pub struct DerivedTable {
    pub name: String,
    pub extraction: Option<Extraction>,   // None for a rewritten parent
    pub sql: Template,                    // over the explorer's own tables only, earlier derived tables inlined
}
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnpickRun {
    pub decisions: Vec<Decision>,
    pub derived: Vec<DerivedTable>,       // rewritten parents and new tables, sorted by name
    pub nested_types: BTreeMap<(String, String), BTreeMap<String, String>>, // (table, column) -> leaf path -> label
    pub typing: String,                   // always "floor" in this build: no package names a nested leaf
    pub failed: Option<String>,           // why the rounds stopped short (planning failed, or a round rolled back)
    pub leaves_not_typed: Option<String>, // why nested_types is empty, if typing the leaves failed after the rewrite
    pub evidence_not_written: Option<String>, // why memory.nested_evidence was not written, if it was not
}
#[derive(Debug, Clone, Default)]
pub struct UnpickOptions { pub rejected: Vec<(String, String)> }
/// Measure, propose and rewrite `src`, up to `UNPICK_ROUNDS` times (a second round looks inside
/// the tables the first created). A session with no nested column is returned untouched with an
/// empty run.
pub fn apply(s: &mut Session, opts: &UnpickOptions) -> Result<UnpickRun, EvidenceError>;
pub fn has_nested(s: &Session) -> Result<bool, EvidenceError>;
impl UnpickRun { pub fn sql_for(&self, name: &str, relation: &dyn Fn(&str) -> String) -> Option<String>; }
// roles.rs
pub struct RoleModel { /* existing */ pub unpick: UnpickRun }
/// The place column of a derived table that relates its parent to something else.
pub fn place_stands_in<'a>(key: &'a [String], pointers: &[KnownPointer]) -> Option<&'a str>;
pub fn score_table_with(t: &TableEvidence, edges: &[Edge], carried: &[CarriedKey], typing: &TypingSource, derived: Option<&DerivedShape>) -> RoleCall;
/// `run_path`, unpicking first unless `unpick` is false.
pub fn run_path_with(path: &Path, typing: TypingRequest, unpick: bool) -> Result<RoleModel, EvidenceError>;
```

`run_path` becomes `run_path_with(path, typing, true)`. `run_session` leaves `unpick` empty; callers that unpick call `apply` first and set the field.

Rules:
- Envelope: a table of exactly one row, one of the explorer's own looked for in the first round only (never a table unpicking made), with one path whose `total_elements` is at least 20 times the table's rows (a list, a map, or a struct whose field names are values, reached through one-field or struct-only wrappers) is replaced under its own name by those elements as rows, the table's other columns folded onto every row as one struct column named `header`. Its decision is `ExtractTable`, kind `Envelope`. A map-of-lists unpacks both levels, as brewtrend's `formulae` does. An envelope whose SQL does not bind is none: no envelope decision is made, the table is decided as any other, and the decision for its path carries "not unwrapped as an envelope: its rewrite failed (...)". Each (table, column path) has exactly one decision in a run.
- Before the rewrite, base relations move to schema `src.unpick_base` (a table is copied and dropped, a view recreated, a keyless file table numbered by its rowid in a view), and each rewritten parent is a view in `src.main` over its base. A derived relation's view over the full data, for a sampled session, is in `src.unpick_full`. Both schemas are in `src`, not `memory`, because one DuckDB transaction writes to one attached database only, and the rewrite is one transaction over `src`; `list_columns` reads only `main`, so neither is measured.
- A sample drawn by `Session::over` from a file table with a nested column is drawn with each row's rowid, kept in `memory.sample_rows`, so a keyless sampled parent carries the same `parent_row` as the full data; the rowid travels under a column name the table does not have. Every other table, and every table of a flat database, is sampled by the same SQL as before, and a flat sampled session creates no `sample_rows` relation. A table with a column of its own named `rowid` (in any case) has no row id: it takes the materialised numbering and the plain sample. Numbered parents select the table's own columns by name, so a file's lineage columns stay out of derived SQL and its full relation alike.
- Each pointer a proposed table carries (each parent pointer to the parent's key, and each `Target`) is a known pointer on the session. Relationship discovery measures every known pointer as a candidate, whatever its names or typing (so long as the type families agree); a session with no derived table has none and runs as before. It is not graded like any other edge: what unpicking knew of a pointer is evidence relate lacks, carried as `Evidence.unpicked` (serialised as `"unpicked"` in the edge's evidence only when present): a pointer to the table it was unpicked from (its key, or `parent_row` for a keyless parent) holds by construction and is accepted with confidence 1.0, its other evidence as measured; a `Target` pointer adds `relate::UNPICKED_TARGET` (equal to the accept threshold, `CONF_HIGH`) times the value overlap to relate's confidence, so full overlap is accepted and lower overlap is graded down on relate's scale, with a sentence saying so. A parent pointer over a composite key is left to discovery. An edge unpicking did not find scores exactly as before.
- Roles of a derived table: its key is the one checked on its rows, and every known pointer counts as a pointer whatever relate graded it. When its key is its parent pointer(s) plus one column and a pointer reaches a table other than the parent, that column (`place_stands_in`) counts as a pointer for the bridge score's share and tuple. A derived table with no pointer beyond its parent is scored as before.
- A table whose rewrite cannot be built or does not bind is kept nested with guard `failed` and the error's first line; the other tables carry on. A failed statement aborts a DuckDB transaction, so every check and read that can fail (each statement bound with `LIMIT 0`, each repack's keys, each proposed table's key check, run before its parent's rewrite is built so a child whose check fails leaves its parent whole) runs before the round's transaction opens, against the relations as they stand; the transaction runs only statements known to bind. If one still fails inside it, the round rolls back, every change it planned is kept nested with guard `failed`, and `apply` returns the run so far rather than an error. A round whose measuring or planning fails, or that rolls back, stops the rounds, with the reason in `UnpickRun::failed`. Typing the leaves runs after the rounds have committed, so its failure is recorded in `UnpickRun::leaves_not_typed`, not returned. Every caller that renders a run prints `failed`, `leaves_not_typed` and `evidence_not_written`.
- `define_derived` refuses any existing relation of `src` the session did not itself derive. A type too deep to parse is a plain value everywhere (`has_nested`, `table_columns`, `measure_nested`).
- A proposed name already taken by a table of `src` or by an earlier proposal takes `_2`, `_3`, and so on.
- Nested leaves are typed here: for each kept or simplified column, each leaf path's label is the floor's (`deterministic_semantic_type` over up to 1,000 non-null leaf values drawn by a reservoir sample at a fixed seed on one thread, for a text leaf; none for a non-text leaf, whose DuckDB type is its type). A column whose evidence is `bounded` is not typed, and at most `NESTED_LEAVES_MAX` leaves are typed per table. `typing` is always `floor` in this build, since no data package names a nested leaf.
- Additions to earlier stages: `Extraction.pointers` with `pointer_columns()` and `position_column()` (a child of a made table keeps its pointers' names, and its position takes the next free name, `names::position_name`); `settle_nesting` keeps a path inside a neatened path as it is; `nested_evidence::{measure_nested, write_nested}` (measure some tables without writing; a sampled session's key tables read from their full relations); `Template::inline`; `unpick_sql::rowid_numbered_sql`; `relate::ColumnRef` gains `Ord`.
- `finetype_ext` gains `pub fn nested_support(conn: &duckdb::Connection) -> bool`: true when `SELECT ft_detail(x) FROM (SELECT {'a': 'x'} AS x)` binds. `apply` calls it only for a `Profiled` session, and pushes nothing different when it is true in this build; the test pins that the pinned release answers false.

- [ ] **Step 1:** Write `tests/unpick_run.rs`:

```rust
#[test] fn the_orders_fixture_unpicks_into_its_answer() {
    // attach the fixture written to a temp .duckdb; apply; then run_session
    // src tables == [customers, orders, orders_line_items, orders_related_skus, products]
    // orders has no line_items or related_skus column; attributes is a STRUCT with the six keys;
    //   billing_contacts is a STRUCT, note is VARCHAR, shipping_address and tags unchanged
    // every derived table's rows equal answer.sql's table of the same name (EXCEPT both ways),
    //   comparing orders on its shared columns
    // roles: every table's role and primary key as answer-key.json gives them (both child tables Bridge);
    //   every points_at pair is measured; accepted: orders_line_items.sku -> products.sku,
    //   orders_line_items.order_id -> orders.order_id, orders_related_skus.order_id -> orders.order_id;
    //   orders_related_skus.related_sku -> products.sku is measured as a known pointer and, at full
    //   overlap, accepted on what unpicking knew of it; every points_at pair is accepted
}
#[test] fn a_flat_database_is_untouched() { /* retail build.sql: apply returns UnpickRun::default(); run_path_with(.., true) and (.., false) give equal render_summary() and equal relate descriptor JSON */ }
#[test] fn a_one_row_envelope_becomes_its_rows() { /* table t(meta STRUCT(total INT), results STRUCT(id INT, name VARCHAR)[]) one row, 60 results -> src.t has 60 rows, columns id, name, header; header.meta.total filled on every row */ }
#[test] fn a_map_of_lists_envelope_unpacks_both_levels() { /* one row, formulae MAP(VARCHAR, STRUCT(formula VARCHAR, count VARCHAR)[]) with 30 keys -> rows carry key, formula, count, header */ }
#[test] fn a_keyless_parent_gives_its_children_parent_row() { /* a table with a repeating id and a list of records -> child keyed (parent_row, position), parent view has parent_row */ }
#[test] fn a_taken_name_gets_a_suffix() { /* a table orders_line_items already exists -> the proposal is orders_line_items_2 and the existing table is unchanged */ }
#[test] fn a_rejected_extraction_stays_in_its_parent() { /* opts.rejected = [("orders","line_items")] -> no orders_line_items; orders keeps line_items; the decision's guard is "rejected" */ }
#[test] fn a_second_round_looks_inside_a_new_table() { /* line items each carrying a discounts STRUCT(code VARCHAR, amount DECIMAL, reason VARCHAR)[] of 0..3 (three fields: a two-field list with no pointer is kept whole by the small_pair guard) -> orders_line_items_discounts exists, keyed (order_id, position, position_2) */ }
#[test] fn a_sampled_session_reads_full_parents_for_overlap() { /* Session::over with sample Some(50) on a 5,000-row parent whose list points at a 5,000-row key table: the bridge is still proposed and full_rows(derived) is the full count */ }
#[test] fn derived_sql_runs_against_the_file_alone() { /* for each derived table of the orders fixture, a keyless file table, a second round and an envelope: open the .duckdb directly, run sql_for(name, quote) and get the session view's rows exactly */ }
#[test] fn a_keyless_file_table_is_numbered_by_its_rowid_in_place() { /* the base is a view; parent_row is the file's rowid; parent and children agree */ }
#[test] fn a_sampled_keyless_table_keeps_the_file_numbering() { /* over with a sample: parent_row in the sample and the full relation is the file row's rowid */ }
#[test] fn a_small_parent_of_two_rows_is_not_an_envelope() { /* two teams of 30 players: parent kept, child made */ }
#[test] fn an_element_field_named_header_gives_way_to_the_header() { /* the element field becomes header_2 */ }
#[test] fn a_table_whose_rewrite_fails_is_kept_and_the_rest_go_on() { /* guard "failed"; the other table unpicks */ }
#[test] fn a_type_too_deep_to_parse_is_carried_through_as_it_is() { }
#[test] fn a_run_whose_record_cannot_be_written_is_still_returned() { }
#[test] fn the_pinned_finetype_has_no_nested_support() { /* runs only when DOVETAIL_FINETYPE_EXTENSION is set (local and the CI profiled step); asserts nested_support is false */ }
```

- [ ] **Step 2:** `cargo test -p dovetail-core --no-default-features --test unpick_run`. Expected: fails to compile.
- [ ] **Step 3:** Implement. Add the last test's binary to CI's `role eval, tier 1 profiled` step: `cargo test -p dovetail-core --test unpick_run the_pinned_finetype`, with `DOVETAIL_REQUIRE_PROFILED` turning its skip into a failure as `role_eval_harness` does.
- [ ] **Step 4:** Same command, then `cargo test --workspace --no-default-features`. Expected: all pass, including every existing golden.
- [ ] **Step 5:** fmt, clippy, commit `Rewrite a session's tables with the unpicking it proposes`.

---

### Task 7: The nested scorer

**Files:** Create `crates/dovetail-core/src/nested_eval.rs`, `crates/dovetail-core/tests/nested_eval.rs`; modify `lib.rs`.

**Interfaces — Consumes:** `nested_key::NestedKey`, `role_key::AnswerKey`, `unpick_run::UnpickRun`, `roles::RoleModel`, `role_eval::{score_set, PrecisionRecall}`.

**Produces:**

```rust
pub const TABLE_PRECISION_WEIGHT: f64 = 2.0;   // precision counts twice recall in `tables_f`
#[derive(Debug, Clone, PartialEq)]
pub struct NestedResult {
    pub set: String,
    pub tables: PrecisionRecall,            // extracted tables, matched by (unpicks.table, set of paths)
    pub tables_f: f64,                      // F-beta with beta^2 = 1 / TABLE_PRECISION_WEIGHT
    pub kept_retained: (usize, usize),      // kept_nested columns not extracted, of all
    pub simplified_right: (usize, usize),
    pub keys_right: (usize, usize),         // over matched tables
    pub pointers_right: (usize, usize),     // over matched tables' points_at: the extraction reaches the target table and the model accepted that join, one proposed column per pointer
    pub roles_right: (usize, usize),        // over matched tables
    pub extra_tables: Vec<String>,          // proposed, in no key
    pub missed_tables: Vec<String>,
    pub over_split: Vec<String>,            // kept_nested columns that were extracted
}
/// The key's `unpicks.table` names are the session's table names.
pub fn score_nested(run: &UnpickRun, model: &RoleModel, key: &NestedKey, roles: &AnswerKey) -> NestedResult;
pub fn render_nested(results: &[NestedResult]) -> String;   // a Markdown table, one row per set
```

A key table whose `unpicks.paths` is empty is a landed table and is not counted in `tables`. A key column `position` matches the proposal's own place column (`Extraction::position_column()`, which is `position_2` for a table unpicked from one unpicking made); other key columns match by position in the key after the parent pointer, not by name, since the scorer cannot expect the answer's names. An answer parent with no key counts as one pointer column when the proposal points by `parent_row`. When two proposals match one key table, the one with the right key wins, then the right role, then the name that sorts first, and the other is an extra.

- [ ] **Step 1:** Write unit tests in `nested_eval.rs` over hand-built `UnpickRun`s (`an_exact_run_scores_full`, `an_extra_table_costs_precision_twice`, `an_over_split_kept_column_is_named`, `a_partly_matched_combination_is_a_miss`) and `tests/nested_eval.rs`: `the_orders_fixture_scores_exactly` asserts `tables` precision and recall 1.0, `kept_retained == (2, 2)`, `simplified_right == (3, 3)`, `keys_right == (2, 2)`, `pointers_right == (4, 4)`, `roles_right == (2, 2)`, and empty `extra_tables`, `missed_tables` and `over_split`.
- [ ] **Step 2:** `cargo test -p dovetail-core --no-default-features nested_eval`. Expected: fails to compile.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Same command. Expected: 5 passed. If the fixture does not score exactly, fix the proposer's rules or weights against the unit tests of Task 4, never the fixture.
- [ ] **Step 5:** fmt, clippy, commit `Score unpicking proposals against a nested answer key`.

---

### Task 8: relate, the table functions and the extension

**Files:** Modify `crates/dovetail-core/src/sql_tables.rs`, `crates/dovetail-core/src/relate.rs` (the emitted DDL), `crates/dovetail-core/src/roles.rs` (`render_summary`), `crates/dovetail/src/lib.rs`, `crates/dovetail-duckdb/src/lib.rs`, `crates/dovetail-core/tests/{sql_tables.rs,duckdb_extension.rs}`, `docs/duckdb-extension.md`, `README.md`, `CHANGELOG.md`.

**Interfaces — Produces:**

```rust
// sql_tables.rs
pub const FUNCTIONS: &[&str] = &[ /* existing five */, "dovetail_unpick" ];
impl Analysis {
    pub fn run(db: &Path, typing: TypingRequest) -> Result<Analysis, EvidenceError>;  // now unpicks
    pub fn unpick_table(&self) -> SqlTable;
}
```

`dovetail_unpick` columns, in order: `table_name`, `column_path`, `duckdb_type`, `action` (`extract_table`, `simplify`, `keep_nested`), `proposed_table` (NULL unless extracted), `kind` (the extract or simplify kind, or the kept-as), `score` (the chosen action's), `extract_score`, `simplify_score`, `keep_score`, `evidence` (`VARCHAR[]`), `sql` (the proposed table's query, or the neatening expression; NULL when kept), `typing`. `dovetail_columns` and `dovetail_relate` gain a last column `derived` BOOLEAN.

CLI: `dovetail relate <db> [--out …] [--no-unpick]`. With unpicking, the report gains a section after the combinations, `Nested columns:` with one line per decision (`orders.line_items  extract → orders_line_items (list_of_records)  <first evidence sentence>`), and the printed DDL is preceded by a `CREATE OR REPLACE VIEW` for each derived table (rendered over the file's own names) and emits no `ALTER TABLE` whose table is derived: such a constraint is printed as a comment line naming the join.

- [ ] **Step 1:** Tests. In `tests/sql_tables.rs`: `unpick_table_over_the_orders_fixture` (7 rows, one per nested column of `orders`: `line_items`, `shipping_address`, `tags`, `attributes`, `billing_contacts`, `related_skus`, `note`; the `line_items` row has action `extract_table`, proposed table `orders_line_items`, kind `list_of_records`, and `sql` that runs against the file and returns the fixture's line items), `columns_and_relate_mark_derived_rows` (rows for `orders_line_items` are `derived = true`, rows for `customers` false), `the_retail_tables_gain_only_the_derived_column` (every existing column and row of the retail tables is unchanged, `derived` false, and `unpick_table` is empty). In `tests/duckdb_extension.rs`: extend the existing rows-match loop to the sixth function over the orders fixture. In `crates/dovetail/tests/` (follow the existing CLI tests there): `relate_reports_nested_decisions_and_runnable_sql` (run the binary on the fixture, pipe the printed SQL into a DuckDB opened on the file, expect success and the view `orders_line_items` to exist), `no_unpick_matches_the_flat_report` (`--no-unpick` output has no `Nested columns:` section and lists `orders` with its `line_items` column).
- [ ] **Step 2:** `cargo test -p dovetail-core --no-default-features --test sql_tables && cargo test -p dovetail`. Expected: FAIL.
- [ ] **Step 3:** Implement; register `Unpick` in the extension as the other five are; update the docs table, the "six table functions" count to seven, and the description of `dovetail_relate` and `dovetail_columns` rows; add a CHANGELOG `[Unreleased]` entry.
- [ ] **Step 4:** Same commands, then `cargo clippy --manifest-path crates/dovetail-duckdb/Cargo.toml -- -D warnings` and, with the FineType files fetched as `scripts/fetch-finetype.sh` prints, `DOVETAIL_EXTENSION="$(scripts/build-extension.sh)" cargo test -p dovetail-core --test duckdb_extension`. Expected: all pass.
- [ ] **Step 5:** fmt, clippy, commit `Report nested decisions from relate and a dovetail_unpick table function`.

---

### Task 9: The Ossie model

**Files:** Modify `crates/dovetail-core/src/ossie/{meridian.rs,project.rs,run.rs,carry.rs,verify.rs,mod.rs}`, `crates/dovetail/src/lib.rs` (`--no-unpick`), `docs/ossie-model.md`, `CHANGELOG.md`. Create `crates/dovetail-core/tests/ossie_unpick.rs` and a golden under `tests/ossie-fixtures/`.

**Interfaces — Produces** (serde field order is the wire order; every new field is `default` and skipped when empty, so an existing model writes the same bytes):

```rust
pub struct ExtractedFrom { pub dataset: String, pub column_path: Vec<String>, pub kind: String, #[serde(flatten)] pub extra: Map<String, Value> }
pub struct KeptNestedColumn { pub column: String, pub kept_as: String, pub reason: String, #[serde(flatten)] pub extra: Map<String, Value> }
pub struct SimplifiedColumn { pub column: String, pub action: String, pub sql: String, pub reason: String,
                              pub warning: Option<String>, #[serde(flatten)] pub extra: Map<String, Value> }
pub struct RejectedExtraction { pub dataset: String, pub column_path: String, #[serde(flatten)] pub extra: Map<String, Value> }
pub struct DatasetMeta { /* existing, then */ pub extracted_from: Option<ExtractedFrom>, pub extraction_evidence: Vec<String>,
    pub extraction_scores: Option<Map<String, Value>>,   // {extract, simplify, keep}
    pub kept_nested: Vec<KeptNestedColumn>, pub simplified_columns: Vec<SimplifiedColumn>, pub warnings: Vec<String> }
pub struct FieldMeta { /* existing, then */ pub nested_types: Option<Map<String, Value>> }   // leaf path -> label
pub struct ModelMeta { /* existing, then */ pub rejected_extractions: Vec<RejectedExtraction> }
pub struct ModelRequest { /* existing */ pub unpick: bool }
```

`column_path` on `ExtractedFrom` is a list, one entry per path consumed, sorted. Behaviour:
- `run_model` reads `base.meta.rejected_extractions` and passes them to `unpick::apply` as `UnpickOptions::rejected`, before discovery. The written model carries the base's `rejected_extractions` forward unchanged.
- A `decided_by: analyst` dataset in `base` with `extracted_from` is defined in the session as a view from its `source` before `run_parts`, so roles and joins see it; `carry` then replaces dovetail's dataset of that name with the explorer's, as it does today. Its unqualified names are bound by a `WITH` clause giving each table the source may name a common table expression of its own name, not by `USE "full"`: a DuckDB view binds its names in its own catalogue, so `USE` does not reach one. In the sample pass each name is bound to the session's sampled rows of that table, so the dataset is measured on the same rows as the tables it points at; in the full pass, to the database's table. A source that reads `rowid` is bound to the database's table in both, with a run warning in the sample pass. Every source from a model runs only once DuckDB's `query()` has parsed it as one `SELECT`, in a session that can no longer reach a file.
- `project`: a derived table's dataset has `source` = `UnpickRun::sql_for` over the explorer's relation names (as a combination's is), `extracted_from`, evidence and scores; a rewritten parent's `source` is its query, with `kept_nested` and `simplified_columns`; its `source_file` is its root's. A field of a nested type has datatype `Opaque` and `nested_types`.
- `usable` (run.rs): a dovetail-decided dataset with `extracted_from` is in date when its `extracted_from.dataset` chain ends at a table of the run; the proposal is stale when its `rejected_extractions` differ from the base's.
- `verify_full`: defines each derived dataset from its `source` before measuring. `simplified_columns[].action` carries the neatening's kind (`collapse_singleton`, `repack_struct` and so on), not the action's name. For each `collapse_singleton` it counts rows whose list is longer than 1 on the full data, and for each `repack_struct` the distinct keys not in the struct; a non-zero count sets that column's `warning` (`"<n> rows hold more than one element on the full data"`, `"the full data holds <n> keys beyond the sampled set: <first five>; a MAP would hold them"`). An extracted dataset whose key repeats on the full data loses its `primary_key` with the existing sentence, and gains a `warnings` entry. Nothing is moved, renamed, added or removed.

- [ ] **Step 1:** Write `tests/ossie_unpick.rs`: `the_orders_model_matches_its_golden` (sample pass over the fixture, floor typing; compare with `tests/ossie-fixtures/nested-orders.yaml`; regenerate with the existing goldens' `UPDATE_GOLDEN` convention and read the result before committing it: five datasets, `orders_line_items` with `extracted_from {dataset: orders, column_path: [line_items], kind: list_of_records}`, `orders` with two `kept_nested` and three `simplified_columns`, relationships to `products` and `orders`); `every_dataset_source_runs_against_the_file`; `a_flat_model_is_byte_identical` (the retail golden unchanged with `unpick: true`); `the_new_keys_round_trip` (`read` then `write` of the golden is identical; an unknown key inside `extracted_from` survives); `a_rejected_extraction_keeps_the_column` (base with `rejected_extractions: [{dataset: orders, column_path: line_items}]` → no `orders_line_items` dataset, no join from it, `orders` has a `line_items` field, the output still lists the rejection); `an_explorers_extracted_dataset_is_used_and_carried` (base adds `orders_tags` with `decided_by: analyst`, `extracted_from` and a `source` unnesting `tags`: the output holds it as written and roles ran with it present); `the_full_pass_verifies_an_unpicked_proposal` (sample then full with `--verify`: `verified: full` on the extracted joins, datasets unchanged in number and name); `the_full_pass_warns_when_a_singleton_list_is_not` (a 60,000-row table whose `contacts` list has two elements only on rows past the sample: the full pass sets `simplified_columns[].warning` and changes nothing else); `the_full_pass_warns_on_new_repack_keys`; `a_proposal_with_stale_rejections_is_discovered_afresh`; `no_unpick_models_the_tables_as_they_are`.
- [ ] **Step 2:** `cargo test -p dovetail-core --no-default-features --test ossie_unpick`. Expected: fails to compile.
- [ ] **Step 3:** Implement. Add `--no-unpick` to `dovetail model`'s usage and help. Document the wire keys and the three behaviours in `docs/ossie-model.md`'s hand-off section.
- [ ] **Step 4:** Same command, then `cargo test --workspace --no-default-features`. Expected: all pass, every existing Ossie golden unchanged.
- [ ] **Step 5:** fmt, clippy, commit `Carry unpicking proposals and the explorer's rulings on them in the Ossie model`.

---

### Task 10: Stage 1 landing in survey

**Files:** Create `crates/dovetail-core/src/landing.rs`, `crates/dovetail-core/tests/landing.rs`, `tests/fixtures/nested/{envelope.json,map-of-maps.json,events.ndjson,places.json,places.geojson,nested.parquet,records.xml}` with a README line each; modify `crates/dovetail-core/src/{survey.rs,structure.rs,lib.rs}`, `crates/dovetail/src/lib.rs`, `CHANGELOG.md`.

**Interfaces — Produces:**

```rust
pub const PROBE_ROWS: u64 = 10_000;                 // rows the probe reads
pub const EXPLOSION_MIN_FIELDS: usize = 20;         // spec 5.2 step 3
pub const COLLAPSE_MIN_RATIO: f64 = 4.0;            // type-text length before / after for the re-probe to win
pub const UNION_MIN_SPARSE_SHARE: f64 = 0.8;        // share of a struct's fields over 80% NULL
pub const UNION_MIN_EXPLAINED: f64 = 0.9;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandingStep {
    Reader { call: String },
    Unwrapped { path: String, header: Vec<String> },
    MapInference { columns: Vec<String> },
    Variant { column: String, discriminator: String },
    TaggedUnion { columns: Vec<String>, discriminator: String },
    GeoJsonFeatures,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    pub sql: String,                                // the whole .sql: provenance header, then CREATE OR REPLACE TABLE
    pub columns: Vec<(String, String)>,             // the landed table's (name, DuckDB type)
    pub steps: Vec<LandingStep>,
}
#[derive(Debug, thiserror::Error)]
pub enum LandingError { #[error("DuckDB: {0}")] Duckdb(#[from] duckdb::Error), #[error("{0}")] Held(String) }
/// Whether survey lands `path` through DuckDB: .geojson and .xml always, .json/.jsonl/.ndjson/.parquet
/// when the probe finds a nested column or a wrapper.
pub fn land(path: &Path, table: &str) -> Result<Option<Landing>, LandingError>;
```

`survey_file` calls `land` first for those extensions. `Some(landing)` gives `Outcome::Emitted` with `rung: Rung::Sql`, the landing's SQL, and a descriptor assembled from the landed columns (a nested column's Frictionless type is `object` for a struct, map or variant and `array` for a list); `LandingError::Held` gives `SuggestConfirm` with its message; `None` falls through to today's detector, so flat inputs are unchanged. `SurveyReport` gains `pub landing: Option<Landing>` and `render` prints one line per step. `Format` gains `GeoJson` and `Xml`.

The provenance header names dovetail's version, the DuckDB version and source id (`pragma_version()`), the source path, and each step. The probe opens an in-memory DuckDB, `SET threads = 1`, and reads at most `PROBE_ROWS` rows. `.xml` returns `Held("XML needs DuckDB's community webbed extension, which no release pins; load it yourself with read_xml and run dovetail relate over the result")` without touching the engine.

- [ ] **Step 1:** Write `tests/landing.rs`, running each landing's SQL in a fresh in-memory DuckDB and asserting on the table it creates:

```rust
#[test] fn an_api_envelope_lands_as_its_results() { /* envelope.json: {meta:{total:40,next:"x"}, results:[40 objects]} -> 40 rows; columns are the result fields then header; header.meta.total = 40 on every row; steps hold Unwrapped { path: "results", .. } */ }
#[test] fn a_map_of_maps_collapses_to_a_map() { /* map-of-maps.json: facts with 60 concept keys each holding units of 1..2 keys -> the facts column's type starts "MAP(" and its text is under 400 characters; steps hold MapInference; the SQL contains "map_inference_threshold = 1" */ }
#[test] fn a_discriminated_payload_lands_as_variant() { /* events.ndjson: 300 events, type in 6 kinds, payload keys disjoint by type -> payload is VARIANT; payload.commits is readable on a push row; steps hold Variant { column: "payload", discriminator: "type" } */ }
#[test] fn a_geojson_feature_collection_lands_the_same_under_either_name() { /* places.json and places.geojson hold the same bytes -> equal row counts and column names; the geometry column's type starts "GEOMETRY" */ }
#[test] fn nested_parquet_keeps_its_types() { /* nested.parquet with a MAP(VARCHAR, VARCHAR) and a VARCHAR[] column, both NULL on every row -> landed types are exactly those */ }
#[test] fn the_three_engine_constraints_hold() { /* spec 3.1: read_json with columns={payload:'VARIANT'} errors at execution; 3.2: on map-of-maps.json map_inference_threshold := 10 leaves a STRUCT and := 1 gives a MAP; 3.3: read_json of the .geojson gives one row per feature without LOAD spatial */ }
#[test] fn xml_is_held_with_a_reason() { /* land(records.xml) is Err(Held(..)); survey_file gives SuggestConfirm whose reason names webbed */ }
#[test] fn a_flat_json_array_is_left_to_the_detector() { /* tests/fixtures/json-array -> land returns None and survey_file's SQL is byte-identical to main's */ }
#[test] fn the_header_stamps_what_produced_it() { /* the SQL's leading comment lines name "dovetail <version>", "duckdb v2.0.1" and each step */ }
#[test] fn a_path_with_a_quote_lands() { /* a copy of envelope.json at a path containing ' */ }
```

`nested.parquet` is written by a `#[test]`-independent generator documented in the fixtures README (`COPY (SELECT …) TO 'nested.parquet'` with the DuckDB CLI); commit the file.

- [ ] **Step 2:** `cargo test -p dovetail-core --no-default-features --test landing`. Expected: fails to compile.
- [ ] **Step 3:** Implement the probe in the spec's order: reader, envelope, explosion re-probe, discriminated union. Add the survey CLI's printing of the steps and update `SURVEY_HELP`.
- [ ] **Step 4:** Same command, then `cargo test --workspace` (default features: the survey eval and conformance tests). Expected: all pass.
- [ ] **Step 5:** fmt, clippy, commit `Land wrapped and nested files as rows from survey`.

---

### Task 11: brewtrend baseline, docs and the fold

**Files:** Create `crates/dovetail-core/tests/nested_corpus_eval.rs`, `docs/nested-unpicking.md`; modify `tests/role-corpus/{README.md,RESULTS.md}`, `CLAUDE.md`, `README.md`, `CHANGELOG.md`; delete `docs/superpowers/specs/2026-12-09-nested-data-unpicking-design.md` and this plan.

- [ ] **Step 1:** Write `nested_corpus_eval.rs`: `brewtrend_baseline` reads `DOVETAIL_CORPUS`; without it, it prints why and returns (local-only, as `nested_keys_hold_on_the_data` is). With it: survey-land each of the six files into one DuckDB file (`formula`, `cask`, `formula_30d`, `formula_90d`, `cask_30d`, `cask_90d`), run `run_path_with(.., Floor, true)`, score with `score_nested`, print `render_nested`, and when `DOVETAIL_UPDATE_RESULTS` is set rewrite the nested section of `RESULTS.md`. It asserts only what must hold with untuned weights: every landing and derived SQL ran, `over_split` is empty, and `tables.precision >= 0.8`.
- [ ] **Step 2:** Fetch and run: `DOVETAIL_CORPUS=<dir> scripts/fetch-role-corpus.sh brewtrend`, then `DOVETAIL_CORPUS=<dir> DOVETAIL_UPDATE_RESULTS=1 cargo test -p dovetail-core --no-default-features --test nested_corpus_eval -- --nocapture`. Expected: PASS, and `RESULTS.md` gains a `# Nested baseline` section with the table, the fetch date and the stamp. If an assertion fails, the fault is in the proposer's guards: fix it against a new hand-built unit test in `unpick.rs`, not by lowering the assertion. Recall is recorded, not asserted.
- [ ] **Step 3:** Write `docs/nested-unpicking.md`: what the two stages do, the three actions and each guard with its example, the constants and where they live, the wire keys (pointing at `ossie-model.md`), the rulings (the spec's sections 2, 4 and 6, in this repo's own words, each with its reason), what is held (XML, FineType's nested typing, the second tier of the corpus), and how to run the fixture and the baseline. Add one line for it to `CLAUDE.md`'s `relate` and `survey` entries and its repo layout list; update `README.md`'s command descriptions; complete the CHANGELOG entry.
- [ ] **Step 4:** Delete the spec and this plan. Run the full gate: `cargo fmt --all --check && cargo fmt --manifest-path crates/dovetail-duckdb/Cargo.toml --check && cargo clippy --workspace --all-targets -- -D warnings && RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items && cargo test --workspace && cargo clippy --workspace --all-targets --no-default-features -- -D warnings && cargo test --workspace --no-default-features`. Expected: all pass.
- [ ] **Step 5:** Commit `Record the brewtrend baseline and document nested unpicking`.

## Verification commands and their cost

| Command | Checks | Cost |
|---|---|---|
| `cargo test -p dovetail-core --no-default-features --test <name>` | one task's tests | seconds once DuckDB is built; the first build compiles DuckDB, about 10 minutes |
| `cargo test --workspace --no-default-features` | everything but the model-backed detector | about 2 minutes warm |
| `cargo test --workspace` | the full suite, with the candle stack | about 5 minutes warm, 20 or more cold |
| `scripts/build-extension.sh` then the `duckdb_extension` test | the extension returns the core's rows | about 5 minutes; needs the FineType release files from `scripts/fetch-finetype.sh` |
| `nested_corpus_eval` with `DOVETAIL_CORPUS` | the brewtrend baseline | a 40 MB download, then under a minute; local only |
