-- github_archive's answer key, as DuckDB SQL: the related tables one hour of
-- public GitHub events unpicks into. github_archive.json says what each table
-- is; this script builds them, so a key's claims (each table's key is unique,
-- each pointer finds its parent) are measured rather than asserted.
--
-- Paths are relative to github_archive's data directory: set DuckDB's
-- file_search_path to it, or run from it. Needs the json extension.
--
-- The payload's shape is set by the event's type, so it stays one VARIANT
-- column in which each row holds its own fields. Every child table is
-- extracted from that column: the list is cast to a list of structs, which
-- gives NULL for a field an item lacks. An event whose payload has no such
-- list, or an empty one, gives no rows.

CREATE OR REPLACE TABLE event AS
SELECT id, type, actor, repo, org, CAST(payload AS VARIANT) AS payload, public, created_at
FROM read_json(
    '2025-06-08-3.json.gz',
    format = 'newline_delimited',
    columns = {
        id: 'VARCHAR',
        type: 'VARCHAR',
        actor: 'STRUCT(id BIGINT, login VARCHAR, display_login VARCHAR, gravatar_id VARCHAR, url VARCHAR, avatar_url VARCHAR)',
        repo: 'STRUCT(id BIGINT, "name" VARCHAR, url VARCHAR)',
        org: 'STRUCT(id BIGINT, login VARCHAR, gravatar_id VARCHAR, url VARCHAR, avatar_url VARCHAR)',
        payload: 'JSON',
        public: 'BOOLEAN',
        created_at: 'TIMESTAMP'
    }
);

-- A user as GitHub embeds one in a payload. The API URLs, all built from the
-- login, are left in the payload.
CREATE OR REPLACE TEMP MACRO users(v) AS
    CAST(v AS STRUCT(id BIGINT, login VARCHAR, node_id VARCHAR, type VARCHAR, user_view_type VARCHAR, site_admin BOOLEAN, avatar_url VARCHAR, html_url VARCHAR)[]);

CREATE OR REPLACE TEMP MACRO labels(v) AS
    CAST(v AS STRUCT(id BIGINT, node_id VARCHAR, "name" VARCHAR, color VARCHAR, "default" BOOLEAN, description VARCHAR, url VARCHAR)[]);

-- Push events. The list's order is the order of the commits, so the place is
-- a column though the hash is the key.
CREATE OR REPLACE TABLE event_commit AS
SELECT event_id, c.sha AS sha, position, c.message AS message, c.author AS author, c."distinct" AS "distinct", c.url AS url
FROM (
    SELECT id AS event_id, unnest(range(1, len(commits) + 1)) AS position, unnest(commits) AS c
    FROM (
        SELECT id, CAST(payload.commits AS STRUCT(sha VARCHAR, message VARCHAR, author STRUCT("name" VARCHAR, email VARCHAR), "distinct" BOOLEAN, url VARCHAR)[]) AS commits
        FROM event
    )
);

-- An event's payload holds an issue or a pull request, never both; their
-- label lists are one kind of thing.
CREATE OR REPLACE TABLE event_label AS
SELECT event_id, l.id AS label_id, subject, l."name" AS "name", l.color AS color, l."default" AS "default", l.description AS description, l.node_id AS node_id, l.url AS url
FROM (
    SELECT id AS event_id, 'issue' AS subject, unnest(labels(payload.issue.labels)) AS l FROM event
    UNION ALL
    SELECT id, 'pull_request', unnest(labels(payload.pull_request.labels)) FROM event
);

CREATE OR REPLACE TABLE event_assignee AS
SELECT event_id, u.id AS user_id, subject, u.* EXCLUDE (id)
FROM (
    SELECT id AS event_id, 'issue' AS subject, unnest(users(payload.issue.assignees)) AS u FROM event
    UNION ALL
    SELECT id, 'pull_request', unnest(users(payload.pull_request.assignees)) FROM event
);

CREATE OR REPLACE TABLE event_requested_reviewer AS
SELECT event_id, u.id AS user_id, u.* EXCLUDE (id)
FROM (SELECT id AS event_id, unnest(users(payload.pull_request.requested_reviewers)) AS u FROM event);

-- A team's parent team is empty on every row here, and is left out.
CREATE OR REPLACE TABLE event_requested_team AS
SELECT event_id, t.id AS team_id, t.* EXCLUDE (id)
FROM (
    SELECT id AS event_id, unnest(CAST(payload.pull_request.requested_teams AS STRUCT(id BIGINT, node_id VARCHAR, "name" VARCHAR, slug VARCHAR, description VARCHAR, privacy VARCHAR, notification_setting VARCHAR, permission VARCHAR, url VARCHAR, html_url VARCHAR, members_url VARCHAR, repositories_url VARCHAR)[])) AS t
    FROM event
);

CREATE OR REPLACE TABLE event_release_asset AS
SELECT event_id, a.id AS asset_id, a.* EXCLUDE (id)
FROM (
    SELECT id AS event_id, unnest(CAST(payload.release.assets AS STRUCT(id BIGINT, node_id VARCHAR, "name" VARCHAR, label VARCHAR, content_type VARCHAR, state VARCHAR, size BIGINT, digest VARCHAR, download_count BIGINT, created_at TIMESTAMP, updated_at TIMESTAMP, url VARCHAR, browser_download_url VARCHAR, uploader STRUCT(id BIGINT, login VARCHAR, type VARCHAR, site_admin BOOLEAN))[])) AS a
    FROM event
);

-- A mention carries no numeric id, unlike the other users in a payload.
CREATE OR REPLACE TABLE event_release_mention AS
SELECT event_id, m.login AS login, m.* EXCLUDE (login)
FROM (
    SELECT id AS event_id, unnest(CAST(payload.release.mentions AS STRUCT(login VARCHAR, profile_name VARCHAR, profile_url VARCHAR, avatar_url VARCHAR, avatar_user_actor BOOLEAN)[])) AS m
    FROM event
);

-- One event can list a page twice, so a page is keyed by its place.
CREATE OR REPLACE TABLE event_page AS
SELECT event_id, position, p.*
FROM (
    SELECT id AS event_id, unnest(range(1, len(pages) + 1)) AS position, unnest(pages) AS p
    FROM (
        SELECT id, CAST(payload.pages AS STRUCT(page_name VARCHAR, title VARCHAR, summary VARCHAR, "action" VARCHAR, sha VARCHAR, html_url VARCHAR)[]) AS pages
        FROM event
    )
);
