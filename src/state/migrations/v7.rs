//! Version 7, sync progress (theca/computer#5), from 1.6.x's version 6: what a
//! pair's running round has left to transfer, written by the engine for
//! `theca status`, which can't ask it. A new table, so nothing is rebuilt: the
//! text is the fresh schema's, to the letter.

use rusqlite::Transaction;

use crate::state::Result;

pub fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        r#"
CREATE TABLE progress (
    pair INTEGER PRIMARY KEY REFERENCES pair ON DELETE CASCADE,
    files INTEGER NOT NULL,
    bytes INTEGER NOT NULL,
    files_done INTEGER NOT NULL,
    bytes_done INTEGER NOT NULL,
    started_at INTEGER NOT NULL
);
"#,
    )?;
    Ok(())
}
