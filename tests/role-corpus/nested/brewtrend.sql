-- brewtrend's answer key, as DuckDB SQL: the related tables Homebrew's
-- catalogue and install analytics unpick into. brewtrend.json says what each
-- table is; this script builds them, so a key's claims (each table's key is
-- unique, each pointer finds its parent) are measured rather than asserted.
--
-- Paths are relative to brewtrend's data directory: set DuckDB's
-- file_search_path to it, or run from it. Needs the json extension.
--
-- Structs stay structs where they are named groups (versions, urls,
-- keg_only_reason); a list of plain values with no identity stays a list
-- (aliases, executables); anything with a key becomes its own table, pointing
-- at its parent.

CREATE OR REPLACE TEMP VIEW formula_json AS
SELECT * FROM read_json('formula/formula.json', format = 'array');

CREATE OR REPLACE TEMP VIEW cask_json AS
SELECT * FROM read_json('cask/cask.json', format = 'array');

-- The columns whose names are data, with their types given: DuckDB infers a map
-- on one day's files and a struct on another's.
CREATE OR REPLACE TEMP VIEW formula_maps AS
SELECT * FROM read_json('formula/formula.json', format = 'array', columns = {
    name: 'VARCHAR',
    local_patch_checksums: 'MAP(VARCHAR, VARCHAR)',
    variations: 'MAP(VARCHAR, MAP(VARCHAR, JSON))'
});

CREATE OR REPLACE TEMP VIEW cask_maps AS
SELECT * FROM read_json('cask/cask.json', format = 'array', columns = {
    token: 'VARCHAR',
    artifacts: 'MAP(VARCHAR, JSON)[]',
    variations: 'MAP(VARCHAR, MAP(VARCHAR, JSON))'
});

-- A dependency list's elements are a name, or an object naming one with its
-- tags ({"bison": "build"}).
CREATE OR REPLACE TEMP MACRO dep_name(x) AS
    CASE WHEN json_type(x) = 'VARCHAR' THEN x ->> '$' ELSE json_keys(x)[1] END;
CREATE OR REPLACE TEMP MACRO dep_tag(x) AS
    CASE WHEN json_type(x) = 'VARCHAR' THEN NULL ELSE x ->> ('$."' || json_keys(x)[1] || '"') END;

-- formula.json ---------------------------------------------------------------

CREATE OR REPLACE TABLE formula AS
SELECT
    name, full_name, tap, "desc", license, homepage,
    oldnames, aliases, executables, link_overwrite,
    versions, urls, revision, version_scheme, compatibility_version,
    autobump, no_autobump_message, skip_livecheck,
    struct_pack(rebuild := bottle.stable.rebuild, root_url := bottle.stable.root_url) AS bottle,
    pour_bottle_only_if, keg_only, keg_only_reason,
    caveats, service, post_install_defined,
    deprecated, deprecation_date, deprecation_reason,
    deprecation_replacement_formula, deprecation_replacement_cask, deprecate_args,
    disabled, disable_date, disable_reason,
    disable_replacement_formula, disable_args,
    tap_git_head, ruby_source_path, ruby_source_checksum,
    vulnerabilities.fixed_count AS vulnerabilities_fixed
FROM formula_json;

-- Every dependency list, of the stable spec and of HEAD, in one bridge: the
-- lists differ only in when the dependency is needed.
CREATE OR REPLACE TABLE formula_dependency AS
WITH lists AS (
    SELECT name, 'stable' AS spec, 'runtime' AS kind, dependencies AS deps FROM formula_json
    UNION ALL SELECT name, 'stable', 'build', build_dependencies FROM formula_json
    UNION ALL SELECT name, 'stable', 'test', test_dependencies FROM formula_json
    UNION ALL SELECT name, 'stable', 'no_linkage', no_linkage_dependencies FROM formula_json
    UNION ALL SELECT name, 'stable', 'recommended', [dep_name(x) FOR x IN recommended_dependencies] FROM formula_json
    UNION ALL SELECT name, 'stable', 'optional', [dep_name(x) FOR x IN optional_dependencies] FROM formula_json
    UNION ALL SELECT name, 'head', 'runtime', head_dependencies.dependencies FROM formula_json
    UNION ALL SELECT name, 'head', 'build', head_dependencies.build_dependencies FROM formula_json
    UNION ALL SELECT name, 'head', 'test', head_dependencies.test_dependencies FROM formula_json
    UNION ALL SELECT name, 'head', 'no_linkage', head_dependencies.no_linkage_dependencies FROM formula_json
)
SELECT DISTINCT name AS formula, unnest(deps) AS dependency, kind, spec
FROM lists;

