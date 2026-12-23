//! Transient transfer measurements and per-file generation guards. No playback history is persisted.
use crate::{library::MediaItem, store::Download};
use serde::Serialize;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::RwLock;

#[derive(Clone, Serialize)]
pub struct Playback {
    pub id: String,
    pub download_id: Option<String>,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<MediaItem>,
    pub local_bytes: u64,
    pub upstream_bytes: u64,
    pub active_requests: usize,
    pub last_seen_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_coverage: Option<ReadCoverage>,
}

const PLAYBACK_HISTORY_LIMIT: usize = 5;
const COVERAGE_BUCKETS: usize = 256;

#[derive(Clone)]
struct ReadCoverage {
    total: u64,
    // ASCII states for compact serialization: 0 unread, 1 cached, 2 upstream.
    buckets: [u8; COVERAGE_BUCKETS],
}

impl ReadCoverage {
    fn new(total: u64) -> Self {
        Self {
            total,
            buckets: [b'0'; COVERAGE_BUCKETS],
        }
    }

    fn mark(&mut self, start: u64, end: u64, source: u8) {
        if start == end {
            return;
        }
        let scale = COVERAGE_BUCKETS as u128;
        let total = u128::from(self.total);
        let first = u128::from(start) * scale / total;
        let end = (u128::from(end) * scale).div_ceil(total);
        self.buckets[first as usize..end as usize].fill(source);
    }
}

impl Serialize for ReadCoverage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&String::from_utf8_lossy(&self.buckets))
    }
}

pub struct PlaybackRange {
    pub offset: u64,
    pub end_exclusive: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct PlaybackTotals {
    local_bytes: u64,
    upstream_bytes: u64,
}

const RECENT_WINDOW_HOURS: usize = 24;

#[derive(Clone, Copy, Default)]
struct HourBucket {
    hour: u64,
    local_bytes: u64,
    upstream_bytes: u64,
}

#[derive(Default)]
struct RecentTotals {
    buckets: [HourBucket; RECENT_WINDOW_HOURS],
}

impl RecentTotals {
    fn record(&mut self, timestamp_ms: u64, local: u64, upstream: u64) {
        let hour = timestamp_ms / 3_600_000;
        let slot = &mut self.buckets[(hour as usize) % RECENT_WINDOW_HOURS];
        if slot.hour != hour {
            *slot = HourBucket {
                hour,
                local_bytes: 0,
                upstream_bytes: 0,
            };
        }
        slot.local_bytes = slot.local_bytes.saturating_add(local);
        slot.upstream_bytes = slot.upstream_bytes.saturating_add(upstream);
    }

    fn totals(&self, now_ms: u64) -> PlaybackTotals {
        let current_hour = now_ms / 3_600_000;
        let mut totals = PlaybackTotals::default();
        for bucket in &self.buckets {
            if bucket.hour > 0
                && current_hour >= bucket.hour
                && current_hour - bucket.hour < RECENT_WINDOW_HOURS as u64
            {
                totals.local_bytes = totals.local_bytes.saturating_add(bucket.local_bytes);
                totals.upstream_bytes = totals.upstream_bytes.saturating_add(bucket.upstream_bytes);
            }
        }
        totals
    }

    fn clear(&mut self) {
        self.buckets = [HourBucket::default(); RECENT_WINDOW_HOURS];
    }
}

#[derive(Default)]
struct State {
    generation: u64,
    playback: VecDeque<Playback>,
    playback_totals: PlaybackTotals,
    recent_totals: RecentTotals,
    downloads: HashMap<String, DownloadRates>,
}

impl State {
    fn touch_playback(&mut self, id: &str) -> Option<&mut Playback> {
        let index = self.playback.iter().position(|row| row.id == id)?;
        if index != 0 {
            let row = self.playback.remove(index)?;
            self.playback.push_front(row);
        }
        self.playback.front_mut()
    }

