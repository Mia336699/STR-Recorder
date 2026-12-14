//! 录制管理器 / Recording Manager
//!
//! 管理所有主播的录制会话生命周期，包括：
//! - 启动/停止录制（HLS 分片下载 + fMP4 转 TS + ffmpeg 合并）
//! - 录制完成后自动触发后处理流水线
//! - 启动时合并遗留的未完成录制片段
//!
//! Manages the lifecycle of all streamer recording sessions, including:
//! - Starting/stopping recordings (HLS segment download + fMP4 to TS + ffmpeg merge)
//! - Automatically triggering the post-processing pipeline after recording completes
//! - Merging leftover incomplete recording segments on startup

use super::highlights::{self, Highlights, Timeline};
use super::shows::{CHECKPOINT, RegisteredPart, Shows};
use sha2::{Digest, Sha256};

use crate::config::settings::AppState;
use crate::core::emitter::{Emitter, EmitterExt};
use crate::core::error::{AppError, Result};
use crate::recording::hls::{get_url_prefix, parse_playlist};
use crate::streaming::platform::StreamApi;
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{Semaphore, mpsc, watch};

/// 全局 ffmpeg 并发信号量，限制同时运行的 ffmpeg 进程数（最多 4 个）。
/// Global ffmpeg concurrency semaphore, limiting simultaneous ffmpeg processes (max 4).
static FFMPEG_SEMAPHORE: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(4));

/// 单个录制会话的状态 / State of a single recording session
#[derive(Debug, Clone)]
pub struct RecordingSession {
    /// 主播用户名 / Streamer username
    #[allow(dead_code)]
    pub username: String,
    /// 录制会话目录路径（存放 .ts 分片）/ Recording session directory path (stores .ts segments)
    pub dir_path: PathBuf,
    /// 录制开始时间 / Recording start time
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// 停止录制的信号发送端 / Sender to signal recording stop
    stop_tx: mpsc::Sender<()>,
    released: watch::Receiver<bool>,
    reported_offline: Arc<AtomicBool>,
    naming: super::naming::PartName,
    preview_source: Option<VerifiedLiveSource>,
    preview_blocked: bool,
}

#[derive(Debug, Clone)]
struct VerifiedLiveSource {
    playlist: String,
    audio_playlist: Option<String>,
    verified_at: std::time::Instant,
}

#[derive(Debug)]
struct Continuation {
    playlist_url: String,
    audio_playlist_url: Option<String>,
    downloaded_sequences: HashSet<u32>,
}

struct Capture {
    timeline: Timeline,
    merges: Vec<tokio::task::JoinHandle<Result<Option<PathBuf>>>>,
    previous_sequence: Option<u32>,
    output: PathBuf,
    prior_seconds: f64,
    next_checkpoint: f64,
    recent_segments: HashSet<(u32, [u8; 32])>,
}

#[derive(Default)]
struct TaskBatch {
    rooms: Vec<String>,
    postprocess: HashSet<PathBuf>,
}

/// 录制管理器，管理所有主播的录制会话。
/// Recording manager that manages all streamer recording sessions.
pub struct RecorderManager {
    highlights: Highlights,
    shows: Shows,
    show_deadlines: parking_lot::Mutex<HashMap<(PathBuf, String), i64>>,
    lifecycle: tokio::sync::Mutex<()>,
    task_batch: parking_lot::Mutex<Option<TaskBatch>>,
    shutting_down: AtomicBool,
    archive_ready: AtomicBool,
    pending_tasks: AtomicUsize,
    /// 应用状态 / Application state
    state: Arc<AppState>,
    /// 活跃录制会话表（用户名 -> 会话）/ Active recording sessions (username -> session)
    sessions: RwLock<HashMap<String, RecordingSession>>,
    /// 自然结束（非手动停止）的主播集合，用于触发自动重录 / Streamers that stopped naturally (not manually), for auto-restart
    pub naturally_stopped: RwLock<HashSet<String>>,
    /// 正在手动停止录制的主播集合 / Streamers currently being manually stopped
    manually_stopping: RwLock<HashSet<String>>,
    /// 各 CDN 节点的首选 TLD 缓存（跨会话共享）/ Preferred TLD cache per CDN node (shared across sessions)
    preferred_tld_by_node: Arc<parking_lot::Mutex<HashMap<String, String>>>,
    /// 正在合并的会话目录集合 / Set of session directories currently being merged
    pub merging_dirs: RwLock<HashSet<PathBuf>>,
    /// 等待合并的会话目录集合 / Set of session directories waiting to merge
    pub waiting_merge_dirs: RwLock<HashSet<PathBuf>>,
}

struct RecordingTaskGuard(Arc<RecorderManager>);
impl Drop for RecordingTaskGuard {
    fn drop(&mut self) { self.0.pending_tasks.fetch_sub(1, Ordering::SeqCst); }
}

