//! 主播状态监控器 / Streamer Status Monitor
//!
//! 定期轮询所有追踪主播的直播状态，并在状态变化时：
//! - 向前端发送 `status-update` 事件
//! - 自动开始/停止录制（根据 auto_record 设置）
//!
//! Periodically polls the live status of all tracked streamers and on status changes:
//! - Emits `status-update` events to the frontend
//! - Automatically starts/stops recordings (based on auto_record settings)

use crate::core::emitter::{Emitter, EmitterExt};
use crate::recording::recorder::RecorderManager;
use crate::config::settings::{AppState, StreamerData};
use crate::streaming::platform::StreamApi;
use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
use tokio::sync::mpsc;

/// 主播实时状态（序列化后通过 `status-update` 事件发送给前端）。
/// Streamer real-time status (serialized and sent to the frontend via `status-update` events).
#[derive(Debug, Clone, serde::Serialize)]
pub struct StreamerStatus {
    pub username: String,
    pub is_online: bool,
    pub is_recording: bool,
    pub is_recordable: bool,
    pub viewers: i64,
    /// 直播间状态文字（中文）/ Stream status text (Chinese)
    pub status: String,
    pub thumbnail_url: Option<String>,
    pub last_stream_ended_at: Option<DateTime<Utc>>,
    /// HLS 播放列表 URL（不序列化，仅供内部使用）/ HLS playlist URL (not serialized, internal use only)
    #[serde(skip)]
    pub playlist_url: Option<String>,
    #[serde(skip)]
    pub audio_playlist_url: Option<String>,
    /// 获取该播放列表时使用的首选分辨率 / Preferred resolution used to fetch this playlist
    #[serde(skip)]
    pub playlist_resolution: u32,
    /// 获取该播放列表时是否优先向上选择 / Whether higher resolution was preferred for this playlist
    #[serde(skip)]
    pub playlist_prefers_higher: bool,
}

struct BroadcastHistory {
    path: PathBuf,
    ended_at: HashMap<String, DateTime<Utc>>,
    observations: HashMap<String, (u64, Option<bool>)>,
    dirty: bool,
}

impl BroadcastHistory {
    fn load(path: PathBuf) -> Self {
        let ended_at = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                tracing::warn!("Could not read broadcast history: {error}");
                HashMap::new()
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => {
                tracing::warn!("Could not open broadcast history: {error}");
                HashMap::new()
            }
        };
        Self { path, ended_at, observations: HashMap::new(), dirty: false }
    }

    fn observe(&mut self, room: &str, poll: u64, presence: Option<bool>, time: DateTime<Utc>) -> bool {
        let (last_poll, previous) = self.observations.entry(room.to_owned()).or_default();
        if poll <= *last_poll { return false; }
        *last_poll = poll;
        if let Some(online) = presence {
            if !online && *previous == Some(true) {
                let end = self.ended_at.entry(room.to_owned()).or_insert(time);
                *end = (*end).max(time);
                self.dirty = true;
            }
            *previous = Some(online);
        }
        self.save();
        true
    }

    fn save(&mut self) {
        if self.dirty {
            match crate::recording::highlights::atomic_json(&self.path, &self.ended_at) {
                Ok(()) => self.dirty = false,
                Err(error) => tracing::warn!("Could not save broadcast history: {error}"),
            }
        }
    }
}

/// 主播状态监控器，管理轮询循环和自动录制逻辑。
/// Streamer status monitor managing the polling loop and auto-recording logic.
pub struct StatusMonitor {
    /// 应用状态 / Application state
    state: Arc<AppState>,
    /// 录制管理器 / Recorder manager
    recorder: Arc<RecorderManager>,
    /// 各主播的最新状态缓存 / Latest status cache per streamer
    statuses: RwLock<HashMap<String, StreamerStatus>>,
    broadcast_history: Mutex<BroadcastHistory>,
    next_poll: AtomicU64,
    /// 重启轮询循环的通知发送端（发送后立即中断当前 sleep，以新间隔重新开始）
    /// Sender to notify the polling loop to restart (interrupts current sleep, restarts with new interval)
    pub restart_tx: RwLock<Option<mpsc::Sender<()>>>,
}

impl StatusMonitor {
    /// 创建新的状态监控器实例。
    /// Create a new status monitor instance.
    pub fn new(state: Arc<AppState>, recorder: Arc<RecorderManager>) -> Arc<Self> {
        let mut history = BroadcastHistory::load(AppState::config_dir().join("broadcast-history.json"));
        for streamer in state.get_streamers() {
            if let Some(time) = recorder.last_recorded_stream_end(&streamer.username)
                && history.ended_at.get(&streamer.username).is_none_or(|current| *current < time)
            {
                history.ended_at.insert(streamer.username, time);
                history.dirty = true;
            }
        }
        history.save();
        Arc::new(Self {
            state,
            recorder,
            statuses: RwLock::new(HashMap::new()),
            broadcast_history: Mutex::new(history),
            next_poll: AtomicU64::new(1),
            restart_tx: RwLock::new(None),
        })
    }

