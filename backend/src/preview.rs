//! Ephemeral, independent HLS previews for desktop WebKit. No recording paths or side effects.
use crate::{
    config::settings::AppState,
    core::{emitter::{Emitter, EmitterExt}, error::AppError},
    recording::{hls::{get_url_prefix, parse_playlist, HlsSegment}, recorder::RecorderManager},
    streaming::{identity::CB_PREFIX, platform::StreamApi, stripchat::StreamInfo},
};
use axum::{Router, body::Body, extract::{Path, State}, http::{HeaderMap, StatusCode, header}, response::{IntoResponse, Response}, routing::get};
use parking_lot::Mutex;
use serde::Serialize;
use std::{collections::{BTreeMap, HashMap, HashSet, VecDeque}, future::Future, path::PathBuf, pin::Pin, process::Stdio, sync::{Arc, Weak, atomic::{AtomicBool, AtomicUsize, Ordering}}, time::Duration};
use tokio::{io::AsyncWriteExt, sync::{mpsc, watch, Notify}, task::JoinHandle};

pub type SourceFuture = Pin<Box<dyn Future<Output = Result<(StreamApi, String), SourceError>> + Send>>;
/// Injectable for deterministic offline integration and native-window tests; never exposed by IPC.
pub type SourceResolver = Arc<dyn Fn(String) -> SourceFuture + Send + Sync>;
#[derive(Debug)]
pub struct SourceError { pub message: String, pub terminal: bool }
impl SourceError {
    pub fn retry(message: impl Into<String>) -> Self { Self { message: message.into(), terminal: false } }
    pub fn terminal(message: impl Into<String>) -> Self { Self { message: message.into(), terminal: true } }
}
#[derive(Clone, Serialize)]
pub struct PreviewStatus {
    pub preview_id: String, pub username: String, pub state: String, pub message: Option<String>,
}
#[derive(Serialize)]
pub struct PreviewStarted {
    pub preview_id: String, pub playlist_url: String, pub state: String,
}
struct Session {
    id: String, username: String, token: String, dir: PathBuf,
    cancel: watch::Sender<bool>, status: Mutex<PreviewStatus>, done: Notify, finished: AtomicBool, task: Mutex<Option<JoinHandle<()>>>,
}
#[derive(Default)]
struct Sessions { entries: HashMap<String, Arc<Session>>, cancelled: VecDeque<String>, closing: bool }
pub struct PreviewManager {
    sessions: Mutex<Sessions>, root: PathBuf, port: u16, emitter: Arc<dyn Emitter>, resolver: SourceResolver,
    stripchat_fallback: Option<SourceResolver>,
    server_stop: watch::Sender<bool>, server_task: Mutex<Option<JoinHandle<()>>>,
}
fn lookup_allows_public_source_reuse(error: &AppError) -> bool {
    match error {
        AppError::Reqwest(error) => error.is_timeout() || error.is_connect()
            || error.is_request() && error.status().is_none(),
        AppError::Other(error) => error.starts_with("broadcasts API 返回 403 (")
            || error.starts_with("API 返回 403 ("),
        _ => false,
    }
}

fn select_preview_source(
    info: Result<StreamInfo, AppError>,
    existing: impl FnOnce() -> Option<(String, Option<String>)>,
) -> Result<(String, Option<String>), SourceError> {
    match info {
        Ok(info) if !info.is_recordable => Err(SourceError::terminal("直播已结束或当前房间不可公开播放")),
        Ok(info) => info.playlist_url.map(|url| (url, info.audio_playlist_url))
            .or_else(existing).ok_or_else(|| SourceError::retry("公开房间暂时无法获取直播地址")),
        Err(AppError::UserNotFound(_) | AppError::StreamOffline(_)) => {
            Err(SourceError::terminal("直播已结束或当前房间不可公开播放"))
        }
        Err(error @ AppError::ChaturbateRateLimited) => Err(SourceError::retry(error.to_string())),
        Err(error) => {
            if lookup_allows_public_source_reuse(&error) && let Some(source) = existing() {
                return Ok(source);
            }
            Err(SourceError::retry("暂时无法获取直播地址"))
        }
    }
}

