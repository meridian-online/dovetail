# Nested unpicking

Real files are often nested: an API response wraps its rows in an envelope, a catalogue holds its dependencies as lists of names, an event stream changes the shape of its payload with each event's kind. dovetail handles them in two stages. **Landing** (`dovetail survey`) reads a wrapped or nested file into DuckDB as rows. **Unpicking** (`dovetail relate`, `dovetail model` and the DuckDB extension) then decides, for every nested column, whether it hides a table of its own, should be neatened in place, or is best kept nested, and runs the existing roles, joins, folds and combinations over the result ([table-roles.md](table-roles.md)). Every read and every reshaping is DuckDB SQL; for XML, dovetail scans only the tag structure (bounded in bytes, via `quick-xml`) to choose the row element passed to DuckDB's `webbed` extension, and never parses XML values itself.

The boundary with FineType is value-shaped against relational. FineType answers what a value is, including a leaf inside a struct, list or map, without reshaping the table. dovetail answers where the rows are and which nested columns are tables.

The code:

| Module (`crates/dovetail-core/src/`) | What it does |
|---|---|
| `landing.rs` | Stage 1: the bounded probe, `webbed` XML loading, and the load SQL `survey` emits |
| `xml_record.rs` | Bounded streaming scan of an XML file's tag tree to pick `record_element` |
| `nested_type.rs` | Parses a DuckDB type string into a tree and lists a column's nested paths |
| `nested_profile.rs` | Reads the tree FineType's profile of a nested column returns |
| `nested_evidence/` | Measures every nested path in DuckDB and writes `memory.nested_evidence` |
| `unpick/` | The pure scored proposer: constants, guards, grouping (`group.rs`) and naming (`names.rs`) |
| `unpick_sql.rs` | The SQL for each extraction and neatening |
| `unpick_run/` | Applies the proposals to a session: rounds, envelopes (`envelope.rs`), leaf typing (`leaves.rs`), the `UnpickRun` record |
| `derived.rs` | What of a run the file does not hold as it is: the descriptor marking, the printed views and constraints, the `derived` column |
| `nested_eval.rs` | Scores a run against a nested answer key |
| `ossie/` | The model's nested keys; see [ossie-model.md](ossie-model.md) |

## Stage 1: landing

`survey` hands a `.json`, `.jsonl`, `.ndjson`, `.geojson`, `.parquet` or `.xml` file to `landing::land` before its own detector. For non-XML files, the probe opens an in-memory DuckDB, runs on one thread, reads at most `PROBE_ROWS` (10,000) rows, save for step 5's check, and never installs or autoloads an extension; `json` and `parquet` are compiled into the bundled engine. For XML, dovetail explicitly installs and loads DuckDB's community `webbed` extension on first use (the sole exception to installing nothing), while keeping `autoinstall_known_extensions` and `autoload_known_extensions` off. It decides, in this order:

1. **Reader.** `read_parquet` for Parquet, `read_json` with `format = 'newline_delimited'` for NDJSON, `read_json` for JSON, and `read_xml` (through `webbed`) for XML. A GeoJSON `FeatureCollection` is read with `geojson = true` under either file name, so a `.json` and a `.geojson` copy land the same rows, one per feature, with DuckDB's core `GEOMETRY`.
   For XML, `xml_record::pick_record_element` scans the tag tree (soft cap `XML_SCAN_SOFT_BYTES`, 8 MiB; hard cap `XML_SCAN_HARD_BYTES`, 32 MiB) using local element names and picks the repeating non-mixed element with fields whose ancestors each occur once and hold no mixed content (preferring structured elements with child elements over attribute-only tags such as Atom `<link/>`, and letting attribute-only repeats win only when their parent has no sibling elements and no structured records sit outside them, so inline tags in prose and metadata links are never chosen as rows), or keeps the document as one row at the root element when no element repeats or when two or more lists repeat in the winning tier (so multi-list configuration files such as Maven `pom.xml` stay one row). When a chosen repeating element leaves populated sibling elements outside its path (such as RSS channel metadata), the report and `.sql` header name them (`leaves out: ...`); plain wrappers carry no omission note. `webbed` is downloaded on first use without asking, recorded by version and SHA-256 in the report, `.sql` header, and state file (`$DOVETAIL_WEBBED_STATE` or `$XDG_STATE_HOME/dovetail/webbed.json`), and warns in the report and on stderr when the version or binary hash changes or differs from `WEBBED_TESTED_VERSION` (the `.sql` header carries only stable provenance: the version, SHA-256, and any mismatch against `WEBBED_TESTED_VERSION`, so re-surveying emits identical SQL). The probe runs with `sample_size := 10000, all_varchar := true`; the emitted load runs `INSTALL webbed FROM community; LOAD webbed;` and `read_xml(<file>, record_element := <chosen>, inference_mode := 'sax', all_varchar := true)` so every record is scanned as text and no late field is lost. Where `webbed` has no build (such as Intel Macs) or cannot be installed, `land` returns `LandingError::Held` and `survey` routes XML to suggest-and-confirm.
