# dovetail

The modelling layer of meridian. dovetail discovers *how to load* unfamiliar
data and *how it relates*, then compiles those decisions into runnable,
auditable artifacts. It never executes a pipeline itself — it is a planner, or
more precisely a compiler: it builds a *load model* and a *relationship model*
from a pile of unfamiliar inputs and emits them to runnable or viewable targets.

meridian has four packages, each owning one job from raw data to insight:
finetype (understanding — profile data, infer column types), **dovetail**
(modelling — this repo), arcform (execution — run transformation pipelines),
brightfield (insight — interactive visualisation).

## Commands (the CLI surface)

- `dovetail survey <paths...>` — discover how to land files into DuckDB. Detects
  format and row-level structure, flags problems (oversized objects, hidden
  arrays, duplicate keys, non-loadable formats), and emits a Frictionless
  `datapackage.json` descriptor plus the executable load, a standalone `.sql`.
  An arcform `.yaml` for files that need a non-SQL step is planned, not built.
  A wrapped or nested JSON, NDJSON, GeoJSON or Parquet file is landed as rows
  through a bounded DuckDB probe; an XML file is landed through DuckDB's
  community `webbed` extension (downloaded on first use, reading every record as
  text with dovetail choosing the row element; left unread where `webbed` has
  no build). Read `docs/nested-unpicking.md`
  before changing how files are landed.
- `dovetail relate` — run relationship discovery across DuckDB tables to find
  candidate joins. Each edge carries evidence (value overlap, cardinality,
  finetype semantic-type agreement, name similarity), a confidence score, and a
  status (`suggested` / `accepted` / `rejected`). The canonical output is
  `foreignKeys` in the descriptor, and the constraint DDL is a projection of
  that. Only `accepted` edges compile to constraints.
  It also says what each table is (entity, event, reference, bridge, snapshot
  or unclear, every role scored, with its evidence), proposes folding a lookup
  into the one table that uses it, and combines tables that are one kind of
  thing split across files. Columns are typed first by FineType's DuckDB
  extension from the pinned release, or by the model-free floor when it is
  unavailable. The design, its rulings and the role corpus are in
  `docs/table-roles.md`. Where a table has nested columns, relate first
  proposes which hide tables of their own, which to neaten in place and which
  to keep, reports each decision, and prints a view for each proposed table
  ahead of the constraints; `--no-unpick` measures the tables as they are.
  Read `docs/nested-unpicking.md` before changing how nested columns are
  measured, proposed or rewritten. Read `docs/foreign-key-discovery.md` before
  changing relationship scoring, key-label rules, or dirty-join tolerances.
- `dovetail model --db <duckdb> --pass sample|full --out <file>` — write one
  Apache Ossie model across a DuckDB's tables: datasets, keys, typed fields,
  and relationships, with each table's role and each join's grade and evidence
  in Meridian's vendor extension. `--packages` names the datasets and types the
  fields from FineType's data packages; `--base` carries an explorer's decisions
  through untouched; `--verify` names the sample proposal the full pass
  verifies. The sample pass proposes from a bounded sample, quickly; the full
  pass re-measures on every row and rewrites only grades, evidence and
  measured facts. Paths are explicit and the output is a proposal file written
  atomically, never the explorer's model. The design, its rulings and the
  hand-off contract with Brightfield are in `docs/ossie-model.md`.
- `dovetail enrich <db> --lake <[alias=]path-or-url> [--lake ...]` — read each
  DuckLake catalogue's `meta.descriptors` and `meta.fields`, narrow candidate
  reference keys by FineType label and field constraints before reading lake
  data, confirm matches with a sampled semi-join, and report the suggested
  `LEFT JOIN` and enrichment columns (`--table`, `--column`, `--sample`,
  `--min-overlap`, `--json`). Read `docs/lake-enrichment.md` before changing
  how lake metadata is read or scored.
- DuckDB extension — `LOAD dovetail`, then `dovetail_columns`,
  `dovetail_relate`, `dovetail_roles`, `dovetail_folds`,
  `dovetail_combinations`, `dovetail_unpick` and `dovetail_enrich`, over a DuckDB file's path
  (and lake path/URL for `dovetail_enrich`), return what `relate` and `enrich`
  measure and decide as rows, from the same code. Built by
  `scripts/build-extension.sh`; read `docs/duckdb-extension.md` before
  changing it or what those functions return.
- Transform shim — pinned access to bundled tools so emitted scripts call
  dovetail's own vendored binaries: `dovetail jaq <program> <file>` (true
  passthrough to embedded jaq, NDJSON out).

## Design commitments

1. **Discovery-to-execution parity.** The transform tools used during discovery
   are byte-identical to the ones the emitted scripts call later.
2. **The plan is the artifact.** A conversion or relationship is a recorded,
   pinned, hand-runnable program in version control — not a one-off REPL action.
3. **dovetail decides; arcform and DuckDB execute.** The moment work becomes
   analytical transformation rather than ingestion, it belongs to arcform.
4. **Trust lives in the transform spec, not the executor** — a reviewer audits
   the jq program, not which binary ran it.
5. **Provenance is stamped, not implied** — every emitted artifact records what
   produced it and under which tool versions.

## Repo layout

Pure Rust, mirroring finetype: a reusable core library under a thin CLI.