impl PreviewManager {
    fn public_resolver(
        state: Arc<AppState>, recorder: Option<Arc<RecorderManager>>, resolution: u32,
    ) -> SourceResolver {
        let resolver: SourceResolver = Arc::new(move |username| {
            let state = state.clone();
            let recorder = recorder.clone();
            Box::pin(async move {
                if !state.get_streamers().iter().any(|s| s.username == username) {
                    return Err(SourceError::terminal("该主播已被移除"));
                }
                let settings = state.get_settings();
                let api = StreamApi::new_api_only(settings.api_proxy_url.as_deref(), settings.cdn_proxy_url.as_deref(), settings.sc_mirror_url.as_deref())
                    .map_err(|_| SourceError::retry("无法初始化直播连接"))?
                    .with_channel(&username).with_mouflon_keys(state.get_mouflon_keys()).with_resolution_selection(resolution, "lower");
                let info = api.get_stream_info(&username, true).await;
                if let Some(recorder) = &recorder
                    && (info.as_ref().is_ok_and(|info| !info.is_recordable)
                        || matches!(&info, Err(AppError::UserNotFound(_) | AppError::StreamOffline(_))))
                {
                    recorder.invalidate_preview_source(&username);
                }
                let (url, audio) = select_preview_source(info, || {
                    if username.starts_with(CB_PREFIX)
                        || !state.get_streamers().iter().any(|s| s.username == username)
                    {
                        return None;
                    }
                    let source = recorder.as_ref()?.active_preview_source(&username)?;
                    tracing::debug!("Preview is using a recently verified recording source for {username}");
                    Some(source)
                })?;
                let api = api.with_audio_playlist(&url, audio);
                Ok((api, url))
            })
        });
        resolver
    }
    pub async fn new(root: PathBuf, state: Arc<AppState>, emitter: Arc<dyn Emitter>) -> std::io::Result<Arc<Self>> {
        Self::with_public_sources(root, state, emitter, None).await
    }
    pub async fn with_public_sources(
        root: PathBuf,
        state: Arc<AppState>,
        emitter: Arc<dyn Emitter>,
        recorder: Option<Arc<RecorderManager>>,
    ) -> std::io::Result<Arc<Self>> {
        let resolver = Self::public_resolver(state.clone(), recorder.clone(), 480);
        let fallback = Self::public_resolver(state, recorder, 360);
        Self::with_resolvers(root, emitter, resolver, Some(fallback)).await
    }
    pub async fn with_resolver(root: PathBuf, emitter: Arc<dyn Emitter>, resolver: SourceResolver) -> std::io::Result<Arc<Self>> {
        Self::with_resolvers(root, emitter, resolver, None).await
    }
    async fn with_resolvers(
        root: PathBuf,
        emitter: Arc<dyn Emitter>,
        resolver: SourceResolver,
        stripchat_fallback: Option<SourceResolver>,
    ) -> std::io::Result<Arc<Self>> {
        if root.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(std::io::Error::other("Preview cache must not be a symbolic link"));
        }
        if root.exists() { tokio::fs::remove_dir_all(&root).await?; }
        tokio::fs::create_dir_all(&root).await?;
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let (server_stop, mut stopped) = watch::channel(false);
        let manager = Arc::new(Self { sessions: Mutex::new(Sessions::default()), root, port, emitter, resolver, stripchat_fallback, server_stop, server_task: Mutex::new(None) });
        let router = Router::new().route("/preview/{token}/{file}", get(media)).with_state(Arc::downgrade(&manager));
        *manager.server_task.lock() = Some(tokio::spawn(async move {
            let _ = axum::serve(listener, router).with_graceful_shutdown(async move { let _ = stopped.changed().await; }).await;
        }));
        Ok(manager)
    }
    pub fn start(self: &Arc<Self>, username: &str, request_id: &str) -> Result<PreviewStarted, String> {
        let username = crate::streaming::identity::normalize(username).map_err(|e| e.to_string())?;
        if request_id.len() != 36 || !request_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return Err("Invalid preview request identifier".into());
        }
        let mut sessions = self.sessions.lock();
        if sessions.closing || sessions.cancelled.iter().any(|id| id == request_id) { return Err("Preview cancelled".into()); }
        if sessions.entries.contains_key(request_id) { return Err("Preview request already exists".into()); }
        for old in sessions.entries.values().filter(|s| s.username == username) { old.cancel.send_replace(true); }
        let token = format!("{:032x}{:032x}", rand::random::<u128>(), rand::random::<u128>());
        let (cancel, rx) = watch::channel(false);
        let session = Arc::new(Session {
            id: request_id.into(), username: username.clone(), token: token.clone(), dir: self.root.join(request_id), cancel,
            status: Mutex::new(PreviewStatus { preview_id: request_id.into(), username, state: "connecting".into(), message: None }),
            done: Notify::new(), finished: AtomicBool::new(false), task: Mutex::new(None),
        });
        sessions.entries.insert(request_id.into(), session.clone());
        let manager = self.clone();
        let worker_session = session.clone();
        *session.task.lock() = Some(tokio::spawn(async move { manager.worker(worker_session, rx).await; }));
        Ok(PreviewStarted { preview_id: request_id.into(), playlist_url: format!("http://127.0.0.1:{}/preview/{token}/index.m3u8", self.port), state: "connecting".into() })
    }
    pub fn status(&self, id: &str) -> Option<PreviewStatus> { self.sessions.lock().entries.get(id).map(|s| s.status.lock().clone()) }
    pub fn active_count(&self) -> usize { self.sessions.lock().entries.len() }
    fn publish(&self, session: &Session, state: &str, message: Option<String>) {
        let event = PreviewStatus { preview_id: session.id.clone(), username: session.username.clone(), state: state.into(), message };
        *session.status.lock() = event.clone(); self.emitter.emit("live-preview-state", &event);
    }
    pub async fn stop(&self, id: &str) {
        let session = {
            let mut sessions = self.sessions.lock();
            if !sessions.cancelled.iter().any(|old| old == id) { sessions.cancelled.push_back(id.into()); }
            while sessions.cancelled.len() > 4096 { sessions.cancelled.pop_front(); }
            sessions.entries.get(id).cloned()
        };
        if let Some(session) = session { session.cancel.send_replace(true); self.wait(&session).await; }
    }
    async fn wait(&self, session: &Session) {
        let finished = tokio::time::timeout(Duration::from_secs(4), async {
            while !session.finished.load(Ordering::Acquire) {
                tokio::select! { _ = session.done.notified() => {}, _ = tokio::time::sleep(Duration::from_millis(25)) => {} }
            }
        }).await;
        if finished.is_err() {
            let task = session.task.lock().take();
            if let Some(task) = task { task.abort(); let _ = task.await; }
            self.sessions.lock().entries.remove(&session.id);
            let _ = tokio::fs::remove_dir_all(&session.dir).await;
            self.publish(session, "closed", None);
            session.finished.store(true, Ordering::Release);
        }
    }
    pub async fn stop_username(&self, username: &str) {
        let ids: Vec<_> = self.sessions.lock().entries.values().filter(|s| s.username == username).map(|s| s.id.clone()).collect();
        for id in ids { self.stop(&id).await; }
    }
    pub async fn stop_all(&self) {
        let sessions: Vec<_> = self.sessions.lock().entries.values().cloned().collect();
        for session in &sessions { session.cancel.send_replace(true); }
        for session in sessions { self.wait(&session).await; }
    }
    pub async fn shutdown(&self) {
        self.sessions.lock().closing = true;
        self.stop_all().await; self.server_stop.send_replace(true);
        let task = self.server_task.lock().take();
        if let Some(task) = task { let _ = task.await; }
    }
    async fn worker(self: Arc<Self>, session: Arc<Session>, mut cancel: watch::Receiver<bool>) {
        let result = async {
            tokio::fs::create_dir_all(&session.dir).await.map_err(|_| SourceError::terminal("无法创建直播缓存"))?;
            let mut retries = 0;
            loop {
                if *cancel.borrow() { return Ok(()); }
                let resolver = if retries > 0 && !session.username.starts_with(CB_PREFIX) {
                    self.stripchat_fallback.as_ref().unwrap_or(&self.resolver)
                } else {
                    &self.resolver
                };
                let resolved = tokio::select! {
                    biased; _ = cancel.changed() => return Ok(()),
                    result = tokio::time::timeout(Duration::from_secs(20), resolver(session.username.clone())) =>
                        result.unwrap_or_else(|_| Err(SourceError::retry("连接直播超时"))),
                };
                let result = match resolved {
                    Ok((api, url)) => self.stream(&session, Arc::new(api), &url, &mut cancel).await,
                    Err(error) => Err(error),
                };
                match result {
                    Ok(()) => return Ok(()),
                    Err(error) if error.terminal || retries == 3 => return Err(error),
                    Err(error) => {
                        tracing::warn!(room = %session.username, reason = %error.message, "Retrying live preview");
                        retries += 1;
                        self.publish(&session, "retrying", Some(format!("{}，正在重试（{retries}/3）", error.message)));
                        tokio::select! { _ = cancel.changed() => return Ok(()), _ = tokio::time::sleep(Duration::from_secs(1 << (retries - 1))) => {} }
                        // A new source may restart timestamps. Remove old segments before re-opening WebKit.
                        let _ = tokio::fs::remove_dir_all(&session.dir).await;
                        tokio::fs::create_dir_all(&session.dir).await.map_err(|_| SourceError::terminal("无法创建直播缓存"))?;
                    }
                }
            }
        }.await;
        if let Err(error) = result { self.publish(&session, "error", Some(error.message)); }
        else { self.publish(&session, "closed", None); }
        self.sessions.lock().entries.remove(&session.id);
        let _ = tokio::fs::remove_dir_all(&session.dir).await;
        session.finished.store(true, Ordering::Release); session.done.notify_waiters();
    }
    async fn stream(&self, session: &Session, api: Arc<StreamApi>, url: &str, cancel: &mut watch::Receiver<bool>) -> Result<(), SourceError> {
        let mut child = tokio::process::Command::new(crate::core::runtime::tool("ffmpeg"))
            .args([
                "-hide_banner", "-loglevel", "error", "-fflags", "+genpts",
                "-analyzeduration", "1500000", "-probesize", "1048576", "-threads", "1",
                "-i", "pipe:0", "-map", "0:v:0", "-map", "0:a:0?",
                "-vf", "scale=-2:trunc(min(ih\\,480)/2)*2,fps=25", "-c:v", "libx264",
                "-preset", "ultrafast", "-tune", "zerolatency", "-pix_fmt", "yuv420p",
                "-threads", "2", "-g", "50", "-keyint_min", "50", "-sc_threshold", "0",
                "-c:a", "aac", "-b:a", "96k",
                "-f", "hls", "-hls_time", "2", "-hls_list_size", "6",
                "-hls_delete_threshold", "1", "-hls_flags", "delete_segments+temp_file+omit_endlist+independent_segments",
                "-hls_segment_filename",
            ])
            .arg(session.dir.join("seg%09d.ts")).arg(session.dir.join("index.m3u8"))
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true).spawn()
            .map_err(|_| SourceError::terminal("无法启动直播播放器"))?;
        let mut input = child.stdin.take().ok_or_else(|| SourceError::terminal("无法连接播放器"))?;
        let stderr = child.stderr.take().ok_or_else(|| SourceError::terminal("无法读取播放器状态"))?;
        let error_task = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut output = Vec::new(); let _ = stderr.take(16384).read_to_end(&mut output).await;
            String::from_utf8_lossy(&output).into_owned()
        });
        let observing_cancel = cancel.clone();
        let fed_segments = AtomicUsize::new(0);
        let status_check = async {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                if let Ok(Err(error)) = tokio::time::timeout(
                    Duration::from_secs(20), (self.resolver)(session.username.clone()),
                ).await
                    && error.terminal
                {
                    return Err(error);
                }
            }
        };
        let feeder = async {
            if !session.username.starts_with(CB_PREFIX) {
                return feed_stripchat_preview(&api, url, &mut input, &fed_segments).await;
            }
            let mut downloaded = HashSet::new(); let mut init = Vec::new(); let mut init_url = None;
            let mut last_progress = tokio::time::Instant::now();
            loop {
                if *observing_cancel.borrow() { return Ok(()); }
                api.prefetch_audio(url).await.map_err(|_| SourceError::retry("直播音轨连接中断"))?;
                let playlist = api.fetch_playlist(url).await.map_err(|_| SourceError::retry("直播连接中断"))?;
                let (segments, header) = parse_playlist(&playlist, &get_url_prefix(url), api.mouflon_keys()).map_err(|_| SourceError::terminal("当前直播格式暂不支持预览"))?;
                if header != init_url {
                    init = if let Some(ref header) = header { api.download_segment(header).await.map_err(|_| SourceError::retry("直播初始化失败"))? } else { Vec::new() };
                    init_url = header;
                }
                // Keep only the current upstream window's deduplication history.
                let sequences: HashSet<_> = segments.iter().map(|s| s.sequence).collect();
                downloaded.retain(|seq| sequences.contains(seq));
                // Preview starts near the live edge; old video segments may already have
                // fallen outside a separately fetched audio playlist's moving window.
                if downloaded.is_empty() {
                    downloaded.extend(segments.iter().take(segments.len().saturating_sub(3)).map(|s| s.sequence));
                }
                for segment in &segments {
                    if downloaded.contains(&segment.sequence) { continue; }
                    let mut bytes = init.clone();
                    bytes.extend(api.download_segment(&segment.url).await.map_err(|_| SourceError::retry("直播片段下载失败"))?);
                    let bytes = match api.prepare_av_segment(url, segment.sequence, bytes).await {
                        Ok(bytes) => bytes,
                        Err(error) if error.to_string().contains("not in live window") => {
                            downloaded.insert(segment.sequence);
                            continue;
                        }
                        Err(error) => {
                            let detail = regex::Regex::new(r"https?://\S+").unwrap().replace_all(&error.to_string(), "<stream-url>").into_owned();
                            tracing::warn!("Preview AV preparation: {}", detail);
                            return Err(SourceError::retry("直播音视频处理失败"));
                        }
                    };
                    input.write_all(&bytes).await.map_err(|_| SourceError::terminal("当前直播编码无法播放"))?;
                    fed_segments.fetch_add(1, Ordering::Relaxed);
                    downloaded.insert(segment.sequence); last_progress = tokio::time::Instant::now();
                }
                if last_progress.elapsed() > Duration::from_secs(20) { return Err(SourceError::retry("直播长时间没有新画面")); }
                tokio::time::sleep(Duration::from_millis(350)).await;
            }
        };
        let readiness = async {
            let (seconds, minimum_segments) = if session.username.starts_with(CB_PREFIX) { (30, 1) } else { (45, 2) };
            let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
            loop {
                if tokio::fs::read_to_string(session.dir.join("index.m3u8")).await
                    .is_ok_and(|playlist| playlist.matches("#EXTINF:").count() >= minimum_segments)
                {
                    self.publish(session, "ready", None);
                    return std::future::pending::<()>().await;
                }
                if tokio::time::Instant::now() >= deadline { return; }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let cache_guard = async {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if cache_size(&session.dir) > 64 * 1024 * 1024 {
                    return Err(SourceError::terminal("当前直播缓冲过大，请重新观看"));
                }
            }
        };
        // Cancellation always reaches the FFmpeg owner; do not drop its supervising future.
        let result = tokio::select! {
            biased;
            _ = cancel.changed() => Ok(()),
            result = status_check => result,
            result = feeder => result,
            result = cache_guard => result,
            _ = readiness => {
                let count = fed_segments.load(Ordering::Relaxed);
                tracing::warn!("Preview startup timed out: room={}, segments fed={count}", session.username);
                let message = if count == 0 { "等待直播分片超时" } else { "直播画面准备超时" };
                Err(SourceError::retry(message))
            },
            _ = child.wait() => Err(SourceError::terminal("当前直播编码无法播放")),
        };
        drop(input);
        let _ = child.kill().await; let _ = child.wait().await;
        let stderr = error_task.await.unwrap_or_default();
        if result.is_err() && !stderr.is_empty() { tracing::debug!("Preview converter stopped ({} bytes of diagnostics)", stderr.len()); }
        result
    }
}