    /// 获取指定主播的缓存状态（若不存在则返回 `None`）。
    /// Get the cached status for a specific streamer (returns `None` if not cached).
    pub fn get_status(&self, username: &str) -> Option<StreamerStatus> {
        self.statuses.read().get(username).cloned()
    }

    pub fn last_stream_ended_at(&self, username: &str) -> Option<DateTime<Utc>> {
        self.broadcast_history.lock().ended_at.get(username).copied()
    }

    /// 获取指定主播缓存的 HLS 播放列表 URL（用于快速开始录制，避免重复 API 请求）。
    /// Get the cached HLS playlist URL for a streamer (for fast recording start, avoiding repeated API requests).
    pub fn get_cached_playlist_url(&self, username: &str) -> Option<(String, Option<String>)> {
        let settings = self.state.get_settings();
        let prefers_higher = settings.resolution_preference == "higher";
        self.statuses
            .read()
            .get(username)
            .filter(|s| {
                s.playlist_resolution == settings.preferred_resolution
                    && s.playlist_prefers_higher == prefers_higher
            })
            .and_then(|s| s.playlist_url.clone().map(|url| (url,s.audio_playlist_url.clone())))
    }

    /// 启动监控循环（通用版本，接受任意 emitter）。
    /// Start the monitoring loop (generic version, accepts any emitter).
    #[allow(dead_code)]
    pub async fn start_with_emitter(self: Arc<Self>, emitter: Arc<dyn Emitter>) {
        let (restart_tx, restart_rx) = mpsc::channel(1);
        *self.restart_tx.write() = Some(restart_tx);
        self.monitor_loop(emitter, restart_rx).await;
    }

    /// 内部版本：直接接受已创建的 restart_rx（供 server 模式使用）。
    /// Internal version: accepts a pre-created restart_rx (used by server mode).
    pub async fn start_with_emitter_inner(self: Arc<Self>, emitter: Arc<dyn Emitter>, restart_rx: mpsc::Receiver<()>) {
        self.monitor_loop(emitter, restart_rx).await;
    }

    /// 通知监控循环立即中断当前等待，以最新的 poll_interval_secs 重新开始计时。
    /// Notify the monitor loop to interrupt the current sleep and restart with the latest poll_interval_secs.
    #[allow(dead_code)]
    pub fn notify_interval_changed(&self) {
        if let Some(tx) = self.restart_tx.read().as_ref() {
            let _ = tx.try_send(());
        }
    }

    /// 监控主循环：立即轮询一次，然后按配置的间隔周期性轮询。
    /// Monitor main loop: poll once immediately, then poll periodically at the configured interval.
    async fn monitor_loop(
        self: Arc<Self>,
        emitter: Arc<dyn Emitter>,
        mut restart_rx: mpsc::Receiver<()>,
    ) {
        self.poll_all_with_emitter(&emitter).await;

        let mut archive_check = tokio::time::interval(tokio::time::Duration::from_secs(60));
        archive_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        archive_check.tick().await;
        loop {
            let poll_interval =
                tokio::time::Duration::from_secs(self.state.get_settings().poll_interval_secs);

            tokio::select! {
                _ = restart_rx.recv() => {
                    // poll_interval_secs 已变更，立即以新间隔重新开始计时（不立即轮询）
                    // poll_interval_secs changed; restart timer with new interval (no immediate poll)
                    tracing::info!("Monitor: poll interval changed, restarting timer");
                    continue;
                }
                _ = async {
                    loop {
                        archive_check.tick().await;
                        self.recorder.refresh_archive_days(&emitter);
                    }
                } => {}
                _ = tokio::time::sleep(poll_interval) => {
                    self.poll_all_with_emitter(&emitter).await;
                }
            }
        }
    }