- `crates/dovetail-core` (lib) — `detect`, `transform`, `relate`,
  `enrich`, the plan model, `emit`, `eval`, and `sql_tables` (the rows the
  DuckDB extension returns). Nested data: `landing` (survey's probe),
  `nested_type`, `nested_evidence`, `nested_profile`, `unpick` (the proposer),
  `unpick_sql`, `unpick_run` (the rewrite), `derived`, `nested_key` and
  `nested_eval`. Unit-testable; leaves room for an MCP server later.
- `crates/dovetail` (bin) — thin CLI over the core.
- `crates/dovetail-duckdb` (cdylib) — the DuckDB extension, a Cargo workspace
  of its own (the root lists it under `exclude`), because it calls the DuckDB
  that loads it and cannot share a build with the bundled one.

Bundled transform crate: `jaq` (JSON).

DuckDB is 2.0.1, through the `duckdb` crate at `=1.20001.0`. Brightfield links dovetail and must pin the same spec, since Cargo cannot link two `libduckdb-sys` versions, so the two pins move together. dovetail-core takes it without `bundled`; the `dovetail` crate and dovetail-core's tests add `bundled`, and the extension adds `loadable-extension`. The bundled build must report `v2.0.1`, since DuckDB fetches extensions from a path named after its version string; `the_bundled_duckdb_is_2_0_1` in `tests/duckdb_engine.rs` checks it. The dev profile turns debug info off for `libduckdb-sys`, because from 1.20000.0 it switches on DuckDB's `DEBUG` verification paths.

Before writing code that reads SQL (parsing, tokenising, tracing column sources, classifying keywords, reading output schemas, profiling, or sniffing CSVs), check the DuckDB SQL-reading reference guide in the project's private planning repo (search for `duckdb sql reading`) and use DuckDB's own functions (`json_serialize_sql`, `json_deserialize_sql`, `json_serialize_plan`, `sql_tokenize`, `duckdb_keywords()`, `DESCRIBE`, `SUMMARIZE`, `sniff_csv`) where they fit; state in the pull request why any hand-written reading is needed.

## Build and test

```bash
cargo build --workspace           # full build
cargo test  --workspace           # full test suite (bundles DuckDB — first build is slow)
cargo test -p dovetail-core --no-default-features   # structure layer only, skips the finetype-model ML stack
cargo build --release             # size-optimised release profile (strip + thin LTO)
scripts/build-extension.sh        # the DuckDB extension; prints the stamped file's path
DOVETAIL_EXTENSION=<that path> cargo test -p dovetail-core --test duckdb_extension
```

The `finetype-guided` feature (on by default) pulls the candle-backed column
classifier via `finetype-model`; `--no-default-features` drops it for fast
iteration on the structure layer.

## finetype dependency

dovetail consumes finetype as an **in-process library dependency**:
`finetype-core` and `finetype-model` are git dependencies on the public
finetype repo, pinned by full commit `rev` under `[workspace.dependencies]` in
the root `Cargo.toml`, with the matching FineType release `tag` and HuggingFace
`model-revision` declared under `[workspace.metadata.finetype]`. Pinning by
commit keeps builds immutable even if a tag moves upstream. `finetype-core`
carries the light structure/schema primitives and the authoritative Frictionless
type map (`frictionless_for`); `finetype-model` carries the candle column
classifier used by the finetype-guided detector.

Cargo fetches that commit from GitHub, and `Cargo.lock` records the same commit
it resolved to. To inspect the commit recorded in `Cargo.lock`:

```bash
awk '/^name = "finetype-core"/{f=1} f && /^source = /{print; exit}' Cargo.lock
```

A checkout at `../finetype` is not an input to the build, so editing it changes
nothing here. Moving to a new finetype version is a source edit: update `rev` on
both crates in `[workspace.dependencies]` and `tag` (plus `model-revision` when
the model changes) in `[workspace.metadata.finetype]` in the root `Cargo.toml`,
re-resolve without building (`cargo metadata --format-version 1 >/dev/null`,
then the same with `--manifest-path crates/dovetail-duckdb/Cargo.toml` for the
extension's own lock), and commit `Cargo.toml` and both `Cargo.lock` files
together with the work that triggered it.

The release tag is the FineType release whose attached DuckDB extension dovetail loads, so survey's in-process classifier and the extension type a column the same way. It is meant to move together with Brightfield's `FINETYPE_TAG` (`packaging/finetype-pin.env`). No check compares the two, so whoever moves one checks the other. The release's extension loads only under the file name `finetype.duckdb_extension`, since DuckDB derives its entry point from the file name. To check a release file against the pin, run `DOVETAIL_FINETYPE_EXTENSION=<file> cargo test -p dovetail-core --no-default-features --test duckdb_engine`. A model-backed eval (`DOVETAIL_FINETYPE_MODEL_DIR`) needs a model directory holding `validation_snapshot.json`; without it the model reads the current published validation rules rather than the frozen ones, and its results move for a reason that is not the pin. FineType's `download-model.sh` may not fetch it, so copy it from the tag's `models/<model>/` when it is missing.

## Style — how to write for the author

The author reads fast and decides faster; write so they can act, not parse.

- **Lead with the answer** or the recommendation. Don't restate the question,
  don't apologise, don't park the conclusion behind context.
- **One action, imperative voice.** *"Run X on Y"*, not *"it might be worth
  considering perhaps X."* If a call rests on an assumption, name it inline
  rather than sanding the recommendation into mush. One action per response, not
  a menu — if two paths genuinely matter, lay them out *and* pick one.
- **Keep it short.** Three reasons is a ceiling, not a target. Detail belongs
  available on request, not dumped up front.
- **Plain words.** Words a peer outside the project would understand; define a
  term of art the first time you use it. No corporate hedging, no jargon.
- **Tone.** British English. Direct, warm, never chatty — no performative
  formality, no peppy enthusiasm, no clinical cold.