struct StripchatPreviewBatch {
    init: Arc<[u8]>,
    segments: Vec<HlsSegment>,
}

async fn feed_stripchat_preview(
    api: &Arc<StreamApi>,
    url: &str,
    input: &mut tokio::process::ChildStdin,
    fed_segments: &AtomicUsize,
) -> Result<(), SourceError> {
    const IN_FLIGHT_BATCHES: usize = 3;
    let (queue, mut batches) = mpsc::channel::<StripchatPreviewBatch>(1);
    let cdn_failed = AtomicBool::new(false);
    let producer = async {
        let prefix = get_url_prefix(url);
        let mut queued = HashSet::new();
        let mut init_url = None::<String>;
        let mut init = Arc::<[u8]>::from([]);
        loop {
            if let Ok(playlist) = api.fetch_playlist(url).await {
                let (segments, header) = parse_playlist(&playlist, &prefix, api.mouflon_keys())
                    .map_err(|error| match error {
                        AppError::MissingMouflonKey => SourceError::terminal(error.to_string()),
                        _ => SourceError::terminal("当前直播格式暂不支持预览"),
                    })?;
                queued.retain(|sequence| segments.iter().any(|s| s.sequence == *sequence));
                let header_path = header.as_deref()
                    .map(|url| url.split('?').next().unwrap_or(url));
                if header_path != init_url.as_deref() {
                    init = match header.as_deref() {
                        Some(url) => match api.download_segment(url).await {
                            Ok(bytes) => bytes.into(),
                            Err(_) => {
                                cdn_failed.store(true, Ordering::Relaxed);
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                continue;
                            }
                        },
                        None => Arc::from([]),
                    };
                    init_url = header_path.map(str::to_owned);
                }
                let pending: Vec<_> = segments.into_iter()
                    .filter(|segment| queued.insert(segment.sequence))
                    .collect();
                for group in pending.chunks(3) {
                    let batch = StripchatPreviewBatch { init: Arc::clone(&init), segments: group.to_vec() };
                    if queue.send(batch).await.is_err() { return Ok(()); }
                }
            } else {
                cdn_failed.store(true, Ordering::Relaxed);
            }
            tokio::time::sleep(Duration::from_millis(900)).await;
        }
    };
    let consumer = async {
        let mut downloads = tokio::task::JoinSet::new();
        let mut buffered = BTreeMap::new();
        let mut submitted = 0;
        let mut next = 0;
        let mut deadline = tokio::time::Instant::now() + Duration::from_secs(35);
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    let error = if cdn_failed.load(Ordering::Relaxed) {
                        AppError::CdnDownloadFailed.to_string()
                    } else {
                        "直播长时间没有新画面".into()
                    };
                    return Err(SourceError::retry(error));
                },
                Some(batch) = batches.recv(), if submitted - next < IN_FLIGHT_BATCHES => {
                    let api = Arc::clone(api);
                    let order = submitted;
                    submitted += 1;
                    downloads.spawn(async move { (order, fetch_stripchat_preview_batch(&api, batch).await) });
                }
                Some(result) = downloads.join_next(), if !downloads.is_empty() => {
                    let (order, media) = result.map_err(|_| SourceError::retry("直播片段下载失败"))?;
                    if media.1.is_empty() {
                        cdn_failed.store(true, Ordering::Relaxed);
                    }
                    buffered.insert(order, media);
                    while let Some((init, fragments)) = buffered.remove(&next) {
                        next += 1;
                        for fragment in fragments {
                            input.write_all(&init).await.map_err(|_| SourceError::terminal("当前直播编码无法播放"))?;
                            input.write_all(&fragment).await.map_err(|_| SourceError::terminal("当前直播编码无法播放"))?;
                            fed_segments.fetch_add(1, Ordering::Relaxed);
                            deadline = tokio::time::Instant::now() + Duration::from_secs(35);
                        }
                    }
                }
            }
        }
    };
    tokio::try_join!(producer, consumer).map(|_: ((), ())| ())
}

