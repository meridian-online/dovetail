# dovetail

The modelling layer of Meridian. dovetail discovers how to load unfamiliar data and how it relates, then compiles those decisions into runnable, auditable artifacts. It never executes a pipeline itself.

`dovetail survey` says how to load a file into DuckDB and emits that load as a standalone `.sql` with a Frictionless descriptor. A JSON, NDJSON, GeoJSON or Parquet file with a nested column or a wrapper is landed through DuckDB first, in a bounded probe that reads at most 10,000 rows and installs nothing: an envelope's list becomes the rows, with the envelope's other fields in a `header` struct on each; a struct that explodes into hundreds of fields is re-read with `map_inference_threshold = 1` when that collapses it into a map; a payload whose keys change with an event's kind is read as JSON and cast to `VARIANT`; and a GeoJSON `FeatureCollection` lands one row per feature under either file name. The report and the `.sql` header list each of these steps, and the header names the dovetail and DuckDB versions that produced it. Flat files load exactly as before. XML is held for confirmation, since reading it needs DuckDB's community `webbed` extension, which no release pins.

`dovetail relate` finds the joins between a database's tables and says what each table is for: an entity, an event, a lookup, a link between two others, a snapshot over time, or unclear, each with the evidence behind it. [docs/table-roles.md](docs/table-roles.md) describes how.

A table with nested columns is unpicked first: each nested column is extracted into a table of its own, neatened in place or kept nested, and the tables it proposes are related and scored with the rest. `dovetail relate` lists each decision and prints the SQL that makes the proposed tables as views over the file's own tables; a table of the file that unpicking rewrote, or replaced by an envelope's rows, is printed as a commented query, since a view of that name would hide the explorer's table. `--no-unpick` relates the tables as they landed, and so does a run whose unpicking fails, with a warning saying why. The DuckDB extension's `dovetail_unpick` returns the same decisions as rows ([docs/duckdb-extension.md](docs/duckdb-extension.md)).

Two limits to know. Only the views block of the printed SQL is meant to run as it is: the constraints are `ALTER TABLE ... ADD FOREIGN KEY`, which DuckDB does not accept, as before unpicking. And in the descriptor (`--out`) a table unpicking made has neither `path` nor `data`, carrying its SQL in `x-dovetailDerived` instead, so a strict Frictionless validator rejects the descriptor of a database with nested columns.

`dovetail model` writes an Apache Ossie model of those tables, from a quick sample first and then verified on every row, carrying each role and each join's grade and evidence. [docs/ossie-model.md](docs/ossie-model.md) describes it.

Part of the [Meridian](https://meridian.online) project.