-- Libraries macOS provides, which Homebrew installs elsewhere; most are
-- formulae. The bounds list runs parallel to the names.
CREATE OR REPLACE TABLE formula_uses_from_macos AS
SELECT
    formula,
    dep_name(x) AS dependency,
    coalesce(dep_tag(x), 'runtime') AS kind,
    bounds['since'] AS since
FROM (
    SELECT name AS formula, unnest(uses_from_macos) AS x, unnest(uses_from_macos_bounds) AS bounds
    FROM formula_json
);

-- conflicts_with_reasons runs parallel to conflicts_with.
CREATE OR REPLACE TABLE formula_conflict AS
SELECT name AS formula, unnest(conflicts_with) AS conflicts_with, unnest(conflicts_with_reasons) AS reason
FROM formula_json;

CREATE OR REPLACE TABLE formula_versioned AS
SELECT name AS formula, unnest(versioned_formulae) AS versioned_formula
FROM formula_json;

-- bottle.stable.files is a struct with one field per platform: the field
-- names are values, so each becomes a row.
CREATE OR REPLACE TABLE bottle_file AS
SELECT formula, platform, file.cellar AS cellar, file.url AS url, file.sha256 AS sha256
FROM (
    UNPIVOT (SELECT name AS formula, unnest(bottle.stable.files) FROM formula_json WHERE bottle.stable.files IS NOT NULL)
    ON COLUMNS(* EXCLUDE (formula))
    INTO NAME platform VALUE file
);

CREATE OR REPLACE TABLE formula_patch AS
SELECT
    formula, position,
    p.url, p.sha256, p.strip, p.directory, p.file, p.apply, p.resolves
FROM (
    SELECT name AS formula, unnest(range(1, len(patches) + 1)) AS position, unnest(patches) AS p
    FROM formula_json
);

-- local_patch_checksums maps a patch file's path, a value, to its checksum.
CREATE OR REPLACE TABLE formula_local_patch AS
SELECT formula, e.key AS path, e.value AS checksum
FROM (SELECT name AS formula, unnest(map_entries(local_patch_checksums)) AS e FROM formula_maps);

-- One formula can name a requirement twice, at different versions for
-- different contexts, so a requirement is keyed by its place in the list.
CREATE OR REPLACE TABLE formula_requirement AS
SELECT formula, position, r.name AS requirement, r.version, r.contexts, r.specs
FROM (
    SELECT name AS formula, unnest(range(1, len(requirements) + 1)) AS position, unnest(requirements) AS r
    FROM formula_json
);

CREATE OR REPLACE TABLE formula_vulnerability AS
SELECT formula, 'open' AS status, v.id, v.upstream, v.summary, v.severity, v.fix, v.fixed_in
FROM (SELECT name AS formula, unnest(vulnerabilities.open) AS v FROM formula_json)
UNION ALL
SELECT formula, 'patched', v.id, v.upstream, v.summary, v.severity, v.fix, v.fixed_in
FROM (SELECT name AS formula, unnest(vulnerabilities.patched) AS v FROM formula_json);

CREATE OR REPLACE TABLE formula_post_install_step AS
SELECT name AS formula, unnest(range(1, len(post_install_steps) + 1)) AS position, unnest(post_install_steps) AS step
FROM formula_json;

-- variations maps a platform, a value, to the fields that differ on it.
CREATE OR REPLACE TABLE formula_variation AS
SELECT formula, e.key AS platform, e.value AS overrides
FROM (SELECT name AS formula, unnest(map_entries(variations)) AS e FROM formula_maps);

-- cask.json ------------------------------------------------------------------