async fn fetch_stripchat_preview_batch(
    api: &Arc<StreamApi>,
    batch: StripchatPreviewBatch,
) -> (Arc<[u8]>, Vec<Vec<u8>>) {
    let mut downloads = tokio::task::JoinSet::new();
    for (position, segment) in batch.segments.into_iter().enumerate() {
        let api = Arc::clone(api);
        downloads.spawn(async move {
            let bytes = tokio::time::timeout(Duration::from_secs(22), api.download_segment(&segment.url)).await.ok()?.ok()?;
            (!bytes.is_empty()).then_some((position, bytes))
        });
    }
    let mut media = BTreeMap::new();
    let mut partial_deadline = None;
    loop {
        let next = match partial_deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, downloads.join_next()).await.ok().flatten(),
            None => downloads.join_next().await,
        };
        let Some(result) = next else { break; };
        if let Ok(Some((position, bytes))) = result {
            media.insert(position, bytes);
            partial_deadline.get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_secs(3));
        }
    }
    (batch.init, media.into_values().collect())
}

fn cache_size(path: &std::path::Path) -> u64 {
    std::fs::read_dir(path).into_iter().flatten().filter_map(|e| e.ok()).filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum()
}
async fn media(State(manager): State<Weak<PreviewManager>>, Path((token, file)): Path<(String, String)>, headers: HeaderMap) -> Response {
    if let Some(origin) = headers.get(header::ORIGIN) {
        if origin != "tauri://localhost" && origin != "http://localhost:1420" { return StatusCode::FORBIDDEN.into_response(); }
    }
    let valid_segment = file.strip_prefix("seg").and_then(|s| s.strip_suffix(".ts")).is_some_and(|n| n.len() == 9 && n.bytes().all(|c| c.is_ascii_digit()));
    if file != "index.m3u8" && !valid_segment { return StatusCode::NOT_FOUND.into_response(); }
    let Some(manager) = manager.upgrade() else { return StatusCode::GONE.into_response(); };
    let session = manager.sessions.lock().entries.values().find(|s| s.token == token && !*s.cancel.borrow()).cloned();
    let Some(session) = session else { return StatusCode::NOT_FOUND.into_response(); };
    let bytes = match tokio::fs::read(session.dir.join(&file)).await { Ok(b) => b, Err(_) => return StatusCode::NOT_FOUND.into_response() };
    let content_type = if file == "index.m3u8" { "application/vnd.apple.mpegurl" } else { "video/mp2t" };
    ([(header::CONTENT_TYPE, content_type), (header::CACHE_CONTROL, "no-store"), (header::ACCESS_CONTROL_ALLOW_ORIGIN, "tauri://localhost")], Body::from(bytes)).into_response()
}

