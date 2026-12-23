//! The pinned schema (store.md §4.3), verbatim. `open` runs it in a
//! `:memory:` database and compares `sqlite_schema` row by row (§5.2 step 5).
//! Engine: Turso (see sql.rs); the gc gate table replaces the SQL function
//! `strata_gc_active()` the design names, and the four `(x IN (..)) = (y IS
//! NULL)` checks are spelled as AND/OR (Turso cannot type the `=` form in a
//! STRICT CHECK); the accepted rows are identical.

/// Every table, index and trigger of schema version 1, plus `application_id`
/// and `user_version`. Frozen: never edit this text (stores in the field
/// were made from it); change the schema by appending to [`MIGRATIONS`].
pub(crate) const BASE_DDL: &str = r#"PRAGMA application_id = 1398035009;
PRAGMA user_version = 1;

CREATE TABLE deps_sets (
    repo        TEXT    NOT NULL,
    id          TEXT    NOT NULL CHECK (length(id) = 64 AND id NOT GLOB '*[^0-9a-f]*'),
    inputs_hash TEXT    NOT NULL CHECK (length(inputs_hash) = 64 AND inputs_hash NOT GLOB '*[^0-9a-f]*'),
    platform    TEXT    NOT NULL,
    toolchain   TEXT    NOT NULL,
    dirs        TEXT    NOT NULL CHECK (json_valid(dirs) AND json_type(dirs) = 'array'),
    origin      TEXT    NOT NULL CHECK (origin IN ('adopt', 'build', 'empty')),
    sealed_ns   INTEGER NOT NULL,
    PRIMARY KEY (repo, id),
    CHECK (origin <> 'empty' OR json_array_length(dirs) = 0)
) STRICT;

CREATE TABLE deps_attempts (
    id         INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id >= 1),
    repo       TEXT    NOT NULL,
    set_id     TEXT    NOT NULL CHECK (length(set_id) = 64 AND set_id NOT GLOB '*[^0-9a-f]*'),
    kind       TEXT    NOT NULL CHECK (kind IN ('adopt', 'build')),
    state      TEXT    NOT NULL CHECK (state IN ('running', 'sealed', 'failed', 'refused')),
    staging    TEXT    NOT NULL,
    pid        INTEGER CHECK (pid IS NULL OR pid > 0),
    started_ns INTEGER NOT NULL,
    ended_ns   INTEGER,
    error      TEXT    CHECK (error IS NULL OR json_valid(error)),
    CHECK ((state = 'running') = (ended_ns IS NULL)),
    CHECK ((state IN ('failed', 'refused') AND error IS NOT NULL) OR (state NOT IN ('failed', 'refused') AND error IS NULL))
) STRICT;
CREATE UNIQUE INDEX deps_attempts_one_running ON deps_attempts (repo, set_id) WHERE state = 'running';
CREATE INDEX deps_attempts_by_set ON deps_attempts (repo, set_id, id);

CREATE TABLE deps_proposals (
    id             INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id >= 1),
    repo           TEXT    NOT NULL,
    origin_session TEXT,
    from_set       TEXT    NOT NULL CHECK (length(from_set) = 64 AND from_set NOT GLOB '*[^0-9a-f]*'),
    from_inputs    TEXT    NOT NULL CHECK (length(from_inputs) = 64 AND from_inputs NOT GLOB '*[^0-9a-f]*'),
    to_set         TEXT    NOT NULL CHECK (length(to_set) = 64 AND to_set NOT GLOB '*[^0-9a-f]*'),
    to_inputs      TEXT    NOT NULL CHECK (length(to_inputs) = 64 AND to_inputs NOT GLOB '*[^0-9a-f]*'),
    tree           TEXT    CHECK (tree IS NULL OR (length(tree) = 40 AND tree NOT GLOB '*[^0-9a-f]*')),
    head           TEXT    CHECK (head IS NULL OR (length(head) = 40 AND head NOT GLOB '*[^0-9a-f]*')),
    state          TEXT    NOT NULL CHECK (state IN ('awaiting_publish', 'pending', 'applied', 'superseded')),
    superseded_by  INTEGER REFERENCES deps_proposals (id) DEFERRABLE INITIALLY DEFERRED,
    created_ns     INTEGER NOT NULL,
    updated_ns     INTEGER NOT NULL,
    CHECK (from_set <> to_set),
    CHECK ((tree IS NULL) = (head IS NULL)),
    CHECK (state <> 'awaiting_publish' OR tree IS NULL),
    CHECK (state NOT IN ('pending', 'applied') OR tree IS NOT NULL),
    CHECK ((state = 'superseded') = (superseded_by IS NOT NULL)),
    CHECK (superseded_by IS NULL OR superseded_by <> id),
    CHECK (origin_session IS NOT NULL OR tree IS NOT NULL)
) STRICT;
CREATE UNIQUE INDEX deps_proposals_one_pending ON deps_proposals (repo) WHERE state = 'pending';
CREATE UNIQUE INDEX deps_proposals_one_awaiting ON deps_proposals (repo, origin_session) WHERE state = 'awaiting_publish';
CREATE INDEX deps_proposals_by_superseded_by ON deps_proposals (superseded_by);
CREATE INDEX deps_proposals_by_origin ON deps_proposals (origin_session);

CREATE TABLE deps_main (
    repo        TEXT    NOT NULL PRIMARY KEY,
    tree        TEXT    NOT NULL CHECK (length(tree) = 40 AND tree NOT GLOB '*[^0-9a-f]*'),
    head        TEXT    NOT NULL CHECK (length(head) = 40 AND head NOT GLOB '*[^0-9a-f]*'),
    inputs_hash TEXT    NOT NULL CHECK (length(inputs_hash) = 64 AND inputs_hash NOT GLOB '*[^0-9a-f]*'),
    set_id      TEXT    NOT NULL CHECK (length(set_id) = 64 AND set_id NOT GLOB '*[^0-9a-f]*'),
    observed_ns INTEGER NOT NULL
) STRICT;

CREATE TABLE base_trees (
    repo       TEXT    NOT NULL,
    tree       TEXT    NOT NULL CHECK (length(tree) = 40 AND tree NOT GLOB '*[^0-9a-f]*'),
    files      INTEGER NOT NULL CHECK (files >= 0),
    created_ns INTEGER NOT NULL,
    PRIMARY KEY (repo, tree)
) STRICT;

CREATE TABLE manifest_entries (
    repo TEXT    NOT NULL,
    tree TEXT    NOT NULL,
    path TEXT    NOT NULL,
    blob TEXT    NOT NULL CHECK (length(blob) = 64 AND blob NOT GLOB '*[^0-9a-f]*'),
    mode INTEGER NOT NULL CHECK (mode IN (33188, 33261, 40960)),
    size INTEGER NOT NULL CHECK (size >= 0),
    PRIMARY KEY (repo, tree, path),
    FOREIGN KEY (repo, tree) REFERENCES base_trees (repo, tree)
) STRICT;

CREATE TABLE base_gens (
    id         INTEGER PRIMARY KEY CHECK (id >= 1),
    repo       TEXT    NOT NULL,
    tree       TEXT    NOT NULL,
    deps       TEXT    NOT NULL,
    created_ns INTEGER NOT NULL,
    UNIQUE (repo, tree, deps),
    UNIQUE (repo, id),
    FOREIGN KEY (repo, tree) REFERENCES base_trees (repo, tree),
    FOREIGN KEY (repo, deps) REFERENCES deps_sets (repo, id)
) STRICT;
CREATE INDEX base_gens_by_deps ON base_gens (repo, deps);
CREATE INDEX base_gens_by_age ON base_gens (repo, created_ns);

CREATE TABLE sessions (
    id         TEXT    NOT NULL PRIMARY KEY CHECK (id GLOB 's-[a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7]'),
    ticket     TEXT,
    root       TEXT    NOT NULL UNIQUE,
    lifecycle  TEXT    NOT NULL CHECK (lifecycle IN ('creating', 'active', 'removing', 'removed', 'unknown')),
    phase      TEXT,
    scene      TEXT    CHECK (scene IS NULL OR json_valid(scene)),
    created_ns INTEGER NOT NULL,
    removed_ns INTEGER,
    CHECK ((lifecycle = 'removed') = (removed_ns IS NOT NULL)),
    CHECK (lifecycle <> 'unknown' OR scene IS NOT NULL)
) STRICT;

CREATE TABLE workspaces (
    session    TEXT    NOT NULL REFERENCES sessions (id),
    repo       TEXT    NOT NULL,
    base_gen   INTEGER NOT NULL,
    head       TEXT    NOT NULL CHECK (length(head) = 40 AND head NOT GLOB '*[^0-9a-f]*'),
    path       TEXT    NOT NULL UNIQUE,
    tracked    INTEGER NOT NULL CHECK (tracked IN (0, 1)),
    generation INTEGER NOT NULL CHECK (generation >= 1),
    health     TEXT    NOT NULL CHECK (health IN ('ok', 'unknown')),
    scene      TEXT    CHECK (scene IS NULL OR json_valid(scene)),
    conflicts  TEXT    NOT NULL CHECK (json_valid(conflicts) AND json_type(conflicts) = 'array'),
    PRIMARY KEY (session, repo),
    FOREIGN KEY (repo, base_gen) REFERENCES base_gens (repo, id),
    CHECK (health <> 'unknown' OR scene IS NOT NULL)
) STRICT;
CREATE INDEX workspaces_by_base_gen ON workspaces (repo, base_gen);

CREATE TABLE seeds (
    session         TEXT    NOT NULL,
    repo            TEXT    NOT NULL,
    path            TEXT    NOT NULL,
    source          TEXT    NOT NULL,
    link            TEXT,
    size            INTEGER NOT NULL CHECK (size >= 0),
    source_mtime_ns INTEGER NOT NULL,
    copied_ns       INTEGER NOT NULL,
    PRIMARY KEY (session, repo, path),
    FOREIGN KEY (session, repo) REFERENCES workspaces (session, repo)
) STRICT;

