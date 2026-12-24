CREATE TABLE users (
    user_id TEXT PRIMARY KEY NOT NULL CHECK (user_id <> ''),
    name TEXT NOT NULL DEFAULT '',
    email TEXT,
    picture TEXT,
    state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'disabled', 'deleting')),
    quota_mode TEXT NOT NULL DEFAULT 'inherit',
    quota_bytes BIGINT,
    used_bytes BIGINT NOT NULL DEFAULT 0 CHECK (used_bytes >= 0),
    reserved_bytes BIGINT NOT NULL DEFAULT 0 CHECK (reserved_bytes >= 0),
    current_bytes BIGINT NOT NULL DEFAULT 0 CHECK (current_bytes >= 0),
    pending_bytes BIGINT NOT NULL DEFAULT 0 CHECK (pending_bytes >= 0),
    CHECK ((quota_mode IN ('inherit', 'unlimited') AND quota_bytes IS NULL)
        OR (quota_mode = 'limited' AND quota_bytes IS NOT NULL AND quota_bytes >= 0)),
    CHECK (current_bytes <= used_bytes - pending_bytes),
    CHECK (used_bytes <= 9223372036854775807 - reserved_bytes)
);

-- #[toasty::breakpoint]
CREATE TABLE local_accounts (
    user_id TEXT PRIMARY KEY NOT NULL REFERENCES users (user_id),
    username TEXT NOT NULL CHECK (username <> ''),
    login_key TEXT NOT NULL UNIQUE CHECK (login_key <> ''),
    password_hash TEXT NOT NULL CHECK (password_hash <> '')
);

-- #[toasty::breakpoint]
CREATE TABLE external_identities (
    kind TEXT NOT NULL CHECK (kind IN ('oidc', 'oauth2')),
    namespace TEXT NOT NULL CHECK (namespace <> ''),
    subject TEXT NOT NULL CHECK (subject <> ''),
    user_id TEXT NOT NULL REFERENCES users (user_id),
    PRIMARY KEY (kind, namespace, subject)
);

-- #[toasty::breakpoint]
CREATE INDEX external_user ON external_identities (user_id);

-- #[toasty::breakpoint]
CREATE TABLE sessions (
    session_id TEXT PRIMARY KEY NOT NULL CHECK (session_id <> ''),
    user_id TEXT NOT NULL REFERENCES users (user_id),
    scope TEXT NOT NULL,
    token_digest TEXT NOT NULL UNIQUE CHECK (token_digest <> ''),
    device_id TEXT,
    kind TEXT,
    platform TEXT,
    device_name TEXT,
    app_version TEXT,
    created_at BIGINT NOT NULL,
    last_seen_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    revoked_at BIGINT,
    CHECK ((scope = 'web' AND device_id IS NULL AND kind IS NULL)
        OR (scope = 'device' AND device_id IS NOT NULL AND kind IS NOT NULL))
);

-- #[toasty::breakpoint]
CREATE INDEX device_sessions ON sessions (user_id, scope, device_id);

-- #[toasty::breakpoint]
CREATE INDEX recent_sessions ON sessions (user_id, scope, last_seen_at);

-- #[toasty::breakpoint]
CREATE TABLE pair_keys (
    user_id TEXT PRIMARY KEY NOT NULL REFERENCES users (user_id),
    key_digest TEXT NOT NULL UNIQUE CHECK (key_digest <> ''),
    rotated_at BIGINT NOT NULL
);

-- #[toasty::breakpoint]
CREATE TABLE pair_codes (
    code_digest TEXT PRIMARY KEY NOT NULL CHECK (code_digest <> ''),
    user_id TEXT NOT NULL REFERENCES users (user_id),
    expires_at BIGINT NOT NULL,
    used_at BIGINT CHECK (used_at < expires_at)
);

-- #[toasty::breakpoint]
CREATE INDEX codes_user ON pair_codes (user_id, expires_at);

-- #[toasty::breakpoint]
CREATE TABLE objects (
    user_id TEXT NOT NULL REFERENCES users (user_id),
    sha TEXT NOT NULL CHECK (length(sha) = 40 AND sha = lower(sha)),
    kind TEXT NOT NULL CHECK (kind IN ('commit', 'tree', 'chunks', 'blob')),
    size_bytes BIGINT NOT NULL CHECK (size_bytes >= 0),
    state TEXT NOT NULL CHECK (state IN ('writing', 'ready', 'deleting')),
    storage_key TEXT NOT NULL UNIQUE CHECK (storage_key <> ''),
    protect_until BIGINT NOT NULL,
    changed_at BIGINT NOT NULL,
    first_committed_at BIGINT,
    active_heads BIGINT NOT NULL DEFAULT 0 CHECK (active_heads >= 0),
    PRIMARY KEY (user_id, sha),
    CHECK (state <> 'writing' OR first_committed_at IS NULL),
    CHECK (active_heads = 0 OR (state = 'ready' AND first_committed_at IS NOT NULL))
);