impl RecorderManager {
    /// Reject new sessions, signal all downloads, and wait for merges and post-processing.
    pub async fn shutdown(self: &Arc<Self>) {
        self.shutting_down.store(true, Ordering::SeqCst);
        loop {
            let names: Vec<String> = self.sessions.read().keys().cloned().collect();
            let mut stops = tokio::task::JoinSet::new();
            for name in names {
                let manager = self.clone();
                stops.spawn(async move { let _ = manager.stop_recording(&name).await; });
            }
            while stops.join_next().await.is_some() {}
            if self.pending_tasks.load(Ordering::SeqCst) == 0 { break; }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// 创建新的录制管理器实例。
    /// Create a new recorder manager instance.
    pub fn new(state: Arc<AppState>) -> Arc<Self> {
        Arc::new(Self {
            highlights: Default::default(),
            shows: Default::default(),
            show_deadlines: Default::default(),
            lifecycle: Default::default(),
            task_batch: Default::default(),
            shutting_down: AtomicBool::new(false),
            archive_ready: AtomicBool::new(true),
            pending_tasks: AtomicUsize::new(0),
            state,
            sessions: RwLock::new(HashMap::new()),
            naturally_stopped: RwLock::new(HashSet::new()),
            manually_stopping: RwLock::new(HashSet::new()),
            preferred_tld_by_node: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            merging_dirs: RwLock::new(HashSet::new()),
            waiting_merge_dirs: RwLock::new(HashSet::new()),
        })
    }

    pub fn tasks_paused(&self) -> bool {
        self.highlights.paused()
    }

    pub async fn pause_tasks(self: &Arc<Self>) {
        let _lifecycle = self.lifecycle.lock().await;
        self.pause_tasks_locked().await;
    }

    async fn pause_tasks_locked(self: &Arc<Self>) {
        {
            let mut batches = self.task_batch.lock();
            self.highlights.set_paused(true);
            let batch = batches.get_or_insert_with(TaskBatch::default);
            batch.rooms.extend(self.sessions.read().keys().cloned());
            batch.rooms.sort();
            batch.rooms.dedup();
            for task in self.state.pp_tasks.read().values()
                .filter(|task| matches!(task.status.as_str(), "waiting" | "running"))
            {
                self.state.pp_task_cancel(&task.path);
                batch.postprocess.insert(PathBuf::from(&task.path));
            }
        }
        let rooms: Vec<_> = self.sessions.read().keys().cloned().collect();
        let mut stops = tokio::task::JoinSet::new();
        for room in rooms {
            let manager = self.clone();
            stops.spawn(async move { let _ = manager.stop_session(&room).await; });
        }
        while stops.join_next().await.is_some() {}
        // A capture's last merge is required to save its already recorded media.
        // Other in-progress recording merges use the same safe completion path.
        while !self.highlights.is_idle()
            || self.pending_tasks.load(Ordering::SeqCst) > 0
            || self.state.pp_tasks.read().values().any(|task|
                matches!(task.status.as_str(), "waiting" | "running"))
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    pub async fn restart_tasks(
        self: &Arc<Self>, emitter: &Arc<dyn Emitter>,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let _lifecycle = self.lifecycle.lock().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err("Application is shutting down".into());
        }
        self.pause_tasks_locked().await;
        let batch = {
            let mut batch = self.task_batch.lock();
            self.highlights.set_paused(false);
            batch.take().unwrap_or_default()
        };
        let output = PathBuf::from(self.state.get_settings().output_dir);
        let (jobs, mut errors) = self.highlights.restart_cancelled(&output, emitter);
        for job in jobs {
            let room = job.show_archive.as_ref().map(|archive| archive.room.clone())
                .or_else(|| job.day.as_ref().map(|day| day.room.clone()));
            let broadcast = room.map(|room| (room, job.covered_seconds()));
            self.spawn_highlights(output.clone(), job, broadcast, emitter.clone());
        }
        for path in batch.postprocess {
            if let Err(error) = self.queue_postprocess(path, emitter.clone(), false) {
                errors.push(error.to_string());
            }
        }
        Ok((batch.rooms, errors))
    }

    pub fn queue_postprocess(
        &self, path: PathBuf, emitter: Arc<dyn Emitter>, defer_if_paused: bool,
    ) -> Result<()> {
        let pipeline = self.state.get_pipeline();
        if pipeline.nodes.is_empty() {
            return Err("后处理流水线为空".into());
        }
        let root = PathBuf::from(self.state.get_settings().output_dir);
        let path = crate::commands::recording_cmd::completed_recording_path(&root, &path)?;
        let mut batch = self.task_batch.lock();
        if let Some(batch) = batch.as_mut() {
            if defer_if_paused {
                batch.postprocess.insert(path);
                return Ok(());
            }
            return Err("任务已全部停止，请先重启任务。".into());
        }
        let key = path.to_string_lossy();
        if self.state.pp_tasks.read().get(key.as_ref()).is_some_and(|task|
            matches!(task.status.as_str(), "waiting" | "running"))
        {
            return Ok(());
        }
        self.state.pp_task_enqueue(&key);
        crate::recording::meta::set_status(&path, "pp_waiting");
        emitter.emit("postprocess-waiting", &serde_json::json!({ "path": key }));
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || {
            crate::commands::postprocess_cmd::run_postprocess_for_path_inner(&path, &pipeline, &emitter, &state);
        });
        Ok(())
    }

    /// 判断指定主播是否正在录制。
    /// Check if a specific streamer is currently being recorded.
    pub fn is_recording(&self, username: &str) -> bool {
        self.sessions.read().contains_key(username)
    }

    /// A read-only snapshot with recent media proof, valid only during this capture.
    pub(crate) fn active_preview_source(&self, username: &str) -> Option<(String, Option<String>)> {
        let sessions = self.sessions.read();
        let session = sessions.get(username)?;
        if session.preview_blocked || session.reported_offline.load(Ordering::SeqCst) {
            return None;
        }
        let source = session.preview_source.as_ref()?;
        (source.verified_at.elapsed() <= std::time::Duration::from_secs(30))
            .then(|| (source.playlist.clone(), source.audio_playlist.clone()))
    }

    pub(crate) fn invalidate_preview_source(&self, username: &str) {
        if let Some(session) = self.sessions.write().get_mut(username) {
            session.preview_blocked = true;
            session.preview_source = None;
        }
    }

    fn note_preview_source(&self, username: &str, playlist: &str, audio: &Option<String>) {
        if let Some(session) = self.sessions.write().get_mut(username)
            && !session.preview_blocked && !session.reported_offline.load(Ordering::SeqCst)
        {
            session.preview_source = Some(VerifiedLiveSource {
                playlist: playlist.to_owned(),
                audio_playlist: audio.clone(),
                verified_at: std::time::Instant::now(),
            });
        }
    }

    pub(crate) fn last_recorded_stream_end(&self, room: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        let output = PathBuf::from(self.state.get_settings().output_dir);
        self.shows.last_confirmed_end(&output, room).ok().flatten()
    }

    pub fn observe_show(self: &Arc<Self>, room: &str, online: Option<bool>, emitter: &Arc<dyn Emitter>) {
        let output = PathBuf::from(self.state.get_settings().output_dir);
        if let Some(online) = online
            && let Err(error) = self.shows.observe(&output, room, online, chrono::Utc::now().timestamp())
        {
            tracing::warn!("Could not update broadcast state for {room}: {error}");
        }
        if online == Some(false) {
            if let Some(session) = self.sessions.read().get(room) {
                session.reported_offline.store(true, Ordering::SeqCst);
                let _ = session.stop_tx.try_send(());
            }
            self.arm_show_deadline(&output, room, emitter);
        }
        self.schedule_show(&output, room, emitter);
    }

    fn arm_show_deadline(self: &Arc<Self>, output: &std::path::Path, room: &str, emitter: &Arc<dyn Emitter>) {
        let Ok(Some(deadline)) = self.shows.deadline(output, room) else { return };
        let key = (output.to_owned(), room.to_owned());
        if self.show_deadlines.lock().insert(key.clone(), deadline) == Some(deadline) { return; }
        let manager = Arc::downgrade(self);
        let emitter = emitter.clone();
        tokio::spawn(async move {
            let remaining = deadline.saturating_sub(chrono::Utc::now().timestamp()).max(0) as u64;
            tokio::time::sleep(std::time::Duration::from_secs(remaining)).await;
            let Some(manager) = manager.upgrade() else { return };
            {
                let mut deadlines = manager.show_deadlines.lock();
                if deadlines.get(&key) != Some(&deadline) { return; }
                deadlines.remove(&key);
            }
            let (output, room) = key;
            let now = chrono::Utc::now().timestamp();
            if let Err(error) = manager.shows.seal_elapsed(&output, &room, now) {
                tracing::warn!("Could not close broadcast for {room}: {error}");
            }
            manager.schedule_show(&output, &room, &emitter);
        });
    }

    pub fn begin_archive_migration(&self) {
        self.archive_ready.store(false, Ordering::SeqCst);
    }

    pub fn migrate_highlight_exports(&self, emitter: &Arc<dyn Emitter>) {
        let output = PathBuf::from(self.state.get_settings().output_dir);
        match super::archive::migrate(&output, &self.state) {
            Ok(skipped) => emitter.emit("archive-migration", &skipped),
            Err(error) => {
                tracing::warn!("Recording archive migration: {error}");
                emitter.emit("archive-migration", &vec![error.to_string()]);
            }
        }
        self.highlights.clean_completed_archives(&output);
        self.archive_ready.store(true, Ordering::SeqCst);
    }

    pub fn refresh_archive_days(self: &Arc<Self>, emitter: &Arc<dyn Emitter>) {
        use super::archive;
        let settings = self.state.get_settings();
        if !settings.auto_highlights { return; }
        let output = PathBuf::from(settings.output_dir);
        let mut days = self.highlights.legacy_days(&output);
        for room in archive::entries(&output) {
            for directory in archive::entries(&room) {
                if let Some(day) = archive::Day::from_path(&output, &directory.join("recording")) {
                    days.insert(day);
                }
            }
        }
        let mut days: Vec<_> = days.into_iter().collect();
        days.sort_by(|a, b| b.date.cmp(&a.date).then(a.room.cmp(&b.room)));
        for day in days {
            if let Err(error) = self.queue_archive_day(&output, &day, false, emitter) {
                tracing::warn!("Could not queue archive {} {}: {error}", day.room, day.date);
            }
        }
    }

    fn queue_archive_day(
        self: &Arc<Self>, output: &std::path::Path, day: &super::archive::Day,
        force: bool, emitter: &Arc<dyn Emitter>,
    ) -> Result<()> {
        if self.shutting_down.load(Ordering::SeqCst) { return Err("Application is shutting down".into()); }
        if let Some(job) = self.highlights.enqueue_day(output, day, force, emitter)? {
            self.spawn_highlights(output.to_path_buf(), job, Some((day.room.clone(), 0.0)), emitter.clone());
        }
        Ok(())
    }

    pub fn refresh_highlights(self: &Arc<Self>, emitter: &Arc<dyn Emitter>) {
        let output = PathBuf::from(self.state.get_settings().output_dir);
        if self.state.get_settings().auto_highlights {
            for job in self.highlights.recoverable_broadcasts(&output) {
                if job.phase != "cancelled"
                    && let (Some(archive), Some(session)) = (&job.show_archive, &job.session_id)
                {
                    let ready = super::show_archive::transaction(&output, &job.id).join("ready.json").is_file();
                    if ready || job.sources.iter().all(|path| path.is_file()) {
                        if let Err(error) = self.queue_broadcast(&output, &archive.room, session,
                            job.sources.clone(), job.covered_seconds(), true, ready, emitter)
                        {
                            tracing::warn!("Could not resume show archive for {}: {error}", archive.room);
                        }
                    }
                }
            }
        }
        for room in self.state.get_streamers() {
            self.arm_show_deadline(&output, &room.username, emitter);
            self.schedule_show(&output, &room.username, emitter);
        }
    }

    fn queue_broadcast(
        self: &Arc<Self>, output: &std::path::Path, room: &str, session: &str, sources: Vec<PathBuf>,
        seconds: f64, finalized: bool, force: bool, emitter: &Arc<dyn Emitter>,
    ) -> Result<()> {
        if self.shutting_down.load(Ordering::SeqCst) { return Err("Application is shutting down".into()); }
        if let Some(job) = self.highlights.enqueue_broadcast(output, room, session, sources,
            seconds, finalized, force, emitter)?
        {
            self.spawn_highlights(output.to_path_buf(), job, Some((room.into(), seconds)), emitter.clone());
        }
        Ok(())
    }

    fn schedule_show(self: &Arc<Self>, output: &std::path::Path, room: &str, emitter: &Arc<dyn Emitter>) {
        if !self.archive_ready.load(Ordering::SeqCst)
            || self.shutting_down.load(Ordering::SeqCst) || !self.state.get_settings().auto_highlights {
            return;
        }
        let shows = match self.shows.list(output, room) {
            Ok(shows) => shows,
            Err(error) => { tracing::warn!("Could not read broadcasts for {room}: {error}"); return; }
        };
        let mut dates = HashSet::new();
        for show in shows {
            let (paths, seconds, ready) = show.available(output, usize::MAX);
            if show.per_show_archive {
                let finalizing = show.all_parts_ready(&paths);
                let previous = self.highlights.broadcast_job(output, &show.id);
                let checkpoint = previous.as_ref().map_or(0.0, |job| job.covered_seconds());
                let offline_update = ready && show.offline_checkpoint().is_some()
                    && previous.as_ref().is_none_or(|job| job.sources != paths);
                let resuming = previous.as_ref().is_some_and(|job| {
                    super::show_archive::transaction(output, &job.id).join("ready.json").is_file()
                });
                let due = finalizing || !show.sealed && (seconds >= checkpoint + CHECKPOINT || offline_update);
                if (!paths.is_empty() && due) || resuming {
                    if let Err(error) = self.queue_broadcast(output, room, &show.id, paths, seconds, finalizing || resuming, false, emitter) {
                        tracing::warn!("Could not queue show archive for {room}: {error}");
                    }
                }
                continue;
            }
            if paths.is_empty() || !(seconds >= CHECKPOINT || ready && show.offline_checkpoint().is_some()) {
                continue;
            }
            if let Some(date) = super::archive::session_time(&show.id).and_then(super::archive::local_date) {
                dates.insert(date);
            }
        }
        for date in dates {
            if let Some(day) = super::archive::Day::new(room, date)
                && let Err(error) = self.queue_archive_day(output, &day, false, emitter)
            {
                tracing::warn!("Could not queue archive for {room}: {error}");
            }
        }
    }

    pub fn list_highlights(&self) -> Vec<highlights::Job> {
        self.highlights.list(std::path::Path::new(&self.state.get_settings().output_dir))
    }

    pub fn generate_highlights(
        self: &Arc<Self>, paths: Vec<PathBuf>, emitter: Arc<dyn Emitter>,
    ) -> Result<()> {
        let output = PathBuf::from(self.state.get_settings().output_dir);
        if !self.archive_ready.load(Ordering::SeqCst) { return Err("请等待录像归档完成。".into()); }
        if self.tasks_paused() { return Err("任务已全部停止，请先重启任务。".into()); }
        let sources = highlights::validate_sources(&output, paths)?;
        let root = output.canonicalize()?;
        let source = &sources[0];
        let timeline = Timeline::from_video(source);
        if let Some(timeline) = timeline.as_ref().filter(|t| t.per_show_archive) {
            let previous = self.highlights.broadcast_job(&root, &timeline.session);
            if let Some(archive) = previous.as_ref().and_then(|job| job.show_archive.as_ref()) {
                if previous.as_ref().is_some_and(|job| job.recording_output.as_ref() == Some(source))
                    || archive.room_exports().is_ok_and(|paths| &paths.recording == source)
                {
                    return self.queue_broadcast(&root, &archive.room, &timeline.session, sources, 0.0, true, true, &emitter);
                }
            }
            let day = super::archive::Day::from_path(&root, source).ok_or("直播录像日期缺失")?;
            let show = self.shows.list(&root, &day.room)?.into_iter().find(|show| show.id == timeline.session)
                .ok_or("未找到直播场次")?;
            let (parts, seconds, _) = show.available(&root, usize::MAX);
            let finalizing = show.all_parts_ready(&parts);
            if parts.is_empty() { return Err("没有已完成的原分卷".into()); }
            return self.queue_broadcast(&root, &day.room, &timeline.session, parts, seconds, finalizing, true, &emitter);
        }
        if let Some(day) = super::archive::known_day(&root, source, timeline.as_ref().map(|t| t.session.as_str()))
            && super::archive::Day::from_path(&root, source).is_some()
        {
            return self.queue_archive_day(&root, &day, true, &emitter);
        }
        self.enqueue_highlights(output, sources, emitter)
    }

    pub async fn regenerate_show(
        self: &Arc<Self>, source: PathBuf, emitter: Arc<dyn Emitter>,
    ) -> Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        self.generate_highlights(vec![source], emitter)
    }

