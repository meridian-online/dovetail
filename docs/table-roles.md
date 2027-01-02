# Table roles

When you open an unfamiliar database, knowing which columns join is only half the picture. You also need to know what each table represents: an entity, an event log, a small lookup, a bridge table, or a periodic snapshot. `dovetail relate` scores every table against six roles with named evidence, proposes folding single-use lookups into their host table, and combines split tables that represent the same kind of thing.

Dovetail does not force tables into one target layout (star schema, one big table, activity schema, or Data Vault). Those patterns are ways of arranging roles: a star joins events with their entities, an activity stream unions events, and customer attributes roll events onto entities. Tidy data supplies the test of minimal: one table per kind of thing observed, and no lookup left standing when it only labels one table. A table the evidence cannot place stays `unclear`.

Implementation lives in `crates/dovetail-core/src/roles.rs` (scoring, folds, and the role model), `combine.rs` (combinations), and `evidence.rs` (DuckDB measurements).

## Use it

From the repository root, load the 15-table retail fixture into a local DuckDB database and run `dovetail relate`:

```sh
duckdb retail.duckdb < tests/role-fixtures/retail/build.sql
dovetail relate retail.duckdb
```

After the accepted foreign keys and DDL, `relate` prints each dataset's winning role, runner-up score, evidence summary, proposed folds, and table combinations (floor-typed excerpt):

```text
typing: floor: DOVETAIL_FINETYPE_EXTENSION is not set; expected the path of FineType v0.6.72's release .duckdb_extension
entity    customers          0.85, next event 0.00: customer_id unique across 400 rows; pointed at by customer_segments, loyalty_visits, transactions
entity    products           1.00, next event 0.20: sku unique across 120 rows; pointed at by price_list, transactions
entity    stores             1.00, next reference 0.20: store_id unique across 12 rows; pointed at by loyalty_visits, transactions
entity    suppliers          1.00, next reference 0.20: supplier_id unique across 60 rows; pointed at by products
event     loyalty_visits     1.00, next entity 0.10: visit_id unique across 1500 rows
event     member_visits      0.80, next entity 0.10: member_visit_id unique across 2000 rows
event     transactions       1.00, next entity 0.10: txn_id unique across 5000 rows
reference categories         1.00, next entity 0.80: category_id unique across 8 rows; pointed at by products
snapshot  customer_segments  1.00, next event 0.40: customer_id, assessed_on unique across 2400 rows
snapshot  members            0.70, next entity 0.30: member_id, year unique across 600 rows; carried by member_visits
snapshot  price_list         1.00, next event 0.40: sku, year unique across 200 rows
unclear   promo_codes        entity 0.20, next event 0.00: code unique across 20 rows
fold categories into products as category, along products.category_id -> categories.category_id
combine members from members_2024, members_2025: snapshot by year
combine price_list from price_list_2024, price_list_2025: snapshot by year
combine suppliers from suppliers_north, suppliers_south: partition by region
```

Remove the scratch database when you finish:

```sh
rm -f retail.duckdb
```

Inside DuckDB, `dovetail_roles('<your_database>.duckdb')`, `dovetail_folds('<your_database>.duckdb')`, and `dovetail_combinations('<your_database>.duckdb')` return the same results as SQL tables; see [duckdb-extension.md](duckdb-extension.md).

## The roles and their evidence

"Points at" means an accepted or suggested edge whose parent is unique. An edge to a column that repeats is not a relationship (the one side must be unique), so it adds no evidence for any role, and neither does a rejected edge. A snapshot's entity key, carried by another table, counts as a pointer out of that table.