CREATE TABLE move_intents (
    session    TEXT    NOT NULL,
    repo       TEXT    NOT NULL,
    n          INTEGER NOT NULL CHECK (n >= 2),
    to_tree    TEXT    NOT NULL CHECK (length(to_tree) = 40 AND to_tree NOT GLOB '*[^0-9a-f]*'),
    to_deps    TEXT    NOT NULL CHECK (length(to_deps) = 64 AND to_deps NOT GLOB '*[^0-9a-f]*'),
    head       TEXT    NOT NULL CHECK (length(head) = 40 AND head NOT GLOB '*[^0-9a-f]*'),
    staging    TEXT    NOT NULL,
    phase      TEXT,
    state      TEXT    NOT NULL CHECK (state IN ('preparing', 'swapping', 'done', 'refused', 'abandoned', 'unknown')),
    conflicts  TEXT    CHECK (conflicts IS NULL OR (json_valid(conflicts) AND json_type(conflicts) = 'array')),
    old_tree   TEXT,
    started_ns INTEGER NOT NULL,
    ended_ns   INTEGER,
    PRIMARY KEY (session, repo, n),
    FOREIGN KEY (session, repo) REFERENCES workspaces (session, repo),
    CHECK ((state IN ('preparing', 'swapping') AND ended_ns IS NULL) OR (state NOT IN ('preparing', 'swapping') AND ended_ns IS NOT NULL)),
    CHECK (old_tree IS NULL OR state = 'done'),
    CHECK (state = 'abandoned' OR (state IN ('preparing', 'refused') AND conflicts IS NULL) OR (state NOT IN ('preparing', 'refused') AND conflicts IS NOT NULL))
) STRICT;
CREATE UNIQUE INDEX move_intents_one_open ON move_intents (session, repo) WHERE state IN ('preparing', 'swapping');

CREATE TABLE checkpoints (
    session     TEXT    NOT NULL,
    id          INTEGER NOT NULL CHECK (id >= 1),
    repo        TEXT    NOT NULL,
    base_gen    INTEGER NOT NULL,
    at_ns       INTEGER NOT NULL,
    reason      TEXT    NOT NULL CHECK (reason IN ('tool_call', 'manual', 'before_publish', 'before_restore', 'before_rollout', 'before_remove')),
    reason_text TEXT,
    entries     INTEGER NOT NULL CHECK (entries >= 0),
    PRIMARY KEY (session, id),
    FOREIGN KEY (session, repo) REFERENCES workspaces (session, repo),
    FOREIGN KEY (repo, base_gen) REFERENCES base_gens (repo, id),
    CHECK ((reason IN ('tool_call', 'manual') AND reason_text IS NOT NULL) OR (reason NOT IN ('tool_call', 'manual') AND reason_text IS NULL))
) STRICT;
CREATE UNIQUE INDEX checkpoints_by_tool_call ON checkpoints (session, repo, reason_text) WHERE reason = 'tool_call';
CREATE INDEX checkpoints_by_repo ON checkpoints (session, repo, id);
CREATE INDEX checkpoints_by_base_gen ON checkpoints (repo, base_gen);

CREATE TABLE blobs (
    id         TEXT    NOT NULL PRIMARY KEY CHECK (length(id) = 64 AND id NOT GLOB '*[^0-9a-f]*'),
    size       INTEGER NOT NULL CHECK (size >= 0),
    created_ns INTEGER NOT NULL
) STRICT;

CREATE TABLE overlay_entries (
    session    TEXT    NOT NULL,
    checkpoint INTEGER NOT NULL,
    path       TEXT    NOT NULL,
    kind       TEXT    NOT NULL CHECK (kind IN ('added', 'modified', 'deleted', 'renamed', 'untracked')),
    blob       TEXT    REFERENCES blobs (id),
    from_path  TEXT,
    mode       INTEGER NOT NULL,
    PRIMARY KEY (session, checkpoint, path),
    FOREIGN KEY (session, checkpoint) REFERENCES checkpoints (session, id),
    CHECK ((kind = 'deleted') = (blob IS NULL)),
    CHECK ((kind = 'renamed') = (from_path IS NOT NULL)),
    CHECK ((kind = 'deleted' AND mode = 0) OR (kind <> 'deleted' AND mode IN (33188, 33261, 40960)))
) STRICT;
CREATE UNIQUE INDEX overlay_entries_by_from ON overlay_entries (session, checkpoint, from_path) WHERE from_path IS NOT NULL;
CREATE INDEX overlay_entries_by_blob ON overlay_entries (blob);

CREATE TABLE publishes (
    id         INTEGER PRIMARY KEY CHECK (id >= 1),
    phase      TEXT    NOT NULL CHECK (phase IN ('running', 'done', 'unknown')),
    started_ns INTEGER NOT NULL,
    ended_ns   INTEGER,
    outcome    TEXT    CHECK (outcome IS NULL OR json_valid(outcome)),
    CHECK ((phase = 'running') = (ended_ns IS NULL))
) STRICT;

CREATE TABLE publish_items (
    publish    INTEGER NOT NULL REFERENCES publishes (id),
    batch      INTEGER NOT NULL CHECK (batch >= 0),
    item       INTEGER NOT NULL CHECK (item >= 0),
    session    TEXT    NOT NULL,
    repo       TEXT    NOT NULL,
    checkpoint INTEGER NOT NULL CHECK (checkpoint >= 1),
    path       TEXT    NOT NULL,
    PRIMARY KEY (publish, batch, item)
) STRICT;
CREATE INDEX publish_items_by_checkpoint ON publish_items (session, checkpoint);

CREATE TABLE refs_audit (
    id        INTEGER PRIMARY KEY CHECK (id >= 1),
    at_ns     INTEGER NOT NULL,
    repo      TEXT    NOT NULL,
    op        TEXT    NOT NULL CHECK (op IN ('update_ref', 'push')),
    ref_name  TEXT    NOT NULL,
    old_oid   TEXT    CHECK (old_oid IS NULL OR (length(old_oid) = 40 AND old_oid NOT GLOB '*[^0-9a-f]*')),
    new_oid   TEXT    NOT NULL CHECK (length(new_oid) = 40 AND new_oid NOT GLOB '*[^0-9a-f]*'),
    outcome   TEXT    NOT NULL CHECK (outcome IN ('applied', 'head_moved', 'pushed', 'refused', 'unknown')),
    publish   INTEGER REFERENCES publishes (id),
    confirmed TEXT    CHECK (confirmed IS NULL OR json_valid(confirmed)),
    detail    TEXT,
    CHECK (op <> 'update_ref' OR (ref_name GLOB 'refs/strata/*' AND outcome IN ('applied', 'head_moved'))),
    CHECK (op <> 'push' OR outcome IN ('pushed', 'refused', 'unknown'))
) STRICT;
CREATE INDEX refs_audit_by_publish ON refs_audit (publish);

CREATE TABLE gc_runs (
    id          INTEGER PRIMARY KEY CHECK (id >= 1),
    scope       TEXT,
    started_ns  INTEGER NOT NULL,
    ended_ns    INTEGER NOT NULL,
    outcome     TEXT    NOT NULL CHECK (outcome IN ('complete', 'partial')),
    report      TEXT    NOT NULL CHECK (json_valid(report)),
    scrub_after TEXT    CHECK (scrub_after IS NULL OR (length(scrub_after) = 64 AND scrub_after NOT GLOB '*[^0-9a-f]*')),
    CHECK (scope IS NULL OR scrub_after IS NULL)
) STRICT;
CREATE INDEX gc_runs_by_scope ON gc_runs (scope, id);

-- The gc delete gate (engine: Turso has no host-registered SQL functions,
-- so the `*_delete_gc_only` triggers read this one-row table). gc sets
-- active = 1 as the first statement of its write transaction and back to 0
-- as the last one, so no committed state ever has active = 1.
CREATE TABLE strata_gc_gate (
    id     INTEGER PRIMARY KEY CHECK (id = 1),
    active INTEGER NOT NULL CHECK (active IN (0, 1))
) STRICT;
INSERT INTO strata_gc_gate (id, active) VALUES (1, 0);
CREATE TRIGGER strata_gc_gate_no_insert BEFORE INSERT ON strata_gc_gate BEGIN SELECT RAISE(ABORT, 'illegal insert: strata_gc_gate'); END;
CREATE TRIGGER strata_gc_gate_no_delete BEFORE DELETE ON strata_gc_gate BEGIN SELECT RAISE(ABORT, 'append-only: strata_gc_gate'); END;

CREATE TRIGGER deps_sets_no_update        BEFORE UPDATE ON deps_sets        BEGIN SELECT RAISE(ABORT, 'immutable: deps_sets'); END;
CREATE TRIGGER base_trees_no_update       BEFORE UPDATE ON base_trees       BEGIN SELECT RAISE(ABORT, 'immutable: base_trees'); END;
CREATE TRIGGER manifest_entries_no_update BEFORE UPDATE ON manifest_entries BEGIN SELECT RAISE(ABORT, 'immutable: manifest_entries'); END;
CREATE TRIGGER base_gens_no_update        BEFORE UPDATE ON base_gens        BEGIN SELECT RAISE(ABORT, 'immutable: base_gens'); END;
CREATE TRIGGER seeds_no_update            BEFORE UPDATE ON seeds            BEGIN SELECT RAISE(ABORT, 'immutable: seeds'); END;
CREATE TRIGGER checkpoints_no_update      BEFORE UPDATE ON checkpoints      BEGIN SELECT RAISE(ABORT, 'immutable: checkpoints'); END;
CREATE TRIGGER blobs_no_update            BEFORE UPDATE ON blobs            BEGIN SELECT RAISE(ABORT, 'immutable: blobs'); END;
CREATE TRIGGER overlay_entries_no_update  BEFORE UPDATE ON overlay_entries  BEGIN SELECT RAISE(ABORT, 'immutable: overlay_entries'); END;
CREATE TRIGGER publish_items_no_update    BEFORE UPDATE ON publish_items    BEGIN SELECT RAISE(ABORT, 'immutable: publish_items'); END;
CREATE TRIGGER refs_audit_no_update       BEFORE UPDATE ON refs_audit       BEGIN SELECT RAISE(ABORT, 'immutable: refs_audit'); END;
CREATE TRIGGER gc_runs_no_update          BEFORE UPDATE ON gc_runs          BEGIN SELECT RAISE(ABORT, 'immutable: gc_runs'); END;