2. **Envelope.** A `.json` file that is one document whose first byte is `{`, holding a list of objects, lands one row per element; the document's other fields fold onto every row as one `header` struct. A one-element array, NDJSON and GeoJSON are never envelopes. A document that holds a second list of objects with at least `ENVELOPE_MIN_RATIO` (20) elements, the length that makes a one-row table an envelope to unpicking, is not unwrapped, since one row per element of one list would copy the other onto every row: it lands as its one row, and the report and the `.sql` header say which lists stopped it (`not unwrapped: ...`). Unpicking then finds two long lists on one row, which is no envelope either, and decides each as a list. A shorter second list (a page's few links) rides in the `header`.
3. **Explosion re-probe.** A struct of `EXPLOSION_MIN_FIELDS` (20) or more fields makes the probe read again with `map_inference_threshold = 1`; that load is kept when it shrinks those columns' type text by `COLLAPSE_MIN_RATIO` (4) or more. The setting applies to the whole file, so the step names every column whose shape it changed, a small struct of like values that became a map included.
4. **Discriminated union.** A struct column where at least `UNION_MIN_SPARSE_SHARE` (0.8) of the fields are NULL on more than `SPARSE_NULL_SHARE` (0.8) of rows, and whose populated fields a low-cardinality text column predicts (`UNION_MIN_EXPLAINED`, 0.9, of populated values in each field's most populated kind; at most `UNION_MAX_KINDS`, 64, kinds and fewer than half as many as the probed rows), is read as `JSON` and cast to `VARIANT`, so each row keeps its own keys. Several mostly NULL struct columns such a column predicts are tagged with it and landed as they are.
5. **Records by key.** A struct column step 4 did not read as `VARIANT` is read as `MAP(VARCHAR, JSON)` when its names are data that DuckDB could not infer a map from: at least `VALUE_NAMES_MIN_FIELDS` (3) of its fields are structs and the rest are all NULL, the fields are not all one type, and at least `KEYED_MIN_SHARED` (0.8) of the records' own field names, counted once per record, are on half of the records or more. Homebrew's per-platform `variations` is one: 16 platforms, some overriding a few fields and some many. Values stay `JSON`, so each record keeps only its own keys and one first seen after the probed rows still lands. Such a column is taken out of any tagged union step 4 found, which is then measured again without it. Before choosing the map, landing reads that one column over the whole file, the only read past `PROBE_ROWS`; when a value anywhere is not a map (an array, text), which would stop the load, the struct lands as inferred. A struct whose fields share one type is left for unpicking, which already reads its names as values. As with the VARIANT read, an unwrapped envelope's rows are not considered, and neither is a struct below the top level.

A file the probe finds flat returns `None` and goes to the detector, which emits exactly what it did before. A landed file is emitted as SQL with a Frictionless descriptor built from the probe's columns: a struct, map, JSON or variant column is an `object`, a list an `array`, and each scalar column gets the semantic type the detector gives it (`TYPING_SAMPLE_VALUES`, 50, values each).

The `.sql` header names dovetail's version, DuckDB's version and source id, the source path, each step and the notes below; the report prints one line per step and note.

- **The load reads every row.** Decisions are made on the probe, but the emitted load infers over the whole file (`sample_size = -1`), so a key first seen after the probed rows still lands. The landed table may therefore hold columns or fields the descriptor does not list, or a column of another type, and the header and report say so.
- **The VARIANT and records-by-key loads read the file twice.** Once inferring every column, once taking only the union columns as `JSON` and the records by key as `MAP(VARCHAR, JSON)`; each value is joined to its row by position. The SQL sets `preserve_insertion_order = true` first, and the header says the file is read twice.
- **A probe that trips** on rows that do not fit the first 10,000, or cannot be parsed, probes again skipping them and says so; the load never skips a row.
- **XML downloads `webbed` on first use and stays unread where no build exists.** Unlike `json` and `parquet`, `webbed` is a community extension that cannot be pinned by URL; dovetail records its version and SHA-256 on every run and warns when they change. Malformed XML and platforms with no `webbed` build (such as Intel Macs) route to suggest-and-confirm with the reason.

## Stage 2: unpicking

`dovetail relate`, `dovetail model` and every table function unpick a database that has a `STRUCT`, `LIST`, `MAP`, `JSON` or `VARIANT` column before anything else is measured. A database with none is attached and measured exactly as before. `--no-unpick` on `relate` and `model` measures the tables as they landed.

Unpicking is a rewrite of the session's `src` catalogue. The file is attached read-only; `src` becomes an in-memory catalogue with a view of each of its tables. `unpick_run::apply` then runs up to `UNPICK_ROUNDS` (2) rounds, each one:

1. **Measures** every nested path of every table (in a later round, of the tables the round before made) into `NestedColumnEvidence` rows: the column and each struct field below it, through structs only, to `NESTED_MAX_DEPTH` (4) levels. A row holds the shape, how many rows are populated, list lengths (min, median, 95th percentile, max, fixed length), for a map the share of its rows holding its commonest key (over every row, never a sample) and, for `JSON` or `VARIANT` values, the kinds of value it holds, for a list the siblings it aligns with on too few rows and those whose lengths agree but which are too seldom filled together, element and key types, struct fields, whether field names look like values, overlaps of the elements with each table's candidate key, inner identifiers of a list of records, parallel and sibling lists, a key-value shape and a discriminator. Only these rows leave DuckDB; they are written to `memory.nested_evidence` once the rewrite stands.
2. **Finds envelopes** (first round only): a table of the explorer's with exactly `ENVELOPE_MAX_ROWS` (1) row and exactly one outermost path holding at least `ENVELOPE_MIN_RATIO` (20) times as many elements as rows (a list, a map, or a struct whose field names are values, reached through struct fields; never a path beside a scalar `#text` sibling, the `inline_markup` case) is replaced under its own name by those elements as rows, its other columns folded onto every row as one struct column, `HEADER_COLUMN` (`header`). Only records make an envelope: a list of structs or of maps, or a map or value-named struct whose values are structs or lists of structs. A long list of plain values on one row (a model's weights) is a column of that row, decided as any other. A map of lists unpacks both levels, as Homebrew's install analytics need; a key whose list is empty or NULL has no row, and the decision names those keys ("2 keys of formulae hold an empty or NULL list, so no row here: f3, f7"). An envelope whose SQL does not bind is none, and its table is decided as any other. Each path is decided once, where it lives after the rewrite: the envelope's own decision under the list's path (`results`), a struct that held it under its own path, and a column folded into the header under `header.<path>` (`header.meta`). The element's own fields are decided in the next round, on the unwrapped table, under the names they land as. Those names never take the envelope path's first segment, so an element field `results` lands as `results_2`, as one named `header` lands as `header_2`. An element field `meta` stays `meta`, decided apart from `header.meta`.
3. **Proposes** with `unpick::propose`, a pure function of the evidence rows, the tables' keys and the explorer's rejections.
4. **Rewrites** `src` in one transaction: base relations move to `src.unpick_base`, each table that gives up or neatens a column becomes a view of the same name over its base, and each proposed table appears as a view beside it. For a sampled session, each derived relation also has a view over the full data in `src.unpick_full`.

Discovery then runs over `src` unchanged, so proposed tables get keys, joins and roles like any other table. After the rounds, each text leaf of a kept or neatened column is labelled, at most `NESTED_LEAVES_MAX` (200) a table. In a session FineType's extension types, the label is read from the tree `finetype_detail` returns for the whole column (`nested_profile.rs`), one statement a table, and `UnpickRun::typing` is `profiled`. Otherwise it is the floor's (`deterministic_semantic_type` over up to `LEAF_SAMPLE`, 1,000, non-null values drawn by a reservoir sample at a fixed seed on one thread) and `typing` is `floor`.

### The three actions

Every nested path scores three actions: extract a table (`extract_table`), neaten in place (`simplify_or_repack`), keep nested (`keep_nested`). Keeping starts at `KEEP_PRIOR` (0.35), the others at 0. A table is proposed only when extracting leads both others by `EXTRACT_MARGIN` (0.20); a neatening only when it leads keeping by `SIMPLIFY_MARGIN` (0.10) and beats extracting. Every tie and every marginal lead keeps the column. Each weight pushes a sentence onto the decision's evidence, the deciding one first.

