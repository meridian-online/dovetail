# Nested landing fixtures

Small hand-made inputs for survey's landing tests (`crates/dovetail-core/tests/landing.rs`). Every name and value is made up; none is anyone's real data. This directory holds no `manifest.json`, so the flat survey eval skips it.

- `envelope.json` - an API-style envelope: `meta` (`total` 40, a `next` cursor) beside `results`, a list of 40 flat objects. Lands as 40 rows with `meta` in a `header` struct.
- `map-of-maps.json` - one entity whose `facts` object holds 60 concepts, each with a `label` and `units` holding one or two of `USD`, `shares` and `pure`, so sibling concepts differ in shape. Default inference explodes `facts` into a wide struct; `map_inference_threshold = 1` collapses it to a `MAP`.
- `events.ndjson` - 300 events of six kinds (`push`, `issue`, `fork`, `watch`, `create`, `release`), 50 of each, whose `payload` keys are disjoint by kind. Lands with `payload` as `VARIANT`.
- `places.geojson` - a GeoJSON `FeatureCollection` of five made-up places, each a `Point` with a `name` and `category`.
- `places.json` - the same bytes as `places.geojson` under a `.json` name; both land the same rows.
- `nested.parquet` - five rows with an `INTEGER` `id`, a `MAP(VARCHAR, VARCHAR)` `attributes` and a `VARCHAR[]` `tags`, both NULL on every row. Written with the DuckDB 2.0.1 CLI, from this directory: `COPY (SELECT range::INTEGER + 1 AS id, NULL::MAP(VARCHAR, VARCHAR) AS attributes, NULL::VARCHAR[] AS tags FROM range(5)) TO 'nested.parquet' (FORMAT parquet);`
- `records.xml` - two small records with an attribute and an attributed leaf. Lands through `webbed` as two rows from `/records/record` with all values read as text.