    fn trim_playback(&mut self) {
        if self.playback.len() > PLAYBACK_HISTORY_LIMIT {
            let mut position = 0;
            self.playback.retain(|row| {
                position += 1;
                position <= PLAYBACK_HISTORY_LIMIT || row.active_requests > 0
            });
        }
    }
}

pub enum DownloadSource {
    Background,
    Playback,
}

#[derive(Default)]
struct DownloadRates {
    background: Rate,
    playback: Rate,
}

#[derive(Default)]
struct Rate(VecDeque<(Instant, u64)>);

impl Rate {
    fn record(&mut self, bytes: u64) {
        let now = Instant::now();
        if self
            .0
            .back()
            .is_some_and(|(at, _)| at.elapsed() >= Duration::from_secs(2))
        {
            self.0.clear();
        }
        let previous = self.0.back().map_or(0, |(_, bytes)| *bytes);
        if self.0.is_empty() {
            self.0.push_back((now, 0));
        }
        self.0.push_back((now, previous + bytes));
        while self.0.len() > 2
            && (self.0.front().unwrap().0.elapsed() > Duration::from_secs(5) || self.0.len() > 256)
        {
            self.0.pop_front();
        }
    }

    fn speed(&self) -> u64 {
        self.0
            .front()
            .zip(self.0.back())
            .filter(|(_, last)| last.0.elapsed() < Duration::from_secs(2))
            .map_or(0, |(first, last)| {
                ((last.1 - first.1) as f64 / first.0.elapsed().as_secs_f64().max(0.1)) as u64
            })
    }
}
#[derive(Clone, Default)]
struct FileLocks {
    generation: Arc<RwLock<()>>,
    append: Arc<FileAppend>,
}

#[derive(Default)]
pub struct FileAppend {
    pub writer: Arc<tokio::sync::Mutex<()>>,
    playback_revision: AtomicU64,
}

impl FileAppend {
    pub fn revision(&self) -> u64 {
        self.playback_revision.load(Ordering::Relaxed)
    }