-- #[toasty::breakpoint]
CREATE INDEX objects_gc ON objects (user_id, state, protect_until);

-- #[toasty::breakpoint]
-- References are ordered and their targets may arrive in a later upload.
CREATE TABLE object_edges (
    user_id TEXT NOT NULL,
    source_sha TEXT NOT NULL,
    ordinal BIGINT NOT NULL CHECK (ordinal >= 0),
    target_sha TEXT NOT NULL CHECK (length(target_sha) = 40 AND target_sha = lower(target_sha)),
    target_kind TEXT NOT NULL CHECK (target_kind IN ('tree', 'chunks', 'blob')),
    PRIMARY KEY (user_id, source_sha, ordinal),
    FOREIGN KEY (user_id, source_sha) REFERENCES objects (user_id, sha) ON DELETE CASCADE
);

-- #[toasty::breakpoint]
CREATE TABLE libraries (
    user_id TEXT NOT NULL REFERENCES users (user_id),
    library_id TEXT NOT NULL UNIQUE CHECK (library_id <> ''),
    name TEXT NOT NULL,
    format INTEGER NOT NULL DEFAULT 6 CHECK (format > 0),
    head_sha TEXT,
    head_seq BIGINT NOT NULL DEFAULT 0,
    bytes BIGINT NOT NULL DEFAULT 0 CHECK (bytes >= 0),
    files BIGINT NOT NULL DEFAULT 0 CHECK (files >= 0),
    created_at BIGINT NOT NULL DEFAULT 0,
    updated_at BIGINT NOT NULL DEFAULT 0,
    deleted_at BIGINT,
    purge_at BIGINT,
    history_rev BIGINT NOT NULL DEFAULT 0 CHECK (history_rev >= 0),
    PRIMARY KEY (user_id, library_id),
    FOREIGN KEY (user_id, head_sha) REFERENCES objects (user_id, sha),
    CHECK ((head_sha IS NULL AND head_seq = 0 AND bytes = 0 AND files = 0)
        OR (head_sha IS NOT NULL AND head_seq > 0)),
    CHECK ((deleted_at IS NULL AND purge_at IS NULL)
        OR (deleted_at IS NOT NULL AND purge_at IS NOT NULL AND purge_at >= deleted_at))
);

-- #[toasty::breakpoint]
CREATE INDEX user_libraries ON libraries (user_id, deleted_at, created_at);

-- #[toasty::breakpoint]
CREATE INDEX object_heads ON libraries (user_id, head_sha);

-- #[toasty::breakpoint]
-- A retained commit may outlive its parent after history pruning.
CREATE TABLE library_commits (
    user_id TEXT NOT NULL,
    library_id TEXT NOT NULL,
    seq BIGINT NOT NULL CHECK (seq > 0),
    commit_sha TEXT NOT NULL,
    parent_sha TEXT CHECK (length(parent_sha) = 40 AND parent_sha = lower(parent_sha)),
    authored_at BIGINT NOT NULL,
    committed_at BIGINT NOT NULL,
    device_name TEXT NOT NULL,
    message TEXT NOT NULL,
    PRIMARY KEY (user_id, library_id, seq),
    UNIQUE (user_id, library_id, commit_sha),
    FOREIGN KEY (user_id, library_id) REFERENCES libraries (user_id, library_id),
    FOREIGN KEY (user_id, commit_sha) REFERENCES objects (user_id, sha),
    CHECK ((seq = 1 AND parent_sha IS NULL) OR (seq > 1 AND parent_sha IS NOT NULL))
);

-- #[toasty::breakpoint]
CREATE INDEX commit_retention ON library_commits (user_id, library_id, committed_at);

-- #[toasty::breakpoint]
CREATE INDEX object_commits ON library_commits (user_id, commit_sha);

