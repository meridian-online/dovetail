# Nested unpicking

Real files are often nested: an API response wraps its rows in an envelope, a catalogue stores dependencies as lists of names, or an event stream changes payload shape by event kind. Dovetail handles nested data in two stages, using DuckDB SQL for reading and reshaping:

1. **Landing (`dovetail survey`):** probes a wrapped or nested file and emits DuckDB SQL to load it as rows. For XML, Dovetail scans only the tag structure (bounded in bytes, via `quick-xml`) to choose the row element passed to DuckDB's community `webbed` extension, and never parses XML values itself.
2. **Unpicking (`dovetail relate`, `dovetail model`, and the DuckDB extension):** scores every nested column to decide whether it hides its own table, should be neatened in place, or belongs nested, then runs role scoring, foreign-key discovery, folds, and combinations over the result ([table-roles.md](table-roles.md)).

The boundary with FineType is value-shaped versus relational. FineType classifies what a value is (including text leaves inside a struct, list, or map) without reshaping tables; Dovetail decides where the rows live and which nested columns are tables of their own.

## Use it

All commands below run from the repository root.

### 1. Land a wrapped JSON file

Survey the repository's API envelope fixture (`tests/fixtures/nested/envelope.json`) to see the landing steps, generated DuckDB SQL, and Frictionless descriptor:

```sh
dovetail survey tests/fixtures/nested/envelope.json
```

`survey` detects that `envelope.json` wraps 40 flat records under `results`, unwraps them into rows, and folds the remaining `meta` fields into a `header` struct. Other landing fixtures live in `tests/fixtures/nested/` (`map-of-maps.json`, `events.ndjson`, `places.geojson`, `places.json`, `nested.parquet`, and `records.xml`).

### 2. Unpick nested columns in DuckDB

Load the nested orders fixture (`customers`, `products`, and 200 `orders` carrying structs, lists, key-value pairs, and an XML-style text struct) into DuckDB and run `dovetail relate`:

```sh
duckdb nested-orders.duckdb < tests/role-fixtures/nested-orders/build.sql
dovetail relate nested-orders.duckdb
```

`relate` proposes two derived tables (`orders_line_items` and `orders_related_skus`), keeps `shipping_address` and `tags` nested, neatens three columns in place (`attributes`, `billing_contacts`, `note`), prints runnable `CREATE OR REPLACE VIEW` statements for the proposed tables, and scores roles and joins over the unpicked schema (excerpt of the `Nested columns:` summary):

```text
Nested columns:
(extract, simplify and keep are dovetail_unpick's extract_table, simplify_or_repack and keep_nested)
orders.attributes  simplify (repack_struct)  6 distinct keys, at most 1 per key in a row, 100% reused across rows: repack into a struct
orders.billing_contacts  simplify (collapse_singleton)  always one record: collapse the list to it
orders.line_items  extract → orders_line_items (list_of_records)  extract orders_line_items as a list_of_records table: extracting scores 0.80, at least 0.2 ahead of keeping (0.35) and neatening (0.00)
orders.note  simplify (unwrap_text)  unwrap its #text field in place
orders.related_skus  extract → orders_related_skus (list_of_keys)  extract orders_related_skus as a list_of_keys table: extracting scores 0.90, at least 0.2 ahead of keeping (0.35) and neatening (0.00)
orders.shipping_address  keep (struct)  a struct of named attributes (street, city, postcode)
orders.tags  keep (list)  its values are no table's keys: a bag of codes
```

Pass `--no-unpick` to inspect the tables as they landed:

```sh
dovetail relate nested-orders.duckdb --no-unpick
```

Remove the scratch database when you finish:

```sh
rm -f nested-orders.duckdb
```

## Stage 1: landing

