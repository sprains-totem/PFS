CREATE TABLE auto_rules(
 id TEXT PRIMARY KEY, source TEXT NOT NULL REFERENCES roots(id),
 target TEXT UNIQUE NOT NULL REFERENCES projections(root), by_field TEXT NOT NULL CHECK(by_field IN ('kind','year','place')),
 source_scope TEXT NOT NULL, target_scope TEXT NOT NULL,
 enabled INTEGER NOT NULL CHECK(enabled IN (0,1)), tip INTEGER NOT NULL DEFAULT 0 CHECK(tip>=0),
 cursor INTEGER NOT NULL DEFAULT 0 CHECK(cursor>=0 AND cursor<=tip),
 seen_count INTEGER NOT NULL DEFAULT 0 CHECK(seen_count>=0),
 fault TEXT, fault_task INTEGER
);
CREATE TABLE auto_seen(
 rule TEXT NOT NULL REFERENCES auto_rules(id), asset TEXT NOT NULL REFERENCES files(id), label TEXT NOT NULL,
 PRIMARY KEY(rule,asset,label)
) WITHOUT ROWID;
CREATE TABLE auto_events(
 rule TEXT NOT NULL REFERENCES auto_rules(id), seq INTEGER NOT NULL CHECK(seq>0),
 expected INTEGER NOT NULL CHECK(expected>=0), done INTEGER NOT NULL DEFAULT 0 CHECK(done IN(0,1)),
 PRIMARY KEY(rule,seq)
) WITHOUT ROWID;
CREATE TABLE auto_tasks(
 rule TEXT NOT NULL, seq INTEGER NOT NULL, pos INTEGER NOT NULL CHECK(pos>=0),
 asset TEXT NOT NULL REFERENCES files(id), label TEXT NOT NULL, bucket TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('queued','armed','done','skipped')),
 src TEXT, dest TEXT, identity TEXT,
 CHECK(state='skipped' OR (state='queued')=(src IS NULL AND dest IS NULL AND identity IS NULL)),
 CHECK(state IN ('queued','skipped') OR (src IS NOT NULL AND dest IS NOT NULL AND identity IS NOT NULL)),
 FOREIGN KEY(rule,seq) REFERENCES auto_events(rule,seq),
 FOREIGN KEY(rule,asset,label) REFERENCES auto_seen(rule,asset,label),
 PRIMARY KEY(rule,seq,pos), UNIQUE(rule,asset,label)
) WITHOUT ROWID;
PRAGMA user_version=2;
