# Role corpus

The tables dovetail's role calls are scored against, in three tiers, and the nested sets unpicking nested data is scored against. Only the answer keys and the eval record are committed here; the data of tiers 2 and 3 is fetched, because its licences vary and some sets are large.

| Tier | What | Where the data is | Scored |
|---|---|---|---|
| 1 | The retail stand-in fixture | `tests/role-fixtures/retail/` (built by SQL, committed) | Roles, folds, combinations; must be exact under FineType's profile |
| 2 | 25 business-shaped databases from the CTU Prague Relational Dataset Repository, with their declared keys | Fetched into `$DOVETAIL_CORPUS/ctu/` | Roles, folds and combinations against `ctu/<db>.json`, and join recall against the declared keys |
| 3 | A seeded sample of 2,000 single tables from GitTables, stratified by topic | Drawn into `$DOVETAIL_CORPUS/gittables/sample/` from a local GitTables copy | Each table alone: the spread of roles, the unclear rate, and how often a table is called a reference |

`RESULTS.md` is the eval record: the report of each run, which changes only when the scorer's calls change. Its last section, `# Nested baseline`, is the nested sets' score, written by `nested_corpus_eval`; the corpus baseline keeps it when it rewrites the section before it.

## Running the eval

Tier 1 is `role_eval_harness`, which CI runs; its part of `RESULTS.md` ends at the heading `# Corpus baseline: tiers 2 and 3`. Tiers 2 and 3 are `corpus_baseline` in `role_corpus_eval`, which skips without `DOVETAIL_CORPUS` and FineType's extension and model (the two variables `scripts/fetch-finetype.sh` prints), and rewrites the record from that heading on:

```bash
DOVETAIL_CORPUS=/path/to/corpus cargo test -p dovetail-core --test role_corpus_eval -- --nocapture
```

It scores every database and every sampled table floor-only and profiled. A table or database that fails to load or score is listed under the record's `Skipped` heading rather than failing the run. FineType's profile is cached beside the data, in `ctu/<db>/.profile.json` and `.<file>.profile.json` beside each GitTables file, stamped with the extension's version, the model's SHA-256 and the finetype commit dovetail builds against; a cache with another stamp is profiled again. The eval reads the Parquet files through DuckDB's parquet extension, which dovetail's build compiles in, so nothing is installed and the extension is the engine's own version. The same test file's `answer_keys_are_consistent` checks the answer keys against themselves and against the fetch script's list, with no data.

## Fetching

```bash
DOVETAIL_CORPUS=/path/to/corpus GITTABLES_DIR=/path/to/gittables scripts/fetch-role-corpus.sh
```

Pass `ctu` or `gittables` to fetch one tier, or a nested set's name (`brewtrend`, `overture_places`, `github_archive`, `edgar_company_facts`, `fhir_bulk`, `openfda_events`) to fetch that set into its own directory under `$DOVETAIL_CORPUS`; a nested set is fetched only when named. It needs the DuckDB 2.0 command-line tool, and the network for tier 2, which copies every table from `relational.fel.cvut.cz` with its guest account (about 20 minutes). `GITTABLES_DIR` is a local copy of GitTables with one directory of Parquet files per topic; the sample is drawn from it with a fixed seed, so the same copy always gives the same 2,000 tables, listed in `gittables/sample/manifest.csv`.

The corpus is laid out one Parquet file per table:

```
$DOVETAIL_CORPUS/
  ctu/<db>/<table>.parquet
  ctu/<db>/declared-keys.csv        primary and foreign keys as the source database declares them
  gittables/sample/<topic>/<file>.parquet
  gittables/sample/manifest.csv
```

## Answer keys

`ctu/<db>.json` holds one answer key per tier-2 database, in the format `tests/role-fixtures/README.md` describes: every table's role with a one-line why, the folds, and the combinations. Table names are the source database's own. The labels were drafted from each database's schema, values and declared keys, using these conventions:

- A table of lines of an order or invoice is an event, though its time sits on its parent.
- A table of two or more pointers and little else is a bridge, even with an audit timestamp. So is a link from a table to a code that has no table of its own (a country's languages, a film's genres).
- A table whose key is an entity's key plus a period (a player's season, a country's year) is a snapshot; a table of individual occurrences, each at its own time, is an event even when it also carries a season.
- A history of what was in effect between dates (an employee's department from one date to another, a price from a start date) is a snapshot, whether it hangs off one table or links two.
- An empty table is unclear: there is nothing in it to place.
- A reference folds only into a table with rows; a pointer from an empty table does not count.
- Audit timestamps (`last_update`, `ModifiedDate`) are ignored, and business dates on an entity (a hire date) do not make it an event.

GitTables has no answer keys: its tables have no relationships, and tier 3 measures the spread of calls rather than their accuracy.

## Nested sets

`nested/` holds answer keys for nested data: files whose rows hide further tables in their structs, maps and lists. Each set is two files:

- `<set>.json` is a role answer key in the format above, so the role eval can read it, with more for each table: `from` (the files its rows are drawn from), `path` (where in them the rows sit), `key` (the columns that identify a row) and `points_at` (a column holding another table's one-column key). `unpicks` names the table a table's rows come from, landed or itself unpicked, and the column paths in it they are unpicked from, empty for a landed table itself. The scorer matches proposals by it rather than by the proposed table's name, but compares the named table as written, so a table unpicked from an unpicked one is matched only when dovetail gives that parent the key's name. `kept_nested` lists the nested columns that stay nested, each `kept_as` a `struct`, `list`, `map` or `variant`, with why, and `simplified` lists the columns neatened in place, each with its `action`. `source` says where the data comes from.
- `<set>.sql` is the reference unpicking in DuckDB SQL: it builds every table of the key, and no other, from paths relative to the set's data directory.

The first set is `brewtrend`, Homebrew's catalogue and install analytics as arcform's brewtrend example loads them: two entities (`formula`, `cask`) with 20 tables under them, among them bridges hidden in dependency lists, per-platform files held as one struct field per platform, and install counts sitting inside a map from name to a list. The tables follow these conventions:

- A struct that is a named group stays a struct (`versions`, `urls`). A list of short, plain values with no identity stays a list (`aliases`, `executables`).
- Anything with a key becomes its own table, pointing at its parent: a list of structs (patches, artifacts), a list of names that are another table's keys (a bridge), and a struct or map whose field names are values (a platform, a file path).
- Lists that differ only in when an item applies (`dependencies`, `build_dependencies`, `test_dependencies`) are one table with that as a column. Lists that run parallel (`conflicts_with` and `conflicts_with_reasons`) are one table, row by row.
- One column points at one table: a list naming casks and a list naming formulae are two bridges.
- A file holding one header object over its rows folds the header into every row as a struct.
- A list whose items have no key of their own is keyed by place (`position`, from 1).

`overture_places` is the places of central Montreal from Overture Maps' places theme, one Parquet file with ten nested columns, most of which an analyst would keep nested, so it tests holding back. It unpicks into two tables, `place` and `place_source`, the provider records behind each place; the names, brand and category structs and the contact lists stay on the place, and the address list, which always holds one, becomes a struct. The region is bilingual, so the sparse columns (translated names, name rules) hold something. Its key was written from the data and the publisher's documentation, before dovetail was run on it, and awaits its author's review, so no weight is tuned against it. Overture keeps only its newest releases: the key was written against 2026-12-16.0, and `OVERTURE_RELEASE` names another than the current one.

`github_archive` is one hour of GitHub's public events from GH Archive: 2025-06-08, 03:00 to 03:59 UTC, whole, 130,887 events of 15 types in one file. Each type's payload has its own fields, so it tests an event stream whose payload stays a `VARIANT`, and extracting child lists from inside one. It unpicks into `event` and eight tables under it: a push's commits, a release's assets and mentions, a wiki edit's pages, and the labels, assignees, requested reviewers and requested teams of an issue or pull request. It adds these conventions:

- A payload shaped by the event's type stays one `VARIANT` column, not a table per type. Its child lists are copied out to tables and also stay inside it.
- An object repeated on many rows as it stood at that moment (`actor`, `repo`, `org`) stays a struct, though it has an id: 61 repositories carry two names within the hour, so a table of them would need a rule for which to keep.
- An item with an id of its own is keyed by the event and that id, since two events can carry the same item. Only wiki pages, which one event can list twice, are keyed by `position`.

The hour is fixed because newer ones hold less: GitHub's documentation now gives a push its commit list only on Enterprise Server, and an hour of December 2026 held no pushes at all. The key was written from the data and GitHub's documentation, before dovetail was run on it, and awaits its author's review, so no weight is tuned against it.

`edgar_company_facts` is the SEC's company facts for 50 companies, from the largest listed to shells, drawn by their rank in its size-ordered list: every figure each has tagged in its filings, about 810,000 in all. Each company is one object, `facts`, a map from taxonomy to a map from tag to a label, a description and a map from unit to a list of figures, so it tests maps inside maps, whose names are data. The fetch joins the published files as lines of one file, since a file alone holds one row. It unpicks into three tables: `company`, `company_concept` (each concept a company reports) and `company_fact` (each figure, as each filing stated it). Nothing stays nested. It adds these conventions:

- A level of a map that holds nothing but the next level (the taxonomy, the unit) becomes a key column of the table below it, not a table.
- Plain fields that repeat across rows (a filing's number, form and date; a concept's label) stay where the source puts them. Drawing `filing` and `concept` tables from them would be a further step beyond unpicking.
- A table found inside another unpicked table names that table in `unpicks`, with the path inside it: `company_fact` comes from the `units` of `company_concept`. The scorer cannot yet match such a table under any other parent name, so this set should not be scored until it can.

The SEC adds facts daily, so the counts move between fetches. The key was written from the data and the SEC's API documentation, before dovetail was run on it, and awaits its author's review, so no weight is tuned against it.

`fhir_bulk` is SMART on FHIR's smallest sample bulk export: synthetic patient records in 18 files, one per FHIR resource type, that point at each other. The whole sample is fetched, at a pinned commit, and nothing is drawn from it; it holds 11 patients and about 7,900 records. It unpicks into 24 tables: one for each file, named for its resource type in lower case (`Patient.000.ndjson` is `patient`), and six hidden in lists. The other lists of structs almost all hold one item on every row, so it tests neatening in place rather than splitting. It adds these conventions:

- A list of structs that never holds more than one item in this data becomes the struct, though FHIR allows more. `simplified` names one step a column, the outermost, and the SQL applies only that step.
- A coded concept (`code`, `maritalStatus`) stays a struct, its list of codings with it: FHIR lists several codings only as other codes for the same concept.
- A list of extensions becomes a struct with a field per extension, since each extension's URL names what its value means and appears once in a list.
- A reference column stays, and an `_id` column beside it holds the id of the row it points at, taken from the reference or found by the identifier the reference gives. A reference that can name two types gives two `_id` columns.

The two patients `AllergyIntolerance.000.ndjson` names are not in the sample's patient file, so the key claims no pointer from an allergy to its patient. The key was written from the data and FHIR's own documentation, before dovetail was run on it, and awaits its author's review, so no weight is tuned against it.

`openfda_events` is one download file of openFDA's drug adverse event reports: the first part of 2024's first quarter, whole, 12,000 of that quarter's 336,668 reports. The reports sit inside an envelope, and each drug carries lists of codes that look like tables but are not, so it tests unwrapping and holding back together. It unpicks into four tables: `report`, and its reactions, drugs and duplicates. It adds these conventions:

- An annotation the publisher adds (`openfda`, 18 lists of label codes and names on a drug) stays one struct, long lists and all: its lists describe the labels a drug's name matched, not the row, and point at no table.
- A field that is an object when there is one value and a list when there are several (`reportduplicate`) is one table, whichever shape a row holds.
- A struct of one field becomes that field (`activesubstance`), unless it sits inside a struct that is kept.

Each openFDA file is one JSON document, and this one is 143 MB, over DuckDB's default object size, so `survey` leaves it to its detector rather than unwrapping it; scoring this set needs the file loaded with a larger `maximum_object_size`, as `openfda_events.sql` does. The key was written from the data and openFDA's field reference, before dovetail was run on it, and awaits its author's review, so no weight is tuned against it.

`nested_corpus`'s `nested_keys_are_consistent` checks each key against itself and against the tables its SQL creates, with no data. Fetch the data and `nested_keys_hold_on_the_data` builds every table and checks each key is unique and filled, each pointer finds its parent for at least 90% of rows, and each kept column is there. A set whose files are missing is skipped with a message:

```bash
DOVETAIL_CORPUS=/path/to/corpus scripts/fetch-role-corpus.sh brewtrend overture_places github_archive fhir_bulk openfda_events
DOVETAIL_CORPUS=/path/to/corpus SEC_USER_AGENT='<name> <contact address>' scripts/fetch-role-corpus.sh edgar_company_facts
DOVETAIL_CORPUS=/path/to/corpus cargo test -p dovetail-core --no-default-features --test nested_corpus -- --nocapture
```

Homebrew publishes only the current day's files, so the counts move between fetches; the key's claims are the ones that should not. The pointers short of 100% name aliases (`openssl` for `openssl@3`), packages in other taps, or libraries macOS provides that are not formulae. DuckDB's json extension is compiled into dovetail's build, so nothing is installed.

`nested_corpus_eval`'s `brewtrend_baseline` scores unpicking itself: it lands the six files with survey's landing into one DuckDB file, unpicks and relates them under the floor's typing, scores the result against the key and, with `DOVETAIL_UPDATE_RESULTS=1`, rewrites the record's `# Nested baseline` section. It skips without `DOVETAIL_CORPUS`, and fails naming the file when `DOVETAIL_CORPUS` is set and a file is missing. It asserts, in this order, that every landing's SQL runs, that unpicking ran to the end and made at least one derived table, that every derived table's SQL runs against the file alone, that at least one proposed table matches the key and that nothing the scorer can see is over-split. Precision, recall and the rest of the table are recorded and printed, not asserted: the key's grouping of sibling lists caps precision at about 0.70, and one more extra table comes from the key keeping a column in one table while extracting the same shape in another, both waiting on a review of the key. Kept retained is a lower bound, since the scorer cannot see a column split inside a table whose proposed name differs from the key's. The record is written before the checks on the score, so a failing run is still recorded. What the scores mean is in `docs/nested-unpicking.md`.

```bash
DOVETAIL_CORPUS=/path/to/corpus DOVETAIL_UPDATE_RESULTS=1 cargo test -p dovetail-core --no-default-features --test nested_corpus_eval -- --nocapture
```

## Licences

None of this data is redistributed here. The CTU repository's databases keep the licences of their original publishers, which vary by database; see the repository's page for each. GitTables is published under CC BY 4.0. Homebrew's API data is fetched from formulae.brew.sh and not redistributed. Overture Maps' places are published under CDLA Permissive 2.0 and Apache 2.0, with some sources under CC0 1.0 (Overture Maps Foundation, overturemaps.org). GH Archive's code is MIT and its site CC BY 4.0; neither covers the events, which it says may be subject to third-party rights. The SEC's website policy calls its information public, to be copied or further distributed without permission, and asks to be cited as the source. SMART on FHIR says its sample bulk datasets can be treated as CC0 1.0; the script that generates them is Apache 2.0. openFDA's data is public domain, dedicated under CC0 1.0 (data provided by the U.S. Food and Drug Administration, open.fda.gov).
