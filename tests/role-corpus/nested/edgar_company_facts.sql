-- edgar_company_facts' answer key, as DuckDB SQL: the related tables the SEC's
-- company facts unpick into. edgar_company_facts.json says what each table is;
-- this script builds them, so the key's claims are measured, not asserted.
--
-- Paths are relative to the set's data directory: set DuckDB's
-- file_search_path to it, or run from it. Needs the json extension.
--
-- Each line is one company: {cik, entityName, facts}, where facts maps a
-- taxonomy to a map from tag to {label, description, units}, and units maps a
-- unit to a list of facts. The taxonomies, tags and units are data, so they are
-- read as map keys; left to infer, DuckDB would make a struct field of each.

CREATE OR REPLACE TEMP VIEW company_json AS
SELECT
    -- A number on most lines, zero-padded text on the rest.
    (cik ->> '$')::BIGINT AS cik,
    entityName,
    facts
FROM read_json(
    'company.ndjson',
    format = 'newline_delimited',
    columns = {
        cik: 'JSON',
        entityName: 'VARCHAR',
        facts: 'MAP(VARCHAR, MAP(VARCHAR, STRUCT(
            label VARCHAR,
            description VARCHAR,
            units MAP(VARCHAR, STRUCT(
                "start" DATE, "end" DATE, val DOUBLE, accn VARCHAR, fy INTEGER,
                fp VARCHAR, form VARCHAR, filed DATE, frame VARCHAR)[]))))'
    }
);

CREATE OR REPLACE TEMP VIEW concept_json AS
SELECT cik, taxonomy, tag.key AS tag, tag.value AS concept
FROM (
    SELECT cik, taxonomy.key AS taxonomy, unnest(map_entries(taxonomy.value)) AS tag
    FROM (SELECT cik, unnest(map_entries(facts)) AS taxonomy FROM company_json)
);

CREATE OR REPLACE TABLE company AS
SELECT cik, entityName AS entity_name
FROM company_json;

CREATE OR REPLACE TABLE company_concept AS
SELECT cik, taxonomy, tag, concept.label AS label, concept.description AS description
FROM concept_json;

-- "start" is empty for a balance at a date; frame is filled only on the fact
-- the SEC picks for a calendar period.
CREATE OR REPLACE TABLE company_fact AS
SELECT
    cik, taxonomy, tag, unit, position,
    fact."start", fact."end", fact.val, fact.accn, fact.fy, fact.fp,
    fact.form, fact.filed, fact.frame
FROM (
    SELECT
        cik, taxonomy, tag, unit.key AS unit,
        unnest(range(1, len(unit.value) + 1)) AS position,
        unnest(unit.value) AS fact
    FROM (
        SELECT cik, taxonomy, tag, unnest(map_entries(concept.units)) AS unit
        FROM concept_json
    )
);