CREATE TRIGGER sessions_insert_guard BEFORE INSERT ON sessions
WHEN NEW.lifecycle <> 'creating' OR NEW.scene IS NOT NULL OR NEW.removed_ns IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'illegal insert: sessions'); END;
CREATE TRIGGER sessions_update_guard BEFORE UPDATE ON sessions
WHEN NEW.id IS NOT OLD.id OR NEW.ticket IS NOT OLD.ticket OR NEW.root IS NOT OLD.root OR NEW.created_ns IS NOT OLD.created_ns
  OR (NEW.phase IS NOT OLD.phase AND NEW.lifecycle NOT IN ('creating', 'removing'))
  OR (NEW.scene IS NOT OLD.scene AND NOT (NEW.lifecycle = 'unknown' AND OLD.lifecycle <> 'unknown'))
  OR NOT ((NEW.lifecycle = OLD.lifecycle AND OLD.lifecycle IN ('creating', 'removing'))
       OR (OLD.lifecycle = 'creating' AND NEW.lifecycle IN ('active', 'unknown'))
       OR (OLD.lifecycle = 'active'   AND NEW.lifecycle = 'removing')
       OR (OLD.lifecycle = 'removing' AND NEW.lifecycle IN ('removed', 'unknown'))
       OR (OLD.lifecycle = 'unknown'  AND NEW.lifecycle = 'removing'))
BEGIN SELECT RAISE(ABORT, 'illegal update: sessions'); END;

CREATE TRIGGER workspaces_insert_guard BEFORE INSERT ON workspaces
WHEN NEW.generation <> 1 OR NEW.health <> 'ok' OR NEW.scene IS NOT NULL OR json_array_length(NEW.conflicts) <> 0
BEGIN SELECT RAISE(ABORT, 'illegal insert: workspaces'); END;
CREATE TRIGGER workspaces_update_guard BEFORE UPDATE ON workspaces
WHEN NEW.session IS NOT OLD.session OR NEW.repo IS NOT OLD.repo OR NEW.path IS NOT OLD.path OR NEW.tracked IS NOT OLD.tracked
  OR ((NEW.base_gen IS NOT OLD.base_gen OR NEW.head IS NOT OLD.head OR NEW.generation IS NOT OLD.generation OR NEW.conflicts IS NOT OLD.conflicts)
      AND NOT (NEW.generation > OLD.generation AND OLD.tracked = 1 AND NEW.health = 'ok'
               AND NEW.generation IS (SELECT MAX(n) FROM move_intents WHERE session = NEW.session AND repo = NEW.repo)))
  OR (NEW.health IS NOT OLD.health
      AND NOT (OLD.health = 'ok' AND NEW.health = 'unknown')
      AND NOT (OLD.health = 'unknown' AND NEW.health = 'ok'
               AND (SELECT lifecycle FROM sessions WHERE id = NEW.session) IS 'active'
               AND (SELECT state FROM move_intents WHERE session = NEW.session AND repo = NEW.repo ORDER BY n DESC LIMIT 1) IS 'unknown'))
  OR (NEW.scene IS NOT OLD.scene AND NOT (OLD.health = 'ok' AND NEW.health = 'unknown'))
BEGIN SELECT RAISE(ABORT, 'illegal update: workspaces'); END;

CREATE TRIGGER move_intents_insert_guard BEFORE INSERT ON move_intents
WHEN NEW.state <> 'preparing' OR NEW.old_tree IS NOT NULL OR NEW.ended_ns IS NOT NULL
  OR NEW.n <= (SELECT generation FROM workspaces WHERE session = NEW.session AND repo = NEW.repo)
  OR NEW.n <= (SELECT COALESCE(MAX(n), 0) FROM move_intents WHERE session = NEW.session AND repo = NEW.repo)
BEGIN SELECT RAISE(ABORT, 'illegal insert: move_intents'); END;
CREATE TRIGGER move_intents_update_guard BEFORE UPDATE ON move_intents
WHEN NEW.session IS NOT OLD.session OR NEW.repo IS NOT OLD.repo OR NEW.n IS NOT OLD.n OR NEW.to_tree IS NOT OLD.to_tree
  OR NEW.to_deps IS NOT OLD.to_deps OR NEW.head IS NOT OLD.head OR NEW.staging IS NOT OLD.staging OR NEW.started_ns IS NOT OLD.started_ns
  OR (NEW.phase IS NOT OLD.phase AND OLD.state NOT IN ('preparing', 'swapping'))
  OR (NEW.conflicts IS NOT OLD.conflicts AND NOT (OLD.state = 'preparing' AND NEW.state = 'swapping'))
  OR (NEW.old_tree IS NOT OLD.old_tree AND NOT (OLD.old_tree IS NULL AND OLD.state IN ('done', 'unknown') AND NEW.state = 'done'))
  OR NOT ((NEW.state = OLD.state AND OLD.state IN ('preparing', 'swapping'))
       OR (NEW.state = OLD.state AND OLD.state = 'done' AND NEW.ended_ns IS OLD.ended_ns)
       OR (OLD.state = 'preparing' AND NEW.state IN ('swapping', 'refused', 'abandoned'))
       OR (OLD.state = 'swapping'  AND NEW.state IN ('done', 'unknown'))
       OR (OLD.state = 'unknown'   AND NEW.state IN ('done', 'abandoned')
           AND NEW.n IS (SELECT MAX(n) FROM move_intents WHERE session = NEW.session AND repo = NEW.repo)
           AND (SELECT lifecycle FROM sessions WHERE id = NEW.session) IS 'active'
           AND EXISTS (SELECT 1 FROM workspaces
                       WHERE session = NEW.session AND repo = NEW.repo AND health = 'ok'
                         AND (generation = NEW.n) = (NEW.state = 'done'))))
BEGIN SELECT RAISE(ABORT, 'illegal update: move_intents'); END;

CREATE TRIGGER deps_attempts_insert_guard BEFORE INSERT ON deps_attempts
WHEN NEW.state <> 'running' OR NEW.pid IS NOT NULL OR NEW.error IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'illegal insert: deps_attempts'); END;
CREATE TRIGGER deps_attempts_update_guard BEFORE UPDATE ON deps_attempts
WHEN NEW.id IS NOT OLD.id OR NEW.repo IS NOT OLD.repo OR NEW.set_id IS NOT OLD.set_id OR NEW.kind IS NOT OLD.kind
  OR NEW.staging IS NOT OLD.staging OR NEW.started_ns IS NOT OLD.started_ns
  OR (NEW.pid IS NOT OLD.pid AND NOT (OLD.pid IS NULL AND NEW.state = 'running'))
  OR OLD.state <> 'running'
BEGIN SELECT RAISE(ABORT, 'illegal update: deps_attempts'); END;

CREATE TRIGGER deps_proposals_insert_guard BEFORE INSERT ON deps_proposals
WHEN NEW.state NOT IN ('awaiting_publish', 'pending') OR NEW.superseded_by IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'illegal insert: deps_proposals'); END;
CREATE TRIGGER deps_proposals_update_guard BEFORE UPDATE ON deps_proposals
WHEN NEW.id IS NOT OLD.id OR NEW.repo IS NOT OLD.repo OR NEW.origin_session IS NOT OLD.origin_session
  OR NEW.from_set IS NOT OLD.from_set OR NEW.from_inputs IS NOT OLD.from_inputs OR NEW.to_set IS NOT OLD.to_set
  OR NEW.to_inputs IS NOT OLD.to_inputs OR NEW.created_ns IS NOT OLD.created_ns
  OR ((NEW.tree IS NOT OLD.tree OR NEW.head IS NOT OLD.head) AND NOT (OLD.state = 'awaiting_publish' AND NEW.state = 'pending'))
  OR NOT ((OLD.state = 'awaiting_publish' AND NEW.state IN ('pending', 'superseded'))
       OR (OLD.state = 'pending' AND NEW.state IN ('applied', 'superseded')))
BEGIN SELECT RAISE(ABORT, 'illegal update: deps_proposals'); END;

CREATE TRIGGER deps_main_update_guard BEFORE UPDATE ON deps_main
WHEN NEW.repo IS NOT OLD.repo
BEGIN SELECT RAISE(ABORT, 'illegal update: deps_main'); END;

CREATE TRIGGER publishes_insert_guard BEFORE INSERT ON publishes
WHEN NEW.phase <> 'running'
BEGIN SELECT RAISE(ABORT, 'illegal insert: publishes'); END;
CREATE TRIGGER publishes_update_guard BEFORE UPDATE ON publishes
WHEN NEW.id IS NOT OLD.id OR NEW.started_ns IS NOT OLD.started_ns
  OR NOT ((OLD.phase = 'running' AND NEW.phase IN ('done', 'unknown')) OR (OLD.phase = 'unknown' AND NEW.phase = 'done')
       OR (OLD.phase IN ('unknown', 'done') AND NEW.phase = OLD.phase AND NEW.ended_ns IS OLD.ended_ns
           AND NEW.outcome IS NOT OLD.outcome))
BEGIN SELECT RAISE(ABORT, 'illegal update: publishes'); END;

CREATE TRIGGER deps_sets_delete_gc_only        BEFORE DELETE ON deps_sets        WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: deps_sets'); END;
CREATE TRIGGER deps_attempts_delete_gc_only    BEFORE DELETE ON deps_attempts    WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: deps_attempts'); END;
CREATE TRIGGER deps_proposals_delete_gc_only   BEFORE DELETE ON deps_proposals   WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: deps_proposals'); END;
CREATE TRIGGER deps_main_delete_gc_only        BEFORE DELETE ON deps_main        WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: deps_main'); END;
CREATE TRIGGER base_trees_delete_gc_only       BEFORE DELETE ON base_trees       WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: base_trees'); END;
CREATE TRIGGER manifest_entries_delete_gc_only BEFORE DELETE ON manifest_entries WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: manifest_entries'); END;
CREATE TRIGGER base_gens_delete_gc_only        BEFORE DELETE ON base_gens        WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: base_gens'); END;
CREATE TRIGGER sessions_delete_gc_only         BEFORE DELETE ON sessions         WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: sessions'); END;
CREATE TRIGGER workspaces_delete_gc_only       BEFORE DELETE ON workspaces       WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: workspaces'); END;
CREATE TRIGGER seeds_delete_gc_only            BEFORE DELETE ON seeds            WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: seeds'); END;
CREATE TRIGGER move_intents_delete_gc_only     BEFORE DELETE ON move_intents     WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: move_intents'); END;
CREATE TRIGGER checkpoints_delete_gc_only      BEFORE DELETE ON checkpoints      WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: checkpoints'); END;
CREATE TRIGGER blobs_delete_gc_only            BEFORE DELETE ON blobs            WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: blobs'); END;
CREATE TRIGGER overlay_entries_delete_gc_only  BEFORE DELETE ON overlay_entries  WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: overlay_entries'); END;
CREATE TRIGGER gc_runs_delete_gc_only          BEFORE DELETE ON gc_runs          WHEN NOT (SELECT active FROM strata_gc_gate) BEGIN SELECT RAISE(ABORT, 'delete outside gc: gc_runs'); END;
CREATE TRIGGER publishes_no_delete     BEFORE DELETE ON publishes     BEGIN SELECT RAISE(ABORT, 'append-only: publishes'); END;
CREATE TRIGGER publish_items_no_delete BEFORE DELETE ON publish_items BEGIN SELECT RAISE(ABORT, 'append-only: publish_items'); END;
CREATE TRIGGER refs_audit_no_delete    BEFORE DELETE ON refs_audit    BEGIN SELECT RAISE(ABORT, 'append-only: refs_audit'); END;
"#;