| Evidence for a table | Weight |
|---|---|
| A list's values are another table's keys (`EXTRACT_KEYS`) | 0.6 |
| A list's elements are records of two or more fields, or of one that identifies or points (`EXTRACT_RECORDS`) | 0.3 |
| A field of the elements identifies them or points at a table (`EXTRACT_INNER_ID`) | 0.2 |
| A row holds more than one element (`EXTRACT_MULTIPLE`) | 0.3 |
| A map's keys, or a struct's field names, are data values (`EXTRACT_VALUE_NAMES`) | 0.4 |
| A list's lengths agree row for row with a sibling's, in a group that zips (`EXTRACT_PARALLEL`) | 0.3 |

A list of keys with several values a row scores 0.9 against keeping's 0.35; a list of records of several fields, 0.6; a map of values, 0.7. Values are another table's keys when at least `KEY_OVERLAP_MIN` (0.80) of the distinct elements fall in that key, their FineType labels do not disagree (both sides labelled by the profile in a profiled session, both by the floor otherwise), and, for integers, which match dense keys by chance, the list's name shares a whole word with the key column or the table's name (`is_real_pointer`, ignoring `id`, `ids`, `key`, `keys`, `code`, `no` and `num`; words split on `_`, other punctuation and case changes).

The kinds of table (`ExtractKind`):

| Kind | What it is | Key |
|---|---|---|
| `envelope` | A one-row table's long list of records, replaced by its elements under the table's own name | none of its own |
| `list_of_keys` | A list of another table's key values: a bridge (`versioned_formulae`) | parent pointer, item (read `SELECT DISTINCT`) |
| `list_of_records` | A list of structs or maps with more than one element in some rows (`line_items`) | the inner id unique overall; else parent pointer and an inner id unique within the parent; else parent pointer and `position`. An inner id is a field filled on every element: a field NULL on some elements is no id, however distinct its few values |
| `map_keys` | A map whose keys are data values (`local_patch_checksums`) | parent pointer, `key` |
| `homogeneous_struct` | A struct of three or more fields of one type whose names are data values (`bottle.stable.files`, one field per platform) | parent pointer, `key` |
| `zipped_arrays` | Sibling lists whose lengths agree row for row (`conflicts_with` with `conflicts_with_reasons`), unnested in lockstep | parent pointer, `position` |
| `combined_siblings` | Sibling lists of one element type and target (`dependencies`, `build_dependencies`, ...), one table with a `kind` column naming the source list | parent pointer, `kind`, then the item for lists of keys or `position` for lists of records |
| `subtype_array` | A list of records filled only for some values of a discriminator column, carrying that column | as `list_of_records` |

The neatenings (`SimplifyKind`): `unwrap_struct` (a struct of one field, `ruby_source_checksum`, becomes that field), `unwrap_text` (an XML element's `#text` with its attributes becomes the text), `collapse_singleton` (a list that always holds one struct becomes the struct, `<path>[1]`), `repack_struct` and `repack_map` (a list of `{key, value}` pairs becomes one struct with a field per key, or a map).

### The guards

A guard is a shape that should never become a table. It adds `KEEP_GUARD` (2.0) to keeping, more than any extract score can reach, and names itself in the decision's `guard`. A guard that also names a neatening adds the same weight to neatening, so the guard rules out a table and the neatening's own weight then competes with keeping's prior.

| Guard | Fires on | Example | Then |
|---|---|---|---|
| `rejected` | A path the explorer refused (`rejected_extractions` in `--base`) | | kept |
| `no_populated_rows` | NULL or empty on every measured row | an empty `tags` | kept |
| `bounded` | Measurement stopped short: a struct of more than `NESTED_MAX_FIELDS` (1,000) fields, or a parent with more than `PARALLEL_MAX_SIBLINGS` (32) sibling lists | | kept |
| `discriminated_union` | A `VARIANT` or `UNION`, or a struct a discriminator column explains with no list beneath it | an event `payload` | kept |
| `text_struct` | A struct with a `#text` field | `PMID`, `ArticleTitle` | `unwrap_text` |
| `inline_markup` | A nested column sitting beside a scalar `#text` sibling (inside a `TextStruct`, or in a table with a top-level scalar `#text` column) | `ArticleTitle.sub`, `AbstractText.i`, `AbstractText.math` | kept |
| `attribute_struct` | A struct whose field names are not data values | `versions`, `urls` | kept; a one-field struct takes `unwrap_struct` |
| `inverted_index` | A map to integer lists with at least `INVERTED_INDEX_MIN_KEYS` (100) distinct keys | `abstract_inverted_index` | kept |
| `option_bag` | A map whose keys point at no table, with at most `OPTION_BAG_MAX_KEYS` (100) distinct keys, at most `OPTION_BAG_MAX_ENTRIES` (4) entries a row at the median and its commonest key on at least `OPTION_BAG_MIN_KEY_SHARE` (0.5) of its rows, whose values are `JSON` or `VARIANT` of more than one kind, or text (a judgement; see below) | Homebrew's `url_specs`; a service's `environment_variables` (text) | kept |
| `singleton_list` | Never more than one element in a row | FHIR `telecom` | kept; a list of structs takes `collapse_singleton` |
| `numeric_tuple` | A numeric list of fixed length 2 to `TUPLE_MAX_LEN` (4) | coordinates | kept |
| `code_bag` | A list of values that are no table's keys | `aliases`, `package_ndc` | kept, unless it zips with a sibling |
| `small_pair` | A key-value list, or a two-field list of structs where neither field points at a table | OpenTelemetry `attributes`, `resolves` | a key-value list repacks; otherwise kept |
| `failed` | The column's rewrite did not build or bind in DuckDB | | kept; set by `unpick_run`, not the proposer |

Six extract weights sum to 2.1, but they never all apply to one path: `EXTRACT_VALUE_NAMES` is for maps and structs only, `EXTRACT_KEYS` for lists of values only, and `EXTRACT_RECORDS` and `EXTRACT_INNER_ID` for lists of records only. The most a path can score is 1.2, a list of keys holding several values that zips (`EXTRACT_KEYS`, `EXTRACT_MULTIPLE`, `EXTRACT_PARALLEL`); a list of records reaches 1.1 and a map or struct 0.7. A guarded path gains no extract weight, save a bag of codes that rides in a zipped group (`group::rides` admits no other guard), which sheds its guard first, so keeping a guarded path scores 2.35 with the prior, above anything extracting can reach.

The option-bag guard decides on the values where they can be measured. Recurring keys alone do not make a bag: translations (`{"en": ..., "fr": ...}`), per-period figures and per-platform values recur too. So a map is a bag only when it is small, its commonest key is on most of its rows, its keys are no table's keys (keys that are another table's keys are the first evidence for a table), and its values say so:

- **`JSON` or `VARIANT` values of more than one kind** (text, object, array, number, boolean, counted over every row; a JSON `null` is no kind) are the evidence of a bag: settings vary in shape. Values all text are judged as text values are, below; values all of one other kind are not a bag by this guard.
- **Numbers, booleans, dates and times** are data by key (counts per day, weights, flags) and never a bag; a struct, map or list value is a record per key, a row of a table whatever its keys.
- **Text values are a judgement.** Settings (`PATH`, `HOME`) and translations look alike in what is measured, so such a map is kept, as the cheaper error, and its sentence says it is "kept as a likely bag of options" with the measures. An explorer reading a translations map kept this way should overrule it.

The commonest key's share is counted over every row, not the element sample, so a key on every row of a large map reads as on every row.

A key-value list repacks to a struct when it has at most `REPACK_STRUCT_MAX_KEYS` (20) distinct keys, no key repeats within a row, and at least `REPACK_STRUCT_MIN_KEY_REUSE` (0.5) of its keys appear on more than one row; otherwise to a map. A list whose key repeats within a row is never repacked, since that would lose values; it falls to the other rules. The proposer sees repeats on the element sample, so before a repack is written the rewrite counts them over every row of the session, and a list with any is kept nested with a sentence saying on how many rows. A list whose structs carry a field beyond the key and the value (`type`, `lang`), filled on any measured element, is kept as a list too, since a repack would drop that field; `KeyValue::populated_extras` names those fields. As with repeats, the rewrite counts the rows filling such a field over every row of the session before a repack is written, and keeps the list with a sentence naming the field and its rows. A `JSON` value and a list of lists are kept with a sentence and no guard. A path inside an extracted path travels with that table, a struct holding an extracted path is not neatened, and a path inside a neatened path is not neatened again.

### Grouping, names and keys

Rows are scored alone, then grouped. A parallel group (sibling lists whose lengths agree on at least `PARALLEL_MIN_AGREEMENT`, 0.98, of rows where both are populated, and that are both filled on at least `PARALLEL_MIN_COFILLED_SHARE`, 0.5, of the rows filling either, and on at least `PARALLEL_MIN_COFILLED_ROWS`, 5, rows unless chance agreement is ruled out; see below) zips into one `zipped_arrays` table when one member makes a table alone, or when it has at least two lists, a 95th-percentile length above one, and is not all fixed-length tuples of at most `TUPLE_MAX_LEN`. Its members shed `code_bag` and gain `EXTRACT_PARALLEL`. Below 5 rows filling both, every row filling either list must fill both, and the chance is measured only for such a pair. Then they align when the chance that two independent lists with the lengths seen there agree, raised to the number of rows, is at most 0.5 to the 5th (lengths 1 to 4 on four rows); otherwise, on at least two rows, they join a group that zips only beside a list that makes a table alone. One row never aligns, since its lengths are the only ones seen. A list whose lengths agree with a sibling's on too few rows says so in its evidence. Then sibling lists of one element type and target (a scalar list's target needs `SIBLING_TARGET_MIN_OVERLAP`, 0.5) that each make a table combine into one `combined_siblings` table. Lists of records whose field names agree but whose field types do not stay apart, and each says why ("not combined with patched: their records share field names but not types (score is DOUBLE here and VARCHAR there)"). Zipping comes before combining; a `subtype_array` never zips.

A proposed table is named `<parent>_<last path segment>`; a combined one `<parent>_<the struct holding its lists, or the words their names end with, made singular>`. A name a table already has takes `_2`, `_3` and so on: a proposal never hides or replaces the explorer's table, and two proposals that want one name (`depends_on.cask` and `conflicts_with.cask` both want `cask_cask`) stay two tables, the second taking the suffix. A word is made singular by its ending (`dependencies`, `boxes`, `formulae`, `orders`, `photos`, `menus`, `skus`). Its last word is left as it is when it has two letters or fewer (`os`, `us`), ends in `is`, `ss` or `ous` (`analysis`, `tennis`, `address`, `various`), or is one of `SINGULAR_WORDS`, a short general list of words of three letters or more whose final `s` is part of the word (`aws`, `bonus`, `bus`, `cactus`, `campus`, `canvas`, `census`, `chaos`, `corpus`, `dns`, `ethos`, `focus`, `gas`, `genus`, `gps`, `ios`, `kudos`, `lens`, `macos`, `news`, `nexus`, `radius`, `series`, `sms`, `species`, `status`, `virus`, `yes`), and the plural of one of those words loses its `es` (`statuses` to `status`, `buses` to `bus`); other words lose their `s`, short ones included (`ids` to `id`, `tag_ids` to `tag_id`, `menus`, `photos`). Joins never hang on this rule: integer pointer matching and the parent key's rank compare each word as written, made singular and with a final `s` stripped, so `photo_ids` points at `photos.id` and a table `status` ranks `status_id` as its own id.

A child points at its parent's preferred key: a column named `id` or `<singular table>_id` first, then a name whose last word is `id` or `key`, then the rest, ties to schema order. The pointer is named `<singular parent>_<key>`, or the key unchanged when its words already hold the parent's name (`orders.order_id` gives `order_id`, `orders.id` gives `order_id`, `issues.number` gives `issue_number`). A parent with no key gives its children `parent_row`: for a table of the file it is the file's `rowid`, read through a view, the same on every run; for any other relation it is numbered once per build, and the model's `warnings` say so. A column the table adds (a pointer, `position`, `key`, `kind`, `header`, `parent_row`) takes its name first: a record field of that name becomes `<name>_2` and is never a key or pointer, and a list's item of that name is renamed. A table made in a second round points at its parent's whole key, whose columns keep their names (`store_id`, `key`; `package_id`, `kind`, `position`), and is proposed against those pointers by the same rule as a child of a table of the file: a record field named as a key column becomes `<name>_2` and is neither key nor pointer, a list's item named as one takes its plural (`kinds`) or `<item>_item`, and a column the table adds under one of those names (a map's `key`, a combined table's `kind`, the element's `position`) takes the next free suffix (`key_2`, `kind_2`, `position_2`), its decision saying so for all three. A list's item is never named as the position column either, so a list named `position_2` under such a key lands its items as `position_2_item`. Key, pointers, targets, item and source columns are named once, in the proposal, and the SQL builds exactly those columns. A map of maps, `{region: {product: record}}`, so makes two tables. A list of keys held as `JSON` lands its keys as text whether it makes a table alone or rides in a zipped one, so the pointer is measured.

### How the rest of dovetail sees it