    pub async fn retry_merge(
        self: &Arc<Self>, path: &std::path::Path, emitter: Arc<dyn Emitter>,
    ) -> Result<()> {
        let lifecycle = self.lifecycle.lock().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err("Application is shutting down".into());
        }
        let output = PathBuf::from(self.state.get_settings().output_dir);
        if self.tasks_paused() { return Err("任务已全部停止，请先重启任务。".into()); }
        let directory = path.with_extension("");
        if !directory.canonicalize()?.starts_with(output.canonicalize()?) || !directory.is_dir()
            || directory.file_name() != path.file_stem()
            || !crate::recording::meta::read_meta(path).is_some_and(|meta| meta.status == "merge_error")
        {
            return Err("没有可重试的录像分片。".into());
        }
        let room = super::archive::Day::from_path(&output, path).map(|day| day.room)
            .or_else(|| directory.parent()?.file_name()?.to_str().map(str::to_owned))
            .ok_or("Missing recording room")?;
        if self.is_file_locked(&directory)
            || self.merging_dirs.read().contains(&directory)
            || !self.waiting_merge_dirs.write().insert(directory.clone())
        {
            return Err("录像仍在录制或合并。".into());
        }
        self.pending_tasks.fetch_add(1, Ordering::SeqCst);
        let manager = self.clone();
        let task = tokio::spawn(async move {
            let _guard = RecordingTaskGuard(manager.clone());
            let merged = manager.finish_file(room.clone(), directory, emitter.clone(), None).await?;
            let path = merged.ok_or("没有成功合并的分片。")?;
            manager.schedule_show(&output, &room, &emitter);
            manager.process_completed(vec![path], emitter).await;
            Ok(())
        });
        drop(lifecycle);
        task.await.map_err(|error| AppError::Other(error.to_string()))?
    }

    fn enqueue_highlights(
        self: &Arc<Self>, output: PathBuf, sources: Vec<PathBuf>, emitter: Arc<dyn Emitter>,
    ) -> Result<()> {
        if let Some(job) = self.highlights.enqueue(&output, sources, &emitter)? {
            self.spawn_highlights(output, job, None, emitter);
        }
        Ok(())
    }

    fn spawn_highlights(
        self: &Arc<Self>, output: PathBuf, job: highlights::Job,
        broadcast: Option<(String, f64)>, emitter: Arc<dyn Emitter>,
    ) {
        let manager = self.clone();
        self.pending_tasks.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(async move {
            let _guard = RecordingTaskGuard(manager.clone());
            let seconds = broadcast.as_ref().map(|(_, seconds)| *seconds);
            manager.highlights.run_with_state(&output, job, seconds, &emitter, Some(&manager.state)).await;
            if let Some((room, _)) = broadcast {
                manager.schedule_show(&output, &room, &emitter);
            }
        });
    }

    /// 获取 CDN TLD 缓存的共享引用（供 StreamApi 使用）。
    /// Get a shared reference to the CDN TLD cache (for use by StreamApi).
    pub fn cdn_tld_cache(&self) -> Arc<parking_lot::Mutex<HashMap<String, String>>> {
        Arc::clone(&self.preferred_tld_by_node)
    }

    /// 获取当前应用设置。
    /// Get the current application settings.
    pub fn get_settings(&self) -> crate::config::settings::Settings {
        self.state.get_settings()
    }

    /// 判断指定路径是否被某个活跃录制会话锁定（路径在会话目录下）。
    /// Check if a path is locked by an active recording session (path is under a session directory).
    pub fn is_file_locked(&self, path: &std::path::Path) -> bool {
        self.sessions
            .read()
            .values()
            .any(|s| path.starts_with(&s.dir_path))
    }

    /// 获取所有活跃录制会话的目录路径和开始时间列表。
    /// Get a list of all active recording session directory paths and start times.
    pub fn get_active_sessions(&self) -> Vec<(PathBuf, chrono::DateTime<chrono::Utc>)> {
        self.sessions
            .read()
            .values()
            .map(|s| (s.dir_path.clone(), s.started_at))
            .collect()
    }

    /// 返回当前活跃录制会话数量。
    /// Return the number of currently active recording sessions.
    pub fn active_count(&self) -> usize {
        self.sessions.read().len()
    }

    /// 启动录制（通用版本，接受任意 emitter）。
    /// 创建会话目录，启动异步录制循环，录制完成后自动合并分片并触发后处理。
    ///
    /// Start recording (generic version, accepts any emitter).
    /// Creates the session directory, starts the async recording loop,
    /// and automatically merges segments and triggers post-processing after completion.
    ///
    /// # 返回值 / Returns
    /// 录制会话目录路径 / Recording session directory path
    pub async fn start_recording_with_emitter(
        self: &Arc<Self>,
        username: &str,
        playlist_url: &str,
        emitter: Arc<dyn Emitter>,
    ) -> Result<String> {
        self.start_recording_with_audio(username,playlist_url,None,emitter).await
    }

    pub async fn start_recording_with_audio(
        self: &Arc<Self>, username: &str, playlist_url: &str,
        audio_playlist_url: Option<String>, emitter: Arc<dyn Emitter>,
    ) -> Result<String> {
        let _lifecycle = self.lifecycle.lock().await;
        self.start_session(username, Continuation {
            playlist_url: playlist_url.to_owned(), audio_playlist_url,
            downloaded_sequences: HashSet::new(),
        }, emitter)
    }

    pub async fn start_automatic(
        self: &Arc<Self>, username: &str, playlist_url: &str,
        audio_playlist_url: Option<String>, emitter: Arc<dyn Emitter>,
    ) -> Result<String> {
        let _lifecycle = self.lifecycle.lock().await;
        let data = self.state.data.read();
        let enabled = data.settings.auto_record
            && data.streamers.iter().any(|room| room.username == username && room.auto_record);
        drop(data);
        if !enabled {
            return Err("Automatic recording is disabled for this room".into());
        }
        self.start_session(username, Continuation {
            playlist_url: playlist_url.to_owned(), audio_playlist_url,
            downloaded_sequences: HashSet::new(),
        }, emitter)
    }

    pub async fn untrack_room(&self, username: &str) -> Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        self.state.remove_streamer(username)?;
        if let Err(error) = self.stop_session(username).await
            && !matches!(error, AppError::NotRecording(_))
        {
            return Err(error);
        }
        Ok(())
    }

    pub async fn update_settings(&self, settings: crate::config::settings::Settings) -> Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        if settings.output_dir != self.state.get_settings().output_dir
            && self.pending_tasks.load(Ordering::SeqCst) > 0
        {
            return Err("请等录制、合并和精选任务完成后再更换录制目录。".into());
        }
        self.state.update_settings(settings)
    }

    fn start_session(
        self: &Arc<Self>, username: &str, mut source: Continuation, emitter: Arc<dyn Emitter>,
    ) -> Result<String> {
        if !self.archive_ready.load(Ordering::SeqCst) { return Err("请等待录像归档完成。".into()); }
        if self.tasks_paused() { return Err("任务已全部停止，请先重启任务。".into()); }
        let settings = self.state.get_settings();
        // Serialize admission with shutdown and duplicate starts.
        let mut sessions = self.sessions.write();
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(AppError::Other("Application is finalizing recordings".into()));
        }
        if sessions.contains_key(username) {
            return Err(AppError::AlreadyRecording(username.into()));
        }
        if settings.max_concurrent > 0 && sessions.len() >= settings.max_concurrent {
            return Err("Max concurrent recordings reached".into());
        }
        let now = chrono::Utc::now();
        let output_root = PathBuf::from(&settings.output_dir);
        let date = self.shows.open_date(&output_root, username, now.timestamp())?
            .unwrap_or_else(|| now.with_timezone(&chrono::Local).date_naive());
        let day = super::archive::Day::new(username, date).ok_or("Invalid recording room")?;
        let parent = day.directory(&output_root);
        let (naming, session_dir) = super::naming::PartName::first(&parent, username, now)?;
        let RegisteredPart { timeline, previous_seconds: prior_seconds, recent_segments } =
            self.shows.register(&output_root, username, &session_dir, None)?;
        timeline.save(&session_dir)?;

        let (stop_tx, stop_rx) = mpsc::channel(1);
        let (released_tx, released) = watch::channel(false);
        let reported_offline = Arc::new(AtomicBool::new(false));

        let session = RecordingSession {
            username: username.to_string(),
            dir_path: session_dir.clone(),
            started_at: now,
            stop_tx,
            released,
            reported_offline: reported_offline.clone(),
            naming: naming.clone(),
            preview_source: None,
            preview_blocked: false,
        };

        self.pending_tasks.fetch_add(1, Ordering::SeqCst);
        sessions.insert(username.to_string(), session);
        drop(sessions);

        emitter.emit(
            "recording-started",
            &serde_json::json!({
                "username": username,
                "dir_path": session_dir.to_string_lossy()
            }),
        );

        // 录制开始时立即为合并目标视频预创建 meta 文件，status = "recording"
        // Pre-create meta file for the merge target video when recording starts, status = "recording"
        {
            let stem = session_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown");
            let parent = session_dir.parent().unwrap_or(&session_dir);
            let target_path = parent.join(format!("{}.{}", stem, settings.merge_format));
            let meta = crate::recording::meta::VideoMeta {
                meta_version: crate::recording::meta::META_VERSION,
                status: "recording".to_string(),
                started_at: now.to_rfc3339(),
                group_started_at: Some(naming.group_started_at.to_rfc3339()),
                part_index: Some(naming.index),
                size_bytes: 0,
                video_duration_secs: None,
                pp_results: None,
                module_outputs: None,
            };
            crate::recording::meta::write_meta(&target_path, &meta);
        }

        let result_path = session_dir.to_string_lossy().to_string();
        let mut session_dir = session_dir;
        let manager = Arc::clone(self);
        let username = username.to_string();
        // merge_format 不在此处固化，合并时从 AppState 动态读取以支持录制中修改生效
        // merge_format is NOT captured here; read from AppState at merge time to support live changes

        tokio::spawn(async move {
            let _guard = RecordingTaskGuard(Arc::clone(&manager));
            let mut capture = Capture {
                timeline, merges: Vec::new(), previous_sequence: None, prior_seconds, recent_segments,
                output: output_root.clone(), next_checkpoint: ((prior_seconds / CHECKPOINT).floor() + 1.0) * CHECKPOINT,
            };
            manager.schedule_show(&output_root, &username, &emitter);
            if let Err(e) = manager.recording_loop(
                &username, &mut source, &mut session_dir, stop_rx, &mut capture, emitter.clone()
            ).await {
                tracing::error!("Recording error → {}: {}", username, e);
            }

            let record_duration_secs = manager.sessions.read().get(&username).map(|s| {
                chrono::Utc::now()
                    .signed_duration_since(s.started_at)
                    .num_seconds()
                    .max(0) as u64
            });

            manager.waiting_merge_dirs.write().insert(session_dir.clone());
            {
                let mut sessions = manager.sessions.write();
                if !manager.manually_stopping.write().remove(&username) {
                    manager.naturally_stopped.write().insert(username.clone());
                }
                if reported_offline.load(Ordering::SeqCst)
                    && let Err(error) = manager.shows.finish_offline_capture(&output_root, &username, &capture.timeline)
                {
                    tracing::warn!("Could not save the offline capture boundary for {username}: {error}");
                }
                if let Err(error) = manager.shows.discard_empty_tail(&output_root, &username, &session_dir, &capture.timeline) {
                    tracing::warn!("Could not release empty broadcast tail for {username}: {error}");
                }
                sessions.remove(&username);
            }
            released_tx.send_replace(true);

            let last = manager.finish_file(
                username.clone(), session_dir, emitter.clone(), record_duration_secs
            ).await;
            let mut sources = Vec::new();
            for merge in capture.merges {
                if let Ok(Ok(Some(path))) = merge.await { sources.push(path); }
            }
            match last {
                Ok(Some(path)) => sources.push(path),
                Ok(None) => {}
                Err(error) => tracing::error!("{error}"),
            }
            manager.schedule_show(&output_root, &username, &emitter);
            manager.process_completed(sources, emitter).await;
        });

        Ok(result_path)
    }

    /// Merge a completed file without interrupting the ongoing download session.
    async fn finish_file(
        self: &Arc<Self>,
        username: String,
        session_dir: PathBuf,
        emitter: Arc<dyn Emitter>,
        record_duration_secs: Option<u64>,
    ) -> Result<Option<PathBuf>> {
        let manager = self;
        // 录制结束时读取最新的 merge_format，确保设置变更能在本次合并中生效
        // Read the latest merge_format when recording ends so any in-flight setting change takes effect
        let merge_format = manager.state.get_settings().merge_format.clone();

        let session_dir_clone = session_dir.clone();
        let username_clone = username.clone();
        let merge_format_clone = merge_format.clone();
        let state_clone = Arc::clone(&manager.state);
        let emitter_clone = Arc::clone(&emitter);
        let manager_clone = Arc::clone(manager);

        emitter.emit(
            "recording-merge-waiting",
            &serde_json::json!({
                "username": username,
                "session_dir": session_dir.to_string_lossy(),
                "merge_format": merge_format,
            }),
        );

        manager
            .waiting_merge_dirs
            .write()
            .insert(session_dir.clone());

        // 确保合并目标视频的 meta 文件存在，并更新 status = "merging_waiting"
        // Ensure meta file exists and update status = "merging_waiting"
        {
            let settings = manager.state.get_settings();
            let parent = session_dir.parent().unwrap_or(&session_dir);
            let stem = session_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown");
            let target_path = parent.join(format!("{}.{}", stem, settings.merge_format));
            let started_at = crate::commands::recording_cmd::parse_timestamp_from_stem_pub(stem)
                .unwrap_or_else(|| {
                    let local: chrono::DateTime<chrono::Local> = chrono::Utc::now().into();
                    local.to_rfc3339()
                });
            crate::recording::meta::ensure_meta(&target_path, &started_at);
            crate::recording::meta::set_status(&target_path, "merging_waiting");
        }

        if let Some(timeline) = Timeline::for_directory(&session_dir)
            && let Err(error) = timeline.attach(&session_dir, &merge_format)
        {
            tracing::warn!("Could not attach recording timeline: {error}");
        }
        let video_duration_secs = tokio::task::spawn_blocking(move || {
            let _startup_guard = state_clone
                .startup_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            manager_clone
                .waiting_merge_dirs
                .write()
                .remove(&session_dir_clone);
            manager_clone
                .merging_dirs
                .write()
                .insert(session_dir_clone.clone());

            emitter_clone.emit(
                "recording-merging",
                &serde_json::json!({
                    "username": username_clone,
                    "session_dir": session_dir_clone.to_string_lossy(),
                    "merge_format": merge_format_clone,
                }),
            );

            // 更新 meta status = "merging" / Update meta status = "merging"
            {
                let parent = session_dir_clone.parent().unwrap_or(&session_dir_clone);
                let stem = session_dir_clone
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown");
                let target_path = parent.join(format!("{}.{}", stem, merge_format_clone));
                crate::recording::meta::set_status(&target_path, "merging");
            }

            let session_dir_str = session_dir_clone.to_string_lossy().to_string();
            let duration = merge_segments(
                &session_dir_clone,
                &username_clone,
                &merge_format_clone,
                &emitter_clone,
                &session_dir_str,
            );

            manager_clone
                .merging_dirs
                .write()
                .remove(&session_dir_clone);

            let parent = session_dir_clone.parent().unwrap_or(&session_dir_clone);
            let stem = session_dir_clone
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown");
            let merged_path = parent.join(format!("{}.{}", stem, merge_format_clone));

            if duration.is_some() {
                if let Err(error) = highlights::protect_source(&merged_path) {
                    tracing::warn!("Could not protect captured source: {error}");
                }
                crate::recording::meta::set_status(&merged_path, "finish");
            } else {
                // Keep downloaded segments after a failed merge so the next launch can recover.
                let has_segments = fs::read_dir(&session_dir_clone).ok().is_some_and(|entries|
                    entries.flatten().any(|entry| entry.path().extension().is_some_and(|ext| ext == "ts")));
                if has_segments {
                    crate::recording::meta::set_status(&merged_path, "merge_error");
                    tracing::error!("Merge failed; preserved segments in {:?}", session_dir_clone);
                } else {
                    crate::recording::meta::delete_meta(&merged_path);
                    let _ = fs::remove_dir_all(&session_dir_clone);
                }
            }

            duration
        })
        .await
        .unwrap_or(None);

        let merged_video_path = {
            let parent = session_dir.parent().unwrap_or(&session_dir);
            let stem = session_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown");
            parent
                .join(format!("{}.{}", stem, merge_format))
                .to_string_lossy()
                .to_string()
        };
        emitter.emit(
            "recording-stopped",
            &serde_json::json!({
                "username": username,
                "session_dir": session_dir.to_string_lossy(),
                "video_path": merged_video_path,
                "record_duration_secs": record_duration_secs,
                "video_duration_secs": video_duration_secs,
                "is_recording": manager.is_recording(&username),
            }),
        );
        if video_duration_secs.is_none() && session_dir.exists() {
            return Err(format!("Recording merge failed: {}", session_dir.display()).into());
        }
        Ok(video_duration_secs.map(|_| PathBuf::from(merged_video_path)))
    }

    async fn process_completed(
        &self, sources: Vec<PathBuf>, emitter: Arc<dyn Emitter>,
    ) {
        if self.state.get_pipeline().nodes.is_empty() { return; }
        for path in sources {
            if let Err(error) = highlights::protect_source(&path)
                .and_then(|()| self.queue_postprocess(path.clone(), emitter.clone(), true))
            {
                tracing::warn!("Could not enqueue post-processing for {}: {error}", path.display());
            }
        }
    }

    /// Rotate only between complete HLS segments, keeping the download history intact.
    async fn rotate_file(
        self: &Arc<Self>,
        username: &str,
        session_dir: &mut PathBuf,
        emitter: &Arc<dyn Emitter>,
        capture: &mut Capture,
    ) -> Result<()> {
        let parent = session_dir.parent().unwrap_or(session_dir);
        let now = chrono::Utc::now();
        let previous_naming = self.sessions.read().get(username)
            .ok_or_else(|| AppError::NotRecording(username.into()))?.naming.clone();
        let (naming, next_dir) = previous_naming.next(parent, username, now)?;
        let format = self.state.get_settings().merge_format;
        let target = parent.join(format!(
            "{}.{}",
            next_dir.file_name().unwrap().to_string_lossy(),
            format
        ));
        crate::recording::meta::ensure_meta(&target, &now.to_rfc3339());
        if let Some(mut meta) = crate::recording::meta::read_meta(&target) {
            meta.group_started_at = Some(naming.group_started_at.to_rfc3339());
            meta.part_index = Some(naming.index);
            crate::recording::meta::write_meta(&target, &meta);
        }
        crate::recording::meta::set_status(&target, "recording");
        let registered = self.shows.register(&capture.output, username, &next_dir, Some(&capture.timeline))?;
        registered.timeline.save(&next_dir)?;
        capture.timeline = registered.timeline;
        capture.prior_seconds = registered.previous_seconds;
        let previous = std::mem::replace(session_dir, next_dir);
        // Lock the completed directory before releasing its active-session protection.
        self.waiting_merge_dirs.write().insert(previous.clone());
        let duration = self.sessions.write().get_mut(username).map(|session| {
            let elapsed = now
                .signed_duration_since(session.started_at)
                .num_seconds()
                .max(0) as u64;
            session.dir_path = session_dir.clone();
            session.started_at = now;
            session.naming = naming;
            elapsed
        });
        emitter.emit(
            "recording-started",
            &serde_json::json!({
                "username": username,
                "dir_path": session_dir.to_string_lossy(),
            }),
        );
        let manager = Arc::clone(self);
        let username = username.to_string();
        let emitter = Arc::clone(emitter);
        self.pending_tasks.fetch_add(1, Ordering::SeqCst);
        let output = capture.output.clone();
        capture.merges.push(tokio::spawn(async move {
            let _guard = RecordingTaskGuard(Arc::clone(&manager));
            let result = manager.finish_file(username.clone(), previous, emitter.clone(), duration).await;
            manager.schedule_show(&output, &username, &emitter);
            result
        }));
        Ok(())
    }

    /// 手动停止录制（标记为手动停止，防止自动重录）。
    /// Manually stop recording (marks as manually stopped to prevent auto-restart).
    pub async fn stop_recording(self: &Arc<Self>, username: &str) -> Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        self.stop_session(username).await.map(|_| ())
    }

    async fn stop_session(&self, username: &str) -> Result<RecordingSession> {
        let mut session = {
            let mut sessions = self.sessions.write();
            let session = sessions.get_mut(username)
                .ok_or_else(|| AppError::NotRecording(username.to_string()))?;
            session.preview_blocked = true;
            let session = session.clone();
            self.manually_stopping.write().insert(username.to_string());
            session
        };
        let _ = session.stop_tx.try_send(());
        session.released.wait_for(|released| *released).await
            .map_err(|_| AppError::Other("Recording ended without releasing its session".into()))?;
        Ok(session)
    }

    /// 自动停止录制（不标记为手动停止，允许自动重录）。
    /// Automatically stop recording (not marked as manually stopped, allows auto-restart).
    pub async fn stop_recording_auto(self: &Arc<Self>, username: &str) -> Result<()> {
        let session = {
            let mut sessions = self.sessions.write();
            let session = sessions.get_mut(username)
                .ok_or_else(|| AppError::NotRecording(username.to_string()))?;
            session.preview_blocked = true;
            session.clone()
        };
        let _ = session.stop_tx.send(()).await;
        Ok(())
    }

    /// 录制主循环：持续拉取 HLS 播放列表、下载新分片、转换为 TS 格式并写入会话目录。
    /// 代理设置和 Mouflon 密钥在每次循环迭代时动态读取，变更后立即生效。
    ///
    /// Recording main loop: continuously fetches HLS playlists, downloads new segments,
    /// converts to TS format, and writes to the session directory.
    /// Proxy settings and Mouflon keys are read dynamically each iteration and take effect immediately.
    #[allow(clippy::too_many_arguments)]
    async fn recording_loop(
        self: &Arc<Self>,
        username: &str,
        source: &mut Continuation,
        session_dir: &mut PathBuf,
        mut stop_rx: mpsc::Receiver<()>,
        capture: &mut Capture,
        emitter: Arc<dyn Emitter>,
    ) -> Result<()> {
        // 初始设置快照，用于检测变更 / Initial settings snapshot for change detection
        let Continuation { playlist_url, audio_playlist_url, downloaded_sequences } = source;
        let mut last_settings = self.state.get_settings();
        let mut api = StreamApi::new(
            last_settings.api_proxy_url.as_deref(),
            last_settings.cdn_proxy_url.as_deref(),
            last_settings.sc_mirror_url.as_deref(),
            Arc::clone(&self.preferred_tld_by_node),
        )?
        .with_channel(username)
        .with_audio_playlist(playlist_url,audio_playlist_url.clone())
        .with_mouflon_keys(self.state.get_mouflon_keys())
        .with_resolution_selection(
            last_settings.preferred_resolution,
            &last_settings.resolution_preference,
        );
        let mut url_prefix = get_url_prefix(playlist_url);
        let mut mp4_header: Option<Vec<u8>> = None;
        let mut cached_init_url: Option<String> = None;
        let mut recorded_secs = 0.0;
        let mut retry_count = 0;
        let mut playlist_refresh_failures = 0;
        let mut consecutive_cdn_failures: usize = 0;
        let mut last_size_snapshot: Option<(u64, std::time::Instant)> = None;
        // 累计成功下载的分片数 / Total successfully downloaded segments
        let mut total_downloaded: u64 = 0;
        // 累计下载失败的分片数 / Total failed segment downloads
        let mut total_failed: u64 = 0;
        const MAX_RETRIES: u32 = 10;
        const MAX_PLAYLIST_REFRESH_FAILURES: u32 = 5;
        const CDN_FAILURE_REFRESH_THRESHOLD: usize = 3;

        tracing::info!("Started recording {} → {:?}", username, session_dir);

        loop {
            // 检测代理/密钥设置变更，变更时重建 api 实例使其立即生效
            // Detect proxy/key setting changes and rebuild api instance for immediate effect
            let current_settings = self.state.get_settings();
            let current_mouflon_keys = self.state.get_mouflon_keys();
            let proxy_changed = current_settings.api_proxy_url != last_settings.api_proxy_url
                || current_settings.cdn_proxy_url != last_settings.cdn_proxy_url
                || current_settings.sc_mirror_url != last_settings.sc_mirror_url;
            let resolution_changed = current_settings.preferred_resolution
                != last_settings.preferred_resolution
                || current_settings.resolution_preference != last_settings.resolution_preference;
            let keys_changed = current_mouflon_keys != *api.mouflon_keys();
            if proxy_changed || resolution_changed || keys_changed {
                match StreamApi::new(
                    current_settings.api_proxy_url.as_deref(),
                    current_settings.cdn_proxy_url.as_deref(),
                    current_settings.sc_mirror_url.as_deref(),
                    Arc::clone(&self.preferred_tld_by_node),
                ) {
                    Ok(new_api) => {
                        api = new_api
                            .with_channel(username)
                            .with_audio_playlist(playlist_url,audio_playlist_url.clone())
                            .with_mouflon_keys(current_mouflon_keys)
                            .with_resolution_selection(
                                current_settings.preferred_resolution,
                                &current_settings.resolution_preference,
                            );
                        tracing::info!(
                            "Recording {}: api client rebuilt due to settings change",
                            username
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Recording {}: failed to rebuild api client: {}",
                            username,
                            e
                        );
                    }
                }
                last_settings = current_settings.clone();
            }
            let mouflon_keys = api.mouflon_keys().clone();

            let mut wait_next_round = true;
            tokio::select! {
                _ = stop_rx.recv() => {
                    tracing::info!("Stop signal received → {}", username);
                    break;
                }
                result = self.fetch_segments(
                    &api,
                    playlist_url,
                    &url_prefix,
                    &mouflon_keys,
                    session_dir,
                    username,
                    downloaded_sequences,
                    &mut mp4_header,
                    &mut cached_init_url,
                    &mut recorded_secs,
                    capture,
                    &emitter,
                ) => {
                    match result {
                        Ok((n, cdn_fail)) => {
                            if cdn_fail > 0 {
                                consecutive_cdn_failures += cdn_fail;
                                total_failed += cdn_fail as u64;
                            }
                            if n > 0 {
                                self.note_preview_source(username, playlist_url, audio_playlist_url);
                                consecutive_cdn_failures = 0;
                                retry_count = 0;
                                total_downloaded += n as u64;
                                let size_bytes = dir_size_bytes(&*session_dir).unwrap_or(0);
                                let now = std::time::Instant::now();
                                let speed_bps = last_size_snapshot.map(|(prev_size, prev_time)| {
                                    let dt = now.duration_since(prev_time).as_secs_f64();
                                    let ds = size_bytes.saturating_sub(prev_size) as f64;
                                    if dt > 0.0 { ds / dt } else { 0.0 }
                                });
                                last_size_snapshot = Some((size_bytes, now));

                                // 计算对应的视频文件路径（合并目标），用于 meta 更新和前端匹配
                                // Compute the corresponding video file path (merge target) for meta update and frontend matching
                                let settings = self.state.get_settings();
                                let video_path = session_dir
                                    .parent()
                                    .unwrap_or(session_dir)
                                    .join(format!(
                                        "{}.{}",
                                        session_dir.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                                        settings.merge_format
                                    ));

                                // 将实时文件大小写入 meta JSON
                                // Write real-time file size to meta JSON
                                if let Some(mut meta) = crate::recording::meta::read_meta(&video_path)
                                    && meta.size_bytes != size_bytes
                                {
                                    meta.size_bytes = size_bytes;
                                    crate::recording::meta::write_meta(&video_path, &meta);
                                }

                                let mut payload = serde_json::json!({
                                    "path": video_path.to_string_lossy(),
                                    "segment_count": downloaded_sequences.len(),
                                    "size_bytes": size_bytes,
                                    "segments_downloaded": total_downloaded,
                                    "segments_failed": total_failed,
                                });
                                if let Some(spd) = speed_bps {
                                    payload["speed_bps"] = serde_json::json!(spd);
                                }
                                emitter.emit("recording-file-update", &payload);
                            } else {
                                retry_count += 1;
                            }
                            if consecutive_cdn_failures >= CDN_FAILURE_REFRESH_THRESHOLD {
                                tracing::error!(
                                    "Fetch error → {}: {} consecutive CDN failures, refreshing playlist",
                                    username, consecutive_cdn_failures
                                );
                                consecutive_cdn_failures = 0;
                                match api.get_stream_info(username, true).await {
                                    Ok(info) => {
                                        if info.confirmed_presence() == Some(false) {
                                            self.observe_show(username, Some(false), &emitter);
                                            break;
                                        }
                                        if let Some(new_url) = info.playlist_url {
                                            tracing::info!("Refreshed playlist URL → {}", username);
                                            url_prefix = get_url_prefix(&new_url);
                                            *audio_playlist_url = info.audio_playlist_url;
                                        api = api.with_audio_playlist(&new_url, audio_playlist_url.clone());
                                        *playlist_url = new_url;
                                            playlist_refresh_failures = 0;
                                            retry_count = 0;
                                            wait_next_round = false;
                                        } else if !info.is_recordable {
                                            tracing::warn!("Stream no longer recordable → {} (status: {}), stopping", username, info.status);
                                            break;
                                        } else {
                                            playlist_refresh_failures += 1;
                                        }
                                    }
                                    Err(refresh_err) => {
                                        tracing::error!("Playlist refresh failed → {}: {}", username, refresh_err);
                                        playlist_refresh_failures += 1;
                                    }
                                }
                                if playlist_refresh_failures >= MAX_PLAYLIST_REFRESH_FAILURES {
                                    tracing::warn!("Stream ended → {} (playlist refresh failed {} times)", username, playlist_refresh_failures);
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            tracing::error!("Fetch error → {}: {}, attempting playlist refresh", username, e);
                            consecutive_cdn_failures = 0;
                            match api.get_stream_info(username, true).await {
                                Ok(info) => {
                                    if info.confirmed_presence() == Some(false) {
                                        self.observe_show(username, Some(false), &emitter);
                                        break;
                                    }
                                    if let Some(new_url) = info.playlist_url {
                                        tracing::info!("Refreshed playlist URL → {}", username);
                                        url_prefix = get_url_prefix(&new_url);
                                        *audio_playlist_url = info.audio_playlist_url;
                                        api = api.with_audio_playlist(&new_url, audio_playlist_url.clone());
                                        *playlist_url = new_url;
                                        playlist_refresh_failures = 0;
                                        retry_count = 0;
                                        wait_next_round = false;
                                    } else if !info.is_recordable {
                                        tracing::warn!("Stream no longer recordable → {} (status: {}), stopping", username, info.status);
                                        break;
                                    } else {
                                        tracing::warn!("No playlist URL yet → {} (status: {}), retrying", username, info.status);
                                        playlist_refresh_failures += 1;
                                    }
                                }
                                Err(refresh_err) => {
                                    tracing::error!("Playlist refresh failed → {}: {}", username, refresh_err);
                                    playlist_refresh_failures += 1;
                                }
                            }
                            if playlist_refresh_failures >= MAX_PLAYLIST_REFRESH_FAILURES {
                                tracing::warn!("Stream ended → {} (playlist refresh failed {} times)", username, playlist_refresh_failures);
                                break;
                            }
                        }
                    }
                    if retry_count >= MAX_RETRIES {
                        tracing::warn!("Stream ended → {} (max retries)", username);
                        break;
                    }
                    if wait_next_round {
                        tokio::time::sleep(tokio::time::Duration::from_millis(1500)).await;
                    }
                }
            }
        }

        tracing::info!("Finished recording {} → {:?}", username, session_dir);
        Ok(())
    }

    /// 拉取一次播放列表并下载所有新分片。
    /// 返回 `(写入的分片数, CDN 失败的分片数)`。
    ///
    /// Fetch the playlist once and download all new segments.
    /// Returns `(number of segments written, number of CDN failures)`.
    #[allow(clippy::too_many_arguments)]
    async fn fetch_segments(
        self: &Arc<Self>,
        api: &StreamApi,
        playlist_url: &str,
        url_prefix: &str,
        mouflon_keys: &HashMap<String, String>,
        session_dir: &mut PathBuf,
        username: &str,
        downloaded_sequences: &mut HashSet<u32>,
        mp4_header: &mut Option<Vec<u8>>,
        cached_init_url: &mut Option<String>,
        recorded_secs: &mut f64,
        capture: &mut Capture,
        emitter: &Arc<dyn Emitter>,
    ) -> Result<(usize, usize)> {
        api.prefetch_audio(playlist_url).await?;
        let playlist = api.fetch_playlist(playlist_url).await?;
        let (segments, init_url) = parse_playlist(&playlist, url_prefix, mouflon_keys)?;
        let init_url_path = |u: &str| u.split('?').next().unwrap_or(u).to_string();
        let new_init_path = init_url.as_deref().map(init_url_path);
        let cached_init_path = cached_init_url.as_deref().map(init_url_path);
        if new_init_path.is_some()
            && new_init_path != cached_init_path
            && let Some(ref url) = init_url
        {
            match api.download_segment(url).await {
                Ok(data) => {
                    tracing::info!("Cached init segment → {} ({} bytes)", username, data.len());
                    *mp4_header = Some(data);
                    *cached_init_url = Some(url.clone());
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to download init segment: {}, skipping this round",
                        e
                    );
                    return Ok((0, 0));
                }
            }
        }

        let mut written = 0;
        let mut new_segments = 0;
        let mut cdn_failures = 0;

        for segment in segments {
            if downloaded_sequences.contains(&segment.sequence) {
                continue;
            }
            new_segments += 1;

            match api.download_segment(&segment.url).await {
                Ok(data) => {
                    if data.len() > 1000 {
                        let fingerprint = (segment.sequence, Sha256::digest(&data).into());
                        if capture.recent_segments.contains(&fingerprint) {
                            downloaded_sequences.insert(segment.sequence);
                            continue;
                        }
                        let limit = self.state.get_settings().max_recording_duration_secs;
                        if recording_limit_reached(*recorded_secs, limit) {
                            self.rotate_file(username, session_dir, emitter, capture).await?;
                            *recorded_secs = 0.0;
                        }
                        let ts_path = session_dir
                            .join(format!("{}_segment{:06}.ts", username, segment.sequence));

                        let fmp4: Vec<u8> = match mp4_header.as_deref() {
                            Some(h) => {
                                let mut v = Vec::with_capacity(h.len() + data.len());
                                v.extend_from_slice(h);
                                v.extend_from_slice(&data);
                                v
                            }
                            None => data,
                        };

                        let fmp4 = match api.prepare_av_segment(playlist_url, segment.sequence, fmp4).await {
                            Ok(data) => data,
                            Err(error) => {
                                tracing::warn!("Audio/video preparation failed → {}: {}", username, error);
                                cdn_failures += 1;
                                continue;
                            }
                        };
                        let pending_path = ts_path.with_extension("pending");
                        match convert_to_ts(fmp4, &pending_path).await {
                            Ok(_) => {
                                fs::rename(&pending_path, &ts_path)?;
                                let gap = segment.discontinuity || capture.previous_sequence
                                    .is_some_and(|prev| prev.wrapping_add(1) != segment.sequence);
                                if let Err(error) = capture.timeline.segment(session_dir, segment.duration_secs, gap, fingerprint) {
                                    tracing::warn!("Could not persist recorded duration: {error}");
                                }
                                capture.previous_sequence = Some(segment.sequence);
                                append_to_m3u8(session_dir, &ts_path);
                                downloaded_sequences.insert(segment.sequence);
                                written += 1;
                                *recorded_secs += segment.duration_secs;
                                let total = capture.prior_seconds + capture.timeline.seconds;
                                if self.state.get_settings().auto_highlights && total >= capture.next_checkpoint {
                                    self.rotate_file(username, session_dir, emitter, capture).await?;
                                    *recorded_secs = 0.0;
                                    capture.next_checkpoint = ((total / CHECKPOINT).floor() + 1.0) * CHECKPOINT;
                                }
                            }
                            Err(e) => {
                                tracing::error!(
                                    "ffmpeg convert failed → segment {}: {}",
                                    segment.sequence,
                                    e
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to download segment {}: {}", segment.sequence, e);
                    cdn_failures += 1;
                }
            }

            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }

        if new_segments > 0 && cdn_failures == new_segments {
            return Err(AppError::Other(format!(
                "All {} new segments failed (CDN 404 / token expired), refreshing playlist",
                new_segments
            )));
        }

        Ok((written, cdn_failures))
    }
}
/// Zero disables rotation. Duration is measured from successfully recorded media.
fn recording_limit_reached(recorded_secs: f64, limit: u64) -> bool {
    limit > 0 && recorded_secs >= limit as f64
}

/// 检查 ffmpeg 是否在 PATH 中可用。
/// Check if ffmpeg is available on PATH.
pub fn ffmpeg_available() -> bool {
    Command::new(crate::core::runtime::tool("ffmpeg"))
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// 使用 ffmpeg 将 fMP4 数据转换为 MPEG-TS 格式（通过 stdin 管道传入）。
/// Convert fMP4 data to MPEG-TS format using ffmpeg (piped via stdin).
async fn convert_to_ts(fmp4_data: Vec<u8>, ts_path: &PathBuf) -> Result<()> {
    let _permit = FFMPEG_SEMAPHORE
        .acquire()
        .await
        .map_err(|e| AppError::Other(format!("ffmpeg semaphore: {}", e)))?;

    let mut child = {
        #[cfg(windows)]
        {
            tokio::process::Command::new(crate::core::runtime::tool("ffmpeg"))
                .creation_flags(0x08000000)
                .args(["-y", "-i", "pipe:0", "-c", "copy", "-f", "mpegts"])
                .arg(ts_path)
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| AppError::Other(format!("Failed to spawn ffmpeg: {}", e)))?
        }
        #[cfg(not(windows))]
        {
            tokio::process::Command::new(crate::core::runtime::tool("ffmpeg"))
                .args(["-y", "-i", "pipe:0", "-c", "copy", "-f", "mpegts"])
                .arg(ts_path)
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| AppError::Other(format!("Failed to spawn ffmpeg: {}", e)))?
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        stdin
            .write_all(&fmp4_data)
            .await
            .map_err(|e| AppError::Other(format!("ffmpeg stdin write: {}", e)))?;
    }

    let status = child
        .wait()
        .await
        .map_err(|e| AppError::Other(format!("ffmpeg wait: {}", e)))?;

    if !status.success() {
        return Err(AppError::Other(format!("ffmpeg exited with {}", status)));
    }
    Ok(())
}

/// 将 TS 分片文件名追加到会话目录的 playlist.m3u8（标准 HLS 格式）。
/// Append a TS segment filename to the session directory's playlist.m3u8 (standard HLS format).
///
/// 首次写入时自动添加 M3U8 文件头（`#EXTM3U` 和 `#EXT-X-VERSION:3`）。
/// Automatically writes the M3U8 header (`#EXTM3U` and `#EXT-X-VERSION:3`) on first write.
fn append_to_m3u8(session_dir: &std::path::Path, ts_path: &std::path::Path) {
    let m3u8_path = session_dir.join("playlist.m3u8");
    let Some(filename) = ts_path.file_name().and_then(|n| n.to_str()) else {
        return;
    };

    // 首次创建时写入 M3U8 文件头 / Write M3U8 header on first creation
    let needs_header = !m3u8_path.exists();
    let mut file = match fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&m3u8_path)
    {
        Ok(f) => f,
        Err(e) => {
            tracing::error!("Failed to open playlist.m3u8: {}", e);
            return;
        }
    };

    if needs_header
        && let Err(e) = file.write_all(b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-MEDIA-SEQUENCE:0\n")
    {
        tracing::error!("Failed to write M3U8 header: {}", e);
        return;
    }

    // 写入分片条目（时长占位为 0，实际时长未知）/ Write segment entry (duration placeholder 0, actual duration unknown)
    let line = format!("#EXTINF:0,\n{}\n", filename);
    if let Err(e) = file.write_all(line.as_bytes()) {
        tracing::error!("Failed to update playlist.m3u8: {}", e);
    }
}

/// 计算目录中所有文件的总大小（字节）。
/// Calculate the total size of all files in a directory (bytes).
pub fn dir_size_bytes(dir: &PathBuf) -> std::io::Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_file() {
            total += meta.len();
        }
    }
    Ok(total)
}

/// 使用 ffmpeg 将会话目录中的所有 TS 分片合并为单个视频文件。
/// 合并过程中定期发送 `merge-progress` 事件，合并完成后删除会话目录。
///
/// Merge all TS segments in the session directory into a single video file using ffmpeg.
/// Periodically emits `merge-progress` events during merging; deletes the session directory after completion.
///
/// # 返回值 / Returns
/// 合并后视频的时长（秒），失败时返回 `None`。
/// Duration of the merged video (seconds), or `None` on failure.
fn publish_merged_file(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    // Exclusive publication keeps both existing recordings and interrupted merges safe.
    // macOS rename supports external filesystems without requiring hard-link support.
    #[cfg(target_os = "macos")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let source = CString::new(source.as_os_str().as_bytes())
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
        let target = CString::new(target.as_os_str().as_bytes())
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
        // SAFETY: the owned CStrings remain valid for the entire call; RENAME_EXCL
        // atomically fails if the destination exists instead of overwriting it.
        if unsafe { libc::renamex_np(source.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "macos"))]
    { fs::hard_link(source, target) }
}


fn merge_segments(
    session_dir: &PathBuf,
    username: &str,
    merge_format: &str,
    emitter: &Arc<dyn Emitter>,
    session_dir_str: &str,
) -> Option<u64> {
    let m3u8_path = session_dir.join("playlist.m3u8");
    if !m3u8_path.exists() {
        tracing::warn!(
            "playlist.m3u8 not found in {:?}, skipping merge",
            session_dir
        );
        return None;
    }

    // 在合并前写入 #EXT-X-ENDLIST 标记，使 M3U8 成为完整的 VOD 播放列表
    // Write #EXT-X-ENDLIST before merging to finalize the M3U8 as a complete VOD playlist
    let has_end_marker = fs::read_to_string(&m3u8_path)
        .is_ok_and(|playlist| playlist.lines().any(|line| line.trim() == "#EXT-X-ENDLIST"));
    if !has_end_marker && let Err(e) = fs::OpenOptions::new()
        .append(true)
        .open(&m3u8_path)
        .and_then(|mut f| f.write_all(b"#EXT-X-ENDLIST\n"))
    {
        tracing::warn!("Failed to write #EXT-X-ENDLIST: {}", e);
    }

    let parent = session_dir.parent()?;
    let stem = session_dir.file_name().and_then(|n| n.to_str())?;
    let output_path = parent.join(format!("{}.{}", stem, merge_format));

    if output_path.exists() {
        tracing::error!("Refusing to overwrite existing recording: {:?}", output_path);
        return None;
    }
    // Keep interrupted FFmpeg output inside the session; publish exclusively after FFmpeg completes.
    let temporary_path = session_dir.join(format!(".merge-{}.{}", rand::random::<u64>(), merge_format));
    tracing::info!("Merging {} → {:?}", username, output_path);

    let total_bytes: u64 = fs::read_dir(session_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    if p.extension().and_then(|x| x.to_str()) == Some("ts") {
                        fs::metadata(&p).ok().map(|m| m.len())
                    } else {
                        None
                    }
                })
                .sum()
        })
        .unwrap_or(0);

    let _permit = tokio::runtime::Handle::current()
        .block_on(FFMPEG_SEMAPHORE.acquire())
        .expect("ffmpeg semaphore closed");

    let mut child = match Command::new(crate::core::runtime::tool("ffmpeg"))
        .args(["-n", "-allowed_extensions", "ALL", "-i"])
        .arg(&m3u8_path)
        .args(["-c", "copy"])
        .arg(&temporary_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Failed to spawn ffmpeg → merge: {}", e);
            return None;
        }
    };

    let poll_interval = std::time::Duration::from_millis(500);
    loop {
        std::thread::sleep(poll_interval);
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                let out_bytes = fs::metadata(&temporary_path).map(|m| m.len()).unwrap_or(0);
                emitter.emit(
                    "merge-progress",
                    &serde_json::json!({
                        "session_dir": session_dir_str,
                        "video_path": output_path.to_string_lossy(),
                        "out_bytes": out_bytes,
                        "total_bytes": total_bytes,
                    }),
                );
            }
            Err(e) => {
                tracing::error!("ffmpeg wait error: {}", e);
                break;
            }
        }
    }

    let status = child.wait();
    match status {
        Ok(s) if s.success() => {
            if let Err(error) = publish_merged_file(&temporary_path, &output_path) {
                tracing::error!("Could not publish merged recording without overwriting: {}", error);
                return None;
            }
            tracing::info!("Merge complete: {:?}", output_path);
            emitter.emit(
                "merge-progress",
                &serde_json::json!({
                    "session_dir": session_dir_str,
                    "video_path": output_path.to_string_lossy(),
                    "out_bytes": total_bytes,
                    "total_bytes": total_bytes,
                }),
            );
            if let Err(e) = fs::remove_dir_all(session_dir) {
                tracing::error!("Failed to remove segment dir: {}", e);
            }
            let duration = get_video_duration(&output_path);

            // 更新 meta：填入实际大小、时长，status 暂设为 "merging"（调用方会进一步更新）
            // Update meta: fill in actual size and duration; status temporarily "merging"
            // (caller will update it further)
            let size_bytes = fs::metadata(&output_path).map(|m| m.len()).unwrap_or(0);
            if let Some(mut meta) = crate::recording::meta::read_meta(&output_path) {
                meta.size_bytes = size_bytes;
                meta.video_duration_secs = duration;
                // 保留 status 不变，由调用方根据是否有后处理流水线决定下一个状态
                // Keep status unchanged; caller decides next status based on pipeline
                crate::recording::meta::write_meta(&output_path, &meta);
            }

            duration
        }
        Ok(s) => {
            tracing::warn!("ffmpeg merge exited with {}", s);
            None
        }
        Err(e) => {
            tracing::error!("Failed to spawn ffmpeg → merge: {}", e);
            None
        }
    }
}

