use std::{
    collections::{HashMap, VecDeque},
    fs,
    net::IpAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use axum::http::{HeaderMap, header};
use futures_util::StreamExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, sync::Notify};
use tokio_util::sync::CancellationToken;

use crate::{
    config::Config,
    fntv,
    protocol::{Source, media_candidate, parse_content_range, strong_etag, text_header},
    routes::{RouteFailure, Routes, transfer_error},
    scheduler::{PlaybackActivity, Policy},
    store::{Download, Store},
    transfers::DownloadSource,
};

#[derive(Clone, Serialize)]
pub struct Observation {
    pub id: String,
    pub path: String,
    pub status: u16,
    pub content_type: Option<String>,
    pub total: Option<u64>,
    pub cacheable: bool,
    #[serde(skip)]
    pub source: Source,
}

#[derive(Default)]
pub struct Counters {
    pub requests: AtomicU64,
    pub cache_hits: AtomicU64,
    pub origin_bytes: AtomicU64,
    pub cache_bytes: AtomicU64,
    pub external_redirects: AtomicU64,
}

#[derive(Clone, Serialize)]
pub struct ProgressEvent {
    pub timestamp_ms: u64,
    pub origin: &'static str,
    pub http_status: u16,
    pub json_parsed: bool,
    pub position: Option<f64>,
    pub duration: Option<f64>,
    pub media_hash: Option<String>,
}

#[derive(Default)]
pub struct LoginLimiter {
    failures: VecDeque<Instant>,
    locked_until: Option<Instant>,
}

impl LoginLimiter {
    pub fn check_locked(&mut self, now: Instant) -> bool {
        if let Some(until) = self.locked_until {
            if now < until {
                return true;
            }
            self.locked_until = None;
            self.failures.clear();
        }
        false
    }

    pub fn record_failure(&mut self, now: Instant) {
        let cutoff = now.checked_sub(Duration::from_secs(60)).unwrap_or(now);
        while self.failures.front().is_some_and(|time| *time < cutoff) {
            self.failures.pop_front();
        }
        self.failures.push_back(now);
        if self.failures.len() >= 5 {
            self.locked_until = Some(now + Duration::from_secs(30));
        }
    }

    pub fn clear(&mut self) {
        self.failures.clear();
        self.locked_until = None;
    }
}

#[derive(Clone)]
pub struct LiveAuth {
    pub passcode: Option<String>,
    pub web_token: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct ConnectionInfo {
    pub upstream: String,
    pub upstream_alternates: Vec<String>,
    pub proxy_port: u16,
    pub admin_port: u16,
    pub lan_access: bool,
    pub admin_passcode: String,
    pub cache_dir: String,
    pub custom_cache_dir: bool,
}

pub enum ConnectionError {
    Invalid(&'static str),
    Storage,
}

pub fn derive_web_token(token: &str, passcode: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"fn-media-cache-web-session:");
    hasher.update(token.as_bytes());
    hasher.update(b":");
    hasher.update(passcode.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Default)]
pub struct QrTickets {
    entries: VecDeque<QrTicketEntry>,
}

struct QrTicketEntry {
    digest: [u8; 32],
    web_token: String,
    expires_at: Instant,
}

const QR_TICKET_TTL: Duration = Duration::from_secs(120);
const QR_TICKET_MAX_ACTIVE: usize = 8;

impl QrTickets {
    fn digest(ticket: &str) -> [u8; 32] {
        Sha256::digest(ticket.as_bytes()).into()
    }

    pub fn issue(&mut self, web_token: String, now: Instant) -> (String, u64) {
        self.entries.retain(|entry| entry.expires_at > now);
        while self.entries.len() >= QR_TICKET_MAX_ACTIVE {
            self.entries.pop_front();
        }
        let raw = uuid::Uuid::new_v4().simple().to_string();
        let ticket = raw[..24].to_owned();
        self.entries.push_back(QrTicketEntry {
            digest: Self::digest(&ticket),
            web_token,
            expires_at: now + QR_TICKET_TTL,
        });
        (ticket, QR_TICKET_TTL.as_secs())
    }