    /// 尝试为所有满足条件的主播启动录制（通用版本）。
    /// Try to start recordings for all eligible streamers (generic version).
    pub async fn try_start_pending_with_emitter(self: &Arc<Self>, emitter: &Arc<dyn Emitter>) {
        let settings = self.state.get_settings();
        if !settings.auto_record {
            return;
        }
        let streamers = self.state.get_streamers();

        let candidates: Vec<(String, String, Option<String>)> = {
            let statuses = self.statuses.read();
            streamers
                .iter()
                .filter(|s| s.auto_record && !self.recorder.is_recording(&s.username))
                .filter_map(|s| {
                    statuses.get(&s.username).and_then(|cached| {
                        if cached.is_online
                            && cached.playlist_resolution == settings.preferred_resolution
                            && cached.playlist_prefers_higher
                                == (settings.resolution_preference == "higher")
                        {
                            cached
                                .playlist_url
                                .as_ref()
                                .map(|url| (s.username.clone(), url.clone(), cached.audio_playlist_url.clone()))
                        } else {
                            None
                        }
                    })
                })
                .collect()
        };

        for (username, playlist_url, audio_url) in candidates {
            if self.recorder.is_recording(&username) {
                continue;
            }
            tracing::info!("try_start_pending: auto-starting recording → {}", username);
            let _ = self
                .recorder
                .start_automatic(&username, &playlist_url, audio_url, Arc::clone(emitter))
                .await;
        }
    }

    /// 对单个主播执行一次状态轮询（通用版本）。
    /// Perform a single status poll for one streamer (generic version).
    pub async fn poll_one_with_emitter(
        self: &Arc<Self>,
        username: &str,
        emitter: &Arc<dyn Emitter>,
    ) {
        let settings = self.state.get_settings();
        let streamers = self.state.get_streamers();

        let streamer = match streamers.into_iter().find(|s| s.username == username) {
            Some(s) => s,
            None => return,
        };

        let api = match StreamApi::new(
            settings.api_proxy_url.as_deref(),
            settings.cdn_proxy_url.as_deref(),
            settings.sc_mirror_url.as_deref(),
            self.recorder.cdn_tld_cache(),
        ) {
            Ok(a) => a
                .with_mouflon_keys(self.state.get_mouflon_keys())
                .with_resolution_selection(
                    settings.preferred_resolution,
                    &settings.resolution_preference,
                ),
            Err(e) => {
                tracing::error!("Failed to create API client: {}", e);
                emitter.emit(
                    "api-error",
                    &serde_json::json!({ "message": e.to_string() }),
                );
                return;
            }
        };

        self.poll_streamer(&api, streamer, emitter, settings.auto_record)
            .await;
    }

    /// 并发轮询所有追踪主播的状态（通用版本）。
    /// Concurrently poll the status of all tracked streamers (generic version).
    pub async fn poll_all_with_emitter(self: &Arc<Self>, emitter: &Arc<dyn Emitter>) {
        let settings = self.state.get_settings();
        let streamers = self.state.get_streamers();

        if streamers.is_empty() {
            return;
        }

        let api = match StreamApi::new(
            settings.api_proxy_url.as_deref(),
            settings.cdn_proxy_url.as_deref(),
            settings.sc_mirror_url.as_deref(),
            self.recorder.cdn_tld_cache(),
        ) {
            Ok(a) => Arc::new(
                a.with_mouflon_keys(self.state.get_mouflon_keys())
                    .with_resolution_selection(
                        settings.preferred_resolution,
                        &settings.resolution_preference,
                    ),
            ),
            Err(e) => {
                tracing::error!("Failed to create API client: {}", e);
                emitter.emit(
                    "api-error",
                    &serde_json::json!({ "message": e.to_string() }),
                );
                return;
            }
        };

        let tasks: Vec<_> = streamers
            .into_iter()
            .map(|streamer| {
                let api = Arc::clone(&api);
                let monitor = Arc::clone(self);
                let emitter = Arc::clone(emitter);
                let auto_record_global = settings.auto_record;

                tokio::spawn(async move {
                    monitor
                        .poll_streamer(&api, streamer, &emitter, auto_record_global)
                        .await;
                })
            })
            .collect();

        for t in tasks {
            let _ = t.await;
        }
    }

