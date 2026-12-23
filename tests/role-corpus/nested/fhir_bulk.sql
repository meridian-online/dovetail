-- fhir_bulk's answer key, as DuckDB SQL: the related tables a FHIR bulk export
-- of synthetic patient records unpicks into. fhir_bulk.json says what each
-- table is; this script builds them, so a key's claims (each table's key is
-- unique, each pointer finds its parent) are measured rather than asserted.
--
-- Paths are relative to fhir_bulk's data directory: set DuckDB's
-- file_search_path to it, or run from it. Needs the json extension.
--
-- Each file is one resource type, one record a line, and becomes one table
-- under its type's name in lower case. A list that holds several items in some
-- record, each a thing with an identity, becomes its own table. Everything
-- else stays on its row, neatened by at most one step a column, the step the
-- key's `simplified` names: a one-field struct becomes its field, a list of
-- structs that never holds more than one becomes the struct, and a list of
-- extensions becomes one struct with a field per extension.
--
-- FHIR writes a pointer as a reference: "Patient/<id>", or
-- "Practitioner?identifier=<system>|<value>" for a record found by its
-- identifier. Each reference column stays, and an `_id` column beside it holds
-- the id of the row it points at.

-- The id a reference ends with, in either form. Locations and organisations
-- are referred to by an identifier whose value is also their id.
CREATE OR REPLACE TEMP MACRO ref_id(reference) AS
    TRY_CAST(regexp_extract(reference, '[/|]([0-9a-f-]{36})$', 1) AS UUID);

-- A practitioner is referred to by National Provider Identifier, not by id.
CREATE OR REPLACE TEMP MACRO ref_identifier(reference) AS split_part(reference, '|', 2);

-- The extension whose URL ends with a name; a URL appears once in each list.
CREATE OR REPLACE TEMP MACRO ext(extensions, name) AS
    list_filter(extensions, lambda e: ends_with(e.url, '/' || name))[1];

CREATE OR REPLACE TEMP MACRO records(file) AS TABLE
SELECT * FROM read_json(file, format = 'newline_delimited', sample_size = -1);

CREATE OR REPLACE TEMP VIEW practitioner_npi AS
SELECT id AS practitioner_id, identifier[1]."value" AS npi
FROM records('Practitioner.000.ndjson');

-- People, places and organisations -------------------------------------------

CREATE OR REPLACE TABLE patient AS
SELECT * EXCLUDE (name, identifier) REPLACE (
    meta.profile AS meta,
    telecom[1] AS telecom,
    address[1] AS address,
    communication[1] AS communication,
    struct_pack(
        race := ext(extension, 'us-core-race')."extension",
        ethnicity := ext(extension, 'us-core-ethnicity')."extension",
        birthsex := ext(extension, 'us-core-birthsex').valueCode,
        birth_place := ext(extension, 'patient-birthPlace').valueAddress,
        mothers_maiden_name := ext(extension, 'patient-mothersMaidenName').valueString,
        disability_adjusted_life_years := ext(extension, 'disability-adjusted-life-years').valueDecimal,
        quality_adjusted_life_years := ext(extension, 'quality-adjusted-life-years').valueDecimal
    ) AS extension
)
FROM records('Patient.000.ndjson');

CREATE OR REPLACE TABLE patient_name AS
SELECT patient_id, position, n."use", n."family", n.given, n.prefix
FROM (
    SELECT id AS patient_id, unnest(range(1, len(name) + 1)) AS position, unnest(name) AS n
    FROM records('Patient.000.ndjson')
);

CREATE OR REPLACE TABLE patient_identifier AS
SELECT patient_id, i."system", i."value", i."type"
FROM (SELECT id AS patient_id, unnest(identifier) AS i FROM records('Patient.000.ndjson'));

CREATE OR REPLACE TABLE practitioner AS
SELECT * REPLACE (
    meta.profile AS meta,
    identifier[1] AS identifier,
    name[1] AS name,
    telecom[1] AS telecom,
    address[1] AS address,
    struct_pack(
        utilization_encounters := ext(extension, 'utilization-encounters-extension').valueInteger
    ) AS extension
)
FROM records('Practitioner.000.ndjson');

CREATE OR REPLACE TABLE organization AS
SELECT * REPLACE (
    meta.profile AS meta,
    identifier[1] AS identifier,
    "type"[1] AS "type",
    telecom[1] AS telecom,
    address[1] AS address,
    struct_pack(
        utilization_encounters := ext(extension, 'utilization-encounters-extension').valueInteger,
        utilization_procedures := ext(extension, 'utilization-procedures-extension').valueInteger,
        utilization_labs := ext(extension, 'utilization-labs-extension').valueInteger,
        utilization_prescriptions := ext(extension, 'utilization-prescriptions-extension').valueInteger,
        bed_count := ext(extension, 'bed-count-extension').valueInteger
    ) AS extension
)
FROM records('Organization.000.ndjson');

