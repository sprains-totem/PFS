CREATE TABLE publisher_state (
    id INTEGER PRIMARY KEY CHECK(id=1),
    space TEXT NOT NULL, device TEXT NOT NULL, host TEXT NOT NULL, epoch TEXT NOT NULL,
    head_epoch TEXT NOT NULL, head_seq INTEGER NOT NULL CHECK(head_seq>=0), head_hash TEXT NOT NULL,
    verified_epoch TEXT NOT NULL, verified_seq INTEGER NOT NULL CHECK(verified_seq BETWEEN 0 AND head_seq), verified_hash TEXT NOT NULL,
    mode TEXT NOT NULL CHECK(mode IN ('active','follower','stopped','needs_review')),
    genesis_json TEXT NOT NULL, retired_seq INTEGER REFERENCES sync_commits(seq),
    local_device TEXT NOT NULL, local_host TEXT NOT NULL,
    location TEXT NOT NULL
) STRICT;
CREATE TABLE sync_entries (
    id TEXT PRIMARY KEY NOT NULL, parent TEXT REFERENCES sync_entries(id) DEFERRABLE INITIALLY DEFERRED,
    name TEXT NOT NULL, name_key TEXT NOT NULL, directory INTEGER NOT NULL CHECK(directory IN (0,1)),
    name_rev INTEGER NOT NULL CHECK(name_rev>=0), parent_rev INTEGER NOT NULL CHECK(parent_rev>=0),
    UNIQUE(parent,name_key)
) STRICT;
CREATE TABLE publisher_epochs (
    epoch TEXT PRIMARY KEY NOT NULL, device TEXT NOT NULL, host TEXT NOT NULL, after_seq INTEGER NOT NULL
) STRICT;
CREATE TABLE sync_commits (
    epoch TEXT NOT NULL REFERENCES publisher_epochs(epoch), seq INTEGER NOT NULL CHECK(seq>0),
    hash TEXT NOT NULL, commit_json TEXT NOT NULL, PRIMARY KEY(epoch,seq), UNIQUE(seq)
) STRICT;
CREATE TABLE sync_operations (
    id TEXT PRIMARY KEY NOT NULL, request_digest TEXT NOT NULL, request_json TEXT NOT NULL,
    acceptance TEXT NOT NULL CHECK(acceptance IN ('pending_publish','received_by_publisher')),
    terminal_json TEXT, epoch TEXT, seq INTEGER,
    FOREIGN KEY(epoch,seq) REFERENCES sync_commits(epoch,seq),
    CHECK((terminal_json IS NULL) = (epoch IS NULL) AND (epoch IS NULL) = (seq IS NULL))
) STRICT;
CREATE TABLE sync_evidence (
    epoch TEXT NOT NULL, seq INTEGER NOT NULL, hash TEXT NOT NULL,
    reason TEXT NOT NULL, commit_json TEXT, PRIMARY KEY(epoch,seq,hash,reason)
) STRICT;
CREATE INDEX pending_operations ON sync_operations(acceptance,seq) WHERE acceptance='pending_publish';
PRAGMA user_version=1;