-- #[toasty::breakpoint]
-- The digest narrows the search. Distinct paths may share a digest.
CREATE TABLE library_paths (
    user_id TEXT NOT NULL,
    library_id TEXT NOT NULL,
    path_id TEXT NOT NULL CHECK (path_id <> ''),
    path TEXT NOT NULL CHECK (path <> ''),
    path_key TEXT NOT NULL CHECK (path_key <> ''),
    hidden_through BIGINT CHECK (hidden_through >= 0),
    PRIMARY KEY (user_id, library_id, path_id),
    FOREIGN KEY (user_id, library_id) REFERENCES libraries (user_id, library_id)
);

-- #[toasty::breakpoint]
CREATE INDEX path_lookup ON library_paths (user_id, library_id, path_key);

-- #[toasty::breakpoint]
-- A chunked file has a whole-file digest but only its manifest and chunks are stored.
CREATE TABLE file_versions (
    user_id TEXT NOT NULL,
    library_id TEXT NOT NULL,
    path_id TEXT NOT NULL,
    seq BIGINT NOT NULL,
    file_sha TEXT CHECK (length(file_sha) = 40 AND file_sha = lower(file_sha)),
    chunks_sha TEXT,
    size_bytes BIGINT NOT NULL CHECK (size_bytes >= 0),
    PRIMARY KEY (user_id, library_id, path_id, seq),
    FOREIGN KEY (user_id, library_id, path_id) REFERENCES library_paths (user_id, library_id, path_id),
    FOREIGN KEY (user_id, library_id, seq) REFERENCES library_commits (user_id, library_id, seq) ON DELETE CASCADE,
    FOREIGN KEY (user_id, chunks_sha) REFERENCES objects (user_id, sha),
    CHECK (file_sha IS NOT NULL OR (size_bytes = 0 AND chunks_sha IS NULL))
);

-- #[toasty::breakpoint]
CREATE INDEX version_commit ON file_versions (user_id, library_id, seq);

-- #[toasty::breakpoint]
CREATE INDEX version_chunks ON file_versions (user_id, chunks_sha) WHERE chunks_sha IS NOT NULL;

-- #[toasty::breakpoint]
CREATE TABLE exports (
    user_id TEXT NOT NULL REFERENCES users (user_id),
    export_id TEXT NOT NULL UNIQUE CHECK (export_id <> ''),
    state TEXT NOT NULL CHECK (state IN ('running', 'ready', 'failed', 'cancelled', 'expired')),
    history BOOLEAN NOT NULL CHECK (history IN (FALSE, TRUE)),
    tz_offset INTEGER,
    archive_key TEXT UNIQUE CHECK (archive_key <> ''),
    bytes BIGINT CHECK (bytes >= 0),
    files BIGINT CHECK (files >= 0),
    created_at BIGINT NOT NULL,
    ready_at BIGINT,
    expires_at BIGINT,
    download_digest TEXT UNIQUE CHECK (download_digest <> ''),
    consumed_at BIGINT,
    PRIMARY KEY (user_id, export_id),
    CHECK (state <> 'ready' OR (archive_key IS NOT NULL AND bytes IS NOT NULL AND files IS NOT NULL
        AND ready_at IS NOT NULL AND expires_at IS NOT NULL AND expires_at > ready_at)),
    CHECK (download_digest IS NULL OR state = 'ready')
);

-- #[toasty::breakpoint]
CREATE UNIQUE INDEX running_export ON exports (user_id) WHERE state = 'running';

-- #[toasty::breakpoint]
CREATE INDEX user_exports ON exports (user_id, created_at);

-- #[toasty::breakpoint]
CREATE INDEX expiry ON exports (state, expires_at);

-- #[toasty::breakpoint]
-- Export snapshots survive renames, library removal and pruning of their original log entries.
CREATE TABLE export_roots (
    user_id TEXT NOT NULL,
    export_id TEXT NOT NULL,
    library_id TEXT NOT NULL CHECK (library_id <> ''),
    library_name TEXT NOT NULL,
    seq BIGINT NOT NULL,
    commit_sha TEXT,
    PRIMARY KEY (user_id, export_id, library_id, seq),
    FOREIGN KEY (user_id, export_id) REFERENCES exports (user_id, export_id) ON DELETE CASCADE,
    FOREIGN KEY (user_id, commit_sha) REFERENCES objects (user_id, sha),
    CHECK ((seq = 0 AND commit_sha IS NULL) OR (seq > 0 AND commit_sha IS NOT NULL))
);

-- #[toasty::breakpoint]
CREATE INDEX object_exports ON export_roots (user_id, commit_sha);
