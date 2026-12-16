use super::{Db, Result, SavedLibraryRoot};
use rusqlite::{Transaction, TransactionBehavior, params};

// This small registry lives only in the original database. Every selected
// root owns its own library_root, relative paths, thumbnail IDs and history.
impl Db {
    pub fn active_library(&self) -> Result<u32> {
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS libraries(
              slot INTEGER PRIMARY KEY, guid TEXT NOT NULL COLLATE NOCASE,
              serial INTEGER NOT NULL, root TEXT NOT NULL,
              active INTEGER NOT NULL DEFAULT 0, UNIQUE(guid,serial,root))",
            params![],
        )?;
        Ok(self.conn.query_row(
            "SELECT coalesce(max(slot),0) FROM libraries WHERE active=1",
            params![],
            |row| row.get(0),
        )?)
    }

    pub fn library_slot(&self, root: &SavedLibraryRoot) -> Result<u32> {
        self.active_library()?;
        if self.library_root()?.is_none_or(|r| {
            r.volume_guid.eq_ignore_ascii_case(&root.volume_guid)
                && r.volume_serial == root.volume_serial
                && r.relative_root == root.relative_root
        }) {
            return Ok(0);
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO libraries(guid,serial,root) VALUES(?1,?2,?3)",
            params![root.volume_guid, root.volume_serial, root.relative_root],
        )?;
        Ok(self.conn.query_row(
            "SELECT slot FROM libraries WHERE guid=?1 AND serial=?2 AND root=?3",
            params![root.volume_guid, root.volume_serial, root.relative_root],
            |r| r.get(0),
        )?)
    }

    pub fn activate_library(&self, slot: u32) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute("UPDATE libraries SET active=0 WHERE active=1", params![])?;
        if slot != 0
            && tx.execute("UPDATE libraries SET active=1 WHERE slot=?1", params![slot])? != 1
        {
            return Err(super::DbError::Invalid("Unknown library"));
        }
        tx.commit()?;
        Ok(())
    }
}
