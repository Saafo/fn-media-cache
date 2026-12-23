//! Completed files are immutable. Only inspect profiles explicitly configured as
//! alternate addresses of this server. Never copy a session or playback state.
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    config::Config,
    engine::Engine,
    fntv::{self, FileVersion},
    library::{MediaItem, Session, valid_guid},
    protocol::Source,
    store::Store,
};

#[derive(Clone, Copy)]
pub enum Import<'a> {
    Automatic,
    Manual,
    Restore(&'a Session, &'a MediaItem),
}

pub struct Candidate {
    path: PathBuf,
    item: Option<String>,
    version: String,
    size: u64,
    media: String,
}

impl Candidate {
    pub fn load(config: &Config, root: &Path) -> Vec<Self> {
        let Some(paths) = fs::read(root.join("data-profiles.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<BTreeMap<String, PathBuf>>(&bytes).ok())
        else {
            return Vec::new();
        };
        let origins = config.download_origins();
        if paths.get(&origins[0]) != Some(&config.data_dir) {
            return Vec::new();
        }
        let mut files = Vec::new();
        for origin in &origins[1..] {
            if let Some(path) = paths.get(origin)
                && path != &config.data_dir
            {
                let cache_root = config
                    .cache_dir
                    .as_ref()
                    .map(|root| root.join(crate::config::server_cache_key(origin)));
                match Self::read(path, cache_root.as_deref(), origin) {
                    Ok(rows) => files.extend(rows),
                    Err(_) => crate::event!("alternate cache index unavailable"),
                }
            }
        }
        files
    }

    fn read(dir: &Path, cache_override: Option<&Path>, origin: &str) -> Result<Vec<Self>> {
        let db = Connection::open_with_flags(
            dir.join("state.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let upstream: String = db.query_row(
            "SELECT value FROM settings WHERE key='upstream'",
            [],
            |row| row.get(0),
        )?;
        ensure!(upstream == origin, "profile origin mismatch");
        let mut stmt = db.prepare("SELECT d.id,d.path,d.total,d.file_version,MIN(m.item_guid)
            FROM downloads d LEFT JOIN managed_media m ON m.download_id=d.id AND m.suppressed=0
            WHERE d.state='complete' AND d.downloaded=d.total AND d.total>0 AND d.file_version IS NOT NULL
            GROUP BY d.id")?;
        let mut files = Vec::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let target: String = row.get(1)?;
            let Some(media) = target
                .strip_prefix("/v/api/v1/media/range/")
                .filter(|s| valid_guid(s))
            else {
                continue;
            };
            if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let custom_path = cache_override.map(|root| root.join(format!("{id}.bin")));
            let path = custom_path
                .filter(|candidate| candidate.is_file())
                .unwrap_or_else(|| dir.join("cache").join(format!("{id}.bin")));
            let entry = Self {
                path,
                media: media.to_owned(),
                size: row.get(2)?,
                version: row.get(3)?,
                item: row.get(4)?,
            };
            if entry.available() {
                files.push(entry);
            }
        }
        Ok(files)
    }

    fn available(&self) -> bool {
        self.path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == self.size)
    }
}

impl Store {
    pub(crate) fn identical_file(db: &Connection, version: &FileVersion) -> Result<Option<String>> {
        Ok(db
            .query_row(
                "SELECT id FROM downloads WHERE state='complete' AND total=?1 AND downloaded=total
            AND file_version=?2 AND path=?3 ORDER BY account_key=?4 DESC LIMIT 1",
                params![
                    version.size,
                    version.fingerprint,
                    format!("/v/api/v1/media/range/{}", version.media_guid),
                    version.account_key
                ],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn shared_file(&self, version: &FileVersion) -> Result<Option<String>> {
        let db = self.db.lock().unwrap();
        if Self::is_retired(&db, version)? {
            return Ok(None);
        }
        Ok(Self::identical_file(&db, version)?.filter(|id| {
            self.file(id, false)
                .metadata()
                .is_ok_and(|m| m.len() == version.size)
        }))
    }

    fn link_verified(
        &self,
        source: &Source,
        version: &FileVersion,
        candidate: &Candidate,
        mode: Import<'_>,
    ) -> Result<Option<String>> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        if Self::is_retired(&tx, version)? {
            return Ok(None);
        }
        let session = crate::session_recovery::credential_key(source);
        let check = match mode {
            Import::Manual => None,
            Import::Automatic => candidate.item.as_deref(),
            Import::Restore(_, item) => Some(item.guid.as_str()),
        };
        if let Some(item) = check
            && crate::automation_store::is_suppressed(&tx, &session, item)?
        {
            return Ok(None);
        }
        if let Some(id) = Self::identical_file(&tx, version)? {
            return Ok(Some(id));
        }
        let key = source.cache_id();
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM downloads WHERE cache_key=?1)",
            [&key],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(None);
        }
        let id = Self::enqueue_download(&tx, source, Some(&version.account_key), false)?;
        tx.execute("UPDATE downloads SET state='complete',total=?2,downloaded=?2,file_version=?3 WHERE id=?1",
                   params![id,version.size,version.fingerprint])?;
        if let Import::Restore(session, item) = mode {
            Self::bind_catalog_file(&tx, &session.id, item, &version.media_guid, &id)?;
        } else {
            tx.execute(
                "INSERT INTO pending_native_retention(download_id,keep,suppressed) VALUES(?1,0,0)",
                [&id],
            )?;
        }
        let dest = self.file(&id, false);
        ensure!(candidate.available(), "shared file missing");
        fs::hard_link(&candidate.path, &dest)?;
        if let Err(err) = tx.commit() {
            let _ = fs::remove_file(dest);
            return Err(err.into());
        }
        crate::event!("download {} reused from alternate cache", &id[..12]);
        Ok(Some(id))
    }
}

impl Engine {
    pub async fn import_cached_file(
        &self,
        source: &Source,
        version: &FileVersion,
        allow_samples: bool,
        mode: Import<'_>,
    ) -> Result<Option<String>> {
        let mut files = self
            .shared_files
            .iter()
            .filter(|f| f.size == version.size && f.available());
        let exact = files
            .clone()
            .find(|f| f.version == version.fingerprint && f.media == version.media_guid);
        let candidate = if let Some(candidate) = exact {
            if self.authorize_native(source, version.size).await.is_none() {
                return Ok(None);
            }
            candidate
        } else {
            let Some(candidate) = files.next() else {
                return Ok(None);
            };
            if !allow_samples || candidate.media == version.media_guid || files.next().is_some() {
                return Ok(None);
            }
            let mut file = tokio::fs::File::open(&candidate.path).await?;
            if !self.samples_match(source, version.size, &mut file).await? {
                return Ok(None);
            }
            let after = fntv::file_version(&self.client, source).await?;
            if after.fingerprint != version.fingerprint || after.account_key != version.account_key
            {
                return Ok(None);
            }
            candidate
        };
        let policy = self.policy.read().unwrap();
        if policy.incognito
            || self.store.occupied_except("")?.saturating_add(version.size)
                > policy
                    .cache_limit_bytes
                    .unwrap_or(self.config.max_cache_bytes)
        {
            return Ok(None);
        }
        self.store.link_verified(source, version, candidate, mode)
    }

    async fn restore_item(&self, session: &Session, guid: &str) -> Result<()> {
        if self.store.suppressed(&session.id, guid)? {
            return Ok(());
        }
        let mut item = self.catalog_item(session, guid).await?;
        if item.guid != guid || !item.playable() {
            return Ok(());
        }
        let info = fntv::api(
            &self.client,
            &session.source,
            "/v/api/v1/play/info",
            Some(serde_json::json!({"item_guid":guid})),
        )
        .await?;
        let Some(media) = info["media_guid"].as_str().filter(|v| valid_guid(v)) else {
            return Ok(());
        };
        if info["guid"] != guid {
            return Ok(());
        }
        let source = Source {
            target: format!("/v/api/v1/media/range/{media}"),
            ..session.source.clone()
        };
        if self.store.get_for_source(&source)?.is_some() {
            return Ok(());
        }
        let version = fntv::file_version(&self.client, &source).await?;
        if Some(&version.account_key) != session.account_key.as_ref() {
            return Ok(());
        }
        if self.policy.read().unwrap().local_history {
            item.watched = None;
        }
        self.import_cached_file(&source, &version, true, Import::Restore(session, &item))
            .await?;
        Ok(())
    }

    pub async fn restore_profile(self: Arc<Self>, session: Session) {
        for candidate in &self.shared_files {
            let Some(guid) = candidate.item.as_deref().filter(|g| valid_guid(g)) else {
                continue;
            };
            if self.policy.read().unwrap().incognito {
                return;
            }
            tokio::select! {
                _=self.shutdown.cancelled()=>return,
                result=self.restore_item(&session,guid)=>{
                    if result.is_err(){crate::event!("alternate cache verification deferred");}
                }
            }
        }
    }
}