pub(crate) const APPLICATION_ID: i64 = 1398035009;

/// One forward-only schema step (store.md §4.4): `sql` takes a store at
/// `to - 1` to `to` and ends with `PRAGMA user_version = {to};`. It runs in
/// one transaction with every other pending step; append-only, never edited.
pub(crate) struct Migration {
    pub(crate) to: u32,
    pub(crate) name: &'static str,
    pub(crate) sql: &'static str,
}

/// v2: `sessions.agent`, the agent that created the session (immutable; the
/// CHECK is the `AgentName` alphabet); and `dev_ports`, the per-workspace
/// dev-port leases (store.md §4.4a: one 4-aligned block `base..base+3`;
/// `UNIQUE(base)` means no two leases overlap).
pub(crate) const MIGRATIONS: &[Migration] = &[
    Migration {
        to: 2,
        name: "sessions.agent+dev_ports",
        sql: r#"
ALTER TABLE sessions ADD COLUMN agent TEXT CHECK (agent IS NULL OR (length(agent) BETWEEN 1 AND 64 AND length(CAST(agent AS BLOB)) = length(agent) AND agent GLOB '[A-Za-z0-9]*' AND agent NOT GLOB '*[^A-Za-z0-9._-]*'));
CREATE TRIGGER sessions_agent_guard BEFORE UPDATE ON sessions WHEN NEW.agent IS NOT OLD.agent BEGIN SELECT RAISE(ABORT, 'immutable: sessions.agent'); END;
CREATE TABLE dev_ports (
    session TEXT    NOT NULL REFERENCES sessions (id),
    repo    TEXT    NOT NULL,
    base    INTEGER NOT NULL UNIQUE CHECK (base BETWEEN 1024 AND 65532 AND base % 4 = 0),
    PRIMARY KEY (session, repo),
    FOREIGN KEY (session, repo) REFERENCES workspaces (session, repo)
) STRICT;
PRAGMA user_version = 2;
"#,
    },
    Migration {
        to: 3,
        name: "rebase_pending+move_activity+rm_attempts",
        sql: r#"
CREATE TABLE rm_attempts (
    session     TEXT    PRIMARY KEY NOT NULL REFERENCES sessions (id),
    at_ns       INTEGER NOT NULL,
    outcome     TEXT    NOT NULL CHECK (outcome IN ('refused', 'failed')),
    detail_json TEXT    NOT NULL CHECK (json_valid(detail_json) AND json_type(detail_json) = 'object')
) STRICT;
CREATE TABLE rebase_pending (
    session         TEXT    NOT NULL,
    repo            TEXT    NOT NULL,
    rev             INTEGER NOT NULL CHECK (rev >= 0),
    from_tree       TEXT    NOT NULL CHECK (length(from_tree) = 40 AND from_tree NOT GLOB '*[^0-9a-f]*'),
    from_deps       TEXT    NOT NULL CHECK (length(from_deps) = 64 AND from_deps NOT GLOB '*[^0-9a-f]*'),
    head            TEXT    CHECK (head IS NULL OR (length(head) = 40 AND head NOT GLOB '*[^0-9a-f]*')),
    tree            TEXT    CHECK (tree IS NULL OR (length(tree) = 40 AND tree NOT GLOB '*[^0-9a-f]*')),
    planned_head    TEXT    CHECK (planned_head IS NULL OR (length(planned_head) = 40 AND planned_head NOT GLOB '*[^0-9a-f]*')),
    planned_tree    TEXT    CHECK (planned_tree IS NULL OR (length(planned_tree) = 40 AND planned_tree NOT GLOB '*[^0-9a-f]*')),
    planned_publish INTEGER CHECK (planned_publish IS NULL OR planned_publish >= 1),
    reason          TEXT    NOT NULL,
    detail_json     TEXT    CHECK (detail_json IS NULL OR json_valid(detail_json)),
    first_at_ns     INTEGER NOT NULL,
    last_at_ns      INTEGER NOT NULL,
    attempts        INTEGER NOT NULL CHECK (attempts >= 0),
    unpushed        INTEGER NOT NULL DEFAULT 0 CHECK (unpushed IN (0, 1)),
    PRIMARY KEY (session, repo),
    FOREIGN KEY (session, repo) REFERENCES workspaces (session, repo),
    CHECK ((head IS NULL) = (tree IS NULL)),
    CHECK ((planned_head IS NULL) = (planned_tree IS NULL))
) STRICT;
CREATE TABLE move_activity (
    session          TEXT    NOT NULL,
    repo             TEXT    NOT NULL,
    n                INTEGER NOT NULL,
    policy           TEXT    NOT NULL CHECK (policy IN ('auto')),
    m0_ns            INTEGER NOT NULL,
    t0_ns            INTEGER NOT NULL,
    root_names_json  TEXT    NOT NULL CHECK (json_valid(root_names_json) AND json_type(root_names_json) = 'array'),
    entries          INTEGER NOT NULL CHECK (entries >= 0),
    late_writes_json TEXT    CHECK (late_writes_json IS NULL OR json_valid(late_writes_json)),
    passes_json      TEXT    CHECK (passes_json IS NULL OR json_valid(passes_json)),
    PRIMARY KEY (session, repo, n),
    FOREIGN KEY (session, repo, n) REFERENCES move_intents (session, repo, n)
) STRICT;
PRAGMA user_version = 3;
"#,
    },
    Migration {
        to: 4,
        name: "main-sync",
        sql: r#"
ALTER TABLE rebase_pending ADD COLUMN source TEXT NOT NULL DEFAULT 'publish' CHECK (source IN ('publish','replay','main'));
ALTER TABLE rebase_pending ADD COLUMN to_deps TEXT CHECK (to_deps IS NULL OR (length(to_deps) = 64 AND to_deps NOT GLOB '*[^0-9a-f]*'));
ALTER TABLE deps_proposals ADD COLUMN from_head TEXT CHECK (from_head IS NULL OR (length(from_head) = 40 AND from_head NOT GLOB '*[^0-9a-f]*'));
CREATE TABLE deps_auto (
    proposal   INTEGER PRIMARY KEY REFERENCES deps_proposals (id),
    state      TEXT NOT NULL CHECK (state IN ('installing','ready','install_failed','applied')),
    error_json TEXT CHECK (error_json IS NULL OR json_valid(error_json)),
    at_ns      INTEGER NOT NULL
) STRICT;
CREATE TABLE repo_fetch (
    repo     TEXT PRIMARY KEY NOT NULL,
    at_ns    INTEGER NOT NULL,
    ok       INTEGER NOT NULL CHECK (ok IN (0,1)),
    error    TEXT,
    ok_at_ns INTEGER
) STRICT;
CREATE TABLE sync_report (
    session    TEXT NOT NULL,
    repo       TEXT NOT NULL,
    target     TEXT NOT NULL CHECK (length(target) = 40 AND target NOT GLOB '*[^0-9a-f]*'),
    generation INTEGER NOT NULL,
    path       TEXT NOT NULL,
    kind       TEXT NOT NULL,
    ours_blob  TEXT CHECK (ours_blob IS NULL OR (length(ours_blob) = 64 AND ours_blob NOT GLOB '*[^0-9a-f]*')),
    hunks_json TEXT NOT NULL CHECK (json_valid(hunks_json)),
    PRIMARY KEY (session, repo, path),
    FOREIGN KEY (session, repo) REFERENCES workspaces (session, repo)
) STRICT;
CREATE TABLE move_activity_v4_copy (
    session          TEXT    NOT NULL,
    repo             TEXT    NOT NULL,
    n                INTEGER NOT NULL,
    policy           TEXT    NOT NULL CHECK (policy IN ('auto','agent')),
    m0_ns            INTEGER NOT NULL,
    t0_ns            INTEGER NOT NULL,
    root_names_json  TEXT    NOT NULL CHECK (json_valid(root_names_json) AND json_type(root_names_json) = 'array'),
    entries          INTEGER NOT NULL CHECK (entries >= 0),
    late_writes_json TEXT    CHECK (late_writes_json IS NULL OR json_valid(late_writes_json)),
    passes_json      TEXT    CHECK (passes_json IS NULL OR json_valid(passes_json)),
    PRIMARY KEY (session, repo, n),
    FOREIGN KEY (session, repo, n) REFERENCES move_intents (session, repo, n)
) STRICT;
INSERT INTO move_activity_v4_copy SELECT * FROM move_activity;
DROP TABLE move_activity;
CREATE TABLE move_activity (
    session          TEXT    NOT NULL,
    repo             TEXT    NOT NULL,
    n                INTEGER NOT NULL,
    policy           TEXT    NOT NULL CHECK (policy IN ('auto','agent')),
    m0_ns            INTEGER NOT NULL,
    t0_ns            INTEGER NOT NULL,
    root_names_json  TEXT    NOT NULL CHECK (json_valid(root_names_json) AND json_type(root_names_json) = 'array'),
    entries          INTEGER NOT NULL CHECK (entries >= 0),
    late_writes_json TEXT    CHECK (late_writes_json IS NULL OR json_valid(late_writes_json)),
    passes_json      TEXT    CHECK (passes_json IS NULL OR json_valid(passes_json)),
    PRIMARY KEY (session, repo, n),
    FOREIGN KEY (session, repo, n) REFERENCES move_intents (session, repo, n)
) STRICT;
INSERT INTO move_activity SELECT * FROM move_activity_v4_copy;
DROP TABLE move_activity_v4_copy;
PRAGMA user_version = 4;
"#,
    },
    Migration {
        to: 5,
        name: "sync_resolution_history+conflict_acknowledgement",
        sql: r#"
DROP TRIGGER workspaces_update_guard;
CREATE TRIGGER workspaces_update_guard BEFORE UPDATE ON workspaces
WHEN NEW.session IS NOT OLD.session OR NEW.repo IS NOT OLD.repo OR NEW.path IS NOT OLD.path OR NEW.tracked IS NOT OLD.tracked
  OR ((NEW.base_gen IS NOT OLD.base_gen OR NEW.head IS NOT OLD.head OR NEW.generation IS NOT OLD.generation OR NEW.conflicts IS NOT OLD.conflicts)
      AND NOT (NEW.generation > OLD.generation AND OLD.tracked = 1 AND NEW.health = 'ok'
               AND NEW.generation IS (SELECT MAX(n) FROM move_intents WHERE session = NEW.session AND repo = NEW.repo))
      AND NOT (NEW.base_gen IS OLD.base_gen AND NEW.head IS OLD.head AND NEW.generation IS OLD.generation
               AND OLD.tracked = 1 AND OLD.health = 'ok' AND NEW.health = 'ok'
               AND NEW.scene IS OLD.scene
               AND (OLD.scene IS NULL
                    OR COALESCE((SELECT state FROM move_intents WHERE session = NEW.session AND repo = NEW.repo ORDER BY n DESC LIMIT 1), '') IN ('done', 'abandoned', 'refused'))
               AND (SELECT lifecycle FROM sessions WHERE id = NEW.session) IS 'active'
               AND NOT EXISTS (SELECT 1 FROM move_intents WHERE session = NEW.session AND repo = NEW.repo AND state IN ('preparing', 'swapping'))
               AND json_array_length(NEW.conflicts) < json_array_length(OLD.conflicts)
               AND NOT EXISTS (SELECT 1 FROM json_each(NEW.conflicts) AS n WHERE n.type <> 'text' OR NOT EXISTS (SELECT 1 FROM json_each(OLD.conflicts) AS o WHERE o.value = n.value))))
  OR (NEW.health IS NOT OLD.health
      AND NOT (OLD.health = 'ok' AND NEW.health = 'unknown')
      AND NOT (OLD.health = 'unknown' AND NEW.health = 'ok'
               AND (SELECT lifecycle FROM sessions WHERE id = NEW.session) IS 'active'
               AND (SELECT state FROM move_intents WHERE session = NEW.session AND repo = NEW.repo ORDER BY n DESC LIMIT 1) IS 'unknown'))
  OR (NEW.scene IS NOT OLD.scene AND NOT (OLD.health = 'ok' AND NEW.health = 'unknown'))
BEGIN SELECT RAISE(ABORT, 'illegal update: workspaces'); END;
CREATE TABLE sync_move_history (
    session TEXT NOT NULL,
    repo TEXT NOT NULL,
    n INTEGER NOT NULL,
    resolution_json TEXT NOT NULL CHECK (json_valid(resolution_json) AND json_type(resolution_json) = 'object'),
    PRIMARY KEY (session, repo, n),
    FOREIGN KEY (session, repo, n) REFERENCES move_intents (session, repo, n)
) STRICT;
CREATE TRIGGER sync_move_history_insert_guard BEFORE INSERT ON sync_move_history
WHEN (SELECT state FROM move_intents WHERE session = NEW.session AND repo = NEW.repo AND n = NEW.n) IS NOT 'preparing'
BEGIN SELECT RAISE(ABORT, 'resolution outside preparing move'); END;
CREATE TRIGGER sync_move_history_no_update BEFORE UPDATE ON sync_move_history
BEGIN SELECT RAISE(ABORT, 'immutable: sync_move_history'); END;
CREATE TRIGGER sync_move_history_delete_gc_only BEFORE DELETE ON sync_move_history
WHEN NOT (SELECT active FROM strata_gc_gate)
BEGIN SELECT RAISE(ABORT, 'delete outside gc: sync_move_history'); END;
PRAGMA user_version = 5;
"#,
    },
    Migration {
        to: 6,
        name: "publish_message+activity_scope",
        sql: r#"
ALTER TABLE publishes ADD COLUMN message TEXT CHECK (message IS NULL OR length(message) BETWEEN 1 AND 65536);
CREATE TRIGGER publishes_message_guard BEFORE UPDATE ON publishes
WHEN NEW.message IS NOT OLD.message
BEGIN SELECT RAISE(ABORT, 'publishes.message is immutable'); END;
ALTER TABLE move_activity ADD COLUMN skip_json TEXT;
PRAGMA user_version = 6;
"#,
    },
    Migration {
        to: 7,
        name: "session_marks",
        sql: r#"
CREATE TABLE session_marks (
    session TEXT PRIMARY KEY NOT NULL REFERENCES sessions (id),
    state TEXT NOT NULL CHECK (state = 'done'),
    note TEXT CHECK (note IS NULL OR length(CAST(note AS BLOB)) BETWEEN 1 AND 2000),
    by_kind TEXT NOT NULL CHECK (by_kind IN ('agent', 'cli', 'gui', 'daemon')),
    at_ns INTEGER NOT NULL
) STRICT;
CREATE TRIGGER session_marks_insert_guard BEFORE INSERT ON session_marks
WHEN (SELECT lifecycle FROM sessions WHERE id = NEW.session) NOT IN ('active', 'unknown')
BEGIN SELECT RAISE(ABORT, 'mark outside active/unknown lifecycle'); END;
CREATE TRIGGER session_marks_update_guard BEFORE UPDATE ON session_marks
WHEN NEW.session IS NOT OLD.session OR (SELECT lifecycle FROM sessions WHERE id = NEW.session) NOT IN ('active', 'unknown')
BEGIN SELECT RAISE(ABORT, 'illegal update: session_marks'); END;
CREATE TRIGGER session_marks_delete_guard BEFORE DELETE ON session_marks
WHEN NOT (SELECT active FROM strata_gc_gate) AND (SELECT lifecycle FROM sessions WHERE id = OLD.session) NOT IN ('active', 'unknown')
BEGIN SELECT RAISE(ABORT, 'delete outside active/unknown lifecycle or gc: session_marks'); END;
PRAGMA user_version = 7;
"#,
    },
    Migration {
        to: 8,
        name: "archive_index",
        sql: r#"
CREATE TABLE archive_shards (
    shard_id      TEXT    NOT NULL PRIMARY KEY,
    rel_path      TEXT    NOT NULL UNIQUE,
    created_at    INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    session_count INTEGER NOT NULL CHECK (session_count >= 0),
    row_count     INTEGER NOT NULL CHECK (row_count >= 0),
    size_bytes    INTEGER NOT NULL CHECK (size_bytes >= 0)
) STRICT;
CREATE TABLE archived_sessions (
    session_id       TEXT    NOT NULL PRIMARY KEY,
    shard_id         TEXT    NOT NULL REFERENCES archive_shards (shard_id),
    name             TEXT,
    repo_key         TEXT,
    state            TEXT,
    created_at       INTEGER,
    removed_at       INTEGER,
    archived_at      INTEGER NOT NULL,
    checkpoint_count INTEGER NOT NULL DEFAULT 0 CHECK (checkpoint_count >= 0),
    publish_count    INTEGER NOT NULL DEFAULT 0 CHECK (publish_count >= 0)
) STRICT;
CREATE INDEX archived_sessions_by_shard ON archived_sessions (shard_id);
CREATE INDEX archived_sessions_by_removed ON archived_sessions (removed_at);
CREATE INDEX archived_sessions_by_archived ON archived_sessions (archived_at);
PRAGMA user_version = 8;
"#,
    },
    // v9: `checkpoint_overlay_refs`: a checkpoint can share the entry list of an
    // earlier one. `snapshots` (the request and its life), `snapshot_repos` (what
    // was captured, written once with the verdict) and `snapshot_pins` (what is
    // protected now; gone once released). The pins reference the base generation
    // and the checkpoint, so no gc can drop either under them.
    Migration {
        to: 9,
        name: "checkpoint_overlay_refs+snapshots",
        sql: r#"
CREATE TABLE checkpoint_overlay_refs (
    session    TEXT    NOT NULL,
    checkpoint INTEGER NOT NULL,
    source     INTEGER NOT NULL,
    PRIMARY KEY (session, checkpoint),
    FOREIGN KEY (session, checkpoint) REFERENCES checkpoints (session, id),
    FOREIGN KEY (session, source) REFERENCES checkpoints (session, id),
    CHECK (source < checkpoint)
) STRICT;
CREATE INDEX checkpoint_overlay_refs_by_source ON checkpoint_overlay_refs (session, source);
CREATE TRIGGER checkpoint_overlay_refs_insert_guard BEFORE INSERT ON checkpoint_overlay_refs
WHEN NOT EXISTS (SELECT 1 FROM checkpoints a JOIN checkpoints b
                   ON b.session = a.session AND b.repo = a.repo AND b.base_gen = a.base_gen AND b.entries = a.entries
                 WHERE a.session = NEW.session AND a.id = NEW.checkpoint AND b.id = NEW.source AND a.entries > 0)
  OR EXISTS (SELECT 1 FROM checkpoint_overlay_refs r WHERE r.session = NEW.session AND r.checkpoint = NEW.source)
  OR EXISTS (SELECT 1 FROM checkpoint_overlay_refs r WHERE r.session = NEW.session AND r.source = NEW.checkpoint)
  OR EXISTS (SELECT 1 FROM overlay_entries e WHERE e.session = NEW.session AND e.checkpoint = NEW.checkpoint)
BEGIN SELECT RAISE(ABORT, 'illegal insert: checkpoint_overlay_refs'); END;
CREATE TRIGGER checkpoint_overlay_refs_no_update BEFORE UPDATE ON checkpoint_overlay_refs
BEGIN SELECT RAISE(ABORT, 'immutable: checkpoint_overlay_refs'); END;
CREATE TRIGGER checkpoint_overlay_refs_delete_gc_only BEFORE DELETE ON checkpoint_overlay_refs
WHEN NOT (SELECT active FROM strata_gc_gate)
BEGIN SELECT RAISE(ABORT, 'delete outside gc: checkpoint_overlay_refs'); END;
CREATE TRIGGER overlay_entries_shared_no_delete BEFORE DELETE ON overlay_entries
WHEN EXISTS (SELECT 1 FROM checkpoint_overlay_refs r WHERE r.session = OLD.session AND r.source = OLD.checkpoint)
BEGIN SELECT RAISE(ABORT, 'delete of a shared list: overlay_entries'); END;
CREATE TABLE snapshots (
    id              TEXT    NOT NULL PRIMARY KEY CHECK (id GLOB 'snap-[a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7]'),
    session         TEXT    NOT NULL REFERENCES sessions (id),
    state           TEXT    NOT NULL CHECK (state IN ('capturing', 'ready', 'releasing', 'released')),
    strict          INTEGER NOT NULL CHECK (strict IN (0, 1)),
    note            TEXT    CHECK (note IS NULL OR length(CAST(note AS BLOB)) BETWEEN 1 AND 2000),
    created_ns      INTEGER NOT NULL,
    expires_ns      INTEGER NOT NULL,
    scan_started_ns INTEGER,
    verified_ns     INTEGER,
    attempts        INTEGER CHECK (attempts IS NULL OR attempts >= 1),
    release_reason  TEXT    CHECK (release_reason IS NULL OR release_reason IN ('dropped', 'expired', 'failed', 'interrupted')),
    released_ns     INTEGER,
    UNIQUE (id, session),
    CHECK (expires_ns > created_ns),
    CHECK ((verified_ns IS NULL) = (scan_started_ns IS NULL)),
    CHECK ((verified_ns IS NULL) = (attempts IS NULL)),
    CHECK (state <> 'capturing' OR verified_ns IS NULL),
    CHECK (state <> 'ready' OR verified_ns IS NOT NULL),
    CHECK ((state IN ('releasing', 'released') AND release_reason IS NOT NULL) OR (state NOT IN ('releasing', 'released') AND release_reason IS NULL)),
    CHECK ((state = 'released') = (released_ns IS NOT NULL))
) STRICT;
CREATE INDEX snapshots_by_session ON snapshots (session, created_ns);
CREATE TABLE snapshot_repos (
    snapshot   TEXT    NOT NULL,
    session    TEXT    NOT NULL,
    repo       TEXT    NOT NULL,
    tracked    INTEGER NOT NULL CHECK (tracked IN (0, 1)),
    generation INTEGER NOT NULL CHECK (generation >= 1),
    head       TEXT    NOT NULL CHECK (length(head) = 40 AND head NOT GLOB '*[^0-9a-f]*'),
    base_tree  TEXT    NOT NULL CHECK (length(base_tree) = 40 AND base_tree NOT GLOB '*[^0-9a-f]*'),
    base_deps  TEXT    NOT NULL CHECK (length(base_deps) = 64 AND base_deps NOT GLOB '*[^0-9a-f]*'),
    checkpoint INTEGER CHECK (checkpoint IS NULL OR checkpoint >= 1),
    uncaptured TEXT    NOT NULL CHECK (json_valid(uncaptured) AND json_type(uncaptured) = 'array'),
    deps       TEXT    NOT NULL CHECK (json_valid(deps) AND json_type(deps) = 'object'),
    PRIMARY KEY (snapshot, repo),
    FOREIGN KEY (snapshot, session) REFERENCES snapshots (id, session),
    CHECK ((tracked = 1) = (checkpoint IS NOT NULL))
) STRICT;
CREATE TABLE snapshot_pins (
    snapshot   TEXT    NOT NULL,
    session    TEXT    NOT NULL,
    repo       TEXT    NOT NULL,
    base_gen   INTEGER NOT NULL,
    checkpoint INTEGER,
    ref_name   TEXT    NOT NULL CHECK (ref_name GLOB 'refs/strata/snapshots/*'),
    ref_oid    TEXT    NOT NULL CHECK (length(ref_oid) = 40 AND ref_oid NOT GLOB '*[^0-9a-f]*'),
    PRIMARY KEY (snapshot, repo),
    FOREIGN KEY (snapshot, session) REFERENCES snapshots (id, session),
    FOREIGN KEY (repo, base_gen) REFERENCES base_gens (repo, id),
    FOREIGN KEY (session, checkpoint) REFERENCES checkpoints (session, id)
) STRICT;
CREATE INDEX snapshot_pins_by_base_gen ON snapshot_pins (repo, base_gen);
CREATE INDEX snapshot_pins_by_checkpoint ON snapshot_pins (session, checkpoint);
CREATE TRIGGER snapshots_insert_guard BEFORE INSERT ON snapshots
WHEN NEW.state <> 'capturing' OR (SELECT lifecycle FROM sessions WHERE id = NEW.session) IS NOT 'active'
BEGIN SELECT RAISE(ABORT, 'illegal insert: snapshots'); END;
CREATE TRIGGER snapshots_update_guard BEFORE UPDATE ON snapshots
WHEN NEW.id IS NOT OLD.id OR NEW.session IS NOT OLD.session OR NEW.strict IS NOT OLD.strict OR NEW.note IS NOT OLD.note
  OR NEW.created_ns IS NOT OLD.created_ns OR NEW.expires_ns IS NOT OLD.expires_ns
  OR ((NEW.scan_started_ns IS NOT OLD.scan_started_ns OR NEW.verified_ns IS NOT OLD.verified_ns OR NEW.attempts IS NOT OLD.attempts)
      AND NEW.state <> 'ready')
  OR (NEW.release_reason IS NOT OLD.release_reason AND NEW.state <> 'releasing')
  OR NOT ((OLD.state = 'capturing' AND NEW.state = 'ready'
           AND EXISTS (SELECT 1 FROM snapshot_repos WHERE snapshot = NEW.id)
           AND (SELECT count(*) FROM snapshot_repos WHERE snapshot = NEW.id) = (SELECT count(*) FROM snapshot_pins WHERE snapshot = NEW.id))
       OR (OLD.state IN ('capturing', 'ready') AND NEW.state = 'releasing')
       OR (OLD.state = 'releasing' AND NEW.state = 'released'
           AND NOT EXISTS (SELECT 1 FROM snapshot_pins WHERE snapshot = NEW.id)))
BEGIN SELECT RAISE(ABORT, 'illegal update: snapshots'); END;
CREATE TRIGGER snapshots_delete_gc_only BEFORE DELETE ON snapshots
WHEN NOT (SELECT active FROM strata_gc_gate) OR OLD.state <> 'released'
BEGIN SELECT RAISE(ABORT, 'delete outside gc or before release: snapshots'); END;
CREATE TRIGGER snapshot_repos_insert_guard BEFORE INSERT ON snapshot_repos
WHEN (SELECT state FROM snapshots WHERE id = NEW.snapshot) IS NOT 'capturing'
  OR NOT EXISTS (SELECT 1 FROM snapshot_pins p WHERE p.snapshot = NEW.snapshot AND p.repo = NEW.repo
                   AND p.ref_oid = NEW.head AND p.checkpoint IS NEW.checkpoint)
BEGIN SELECT RAISE(ABORT, 'illegal insert: snapshot_repos'); END;
CREATE TRIGGER snapshot_repos_no_update BEFORE UPDATE ON snapshot_repos
BEGIN SELECT RAISE(ABORT, 'immutable: snapshot_repos'); END;
CREATE TRIGGER snapshot_repos_delete_gc_only BEFORE DELETE ON snapshot_repos
WHEN NOT (SELECT active FROM strata_gc_gate)
BEGIN SELECT RAISE(ABORT, 'delete outside gc: snapshot_repos'); END;
CREATE TRIGGER snapshot_pins_insert_guard BEFORE INSERT ON snapshot_pins
WHEN NEW.checkpoint IS NOT NULL OR (SELECT state FROM snapshots WHERE id = NEW.snapshot) IS NOT 'capturing'
  OR NOT EXISTS (SELECT 1 FROM workspaces w WHERE w.session = NEW.session AND w.repo = NEW.repo
                   AND w.base_gen = NEW.base_gen AND w.head = NEW.ref_oid)
BEGIN SELECT RAISE(ABORT, 'illegal insert: snapshot_pins'); END;
CREATE TRIGGER snapshot_pins_update_guard BEFORE UPDATE ON snapshot_pins
WHEN NEW.snapshot IS NOT OLD.snapshot OR NEW.session IS NOT OLD.session OR NEW.repo IS NOT OLD.repo
  OR NEW.base_gen IS NOT OLD.base_gen OR NEW.ref_name IS NOT OLD.ref_name OR NEW.ref_oid IS NOT OLD.ref_oid
  OR OLD.checkpoint IS NOT NULL OR (SELECT state FROM snapshots WHERE id = NEW.snapshot) IS NOT 'capturing'
  OR NOT EXISTS (SELECT 1 FROM checkpoints k WHERE k.session = NEW.session AND k.id = NEW.checkpoint
                   AND k.repo = NEW.repo AND k.base_gen = NEW.base_gen)
BEGIN SELECT RAISE(ABORT, 'illegal update: snapshot_pins'); END;
CREATE TRIGGER snapshot_pins_delete_guard BEFORE DELETE ON snapshot_pins
WHEN (SELECT state FROM snapshots WHERE id = OLD.snapshot) IS NOT 'releasing'
BEGIN SELECT RAISE(ABORT, 'delete outside release: snapshot_pins'); END;
PRAGMA user_version = 9;
"#,
    },
    // v10: strict publish plans. `publish_plans` and `publish_plan_repos` are
    // what was reviewed, written once in one transaction. They pin nothing: a
    // plan names checkpoints, and a session that is gone ends it.
    // `publish_plan_claims` is how far each repo got: one publish at a time may
    // have a repo, and a commit that is on the chain, or a push that may have
    // been sent, is never taken back or begun again. While a ref update has no
    // end, what it was to write stays on record.
    // `publish_plan_repos_by_plan` is for gc: the engine finds the children of a
    // deleted row only in an index on exactly the key's columns, and reads the
    // whole table without one.
    //
    // `forks` (the sessions made from a snapshot) and `fork_repos` (where
    // each of their repos started). The parent and the snapshot are names, not
    // references: gc may take both while the fork lives. What the fork needs is
    // its own: its workspace rows keep the base generations, its pin refs keep
    // the commits, and `checkpoint` is its copy of the state it started from.
    // `merges` and `merge_repos` are what came back: a merge belongs to the
    // parent, and names the fork and the snapshot of the parent before it.
    // Whether a repo is merged is what the move `move_n` says, not a column.
    // `reverts` are the `before_restore` checkpoints of the restores that took
    // the merge out of the workspace and put it back in, in turns.
    Migration {
        to: 10,
        name: "publish_plans+forks",
        sql: r#"
CREATE TABLE publish_plans (
    id         TEXT    NOT NULL PRIMARY KEY CHECK (id GLOB 'plan-[a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7]'),
    created_ns INTEGER NOT NULL,
    expires_ns INTEGER NOT NULL,
    landed     TEXT    NOT NULL CHECK (json_valid(landed) AND json_type(landed) = 'array'),
    CHECK (expires_ns > created_ns)
) STRICT;
CREATE INDEX publish_plans_by_expiry ON publish_plans (expires_ns);
CREATE TABLE publish_plan_repos (
    plan      TEXT    NOT NULL REFERENCES publish_plans (id),
    seq       INTEGER NOT NULL CHECK (seq >= 0),
    repo      TEXT    NOT NULL,
    branch    TEXT    NOT NULL,
    base      TEXT    NOT NULL CHECK (length(base) = 40 AND base NOT GLOB '*[^0-9a-f]*'),
    base_tree TEXT    NOT NULL CHECK (length(base_tree) = 40 AND base_tree NOT GLOB '*[^0-9a-f]*'),
    tree      TEXT    NOT NULL CHECK (length(tree) = 40 AND tree NOT GLOB '*[^0-9a-f]*'),
    detail    TEXT    NOT NULL CHECK (json_valid(detail) AND json_type(detail) = 'object'),
    PRIMARY KEY (plan, repo),
    UNIQUE (plan, seq),
    CHECK (tree <> base_tree)
) STRICT;
CREATE INDEX publish_plan_repos_by_plan ON publish_plan_repos (plan);
CREATE TRIGGER publish_plans_no_update BEFORE UPDATE ON publish_plans
BEGIN SELECT RAISE(ABORT, 'immutable: publish_plans'); END;
CREATE TRIGGER publish_plans_delete_gc_only BEFORE DELETE ON publish_plans
WHEN NOT (SELECT active FROM strata_gc_gate)
BEGIN SELECT RAISE(ABORT, 'delete outside gc: publish_plans'); END;
CREATE TRIGGER publish_plan_repos_no_update BEFORE UPDATE ON publish_plan_repos
BEGIN SELECT RAISE(ABORT, 'immutable: publish_plan_repos'); END;
CREATE TRIGGER publish_plan_repos_delete_gc_only BEFORE DELETE ON publish_plan_repos
WHEN NOT (SELECT active FROM strata_gc_gate)
BEGIN SELECT RAISE(ABORT, 'delete outside gc: publish_plan_repos'); END;
CREATE TABLE publish_plan_claims (
    plan             TEXT    NOT NULL,
    repo             TEXT    NOT NULL,
    publish          INTEGER NOT NULL UNIQUE REFERENCES publishes (id),
    attempts         INTEGER NOT NULL CHECK (attempts >= 1),
    commit_state     TEXT    NOT NULL CHECK (commit_state IN ('not_started', 'running', 'done')),
    ref_state        TEXT    NOT NULL CHECK (ref_state IN ('not_started', 'running', 'done', 'unknown')),
    push_state       TEXT    NOT NULL CHECK (push_state IN ('not_requested', 'not_started', 'running', 'done', 'rejected', 'unknown')),
    rebase_state     TEXT    NOT NULL CHECK (rebase_state IN ('not_started', 'running', 'done', 'waiting', 'unknown')),
    auto_close_state TEXT    NOT NULL CHECK (auto_close_state IN ('not_requested', 'not_started', 'running', 'done', 'waiting')),
    commit_oid       TEXT    CHECK (commit_oid IS NULL OR (length(commit_oid) = 40 AND commit_oid NOT GLOB '*[^0-9a-f]*')),
    replaced         TEXT    CHECK (replaced IS NULL OR (length(replaced) = 40 AND replaced NOT GLOB '*[^0-9a-f]*')),
    push_message     TEXT,
    claimed_ns       INTEGER NOT NULL,
    updated_ns       INTEGER NOT NULL,
    PRIMARY KEY (plan, repo),
    FOREIGN KEY (plan, repo) REFERENCES publish_plan_repos (plan, repo),
    CHECK ((commit_state = 'done') = (commit_oid IS NOT NULL)),
    CHECK (ref_state = 'not_started' OR commit_state = 'done'),
    CHECK (ref_state = 'done' OR (push_state IN ('not_requested', 'not_started') AND rebase_state = 'not_started')),
    CHECK (push_message IS NULL OR push_state = 'rejected')
) STRICT;
CREATE INDEX publish_plan_claims_by_repo ON publish_plan_claims (repo);
CREATE TRIGGER publish_plan_claims_insert_guard BEFORE INSERT ON publish_plan_claims
WHEN (SELECT phase FROM publishes WHERE id = NEW.publish) IS NOT 'running' OR NEW.ref_state IS NOT 'not_started'
BEGIN SELECT RAISE(ABORT, 'illegal insert: publish_plan_claims'); END;
CREATE TRIGGER publish_plan_claims_update_guard BEFORE UPDATE ON publish_plan_claims
WHEN NEW.plan IS NOT OLD.plan OR NEW.repo IS NOT OLD.repo
  OR (OLD.ref_state = 'done' AND NEW.ref_state IS NOT 'done')
  OR (OLD.ref_state = 'unknown' AND NEW.ref_state = 'running')
  OR (OLD.ref_state IS NOT 'not_started' AND NEW.ref_state IS NOT 'not_started'
      AND (NEW.commit_oid IS NOT OLD.commit_oid OR NEW.replaced IS NOT OLD.replaced))
  OR (OLD.push_state = 'done' AND NEW.push_state IS NOT 'done')
  OR (OLD.push_state = 'rejected' AND NEW.push_state NOT IN ('rejected', 'done'))
  OR (OLD.push_state = 'unknown' AND NEW.push_state = 'running')
  OR (OLD.push_state IN ('running', 'unknown') AND NEW.push_state IN ('not_started', 'not_requested'))
  OR (NEW.publish IS NOT OLD.publish AND (OLD.ref_state IS NOT 'not_started' OR NEW.ref_state IS NOT 'not_started'
      OR (SELECT phase FROM publishes WHERE id = OLD.publish) IS NOT 'done'
      OR (SELECT phase FROM publishes WHERE id = NEW.publish) IS NOT 'running'))
BEGIN SELECT RAISE(ABORT, 'illegal update: publish_plan_claims'); END;
CREATE TRIGGER publish_plan_claims_delete_guard BEFORE DELETE ON publish_plan_claims
WHEN NOT (SELECT active FROM strata_gc_gate) OR OLD.commit_state = 'running'
  OR OLD.ref_state IN ('running', 'unknown') OR OLD.push_state IN ('running', 'unknown')
BEGIN SELECT RAISE(ABORT, 'illegal delete: publish_plan_claims'); END;
CREATE TABLE forks (
    session    TEXT    NOT NULL PRIMARY KEY REFERENCES sessions (id),
    parent     TEXT    NOT NULL CHECK (parent GLOB 's-[a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7]'),
    snapshot   TEXT    NOT NULL CHECK (snapshot GLOB 'snap-[a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7]'),
    state      TEXT    NOT NULL CHECK (state IN ('creating', 'ready')),
    created_ns INTEGER NOT NULL,
    CHECK (parent <> session)
) STRICT;
CREATE INDEX forks_by_parent ON forks (parent, created_ns);
CREATE INDEX forks_by_snapshot ON forks (snapshot);
CREATE TABLE fork_repos (
    session           TEXT    NOT NULL REFERENCES forks (session),
    repo              TEXT    NOT NULL,
    tracked           INTEGER NOT NULL CHECK (tracked IN (0, 1)),
    head              TEXT    NOT NULL CHECK (length(head) = 40 AND head NOT GLOB '*[^0-9a-f]*'),
    base_tree         TEXT    NOT NULL CHECK (length(base_tree) = 40 AND base_tree NOT GLOB '*[^0-9a-f]*'),
    base_deps         TEXT    NOT NULL CHECK (length(base_deps) = 64 AND base_deps NOT GLOB '*[^0-9a-f]*'),
    parent_generation INTEGER NOT NULL CHECK (parent_generation >= 1),
    parent_checkpoint INTEGER CHECK (parent_checkpoint IS NULL OR parent_checkpoint >= 1),
    ref_name          TEXT    NOT NULL CHECK (ref_name GLOB 'refs/strata/pins/*'),
    checkpoint        INTEGER,
    PRIMARY KEY (session, repo),
    FOREIGN KEY (session, repo) REFERENCES workspaces (session, repo),
    FOREIGN KEY (session, checkpoint) REFERENCES checkpoints (session, id),
    CHECK ((tracked = 1) = (parent_checkpoint IS NOT NULL)),
    CHECK (tracked = 1 OR checkpoint IS NULL)
) STRICT;
CREATE INDEX fork_repos_by_checkpoint ON fork_repos (session, checkpoint);
CREATE TRIGGER forks_insert_guard BEFORE INSERT ON forks
WHEN NEW.state <> 'creating' OR (SELECT lifecycle FROM sessions WHERE id = NEW.session) IS NOT 'creating'
  OR NOT EXISTS (SELECT 1 FROM snapshots n WHERE n.id = NEW.snapshot AND n.session = NEW.parent AND n.state = 'ready')
BEGIN SELECT RAISE(ABORT, 'illegal insert: forks'); END;
CREATE TRIGGER forks_update_guard BEFORE UPDATE ON forks
WHEN NEW.session IS NOT OLD.session OR NEW.parent IS NOT OLD.parent OR NEW.snapshot IS NOT OLD.snapshot
  OR NEW.created_ns IS NOT OLD.created_ns OR OLD.state <> 'creating' OR NEW.state <> 'ready'
  OR (SELECT lifecycle FROM sessions WHERE id = NEW.session) IS NOT 'creating'
  OR EXISTS (SELECT 1 FROM fork_repos r WHERE r.session = NEW.session AND r.tracked = 1 AND r.checkpoint IS NULL)
  OR (SELECT count(*) FROM fork_repos WHERE session = NEW.session) <> (SELECT count(*) FROM workspaces WHERE session = NEW.session)
BEGIN SELECT RAISE(ABORT, 'illegal update: forks'); END;
CREATE TRIGGER forks_delete_gc_only BEFORE DELETE ON forks
WHEN NOT (SELECT active FROM strata_gc_gate)
BEGIN SELECT RAISE(ABORT, 'delete outside gc: forks'); END;
CREATE TRIGGER fork_repos_insert_guard BEFORE INSERT ON fork_repos
WHEN NEW.checkpoint IS NOT NULL OR (SELECT state FROM forks WHERE session = NEW.session) IS NOT 'creating'
  OR NOT EXISTS (SELECT 1 FROM snapshot_repos n WHERE n.snapshot = (SELECT snapshot FROM forks WHERE session = NEW.session)
                   AND n.repo = NEW.repo AND n.tracked = NEW.tracked AND n.head = NEW.head
                   AND n.base_tree = NEW.base_tree AND n.base_deps = NEW.base_deps
                   AND n.generation = NEW.parent_generation AND n.checkpoint IS NEW.parent_checkpoint)
  OR NOT EXISTS (SELECT 1 FROM workspaces w WHERE w.session = NEW.session AND w.repo = NEW.repo
                   AND w.tracked = NEW.tracked AND w.head = NEW.head AND w.generation = 1
                   AND w.base_gen = (SELECT id FROM base_gens g WHERE g.repo = NEW.repo AND g.tree = NEW.base_tree AND g.deps = NEW.base_deps))
BEGIN SELECT RAISE(ABORT, 'illegal insert: fork_repos'); END;
CREATE TRIGGER fork_repos_update_guard BEFORE UPDATE ON fork_repos
WHEN NEW.session IS NOT OLD.session OR NEW.repo IS NOT OLD.repo OR NEW.tracked IS NOT OLD.tracked OR NEW.head IS NOT OLD.head
  OR NEW.base_tree IS NOT OLD.base_tree OR NEW.base_deps IS NOT OLD.base_deps OR NEW.parent_generation IS NOT OLD.parent_generation
  OR NEW.parent_checkpoint IS NOT OLD.parent_checkpoint OR NEW.ref_name IS NOT OLD.ref_name
  OR OLD.checkpoint IS NOT NULL OR (SELECT state FROM forks WHERE session = NEW.session) IS NOT 'creating'
  OR NOT EXISTS (SELECT 1 FROM checkpoints k WHERE k.session = NEW.session AND k.id = NEW.checkpoint AND k.repo = NEW.repo
                   AND k.base_gen = (SELECT base_gen FROM workspaces w WHERE w.session = NEW.session AND w.repo = NEW.repo))
BEGIN SELECT RAISE(ABORT, 'illegal update: fork_repos'); END;
CREATE TRIGGER fork_repos_delete_gc_only BEFORE DELETE ON fork_repos
WHEN NOT (SELECT active FROM strata_gc_gate)
BEGIN SELECT RAISE(ABORT, 'delete outside gc: fork_repos'); END;
CREATE TABLE merges (
    id         INTEGER PRIMARY KEY CHECK (id >= 1),
    parent     TEXT    NOT NULL REFERENCES sessions (id),
    fork       TEXT    NOT NULL CHECK (fork GLOB 's-[a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7]'),
    snapshot   TEXT    NOT NULL CHECK (snapshot GLOB 'snap-[a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7][a-z2-7]'),
    state      TEXT    NOT NULL CHECK (state IN ('running', 'done', 'stopped')),
    started_ns INTEGER NOT NULL,
    ended_ns   INTEGER,
    CHECK (parent <> fork),
    CHECK ((state = 'running') = (ended_ns IS NULL))
) STRICT;
CREATE UNIQUE INDEX merges_one_running ON merges (parent) WHERE state = 'running';
CREATE INDEX merges_by_parent ON merges (parent, id);
CREATE TABLE merge_repos (
    merge_id  INTEGER NOT NULL REFERENCES merges (id),
    parent    TEXT    NOT NULL,
    repo      TEXT    NOT NULL,
    fork_from INTEGER NOT NULL CHECK (fork_from >= 1),
    fork_to   INTEGER NOT NULL CHECK (fork_to >= fork_from),
    ours      INTEGER NOT NULL,
    changed   INTEGER NOT NULL CHECK (changed IN (0, 1)),
    move_n    INTEGER,
    reverts   TEXT    NOT NULL DEFAULT '[]' CHECK (json_valid(reverts) AND json_type(reverts) = 'array'),
    PRIMARY KEY (merge_id, repo),
    FOREIGN KEY (parent, repo) REFERENCES workspaces (session, repo),
    FOREIGN KEY (parent, ours) REFERENCES checkpoints (session, id),
    FOREIGN KEY (parent, repo, move_n) REFERENCES move_intents (session, repo, n),
    CHECK (changed = 1 OR move_n IS NULL)
) STRICT;
CREATE INDEX merge_repos_by_checkpoint ON merge_repos (parent, ours);
CREATE INDEX merge_repos_by_move ON merge_repos (parent, repo, move_n);
CREATE TRIGGER merges_insert_guard BEFORE INSERT ON merges
WHEN NEW.state <> 'running' OR (SELECT lifecycle FROM sessions WHERE id = NEW.parent) IS NOT 'active'
  OR (SELECT lifecycle FROM sessions WHERE id = NEW.fork) IS NOT 'active'
  OR NOT EXISTS (SELECT 1 FROM forks f WHERE f.session = NEW.fork AND f.parent = NEW.parent AND f.state = 'ready')
  OR NOT EXISTS (SELECT 1 FROM snapshots n WHERE n.id = NEW.snapshot AND n.session = NEW.parent AND n.state = 'ready')
BEGIN SELECT RAISE(ABORT, 'illegal insert: merges'); END;
CREATE TRIGGER merges_update_guard BEFORE UPDATE ON merges
WHEN NEW.id IS NOT OLD.id OR NEW.parent IS NOT OLD.parent OR NEW.fork IS NOT OLD.fork OR NEW.snapshot IS NOT OLD.snapshot
  OR NEW.started_ns IS NOT OLD.started_ns OR OLD.state <> 'running' OR NEW.state = 'running'
  OR (NEW.state = 'done' AND EXISTS (SELECT 1 FROM merge_repos r WHERE r.merge_id = NEW.id AND r.changed = 1
        AND (SELECT m.state FROM move_intents m WHERE m.session = r.parent AND m.repo = r.repo AND m.n = r.move_n) IS NOT 'done'))
BEGIN SELECT RAISE(ABORT, 'illegal update: merges'); END;
CREATE TRIGGER merges_delete_gc_only BEFORE DELETE ON merges
WHEN NOT (SELECT active FROM strata_gc_gate)
BEGIN SELECT RAISE(ABORT, 'delete outside gc: merges'); END;
CREATE TRIGGER merge_repos_insert_guard BEFORE INSERT ON merge_repos
WHEN NEW.move_n IS NOT NULL OR NEW.reverts <> '[]'
  OR NOT EXISTS (SELECT 1 FROM merges g JOIN snapshot_repos n ON n.snapshot = g.snapshot
                   WHERE g.id = NEW.merge_id AND g.parent = NEW.parent AND g.state = 'running'
                   AND n.repo = NEW.repo AND n.checkpoint = NEW.ours)
BEGIN SELECT RAISE(ABORT, 'illegal insert: merge_repos'); END;
CREATE TRIGGER merge_repos_update_guard BEFORE UPDATE ON merge_repos
WHEN NEW.merge_id IS NOT OLD.merge_id OR NEW.parent IS NOT OLD.parent OR NEW.repo IS NOT OLD.repo
  OR NEW.fork_from IS NOT OLD.fork_from OR NEW.fork_to IS NOT OLD.fork_to OR NEW.ours IS NOT OLD.ours
  OR NEW.changed IS NOT OLD.changed OR (NEW.move_n IS OLD.move_n) = (NEW.reverts = OLD.reverts)
  OR (NEW.reverts <> OLD.reverts AND json_array_length(NEW.reverts) <> json_array_length(OLD.reverts) + 1)
  OR (NEW.move_n IS NOT OLD.move_n AND (OLD.move_n IS NOT NULL
        OR (SELECT state FROM merges WHERE id = NEW.merge_id) IS NOT 'running'
        OR (SELECT m.state FROM move_intents m WHERE m.session = NEW.parent AND m.repo = NEW.repo AND m.n = NEW.move_n) IS NOT 'preparing'))
BEGIN SELECT RAISE(ABORT, 'illegal update: merge_repos'); END;
CREATE TRIGGER merge_repos_delete_gc_only BEFORE DELETE ON merge_repos
WHEN NOT (SELECT active FROM strata_gc_gate)
BEGIN SELECT RAISE(ABORT, 'delete outside gc: merge_repos'); END;
PRAGMA user_version = 10;
"#,
    },
];

