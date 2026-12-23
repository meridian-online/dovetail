-- openfda_events' answer key, as DuckDB SQL: the related tables one download
-- file of openFDA's drug adverse event reports unpicks into.
-- openfda_events.json says what each table is; this script builds them, so a
-- key's claims (each table's key is unique, each pointer finds its parent) are
-- measured rather than asserted.
--
-- Paths are relative to the set's data directory: set DuckDB's
-- file_search_path to it, or run from it. Needs the json extension.
--
-- Values stay as published, codes and dates as text: this script says where
-- the tables are, not what the values mean.

-- The file is one object, {meta, results}: the reports sit in results, and
-- meta folds into every report as a struct. The whole file is one JSON
-- document, far over DuckDB's default object size.
CREATE OR REPLACE TEMP TABLE report_json AS
SELECT unnest(results, max_depth := 2), meta
FROM read_json('drug-event.json', format = 'unstructured', maximum_object_size = 1073741824, sample_size = -1);

CREATE OR REPLACE TABLE report AS
SELECT
    * EXCLUDE (patient, reportduplicate, meta),
    struct_pack(
        patientonsetage := patient.patientonsetage,
        patientonsetageunit := patient.patientonsetageunit,
        patientagegroup := patient.patientagegroup,
        patientsex := patient.patientsex,
        patientweight := patient.patientweight,
        summary := patient.summary
    ) AS patient,
    meta
FROM report_json;

-- One report can name a term twice, so a reaction is keyed by its place in the
-- list.
CREATE OR REPLACE TABLE report_reaction AS
SELECT safetyreportid, position, r.reactionmeddrapt, r.reactionmeddraversionpt, r.reactionoutcome
FROM (
    SELECT safetyreportid, unnest(range(1, len(patient.reaction) + 1)) AS position, unnest(patient.reaction) AS r
    FROM report_json
);

-- One report can list a drug several times, once per dose or course, some of
-- them alike in every field, so a drug is keyed by its place in the list.
-- activesubstance is a struct of one field, so it becomes that field; openfda
-- stays whole.
CREATE OR REPLACE TABLE report_drug AS
SELECT
    safetyreportid, position,
    d.* EXCLUDE (activesubstance),
    d.activesubstance.activesubstancename AS activesubstance
FROM (
    SELECT safetyreportid, unnest(range(1, len(patient.drug) + 1)) AS position, unnest(patient.drug) AS d
    FROM report_json
);

-- reportduplicate is an object when a report has one duplicate and a list of
-- them when it has several, so DuckDB reads it as JSON.
CREATE OR REPLACE TABLE report_duplicate AS
SELECT safetyreportid, position, e ->> 'duplicatesource' AS duplicatesource, e ->> 'duplicatenumb' AS duplicatenumb
FROM (
    SELECT safetyreportid, unnest(range(1, len(entries) + 1)) AS position, unnest(entries) AS e
    FROM (
        SELECT
            safetyreportid,
            CASE json_type(reportduplicate)
                WHEN 'ARRAY' THEN reportduplicate::JSON[]
                WHEN 'OBJECT' THEN [reportduplicate::JSON]
            END AS entries
        FROM report_json
    )
);
