//! A .part file normally contains a contiguous prefix. Once a player seeks, only
//! the recorded ranges are readable. Its physical length can include holes.
use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use crate::store::Store;

impl Store {
    pub fn tracks_ranges(&self, id: &str) -> Result<bool> {
        Ok(self.db.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM playback_ranges WHERE download_id=?1 AND start=0)",
            [id],
            |row| row.get(0),
        )?)
    }

    // Publish the marker before the first positional write. A crash can leave
    // unrecorded bytes on disk, but readers and resumed downloads ignore them.
    pub fn track_ranges(&self, id: &str, prefix: u64, total: u64, version: &str) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO playback_ranges VALUES (?1,0,0)",
            [id],
        )?;
        tx.execute(
            "UPDATE downloads SET downloaded=?2,total=?3,file_version=?4 WHERE id=?1",
            params![id, prefix, total, version],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn forget_ranges(&self, id: &str) -> Result<()> {
        self.db
            .lock()
            .unwrap()
            .execute("DELETE FROM playback_ranges WHERE download_id=?1", [id])?;
        Ok(())
    }

    pub fn next_saved_range(&self, id: &str, offset: u64) -> Result<Option<(u64, u64)>> {
        Ok(self.db.lock().unwrap().query_row(
            "SELECT start,end FROM playback_ranges WHERE download_id=?1 AND end>?2 ORDER BY start LIMIT 1",
            params![id,offset], |r| Ok((r.get(0)?,r.get(1)?)),
        ).optional()?)
    }

    // Call under the file's writer lock after the positional write succeeds.
    // Coalesce touching intervals. downloads.downloaded remains the contiguous prefix.
    pub fn record_range(&self, id: &str, start: u64, end: u64) -> Result<(u64, u64)> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let prefix: u64 =
            tx.query_row("SELECT downloaded FROM downloads WHERE id=?1", [id], |r| {
                r.get(0)
            })?;
        if end <= prefix {
            return Ok((prefix, 0));
        }
        let start = start.max(prefix);
        let (first, last, covered): (Option<u64>, Option<u64>, u64) = tx.query_row(
            "SELECT MIN(start),MAX(end),COALESCE(SUM(MAX(0,MIN(end,?3)-MAX(start,?2))),0)
             FROM playback_ranges WHERE download_id=?1 AND start>0 AND start<=?3 AND end>=?2",
            params![id, start, end],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let left = start.min(first.unwrap_or(start));
        let right = end.max(last.unwrap_or(end));
        tx.execute("DELETE FROM playback_ranges WHERE download_id=?1 AND start>0 AND start<=?3 AND end>=?2",
            params![id,start,end])?;
        let prefix = if left <= prefix {
            tx.execute(
                "UPDATE downloads SET downloaded=?2 WHERE id=?1",
                params![id, right],
            )?;
            right
        } else {
            tx.execute(
                "INSERT INTO playback_ranges VALUES (?1,?2,?3)",
                params![id, left, right],
            )?;
            prefix
        };
        tx.commit()?;
        Ok((prefix, end - start - covered))
    }

    pub fn detached_bytes(&self, id: &str) -> Result<u64> {
        Ok(self.db.lock().unwrap().query_row(
            "SELECT COALESCE(SUM(end-start),0) FROM playback_ranges WHERE download_id=?1",
            [id],
            |r| r.get(0),
        )?)
    }
}