    pub fn playback_write(&self) {
        self.playback_revision.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct Transfers {
    state: Mutex<State>,
    files: Mutex<HashMap<String, FileLocks>>,
}
pub struct Reading {
    transfers: Arc<Transfers>,
    id: String,
    generation: u64,
    range: Option<PlaybackRange>,
}
fn now_ms() -> u64 {
    crate::scheduler::now().max(0) as u64 * 1000
}
impl Transfers {
    pub fn playback_generation(&self) -> u64 {
        self.state.lock().unwrap().generation
    }

    pub fn file_gate(&self, id: &str) -> Arc<RwLock<()>> {
        self.file_locks(id).generation
    }

    pub fn file_append(&self, id: &str) -> Arc<FileAppend> {
        self.file_locks(id).append
    }

    fn file_locks(&self, id: &str) -> FileLocks {
        self.files
            .lock()
            .unwrap()
            .entry(id.into())
            .or_default()
            .clone()
    }
    pub fn clear_playback(&self) {
        let mut state = self.state.lock().unwrap();
        state.playback.clear();
        state.playback_totals = PlaybackTotals::default();
        state.recent_totals.clear();
        state.generation = state.generation.wrapping_add(1);
    }
    pub fn start(
        self: &Arc<Self>,
        id: String,
        download_id: Option<String>,
        path: String,
        item: Option<MediaItem>,
        range: Option<PlaybackRange>,
    ) -> Reading {
        let mut state = self.state.lock().unwrap();
        let entry = match state.touch_playback(&id) {
            Some(entry) => entry,
            None => {
                state.playback.push_front(Playback {
                    id: id.clone(),
                    download_id: None,
                    path,
                    item: None,
                    local_bytes: 0,
                    upstream_bytes: 0,
                    active_requests: 0,
                    last_seen_ms: now_ms(),
                    read_coverage: None,
                });
                state.playback.front_mut().unwrap()
            }
        };
        entry.download_id = download_id.or(entry.download_id.clone());
        if item.is_some() {
            entry.item = item;
        }
        if let Some(range) = &range
            && entry
                .read_coverage
                .as_ref()
                .is_none_or(|coverage| coverage.total != range.total)
        {
            entry.read_coverage = Some(ReadCoverage::new(range.total));
        }
        entry.active_requests += 1;
        entry.last_seen_ms = now_ms();
        state.trim_playback();
        Reading {
            transfers: self.clone(),
            id,
            generation: state.generation,
            range,
        }
    }
    pub fn playback(&self) -> (PlaybackTotals, Vec<Playback>) {
        let state = self.state.lock().unwrap();
        (
            state.playback_totals,
            state
                .playback
                .iter()
                .take(PLAYBACK_HISTORY_LIMIT)
                .cloned()
                .collect(),
        )
    }
    pub fn playback_recent_24h(&self) -> PlaybackTotals {
        let state = self.state.lock().unwrap();
        state.recent_totals.totals(now_ms())
    }
    pub fn download_bytes(&self, id: &str, bytes: u64, source: DownloadSource) {
        let mut state = self.state.lock().unwrap();
        let rates = state.downloads.entry(id.into()).or_default();
        let rate = match source {
            DownloadSource::Background => &mut rates.background,
            DownloadSource::Playback => &mut rates.playback,
        };
        rate.record(bytes);
    }
    pub fn download_view(&self, item: Download, yielding: bool) -> DownloadView {
        let state = self.state.lock().unwrap();
        let speed = if matches!(item.state.as_str(), "downloading" | "queued") {
            state.downloads.get(&item.id).map_or(0, |rates| {
                rates.playback.speed()
                    + if yielding || item.state == "queued" {
                        0
                    } else {
                        rates.background.speed()
                    }
            })
        } else {
            0
        };
        let eta = (speed > 0)
            .then(|| {
                item.total
                    .map(|total| total.saturating_sub(item.downloaded).div_ceil(speed))
            })
            .flatten();
        let waiting_reason =
            (item.state == "downloading" && yielding && speed == 0).then_some("playback");
        DownloadView {
            download: item,
            bytes_per_second: speed,
            eta_seconds: eta,
            waiting_reason,
        }
    }
}
impl Reading {
    pub fn bytes(&mut self, local: u64, upstream: u64) {
        let mut state = self.transfers.state.lock().unwrap();
        if state.generation != self.generation {
            return;
        }
        if let Some(entry) = state.touch_playback(&self.id) {
            let now = now_ms();
            entry.local_bytes += local;
            entry.upstream_bytes += upstream;
            entry.last_seen_ms = now;
            if let Some(range) = &mut self.range {
                let local_end = range.offset.saturating_add(local).min(range.end_exclusive);
                let end = local_end.saturating_add(upstream).min(range.end_exclusive);
                if let Some(coverage) = &mut entry.read_coverage
                    && coverage.total == range.total
                {
                    coverage.mark(range.offset, local_end, b'1');
                    coverage.mark(local_end, end, b'2');
                }
                range.offset = end;
            }
            state.playback_totals.local_bytes += local;
            state.playback_totals.upstream_bytes += upstream;
            state.recent_totals.record(now, local, upstream);
            state.trim_playback();
        }
    }
}
impl Drop for Reading {
    fn drop(&mut self) {
        let mut state = self.transfers.state.lock().unwrap();
        if state.generation != self.generation {
            return;
        }
        if let Some(entry) = state.touch_playback(&self.id) {
            entry.active_requests = entry.active_requests.saturating_sub(1);
            entry.last_seen_ms = now_ms();
            state.trim_playback();
        }
    }
}
#[derive(Serialize)]
pub struct DownloadView {
    #[serde(flatten)]
    download: Download,
    bytes_per_second: u64,
    eta_seconds: Option<u64>,
    waiting_reason: Option<&'static str>,
}
#[derive(Clone)]
pub struct LocalPrefix(pub u64);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_five_recent_readings_remain_and_all_active_bytes_count() {
        let transfers = Arc::new(Transfers::default());
        let mut readers: Vec<_> = (0..7)
            .map(|n| transfers.start(n.to_string(), None, n.to_string(), None, None))
            .collect();
        let recent = || {
            transfers
                .playback()
                .1
                .into_iter()
                .map(|row| row.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(recent(), ["6", "5", "4", "3", "2"]);
        readers[0].bytes(17, 19);
        assert_eq!(recent(), ["0", "6", "5", "4", "3"]);
        while let Some(mut reader) = readers.pop() {
            reader.bytes(1, 2);
        }
        let (totals, _) = transfers.playback();
        assert_eq!(recent(), ["0", "1", "2", "3", "4"]);
        assert_eq!(transfers.state.lock().unwrap().playback.len(), 5);
        assert_eq!((totals.local_bytes, totals.upstream_bytes), (24, 33));
    }

    #[test]
    fn recent_24h_totals_expire_old_hours() {
        let mut recent = RecentTotals::default();
        let hour = 3_600_000u64;
        recent.record(100 * hour, 500, 100);
        recent.record(123 * hour, 200, 50);
        let within = recent.totals(123 * hour);
        assert_eq!((within.local_bytes, within.upstream_bytes), (700, 150));

        // 24 hours after hour 100 -> hour 100 expires, hour 123 remains.
        let rolled = recent.totals(124 * hour);
        assert_eq!((rolled.local_bytes, rolled.upstream_bytes), (200, 50));
    }
}