    pub fn redeem(&mut self, ticket: &str, expected_web_token: &str, now: Instant) -> bool {
        self.entries.retain(|entry| entry.expires_at > now);
        if ticket.len() != 24 || !ticket.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return false;
        }
        let candidate = Self::digest(ticket);
        let found = self.entries.iter().position(|entry| {
            entry
                .digest
                .iter()
                .zip(candidate.iter())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
        });
        let Some(index) = found else {
            return false;
        };
        let entry = self.entries.remove(index).unwrap();
        entry.web_token == expected_web_token
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

pub struct Engine {
    pub config_path: PathBuf,
    pub config: Config,
    pub live_alternates: RwLock<Vec<String>>,
    pub live_auth: RwLock<LiveAuth>,
    config_lock: Mutex<()>,
    pub shared_files: Vec<crate::shared_cache::Candidate>,
    pub store: Store,
    pub client: crate::upstream::Upstream,
    pub token: String,
    pub login_limiter: Mutex<LoginLimiter>,
    pub qr_tickets: Mutex<QrTickets>,
    pub observations: Mutex<VecDeque<Observation>>,
    pub proxy_requests: Mutex<crate::proxy_requests::History>,
    pub history_metadata: crate::local_history::Metadata,
    pub progress_events: Mutex<VecDeque<ProgressEvent>>,
    pub counters: Counters,
    pub transfers: Arc<crate::transfers::Transfers>,
    pub power: crate::power::Activity,
    pub watch_time: Mutex<crate::prefetch::WatchTime>,
    pub wake: Notify,
    pub shutdown: CancellationToken,
    pub probe_lock: tokio::sync::Mutex<()>,
    pub routes: Routes,
    pub policy: RwLock<Policy>,
    pub scheduler_wake: Arc<Notify>,
    pub cache_uses: Arc<Mutex<HashMap<String, usize>>>,
    pub playback_priority: Mutex<Option<String>>,
    pub playback_activity: Arc<Mutex<PlaybackActivity>>,
    pub origin_playback_activity: Arc<Mutex<PlaybackActivity>>,
}

#[derive(Debug)]
struct CapacityError;
impl std::fmt::Display for CapacityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("waiting for cache quota or free disk space")
    }
}
impl std::error::Error for CapacityError {}

enum DownloadAttempt {
    Done,
    Reopen,
}