- **Joins.** Every pointer a proposed table carries is put to `relate` as a candidate and measured, whatever its name or typing. A pointer to the table a row was unpicked from holds by construction while that table's key is unique: it is accepted at confidence 1.0 with the reason "unpicked from <table>". Where the key repeats (a full pass finding duplicates the sample did not), the pointer is graded as any other join, its reason ending "unpicked from <table>, but its key <column> is not unique". A column unpicked from a list of another table's key values adds `UNPICKED_TARGET` (equal to the accept threshold `CONF_HIGH`, 0.6) times its value overlap, so full overlap is accepted and partial overlap is graded down. The edge's evidence carries `unpicked` (`parent` or `target`). A nested column is never a join candidate, with or without unpicking.
- **Roles.** A proposed table's key is the one its extraction checked on its rows, and every pointer it carries counts as a pointer. When its key is its parent pointer plus one column and a pointer reaches another table, that column counts towards the bridge score.
- **`dovetail relate`.** The report gains a `Nested columns:` section, one line per decision (`orders.line_items  extract → orders_line_items (list_of_records)  <the deciding sentence>`), and one `warning:` line for each thing unpicking could not finish. The printed SQL is two blocks: a `CREATE OR REPLACE VIEW` for each proposed table over the file's own tables, then the constraints. A table of the file that unpicking rewrote, or replaced by an envelope's rows, is printed as a commented query, since a view of that name would hide the explorer's table. A join with a column unpicking made is a comment naming the join, not a constraint.
- **The descriptor.** A resource the file does not hold as it is loses its `path` and carries `x-dovetailDerived` `{database, sql}`.
- **The extension.** `dovetail_unpick(path)` returns one row per decision; `dovetail_columns` and `dovetail_relate` gain `derived`. See [duckdb-extension.md](duckdb-extension.md).
- **The Ossie model.** The keys `extracted_from`, `extraction_evidence`, `extraction_scores`, `kept_nested`, `simplified_columns`, `warnings`, `nested_types`, `unpicked` and `rejected_extractions`, and how the full pass checks them, are in [ossie-model.md](ossie-model.md)'s *Nested columns*.

## What DuckDB 2.0.1 does

The design rests on what the bundled DuckDB 2.0.1 does with nested data. These were measured on that version, and the first three are pinned by `the_three_engine_constraints_hold` in `crates/dovetail-core/tests/landing.rs`, which fails when a DuckDB bump breaks one. A maintainer bumping DuckDB reads this section first.

- **`read_json` cannot read a column as `VARIANT`.** Naming a column `VARIANT` in `columns` passes binding and fails on reading (`Cannot read a value of type VARIANT from a json file`). Casting the inferred struct to `VARIANT` instead gives every row the union of every row's keys, padded with NULL. So the payload is read as `JSON` and cast to `VARIANT`, which keeps each row's own key set; this is why the VARIANT load reads the file twice.
- **No outer `MAP` is inferred while the inner structs differ, until `map_inference_threshold` is 1.** On SEC EDGAR's company facts for one company, thresholds of 200, 50 and 10 all give one column of 1,567 `STRUCT`s in 122,898 characters of type text; at threshold 1 the inner objects become maps first and the column collapses 563 times, to a 218-character `MAP` three levels deep. Landing re-reads at threshold 1 when a struct has `EXPLOSION_MIN_FIELDS` or more fields, keeps that read when it shrinks the type text by `COLLAPSE_MIN_RATIO` or more, and says the setting applies to the whole file.
- **A `.geojson` file is unwrapped.** `read_json` reads a GeoJSON feature collection as one row per feature, its geometry as core `GEOMETRY`, without the spatial extension; by default the same bytes named `.json` read as one row, an envelope. Landing passes `geojson = true` for a feature collection under either name, so the two land the same rows.
- **Parquet keeps exact nested types on all-NULL slices; JSON does not.** Parquet keeps `MAP(VARCHAR, VARCHAR)`, `VARCHAR[]` and `GEOMETRY` on a column NULL in every sampled row, where JSON infers an all-NULL field as the type `"NULL"` and an empty array as `JSON[]`. `nested_parquet_keeps_its_types` pins the map and list types only.
- **The C API has no view of a `VARIANT`.** DuckDB's v2 C API walks `STRUCT`, `LIST`, `ARRAY`, `MAP` and `UNION` children directly, but has no committed vector layout for `VARIANT` and reports no children for one. An extension cannot read inside a `VARIANT` value, which is why nothing types inside one.

## Limits

- **A derived resource has neither `path` nor `data`** in the descriptor, so a strict Frictionless validator rejects the descriptor of a database with nested columns. `data: []` would read as an empty table.
- **Only the views block of the printed SQL runs as it is.** The constraints are `ALTER TABLE ... ADD CONSTRAINT ... FOREIGN KEY`, which DuckDB does not accept, as before unpicking.
- **A rewritten table is a comment**, not a view, in the printed SQL.
- **Nested leaves under the data packages are typed by the floor.** No package names a nested leaf's label, and that session does not load FineType's extension. `dovetail model --packages` therefore labels only the leaves the floor can.
- **Neatenings inside a proposed table are not re-checked on the full pass**; that dataset's `warnings` say so.
- **The landed table may hold more than the descriptor lists**, since the load infers over every row and the descriptor comes from the probe.
- **The VARIANT and records-by-key loads read the file twice and join by position.**
- **A single-document envelope larger than DuckDB's `maximum_object_size` is left to the detector**, since the probe cannot read it as one object.
- **A dotted field name is not supported in a column path.** A path joins field names with `.`, so a struct field whose own name holds a `.` cannot be told from a nested one, and measuring or rewriting it fails loudly rather than reading the wrong field.
- **A model's `source` runs as one `SELECT`**, in a session with external access switched off, so an explorer's dataset cannot read a file directly.
- **When unpicking fails outright**, `relate`, `model` and the table functions fall back to the tables as they landed, with a warning saying why; `dovetail_unpick` returns one status row with `action` `failed`. Whenever a run has warnings, `dovetail_unpick` returns its decisions followed by one such status row per warning, so a run that stopped short in a later round shows both. A single table whose rewrite fails keeps its columns nested with guard `failed` while the rest carry on, and a round that fails inside its transaction is rolled back, its changes kept nested, the reason in `UnpickRun::failed`.

## Constants

| Constant | Value | Where |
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
| `MAX_TYPE_DEPTH` | 64 (a deeper type is read as a plain value) | `nested_type.rs` |
| `NESTED_MAX_DEPTH` | 4 | `nested_evidence/mod.rs` |
| `NESTED_MAX_FIELDS` | 1,000 | `nested_evidence/mod.rs` |
| `ELEMENT_SAMPLE` | 100,000 (more elements are sampled, not bounded) | `nested_evidence/mod.rs` |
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
| `UNPICKED_TARGET` | `CONF_HIGH`, 0.6 | `relate.rs` |
| `TABLE_PRECISION_WEIGHT` | 2.0 | `nested_eval.rs` |