/// 使用 ffprobe 获取视频文件的时长（秒）。
/// Get the duration of a video file in seconds using ffprobe.
pub fn get_video_duration(path: &std::path::Path) -> Option<u64> {
    let output = Command::new(crate::core::runtime::tool("ffprobe"))
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;

    let s = String::from_utf8_lossy(&output.stdout);
    s.trim().parse::<f64>().ok().map(|d| d as u64)
}

/// 启动时扫描输出目录，合并所有遗留的未完成录制片段，并对未后处理的视频触发后处理。
/// On startup, scan the output directory to merge all leftover incomplete recording segments,
/// and trigger post-processing for videos that haven't been processed yet.
pub fn startup_merge_leftover_segments(
    output_dir: &std::path::Path,
    merge_format: &str,
    emitter: &Arc<dyn Emitter>,
    recorder: &Arc<RecorderManager>,
) -> Vec<PathBuf> {
    if !output_dir.exists() {
        return Vec::new();
    }
    let state = Arc::clone(&recorder.state);
    let pipeline = state.get_pipeline();

    let mut segment_dirs: Vec<PathBuf> = Vec::new();
    collect_segment_dirs(output_dir, &mut segment_dirs);
    segment_dirs.sort_by_key(|p| session_dir_timestamp(p));

    let mut unprocessed_videos: Vec<PathBuf> = Vec::new();
    if !pipeline.nodes.is_empty() {
        let pp_results = state.data.read().pp_results.clone();
        collect_unprocessed_videos(
            output_dir,
            merge_format,
            &pp_results,
            &mut unprocessed_videos,
        );
        unprocessed_videos.sort_by_key(|p| {
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            session_dir_timestamp_from_stem(stem)
        });
    }

    if segment_dirs.is_empty() && unprocessed_videos.is_empty() {
        return Vec::new();
    }

    let _startup_guard = state.startup_lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut merged_paths = Vec::new();
    let mut pp_handles: Vec<std::thread::JoinHandle<()>> = Vec::new();

    for video_path in unprocessed_videos {
        if !pipeline.nodes.is_empty() {
            let pp_state = Arc::clone(&state);
            let pp_emitter = Arc::clone(emitter);
            let pp_pipeline = pipeline.clone();
            let handle = std::thread::spawn(move || {
                crate::commands::postprocess_cmd::run_postprocess_for_path(
                    &video_path,
                    &pp_pipeline,
                    &pp_emitter,
                    &pp_state,
                );
            });
            pp_handles.push(handle);
        }
    }

    for path in &segment_dirs {
        let archive_day = super::archive::Day::from_path(output_dir, path);
        let username = archive_day.as_ref().map(|day| day.room.as_str()).or_else(||
            path.parent()?.file_name()?.to_str()).unwrap_or("unknown");
        recorder.waiting_merge_dirs.write().insert(path.clone());
        emitter.emit(
            "recording-merge-waiting",
            &serde_json::json!({
                "username": username,
                "session_dir": path.to_string_lossy(),
                "merge_format": merge_format,
            }),
        );

        // 预创建合并目标视频的 meta 文件
        // Pre-create meta file for the merge target video
        let stem = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        let target_path = path
            .parent()
            .unwrap_or(path)
            .join(format!("{}.{}", stem, merge_format));
        let started_at = crate::commands::recording_cmd::parse_timestamp_from_stem_pub(stem)
            .unwrap_or_else(|| {
                fs::metadata(path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(|t| {
                        let dt: chrono::DateTime<chrono::Local> = t.into();
                        dt.to_rfc3339()
                    })
                    .unwrap_or_default()
            });
        crate::recording::meta::ensure_meta(&target_path, &started_at);
    }

    for path in segment_dirs {
        let stem = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();
        let username = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();
        let output_path = path
            .parent()
            .unwrap_or(&path)
            .join(format!("{}.{}", stem, merge_format));
        let path_str = path.to_string_lossy().to_string();
        if let Some(timeline) = Timeline::for_directory(&path) {
            let _ = timeline.attach(&path, merge_format);
            if timeline.seconds > 0.0 { let _ = highlights::protect_source(&output_path); }
        }

        recorder.waiting_merge_dirs.write().remove(&path);
        recorder.merging_dirs.write().insert(path.clone());
        emitter.emit(
            "recording-merging",
            &serde_json::json!({
                "username": username,
                "session_dir": path_str,
                "merge_format": merge_format,
            }),
        );

        // 更新 meta status = "merging" / Update meta status = "merging"
        crate::recording::meta::set_status(&output_path, "merging");

        let video_duration_secs = merge_segments(&path, &stem, merge_format, emitter, &path_str);

        recorder.merging_dirs.write().remove(&path);
        emitter.emit(
            "recording-stopped",
            &serde_json::json!({
                "username": username,
                "session_dir": path_str,
                "video_path": output_path.to_string_lossy(),
                "record_duration_secs": serde_json::Value::Null,
                "video_duration_secs": video_duration_secs,
            }),
        );

        if video_duration_secs.is_none() {
            crate::recording::meta::set_status(&output_path, "merge_error");
            continue;
        }
        if output_path.exists() {
            merged_paths.push(output_path.clone());
            if !pipeline.nodes.is_empty() {
                let pp_state = Arc::clone(&state);
                let pp_emitter = Arc::clone(emitter);
                let pp_pipeline = pipeline.clone();
                let handle = std::thread::spawn(move || {
                    crate::commands::postprocess_cmd::run_postprocess_for_path(
                        &output_path,
                        &pp_pipeline,
                        &pp_emitter,
                        &pp_state,
                    );
                });
                pp_handles.push(handle);
            } else {
                // 无后处理流水线：直接标记为 finish
                // No pipeline: mark as finish directly
                crate::recording::meta::set_status(&output_path, "finish");
            }
        }
    }

    for handle in pp_handles {
        let _ = handle.join();
    }

    merged_paths
}

pub fn startup_remove_empty_dirs(output_dir: &std::path::Path) {
    if !output_dir.exists() {
        return;
    }

    let removed = remove_empty_dirs_recursive(output_dir, false);
    if removed > 0 {
        tracing::info!(
            "Startup: removed {} empty directories under {:?}",
            removed,
            output_dir
        );
    }
}

fn remove_empty_dirs_recursive(dir: &std::path::Path, remove_self: bool) -> usize {
    let mut removed = 0;

    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return 0,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            removed += remove_empty_dirs_recursive(&path, true);
        }
    }

    if remove_self {
        let is_empty = fs::read_dir(dir)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if is_empty && fs::remove_dir(dir).is_ok() {
            removed += 1;
        }
    }

    removed
}

