-- overture_places' answer key, as DuckDB SQL: the related tables a region of
-- Overture Maps' places theme unpicks into. overture_places.json says what
-- each table is; this script builds them, so a key's claims (each table's key
-- is unique, each pointer finds its parent) are measured rather than asserted.
--
-- Paths are relative to overture_places' data directory: set DuckDB's
-- file_search_path to it, or run from it. Needs the parquet extension.
--
-- Most of a place's nesting describes that one place and stays where it is:
-- its names, brand and category path as structs, its web pages and numbers as
-- lists. Only the sources, one row per property a provider vouches for, are a
-- table of their own.

CREATE OR REPLACE TEMP VIEW place_parquet AS
SELECT * FROM read_parquet('place.parquet');

-- addresses is a list that always holds one address, so it becomes the struct
-- itself. The publisher's own examples read addresses[1].
CREATE OR REPLACE TABLE place AS
SELECT
    id, geometry, bbox, version,
    "names", brand, basic_category, taxonomy,
    operating_status, confidence,
    addresses[1] AS addresses,
    websites, socials, emails, phones
FROM place_parquet;

-- property is a JSON Pointer to what the source vouches for: '' is the whole
-- place, and a place never holds two sources for one property.
CREATE OR REPLACE TABLE place_source AS
SELECT
    place_id,
    s.property, s.dataset, s.record_id, s.license, s.update_time, s.confidence,
    s.provider, s."resource", s."version", s."between"
FROM (
    SELECT id AS place_id, unnest(sources) AS s
    FROM place_parquet
);