CREATE OR REPLACE TABLE location AS
SELECT * REPLACE (
    meta.profile AS meta,
    identifier[1] AS identifier,
    telecom[1] AS telecom,
    physicalType.coding AS physicalType
),
    managingOrganization.identifier."value" AS managing_organization_id
FROM records('Location.000.ndjson');

CREATE OR REPLACE TABLE practitionerrole AS
SELECT r.* EXCLUDE (telecom) REPLACE (
    r.meta.profile AS meta,
    r.code[1] AS code,
    r.specialty[1] AS specialty,
    r."location"[1] AS "location"
),
    p.practitioner_id,
    r.organization.identifier."value" AS organization_id,
    r."location"[1].identifier."value" AS location_id
FROM records('PractitionerRole.000.ndjson') AS r
LEFT JOIN practitioner_npi AS p ON p.npi = r.practitioner.identifier."value";

CREATE OR REPLACE TABLE practitionerrole_telecom AS
SELECT
    practitionerrole_id, position, t."system", t."value", t."use",
    struct_pack(direct := ext(t."extension", 'us-core-direct').valueBoolean) AS extension
FROM (
    SELECT id AS practitionerrole_id, unnest(range(1, len(telecom) + 1)) AS position, unnest(telecom) AS t
    FROM records('PractitionerRole.000.ndjson')
);

CREATE OR REPLACE TABLE device AS
SELECT * REPLACE (
    meta.profile AS meta,
    udiCarrier[1] AS udiCarrier,
    deviceName[1] AS deviceName,
    patient.reference AS patient
),
    ref_id(patient.reference) AS patient_id
FROM records('Device.000.ndjson');

CREATE OR REPLACE TABLE specimen AS
SELECT * REPLACE ("type".coding AS "type"),
    ref_id(subject.reference) AS subject_id
FROM records('Specimen.000.ndjson');

-- What happened, and when ------------------------------------------------------

CREATE OR REPLACE TABLE episodeofcare AS
SELECT * REPLACE ("type"[1] AS "type"),
    ref_id(patient.reference) AS patient_id
FROM records('EpisodeOfCare.000.ndjson');

CREATE OR REPLACE TABLE encounter AS
SELECT e.* REPLACE (
    e.episodeOfCare[1] AS episodeOfCare,
    e.meta.profile AS meta,
    e.identifier[1] AS identifier,
    e."type"[1] AS "type",
    e.participant[1] AS participant,
    e."location"[1] AS "location",
    e.reasonCode[1] AS reasonCode,
    e.hospitalization.dischargeDisposition AS hospitalization
),
    ref_id(e.subject.reference) AS subject_id,
    ref_id(e.episodeOfCare[1].reference) AS episode_of_care_id,
    p.practitioner_id AS participant_id,
    ref_id(e."location"[1]."location".reference) AS location_id,
    ref_id(e.serviceProvider.reference) AS service_provider_id
FROM records('Encounter.000.ndjson') AS e
LEFT JOIN practitioner_npi AS p ON p.npi = ref_identifier(e.participant[1].individual.reference);

-- Every patient this file names is missing from Patient.000.ndjson, so
-- patient_id finds no parent and the key claims no pointer.
CREATE OR REPLACE TABLE allergyintolerance AS
SELECT * EXCLUDE (reaction) REPLACE (
    meta.profile AS meta,
    clinicalStatus.coding AS clinicalStatus,
    verificationStatus.coding AS verificationStatus,
    patient.reference AS patient
),
    ref_id(patient.reference) AS patient_id
FROM records('AllergyIntolerance.000.ndjson');

CREATE OR REPLACE TABLE allergyintolerance_reaction AS
SELECT allergyintolerance_id, position, r.manifestation[1] AS manifestation
FROM (
    SELECT id AS allergyintolerance_id, unnest(range(1, len(reaction) + 1)) AS position, unnest(reaction) AS r
    FROM records('AllergyIntolerance.000.ndjson')
);

CREATE OR REPLACE TABLE condition AS
SELECT * REPLACE (
    meta.profile AS meta,
    clinicalStatus.coding AS clinicalStatus,
    verificationStatus.coding AS verificationStatus,
    category[1] AS category,
    subject.reference AS subject,
    encounter.reference AS encounter
),
    ref_id(subject.reference) AS subject_id,
    ref_id(encounter.reference) AS encounter_id
FROM records('Condition.000.ndjson');

