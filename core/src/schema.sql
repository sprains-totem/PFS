CREATE TABLE meta(rev INTEGER NOT NULL);
INSERT INTO meta VALUES(0);
CREATE TABLE roots(id TEXT PRIMARY KEY, path TEXT UNIQUE NOT NULL, identity TEXT NOT NULL,
 role TEXT NOT NULL CHECK(role IN ('work','backup')), status TEXT NOT NULL, seen INTEGER NOT NULL);
CREATE TABLE files(id TEXT PRIMARY KEY, identity TEXT UNIQUE NOT NULL, size INTEGER NOT NULL,
 stamp TEXT NOT NULL, links INTEGER NOT NULL, modified INTEGER NOT NULL,
 taken TEXT, kind TEXT NOT NULL, ext TEXT NOT NULL, generation INTEGER NOT NULL, rev INTEGER NOT NULL DEFAULT 1,
 hash TEXT, verified INTEGER, pinned_rev INTEGER, place TEXT, date_override TEXT, note TEXT);
CREATE INDEX by_size ON files(size,hash);
CREATE INDEX by_date ON files(modified DESC,id);
CREATE TABLE entries(root TEXT NOT NULL REFERENCES roots(id), path TEXT NOT NULL, name TEXT NOT NULL,
 asset TEXT NOT NULL REFERENCES files(id), generation INTEGER NOT NULL, missing INTEGER NOT NULL DEFAULT 0,
 PRIMARY KEY(root,path)) WITHOUT ROWID;
CREATE INDEX by_asset ON entries(asset,root,missing);
CREATE TABLE jobs(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, state TEXT NOT NULL, started INTEGER, progress INTEGER DEFAULT 0, payload TEXT);
CREATE TABLE sets(id TEXT PRIMARY KEY, name TEXT UNIQUE NOT NULL, rule TEXT);
CREATE TABLE members(set_id TEXT REFERENCES sets(id) ON DELETE CASCADE,asset TEXT REFERENCES files(id),PRIMARY KEY(set_id,asset));
CREATE INDEX by_member ON members(asset,set_id);
CREATE TABLE plans(id TEXT PRIMARY KEY, rev INTEGER NOT NULL, expires INTEGER NOT NULL, intent TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'preview',receipt TEXT);
CREATE TABLE projections(root TEXT PRIMARY KEY, identity TEXT NOT NULL);
CREATE TABLE buckets(root TEXT, label TEXT, identity TEXT NOT NULL,PRIMARY KEY(root,label));
CREATE TABLE published(root TEXT, rule TEXT, asset TEXT, bucket TEXT, path TEXT NOT NULL UNIQUE, identity TEXT NOT NULL,
 PRIMARY KEY(root,rule,asset,bucket));
CREATE TABLE actions(plan TEXT REFERENCES plans(id), position INTEGER, state TEXT NOT NULL, PRIMARY KEY(plan,position));
CREATE VIEW live AS SELECT e.*,r.role,r.status FROM entries e JOIN roots r ON r.id=e.root
 WHERE e.missing=0 AND r.status IN ('online','incomplete','offline');
PRAGMA user_version=1;
CREATE TABLE visible(asset TEXT PRIMARY KEY,path TEXT, name TEXT,known INTEGER,online INTEGER,day TEXT,protected INTEGER);
CREATE INDEX by_page ON visible(day,asset);