#[cfg(test)]
mod tests {

    #[cfg(unix)]
    #[tokio::test]
    async fn stripchat_missing_key_and_cdn_404_have_distinct_diagnostics() {
        use axum::{Router, http::StatusCode, routing::get};
        use std::process::Stdio;
        let app = Router::new()
            .route("/protected.m3u8", get(|| async {
                "#EXTM3U\n#EXT-X-MOUFLON:PSCH:1:fixture\n#EXTINF:2,\n#EXT-X-MOUFLON:URI:https://cdn.test/stream_x_456.mp4\nplaceholder.mp4\n"
            }))
            .route("/plain.m3u8", get(|| async { "#EXTM3U\n#EXTINF:2,\nmissing.ts\n" }))
            .route("/missing.ts", get(|| async { StatusCode::NOT_FOUND }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = Arc::new(StreamApi::new_api_only(None, None, None).unwrap());

        let check = |playlist: &'static str| {
            let api = api.clone();
            async move {
                let mut sink = tokio::process::Command::new("/bin/cat")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap();
                let mut input = sink.stdin.take().unwrap();
                let result = feed_stripchat_preview(
                    &api, &format!("http://{address}/{playlist}"), &mut input, &AtomicUsize::new(0),
                ).await.unwrap_err();
                drop(input);
                sink.wait().await.unwrap();
                result
            }
        };
        let (missing, cdn) = tokio::time::timeout(
            Duration::from_secs(42),
            async { tokio::join!(check("protected.m3u8"), check("plain.m3u8")) },
        ).await.unwrap();
        server.abort();
        assert!(missing.terminal);
        assert_eq!(missing.message, AppError::MissingMouflonKey.to_string());
        assert!(!cdn.terminal);
        assert_eq!(cdn.message, AppError::CdnDownloadFailed.to_string());
    }

    use super::*;
    use std::cell::Cell;

    const CACHED: &str = "https://media.example.test/recording.m3u8";

    fn public_info(url: Option<&str>) -> StreamInfo {
        StreamInfo {
            is_online: true,
            is_recordable: true,
            viewers: 0,
            status: "公开秀".into(),
            thumbnail_url: None,
            playlist_url: url.map(str::to_owned),
            audio_playlist_url: None,
        }
    }

    #[test]
    fn room_lookup_uses_fresh_preview_first_and_recovers_from_403() {
        let calls = Cell::new(0);
        let existing = || {
            calls.set(calls.get() + 1);
            Some((CACHED.into(), None))
        };
        let fresh = "https://media.example.test/480p.m3u8";
        assert_eq!(select_preview_source(Ok(public_info(Some(fresh))), existing).unwrap().0, fresh);
        assert_eq!(calls.get(), 0);
        let refused = || AppError::Other("broadcasts API 返回 403 (room)".into());
        assert_eq!(select_preview_source(Err(refused()), existing).unwrap().0, CACHED);
        assert_eq!(select_preview_source(Ok(public_info(None)), existing).unwrap().0, CACHED);
        assert_eq!(calls.get(), 2);
        assert!(!select_preview_source(Err(refused()), || None).unwrap_err().terminal);
        assert!(!select_preview_source(Ok(public_info(None)), || None).unwrap_err().terminal);
    }

    #[test]
    fn rate_limited_lookup_preserves_the_reason_without_closing_an_active_preview() {
        let error = select_preview_source(Err(AppError::ChaturbateRateLimited), || None).unwrap_err();
        assert!(!error.terminal);
        assert!(error.message.contains("429"));
    }

    #[test]
    fn confirmed_nonpublic_or_unknown_room_never_uses_recording_source() {
        let unexpected_call = || panic!("A confirmed unavailable room must never reuse its old source");
        let mut private = public_info(None);
        private.is_recordable = false;
        assert!(select_preview_source(Ok(private), unexpected_call).unwrap_err().terminal);
        assert!(select_preview_source(Err(AppError::UserNotFound("room".into())), unexpected_call).unwrap_err().terminal);
        assert!(select_preview_source(Err(AppError::StreamOffline("room".into())), unexpected_call).unwrap_err().terminal);
        assert!(select_preview_source(Err(AppError::Other("API 返回 401 (room)".into())), unexpected_call).is_err());
    }

    #[tokio::test]
    async fn reduced_preview_quality_is_used_only_after_a_stripchat_retry() {
        let root = std::env::temp_dir().join(format!("str-preview-fallback-{}", rand::random::<u64>()));
        let primary: SourceResolver = Arc::new(|room| Box::pin(async move {
            if room.starts_with(CB_PREFIX) {
                Err(SourceError::terminal("Chaturbate unavailable"))
            } else {
                Err(SourceError::retry("Stripchat variant unavailable"))
            }
        }));
        let fallback_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&fallback_calls);
        let fallback: SourceResolver = Arc::new(move |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Err(SourceError::terminal("Fallback reached")) })
        });
        let manager = PreviewManager::with_resolvers(
            root.clone(), Arc::new(crate::core::emitter::NoopEmitter), primary, Some(fallback),
        ).await.unwrap();
        manager.start("room", "00000000-0000-4000-8000-000000000101").unwrap();
        manager.start("chaturbate~room", "00000000-0000-4000-8000-000000000102").unwrap();
        tokio::time::timeout(Duration::from_secs(4), async {
            while manager.active_count() != 0 {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.unwrap();
        assert_eq!(fallback_calls.load(Ordering::Relaxed), 1);
        manager.shutdown().await;
        tokio::fs::remove_dir_all(root).await.unwrap();
    }
}