The weights are starting values, unit-tested on hand-built evidence rows in `unpick/mod.rs`. They are not tuned against brewtrend: they move only once more answer keys have been reviewed.

## Rulings

Each decision, with its reason.

### Scope and approach

- **Two stages inside dovetail, with scored proposals.** Landing is part of `survey`, unpicking part of `relate` and `model`, and every decision is a scored, evidenced proposal the explorer can see and undo. A separate preprocessing command that materialised flat tables was set aside: kept and repacked columns would stay opaque to typing, the model could not show or reverse a split, and it would duplicate `relate`'s key-overlap measurement. Casting every nested leaf to text for typing was set aside too: it throws away DuckDB's native nested types and moves recursive traversal into generated SQL.
- **A struct of like records is landed as a map, not left to the day's inference.** DuckDB infers `MAP` only while the records' types are close enough, so one new platform turned Homebrew's `variations` from a map into a struct of 16 fields, no `map_inference_threshold` brought it back (the best was a 12% shorter type), and unpicking made a set of tables per platform. Recognising it in unpicking instead was set aside: the names would be fields of the landed table, a platform the probe did not see would change its columns, and each field's inferred type differs, so there is no one row type to unnest to. Typing the values as one merged struct was set aside too, since a field the probe did not see would be dropped silently. The answer key's SQL names these columns' types for the same reason.
- **Splitting too much is worse than splitting too little.** Keeping starts ahead and wins every tie and marginal lead, and the guards name the shapes that look like tables and are not: singleton lists, coordinate tuples, XML text structs, inline formatting beside `#text`, inverted indexes, bags of codes, key-value pairs, attribute structs. A borderline column left nested costs the explorer one decision; a spurious table costs them a wrong model.
- **All reading and reshaping is DuckDB SQL.** Data reading and reshaping run in DuckDB, so what discovery saw and what the emitted SQL does are the same engine's work. XML reads through DuckDB's community `webbed` extension (`read_xml`, every value as text, full SAX pass); dovetail scans only the tag tree in Rust (`quick-xml`) to choose `record_element`, because `webbed` cannot inventory element paths without loading a DOM and guesses poorly on RSS envelopes and multi-list configuration files.
- **XML reads through `webbed`, downloading on first use and warning on drift.** Comparing `webbed` against an in-dovetail XML-to-NDJSON converter on five real datasets (PubMed, Discogs labels, RSS, sitemap and Maven `pom.xml`) showed nearly identical tables; the converter's speed lead did not justify owning an XML reader, character encodings and declared entities, or breaking DuckDB-only re-execution. `webbed` is therefore allowed as the one extension `survey` downloads on first use (without asking, saying so, recording version and SHA-256, and warning if they change). Because `webbed` exposes inline markup tags (`<i>`, `<sub>`, `<sup>`, `<math>`) beside `#text` (which already carries the element's full text), Stage 2 guards any nested column beside a scalar `#text` sibling with `inline_markup` so inline formatting never becomes extra tables. Platforms with no `webbed` build (such as Intel Macs) leave XML unread.
- **Not in this build:** hoisting repeated embedded stubs (an event's `actor`, `repo`) into deduplicated entity tables, which needs a history rule the explorer must choose; spreading open-ended `{key, value}` lists into parent columns, since a new key would silently widen the table (they repack into one struct or map instead); typing inside `VARIANT` values, since DuckDB's C API has no view of a `VARIANT` vector's contents (see *What DuckDB 2.0.1 does*); drawing any of this in Brightfield, which reads the model's keys.

### Landing

- **The non-XML probe is bounded and installs nothing.** At most 10,000 rows, one thread, in memory, `json` and `parquet` compiled into the engine: discovery stays fast and never fetches code. The one read past those rows checks a records-by-key column over the whole file, since a load that stops on a late row costs more than a slower survey. XML is the one exception on installation: `survey` downloads `webbed` from DuckDB's community repository on first use, while keeping `autoinstall_known_extensions` and `autoload_known_extensions` off. The discovery sessions of `relate` and `model` (and the table functions built on them) also turn `autoinstall_known_extensions` and `autoload_known_extensions` off; FineType's extension is loaded from its explicit path, which neither setting governs. An `enrich` session keeps DuckDB's defaults, since a lake may need an extension loaded on demand (see [lake-enrichment.md](lake-enrichment.md)).
- **The load reads every row.** Decisions come from the probe, but the load infers over the whole file, so a key first seen later still lands. Data loss is worse than a slower load or a descriptor that lags the table, and the header says the table may hold more.
- **An envelope is a `.json` document whose first byte is `{`.** A one-element array, NDJSON and GeoJSON are rows already.
- **An envelope's header folds onto every row as one struct**, not dropped and not spread into top-level columns, so pagination and metadata survive without widening the table.
- **A document with two long lists of records is not an envelope, to either stage.** Unwrapping one would copy the other, whole, onto every row of it. Landing uses unpicking's bar, `ENVELOPE_MIN_RATIO` elements, for the second list, so the two stages agree: the document lands as its one row and unpicking decides each list. A shorter list rides in the header, as a paginated response's links do.
- **The VARIANT load reads twice and joins by position.** A single read either pins every column (losing keys first seen later) or casts a NULL-padded struct (losing each row's own key set). Measured on DuckDB 2.0.1, the two reads agreed row for row across thread counts, compressed files and arrays, with no misaligned row over 5 million rows, including with `preserve_insertion_order` off; the SQL still sets `preserve_insertion_order = true` for itself and says so, as belt and braces.

### Proposing

- **A key-value list repacks to a struct at up to 20 distinct keys, otherwise a map.** A small stable key set reads best as fields FineType can type one by one; an open-ended one stays stable as a map. A list whose key repeats within a row, on any row of the session, is never repacked, since repacking would drop values; nor is one whose structs fill a field beyond the key and the value.
- **Sampling a long list is estimation, not a bound.** A list with more than `ELEMENT_SAMPLE` elements is measured on a reservoir sample and decided as any other; marking it bounded would keep nearly every real list. Only a struct too wide to walk, or too many sibling lists to compare, is bounded.
- **Sibling lists group only on a shared target.** Scalar lists combine only when they point at the same table; lists of structs or maps with one element type combine when their targets agree or neither has one (`vulnerabilities.open` and `vulnerabilities.patched`).
- **Aligned lists zip when one makes a table alone, or when their alignment is itself the evidence** of a hidden list of records (at least two lists, longer than one element at the 95th percentile, not all tuples). A zipped table is keyed by parent and `position`; its anchor list's items are a pointer column, not a key.
- **A subtype's child list never zips**, since zipping would lose its filter.
- **Lists align only on rows that fill both, and never on one.** A row filling one list says nothing of alignment, and short lists agree by chance (two lists of one or two elements match on a row about half the time), so at least 5 rows must fill both, about one chance in thirty-two of agreeing by luck, and those rows must be at least half of the rows filling either. Below that, every row filling either list must fill both, and then the lists align when the observed lengths rule chance out to the same bound, or, on two or more rows, when a list of the group makes a table alone. So below 5 co-filled rows a pair aligns only when every row filling either list fills both, and then only on that further evidence; at 5 or more, half of the rows filling either may fill one alone. One row never aligns. Both are needed: the chance test alone would refuse a small table whose list of keys and its weights run 2, 3, 2, 3 (a half a row, a sixteenth over four rows), which a hand-built test keeps zipped, and the anchor alone would zip two lists on a single row. Lists storing one list of records column by column are filled together; lists mostly filled apart are independent, each is judged alone, and its evidence says why.
- **A small heterogeneous bag of options stays a map.** The design excludes small heterogeneous option bags from the maps that become tables. Heterogeneous is measured where it can be: `JSON` or `VARIANT` values of more than one kind; `JSON` values all text are treated as text. Numbers, booleans, dates and times by key are data, and keys that point at a table are evidence for one. A small text-valued map with a recurring key cannot be told from translations by what is measured, so it is kept, and its sentence says it is a likely bag for the explorer to overrule; keeping is the cheaper error.
- **Plurals lose their `s` by default; true singulars are protected by rule and a short list.** Words of two letters or fewer and `-is`, `-ss` and `-ous` endings are left alone by rule, and a small general list of singulars (`status`, `gas`, `macos` and the like) by name, their plurals losing `es`, so `photos` becomes `photo`, `ids` becomes `id`, `statuses` becomes `status` and `macos` stays `macos`. The cost is that plurals in `-is` (`taxis`, `apis`, `uris`, `emojis`) keep their `s` in table names, a `-vies` plural takes the `-ies` rule (`movies` becomes `movy`, since a rule for `-vies` would break `navies` and `levies`), and a singular of three letters or more missing from the list loses its `s`. Joins and key ranks compare a word with its `s` stripped as well, so a wrong guess never loses a join.
- **A pointer by integer needs a name.** Dense integer keys match by chance, so an integer list or field points at a table only when its name shares a whole word with the key column or table, generic words aside; `qty` or `reorder_level` never points at `orders.order_id`.
- **The child's pointer is named for its parent.** `<singular parent>_<key>`, so `orders.id` and `line_items[].id` do not collide, the common shape of nested JSON.
- **A zipped or combined table keeps every member's pointer as a target.** Each member's items point at a table of their own, and dropping all but one would lose joins the members carry; only the key is narrowed (to parent and `position` for a zipped table).
- **A parent's key is chosen by name, then schema order.** `id` or `<table>_id`, then a name ending in `id` or `key`; sorting by name instead would point children at `body` or `created_at`.
- **A list of keys is read `SELECT DISTINCT`**, so its parent pointer and item stay a key without a further measurement.
- **Every proposal records its typing.** It is `profiled` when FineType's extension typed the session and `floor` otherwise.

### Rewriting

- **A keyless file table is numbered by its `rowid` in a view**, no copy, so `parent_row` is the same on every run and the emitted SQL reproduces it. Any other keyless relation is numbered once per build and said to be.
- **The flat path is untouched.** A database with no nested column runs statement for statement as before; row ids are captured only for a table with a nested column and no column of its own named `rowid`.
- **An envelope holds records.** A one-row table whose long list holds plain values (a model's weights) is a row with a list, not a wrapper, so it is kept and decided as any other column; unwrapping it would make one row per number.
- **An envelope is exactly one row, in the first round, of the explorer's own tables.** A table of a few rows holding long lists is a small parent (three teams of twenty players), and a table unpicking made is a child like any other.
- **Type text always double-quotes field names.** DuckDB's own printing quotes a field name only when its keyword table says so, which can change between versions; quoting every name gives text that parses the same on any version, at the cost of not matching DuckDB's print byte for byte.
- **The fault switch for tests is read only in debug builds.** `DOVETAIL_UNPICK_FAULT` plants a failure so a test of the binary can see how `relate` reports one; a release build never reads it, so no environment can make a shipped binary fail on purpose.
- **A failed rewrite keeps its column nested and the rest goes on.** A file that ran before unpicking must keep running, so each statement is bound before the round's transaction opens, a table whose rewrite fails is kept with guard `failed`, and a failure inside the transaction rolls the round back and stops the rounds with the reason recorded.
- **A failure of unpicking as a whole falls back to the tables as they landed**, in `relate`, `model` and the table functions alike, with a warning, so the commands agree on a failing file.

### Relating and reporting

- **What unpicking knew of a pointer is evidence.** A parent pointer holds by construction and is accepted while the parent's key is unique, and is graded as any join when it is not; a target pointer adds `UNPICKED_TARGET` times its overlap, so full overlap is accepted and partial overlap is graded on `relate`'s own scale. Flat databases have no such edges, so their output does not move.
- **A proposed table's key and pointers count for its role.** Its key is the one checked on its rows, and a parent pointer with a pointer to another table scores as a bridge's pair, which is what a list of another table's keys is.
- **The printed SQL is views, then the constraints unchanged.** The constraint text never ran in DuckDB and the flat output must stay byte-identical, so only the views are meant to run. A rewritten table is a comment, since a view of its name would replace the explorer's table.
- **`derived` is per relation, not per column.** It is true on every row of a relation the file does not hold as it is (a proposed table, an envelope's rows, a rewritten table), the same test that marks a resource `x-dovetailDerived`, so two surfaces agree.
- **A derived resource has no `path` and no `data`.** It carries its SQL instead; a known departure from strict Frictionless, chosen over an empty `data` that reads as an empty table.
- **Model text runs as one `SELECT` with external access off.** A `source` from `--base` or `--verify` is another program's text; see [ossie-model.md](ossie-model.md).
- **`simplified_columns[].action` is the neatening's kind**, so the full pass can tell a collapsed list from a repacked one.
- **The explorer's rulings come first.** `rejected_extractions` and an explorer's extracted datasets are read before the rewrite, so a rejected column stays in its parent and an explorer's table is measured with the rest.
- **The full pass warns, it does not undo.** A list that is not a singleton on every row, or a key-value list repacked to a struct or a map with keys the sample did not see, a key repeated within a row, or a field beyond the key and the value filled, gets a warning; the neatening stays. Neatenings inside a proposed table are not re-checked yet.

### Scoring

- **Precision counts twice.** `tables_f` is an F-beta with beta squared `1 / TABLE_PRECISION_WEIGHT`, so a spurious table costs more than a missed one.
- **A pointer is right only when the model accepted it.** An explorer gets a join only from an accepted edge, so reaching the right table is not enough.
- **A table is matched by what it unpicks, not by its name.** Where the key unpicks a table from another unpicked table, or points at one, the scorer reads that as the proposal matched to it, whatever dovetail called it. When nothing matched the parent, the table inside it is missed. The exception is a table the key unpicks under its own name, an envelope: its rows replace the landed table and are no proposal, so it counts as missed itself, but tables inside it and pointers at it are read under the landed name. Kept and neatened columns are still found by the key's table name.
- **A kept column is over-split only by a table the key does not expect.** A key may keep a struct (`bottle`) and expect a table from a path beneath it (`bottle.stable.files`).
- **Weights are not tuned against brewtrend.** One set is too few: tuning to it would pass Homebrew and fail on other shapes. Its baseline is recorded, not optimised.

## What is held

- **The second tier of the nested corpus.** The Parquet keep-nested stress set, Overture Maps' places, has its key (`nested/overture_places.json`), awaiting its author's review. So does the event stream, an hour of GitHub Archive's public events (`nested/github_archive.json`). So do SEC EDGAR's company facts, maps inside maps (`nested/edgar_company_facts.json`), the multi-file FHIR set, SMART on FHIR's sample bulk export (`nested/fhir_bulk.json`), and the envelope set, one file of openFDA's drug adverse event reports (`nested/openfda_events.json`). The other real set, an XML one, is separate work, because each answer key must be reviewed by its author before any weight is tuned against it.

## The fixture and the baseline

**The orders fixture**, `tests/role-fixtures/nested-orders/`, is built by SQL with no file reads: customers, products and 200 orders with a list of line items, a kept address struct, a kept list of tags, a repackable key-value list, a length-one contacts list, a list of product SKUs and an XML-style note. Its answer key expects two tables (`orders_line_items`, `orders_related_skus`), two kept columns and three neatenings. CI scores it exactly:

```bash
cargo test -p dovetail-core --no-default-features --test nested_fixture --test nested_eval --test unpick_run
```

**The brewtrend baseline** is local only. `nested_corpus_eval`'s `brewtrend_baseline` lands Homebrew's six files with `landing::land` into one DuckDB file (`formula`, `cask`, `formula_30d`, `formula_90d`, `cask_30d`, `cask_90d`), runs roles with unpicking under the floor, and scores the run against `tests/role-corpus/nested/brewtrend.json`. Without `DOVETAIL_CORPUS` it says so and returns; with it set and a file missing, it fails and names the file.

```bash
DOVETAIL_CORPUS=/path/to/corpus scripts/fetch-role-corpus.sh brewtrend
DOVETAIL_CORPUS=/path/to/corpus DOVETAIL_UPDATE_RESULTS=1 \
  cargo test -p dovetail-core --no-default-features --test nested_corpus_eval -- --nocapture
```

`DOVETAIL_UPDATE_RESULTS=1` rewrites the `# Nested baseline` section at the end of `tests/role-corpus/RESULTS.md`, before the checks on the score, so a failing run is still recorded; without it the record is left alone. The test asserts only what must hold with untuned weights, in this order: every landing's SQL runs; unpicking ran to the end (not abandoned, no round failed, no rewrite kept with guard `failed`) and made at least one derived table; every derived table's SQL runs against the file alone; at least one proposed table matches the key, so the check after it cannot pass on an empty run; and nothing the scorer can see is over-split. Precision, recall and the rest of the table are recorded and printed, not asserted. The key's grouping of sibling lists caps precision at about 0.70, and one further extra table comes from the key keeping a column in one table while extracting the same shape in another; both wait on the key's author reviewing it, so a precision floor would test the key, not the proposer. The test skips in CI.

The baseline of 14 December 2026, on Homebrew's files of 13 December 2026 and the code that adds the option-bag guard and the co-filled minimum for parallel lists, meets every assertion. Every landing and derived SQL ran, and nothing the scorer can see is over-split. Table precision is 0.67 and recall 0.70 (14 of 21 proposed tables match the key's 20 unpicked tables; the key has 22 tables); 12 of 14 matched keys, 16 of 19 pointers and 11 of 14 roles are right. Deciding option bags on their values, the rule for lists filled together on few rows (never looser than asking every such row to fill both) and the plural rule, re-measured on the same files, change no number and no table: every map kept as a bag still is (`url_specs` and the two second-round maps by their values of two to four kinds, `environment_variables` as a likely bag of text values), and the `uses_from_macos_bound` maps of one key, once kept as bags, are now kept because extracting falls short of the margin. The first baseline, before those guards, had precision 0.50, recall 0.60 and 23 of 26 kept columns: `cask.url_specs` and `service.environment_variables` became tables and `cask.depends_on.cask` and `.formula` zipped on the strength of one row; all three are now right.

**Kept retained (26 of 26) is a lower bound.** The scorer finds a kept column by the key's table name, so it cannot see a kept column split inside a second-round table whose proposed name differs from the key's, and it never checks the kept columns of the two install tables, which no proposal matches. Of the three second-round columns the key keeps, `cask_artifact.spec` (proposed `cask_artifacts.artifact`) and `formula_post_install_step.step` (proposed `formula_post_install_steps.post_install_step`) now stay maps under the option-bag guard, and `cask_language_variation.artifacts` is still split, as `cask_language_variations_artifacts`, without counting against the figure. What is left:

- **Grouping differs from the key:** `versioned_formulae` combines with the dependency lists, since it points at the same table (extra `formula_build_dependency`; missed `formula_dependency` and `formula_versioned`); `head_dependencies.*` combine apart from the top-level lists, since siblings group under one parent path (extra `formula_head_dependency`, `formula_uses_from_macos` and `formula_uses_from_macos_bounds` from the head lists); `vulnerabilities.open` and `patched` become two subtype tables rather than one (extra `formula_open` and `formula_patched`; missed `formula_vulnerability`). Six of the seven extra tables are these. The key's grouping is awaiting its author's review.
- **A second-round table the key keeps:** `artifacts` inside `cask_language_variations`, a list of two sparse records on each of two casks (four rows), becomes `cask_language_variations_artifacts`; the key keeps it nested, though it is the shape the key makes `cask_artifact` from. That is a question for the key, not a missing guard.
- **Misses by construction:** the key's `formula_install` and `cask_install` are each one table combining the 30-day and 90-day install files, which the eval lands as four tables under the files' own names, and an envelope's rows are excluded from proposals, so neither can match; `cask_rename` holds one record in every row of this fetch, so `singleton_list` collapses it.