    /// 轮询单个主播的状态，更新缓存，并根据状态变化触发自动录制逻辑。
    /// Poll a single streamer's status, update the cache, and trigger auto-recording logic based on status changes.
    async fn poll_streamer(
        self: &Arc<Self>,
        api: &StreamApi,
        streamer: StreamerData,
        emitter: &Arc<dyn Emitter>,
        auto_record_global: bool,
    ) {
        let username = streamer.username.clone();
        let poll = self.next_poll.fetch_add(1, Ordering::Relaxed);

        let is_recording = self.recorder.is_recording(&username);
        let (was_online, was_recording) = self
            .statuses
            .read()
            .get(&username)
            .map(|s| (s.is_online, s.is_recording))
            .unwrap_or((false, false));

        if !self.statuses.read().contains_key(&username) {
            self.statuses
                .write()
                .entry(username.clone())
                .or_insert_with(|| StreamerStatus {
                    username: username.clone(),
                    is_online: false,
                    is_recording,
                    is_recordable: false,
                    viewers: 0,
                    status: String::new(),
                    thumbnail_url: None,
                    last_stream_ended_at: self.last_stream_ended_at(&username),
                    playlist_url: None,
                    audio_playlist_url: None,
                    playlist_resolution: api.preferred_resolution(),
                    playlist_prefers_higher: api.prefers_higher_resolution(),
                });
        }

        let info = match api.get_stream_info(&username, !is_recording).await {
            Ok(i) => i,
            Err(e) => {
                tracing::error!("Poll failed → {}: {}", username, e);
                return;
            }
        };

        let presence = info.confirmed_presence();
        let last_stream_ended_at = {
            let mut history = self.broadcast_history.lock();
            if !history.observe(&username, poll, presence, Utc::now()) { return; }
            history.ended_at.get(&username).copied()
        };
        self.recorder.observe_show(&username, presence, emitter);

        let status = StreamerStatus {
            username: username.clone(),
            is_online: info.is_online,
            is_recording,
            // 正在录制时不获取 playlist_url，保留上次缓存的 is_recordable 值，避免按钮被错误禁用
            // When recording, playlist_url is not fetched; preserve the last cached is_recordable
            // to avoid incorrectly disabling buttons
            is_recordable: if is_recording {
                self.statuses
                    .read()
                    .get(&username)
                    .map(|s| s.is_recordable)
                    .unwrap_or(info.playlist_url.is_some())
            } else {
                info.playlist_url.is_some()
            },
            viewers: info.viewers,
            status: info.status.clone(),
            thumbnail_url: info.thumbnail_url.clone(),
            last_stream_ended_at,
            playlist_url: info.playlist_url.clone(),
            audio_playlist_url: info.audio_playlist_url.clone(),
            playlist_resolution: api.preferred_resolution(),
            playlist_prefers_higher: api.prefers_higher_resolution(),
        };

        emitter.emit("status-update", &status);

        self.statuses.write().insert(username.clone(), status);

        let stream_no_longer_recordable = is_recording && !info.is_recordable && presence != Some(false);
        if stream_no_longer_recordable {
            tracing::info!(
                "Stream no longer recordable → {} (is_online={}, is_recordable={}, status={}), stopping recording",
                username, info.is_online, info.is_recordable, info.status
            );
            let _ = self.recorder.stop_recording_auto(&username).await;
        }

        let recording_dropped = was_recording && !is_recording && info.is_online;
        let just_came_online = info.is_online && !was_online;
        let naturally_stopped = self.recorder.naturally_stopped.write().remove(&username);
        let should_be_recording =
            info.is_recordable && !is_recording && streamer.auto_record && auto_record_global;
        if (just_came_online || recording_dropped || naturally_stopped || should_be_recording)
            && streamer.auto_record
            && auto_record_global
            && !is_recording
            && let Some(ref playlist_url) = info.playlist_url
        {
            tracing::info!("Auto-starting recording → {} (just_online={}, dropped={}, natural_stop={}, should_be={})", username, just_came_online, recording_dropped, naturally_stopped, should_be_recording);
            let _ = self
                .recorder
                .start_automatic(&username, playlist_url, info.audio_playlist_url.clone(), Arc::clone(emitter))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_confirmed_online_to_offline_transitions_per_platform() {
        let dir = std::env::temp_dir().join(format!("str-broadcast-history-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.json");
        let at = |time| DateTime::from_timestamp(time, 0).unwrap();
        let mut history = BroadcastHistory::load(path.clone());

        assert!(history.observe("room", 1, Some(false), at(1)));
        assert!(history.observe("room", 2, Some(true), at(2)));
        assert!(history.observe("room", 3, None, at(3)));
        assert!(!history.observe("room", 2, Some(false), at(4)));
        assert!(history.ended_at.is_empty());
        assert!(history.observe("room", 4, Some(false), at(5)));
        assert!(history.observe("room", 5, Some(false), at(8)));
        assert!(history.observe("chaturbate~room", 6, Some(false), at(9)));
        assert_eq!(history.ended_at.get("room"), Some(&at(5)));
        assert!(!history.ended_at.contains_key("chaturbate~room"));

        let mut reopened = BroadcastHistory::load(path);
        assert_eq!(reopened.ended_at.get("room"), Some(&at(5)));
        reopened.observe("room", 1, Some(false), at(10));
        reopened.observe("room", 2, Some(true), at(11));
        assert_eq!(reopened.ended_at.get("room"), Some(&at(5)));
        reopened.observe("room", 3, Some(false), at(12));
        assert_eq!(reopened.ended_at.get("room"), Some(&at(12)));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