impl Engine {
    pub fn new(
        config_path: PathBuf,
        config: Config,
        store: Store,
        token: String,
        shared_files: Vec<crate::shared_cache::Candidate>,
    ) -> Result<Arc<Self>> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(30))
            .tcp_keepalive(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(config.read_timeout_seconds))
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .build()?;
        let client = crate::upstream::Upstream::new(client, config.download_origins());
        let policy = store.policy()?;
        policy.validate()?;
        let live_alternates = config.upstream_alternates.clone();
        let web_token = config
            .admin_passcode
            .as_deref()
            .map(|passcode| derive_web_token(&token, passcode));
        let live_auth = LiveAuth {
            passcode: config.admin_passcode.clone(),
            web_token,
        };
        Ok(Arc::new(Self {
            config_path,
            routes: Routes::new(&config),
            shared_files,
            config,
            live_alternates: RwLock::new(live_alternates),
            live_auth: RwLock::new(live_auth),
            config_lock: Mutex::new(()),
            store,
            client,
            token,
            login_limiter: Mutex::new(LoginLimiter::default()),
            qr_tickets: Mutex::new(QrTickets::default()),
            observations: Mutex::new(VecDeque::new()),
            proxy_requests: Mutex::new(crate::proxy_requests::History::default()),
            history_metadata: Default::default(),
            progress_events: Mutex::new(VecDeque::new()),
            counters: Counters::default(),
            transfers: Arc::new(crate::transfers::Transfers::default()),
            power: Default::default(),
            watch_time: Mutex::new(Default::default()),
            wake: Notify::new(),
            shutdown: CancellationToken::new(),
            probe_lock: tokio::sync::Mutex::new(()),
            policy: RwLock::new(policy),
            scheduler_wake: Arc::new(Notify::new()),
            cache_uses: Arc::new(Mutex::new(HashMap::new())),
            playback_priority: Default::default(),
            playback_activity: Arc::new(Mutex::new(PlaybackActivity::default())),
            origin_playback_activity: Arc::new(Mutex::new(PlaybackActivity::default())),
        }))
    }

    pub fn observe(
        self: &Arc<Self>,
        source: Source,
        status: u16,
        headers: &HeaderMap,
    ) -> Option<String> {
        if self.policy.read().unwrap().incognito {
            return None;
        }
        if status == 206 {
            self.warm_routes(&source);
        }
        let id = source.id();
        let total = text_header(headers, "content-range")
            .and_then(|v| parse_content_range(&v).map(|r| r.2))
            .or_else(|| text_header(headers, "content-length").and_then(|v| v.parse().ok()));
        let cacheable = matches!(status, 200 | 206) && media_candidate(headers, &source.target);
        let observation = Observation {
            id: id.clone(),
            path: source.display_path(),
            status,
            content_type: text_header(headers, "content-type"),
            total,
            cacheable,
            source,
        };
        let mut observations = self.observations.lock().unwrap();
        observations.retain(|old| old.id != id);
        observations.push_front(observation);
        observations.truncate(100);
        cacheable.then_some(id)
    }

    pub fn record_progress(
        &self,
        source: &Source,
        body: Option<Vec<u8>>,
        status: u16,
        peer: IpAddr,
        received_at: Instant,
    ) {
        let policy = self.policy.read().unwrap();
        if !policy.syncs_history() {
            return;
        }
        use sha2::{Digest, Sha256};
        let parsed =
            body.and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        let event = ProgressEvent {
            timestamp_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            origin: "client",
            http_status: status,
            json_parsed: parsed.is_some(),
            position: parsed
                .as_ref()
                .and_then(|v| v.get("ts"))
                .and_then(serde_json::Value::as_f64),
            duration: parsed
                .as_ref()
                .and_then(|v| v.get("duration"))
                .and_then(serde_json::Value::as_f64),
            media_hash: parsed
                .as_ref()
                .and_then(|v| v.get("media_guid"))
                .and_then(serde_json::Value::as_str)
                .map(|value| crate::protocol::hex(&Sha256::digest(value.as_bytes()))),
        };
        if status == 200
            && let Some(item) = parsed
                .as_ref()
                .and_then(|v| v.get("item_guid"))
                .and_then(serde_json::Value::as_str)
            && crate::library::valid_guid(item)
            && let Ok(Some(session)) = self.store.save_session(source)
        {
            if let Some(position) = event.position {
                self.report_playback(&session.id, item, position, peer, received_at, &policy);
            }
            let _ = self.store.note_playback(&session.id, item);
            self.scheduler_wake.notify_one();
        }
        crate::event!(
            "client progress POST http_status={} position={:?} duration={:?}",
            status,
            event.position,
            event.duration
        );
        let mut events = self.progress_events.lock().unwrap();
        events.push_front(event);
        events.truncate(100);
    }

    pub fn report_playback(
        &self,
        session: &str,
        item: &str,
        position: f64,
        peer: IpAddr,
        received_at: Instant,
        policy: &Policy,
    ) {
        if policy.tracks_watch_time() {
            self.watch_time
                .lock()
                .unwrap()
                .report(session, peer, item, position, received_at);
        }
        if policy.prevent_idle_sleep {
            self.power.report(session, item, position);
        }
    }

    pub async fn revalidate(&self, source: &Source, item: &Download) -> Option<HeaderMap> {
        if let Some(expected) = item.file_version.as_deref() {
            return self.revalidate_native(source, expected, item.total?).await;
        }
        let response = self
            .client
            .http
            .head(source.url().ok()?)
            .headers(source.request_headers().ok()?)
            .send()
            .await
            .ok()?;
        let headers = response.headers();
        if response.status() != reqwest::StatusCode::OK
            || text_header(headers, "content-length").and_then(|s| s.parse::<u64>().ok())
                != item.total
            || text_header(headers, "content-encoding").is_some_and(|v| v != "identity")
        {
            return None;
        }
        let unchanged = if let Some(etag) = strong_etag(&item.etag) {
            text_header(headers, "etag").as_deref() == Some(etag)
        } else {
            item.last_modified.is_some()
                && text_header(headers, "last-modified") == item.last_modified
        };
        unchanged.then(|| headers.clone())
    }

    pub(crate) async fn revalidate_native(
        &self,
        source: &Source,
        expected: &str,
        size: u64,
    ) -> Option<HeaderMap> {
        let version = fntv::file_version(&self.client, source).await.ok()?;
        if version.fingerprint != expected || version.size != size {
            return None;
        }
        self.authorize_native(source, size).await
    }

    pub(crate) async fn authorize_native(&self, source: &Source, size: u64) -> Option<HeaderMap> {
        let headers = fntv::authorize_range(&self.client, source, size)
            .await
            .ok()?;
        self.counters.origin_bytes.fetch_add(1, Ordering::Relaxed);
        Some(headers)
    }

    pub async fn worker(self: Arc<Self>) {
        loop {
            if self.shutdown.is_cancelled() {
                return;
            }
            let preferred = self.preferred_download();
            match self.store.next(preferred.as_deref()) {
                Ok(Some(mut item)) => {
                    if let Err(error) = self.download(&mut item).await {
                        // All messages in this path are sanitized; never log a request URL/header.
                        let message = error.to_string();
                        let _ = self.store.checkpoint(&item.id, item.downloaded);
                        if self
                            .store
                            .get(&item.id)
                            .ok()
                            .flatten()
                            .is_some_and(|current| current.state == "downloading")
                        {
                            let policy = self.policy.read().unwrap().clone();
                            let state = if error.is::<CapacityError>() {
                                "waiting_space"
                            } else if error.is::<crate::recovery::AuthRequired>() {
                                "waiting_login"
                            } else if error.is::<crate::recovery::Retryable>()
                                && item.attempts < policy.retry_max_attempts
                            {
                                "retry_wait"
                            } else {
                                "failed"
                            };
                            let retry_at = (state == "retry_wait").then(|| {
                                crate::scheduler::now()
                                    + crate::recovery::delay(
                                        item.attempts + 1,
                                        policy.retry_base_seconds,
                                        policy.retry_max_seconds,
                                    ) as i64
                            });
                            let _ = self
                                .store
                                .record_failure(&item.id, state, &message, retry_at);
                            crate::event!(
                                "download {} state={} attempts={} retry_at={:?} reason={}",
                                &item.id[..12],
                                state,
                                item.attempts + 1,
                                retry_at,
                                message
                            );
                        }
                    }
                    self.scheduler_wake.notify_one();
                }
                Ok(None) => tokio::select! {
                    _ = self.shutdown.cancelled() => return,
                    _ = self.wake.notified() => {},
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                },
                Err(_) => {
                    crate::event!("download queue unavailable");
                    return;
                }
            }
        }
    }

    async fn download(&self, item: &mut Download) -> Result<()> {
        let _lease = self.cache_lease(item.source.cache_id(), false);
        let routes = loop {
            if !self.wait_background(Some(&item.id)).await? {
                return self.interrupt(item);
            }
            if let Some(routes) = self
                .background_request(&item.id, self.download_routes(&item.source))
                .await?
            {
                break routes;
            }
        };
        let mut failure = anyhow::anyhow!("no download route available");
        for (index, route) in routes.into_iter().enumerate() {
            crate::event!("download {} route_attempt={}", &item.id[..12], index + 1);
            let source = route.source(&item.source);
            let result = loop {
                match self
                    .download_from(item, &source, route.expected_version.as_deref())
                    .await
                {
                    Ok(DownloadAttempt::Reopen) => {
                        if !self.wait_background(Some(&item.id)).await? {
                            return self.interrupt(item);
                        }
                    }
                    result => break result,
                }
            };
            match result {
                Ok(_) => return Ok(()),
                Err(error) => {
                    let retry_route = error.is::<RouteFailure>()
                        || error.is::<crate::recovery::Retryable>()
                        || error.is::<crate::recovery::AuthRequired>();
                    failure = error;
                    if !retry_route
                        || self.shutdown.is_cancelled()
                        || self
                            .store
                            .get(&item.id)?
                            .is_none_or(|current| current.state != "downloading")
                    {
                        return Err(failure);
                    }
                    self.routes.failed(&route.origin);
                }
            }
        }
        Err(failure)
    }

    async fn download_from(
        &self,
        item: &mut Download,
        source: &Source,
        expected_version: Option<&str>,
    ) -> Result<DownloadAttempt> {
        let gate = self.transfers.file_gate(&item.id);
        let exclusive = gate.clone().write_owned().await;
        if self
            .store
            .get(&item.id)?
            .is_none_or(|row| row.state != "downloading")
        {
            return self.interrupt(item).map(|()| DownloadAttempt::Done);
        }
        let partial = self.store.file(&item.id, true);
        let complete = self.store.file(&item.id, false);
        // A crash after rename but before the database commit is recoverable.
        if complete.exists()
            && item
                .total
                .is_some_and(|n| std::fs::metadata(&complete).is_ok_and(|m| m.len() == n))
        {
            item.downloaded = item.total.unwrap();
            self.store.progress(item)?;
            self.store.transition(&item.id, "downloading", "complete")?;
            return Ok(DownloadAttempt::Done);
        }
        *item = self.store.get(&item.id)?.context("download disappeared")?;
        let length = std::fs::metadata(&partial).map(|m| m.len()).unwrap_or(0);
        let mut sparse = self.store.tracks_ranges(&item.id)?;
        if !sparse {
            item.downloaded = length;
        }
        let native = if fntv::media_guid(source).is_some() {
            let Some(version) = self
                .background_request(&item.id, fntv::file_version(&self.client, source))
                .await?
            else {
                return Ok(DownloadAttempt::Reopen);
            };
            let version =
                version.context(RouteFailure("FN route metadata request failed".into()))?;
            if expected_version.is_some_and(|expected| expected != version.fingerprint) {
                return Err(transfer_error(
                    "alternate route file version changed; use primary or retest routes",
                ));
            }
            Some(version)
        } else {
            None
        };
        let native_resume = native.as_ref().is_some_and(|version| {
            item.file_version.as_deref() == Some(version.fingerprint.as_str())
                && item.total == Some(version.size)
        });
        if sparse
            && (!native_resume
                || length < item.downloaded
                || self.store.next_saved_range(&item.id, length)?.is_some())
        {
            // Truncate before removing the marker so restart never mistakes holes for bytes.
            if partial.exists() {
                tokio::fs::OpenOptions::new()
                    .write(true)
                    .open(&partial)
                    .await?
                    .set_len(0)
                    .await?;
            }
            item.downloaded = 0;
            self.store.progress(item)?;
            self.store.forget_ranges(&item.id)?;
            sparse = false;
        }
        let validator = strong_etag(&item.etag)
            .map(str::to_owned)
            .or_else(|| item.last_modified.clone());
        let mut resume_at = if native_resume || (native.is_none() && validator.is_some()) {
            item.downloaded
        } else {
            0
        };
        // The final bytes may have landed before a crash, without the rename/DB commit.
        if resume_at > 0
            && item.total == Some(resume_at)
            && self.revalidate(source, item).await.is_some()
        {
            let file = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&partial)
                .await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&partial, &complete).await?;
            self.store.progress(item)?;
            self.store.transition(&item.id, "downloading", "complete")?;
            return Ok(DownloadAttempt::Done);
        }
        if item.total.is_some_and(|size| resume_at >= size) {
            resume_at = 0;
        }
        let gap_end = if sparse {
            self.store
                .next_saved_range(&item.id, resume_at)?
                .map(|(start, _)| start)
        } else {
            None
        };
        let mut request = self
            .client
            .http
            .get(source.url().context("invalid saved source")?)
            .headers(source.request_headers().context("invalid saved headers")?);
        if resume_at > 0 || native.is_some() {
            let end = gap_end.map(|end| (end - 1).to_string()).unwrap_or_default();
            request = request.header(header::RANGE, format!("bytes={resume_at}-{end}"));
            if native.is_none() {
                request = request.header(header::IF_RANGE, validator.as_ref().unwrap());
            }
        }
        let Some(response) = self
            .background_request(&item.id, self.client.send(request))
            .await?
        else {
            return Ok(DownloadAttempt::Reopen);
        };
        let response =
            response.map_err(|_| crate::recovery::Retryable("upstream request failed"))?;
        if response.status().is_redirection() {
            return Err(transfer_error(
                "download redirected; only directly served files are supported in this prototype",
            ));
        }
        if !response.status().is_success() {
            return Err(crate::recovery::http_error(response.status().as_u16()));
        }
        if text_header(response.headers(), "content-encoding").is_some_and(|v| v != "identity") {
            return Err(transfer_error("encoded media cannot be cached"));
        }
        if !media_candidate(response.headers(), &item.source.target) {
            return Err(transfer_error(
                "response is not a supported single media file",
            ));
        }
        let new_etag = text_header(response.headers(), "etag");
        let new_modified = text_header(response.headers(), "last-modified");
        let ranged = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let append = ranged && resume_at > 0;
        let total = if ranged {
            let (start, end, total) = text_header(response.headers(), "content-range")
                .and_then(|v| parse_content_range(&v))
                .ok_or_else(|| transfer_error("invalid upstream Content-Range"))?;
            if (resume_at == 0 && native.is_none())
                || start != resume_at
                || end != gap_end.unwrap_or(total) - 1
            {
                return Err(transfer_error("upstream resumed the wrong byte range"));
            }
            let unchanged = if let Some(version) = &native {
                version.size == total && (resume_at == 0 || native_resume)
            } else if let Some(etag) = strong_etag(&item.etag) {
                new_etag.as_deref() == Some(etag)
            } else {
                item.last_modified.is_some() && item.last_modified == new_modified
            };
            if !unchanged || (resume_at > 0 && item.total.is_some_and(|old| old != total)) {
                return Err(transfer_error("upstream file changed during resume"));
            }
            total
        } else {
            if response.status() != reqwest::StatusCode::OK {
                return Err(transfer_error("upstream did not return a complete file"));
            }
            response
                .content_length()
                .ok_or_else(|| transfer_error("upstream has no file length"))?
        };
        if total == 0 {
            return Err(transfer_error("empty media file"));
        }
        if native.as_ref().is_some_and(|version| version.size != total) {
            return Err(transfer_error("FN metadata and stream length disagree"));
        }
        if native.is_none() && strong_etag(&new_etag).is_none() && new_modified.is_none() {
            return Err(transfer_error(
                "upstream has no usable ETag or Last-Modified validator",
            ));
        }
        item.total = Some(total);
        self.store.progress(item)?;
        let existing = if sparse {
            resume_at + self.store.detached_bytes(&item.id)?
        } else if append {
            resume_at
        } else {
            0
        };
        self.check_download_capacity(&item.id, total, existing)?;
        if sparse && !ranged {
            // A server ignoring Range supplied a whole new representation.
            tokio::fs::OpenOptions::new()
                .write(true)
                .open(&partial)
                .await?
                .set_len(0)
                .await?;
            self.store.forget_ranges(&item.id)?;
            sparse = false;
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(append && !sparse)
            .truncate(!append && !sparse)
            .open(&partial)
            .await
            .context("cannot open partial cache")?;
        if sparse {
            use tokio::io::AsyncSeekExt;
            file.seek(std::io::SeekFrom::Start(resume_at)).await?;
        } else if !append {
            item.downloaded = 0;
        }
        item.total = Some(total);
        item.etag = new_etag;
        item.last_modified = new_modified;
        item.content_type = text_header(response.headers(), "content-type");
        item.file_version = native.as_ref().map(|version| version.fingerprint.clone());
        self.store.progress(item)?;
        let append = self.transfers.file_append(&item.id);
        let revision = append.revision();
        let position_current = || append.revision() == revision;
        let growing = tokio::sync::OwnedRwLockWriteGuard::downgrade(exclusive);
        let _download = self.power.download();
        let mut stream = response.bytes_stream();
        let mut saved_at = item.downloaded;
        let mut saved_time = std::time::Instant::now();
        let mut next_chunk = std::time::Instant::now();
        let mut response_offset = item.downloaded;
        let response_end = if ranged {
            gap_end.unwrap_or(total)
        } else {
            total
        };
        loop {
            if !self.wait_background(Some(&item.id)).await? {
                file.sync_data().await?;
                return self.interrupt(item).map(|()| DownloadAttempt::Done);
            }
            if !position_current() {
                return Ok(DownloadAttempt::Reopen);
            }
            let chunk = tokio::select! {
                _ = self.shutdown.cancelled() => {
                    file.sync_data().await?;
                    return self.interrupt(item).map(|()| DownloadAttempt::Done);
                },
                next = stream.next() => next,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    if self.store.get(&item.id)?.is_none_or(|current| current.state != "downloading") {
                        file.sync_data().await?;
                        self.store.checkpoint(&item.id, item.downloaded)?;
                        return Ok(DownloadAttempt::Done);
                    }
                    continue;
                },
            };
            if !position_current() {
                return Ok(DownloadAttempt::Reopen);
            }
            let Some(chunk) = chunk else {
                break;
            };
            let chunk = chunk.map_err(|_| {
                crate::recovery::Retryable("upstream body interrupted; retry to resume")
            })?;
            if self
                .store
                .get(&item.id)?
                .is_none_or(|current| current.state != "downloading")
            {
                file.sync_data().await?;
                self.store.checkpoint(&item.id, item.downloaded)?;
                return Ok(DownloadAttempt::Done);
            }
            if response_offset.saturating_add(chunk.len() as u64) > response_end {
                return Err(transfer_error("upstream sent more bytes than declared"));
            }
            // Bounded writes keep rate measurements, cancellation and visible prefixes responsive.
            for piece in chunk.chunks(64 * 1024) {
                if !self
                    .pace_download(&item.id, piece.len(), &mut next_chunk, position_current)
                    .await?
                {
                    if !position_current() {
                        return Ok(DownloadAttempt::Reopen);
                    }
                    file.sync_data().await?;
                    return self.interrupt(item).map(|()| DownloadAttempt::Done);
                }
                let _append = append.writer.lock().await;
                // Playback may have advanced the file while this response waited to write.
                if !position_current() {
                    return Ok(DownloadAttempt::Reopen);
                }
                file.write_all(piece).await.context("cache write failed")?;
                file.flush().await.context("cache write failed")?;
                let start = response_offset;
                response_offset += piece.len() as u64;
                item.downloaded = if sparse {
                    self.store.record_range(&item.id, start, response_offset)?.0
                } else {
                    response_offset
                };
                self.transfers.download_bytes(
                    &item.id,
                    piece.len() as u64,
                    DownloadSource::Background,
                );
                self.counters
                    .origin_bytes
                    .fetch_add(piece.len() as u64, Ordering::Relaxed);
                if item.downloaded - saved_at >= 1024 * 1024
                    || saved_time.elapsed() >= Duration::from_millis(500)
                {
                    self.store.checkpoint(&item.id, item.downloaded)?;
                    saved_at = item.downloaded;
                    saved_time = std::time::Instant::now();
                }
            }
        }
        if sparse && response_offset == response_end && item.downloaded < total {
            return Ok(DownloadAttempt::Reopen);
        }
        if response_offset != response_end || item.downloaded != total {
            return Err(
                crate::recovery::Retryable("incomplete upstream body; retry to resume").into(),
            );
        }
        if let Some(version) = native {
            let final_version = fntv::file_version(&self.client, source)
                .await
                .context(RouteFailure("FN route metadata request failed".into()))?;
            if version.fingerprint != final_version.fingerprint {
                return Err(transfer_error("FN file metadata changed during download"));
            }
        }
        file.sync_all().await?;
        drop(file);
        drop(growing);
        let _seal = gate.write_owned().await;
        if self
            .store
            .get(&item.id)?
            .is_none_or(|row| row.state != "downloading")
        {
            return self.interrupt(item).map(|()| DownloadAttempt::Done);
        }
        tokio::fs::rename(&partial, &complete)
            .await
            .context("cannot commit cache file")?;
        self.store.progress(item)?;
        if self.store.transition(&item.id, "downloading", "complete")? {
            crate::event!("download {} complete: {} bytes", &item.id[..12], total);
        }
        Ok(DownloadAttempt::Done)
    }

    pub(crate) fn check_download_capacity(
        &self,
        id: &str,
        total: u64,
        existing: u64,
    ) -> Result<()> {
        let occupied = self.store.occupied_except(id)?;
        let needed = total
            .saturating_sub(existing)
            .saturating_add(self.disk_reserve());
        if occupied.saturating_add(total) > self.cache_limit()
            || fs2::available_space(self.config.effective_cache_dir())? < needed
        {
            bail!(CapacityError);
        }
        Ok(())
    }

    pub fn connection_info(&self) -> ConnectionInfo {
        let alternates = self.live_alternates.read().unwrap().clone();
        let passcode = self
            .live_auth
            .read()
            .unwrap()
            .passcode
            .clone()
            .unwrap_or_default();
        let cache_dir = self
            .config
            .cache_dir
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| self.config.data_dir.join("cache").display().to_string());
        ConnectionInfo {
            upstream: self.config.upstream.clone(),
            upstream_alternates: alternates,
            proxy_port: self.config.proxy_listen.port(),
            admin_port: self.config.admin_listen.port(),
            lan_access: !self.config.proxy_listen.ip().is_loopback(),
            admin_passcode: passcode,
            cache_dir,
            custom_cache_dir: self.config.cache_dir.is_some(),
        }
    }

    pub fn update_connection(
        &self,
        upstream_alternates: Vec<String>,
        admin_passcode: Option<String>,
    ) -> std::result::Result<(ConnectionInfo, Option<String>, bool), ConnectionError> {
        let cleaned_alternates: Vec<String> = upstream_alternates
            .into_iter()
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .filter(|value| !value.is_empty())
            .collect();
        if cleaned_alternates.len() > 7 {
            return Err(ConnectionError::Invalid("最多支持 7 个备用地址"));
        }
        for value in &cleaned_alternates {
            let Ok(origin) = reqwest::Url::parse(value) else {
                return Err(ConnectionError::Invalid(
                    "备用地址需为完整的 http:// 或 https:// 域名（不含路径）",
                ));
            };
            if !matches!(origin.scheme(), "http" | "https")
                || origin.host_str().is_none()
                || !origin.username().is_empty()
                || origin.password().is_some()
                || origin.path() != "/"
                || origin.query().is_some()
                || origin.fragment().is_some()
            {
                return Err(ConnectionError::Invalid(
                    "备用地址需为完整的 http:// 或 https:// 域名（不含路径）",
                ));
            }
        }

        let _guard = self.config_lock.lock().unwrap();
        let current_passcode = self.live_auth.read().unwrap().passcode.clone();
        let next_passcode = match admin_passcode {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    if !self.config.admin_listen.ip().is_loopback() {
                        return Err(ConnectionError::Invalid(
                            "局域网管理开启时必须设置 4 到 6 位密码",
                        ));
                    }
                    None
                } else if !(4..=6).contains(&trimmed.len())
                    || !trimmed.bytes().all(|byte| byte.is_ascii_graphic())
                {
                    return Err(ConnectionError::Invalid(
                        "管理密码需要 4 到 6 位数字、字母或符号",
                    ));
                } else {
                    Some(trimmed.to_owned())
                }
            }
            None => current_passcode.clone(),
        };

        let raw_toml =
            fs::read_to_string(&self.config_path).map_err(|_| ConnectionError::Storage)?;
        let mut disk_config: Config =
            toml::from_str(&raw_toml).map_err(|_| ConnectionError::Storage)?;
        disk_config.upstream_alternates = cleaned_alternates.clone();
        disk_config.admin_passcode = next_passcode.clone();
        disk_config
            .validate()
            .map_err(|_| ConnectionError::Invalid("连接配置校验失败"))?;
        let serialized =
            toml::to_string_pretty(&disk_config).map_err(|_| ConnectionError::Storage)?;
        let temp = self.config_path.with_extension("new");
        fs::write(&temp, serialized.as_bytes()).map_err(|_| ConnectionError::Storage)?;
        crate::config::private_file(&temp).map_err(|_| ConnectionError::Storage)?;
        fs::rename(&temp, &self.config_path).map_err(|_| ConnectionError::Storage)?;

        let origins = disk_config.download_origins();
        self.client.set_origins(origins.clone());
        self.routes.set_origins(origins);
        *self.live_alternates.write().unwrap() = cleaned_alternates;
        let passcode_changed = next_passcode != current_passcode;
        let next_web_token = next_passcode
            .as_deref()
            .map(|passcode| derive_web_token(&self.token, passcode));
        *self.live_auth.write().unwrap() = LiveAuth {
            passcode: next_passcode,
            web_token: next_web_token.clone(),
        };
        if passcode_changed {
            self.login_limiter.lock().unwrap().clear();
            self.qr_tickets.lock().unwrap().clear();
        }
        crate::event!(
            "connection updated live alternates={} passcode_changed={}",
            self.live_alternates.read().unwrap().len(),
            passcode_changed
        );
        Ok((self.connection_info(), next_web_token, passcode_changed))
    }

    fn interrupt(&self, item: &Download) -> Result<()> {
        self.store.checkpoint(&item.id, item.downloaded)?;
        if self
            .store
            .get(&item.id)?
            .is_some_and(|current| current.state == "downloading")
        {
            self.store.transition(&item.id, "downloading", "queued")?;
        }
        Ok(())
    }
}