CREATE OR REPLACE TABLE cask AS
SELECT
    token, full_token, old_tokens, tap, name, "desc", homepage, url, url_specs,
    version, autobump, no_autobump_message, skip_livecheck,
    bundle_version, bundle_short_version, sha256, caveats, caveats_rosetta,
    struct_pack(macos := depends_on.macos, arch := depends_on.arch, maximum_macos := depends_on.maximum_macos) AS depends_on,
    container, auto_updates,
    deprecated, deprecation_date, deprecation_reason,
    deprecation_replacement_formula, deprecation_replacement_cask, deprecate_args,
    disabled, disable_date, disable_reason,
    disable_replacement_formula, disable_replacement_cask, disable_args,
    tap_git_head, languages, ruby_source_path, ruby_source_checksum, supported_platforms
FROM cask_json;

CREATE OR REPLACE TABLE cask_depends_on_cask AS
SELECT token AS cask, unnest(depends_on.cask) AS depends_on
FROM cask_json;

CREATE OR REPLACE TABLE cask_depends_on_formula AS
SELECT token AS cask, unnest(depends_on.formula) AS depends_on
FROM cask_json;

CREATE OR REPLACE TABLE cask_conflict AS
SELECT token AS cask, unnest(conflicts_with.cask) AS conflicts_with
FROM cask_json;

-- Each artifact is a map whose first key is its kind (app, binary, zap) and
-- whose entries are its arguments (a target, say), shaped by the kind.
CREATE OR REPLACE TABLE cask_artifact AS
SELECT cask, position, map_keys(a)[1] AS kind, a AS spec
FROM (
    SELECT token AS cask, unnest(range(1, len(artifacts) + 1)) AS position, unnest(artifacts) AS a
    FROM cask_maps
);

CREATE OR REPLACE TABLE cask_rename AS
SELECT cask, position, r."from", r."to"
FROM (
    SELECT token AS cask, unnest(range(1, len(rename) + 1)) AS position, unnest(rename) AS r
    FROM cask_json
);

CREATE OR REPLACE TABLE cask_language_variation AS
SELECT cask, position, lv.languages, lv."default", lv."value", lv.url, lv."version", lv.sha256, lv.artifacts
FROM (
    SELECT token AS cask, unnest(range(1, len(language_variations) + 1)) AS position, unnest(language_variations) AS lv
    FROM cask_json
);

CREATE OR REPLACE TABLE cask_variation AS
SELECT cask, e.key AS platform, e.value AS overrides
FROM (SELECT token AS cask, unnest(map_entries(variations)) AS e FROM cask_maps);

-- Install analytics ------------------------------------------------------------
--
-- Each file is one object: a header (category, window dates, totals) and a
-- map from a package's name to a list of {formula|cask, count}, one per
-- install variant ("a52dec --HEAD"). The header folds into every row as a
-- struct; count arrives as text with thousands separators. A file's 30d or
-- 90d is the window, so the two files of each kind combine.

CREATE OR REPLACE TEMP MACRO install_rows(paths, item) AS TABLE
SELECT
    regexp_extract(h.filename, '(\d+d)\.json$', 1) AS period,
    entry.key AS name,
    variant.value ->> item AS variant,
    replace(variant.value ->> 'count', ',', '')::BIGINT AS installs,
    struct_pack(
        category := h.category,
        start_date := h.start_date,
        end_date := h.end_date,
        total_items := h.total_items,
        total_count := h.total_count
    ) AS install_window
FROM read_json(
    paths,
    filename = TRUE,
    columns = {
        category: 'VARCHAR', total_items: 'BIGINT', start_date: 'DATE',
        end_date: 'DATE', total_count: 'BIGINT', formulae: 'JSON'
    }
) AS h,
json_each(h.formulae) AS entry,
json_each(entry.value) AS variant;

CREATE OR REPLACE TABLE formula_install AS
SELECT * FROM install_rows(['formula/30d.json', 'formula/90d.json'], 'formula');

CREATE OR REPLACE TABLE cask_install AS
SELECT * FROM install_rows(['cask/30d.json', 'cask/90d.json'], 'cask');
