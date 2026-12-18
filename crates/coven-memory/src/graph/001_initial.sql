CREATE TABLE schema_migrations (
  version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at INTEGER NOT NULL, checksum TEXT NOT NULL
);

CREATE TABLE ledger (                       -- provenance ledger (append-only)
  seq         INTEGER PRIMARY KEY AUTOINCREMENT,
  ts          INTEGER NOT NULL,             -- unix seconds, display only
  op          TEXT NOT NULL CHECK (op IN ('node_add','node_update','node_retract','edge_add','edge_retract','evidence_add','import','migration')),
  target_type TEXT NOT NULL CHECK (target_type IN ('node','edge','evidence','system')),
  target_id   TEXT NOT NULL,
  actor_type  TEXT NOT NULL CHECK (actor_type IN ('user','agent','system')),
  actor_id    TEXT,
  claim_id    TEXT,                         -- ULID from PromotionClaim, required for curated writes
  detail      TEXT NOT NULL DEFAULT '{}',   -- canonical JSON
  prev_hash   TEXT NOT NULL,                -- entry_hash of seq-1, 64 zeros at genesis
  entry_hash  TEXT NOT NULL                 -- sha256(prev_hash || canonical row fields)
);

CREATE TABLE nodes (
  id            TEXT PRIMARY KEY,           -- ULID
  kind          TEXT NOT NULL CHECK (kind IN ('fact','summary','decision','preference','timeline','insight','note','entity','artifact','trace','session','workflow_run','source')),
  origin_class  TEXT NOT NULL CHECK (origin_class IN ('observed','derived','curated')),
  familiar_id   TEXT NOT NULL,
  canonical_key TEXT,                       -- stable external key for dedup, e.g. portable_reference
  title         TEXT NOT NULL,
  summary       TEXT,
  chunk_id      INTEGER,                    -- archival docs.id (no FK: separate file)
  content_hash  TEXT,                       -- docs.content_hash at link time (staleness)
  privacy       TEXT NOT NULL CHECK (privacy IN ('public','private','restricted')),
  review_status TEXT NOT NULL DEFAULT 'draft' CHECK (review_status IN ('draft','reviewed','approved','rejected')),
  retention     TEXT NOT NULL DEFAULT 'working' CHECK (retention IN ('ephemeral','working','longTerm','pinned')),
  confidence    REAL CHECK (confidence BETWEEN 0 AND 1),
  confidence_reason TEXT,
  uncertainty   TEXT CHECK (uncertainty IN ('low','medium','high','unknown')),
  observed_at   INTEGER,
  asserted_seq  INTEGER NOT NULL REFERENCES ledger(seq),
  retracted_seq INTEGER REFERENCES ledger(seq)
);

CREATE TABLE edges (
  id            TEXT PRIMARY KEY,           -- ULID
  src           TEXT NOT NULL REFERENCES nodes(id),
  dst           TEXT NOT NULL REFERENCES nodes(id),
  rel           TEXT NOT NULL CHECK (rel IN ('derived_from','supports','contradicts','supersedes','parent_of','result_of','mentions','related')),
  weight        REAL NOT NULL DEFAULT 1.0,
  valid_from    INTEGER,                    -- optional real-world validity window
  valid_to      INTEGER,
  asserted_seq  INTEGER NOT NULL REFERENCES ledger(seq),
  retracted_seq INTEGER REFERENCES ledger(seq),
  CHECK (src <> dst)
);

CREATE TABLE evidence (
  id           TEXT PRIMARY KEY,            -- ULID
  node_id      TEXT NOT NULL REFERENCES nodes(id),
  source_type  TEXT NOT NULL,               -- file|chunk|trace|artifact|opentrust|claim|url
  source_ref   TEXT NOT NULL,               -- portable reference, never an absolute secret path
  locator      TEXT,                        -- offset/range/line
  excerpt_hash TEXT NOT NULL,               -- sha256 of cited text; text itself stays in source
  observed_at  INTEGER,
  ingested_at  INTEGER NOT NULL,
  asserted_seq INTEGER NOT NULL REFERENCES ledger(seq)
);

CREATE TABLE import_map (                    -- idempotent external imports
  source_system TEXT NOT NULL, source_key TEXT NOT NULL, node_id TEXT NOT NULL REFERENCES nodes(id),
  source_hash TEXT NOT NULL, PRIMARY KEY (source_system, source_key)
);

CREATE UNIQUE INDEX uq_nodes_key     ON nodes(familiar_id, kind, canonical_key) WHERE canonical_key IS NOT NULL AND retracted_seq IS NULL;
CREATE INDEX ix_nodes_kind_review    ON nodes(kind, review_status) WHERE retracted_seq IS NULL;
CREATE INDEX ix_nodes_familiar       ON nodes(familiar_id, kind);
CREATE INDEX ix_nodes_chunk          ON nodes(chunk_id) WHERE chunk_id IS NOT NULL;
CREATE INDEX ix_nodes_asserted       ON nodes(asserted_seq);
CREATE UNIQUE INDEX uq_edges_live    ON edges(src, dst, rel) WHERE retracted_seq IS NULL;
CREATE INDEX ix_edges_out            ON edges(src, rel) WHERE retracted_seq IS NULL;
CREATE INDEX ix_edges_in             ON edges(dst, rel) WHERE retracted_seq IS NULL;
CREATE INDEX ix_edges_asserted       ON edges(asserted_seq);
CREATE INDEX ix_edges_retracted      ON edges(retracted_seq) WHERE retracted_seq IS NOT NULL;
CREATE INDEX ix_evidence_node        ON evidence(node_id);
CREATE INDEX ix_evidence_source      ON evidence(source_type, source_ref);
CREATE INDEX ix_ledger_target        ON ledger(target_type, target_id);
CREATE INDEX ix_ledger_claim         ON ledger(claim_id) WHERE claim_id IS NOT NULL;
CREATE INDEX ix_ledger_ts            ON ledger(ts);

CREATE TRIGGER ledger_no_update BEFORE UPDATE ON ledger
BEGIN
  SELECT RAISE(ABORT, 'ledger is append-only');
END;

CREATE TRIGGER ledger_no_delete BEFORE DELETE ON ledger
BEGIN
  SELECT RAISE(ABORT, 'ledger is append-only');
END;

CREATE TRIGGER nodes_claim_insert BEFORE INSERT ON nodes
WHEN NEW.origin_class = 'curated'
 AND (SELECT claim_id FROM ledger WHERE seq = NEW.asserted_seq) IS NULL
BEGIN
  SELECT RAISE(ABORT, 'curated node requires a claim');
END;

CREATE TRIGGER nodes_claim_update BEFORE UPDATE ON nodes
WHEN NEW.origin_class = 'curated'
 AND (SELECT claim_id FROM ledger WHERE seq = NEW.asserted_seq) IS NULL
BEGIN
  SELECT RAISE(ABORT, 'curated node requires a claim');
END;