fn collect_segment_dirs(dir: &std::path::Path, result: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || highlights::is_highlight_directory(&path) {
            continue;
        }
        let has_segments = fs::read_dir(&path)
            .map(|mut e| {
                e.any(|f| {
                    f.ok()
                        .and_then(|f| {
                            f.path()
                                .extension()
                                .and_then(|x| x.to_str())
                                .map(|x| x == "ts")
                                .filter(|&b| b)
                                .map(|_| ())
                        })
                        .is_some()
                })
            })
            .unwrap_or(false);
        if has_segments {
            result.push(path);
        } else {
            collect_segment_dirs(&path, result);
        }
    }
}

fn session_dir_timestamp(path: &std::path::Path) -> String {
    let stem = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    session_dir_timestamp_from_stem(stem)
}

fn session_dir_timestamp_from_stem(stem: &str) -> String {
    super::naming::parse(stem)
        .map(|(stamp, index)| format!("{}_{:02}", stamp.format("%Y%m%d_%H%M%S"), index.unwrap_or(0)))
        .unwrap_or_else(|| stem.to_string())
}

fn collect_unprocessed_videos(
    dir: &std::path::Path,
    merge_format: &str,
    pp_results: &[String],
    result: &mut Vec<PathBuf>,
) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if highlights::is_highlight_directory(&path) { continue; }
            collect_unprocessed_videos(&path, merge_format, pp_results, result);
        } else if path.is_file() && !super::archive::is_daily_export(&path) {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext == merge_format {
                let path_str = path.to_string_lossy().to_string();
                // 不在 pp_results 目录中，说明从未执行过后处理
                // Not in pp_results directory means post-processing has never been run
                if !pp_results.contains(&path_str) {
                    result.push(path);
                }
            }
        }
    }
}

#[cfg(test)]
mod naming_merge_tests {
    #[test]
    fn merged_output_never_overwrites_existing_video() {
        let root = std::env::temp_dir().join(format!("str-publish-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("new.mp4"); let target = root.join("existing.mp4");
        std::fs::write(&source, b"new").unwrap(); std::fs::write(&target, b"keep").unwrap();
        assert!(super::publish_merged_file(&source, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        std::fs::remove_file(&target).unwrap();
        super::publish_merged_file(&source, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        std::fs::remove_dir_all(root).unwrap();
    }
}