| Role | Evidence for | Evidence against |
|---|---|---|
| **Entity**: one row per thing, with a real key | A unique key; something points at it or FineType types it as an identifier; describing columns; no times but audit or lifecycle dates | A time column with a repeating pointer out (an event's shape); the snapshot signals; isolation |
| **Event**: one row per timed occurrence, pointing at an entity | A time column at least 90% filled; a pointer out whose values repeat at times that differ within a parent; more rows than a parent | The snapshot signals; no pointer out |
| **Reference**: a small lookup that only labels another table | At most 1,000 rows; a key and at most 4 label columns; something points at it | A time column; a pointer out; describing columns; isolation |
| **Bridge**: two pointers and little else | Two or more pointers out; pointers at least half the columns; the pointer tuple is the key | Something points at it; a time column |
| **Snapshot**: an entity's state as of dates | A repeating key unique with a date that takes few values, or a unique pointer with one as-of date on every row; the key less its date points at an entity | Another date that varies per row |
| **Unclear** | The winner scores under 0.5, or leads the runner-up by less than 0.15 | |

The weights are the named constants at the top of `crates/dovetail-core/src/roles.rs`. Five evidence terms carry exact definitions:

- **Audit timestamps** are columns matching `AUDIT_TIME_NAMES` in `crates/dovetail-core/src/evidence.rs`: `created_at`, `updated_at`, `modified`, `modified_at`, `inserted_at`, `loaded_at`, `last_update`, and their stems with `_ts` or `_at`. They count for nothing when distinguishing entities from events.
- **Lifecycle dates** say when the thing itself began: names holding the word `birth`, `birthdate`, `birthday`, `dob`, `born`, `hire`, `hired`, `hiredate`, `founded`, or `established`. They describe an entity rather than time an occurrence, so an employees table with a hire date and a repeating department stays an entity. Words that as often name a logged action (`opened`, `signup`, `released`) are left out, because an event log of those actions often has no other timestamp.
- **Few dates** means distinct dates at most 1% of rows, or rows filling at least half the grid of the key's other values by its dates (12 stores over 24 months is a full grid of 288 rows, even though its 24 dates are 8% of the rows). An event's dates rarely repeat across its parents, so its grid is sparse.
- **Isolation** means a table nothing points at, that points at nothing, and that refers to nothing in itself. Self-references are measured, gated by self-pointer names (`parent`, `manager`, `reports_to`, and similar), and a self-reference only exempts a table from isolation.
- **Exact-name key credit.** A join whose column has the same name on both sides, to a unique parent with full overlap and at least 20 distinct values, earns key credit when the parent looks like a key: FineType types it as something keys are drawn from (not a person or place name, contact detail, free text, date, boolean, or measured number), or, untyped, at least 90% of its values share one length or one pattern of letters, digits, and separators. An integer column's single width counts only when its values span at most ten times as many numbers as it has distinct values, because keys are handed out in sequence while a unique measure of one width spreads over its range.

## Folds

A reference folds into its host when exactly one column of one table points at it. Two tables pointing at a lookup make it shared; two columns of one table make it a role-playing lookup (such as origin and destination). Either way it stays a dataset of its own. A reference can fold into a bridge.

## Combinations

Tables combine when they share the same columns with compatible types and agreeing labels, and their names differ by one token: a year, a date (`2024-01`, `2024_01_31`, `202401`, `20240131`), a number, or a word. Checks run in this order:

| Kind | Evidence | Combined dataset |
|---|---|---|
| **Duplicate** | Identical rows both ways | One part kept |
| **Snapshot** | A year or date token; the first part's key overlaps across parts by at least half; key plus token is unique over the combined rows | Union with the token as a column; key is the entity key plus the token; role `snapshot` |
| **Partition** | Anything else | Union with the token as a column |

A word token (such as a region) or a bare number (`customers_1`, `customers_2`) names a part rather than a time, so its parts form a partition however much their keys overlap.

A combined dataset's source is the DuckDB query that builds it, measured through a view in Dovetail's own in-memory catalogue; its parts stay listed so downstream consumers can split them again. Joins between parts of one combination are dropped. A table carrying a snapshot's entity key has no foreign-key relationship to it, because that key is not unique there, but the carried key still counts as a pointer out during scoring.

## Design decisions

These rulings shape role scoring, folds, and combinations:

- **A score per role, not ordered rules or a black-box classifier.** Each role is a weighted sum of named evidence for it minus evidence against it, just as `relate` scores a join. Fixed tests checked in order cannot separate a confident call from a marginal one; a classifier cannot produce the evidence sentence every call must carry. A learned classifier can be compared against this baseline through the eval harness's `RoleScorer` trait.
- **Measurement runs inside DuckDB.** Dovetail attaches the database read-only to an in-memory DuckDB and writes its measurements into evidence tables (`column_evidence`, `table_evidence`, `edge_evidence`). Only those rows leave the database, feeding a pure Rust scoring function that needs no database and is unit-tested on hand-built rows. Dovetail's DuckDB extension wraps the same queries and scoring function ([duckdb-extension.md](duckdb-extension.md)).
- **FineType profiles before anything is scored.** Columns are typed by FineType's DuckDB extension, loaded from the release file Dovetail pins (`DOVETAIL_FINETYPE_EXTENSION`), with its model named by `FINETYPE_MODEL_DIR`. The community extension repository is not used because it serves one build per DuckDB version and cannot honour a version pin. The extension's version must equal the pin and a known-answer probe must pass; otherwise the run falls back to the model-free floor and says why. Typing runs single-threaded so the profile sample repeats across runs. One typing pass serves joins and roles alike.
- **One role per table.** An `orders` table is an event; its line items appear as relationships rather than a second role.
- **An audit timestamp does not turn an entity into an event.** A customers table with `created_at` stays an entity.
- **Row count alone does not make a reference.** A three-row `stores` table with city and region describes stores, so it is an entity.
- **Losing scores stay visible.** Consumers can inspect marginal calls directly (for example `event 0.82, entity 0.41`).
- **A reference folds only when exactly one table points at it.** It folds as one struct column named after the reference (`category STRUCT(name, ...)`) rather than prefixed flat columns. A shared lookup stays a dataset of its own. Dovetail records the fold; downstream materialisation compiles it, so unfolding is a metadata edit.
- **Combinations run first, roles second.** Joins are re-measured against the combined datasets rather than carried over from their parts.
- **Proposed nesting stays bounded.** Structs hold named groups (a folded lookup; later, columns sharing a prefix), numbered repeats (`phone1` to `phone3`) pivot long into their own table, and arrays hold only short lists of plain values with no identity. Only the fold struct is built so far.
- **Nested data is unpicked in DuckDB SQL.** Shredding uses DuckDB SQL (`json_transform`, `unnest`, `VARIANT`) rather than a custom parser, then feeds the same roles, evidence, and Ossie output. A nested column is never a join candidate, with or without unpicking, because it holds lists, records, or documents rather than key values. See [nested-unpicking.md](nested-unpicking.md).
- **Answer keys are reviewed before thresholds are tuned.** This keeps the scorer from overfitting to unreviewed labels.

## Evaluation corpus and baseline

`tests/role-corpus/README.md` documents the three evaluation tiers, how to fetch tiers 2 and 3, and how to run the eval; `tests/role-corpus/RESULTS.md` records the latest run. The README also covers the nested answer keys and reference SQL scripts checked by `nested_corpus` and scored by `nested_corpus_eval` ([nested-unpicking.md](nested-unpicking.md)).

| Tier | Data | Target |
|---|---|---|
| 1 | The retail stand-in fixture in the repo (`tests/role-fixtures/retail/`) | Exact under FineType's profile; CI runs it floor-only and profiled |
| 2 | 25 CTU databases with declared keys (321 tables) | Profiled role accuracy at least 60% (193/321), with join recall no lower than the baseline's 273/366; floor no lower than its baseline on either measure |
| 3 | 2,000 GitTables tables, each scored alone | Profiled unclear rate under 90%, with reference rate staying at 0% (a lone table has nothing pointing at it) |

The baseline recorded in `tests/role-corpus/RESULTS.md` after the initial corpus tuning:

| Tier | Typing | Role accuracy | Join recall | Unclear rate |
|---|---|---|---|---|
| 2 | floor | 147/321 (45.8%) | 269/366 (73.5%) | |
| 2 | profiled | 157/321 (48.9%) | 273/366 (74.6%) | |
| 3 | floor | | | 99.0% |
| 3 | profiled | | | 98.4% (21 snapshots, 10 entities) |

That initial tuning lifted tier 2 profiled accuracy from 151 to 157 correct and floor from 143 to 147, with join recall unchanged. Entities with a hire or birth date (`pubs.employee`, `financial.client`, `Mondial.organization`) stopped scoring as events, and small monthly snapshots (`Walmart_2014.features`, `Hockey.teamssc`) began scoring as snapshots. Tier 3 profiled calls 21 tables snapshots, up from 3.

## Open limits

- **Untuned starting thresholds.** Thresholds outside the initial corpus tuning remain starting values. The largest misses in tier 2 are tables whose audit column is missing from the audit list (`ModifiedDate`), snapshots keyed on three columns or on an integer year (the key search tries one column or a pair, and an integer year counts as a time column only when FineType types it as one), and links to a code with no table of its own, which carry one pointer and never score as bridges.
- **Entities with action-named dates.** An entity whose only date names an action also logged as an event (`customers.joined_on` with a repeating home-store pointer) still looks like an event. Counting inbound pointers against events would separate it, but would also miscall `orders`, an event its line items point at.
- **Untuned nested unpicking weights.** Nested unpicking is scored against one real set (`brewtrend`) with untuned weights; see [nested-unpicking.md](nested-unpicking.md) for its baseline and misses.
- **Wide lone tables are skipped.** A GitTables table with more than 1,000 columns is skipped; distinct-count planning on a 1,726-column table ran past ten minutes.

## See also

- [Dovetail README](../README.md) for installation, quick start, and command summary
- [Nested unpicking](nested-unpicking.md) for landing and shredding nested columns before role scoring
- [The Ossie model](ossie-model.md) for how table roles, folds, and combinations project into Apache Ossie YAML
- [The DuckDB extension](duckdb-extension.md) for querying `dovetail_roles`, `dovetail_folds`, and `dovetail_combinations` from SQL
- [Statistical foreign-key discovery](foreign-key-discovery.md) for the research baseline and scoring proposal for joins
- [meridian.online/docs/dovetail](https://meridian.online/docs/dovetail) for the product overview and walkthrough