CREATE OR REPLACE TABLE observation AS
SELECT * EXCLUDE (component) REPLACE (
    meta.profile AS meta,
    category[1] AS category,
    subject.reference AS subject,
    encounter.reference AS encounter
),
    ref_id(subject.reference) AS subject_id,
    ref_id(encounter.reference) AS encounter_id
FROM records('Observation.000.ndjson');

CREATE OR REPLACE TABLE observation_component AS
SELECT observation_id, position, c.code, c.valueQuantity, c.valueCodeableConcept, c.valueString
FROM (
    SELECT id AS observation_id, unnest(range(1, len(component) + 1)) AS position, unnest(component) AS c
    FROM records('Observation.000.ndjson')
);

-- A report's performer is a practitioner or an organisation, so it gives two
-- pointer columns, one of them filled.
CREATE OR REPLACE TABLE diagnosticreport AS
SELECT r.* EXCLUDE (result) REPLACE (
    r.meta.profile AS meta,
    r.category[1] AS category,
    r.subject.reference AS subject,
    r.encounter.reference AS encounter,
    r.performer[1] AS performer,
    r.presentedForm[1] AS presentedForm
),
    ref_id(r.subject.reference) AS subject_id,
    ref_id(r.encounter.reference) AS encounter_id,
    p.practitioner_id AS performer_practitioner_id,
    CASE WHEN starts_with(r.performer[1].reference, 'Organization')
        THEN ref_id(r.performer[1].reference) END AS performer_organization_id
FROM records('DiagnosticReport.000.ndjson') AS r
LEFT JOIN practitioner_npi AS p
    ON starts_with(r.performer[1].reference, 'Practitioner')
    AND p.npi = ref_identifier(r.performer[1].reference);

CREATE OR REPLACE TABLE diagnosticreport_result AS
SELECT diagnosticreport_id, ref_id(x.reference) AS observation_id, x.display
FROM (SELECT id AS diagnosticreport_id, unnest(result) AS x FROM records('DiagnosticReport.000.ndjson'));

CREATE OR REPLACE TABLE documentreference AS
SELECT d.* REPLACE (
    d.meta.profile AS meta,
    d.identifier[1] AS identifier,
    d."type".coding AS "type",
    d.category[1] AS category,
    d.subject.reference AS subject,
    d.author[1] AS author,
    d.content[1] AS content
),
    ref_id(d.subject.reference) AS subject_id,
    p.practitioner_id AS author_id,
    ref_id(d.custodian.reference) AS custodian_id,
    ref_id(d.context.encounter[1].reference) AS encounter_id
FROM records('DocumentReference.000.ndjson') AS d
LEFT JOIN practitioner_npi AS p ON p.npi = ref_identifier(d.author[1].reference);

CREATE OR REPLACE TABLE immunization AS
SELECT * REPLACE (
    meta.profile AS meta,
    patient.reference AS patient,
    encounter.reference AS encounter
),
    ref_id(patient.reference) AS patient_id,
    ref_id(encounter.reference) AS encounter_id,
    ref_id("location".reference) AS location_id
FROM records('Immunization.000.ndjson');

CREATE OR REPLACE TABLE medicationrequest AS
SELECT m.* REPLACE (
    m.meta.profile AS meta,
    m.category[1] AS category,
    m.subject.reference AS subject,
    m.encounter.reference AS encounter,
    m.dosageInstruction[1] AS dosageInstruction,
    m.reasonReference[1] AS reasonReference,
    m.reasonCode[1] AS reasonCode
),
    ref_id(m.subject.reference) AS subject_id,
    ref_id(m.encounter.reference) AS encounter_id,
    p.practitioner_id AS requester_id,
    ref_id(m.reasonReference[1].reference) AS reason_condition_id
FROM records('MedicationRequest.000.ndjson') AS m
LEFT JOIN practitioner_npi AS p ON p.npi = ref_identifier(m.requester.reference);

CREATE OR REPLACE TABLE procedure AS
SELECT * REPLACE (
    meta.profile AS meta,
    subject.reference AS subject,
    encounter.reference AS encounter,
    reasonReference[1] AS reasonReference,
    reasonCode[1] AS reasonCode
),
    ref_id(subject.reference) AS subject_id,
    ref_id(encounter.reference) AS encounter_id,
    ref_id("location".reference) AS location_id,
    ref_id(reasonReference[1].reference) AS reason_condition_id
FROM records('Procedure.000.ndjson');

CREATE OR REPLACE TABLE servicerequest AS
SELECT * REPLACE (
    category[1] AS category,
    code.coding AS code,
    encounter.reference AS encounter,
    specimen[1] AS specimen
),
    ref_id(subject.reference) AS subject_id,
    ref_id(encounter.reference) AS encounter_id,
    ref_id(specimen[1].reference) AS specimen_id
FROM records('ServiceRequest.000.ndjson');