`dovetail survey` passes `.json`, `.jsonl`, `.ndjson`, `.geojson`, `.parquet`, and `.xml` files to `landing::land` before running its flat detector. For non-XML files, the probe opens an in-memory DuckDB on one thread, reads at most `PROBE_ROWS` (`10,000`) rows (except for step 5's validation scan), and never installs or autoloads extensions (`json` and `parquet` are compiled into the bundled DuckDB). For XML, Dovetail explicitly installs and loads DuckDB's community `webbed` extension on first use (the sole exception to installing nothing), while keeping `autoinstall_known_extensions` and `autoload_known_extensions` off.

Landing evaluates five rules in order:

1. **Reader.** `read_parquet` for Parquet, `read_json` with `format = 'newline_delimited'` for NDJSON, `read_json` for JSON, and `read_xml` (through `webbed`) for XML. A GeoJSON `FeatureCollection` uses `geojson = true` under either `.geojson` or `.json`, so both land identical rows (one per feature, with DuckDB core `GEOMETRY`).
   - **XML record selection and `webbed` provenance.** `xml_record::pick_record_element` scans the tag tree (soft cap `XML_SCAN_SOFT_BYTES`, 8 MiB; hard cap `XML_SCAN_HARD_BYTES`, 32 MiB) using local element names and picks the repeating non-mixed element with fields whose ancestors each occur once and hold no mixed content. It prefers structured elements with child elements over short attribute-only tags (such as Atom `<link/>`), while counting large attribute-only lists (`>= ENVELOPE_MIN_RATIO`, 20, such as OpenStreetMap `<node/>` beside `<way>`) alongside structured lists; when no structured list repeats, standalone attribute-only lists whose parent holds only attribute-only lists compete instead (when only one exists and it would leave sibling elements outside its path, it requires at least `ENVELOPE_MIN_RATIO` entries so ECB daily rate tables land while short wrapped `<links>` or `<media:group>` beside a single `<entry>` or `<title>` stay at the root). Likewise, a lone short structured candidate (`< ENVELOPE_MIN_RATIO`) nested beneath two or more ancestor levels carrying sibling elements stays at the root rather than dropping the single record. The document stays one row at the root element when no eligible list repeats or when two or more lists repeat in the winning tier (such as Maven `pom.xml` or two attribute-only lists). When a chosen repeating element leaves non-`xmlns` ancestor attributes (such as `/Envelope/Cube/Cube/@time`) or sibling elements (such as RSS channel metadata) outside its path, the report and `.sql` header name them (`leaves out: ...`); when a repeating element is chosen after the scan hit the byte cap, the step notes that only the scanned prefix was inspected (root and crowded outcomes do not carry a truncation note). `webbed` is downloaded on first use without asking, recorded by version and SHA-256 in the report, `.sql` header, and state file (checked in order: `$DOVETAIL_WEBBED_STATE`, `$XDG_STATE_HOME/dovetail/webbed.json`, `%LOCALAPPDATA%\dovetail\webbed.json` on Windows, or `$HOME/.local/state/dovetail/webbed.json`), and warns in the report and on stderr when the version or binary hash changes or differs from `WEBBED_TESTED_VERSION` (the `.sql` header carries only stable provenance: version, SHA-256, and any mismatch against `WEBBED_TESTED_VERSION`, so re-surveying emits identical SQL). The probe runs with `sample_size := 10000, all_varchar := true`; the emitted load runs `INSTALL webbed FROM community; LOAD webbed;` and `read_xml(<file>, record_element := <chosen>, inference_mode := 'sax', all_varchar := true)` so every record is scanned as text and no late field is lost.
2. **Envelope.** A `.json` file that is a single document whose first byte is `{`, holding a list of objects, lands one row per element with the document's remaining fields folded into a `header` struct. One-element arrays, NDJSON, and GeoJSON are never envelopes. If the document holds a second list of objects with at least `ENVELOPE_MIN_RATIO` (`20`) elements, unwrapping would duplicate that second list onto every row, so landing leaves it as one row and notes which lists stopped it (`not unwrapped: ...`) for unpicking to handle as lists. Shorter secondary lists (such as pagination links) ride in `header`.
3. **Explosion re-probe.** If a struct has `EXPLOSION_MIN_FIELDS` (`20`) or more fields, the probe re-reads with `map_inference_threshold = 1` and keeps that load when it shrinks those columns' type text by at least `COLLAPSE_MIN_RATIO` (`4.0`). Because the setting applies to the whole file, the report names every column whose inferred type changed, including small structs of uniform values that became maps.
4. **Discriminated union.** A struct column where at least `UNION_MIN_SPARSE_SHARE` (`0.8`) of fields are NULL on more than `SPARSE_NULL_SHARE` (`0.8`) of rows, and whose populated fields are predicted by a low-cardinality text column (`UNION_MIN_EXPLAINED` `0.9` of populated values in each field's primary kind; at most `UNION_MAX_KINDS` `64` kinds and fewer than half the probed rows), is read as `JSON` and cast to `VARIANT` so each row retains only its own keys. Multiple mostly NULL struct columns predicted by that discriminator are tagged with it and landed as inferred.
5. **Records by key.** A top-level struct column not cast to `VARIANT` in step 4 is read as `MAP(VARCHAR, JSON)` when its field names are data that DuckDB could not infer as a map: at least `VALUE_NAMES_MIN_FIELDS` (`3`) fields are structs with the rest all NULL, the fields do not share one type, and at least `KEYED_MIN_SHARED` (`0.8`) of the records' own field names (counted once per record) appear on at least half of the records. Homebrew's per-platform `variations` is an example: 16 platforms overriding different subsets of fields. Values stay `JSON` so late-appearing keys still land. Any such column is removed from tagged unions found in step 4, which are re-measured without it. Before choosing `MAP(VARCHAR, JSON)`, landing scans that one column across the whole file (the only scan past `PROBE_ROWS`); if any value is not a JSON object (such as an array or scalar), the column lands as inferred. Structs whose fields share one type are left to unpicking, which already reads value-named structs. Unwrapped envelope rows and non-top-level structs are excluded from steps 4 and 5.

Flat files return `None` from `land` and proceed to the flat detector unchanged. Landed files emit DuckDB SQL plus a Frictionless descriptor built from the probe's columns (`object` for struct, map, JSON, or variant; `array` for list; semantic types on scalar columns sampled over `TYPING_SAMPLE_VALUES`, `50` values each).

### Emitted `.sql` header notes and XML fallback

The emitted `.sql` header records Dovetail's version, DuckDB's version and source ID, the source path, each landing step, and whichever operational notes from `landing::notes()` apply to that load (printed one per line in the report as well):

- **Parquet loads** carry no operational notes.
- **XML loads** carry one note stating that the descriptor lists columns found in the first `10,000` rows (or the whole file when smaller), while the emitted load scans every record as text (`inference_mode := 'sax', all_varchar := true`) so late fields are not lost.
- **JSON loads** always carry the full-file inference note (`sample_size = -1`, so the landed table may hold columns or fields absent from the `10,000`-row descriptor or wider types), plus whichever of these apply:
  - A two-pass `VARIANT` note when union columns are read as `JSON` in a second pass and joined by position (`preserve_insertion_order = true`).
  - A two-pass records-by-key note when `MAP(VARCHAR, JSON)` columns are read in a second pass and joined by position (`preserve_insertion_order = true`).
  - A probe row-skipping note when DuckDB met rows that did not fit the shape of the first `10,000` rows or could not be parsed and the probe skipped them (the emitted load skips no rows, infers over the whole file, and stops only on an unparseable row).

Separately, XML failures emit no SQL and route through `survey` to suggest-and-confirm with the reason via two `LandingError` variants:

- When `webbed` has no build for the platform (such as Intel Macs) or cannot be installed or loaded, `land` returns `LandingError::Held`.
- When `webbed` loads but DuckDB fails to read a malformed `.xml` file, `land` returns `LandingError::DuckdbWithContext`, so the report still prints the `webbed` extension step and any version or hash drift warnings, plus the `record_element` step when the tag scan finished or reached its byte cap without hitting a parse error (if the scan itself hits a parse error within the scanned prefix, no `record_element` step is printed).

## Stage 2: unpicking

`dovetail relate`, `dovetail model`, and every DuckDB table function except `dovetail_enrich` unpick any database holding a `STRUCT`, `LIST`, `MAP`, `JSON`, or `VARIANT` column before measuring columns, joins, or roles. Databases with no nested columns follow the flat path unchanged. Pass `--no-unpick` on `relate` or `model` to measure tables as they landed.

Unpicking rewrites the session's `src` catalogue. The source DuckDB file is attached read-only, `src` becomes an in-memory catalogue containing a view per table, and `unpick_run::apply` runs up to `UNPICK_ROUNDS` (`2`) rounds:

1. **Measure.** Every nested path of every table (and in round 2, of tables created in round 1) is measured through structs down to `NESTED_MAX_DEPTH` (`4`) levels into `NestedColumnEvidence` rows: shape, populated row count, list lengths (min, median, p95, max, fixed length), map commonest-key share (over every row, never a sample), value kinds inside `JSON`/`VARIANT`, sibling-list alignment counts, element/key types, struct fields, value-like field names, key overlaps against candidate keys of all tables, inner IDs in lists of records, parallel/sibling lists, key-value structure, and discriminators. Only these summary rows leave DuckDB and are written to `memory.nested_evidence` once the rewrite commits.
2. **Detect envelopes (round 1 only).** A base table with `ENVELOPE_MAX_ROWS` (`1`) row and one outermost path holding at least `ENVELOPE_MIN_RATIO` (`20`) times as many record elements as rows (a list of structs or maps, or a map or value-named struct whose values are structs or lists of structs; never a path sitting beside a scalar `#text` sibling, the `inline_markup` case) is replaced under its own name by those elements as rows, with its other columns folded into `HEADER_COLUMN` (`header`). A long list of scalars on one row (such as model weights) is not an envelope. A map of lists unpacks both levels; keys with empty or NULL lists produce no rows and are named in the decision (`"2 keys of formulae hold an empty or NULL list, so no row here: f3, f7"`). If an envelope's SQL fails to bind, the table is scored normally. Element fields colliding with the envelope path's root segment or `header` take `_2` suffixes (`results_2`, `header_2`), while fields like `meta` stay distinct from `header.meta`.
3. **Propose.** `unpick::propose` scores every path purely from the evidence rows, table keys, and any explorer rejections.
4. **Rewrite.** `src` is rewritten in one transaction: base relations move to `src.unpick_base`, rewritten tables become views of their original names over their bases, and proposed tables appear as views beside them. Sampled sessions also create views over the full tables in `src.unpick_full`.

Discovery then runs over `src` unchanged so proposed tables receive keys, joins, and roles like any other table. After the rounds finish, text leaves of kept or neatened columns are typed (up to `NESTED_LEAVES_MAX`, `200`, per table): via FineType's `finetype_detail` tree in profiled sessions (`UnpickRun::typing = profiled`), or via the deterministic floor (`deterministic_semantic_type` on a fixed-seed single-threaded reservoir sample of up to `LEAF_SAMPLE`, `1,000`, non-null values; `typing = floor`).

### The three actions

Every nested path scores three actions: `extract_table`, `simplify_or_repack`, and `keep_nested`. Keeping starts at `KEEP_PRIOR` (`0.35`); the others start at `0`.

- Extraction wins only when it leads both other scores by at least `EXTRACT_MARGIN` (`0.20`).
- Neatening wins only when it leads keeping by at least `SIMPLIFY_MARGIN` (`0.10`) and beats extraction.
- Ties and marginal leads keep the column nested. Each applied weight adds a sentence to the decision's evidence, deciding sentence first.

| Evidence for extracting a table | Weight |
|---|---:|
| A list's values match another table's keys (`EXTRACT_KEYS`) | 0.6 |
| A list's elements are records of two or more fields, or one field that identifies or points (`EXTRACT_RECORDS`) | 0.3 |
| A field inside the elements identifies them or points at a table (`EXTRACT_INNER_ID`) | 0.2 |
| Some rows hold more than one element (`EXTRACT_MULTIPLE`) | 0.3 |
| A map's keys or a struct's field names are data values (`EXTRACT_VALUE_NAMES`) | 0.4 |
| A list's lengths align row for row with a sibling in a zipped group (`EXTRACT_PARALLEL`) | 0.3 |

A list's values match another table's keys when at least `KEY_OVERLAP_MIN` (`0.80`) of distinct elements appear in that key, FineType labels do not conflict (both profiled or both floor-typed), and for integer values (which match dense keys by chance) the list name shares a whole word with the key column or target table name (`is_real_pointer`, ignoring generic words `id`, `ids`, `key`, `keys`, `code`, `no`, and `num`, splitting words on punctuation and case transitions).

#### Extraction kinds (`ExtractKind`)

| Kind | Description | Proposed key |
|---|---|---|
| `envelope` | One-row table's long list of records, replacing the table under its own name | None of its own |
| `list_of_keys` | List of another table's key values (a bridge, such as `versioned_formulae`) | Parent pointer, item (read `SELECT DISTINCT`) |
| `list_of_records` | List of structs or maps with multiple elements in some rows (`line_items`) | Globally unique inner ID; else parent pointer + inner ID unique per parent; else parent pointer + `position`. An inner ID must be non-null on every element. |
| `map_keys` | Map whose keys are data values (`local_patch_checksums`) | Parent pointer, `key` |
| `homogeneous_struct` | Struct of three or more same-typed fields whose names are data values (`bottle.stable.files`) | Parent pointer, `key` |
| `zipped_arrays` | Sibling lists whose lengths agree row for row (`conflicts_with` + `conflicts_with_reasons`), unnested in lockstep | Parent pointer, `position` |
| `combined_siblings` | Sibling lists with one element type and target (`dependencies`, `build_dependencies`), combined with a `kind` column | Parent pointer, `kind`, plus item (for key lists) or `position` (for record lists) |
| `subtype_array` | List of records populated only for specific values of a discriminator column, carrying that discriminator | Same as `list_of_records` |

#### Neatening kinds (`SimplifyKind`)

- `unwrap_struct`: single-field struct (`ruby_source_checksum`) replaced by its inner field.
- `unwrap_text`: XML-style `#text` struct with attributes replaced by its text.
- `collapse_singleton`: list holding at most one struct per row replaced by `<path>[1]`.
- `repack_struct` and `repack_map`: list of `{key, value}` pairs repacked into a struct (one field per key) or a map.

### Guards

A guard marks a shape that must not become a table. It adds `KEEP_GUARD` (`2.0`) to `keep_nested` (exceeding any extract score) and records its name in `guard`. Guards that also allow neatening add the same weight to `simplify_or_repack` so neatening still competes against `KEEP_PRIOR`.

| Guard | Fires on | Example | Result |
|---|---|---|---|
| `rejected` | Path listed in `--base`'s `rejected_extractions` | | Kept |
| `no_populated_rows` | NULL or empty on every measured row | Empty `tags` | Kept |
| `bounded` | Struct with more than `NESTED_MAX_FIELDS` (`1,000`) fields, or parent with more than `PARALLEL_MAX_SIBLINGS` (`32`) sibling lists | | Kept |
| `discriminated_union` | `VARIANT` or `UNION`, or a discriminator-explained struct with no list beneath it | Event `payload` | Kept |
| `text_struct` | Struct containing a `#text` field | `PMID`, `ArticleTitle` | `unwrap_text` |
| `inline_markup` | Nested column sitting beside a scalar `#text` sibling (inside a `TextStruct`, or in a table with a top-level scalar `#text` column) | `ArticleTitle.sub`, `AbstractText.i`, `AbstractText.math` | Kept when top-level; dropped when its `TextStruct` parent unwraps to `#text` |
| `attribute_struct` | Struct whose field names are not data values | `versions`, `urls` | Kept; single-field structs take `unwrap_struct` |
| `inverted_index` | Map to integer lists with at least `INVERTED_INDEX_MIN_KEYS` (`100`) distinct keys | `abstract_inverted_index` | Kept |
| `option_bag` | Small map whose keys point at no table (at most `OPTION_BAG_MAX_KEYS` `100` distinct keys, median at most `OPTION_BAG_MAX_ENTRIES` `4` entries per row, commonest key on at least `OPTION_BAG_MIN_KEY_SHARE` `0.5` of rows) with heterogeneous `JSON`/`VARIANT` values or text values | `url_specs`, `environment_variables` | Kept |
| `singleton_list` | Never more than one element per row | FHIR `telecom` | Kept; lists of structs take `collapse_singleton` |
| `numeric_tuple` | Fixed-length numeric list of length 2 to `TUPLE_MAX_LEN` (`4`) | Coordinates | Kept |
| `code_bag` | List of values that match no table's keys | `aliases`, `package_ndc` | Kept, unless zipped with a sibling |
| `small_pair` | Key-value list, or two-field list of structs where neither field points at a table | OpenTelemetry `attributes` | Key-value list repacks; otherwise kept |
| `failed` | Rewrite failed to build or bind in DuckDB (set by `unpick_run`, not the proposer) | | Kept |

The maximum possible extract score is `1.2` (a multi-element list of keys that zips); a list of records reaches `1.1`, and a map or struct reaches `0.7`. Guarded paths gain no extract weight (except a `code_bag` riding in a zipped group, which sheds its guard first), so keeping a guarded path scores `2.35` and always beats extraction.

#### How `option_bag` judges map values

Recurring keys alone do not identify a bag of options: translations (`{"en": ..., "fr": ...}`), per-period figures, and per-platform maps recur too. `option_bag` checks values as well as key counts (with commonest-key share counted across every row, never sampled):

- **Heterogeneous `JSON` or `VARIANT` values** (more than one non-null kind across text, object, array, number, and boolean) signal an option bag. All-text `JSON` values follow the text rule below; uniform values of another kind are not flagged as an option bag.
- **Numbers, booleans, dates, times, structs, maps, and lists** represent data by key or records by key and are never flagged as an option bag.
- **Text values** cannot be separated reliably from translations by measurement alone, so they are kept as the cheaper error (`"kept as a likely bag of options"` with measures) for the explorer to override when appropriate.

#### Key-value repacking rules

A key-value list whose key repeats within a row in the measured element sample is never repacked into either a struct or a map, because repacking would drop values; it skips the key-value guards and falls through to the remaining record-list rules (a two-field list pointing at no table is kept under `small_pair`, whereas a list with extra fields or a pointer can extract as a table). When no key repeats within a row in the sample, a key-value list with any populated field beyond key and value (`KeyValue::populated_extras`, such as `type` or `lang`) is kept nested under `small_pair`.

Otherwise, a repackable key-value list becomes a struct when it has at most `REPACK_STRUCT_MAX_KEYS` (`20`) distinct keys and at least `REPACK_STRUCT_MIN_KEY_REUSE` (`0.5`) of its keys appear on more than one row, and becomes a map otherwise. Before any repack is emitted, the rewrite scans every row of the session and keeps the list nested if full rows reveal either a repeated key missed by the sample (reporting the affected row count) or a populated extra field (reporting the field name and its row count).

Plain `JSON` columns and lists of lists stay nested with an evidence sentence and no guard. Paths inside an extracted path travel with that table; structs holding an extracted path are not neatened; paths inside a neatened path are not neatened twice; and a path inside a `TextStruct` that unwraps to `#text` is marked dropped with the unwrap and omitted from `kept_nested` rather than reported as kept in the rewritten table.

### Grouping, naming, and keys

#### Grouping parallel and sibling lists

Paths are scored individually, then grouped in two passes (zipping before combining; `subtype_array` never zips):

- **Parallel groups (`zipped_arrays`):** Sibling lists align when their lengths match on at least `PARALLEL_MIN_AGREEMENT` (`0.98`) of co-filled rows, both are filled on at least `PARALLEL_MIN_COFILLED_SHARE` (`0.5`) of rows filling either, and at least `PARALLEL_MIN_COFILLED_ROWS` (`5`) rows fill both. Below 5 co-filled rows (and never on 1 row), every row filling either list must fill both; they then align either when independent chance agreement raised to the row count is at most `0.5^5`, or (on 2+ rows) alongside a member that extracts alone. A parallel group zips when one member extracts alone, or when it has at least two lists, p95 length above `1`, and is not all fixed-length tuples up to `TUPLE_MAX_LEN`. Zipped members shed `code_bag` and gain `EXTRACT_PARALLEL`. Lists aligning on too few rows record why in their evidence.
- **Sibling groups (`combined_siblings`):** Extracting sibling lists with one element type and target (requiring `SIBLING_TARGET_MIN_OVERLAP`, `0.5`, for scalar lists) combine into one table with a `kind` column. Lists of records whose field names match but whose field types differ stay separate and explain why (`"not combined with patched: their records share field names but not types (score is DOUBLE here and VARCHAR there)"`).

#### Naming proposed tables

Proposed tables take `<parent>_<last_path_segment>`; combined tables take `<parent>_<singular_struct_or_shared_suffix>`. Collisions with existing tables or earlier proposals take `_2`, `_3`, and so on, so proposals never hide or replace existing tables.

Singularisation (`singular()` in `crates/dovetail-core/src/unpick/names.rs`) applies in this order:

1. Plurals of the 28 general singulars in `SINGULAR_WORDS` (`aws` to `yes`) lose `-es` (`statuses` -> `status`, `buses` -> `bus`).
2. Trailing words of two letters or fewer (`os`, `us`), endings in `-is`, `-ss`, or `-ous` (`analysis`, `address`, `various`), and entries in `SINGULAR_WORDS` stay unchanged.
3. Words longer than three letters ending in `-ies` change to `-y` (`dependencies` -> `dependency`, `categories` -> `category`, and `movies` -> `movy`).
4. Words ending in `-ae` change to `-a` (`formulae` -> `formula`).
5. Words ending in `-sses`, `-xes`, `-zes`, `-ches`, or `-shes` drop `-es` (`addresses` -> `address`, `boxes` -> `box`, `matches` -> `match`).
6. Remaining words ending in `-s` (other than `-ss`) strip their final `-s` (`files` -> `file`, `ids` -> `id`, `photos` -> `photo`, `related_skus` -> `related_sku`).

Join matching and parent-key ranking compare original, singularised, and `-s`-stripped forms, so imperfect singulars never lose a join.

#### Keys and pointers

A child points at its parent's preferred key: `id` or `<singular_parent>_id` first, then names ending in `id` or `key`, then remaining keys in schema order. Pointer columns take `<singular_parent>_<key>`, or `<key>` unchanged when it already contains the parent's name (`orders.id` -> `order_id`, `orders.order_id` -> `order_id`, `issues.number` -> `issue_number`).

Keyless parents supply `parent_row`: the base table's `rowid` (repeatable across runs) for file tables, or row numbers computed per build (flagged in model `warnings`) for derived parents.

Added columns (pointers, `position`, `key`, `kind`, `header`, `parent_row`) claim their names first; colliding record fields become `<name>_2` and are never keys or pointers. Second-round tables inherit their parent's composite key columns verbatim, suffixing any newly added `key`, `kind`, or `position` column (`key_2`, `kind_2`, `position_2`) and renaming colliding list items to their plural or `<item>_item`. All column names are settled once inside the proposal so SQL generation matches them exactly. JSON-typed key lists land items as text so pointers remain measurable.

### How the rest of Dovetail sees unpicked tables

- **Joins:** Every proposed pointer is submitted to `relate` regardless of name or typing. Parent pointers accept at confidence `1.0` (`"unpicked from <table>"`) while the parent key is unique, and grade normally otherwise (`"unpicked from <table>, but its key <column> is not unique"`). Target pointers from key lists add `UNPICKED_TARGET` (`0.6`, equal to `CONF_HIGH`) times overlap. Edge evidence carries `unpicked` (`parent` or `target`). Nested columns are never join candidates.
- **Roles:** Proposed tables carry their verified extraction keys and pointers; a table keyed by parent pointer plus one pointer to another table scores toward `bridge`.
- **`dovetail relate`:** Prints a `Nested columns:` section (one line per decision) plus `warning:` lines for incomplete steps. Printed SQL emits runnable `CREATE OR REPLACE VIEW` statements for proposed tables followed by constraints; rewritten tables and envelopes appear as commented queries so views do not shadow base tables, and joins involving derived columns appear as comments.
- **Frictionless descriptor (`--out`):** Derived resources omit `path` and carry `x-dovetailDerived` (`{database, sql}`).
- **DuckDB extension:** `dovetail_unpick(path)` returns one row per decision; `dovetail_columns` and `dovetail_relate` include a `derived` boolean. See [duckdb-extension.md](duckdb-extension.md).
- **Ossie model:** Nested extension keys and full-pass verification checks live in [ossie-model.md](ossie-model.md#nested-columns).

## DuckDB 2.0.1 behaviour

These five engine behaviours were measured on bundled DuckDB 2.0.1; the first three are pinned by `the_three_engine_constraints_hold` in `crates/dovetail-core/tests/landing.rs`. Check them first when upgrading DuckDB:

- **`read_json` cannot read `VARIANT` directly.** Specifying `VARIANT` in `columns` binds and fails on read (`Cannot read a value of type VARIANT from a json file`), and casting an inferred struct pads every row with NULLs for every other row's keys. Landing reads the payload as `JSON` and casts to `VARIANT`, which requires the two-pass load.
- **Outer `MAP` inference requires `map_inference_threshold = 1` when inner structs differ.** On SEC EDGAR company facts, thresholds of `200`, `50`, and `10` produce 1,567 `STRUCT`s (`122,898` characters of type text); threshold `1` collapses the column 563x to a 218-character three-level `MAP`.
- **`.geojson` files unwrap by default while `.json` copies do not.** Landing passes `geojson = true` for `FeatureCollection` documents under either extension so both land identical rows with core `GEOMETRY` and no spatial extension.
- **Parquet preserves nested types on all-NULL columns; JSON does not.** Parquet keeps `MAP(VARCHAR, VARCHAR)`, `VARCHAR[]`, and `GEOMETRY` on all-NULL slices where JSON infers `"NULL"` or `JSON[]` (`nested_parquet_keeps_its_types` pins the map and list cases).
- **DuckDB's C API exposes no vector layout for `VARIANT`.** It traverses `STRUCT`, `LIST`, `ARRAY`, `MAP`, and `UNION` children directly, but reports no children for `VARIANT`, so extensions cannot type inside `VARIANT` values.

## Limits

- **Derived descriptor resources omit `path` and `data`.** Strict Frictionless validators reject descriptors for nested databases because `x-dovetailDerived` replaces `path` (and `data: []` would misrepresent the table as empty).
- **Only the views block of `relate`'s SQL runs directly in DuckDB.** Constraint DDL (`ALTER TABLE ... ADD CONSTRAINT ... FOREIGN KEY`) is reference SQL that DuckDB does not accept, and rewritten tables appear as comments.
- **Nested leaves under `--packages` are floor-typed.** Data packages carry no nested leaf labels and `--packages` sessions do not load FineType's extension.
- **Neatenings inside proposed tables are not re-checked on the full pass** (noted in dataset `warnings`).
- **Landed tables may hold more columns or fields than the survey descriptor**, because JSON loads set `sample_size = -1` and XML loads run `inference_mode := 'sax'` while the descriptor reflects the `10,000`-row probe.
- **`VARIANT` and records-by-key loads read the input file twice** and join rows by position.
- **Single-document envelopes larger than DuckDB's `maximum_object_size`** fall back to the flat detector.
- **XML requires DuckDB's community `webbed` extension**, which is downloaded on first use and unavailable on some platforms (such as Intel Macs), where XML files route to suggest-and-confirm.
- **Dotted struct field names are unsupported.** Column paths join segments with `.`, so a field name containing `.` fails loudly rather than reading the wrong field.
- **Model `source` queries run as one `SELECT` with external access disabled**, preventing explorer datasets from reading files directly.
- **Failed unpicking falls back safely.** Per-table rewrite errors keep that table nested with guard `failed`; transaction errors roll back the round and record `UnpickRun::failed`; top-level errors fall back to the tables as landed with a warning (and `dovetail_unpick` emits one `action = 'failed'` status row per warning so failures are never confused with flat databases).

## Constants and code layout

### Module layout

| Module (`crates/dovetail-core/src/`) | Responsibility |
|---|---|
| `landing.rs` | Stage 1 bounded probe, `webbed` XML loading, and load SQL emitted by `survey` |
| `xml_record.rs` | Bounded streaming scan of an XML file's tag tree to pick `record_element` |
| `nested_type.rs` | DuckDB type-string parser and nested path enumeration |
| `nested_profile.rs` | Reads FineType's nested profile tree (`finetype_detail`) |
| `nested_evidence/` | Measures nested paths in DuckDB and writes `memory.nested_evidence` |
| `unpick/` | Pure scored proposer: constants, guards, grouping (`group.rs`), and naming (`names.rs`) |
| `unpick_sql.rs` | SQL generation for extractions and neatenings |
| `unpick_run/` | Multi-round session rewriter, envelopes (`envelope.rs`), leaf typing (`leaves.rs`), and `UnpickRun` |
| `derived.rs` | Tracks derived relations, `x-dovetailDerived`, printed views/constraints, and `derived` flags |
| `nested_key.rs` | Nested answer-key schema and loader |
| `nested_eval.rs` | Scores an unpicking run against a nested answer key |
| `ossie/` | Ossie model nested-column keys ([ossie-model.md](ossie-model.md)) |

### Constants

| Constant | Value | Module |
|---|---|---|
| `PROBE_ROWS` | 10,000 | `landing.rs` |
| `EXPLOSION_MIN_FIELDS` | 20 | `landing.rs` |
| `COLLAPSE_MIN_RATIO` | 4.0 | `landing.rs` |
| `UNION_MIN_SPARSE_SHARE` | 0.8 | `landing.rs` |
| `SPARSE_NULL_SHARE` | 0.8 | `landing.rs` |
| `UNION_MIN_EXPLAINED` | 0.9 | `landing.rs` |
| `UNION_MAX_KINDS` | 64 | `landing.rs` |
| `KEYED_MIN_SHARED` | 0.8 | `landing.rs` |
| `TYPING_SAMPLE_VALUES` | 50 | `landing.rs` |
| `WEBBED_TESTED_VERSION` | `v2.19.0` | `landing.rs` |
| `XML_SCAN_SOFT_BYTES` / `XML_SCAN_HARD_BYTES` | 8 MiB / 32 MiB | `xml_record.rs` |
| `MAX_TYPE_DEPTH` | 64 (deeper types read as plain values) | `nested_type.rs` |
| `NESTED_MAX_DEPTH` | 4 | `nested_evidence/mod.rs` |
| `NESTED_MAX_FIELDS` | 1,000 | `nested_evidence/mod.rs` |
| `ELEMENT_SAMPLE` | 100,000 (sampled, not marked bounded) | `nested_evidence/mod.rs` |
| `PARALLEL_MIN_AGREEMENT` | 0.98 | `nested_evidence/mod.rs` |
| `PARALLEL_MIN_COFILLED_ROWS` | 5 | `nested_evidence/mod.rs` |
| `PARALLEL_MIN_COFILLED_SHARE` | 0.5 | `nested_evidence/mod.rs` |
| `PARALLEL_MAX_SIBLINGS` | 32 | `nested_evidence/mod.rs` |
| `DISCRIMINATOR_MIN_EXPLAINED` | 0.90 | `nested_evidence/mod.rs` |
| `DISCRIMINATOR_MAX_DISTINCT` | 50 | `nested_evidence/mod.rs` |
| `DISCRIMINATOR_MIN_EMPTY` | 0.20 | `nested_evidence/mod.rs` |
| `SIBLING_TARGET_MIN_OVERLAP` | 0.5 | `nested_evidence/mod.rs` |
| `VALUE_NAMES_MIN_FIELDS` | 3 | `nested_evidence/mod.rs` |
| `KEEP_PRIOR` | 0.35 | `unpick/mod.rs` |
| `EXTRACT_MARGIN` | 0.20 | `unpick/mod.rs` |
| `SIMPLIFY_MARGIN` | 0.10 | `unpick/mod.rs` |
| `KEY_OVERLAP_MIN` | 0.80 | `unpick/mod.rs` |
| `REPACK_STRUCT_MAX_KEYS` | 20 | `unpick/mod.rs` |
| `REPACK_STRUCT_MIN_KEY_REUSE` | 0.5 | `unpick/mod.rs` |
| `TUPLE_MAX_LEN` | 4 | `unpick/mod.rs` |
| `INVERTED_INDEX_MIN_KEYS` | 100 | `unpick/mod.rs` |
| `OPTION_BAG_MIN_KEY_SHARE` | 0.5 | `unpick/mod.rs` |
| `OPTION_BAG_MAX_ENTRIES` | 4 | `unpick/mod.rs` |
| `OPTION_BAG_MAX_KEYS` | 100 | `unpick/mod.rs` |
| `EXTRACT_KEYS`, `EXTRACT_RECORDS`, `EXTRACT_INNER_ID`, `EXTRACT_MULTIPLE`, `EXTRACT_VALUE_NAMES`, `EXTRACT_PARALLEL` | 0.6, 0.3, 0.2, 0.3, 0.4, 0.3 | `unpick/mod.rs` |
| `SIMPLIFY_WRAPPER`, `SIMPLIFY_SINGLETON`, `SIMPLIFY_KEY_VALUE` | 0.5 each | `unpick/mod.rs` |
| `KEEP_GUARD` | 2.0 | `unpick/mod.rs` |
| `SINGULAR_WORDS` | 28 general singulars (`aws` to `yes`) | `unpick/names.rs` |
| `UNPICK_ROUNDS` | 2 | `unpick_run/mod.rs` |
| `ENVELOPE_MAX_ROWS` | 1 | `unpick_run/mod.rs` |
| `ENVELOPE_MIN_RATIO` | 20 | `unpick_run/mod.rs` |
| `HEADER_COLUMN` | `header` | `unpick_run/mod.rs` |
| `LEAF_SAMPLE` | 1,000 | `unpick_run/mod.rs` |
| `NESTED_LEAVES_MAX` | 200 | `unpick_run/mod.rs` |
| `UNPICKED_TARGET` | `CONF_HIGH` (`0.6`) | `relate.rs` |
| `TABLE_PRECISION_WEIGHT` | 2.0 | `nested_eval.rs` |

Weights are starting values unit-tested on hand-built evidence rows in `unpick/mod.rs` and are not tuned against `brewtrend`; they move only after more answer keys are reviewed.

## Design decisions

### Scope and approach

- **Two stages inside Dovetail, with scored proposals.** Landing lives in `survey`, unpicking lives in `relate` and `model`, and every decision is a scored, reversible proposal. A standalone flattening preprocessor was ruled out because kept columns would stay opaque to typing, splits could not be undone in the model, and key-overlap measurement would be duplicated. Casting every leaf to text was ruled out to preserve DuckDB's native nested types.
- **Records-by-key structs land as `MAP(VARCHAR, JSON)`.** DuckDB infers `MAP` only when inner record types align closely; adding one platform turned Homebrew's `variations` into a 16-field struct that `map_inference_threshold = 1` shrank by only 12%. Leaving it to unpicking would bake platform names into columns and drop fields unseen during probing.
- **Over-splitting is worse than under-splitting.** Keeping starts ahead (`KEEP_PRIOR = 0.35`), wins ties and marginal leads, and guards non-table shapes (`singleton_list`, `numeric_tuple`, `text_struct`, `inline_markup`, `inverted_index`, `code_bag`, `small_pair`, `attribute_struct`). A missed extraction costs one decision; a spurious table distorts the model.
- **All reading and reshaping uses DuckDB SQL.** Data reading and reshaping run in DuckDB so discovery and emitted SQL share one engine. XML reads through DuckDB's community `webbed` extension (`read_xml`, every value as text, full SAX pass); Dovetail scans only the tag tree in Rust (`quick-xml`) to choose `record_element` because `webbed` cannot inventory element paths without loading a DOM and guesses poorly on RSS envelopes and multi-list configuration files.
- **XML downloads `webbed` on first use and warns on drift.** Comparing `webbed` against an in-Dovetail XML-to-NDJSON converter on five real datasets (PubMed, Discogs labels, RSS, sitemap, and Maven `pom.xml`) showed nearly identical tables; the converter's speed lead did not justify owning an XML reader, character encodings, and declared entities, or breaking DuckDB-only re-execution. `webbed` is therefore the sole extension `survey` downloads on first use (recording version and SHA-256 and warning on drift). Because `webbed` exposes inline markup tags (`<i>`, `<sub>`, `<sup>`, `<math>`) beside `#text` (which already holds the full text), Stage 2 guards nested columns beside a scalar `#text` sibling with `inline_markup`. Platforms without a `webbed` build (such as Intel Macs) leave XML unread.
- **Out of scope here:** hoisting repeated embedded stubs (`actor`, `repo`) into deduplicated entity tables (requires an explorer-chosen history rule), spreading open-ended `{key, value}` lists into parent columns (silently widens tables on new keys), typing inside `VARIANT` (blocked by DuckDB's C API), and UI rendering in Brightfield.

### Landing

- **The non-XML probe is bounded and installs nothing.** At most `10,000` rows, one thread, in-memory, bundled `json` and `parquet`. Only the records-by-key check reads past `10,000` rows because failing at load time on a late non-object value costs more than a slower survey. XML is the sole installation exception (`webbed` downloaded on first use with `autoinstall_known_extensions` and `autoload_known_extensions` kept off). Discovery sessions in `relate` and `model` also disable both settings (unlike `enrich`; see [lake-enrichment.md](lake-enrichment.md)).
- **Emitted loads infer over every row (`sample_size = -1` for JSON; SAX full pass for XML)** so late-appearing keys never drop silently.
- **Envelopes are single-object `.json` files starting with `{`** with at most one long list of records (`ENVELOPE_MIN_RATIO`), folding remaining fields into `header`.
- **Two-pass `VARIANT` reads join by position.** Measured on DuckDB 2.0.1 across thread counts, compressed inputs, and up to 5 million rows with zero misalignment; the emitted SQL still sets `preserve_insertion_order = true` defensively.

### Proposing

- **Key-value lists repack to a struct up to 20 keys (with `>= 0.5` reuse), else a map.** A key repeating within a row in the measured sample rules out repacking altogether so the list falls through to the record-list rules; if the full-row rewrite check catches a repeated key missed by the sample or any populated extra field beyond key and value, the list stays nested.
- **Sampling long lists (`ELEMENT_SAMPLE`) estimates rather than triggers `bounded`.** Only wide structs (`> 1,000` fields) or excessive sibling lists (`> 32`) set `bounded`.
- **Sibling lists group only on shared targets**, and parallel lists align only on rows populating both (never on 1 row, and requiring 100% co-fill below 5 co-filled rows plus either chance exclusion or an extracting anchor).
- **Small heterogeneous option bags stay maps**, with text-valued bags kept as the safer default for explorer override.
- **Plurals follow explicit ending rules with true-singular protection.** `-ies` -> `-y`, `-ae` -> `-a`, `-sses`/`-xes`/`-zes`/`-ches`/`-shes` drop `-es`, and other trailing `-s` words strip `-s`, while short words, `-is`/`-ss`/`-ous` endings, and `SINGULAR_WORDS` stay protected (`taxis` and `apis` keep `-s`, `movies` -> `movy`, while join matching compares stripped forms too).
- **Integer pointers require a shared non-generic word** with the target table or key column so dense integers like `qty` never match sequential IDs by chance.
- **Child pointers take `<singular_parent>_<key>`** to avoid colliding with inner `id` fields; parent keys rank by name (`id`, `<table>_id`, `*id`/`*key`) before schema order.
- **Zipped and combined tables preserve every member's targets**, and `list_of_keys` reads `SELECT DISTINCT` so parent pointer + item remains a key.
- **Every proposal stamps its typing (`profiled` or `floor`).**

### Rewriting, relating, and scoring

- **Keyless file tables use `rowid` in a view** (no copy, repeatable across runs); derived keyless tables number rows per build and warn.
- **Flat databases run unchanged**, and `rowid` capture runs only on nested tables lacking their own `rowid` column.
- **Type strings always double-quote field names** so parsing stays stable across DuckDB keyword-table changes.
- **`DOVETAIL_UNPICK_FAULT` is debug-only**, so release binaries never inject synthetic faults.
- **Derived status (`derived` / `x-dovetailDerived`) is per relation, not per column**, matching across the CLI descriptor and DuckDB extension.
- **Scoring weights precision twice (`TABLE_PRECISION_WEIGHT = 2.0`)**, counts pointers only when `relate` accepts them, matches proposed tables by what they unpick rather than by table name, and never tunes weights against a single corpus set (`brewtrend`).

## What is held

- **Tier-2 nested corpus answer keys.** Five additional real-world answer keys sit under `tests/role-corpus/nested/` awaiting author review before any weight tuning: `overture_places.json` (Parquet keep-nested stress set), `github_archive.json` (event stream), `edgar_company_facts.json` (maps inside maps), `fhir_bulk.json` (multi-file FHIR bulk export), and `openfda_events.json` (API envelope). An XML corpus set remains separate work.

## Fixtures and evaluation baseline

### The orders fixture (CI)

`tests/role-fixtures/nested-orders/` builds customers, products, and 200 nested orders purely in SQL (no external files). Its answer key expects two extracted tables (`orders_line_items`, `orders_related_skus`), two kept columns (`shipping_address`, `tags`), and three neatenings (`attributes`, `billing_contacts`, `note`). Run its test suite with:

```sh
cargo test -p dovetail-core --no-default-features --test nested_fixture --test nested_eval --test unpick_run
```

### The `brewtrend` baseline (local)

`nested_corpus_eval`'s `brewtrend_baseline` lands Homebrew's six JSON files (`formula`, `cask`, `formula_30d`, `formula_90d`, `cask_30d`, `cask_90d`) via `landing::land`, runs floor-typed unpicking and role scoring, and evaluates against `tests/role-corpus/nested/brewtrend.json`. It skips in CI and when `DOVETAIL_CORPUS` is unset.

Fetch the corpus and run the baseline (replacing `<corpus_dir>` with a local directory):

```sh
DOVETAIL_CORPUS=<corpus_dir> scripts/fetch-role-corpus.sh brewtrend
DOVETAIL_CORPUS=<corpus_dir> DOVETAIL_UPDATE_RESULTS=1 \
  cargo test -p dovetail-core --no-default-features --test nested_corpus_eval -- --nocapture
```

`DOVETAIL_UPDATE_RESULTS=1` rewrites `# Nested baseline` in `tests/role-corpus/RESULTS.md` before assertions run so failing runs are still recorded. The test asserts invariants that must hold with untuned weights: every landing SQL runs, unpicking completes without failure or `failed` guards and produces at least one derived table, every derived SQL runs against the file alone, at least one proposed table matches the key, and nothing visible to the scorer is over-split. Precision and recall are recorded rather than asserted while key grouping awaits review.

The baseline recorded on 14 December 2026 (against Homebrew files fetched 13 December 2026, floor-typed, untuned weights):

| Metric | Score | Notes |
|---|---|---|
| Table precision / recall / F | `0.67` / `0.70` / `0.68` | 14 of 21 proposed tables match the key's 20 unpicked tables (22 tables total); up from `0.50` / `0.60` before option-bag and co-fill guards |
| Kept columns retained | `26/26` (lower bound) | Up from `23/26`; scorer matches kept columns by key table name and cannot see renamed second-round tables or unmatched install tables |
| Matched keys / pointers / roles | `12/14` / `16/19` / `11/14` | |
| Over-split | `0` | |

Remaining gaps against `brewtrend.json`:

- **Grouping differences (6 of 7 extra tables):** `versioned_formulae` combines with dependency lists (`formula_build_dependency` extra; `formula_dependency` and `formula_versioned` missed); `head_dependencies.*` combine under their own parent path (`formula_head_dependency`, `formula_uses_from_macos`, `formula_uses_from_macos_bounds`); `vulnerabilities.open` and `patched` become two subtype tables (`formula_open`, `formula_patched`; `formula_vulnerability` missed).
- **Second-round table kept in key (1 extra table):** `cask_language_variations.artifacts` (two sparse records on two casks) extracts as `cask_language_variations_artifacts`; the key keeps it nested despite extracting the same shape on `cask_artifact`.
- **Misses by construction:** the key's `formula_install` and `cask_install` each combine 30-day and 90-day install files (landed as four separate tables, with envelope rows excluded from proposals), and `cask_rename` holds one record per row in this fetch so `singleton_list` collapses it.

## See also

- [Dovetail README](../README.md) for installation, quick start, and command summary
- [Table roles](table-roles.md) for role scoring, folds, and combinations
- [The Ossie model](ossie-model.md) for nested-column wire keys and full-pass verification
- [The DuckDB extension](duckdb-extension.md) for `dovetail_unpick` and the `derived` column
- [meridian.online/docs/dovetail](https://meridian.online/docs/dovetail) for the product overview and walkthrough