/// The oldest schema version this build opens (and migrates from).
pub(crate) const BASE_VERSION: u32 = 1;
/// The schema version this build writes.
pub(crate) const LATEST: u32 = BASE_VERSION + MIGRATIONS.len() as u32;

/// The full DDL of schema version `v` (`BASE_VERSION..=LATEST`).
pub(crate) fn ddl(v: u32) -> String {
    let mut s = String::from(BASE_DDL);
    for m in MIGRATIONS.iter().filter(|m| m.to <= v) {
        s.push_str(m.sql);
    }
    s
}

/// The steps that take `from` to `LATEST`, as one batch.
pub(crate) fn pending(from: u32) -> impl Iterator<Item = &'static Migration> {
    MIGRATIONS.iter().filter(move |m| m.to > from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_store_schema_matches_latest() {
        assert_eq!(strata_types::STORE_SCHEMA, LATEST);
    }

    #[test]
    fn migrations_are_contiguous_and_set_their_version() {
        assert!(BASE_DDL.contains("PRAGMA user_version = 1;"));
        for (i, m) in MIGRATIONS.iter().enumerate() {
            assert_eq!(m.to, BASE_VERSION + 1 + i as u32, "{}", m.name);
            assert!(
                m.sql
                    .trim_end()
                    .ends_with(&format!("PRAGMA user_version = {};", m.to)),
                "{}",
                m.name
            );
        }
        assert_eq!(LATEST, 10);
        assert_eq!(pending(1).count(), 9);
        assert_eq!(pending(2).count(), 8);
        assert_eq!(pending(3).count(), 7);
        assert_eq!(pending(LATEST).count(), 0);
        assert!(ddl(1) == BASE_DDL && ddl(2).len() > BASE_DDL.len() && ddl(3).len() > ddl(2).len());
    }
}
