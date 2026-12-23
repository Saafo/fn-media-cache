//! Reuse a complete native file after FN assigns its contents a new media GUID.
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::{
    engine::Engine,
    fntv::{self, FileVersion},
    library::MediaItem,
    protocol::{Source, hex},
    store::Store,
};

impl Store {
    pub fn has_complete_native_files(&self) -> Result<bool> {
        Ok(self.db.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM downloads WHERE state='complete'
             AND file_version IS NOT NULL AND account_key IS NOT NULL)",
            [],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn native_match(
        db: &Connection,
        version: &FileVersion,
    ) -> Result<Option<(String, String, bool)>> {
        Ok(db.query_row(
            "SELECT d.id, m.cached_version, m.matched FROM native_file_matches m JOIN downloads d ON d.id=m.download_id
             WHERE m.account_key=?1 AND m.media_guid=?2 AND m.file_version=?3
             AND d.account_key=m.account_key AND d.file_version=m.cached_version
             AND d.state='complete' AND d.total=?4 AND d.downloaded=d.total",
            params![version.account_key, version.media_guid, version.fingerprint, version.size],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?)
    }

    pub(crate) fn is_retired(db: &Connection, version: &FileVersion) -> Result<bool> {
        Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM retired_native_media WHERE account_key=?1 AND media_hash=?2)",
            params![version.account_key, hex(&Sha256::digest(version.media_guid.as_bytes()))], |row|row.get(0))?)
    }

    fn unique_candidate(
        db: &Connection,
        version: &FileVersion,
    ) -> Result<Option<(String, String)>> {
        Ok(db
            .query_row(
                "SELECT MIN(id), MIN(file_version) FROM downloads
             WHERE account_key=?1 AND state='complete' AND total=?2 AND downloaded=total
             AND file_version IS NOT NULL HAVING COUNT(*)=1",
                params![version.account_key, version.size],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }
}

impl Engine {
    pub async fn match_native_file(
        &self,
        source: &Source,
        version: &FileVersion,
        allow_samples: bool,
        mode: crate::shared_cache::Import<'_>,
    ) -> Result<Option<String>> {
        if let Some(id) = self.store.shared_file(version)? {
            if self.authorize_native(source, version.size).await.is_some() {
                return Ok(Some(id));
            }
            return Ok(None);
        }
        if let Some(id) = self
            .match_reindexed_file(source, version, allow_samples)
            .await?
        {
            return Ok(Some(id));
        }
        Ok(self
            .import_cached_file(source, version, allow_samples, mode)
            .await
            .unwrap_or_default())
    }

    async fn match_reindexed_file(
        &self,
        source: &Source,
        version: &FileVersion,
        allow_samples: bool,
    ) -> Result<Option<String>> {
        let (candidate, previously_matched) = {
            let db = self.store.db.lock().unwrap();
            if Store::is_retired(&db, version)? {
                return Ok(None);
            }
            match Store::native_match(&db, version)? {
                Some((id, cached_version, true)) => (Some((id, cached_version)), true),
                Some((_, _, false)) => return Ok(None),
                None if allow_samples => (Store::unique_candidate(&db, version)?, false),
                None => return Ok(None),
            }
        };
        let Some((id, cached_version)) = candidate else {
            return Ok(None);
        };
        let gate = self.transfers.file_gate(&id);
        let reader = gate.clone().read_owned().await;
        if let Some(existing) = self.store.get_for_source(source)? {
            return Ok((existing.state == "complete"
                && existing.file_version.as_deref() == Some(&version.fingerprint))
            .then_some(existing.id));
        }
        let Ok(mut file) = tokio::fs::File::open(self.store.file(&id, false)).await else {
            return Ok(None);
        };
        if file
            .metadata()
            .await
            .ok()
            .is_none_or(|m| m.len() != version.size)
        {
            return Ok(None);
        }
        let matched = if previously_matched {
            // An earlier release saved this comparison. Verify current byte access before promoting it.
            if self.authorize_native(source, version.size).await.is_none() {
                return Ok(None);
            }
            true
        } else {
            let Ok(matched) = self.samples_match(source, version.size, &mut file).await else {
                return Ok(None);
            };
            matched
        };
        let Ok(after) = fntv::file_version(&self.client, source).await else {
            return Ok(None);
        };
        if after.fingerprint != version.fingerprint || after.account_key != version.account_key {
            return Ok(None);
        }
        drop(reader);
        // Only a match needs to drain old readers and exclude concurrent sample creation.
        let _writer = if matched {
            Some(gate.write_owned().await)
        } else {
            None
        };
        if let Some(existing) = self.store.get_for_source(source)? {
            return Ok((existing.state == "complete"
                && existing.file_version.as_deref() == Some(&version.fingerprint))
            .then_some(existing.id));
        }
        let mut db = self.store.db.lock().unwrap();
        let tx = db.transaction()?;
        let unchanged = if previously_matched {
            Store::native_match(&tx, version)?.is_some_and(|(stored, fp, matched)| {
                matched && stored == id && fp == cached_version
            })
        } else {
            Store::unique_candidate(&tx, version)?
                .is_some_and(|(stored, fp)| stored == id && fp == cached_version)
        };
        if !unchanged || Store::is_retired(&tx, version)? {
            return Ok(None);
        }
        if !matched {
            tx.execute(
                "INSERT OR REPLACE INTO native_file_matches(account_key,media_guid,file_version,download_id,cached_version,matched)
                 VALUES (?1,?2,?3,?4,?5,0)",
                params![version.account_key,version.media_guid,version.fingerprint,id,cached_version],
            )?;
            tx.commit()?;
            return Ok(None);
        }
        let changed = self.store.rebind_native_file(&tx, &id, source, version)?;
        tx.commit()?;
        Ok(changed.then_some(id))
    }

    pub(crate) async fn samples_match(
        &self,
        source: &Source,
        size: u64,
        file: &mut tokio::fs::File,
    ) -> Result<bool> {
        let length = size.min(64 * 1024);
        let last = size - length;
        let mut local = vec![0; length as usize];
        let mut previous = None;
        for start in [0, last / 2, last] {
            if previous == Some(start) {
                continue;
            }
            previous = Some(start);
            file.seek(std::io::SeekFrom::Start(start)).await?;
            file.read_exact(&mut local).await?;
            let remote = self
                .probe_range(source, start, start + length - 1, Some(size))
                .await?;
            if local != remote.bytes {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Store {
    fn rebind_native_file(
        &self,
        tx: &Transaction<'_>,
        id: &str,
        source: &Source,
        version: &FileVersion,
    ) -> Result<bool> {
        let (old_key, old_path): (String, String) = tx.query_row(
            "SELECT cache_key,path FROM downloads WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let key = source.cache_id();
        let changed = tx.execute(
            "UPDATE downloads SET path=?2,source=?3,cache_key=?4,file_version=?5,etag=NULL,last_modified=NULL
             WHERE id=?1 AND NOT EXISTS(SELECT 1 FROM downloads WHERE cache_key=?4 AND id!=?1)",
            params![id,source.display_path(),serde_json::to_string(source)?,key,version.fingerprint],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        if old_path != source.display_path() {
            // Remember only hashes, without a download reference. Even if FN refreshes
            // the old metadata, a late request must not move the file back to its retired GUID.
            let old_guid = old_path
                .strip_prefix("/v/api/v1/media/range/")
                .ok_or_else(|| anyhow::anyhow!("invalid native download path"))?;
            let mut old_guids = tx.prepare("SELECT media_guid FROM native_file_matches WHERE download_id=?1 AND matched=1 AND media_guid!=?2")?;
            let aliases =
                old_guids.query_map(params![id, version.media_guid], |r| r.get::<_, String>(0))?;
            for guid in std::iter::once(Ok(old_guid.to_owned())).chain(aliases) {
                tx.execute("INSERT OR IGNORE INTO retired_native_media(account_key,media_hash) VALUES (?1,?2)",
                    params![version.account_key,hex(&Sha256::digest(guid?.as_bytes()))])?;
            }
            // Keep user retention choices even when a bare range request supplies no catalog item.
            tx.execute("INSERT OR REPLACE INTO pending_native_retention(download_id,keep,manual_completed,completed_at,suppressed)
                SELECT download_id,MAX(keep),CASE WHEN MIN(manual_completed)=0 THEN 0
                    WHEN COUNT(completed_at)=COUNT(*) THEN MAX(manual_completed) END,
                CASE WHEN COUNT(completed_at)=COUNT(*) THEN MAX(completed_at) END, MIN(suppressed)
                FROM managed_media WHERE download_id=?1 AND media_guid!=?2 GROUP BY download_id",
                params![id,version.media_guid])?;
            tx.execute(
                "DELETE FROM managed_media WHERE download_id=?1 AND media_guid!=?2",
                params![id, version.media_guid],
            )?;
            Self::restore_native_retention(tx, id)?;
        }
        tx.execute("DELETE FROM native_file_matches WHERE download_id=?1", [id])?;
        // The full file covers every old sample. Remove these derived files before committing
        // so an interrupted migration can retry without leaving untracked segments on disk.
        for segment in Self::segments_for(tx, &old_key)? {
            ensure!(
                [&segment.id, &segment.checksum]
                    .iter()
                    .all(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())),
                "invalid local segment identity"
            );
            if let Err(e) = std::fs::remove_file(self.segment_file(&segment))
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
        }
        tx.execute("DELETE FROM segments WHERE id=?1 OR id IN (SELECT old_key FROM cache_aliases WHERE current_key=?1)", [&old_key])?;
        tx.execute(
            "DELETE FROM cache_aliases WHERE current_key=?1 OR old_key=?1",
            [&old_key],
        )?;
        Ok(true)
    }

    pub(crate) fn attach_pending_retention(
        &self,
        session: &str,
        item: &MediaItem,
        media: &str,
        id: &str,
    ) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_native_retention WHERE download_id=?1)",
            [id],
            |row| row.get(0),
        )?;
        if pending {
            Self::bind_catalog_file(&tx, session, item, media, id)?;
        }
        tx.commit()?;
        Ok(())
    }
}
