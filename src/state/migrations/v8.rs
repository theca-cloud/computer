//! Version 8, a Mac's drives in pages (theca/computer#200), from 1.7.0's and
//! 1.8.0's version 7: one counter stamps every drive's changes, a removed drive
//! is remembered, and a drive says when macOS was told of its folder. `pair` is
//! rebuilt, a column added by ALTER TABLE being stored with spacing a fresh
//! state's schema can't spell the same. The counter starts past every drive's
//! own; showing a drive renumbers it (`State::show_drive`).

use rusqlite::Transaction;

use crate::state::Result;

pub fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        r#"
CREATE TABLE pair_v8 (
    id INTEGER PRIMARY KEY,
    -- What leaves the state (macOS's item identifiers): a UUIDv7.
    uuid TEXT NOT NULL UNIQUE,
    account INTEGER NOT NULL REFERENCES account ON DELETE CASCADE,
    library TEXT NOT NULL,
    -- The library's root folder (the parent of the top-level entries).
    root TEXT NOT NULL,
    library_name TEXT NOT NULL,
    path TEXT NOT NULL,
    -- The local folder's file ID: a missing or replaced folder stops the pair.
    root_file_id TEXT,
    -- The last event applied; NULL: the pair needs a resync.
    position INTEGER,
    -- That event's ID, sent back with the position: a server restored from
    -- a backup reuses the numbers past its restore point.
    position_event TEXT,
    paused INTEGER NOT NULL DEFAULT 0,
    -- Why it stopped: its folder (missing, replaced, unreadable...), its
    -- library deleted, or its access removed. NULL: it runs.
    stop TEXT CHECK (stop IN ('folder', 'library_deleted', 'access_removed')),
    -- What the user is told about a stop for its folder.
    stop_detail TEXT,
    writable INTEGER NOT NULL DEFAULT 1,
    -- What it's doing, for status: written by the engine.
    activity TEXT NOT NULL DEFAULT 'waiting',
    -- The account's engine stopped on this error (tried again every 30 s),
    -- until its next activity.
    error TEXT,
    synced_at INTEGER,
    -- A sync pair, or a drive (its files' content fetched when opened).
    mode TEXT NOT NULL DEFAULT 'sync' CHECK (mode IN ('sync', 'drive')),
    -- Drives: the number of its last change (`drive_counter`), moved by `theca
    -- keep` and `free` (a running engine looks).
    seq INTEGER NOT NULL DEFAULT 0,
    -- Drives on macOS: the number its folder was first told to the system
    -- with; NULL: the system wasn't told of it.
    shown_seq INTEGER,
    UNIQUE (account, library)
);
INSERT INTO pair_v8 (id, uuid, account, library, root, library_name, path, root_file_id,
                     position, position_event, paused, stop, stop_detail, writable, activity,
                     error, synced_at, mode, seq)
    SELECT id, uuid, account, library, root, library_name, path, root_file_id, position,
           position_event, paused, stop, stop_detail, writable, activity, error, synced_at,
           mode, seq
    FROM pair;
DROP TABLE pair;
ALTER TABLE pair_v8 RENAME TO pair;

-- One number for every change of every drive (macOS's anchors): one row.
CREATE TABLE drive_counter (
    id INTEGER PRIMARY KEY,
    seq INTEGER NOT NULL
);
INSERT INTO drive_counter (id, seq) SELECT 1, COALESCE(MAX(seq), 0) FROM pair;

-- Drives removed, with the number their removal took: the system is told their
-- folder is gone, from whatever anchor it holds.
CREATE TABLE drive_gone (
    id INTEGER PRIMARY KEY,
    uuid TEXT NOT NULL UNIQUE,
    seq INTEGER NOT NULL
);

CREATE INDEX entry_seq ON entry (seq, node) WHERE seq > 0;
CREATE INDEX entry_gone_seq ON entry_gone (seq, node) WHERE seq > 0;
"#,
    )?;
    Ok(())
}
