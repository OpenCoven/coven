-- Existing stores start with an empty registry. A path found in a historical
-- session or signed grant is never evidence of an owner enrollment.
CREATE TABLE IF NOT EXISTS projects (
    project_id TEXT PRIMARY KEY NOT NULL,
    schema_version INTEGER NOT NULL CHECK (schema_version = 1),
    display_name TEXT NOT NULL CHECK (octet_length(display_name) BETWEEN 1 AND 128)
) STRICT;

CREATE TABLE IF NOT EXISTS project_roots (
    workspace_id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    path TEXT NOT NULL CHECK (octet_length(path) BETWEEN 1 AND 4096),
    directory_identity BLOB NOT NULL,
    active INTEGER NOT NULL CHECK (active IN (0, 1))
) STRICT;

-- Retired rows retain their generation forever, freeing their path and
-- directory for explicit re-enrollment with a new generation.
CREATE UNIQUE INDEX IF NOT EXISTS project_root_path ON project_roots(path) WHERE active = 1;
CREATE UNIQUE INDEX IF NOT EXISTS project_root_identity ON project_roots(directory_identity) WHERE active = 1;
CREATE INDEX IF NOT EXISTS project_active_roots ON project_roots(project_id, workspace_id) WHERE active = 1;

CREATE TABLE IF NOT EXISTS project_refs (
    source TEXT NOT NULL CHECK (source = 'cave'),
    reference TEXT NOT NULL CHECK (octet_length(reference) BETWEEN 1 AND 256),
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    PRIMARY KEY (source, reference)
) STRICT;
CREATE INDEX IF NOT EXISTS project_refs_by_project ON project_refs(project_id, source, reference);
