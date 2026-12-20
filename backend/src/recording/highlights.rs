//! Offline highlight analysis and export for completed recordings.
use crate::core::{
    emitter::{Emitter, EmitterExt},
    error::{AppError, Result},
    runtime,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};
use tokio::{io::AsyncReadExt, process::Command};

const LABELS: [&str; 2] = ["breasts", "genitals"];
const SCAN_PROFILE: &str = "nevermore-2.0-big-640-body-0.15-overlay-v2";
const WORK_DIRECTORY: &str = ".str-highlights";
const EXPORT_DIRECTORY: &str = "精选";

pub(crate) fn is_highlight_directory(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == WORK_DIRECTORY || name == EXPORT_DIRECTORY)
}

const FRAME_SIZE: usize = 640 * 640 * 3;
const BATCH: usize = 4;
const PROFILE_FRAMES: usize = 12;
const PROFILE_MIN_SECONDS: f64 = 30.0;
const MODEL_SCALE: &str = "scale=640:640:force_original_aspect_ratio=decrease:flags=bicubic,pad=640:640:(ow-iw)/2:(oh-ih)/2:0x727272";

#[derive(Default)]
struct Service {
    process: tokio::sync::Mutex<Option<(tokio::process::Child, String)>>,
    #[cfg(test)]
    mock_endpoint: Option<String>,
}

impl Service {
    pub async fn endpoint(&self) -> Result<String> {
        use tokio::io::{AsyncBufReadExt, BufReader};
        #[cfg(test)]
        if let Some(endpoint) = &self.mock_endpoint {
            return Ok(endpoint.clone());
        }
        let mut process = self.process.lock().await;
        if let Some((child, endpoint)) = process.as_mut()
            && child.try_wait()?.is_none()
        {
            return Ok(endpoint.clone());
        }
        let root = std::env::var_os("STR_CLIP_DETECTOR_DIR")
            .map(PathBuf::from)
            .or_else(|| crate::core::runtime::data_root().map(|dir| dir.join("clip-detector")))
            .or_else(|| {
                dirs::data_local_dir().map(|dir| dir.join("com.mia.str-recorder/clip-detector"))
            })
            .ok_or("Clip detector data directory unavailable")?;
        let python = root.join(if cfg!(windows) {
            "venv/Scripts/python.exe"
        } else {
            "venv/bin/python"
        });
        let mut child = tokio::process::Command::new(python)
            .args([
                "-I",
                "-c",
                include_str!("../../../scripts/clip_detector.py"),
            ])
            .arg(root.join("models"))
            .env("PATH", crate::core::runtime::child_path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                AppError::Other(format!(
                    "请先安装免费片段检测模型（setup-clip-detector.sh）。{e}"
                ))
            })?;
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = tokio::time::timeout(std::time::Duration::from_secs(30), lines.next_line())
            .await
            .map_err(|_| AppError::from("Detector startup timed out"))??
            .ok_or("Nevermore Big 启动失败，请运行检测模型安装脚本。")?;
        #[derive(Deserialize)]
        struct Ready {
            port: u16,
            labels: Vec<String>,
        }
        let ready: Ready = serde_json::from_str(&line)?;
        if ready.port == 0 || !LABELS.iter().all(|l| ready.labels.iter().any(|v| v == l)) {
            return Err("Missing detector labels".into());
        }
        let endpoint = format!("http://127.0.0.1:{}", ready.port);
        *process = Some((child, endpoint.clone()));
        Ok(endpoint)
    }
}

pub(crate) fn atomic_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let tmp = path.with_extension(format!("{}.pending", rand::random::<u64>()));
    let result = fs::write(&tmp, serde_json::to_vec(value)?).and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    Ok(result?)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Timeline {
    pub session: String,
    pub part: u64,
    pub(super) gaps: Vec<f64>,
    #[serde(default)]
    pub(crate) per_show_archive: bool,
    #[serde(default)]
    pub seconds: f64,
    #[serde(default)]
    pub recent_segments: VecDeque<(u32, [u8; 32])>,
}

impl Timeline {
    pub(super) fn new(session: String, part: u64, interrupted: bool) -> Self {
        Self {
            session,
            part,
            gaps: if interrupted { vec![0.0] } else { vec![] },
            per_show_archive: false,
            seconds: 0.0,
            recent_segments: VecDeque::new(),
        }
    }

    pub(super) fn save(&self, dir: &Path) -> Result<()> {
        atomic_json(&dir.join("timeline.json"), self)
    }

    pub(super) fn segment(
        &mut self,
        dir: &Path,
        duration: f64,
        gap: bool,
        fingerprint: (u32, [u8; 32]),
    ) -> Result<()> {
        if gap {
            self.gaps.push(self.seconds);
        }
        self.seconds += duration;
        if self.recent_segments.len() >= 32 {
            self.recent_segments.pop_front();
        }
        self.recent_segments.push_back(fingerprint);
        self.save(dir)
    }

    pub(crate) fn for_directory(dir: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(dir.join("timeline.json")).ok()?).ok()
    }

    pub(super) fn attach(&self, dir: &Path, format: &str) -> Result<()> {
        atomic_json(&sidecar(&dir.with_extension(format), "timeline"), self)
    }

    pub fn from_video(path: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(sidecar(path, "timeline")).ok()?).ok()
    }
}

fn sidecar(path: &Path, name: &str) -> PathBuf {
    let filename = path.file_name().unwrap_or_default().to_string_lossy();
    super::show_archive::sidecar_path(path, &format!(".{filename}.{name}"))
}

pub fn protect_source(path: &Path) -> Result<()> {
    fs::write(sidecar(path, "preserve"), [])?;
    Ok(())
}

pub fn source_protected(path: &Path) -> bool {
    sidecar(path, "preserve").is_file()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub sources: Vec<PathBuf>,
    pub phase: String,
    pub progress: u32,
    pub detail: Option<String>,
    pub output: Option<PathBuf>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    covered_seconds: f64,
    #[serde(default)]
    covered_parts: usize,
    #[serde(default)]
    attempt_at: i64,
    #[serde(default)]
    automatic: bool,
    #[serde(default)]
    final_export: bool,
    #[serde(default)]
    pub day: Option<super::archive::Day>,
    #[serde(default)]
    pub previous_highlights: Vec<PathBuf>,
    #[serde(default)]
    pub show_archive: Option<super::show_archive::ShowArchive>,
    #[serde(default)]
    pub recording_output: Option<PathBuf>,
    #[serde(default)]
    archive_finalized: bool,
}

impl Job {
    pub(super) fn covered_seconds(&self) -> f64 { self.covered_seconds }
}

pub(super) struct Highlights {
    active: Mutex<HashMap<String, Job>>,
    workers: tokio::sync::Semaphore,
    paused: tokio::sync::watch::Sender<bool>,
    model: Service,
}

impl Default for Highlights {
    fn default() -> Self {
        Self {
            active: Mutex::new(HashMap::new()),
            workers: tokio::sync::Semaphore::new(2),
            paused: tokio::sync::watch::channel(false).0,
            model: Service::default(),
        }
    }
}

pub fn validate_sources(output: &Path, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if paths.is_empty() {
        return Err("请选择已完成的录像".into());
    }
    let root = output.canonicalize()?;
    let mut sources = Vec::new();
    for path in paths {
        let path = crate::commands::recording_cmd::completed_recording_path(&root, &path)?;
        if super::archive::is_daily_export(&path)
            || path.ancestors().take_while(|p| *p != root).any(is_highlight_directory) {
            return Err("请选择原录像".into());
        }
        if !sources.contains(&path) {
            sources.push(path);
        }
    }
    let first = sources.first().unwrap();
    if !sources.iter().all(|path| path.parent() == first.parent()) {
        return Err("请选择同一录制组的录像".into());
    }
    let timelines: Vec<_> = sources.iter().map(|p| Timeline::from_video(p)).collect();
    if sources.len() > 1 {
        if let Some(t) = timelines.first().and_then(|t| t.as_ref()) {
            if timelines
                .iter()
                .any(|part| part.as_ref().is_none_or(|part| part.session != t.session))
            {
                return Err("请选择同一录制组的录像".into());
            }
            sources.sort_by_key(|path| Timeline::from_video(path).map(|p| p.part));
        } else {
            let key = |p: &Path| super::naming::parse(p.file_stem()?.to_str()?);
            let Some((stamp, Some(_))) = key(first) else {
                return Err("请选择同一录制组的录像".into());
            };
            if sources
                .iter()
                .any(|p| !matches!(key(p), Some((value, Some(_))) if value == stamp))
            {
                return Err("请选择同一录制组的录像".into());
            }
            sources.sort_by_key(|p| key(p).and_then(|(_, part)| part));
        }
    }
    Ok(sources)
}

impl Highlights {
    pub(super) fn paused(&self) -> bool {
        *self.paused.borrow()
    }

    pub(super) fn set_paused(&self, paused: bool) {
        let _admission = self.active.lock();
        self.paused.send_replace(paused);
    }

    pub(super) fn is_idle(&self) -> bool {
        self.active.lock().is_empty()
    }

    pub(super) fn restart_cancelled(
        &self, output: &Path, emitter: &Arc<dyn Emitter>,
    ) -> (Vec<Job>, Vec<String>) {
        let mut jobs = Vec::new();
        let mut errors = Vec::new();
        let cancelled = self.list(output).into_iter().filter(|job| job.phase == "cancelled");
        for mut job in cancelled {
            if job.id.len() != 64 || !job.id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                errors.push("无法重启标识无效的精选任务。".into());
                continue;
            }
            let mut live = self.active.lock();
            if self.paused() || live.contains_key(&job.id) { continue; }
            let result = (|| -> Result<()> {
                let root = output.canonicalize()?;
                let prepared = job.show_archive.is_some() && job.final_export
                    && super::show_archive::prepared(&super::show_archive::transaction(&root, &job.id))?.is_some();
                if !prepared {
                    for path in &job.sources {
                        crate::commands::recording_cmd::completed_recording_path(&root, path)?;
                    }
                }
                job.phase = "waiting".into();
                job.progress = 0;
                job.detail = None;
                self.write(&root, &job, emitter)
            })();
            match result {
                Ok(()) => {
                    live.insert(job.id.clone(), job.clone());
                    jobs.push(job);
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
        (jobs, errors)
    }

    fn work_root(output: &Path) -> PathBuf {
        output.join(WORK_DIRECTORY)
    }

    fn manifest(output: &Path, id: &str) -> PathBuf {
        Self::work_root(output).join(format!("{id}.json"))
    }

    fn export_directory(output: &Path, sources: &[PathBuf]) -> Result<PathBuf> {
        let root = output.canonicalize()?;
        let room = sources.first().and_then(|source| source.parent())
            .ok_or("Missing highlight source directory")?.canonicalize()?;
        if !room.starts_with(&root)
            || room.ancestors().take_while(|p| *p != root).any(is_highlight_directory)
            || sources.iter().any(|p| p.parent().and_then(|p| p.canonicalize().ok()).as_ref() != Some(&room))
        {
            return Err("精选必须保存到原录像对应的直播间。".into());
        }
        let directory = room.join(EXPORT_DIRECTORY);
        fs::create_dir_all(&directory)?;
        if directory.canonicalize()? != directory {
            return Err("精选目录不能是符号链接。".into());
        }
        Ok(directory)
    }

    #[cfg(test)]
    pub(super) fn migrate_legacy_exports(&self, output: &Path, emitter: &Arc<dyn Emitter>) {
        // Startup migration and job admission share this lock.
        let active = self.active.lock();
        let work = Self::work_root(output);
        let Ok(work_dir) = work.canonicalize() else { return };
        let Ok(entries) = fs::read_dir(&work) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") { continue; }
            let Ok(bytes) = fs::read(&path) else { continue };
            let Ok(mut job) = serde_json::from_slice::<Job>(&bytes) else { continue };
            if active.contains_key(&job.id)
                || job.id.len() != 64 || !job.id.bytes().all(|byte| byte.is_ascii_hexdigit())
                || path.file_stem().and_then(|stem| stem.to_str()) != Some(job.id.as_str())
            {
                continue;
            }
            let Some(old) = job.output.take() else { continue };
            let Some(name) = old.file_name() else { continue };
            if old.parent().and_then(|parent| parent.canonicalize().ok()).as_ref() != Some(&work_dir)
                || !old.symlink_metadata().is_ok_and(|meta| meta.is_file())
                || old.extension().is_none_or(|ext| ext != "mp4")
            {
                continue;
            }

            let moved = (|| -> Result<()> {
                let directory = Self::export_directory(output, &job.sources)?;
                let dest = link_export(&old, &directory.join(name))?;
                let commit = (|| -> Result<()> {
                    let meta = crate::recording::meta::read_meta(&old);
                    if let Some(meta) = meta {
                        crate::recording::meta::write_meta(&dest, &meta);
                    } else {
                        mark_export_complete(&dest, &job.sources[0]);
                    }
                    if crate::recording::meta::read_meta(&dest).is_none() {
                        return Err("Could not write migrated highlight metadata".into());
                    }
                    job.output = Some(dest.clone());
                    atomic_json(&path, &job)
                })();
                if let Err(error) = commit {
                    let _ = fs::remove_file(&dest);
                    crate::recording::meta::delete_meta(&dest);
                    return Err(error);
                }
                emitter.emit("highlights-status", &job);
                fs::remove_file(&old)?;
                crate::recording::meta::delete_meta(&old);
                Ok(())
            })();
            if let Err(error) = moved {
                tracing::warn!("Could not migrate highlight {}: {error}", job.id);
            }
        }
    }

    pub fn list(&self, output: &Path) -> Vec<Job> {
        let live = self.active.lock();
        fs::read_dir(Self::work_root(output))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
            .filter_map(|entry| {
                let mut job: Job = serde_json::from_slice(&fs::read(entry.path()).ok()?).ok()?;
                if let Some(active) = live.get(&job.id) {
                    return Some(active.clone());
                }
                if matches!(job.phase.as_str(), "waiting" | "analysis" | "export" | "cleanup") {
                    job.phase = "failed".into();
                    job.detail = Some("任务已中断，可重新生成。".into());
                }
                if job.output.as_ref().is_some_and(|path| !path.is_file()) {
                    if job.phase != "cancelled" {
                        job.phase = "failed".into();
                        job.detail = Some("精选视频已移动或删除，可重新生成。".into());
                    }
                    job.output = None;
                }
                Some(job)
            })
            .collect()
    }

    fn make_job(sources: Vec<PathBuf>) -> Job {
        let mut hash = Sha256::new();
        for p in &sources {
            hash.update(p.as_os_str().as_encoded_bytes());
            hash.update([0]);
        }
        let id = hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Job {
            id,
            sources,
            phase: "waiting".into(),
            progress: 0,
            detail: None,
            output: None,
            session_id: None,
            covered_seconds: 0.0,
            covered_parts: 0,
            attempt_at: 0,
            automatic: false, final_export: false, day: None, previous_highlights: vec![], show_archive: None, recording_output: None, archive_finalized: false,
        }
    }

    pub(super) fn broadcast_job(&self, output: &Path, session: &str) -> Option<Job> {
        let id = Self::broadcast_id(session);
        let bytes = fs::read(Self::manifest(output, &id)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn broadcast_id(session: &str) -> String {
        Sha256::digest(format!("show:{session}").as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
    }

    pub(super) fn enqueue_broadcast(
        &self, output: &Path, room: &str, session: &str, sources: Vec<PathBuf>,
        seconds: f64, final_export: bool, force: bool, emitter: &Arc<dyn Emitter>,
    ) -> Result<Option<Job>> {
        self.enqueue_archive(output, room, session, sources, seconds, final_export, force, None, emitter)
    }

    pub(super) fn enqueue_archive(
        &self, output: &Path, room: &str, session: &str, sources: Vec<PathBuf>,
        seconds: f64, final_export: bool, force: bool, day: Option<&super::archive::Day>,
        emitter: &Arc<dyn Emitter>,
    ) -> Result<Option<Job>> {
        let root = output.canonicalize()?;
        let id = Self::broadcast_id(session);
        let mut live = self.active.lock();
        if self.paused() { return Ok(None); }
        if live.contains_key(&id) { return Ok(None); }
        let previous = self.broadcast_job(&root, session);
        let recovery = super::show_archive::prepared(&super::show_archive::transaction(&root, &id))?.is_some();
        let now = chrono::Utc::now().timestamp();
        if previous.as_ref().is_some_and(|job|
            !force && (job.archive_finalized || job.phase == "cancelled" || job.phase == "failed" && now - job.attempt_at < 300
                || (!final_export && job.sources == sources
                    && matches!(job.phase.as_str(), "done" | "empty"))))
        {
            return Ok(None);
        }
        let mut job = previous.unwrap_or_else(|| Self::make_job(sources.clone()));
        if job.archive_finalized {
            let source = job.recording_output.clone().ok_or("完整录像路径缺失")?;
            if !force || !source.is_file() { return Ok(None); }
            job.sources = vec![source];
            job.final_export = false;
        } else {
            job.final_export |= final_export || recovery;
            if !recovery { job.sources = sources; }
        }
        if job.sources.is_empty() { return Ok(None); }
        if !recovery {
            for source in &job.sources { protect_source(source)?; }
        }
        if live.values().any(|other| other.sources.iter().any(|p| job.sources.contains(p))) {
            return Ok(None);
        }
        if job.show_archive.is_none() {
            job.show_archive = Some(if let Some(day) = day {
                let started = super::meta::read_meta(&job.sources[0]).ok_or("缺少录像开始时间")?.started_at;
                super::show_archive::ShowArchive::reserve_day(&root, day, &id, &started)?
            } else {
                super::show_archive::ShowArchive::reserve(&root, room, session, &id)?
            });
        }
        job.id = id;
        if let Some(day) = day { job.day = Some(day.clone()); }
        job.session_id = Some(session.into());
        job.phase = "waiting".into();
        job.progress = 0;
        job.detail = None;
        job.automatic = !force;
        job.attempt_at = now;
        if !recovery && !job.archive_finalized { job.covered_seconds = seconds; }
        self.write(&root, &job, emitter)?;
        live.insert(job.id.clone(), job.clone());
        Ok(Some(job))
    }

    pub(super) fn clean_completed_archives(&self, output: &Path) {
        let Ok(root) = output.canonicalize() else { return };
        use super::show_archive::{discard_nested_copies, place_in_room};
        for mut job in self.list(&root).into_iter().filter(|job| job.archive_finalized) {
            let Some(archive) = job.show_archive.clone() else { continue };
            let result = (|| -> Result<()> {
                if archive.in_room_root() {
                    return discard_nested_copies(&root, &archive, &job.id);
                }
                // An old daily highlight alone does not establish a completed broadcast.
                if job.recording_output.as_ref() != Some(&archive.recording) {
                    return Ok(());
                }
                let has_highlight = match job.phase.as_str() {
                    "done" if job.output.as_ref() == Some(&archive.highlight) => true,
                    "empty" if job.output.is_none() && !archive.highlight.exists() => false,
                    _ => return Ok(()),
                };
                let rooted = place_in_room(&root, &archive, &job.id, has_highlight)?;
                job.recording_output = Some(rooted.recording.clone());
                job.output = has_highlight.then(|| rooted.highlight.clone());
                job.show_archive = Some(rooted.clone());
                atomic_json(&Self::manifest(&root, &job.id), &job)?;
                discard_nested_copies(&root, &rooted, &job.id)
            })();
            if let Err(error) = result {
                tracing::warn!("Could not clean completed archive {}: {error}", job.id);
            }
        }
    }

    pub(super) fn recoverable_broadcasts(&self, output: &Path) -> Vec<Job> {
        self.list(output).into_iter().filter(|job| job.show_archive.is_some()
            && job.final_export && !job.archive_finalized).collect()
    }

    pub(super) fn remove_duplicate_archive_inputs(&self, root: &Path, day: &super::archive::Day, sources: &mut Vec<PathBuf>) {
        let mut redundant = Vec::new();
        for job in self.list(root).into_iter().filter(|job| job.day.is_none()) {
            let Some(archive) = job.show_archive else { continue };
            if archive.directory.parent() != Some(day.directory(root).as_path()) || job.sources.is_empty() {
                continue;
            }
            if !job.archive_finalized && job.sources.iter().any(|source| !source.is_file())
                && super::show_archive::transaction(root, &job.id).join("ready.json").is_file()
            {
                // Let the earlier transaction finish retiring its inputs before combining its export.
                sources.clear();
                return;
            }
            if job.sources.iter().all(|source| sources.contains(source))
                && let Ok(exports) = archive.room_exports()
            {
                redundant.push(exports.recording);
            }
        }
        sources.retain(|path| !redundant.contains(path));
    }

    fn replaced_day_outputs(&self, root: &Path, day: &super::archive::Day, sources: &[PathBuf]) -> Vec<PathBuf> {
        let directory = day.directory(root);
        let mut outputs = Vec::new();
        for job in self.list(root) {
            let Some(archive) = &job.show_archive else {
                if job.output.as_ref() == Some(&day.export(root))
                    && !job.sources.is_empty() && job.sources.iter().all(|source| sources.contains(source))
                {
                    outputs.extend(job.output);
                }
                continue;
            };
            if job.day.is_some() || archive.directory.parent() != Some(directory.as_path()) {
                continue;
            }
            let covered = !job.sources.is_empty() && job.sources.iter().all(|source| sources.contains(source));
            if !covered { continue; }
            if job.output.as_ref() == Some(&archive.highlight) {
                outputs.push(archive.highlight.clone());
                outputs.extend(super::show_archive::legacy_slot_markers(archive, &job.id));
            }
            let transaction = super::show_archive::transaction(root, &job.id);
            if super::show_archive::linked_recording(archive, &transaction) {
                outputs.push(archive.recording.clone());
            }
        }
        outputs.sort();
        outputs.dedup();
        outputs
    }

    #[cfg(test)]
    fn legacy_day(root: &Path, job: &Job) -> Option<super::archive::Day> {
        super::archive::known_day(root, job.sources.first()?, job.session_id.as_deref())
    }

    #[cfg(test)]
    pub(super) fn enqueue_day(
        &self, output: &Path, day: &super::archive::Day, force: bool, emitter: &Arc<dyn Emitter>,
    ) -> Result<Option<Job>> {
        use super::archive;
        let root = output.canonicalize()?;
        let directory = day.directory(&root);
        let mut originals: Vec<_> = archive::entries(&directory)
            .filter(|path| archive::is_video(path) && !archive::is_daily_export(path)
                && !Timeline::from_video(path).is_some_and(|t| t.per_show_archive))
            .filter_map(|path| crate::commands::recording_cmd::completed_recording_path(&root, &path).ok())
            .collect();
        let mut fallback = HashMap::<String, Job>::new();
        for job in self.list(&root) {
            if job.day.is_some() || job.show_archive.is_some() || Self::legacy_day(&root, &job).as_ref() != Some(day)
                || !job.sources.iter().any(|source| !source.is_file()) {
                continue;
            }
            let Some(export) = job.output.as_ref() else { continue };
            if export.symlink_metadata().is_err() || export.canonicalize().ok().as_ref() != Some(export)
                || !export.starts_with(&root) || archive::is_daily_export(export) {
                continue;
            }
            let key = job.session_id.clone().or_else(|| job.sources.first()
                .and_then(|source| source.file_stem()?.to_str()?.rsplit_once("_part").map(|(stem, _)| stem.to_owned())))
                .unwrap_or_else(|| job.id.clone());
            if fallback.get(&key).is_none_or(|previous| (job.sources.len(), job.attempt_at, &job.id)
                > (previous.sources.len(), previous.attempt_at, &previous.id)) {
                fallback.insert(key, job);
            }
        }
        let mut inputs = Vec::new();
        let mut previous_highlights = Vec::new();
        for job in fallback.into_values() {
            originals.retain(|path| !job.sources.contains(path)
                && !Timeline::from_video(path).is_some_and(|timeline| Some(&timeline.session) == job.session_id.as_ref()));
            let export = job.output.unwrap();
            let time = job.session_id.as_deref().and_then(archive::session_time).map(str::to_owned)
                .or_else(|| crate::recording::meta::read_meta(&export).map(|meta| meta.started_at))
                .unwrap_or_default();
            inputs.push((time, 0, export.clone()));
            previous_highlights.push(export);
        }
        for path in originals {
            let meta = crate::recording::meta::read_meta(&path);
            let timeline = Timeline::from_video(&path);
            let time = timeline.as_ref().and_then(|t| archive::session_time(&t.session)).map(str::to_owned)
                .or_else(|| meta.as_ref().and_then(|m| m.group_started_at.clone()))
                .or_else(|| meta.as_ref().map(|m| m.started_at.clone())).unwrap_or_default();
            let part = timeline.as_ref().map(|t| t.part)
                .or_else(|| meta.as_ref().and_then(|m| m.part_index.map(u64::from))).unwrap_or(0);
            inputs.push((time, part, path));
        }
        inputs.sort_by(|a, b| {
            let time = |value: &str| chrono::DateTime::parse_from_rfc3339(value).ok().map(|date| date.timestamp_millis());
            time(&a.0).cmp(&time(&b.0)).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2))
        });
        let sources: Vec<_> = inputs.into_iter().map(|(_, _, path)| path).collect();
        if sources.is_empty() { return Ok(None); }
        previous_highlights.sort();
        let digest = Sha256::digest(format!("day:{}/{}", day.room, day.date).as_bytes());
        let id: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut live = self.active.lock();
        if self.paused() { return Ok(None); }
        if live.contains_key(&id) { return Ok(None); }
        let previous = fs::read(Self::manifest(&root, &id)).ok()
            .and_then(|bytes| serde_json::from_slice::<Job>(&bytes).ok());
        let now = chrono::Utc::now().timestamp();
        if !force && previous.as_ref().is_some_and(|job|
            job.phase == "cancelled" || job.sources == sources && job.previous_highlights == previous_highlights &&
            (job.phase == "empty" || job.phase == "done" && job.output.as_ref().is_some_and(|p| p.is_file())
                || job.phase == "failed" && now - job.attempt_at < 300)) {
            return Ok(None);
        }
        for source in sources.iter().filter(|path| !previous_highlights.contains(path)) {
            protect_source(source)?;
        }
        let mut job = Self::make_job(sources);
        job.id = id;
        job.day = Some(day.clone());
        job.attempt_at = now;
        job.previous_highlights = previous_highlights;
        job.output = previous.and_then(|job| job.output);
        self.write(&root, &job, emitter)?;
        live.insert(job.id.clone(), job.clone());
        Ok(Some(job))
    }

    #[cfg(test)]
    pub fn enqueue_show(
        &self,
        output: &Path,
        show: &super::shows::Show,
        sources: Vec<PathBuf>,
        seconds: f64,
        automatic_checkpoint: Option<bool>,
        emitter: &Arc<dyn Emitter>,
    ) -> Result<Option<Job>> {
        let digest = Sha256::digest(show.id.as_bytes());
        let id: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut live = self.active.lock();
        if self.paused() { return Ok(None); }
        if live.contains_key(&id) {
            return Ok(None);
        }
        let previous = fs::read(Self::manifest(output, &id))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Job>(&bytes).ok());
        let mut job = previous.unwrap_or_else(|| {
            let mut job = Self::make_job(Vec::new());
            job.id = id;
            job.session_id = Some(show.id.clone());
            job
        });
        if sources.is_empty() || live.values().any(|other| other.sources.iter().any(|path| sources.contains(path))) { return Ok(None); }
        let final_export = automatic_checkpoint.is_some() && show.dated_highlights && show.all_parts_ready(&sources);
        if final_export && job.final_export && matches!(job.phase.as_str(), "done" | "empty") {
            return Ok(None);
        }
        if !final_export && automatic_checkpoint.is_some_and(|offline| !checkpoint_due(
            seconds, sources.len(), job.covered_seconds, job.covered_parts, offline,
        )) {
            return Ok(None);
        }
        let now = chrono::Utc::now().timestamp();
        if automatic_checkpoint.is_some() && job.phase == "failed" && now - job.attempt_at < 5 * 60 {
            return Ok(None);
        }

        for source in &sources {
            protect_source(source)?;
        }
        job.automatic = automatic_checkpoint.is_some() && show.dated_highlights;
        job.final_export = final_export;
        job.sources = sources;
        job.attempt_at = now;
        job.phase = "waiting".into();
        job.progress = 0;
        job.detail = None;
        self.write(output, &job, emitter)?;
        live.insert(job.id.clone(), job.clone());
        Ok(Some(job))
    }

    fn write(&self, output: &Path, job: &Job, emitter: &Arc<dyn Emitter>) -> Result<()> {
        fs::create_dir_all(Self::work_root(output))?;
        atomic_json(&Self::manifest(output, &job.id), job)?;
        emitter.emit("highlights-status", job);
        Ok(())
    }

    pub fn enqueue(
        &self,
        output: &Path,
        sources: Vec<PathBuf>,
        emitter: &Arc<dyn Emitter>,
    ) -> Result<Option<Job>> {
        let mut job = Self::make_job(sources);
        let mut live = self.active.lock();
        if self.paused() { return Ok(None); }
        if live.contains_key(&job.id) { return Ok(None); }
        if live.values().any(|other| other.sources.iter().any(|p| job.sources.contains(p))) {
            return Err("原录像正在生成精选，请稍后重试。".into());
        }
        job.output = fs::read(Self::manifest(output, &job.id)).ok()
            .and_then(|bytes| serde_json::from_slice::<Job>(&bytes).ok())
            .and_then(|previous| previous.output);
        for source in &job.sources {
            protect_source(source)?;
        }
        self.write(output, &job, emitter)?;
        live.insert(job.id.clone(), job.clone());
        Ok(Some(job))
    }

    fn update(
        &self,
        output: &Path,
        job: &mut Job,
        phase: &str,
        progress: u32,
        emitter: &Arc<dyn Emitter>,
    ) {
        job.phase = phase.into();
        job.progress = progress;
        self.active.lock().insert(job.id.clone(), job.clone());
        if let Err(error) = self.write(output, job, emitter) {
            tracing::error!("Failed to write highlight job state: {error}");
        }
    }

    #[cfg(test)]
    pub async fn run(
        &self,
        output: &Path,
        job: Job,
        seconds: Option<f64>,
        emitter: &Arc<dyn Emitter>,
    ) {
        self.run_with_state(output, job, seconds, emitter, None).await;
    }

    pub(super) async fn run_with_state(
        &self, output: &Path, mut job: Job, seconds: Option<f64>,
        emitter: &Arc<dyn Emitter>, state: Option<&crate::config::settings::AppState>,
    ) {
        let mut paused = self.paused.subscribe();
        let work = Self::work_root(output).join(&job.id);
        let result = tokio::select! {
            biased;
            _ = paused.wait_for(|value| *value) => None,
            result = async {
                let _permit = self.workers.acquire().await
                    .expect("highlight worker pool remains open");
                if work.exists() {
                    fs::remove_dir_all(&work)?;
                }
                fs::create_dir_all(&work)?;
                if let Some(archive) = job.show_archive.clone().filter(|_| job.final_export && !job.archive_finalized) {
                    let root = output.canonicalize()?;
                    let transaction = super::show_archive::transaction(&root, &job.id);
                    let mut prepared = if let Some(state) = super::show_archive::prepared(&transaction)? {
                        state
                    } else {
                        self.update(output, &mut job, "cleanup", 0, emitter);
                        let replaced = job.day.as_ref().map(|day| self.replaced_day_outputs(&root, day, &job.sources)).unwrap_or_default();
                        let prepared = super::show_archive::prepare(&root, &transaction, job.session_id.as_deref()
                            .ok_or("缺少场次 ID")?, &job.sources, job.day.as_ref(), &replaced).await?;
                        let merged = transaction.join("whole.mp4");
                        let result = self.process(output, &work, &mut job, emitter, Some(&merged)).await?;
                        super::show_archive::stage_highlight(&transaction, prepared, result.as_deref(), job.output.as_deref())?
                    };
                    self.update(output, &mut job, "cleanup", 70, emitter);
                    let finished = super::show_archive::finish(&root, &archive, &job.id, &transaction, &mut prepared, state);
                    if crate::commands::recording_cmd::completed_recording_path(&root, &archive.recording).is_ok() {
                        job.recording_output = Some(archive.recording.clone());
                    }
                    if prepared.has_highlight
                        && super::show_archive::published_highlight(&archive, &transaction)
                    {
                        job.output = Some(archive.highlight.clone());
                    }
                    finished?;
                    let rooted = archive.room_exports()?;
                    job.recording_output = Some(rooted.recording.clone());
                    let highlight = prepared.has_highlight.then(|| rooted.highlight.clone());
                    job.show_archive = Some(rooted);
                    job.archive_finalized = true;
                    job.output = None;
                    Ok(highlight)
                } else {
                    self.process(output, &work, &mut job, emitter, None).await
                }
            } => Some(result),
        };
        if result.as_ref().is_some_and(|value| value.is_ok())
            && let Some(seconds) = seconds
        {
            job.covered_seconds = job.covered_seconds.max(seconds);
            job.covered_parts = job.sources.len();
        }
        match result {
            None => {
                job.detail = None;
                let progress = job.progress;
                self.update(output, &mut job, "cancelled", progress, emitter);
            }
            Some(Ok(None)) => {
                job.output = job.output.take().filter(|path| path.is_file());
                self.update(output, &mut job, "empty", 100, emitter);
            }
            Some(Ok(Some(path))) => {
                job.output = Some(path);
                self.update(output, &mut job, "done", 100, emitter);
            }
            Some(Err(error)) => {
                job.detail = Some(error.to_string());
                let progress = job.progress;
                self.update(output, &mut job, "failed", progress, emitter);
            }
        }
        let _ = fs::remove_dir_all(work);
        if job.archive_finalized && job.final_export
            && fs::read(Self::manifest(output, &job.id)).ok()
                .and_then(|bytes| serde_json::from_slice::<Job>(&bytes).ok())
                .is_some_and(|saved| saved.archive_finalized)
        {
            if let Some(archive) = &job.show_archive
                && let Ok(root) = output.canonicalize()
                && let Err(error) = super::show_archive::discard_nested_copies(&root, archive, &job.id)
            {
                tracing::warn!("Could not clear intermediate archive {}: {error}", job.id);
            }
            let _ = fs::remove_dir_all(super::show_archive::transaction(output, &job.id));
        }
        self.active.lock().remove(&job.id);
    }

    async fn process(
        &self,
        output: &Path,
        work: &Path,
        job: &mut Job,
        emitter: &Arc<dyn Emitter>,
        merged: Option<&Path>,
    ) -> Result<Option<PathBuf>> {
        self.update(output, job, "analysis", 0, emitter);
        let mut endpoint = None;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        let mut media = Vec::new();
        if let Some(merged) = merged {
            media.push(Media::read(merged).await?);
        } else {
            for source in &job.sources {
                media.push(Media::read(source).await?);
            }
        }
        let total = media.iter().map(|m| m.duration).sum::<f64>();
        let mut offset = 0.0;
        let mut gate = Gate::default();
        let mut percent = 0;
        for index in 0..media.len() {
            let item = &media[index];
            if index > 0
                && (job.previous_highlights.contains(&item.path)
                    || job.previous_highlights.contains(&media[index - 1].path)
                    || !item.follows(&media[index - 1]))
            {
                gate.boundary(offset);
            }
            let mut boundaries = item
                .timeline
                .as_ref()
                .map(|t| t.gaps.iter().copied().peekable());
            let mut consume = |seconds, hit| {
                while let Some(gaps) = boundaries.as_mut() {
                    if !gaps.peek().is_some_and(|gap| *gap <= seconds) {
                        break;
                    }
                    gate.boundary(offset + gaps.next().unwrap());
                }
                gate.sample(offset + seconds, hit);
            };
            let cached = (job.session_id.is_some() || job.day.is_some()).then_some(()).and_then(|_| {
                let file = Self::work_root(output).join(format!("{}-scan-{index}.cache", job.id));
                ScanCache::read(&file, &item.path)
                    .ok()
                    .map(|frames| (file, frames))
            });
            if let Some((_, frames)) = cached {
                for (i, frame) in frames.into_iter().enumerate() {
                    consume(i as f64 / 2.0, frame == b'1');
                }
            } else {
                if endpoint.is_none() {
                    endpoint = Some(self.model.endpoint().await?);
                }
                let mut frames = Vec::new();
                scan(
                    item,
                    &client,
                    endpoint.as_deref().unwrap(),
                    |seconds, hit| {
                        frames.push(if hit { b'1' } else { b'0' });
                        consume(seconds, hit);
                        let progress =
                            (((offset + seconds) / total) * 100.0).clamp(0.0, 99.0) as u32;
                        if progress != percent {
                            self.update(output, job, "analysis", progress, emitter);
                            percent = progress;
                        }
                    },
                )
                .await?;
                if job.session_id.is_some() || job.day.is_some() {
                    let file =
                        Self::work_root(output).join(format!("{}-scan-{index}.cache", job.id));
                    ScanCache::write(&file, &item.path, frames)?;
                }
            }
            if let Some(gap) = boundaries
                .and_then(|mut gaps| gaps.next())
                .filter(|gap| *gap <= item.duration)
            {
                gate.boundary(offset + gap);
            }
            offset += item.duration;
        }
        gate.boundary(total);
        if gate.ranges.is_empty() {
            return Ok(None);
        }
        let cuts = plan_cuts(&media, &gate.ranges);
        if cuts.is_empty() {
            return Ok(None);
        }
        self.update(output, job, "export", 0, emitter);
        let canvas = (
            media[cuts[0].0].width.max(2) & !1,
            media[cuts[0].0].height.max(2) & !1,
        );
        let mut list = String::new();
        let mut expected = 0.0;
        let mut retained = 0;
        let mut skipped = 0;
        for (i, &(index, start, duration)) in cuts.iter().enumerate() {
            let name = format!("clip-{i:06}.mp4");
            let clip = work.join(&name);
            encode(&media[index], &clip, start, duration, canvas).await?;
            if has_video_track(&clip).await? {
                list.push_str(&format!("file '{name}'\n"));
                expected += duration;
                retained += 1;
            } else {
                skipped += 1;
                tracing::warn!(
                    source = %media[index].path.display(), start, duration,
                    "Skipping highlight clip without a video track"
                );
            }
            self.update(
                output,
                job,
                "export",
                ((i + 1) * 100 / cuts.len()) as u32,
                emitter,
            );
        }
        if skipped != 0 {
            job.detail = Some(format!("已跳过 {skipped} 个缺少视频轨的片段。"));
        }
        if retained == 0 {
            if merged.is_some() {
                return Err("命中的精选片段均无视频轨，原分卷已保留。".into());
            }
            return Ok(None);
        }
        let playlist = work.join("concat.txt");
        fs::write(&playlist, list)?;
        let temporary = work.join("output.mp4");
        let mut ffmpeg = ffmpeg();
        ffmpeg
            .args(["-f", "concat", "-safe", "1", "-i"])
            .arg(playlist)
            .args(["-c", "copy", "-movflags", "+faststart"])
            .arg(&temporary);
        checked(ffmpeg, "合并精选片段").await?;
        let final_media = Media::read(&temporary).await?;
        if final_media.video_codec != "h264"
            || final_media.audio_codec.as_deref() != Some("aac")
            || (expected - final_media.duration).abs() > (0.1 * retained as f64 + 0.5)
        {
            return Err("精选文件音视频校验失败".into());
        }
        let mut verify = ffmpeg_command();
        verify
            .args(["-xerror", "-i"])
            .arg(&temporary)
            .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"]);
        checked(verify, "验证精选文件可解码").await?;
        if job.show_archive.is_some() && job.final_export && !job.archive_finalized {
            return Ok(Some(temporary));
        }
        Self::publish_export(output, job, &temporary)
    }

    fn publish_export(output: &Path, job: &Job, temporary: &Path) -> Result<Option<PathBuf>> {
        if let Some(archive) = &job.show_archive {
            let root = output.canonicalize()?;
            archive.verify(&root, &job.id)?;
            let destination = &archive.highlight;
            super::show_archive::publish_preview(temporary, destination)?;
            mark_export_complete(destination, &job.sources[0]);
            return Ok(Some(destination.clone()));
        }
        if let Some(day) = &job.day {
            let root = output.canonicalize()?;
            let dest = day.export(&root);
            let directory = day.directory(&root);
            fs::create_dir_all(&directory)?;
            if directory.canonicalize()? != directory { return Err("日期目录已变更".into()); }
            if dest.symlink_metadata().is_ok() {
                let recorded = job.output.as_ref() == Some(&dest);
                if !recorded || !dest.symlink_metadata()?.is_file() {
                    return Err("当天精选文件名已被其他文件占用。".into());
                }
                fs::rename(temporary, &dest)?;
            } else {
                fs::hard_link(temporary, &dest)?;
            }
            mark_export_complete(&dest, &job.sources[0]);
            return Ok(Some(dest));
        }
        let stem = job.sources[0]
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy();
        let filename = if job.session_id.is_some() {
            format!("show-{}-highlights.mp4", &job.id[..24])
        } else {
            format!("{stem}-highlights-{}.mp4", &job.id[..12])
        };
        let mut directory = Self::export_directory(output, &job.sources)?;
        if job.automatic {
            directory.push(chrono::Local::now().format("%Y-%m-%d").to_string());
            fs::create_dir_all(&directory)?;
            if directory.canonicalize()? != directory { return Err("日期目录已变更".into()); }
        }
        let dest = if let Some(previous) = job.output.as_ref().filter(|path| {
            path.parent() == Some(directory.as_path())
                && path.extension().is_some_and(|ext| ext == "mp4")
        }) {
            // Replace only this job's own previous export after the new file passes validation.
            fs::rename(temporary, previous)?;
            previous.clone()
        } else {
            link_export(temporary, &directory.join(filename))?
        };
        mark_export_complete(&dest, &job.sources[0]);
        Ok(Some(dest))
    }
}

fn link_export(source: &Path, preferred: &Path) -> Result<PathBuf> {
    match fs::hard_link(source, preferred) {
        Ok(()) => Ok(preferred.to_path_buf()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let stem = preferred.file_stem().unwrap_or_default().to_string_lossy();
            let unique = preferred.with_file_name(format!("{stem}-{:016x}.mp4", rand::random::<u64>()));
            fs::hard_link(source, &unique)?;
            Ok(unique)
        }
        Err(error) => Err(error.into()),
    }
}

pub(super) fn mark_export_complete(path: &Path, source: &Path) {
    let started = crate::recording::meta::read_meta(source).map(|m| m.started_at)
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
    crate::recording::meta::ensure_meta(path, &started);
    crate::recording::meta::set_status(path, "finish");
}

#[cfg(test)]
fn checkpoint_due(
    seconds: f64,
    parts: usize,
    covered: f64,
    covered_parts: usize,
    offline_checkpoint: bool,
) -> bool {
    let hour = super::shows::CHECKPOINT;
    parts > covered_parts
        && (offline_checkpoint || (seconds / hour).floor() > (covered / hour).floor())
}

#[derive(Serialize, Deserialize)]
struct ScanCache {
    profile: String,
    source: PathBuf,
    bytes: u64,
    modified: std::time::SystemTime,
    frames: String,
}

impl ScanCache {
    fn write(path: &Path, source: &Path, frames: Vec<u8>) -> Result<()> {
        let metadata = fs::metadata(source)?;
        atomic_json(
            path,
            &Self {
                profile: SCAN_PROFILE.into(),
                source: source.to_owned(),
                bytes: metadata.len(),
                modified: metadata.modified()?,
                frames: String::from_utf8(frames).expect("binary digits"),
            },
        )
    }

    fn read(path: &Path, source: &Path) -> Result<Vec<u8>> {
        let cache: Self = serde_json::from_slice(&fs::read(path)?)?;
        let metadata = fs::metadata(source)?;
        if cache.profile != SCAN_PROFILE
            || cache.source != source
            || cache.bytes != metadata.len()
            || cache.modified != metadata.modified()?
        {
            return Err("The cached analysis no longer matches the source".into());
        }
        Ok(cache.frames.into_bytes())
    }
}

const EVENT_TAIL: f64 = 8.0;
const SHORT_HIT_DURATION: f64 = 10.0;
const SHORT_EXTRA_CONTEXT: f64 = 5.0;
const SAMPLE_DURATION: f64 = 0.5;

#[derive(Default)]
struct Gate {
    recent: VecDeque<Option<f64>>,
    event: Option<(f64, f64)>,
    region_hits: Vec<(f64, f64)>,
    ranges: Vec<(f64, f64)>,
    start: f64,
}

impl Gate {
    fn finish_event(&mut self) {
        self.region_hits.extend(self.event.take());
    }

    fn boundary(&mut self, time: f64) {
        self.finish_event();
        let first_range = self.ranges.len();
        for (first, last) in self.region_hits.drain(..) {
            let hit_duration = (last + SAMPLE_DURATION).min(time) - first;
            let extra = if hit_duration < SHORT_HIT_DURATION { SHORT_EXTRA_CONTEXT } else { 0.0 };
            let start = (first - 5.0 - extra).max(self.start);
            let end = (last + EVENT_TAIL + extra).min(time);
            if end <= start {
                continue;
            }
            // Merge only within the current uninterrupted region, even at a shared boundary.
            if self.ranges.len() > first_range
                && let Some(previous) = self.ranges.last_mut()
                && start <= previous.1
            {
                previous.1 = previous.1.max(end);
            } else {
                self.ranges.push((start, end));
            }
        }
        self.recent.clear();
        self.start = time;
    }

    fn sample(&mut self, time: f64, hit: bool) {
        if self.event.is_some_and(|(_, last)| time > last + EVENT_TAIL) {
            self.finish_event();
            self.recent.clear();
        }
        self.recent.push_back(hit.then_some(time));
        if self.recent.len() > 3 {
            self.recent.pop_front();
        }
        if !hit {
            return;
        }
        if let Some((_, last)) = self.event.as_mut() {
            *last = time;
        } else {
            let mut hits = self.recent.iter().flatten();
            if let (Some(first), Some(_)) = (hits.next(), hits.next()) {
                self.event = Some((*first, time));
            }
        }
    }
}

pub(super) struct Media {
    pub(super) path: PathBuf,
    pub(super) timeline: Option<Timeline>,
    pub(super) duration: f64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) video_codec: String,
    pub(super) audio_codec: Option<String>,
}

impl Media {
    pub(super) async fn read(path: &Path) -> Result<Self> {
        let mut cmd = Command::new(runtime::tool("ffprobe"));
        cmd.kill_on_drop(true)
            .args([
                "-v",
                "error",
                "-show_streams",
                "-show_format",
                "-of",
                "json",
            ])
            .arg(path);
        let output = cmd.output().await?;
        if !output.status.success() {
            return Err("无法读取录像媒体信息".into());
        }
        #[derive(Deserialize)]
        struct Probe {
            streams: Vec<Stream>,
            format: Format,
        }
        #[derive(Deserialize)]
        struct Format {
            duration: String,
        }
        #[derive(Deserialize)]
        struct Stream {
            codec_type: String,
            codec_name: String,
            width: Option<u32>,
            height: Option<u32>,
        }
        let probe: Probe = serde_json::from_slice(&output.stdout)?;
        let duration: f64 = probe
            .format
            .duration
            .parse()
            .map_err(|_| "无效的媒体时长")?;
        if !duration.is_finite() || duration <= 0.0 {
            return Err("无效的媒体时长".into());
        }
        let video = probe
            .streams
            .iter()
            .find(|s| s.codec_type == "video")
            .ok_or("录像缺少视频轨")?;
        Ok(Self {
            path: path.to_owned(),
            timeline: Timeline::from_video(path),
            duration,
            video_codec: video.codec_name.clone(),
            audio_codec: probe
                .streams
                .iter()
                .find(|s| s.codec_type == "audio")
                .map(|s| s.codec_name.clone()),
            width: video.width.ok_or("无法读取视频宽度")?,
            height: video.height.ok_or("无法读取视频高度")?,
        })
    }

    pub(super) fn follows(&self, previous: &Self) -> bool {
        match (&self.timeline, &previous.timeline) {
            (Some(now), Some(prev)) => now.session == prev.session && now.part == prev.part + 1,
            _ => false,
        }
    }
}

fn plan_cuts(media: &[Media], ranges: &[(f64, f64)]) -> Vec<(usize, f64, f64)> {
    let mut cuts = vec![];
    let mut offset = 0.0;
    let mut range_index = 0;
    for (index, item) in media.iter().enumerate() {
        let end = offset + item.duration;
        while let Some(&(lo, hi)) = ranges.get(range_index) {
            if lo >= end {
                break;
            }
            let start = lo.max(offset);
            let stop = hi.min(end);
            if stop - start >= 0.05 {
                cuts.push((index, start - offset, stop - start));
            }
            if hi > end {
                break;
            }
            range_index += 1;
        }
        offset = end;
    }
    cuts
}

pub(super) fn ffmpeg_command() -> Command {
    let mut cmd = Command::new(runtime::tool("ffmpeg"));
    cmd.kill_on_drop(true)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    cmd
}

pub(super) fn ffmpeg() -> Command {
    let mut cmd = ffmpeg_command();
    cmd.arg("-y");
    cmd
}

pub(super) async fn checked(mut cmd: Command, stage: &str) -> Result<()> {
    let output = cmd.output().await?;
    if output.status.success() {
        return Ok(());
    }
    Err(AppError::Other(format!(
        "{stage}失败。{}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

async fn overlay_profile(item: &Media, client: &reqwest::Client, endpoint: &str) -> Result<String> {
    if item.duration < PROFILE_MIN_SECONDS {
        return Ok(String::new());
    }
    let mut frames = Vec::with_capacity(FRAME_SIZE * PROFILE_FRAMES);
    for index in 1..=PROFILE_FRAMES {
        let time = item.duration * index as f64 / (PROFILE_FRAMES + 1) as f64;
        let output = ffmpeg_command()
            .args(["-ss", &format!("{time:.3}"), "-i"])
            .arg(&item.path)
            .args(["-map", "0:v:0", "-an", "-vf", MODEL_SCALE, "-frames:v", "1",
                "-pix_fmt", "bgr24", "-f", "rawvideo", "pipe:1"])
            .output().await?;
        if output.status.success() && output.stdout.len() == FRAME_SIZE {
            frames.extend_from_slice(&output.stdout);
        }
    }
    if frames.len() < 5 * FRAME_SIZE {
        return Ok(String::new());
    }
    let profile: String = client
        .post(format!("{endpoint}/overlay-profile"))
        .body(frames)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(profile)
}

async fn scan(
    item: &Media,
    client: &reqwest::Client,
    endpoint: &str,
    mut sample: impl FnMut(f64, bool),
) -> Result<()> {
    let profile = overlay_profile(item, client, endpoint).await?;
    let pixels = format!("{endpoint}/pixels");
    let filters = format!("setpts=PTS-STARTPTS,fps=2:start_time=0,{MODEL_SCALE}");
    let mut cmd = ffmpeg_command();
    cmd.args(["-xerror", "-i"]).arg(&item.path)
        .args(["-map", "0:v:0", "-an", "-vf", &filters,
            "-pix_fmt", "bgr24", "-f", "rawvideo", "pipe:1"])
        .stdout(Stdio::piped());
    let mut child = cmd.spawn()?;
    let mut pipe = child.stdout.take().unwrap();
    let mut index = 0;
    loop {
        let mut frames = Vec::with_capacity(FRAME_SIZE * BATCH);
        for _ in 0..BATCH {
            let start = frames.len();
            let mut leading = [0];
            if pipe.read(&mut leading).await? == 0 {
                break;
            }
            frames.resize(start + FRAME_SIZE, 0);
            frames[start] = leading[0];
            pipe.read_exact(&mut frames[start + 1..]).await?;
        }
        if frames.is_empty() {
            break;
        }
        let count = frames.len() / FRAME_SIZE;
        let rows: Vec<Vec<String>> = client
            .post(&pixels)
            .header("X-STR-Overlay-Profile", &profile)
            .body(frames)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if rows.len() != count
            || rows
                .iter()
                .flatten()
                .any(|tag| !LABELS.contains(&tag.as_str()))
        {
            return Err("模型返回的帧数或标签无效".into());
        }
        for tags in rows {
            let time = index as f64 / 2.0;
            if time < item.duration {
                sample(time, !tags.is_empty());
            }
            index += 1;
        }
    }
    if !child.wait().await?.success() {
        return Err("录像解码失败".into());
    }
    if index == 0 && item.duration >= 0.5 {
        return Err("录像没有可分析的视频帧".into());
    }
    Ok(())
}

async fn has_video_track(path: &Path) -> Result<bool> {
    let output = Command::new(runtime::tool("ffprobe"))
        .kill_on_drop(true)
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=index",
            "-of", "csv=p=0"])
        .arg(path)
        .output()
        .await?;
    if !output.status.success() {
        return Err(AppError::Other(format!(
            "无法检查精选切片的视频轨。{}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(!String::from_utf8_lossy(&output.stdout).trim().is_empty())
}

pub(super) async fn encode(
    item: &Media,
    path: &Path,
    start: f64,
    duration: f64,
    canvas: (u32, u32),
) -> Result<()> {
    let mut cmd = ffmpeg();
    cmd.args(["-ss", &format!("{start:.6}"), "-i"])
        .arg(&item.path);
    if item.audio_codec.is_none() {
        cmd.args(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo"]);
    }
    let audio_map = if item.audio_codec.is_some() {
        "0:a:0"
    } else {
        "1:a:0"
    };
    let (w, h) = canvas;
    let filter = format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=30"
    );
    cmd.args([
        "-map",
        "0:v:0",
        "-map",
        audio_map,
        "-t",
        &format!("{duration:.6}"),
        "-vf",
        &filter,
        "-af",
        "aresample=48000,apad",
        "-ac",
        "2",
        "-ar",
        "48000",
        "-c:a",
        "aac",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "20",
        "-pix_fmt",
        "yuv420p",
    ])
    .arg(path);
    checked(cmd, "导出精选片段").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::emitter::NoopEmitter;

    #[test]
    fn exports_belong_to_the_room_and_legacy_exports_keep_their_job() {
        let root = std::env::temp_dir().join(format!("str-export-{}", rand::random::<u64>()));
        let room = root.join("chaturbate~room");
        let work = Highlights::work_root(&root);
        fs::create_dir_all(&room).unwrap();
        fs::create_dir_all(&work).unwrap();
        let source = room.join("capture.mp4");
        fs::write(&source, b"original").unwrap();
        mark_export_complete(&source, &source);
        let emitter: Arc<dyn Emitter> = Arc::new(NoopEmitter);
        let manager = Highlights::default();
        let mut job = Highlights::make_job(vec![source.clone()]);
        let temporary = work.join("test-output.mp4");
        fs::write(&temporary, b"first").unwrap();
        let canonical_room = room.canonicalize().unwrap();
        let exported = Highlights::publish_export(&root, &job, &temporary).unwrap().unwrap();
        assert_eq!(exported.parent(), Some(canonical_room.join("精选").as_path()));
        assert!(validate_sources(&root, vec![exported.clone()]).is_err());
        assert_eq!(
            crate::commands::recording_cmd::completed_recording_path(&root, &exported).unwrap(),
            exported,
        );

        // Simulate a previous version's stored job and a different file already at its destination.
        let legacy = work.join(exported.file_name().unwrap());
        fs::write(&legacy, b"legacy").unwrap();
        mark_export_complete(&legacy, &source);
        job.output = Some(legacy.clone());
        job.phase = "done".into();
        manager.write(&root, &job, &emitter).unwrap();
        manager.migrate_legacy_exports(&root, &emitter);
        let mut migrated = manager.list(&root).remove(0);
        assert_eq!(migrated.id, job.id);
        let migrated_path = migrated.output.clone().unwrap();
        assert_eq!(migrated_path.parent(), exported.parent());
        assert_ne!(migrated_path, exported);
        assert_eq!(fs::read(&migrated_path).unwrap(), b"legacy");
        assert!(!legacy.exists());
        assert_eq!(fs::read(&exported).unwrap(), b"first");

        let updated = work.join("updated.mp4");
        fs::write(&updated, b"updated").unwrap();
        assert_eq!(Highlights::publish_export(&root, &migrated, &updated).unwrap(), migrated.output.take());
        assert_eq!(fs::read(&migrated_path).unwrap(), b"updated");
        assert_eq!(fs::read(source).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn offline_update_waits_for_active_hour_and_skips_covered_parts() {
        let root = std::env::temp_dir().join(format!("str-show-queue-{}", rand::random::<u64>()));
        let shows = super::super::shows::Shows::default();
        shows
            .register(&root, "room", &root.join("first"), None)
            .unwrap();
        let show = shows.list(&root, "room").unwrap().remove(0);
        let part = root.join("first.mp4");
        let tail = root.join("tail.mp4");
        let emitter: Arc<dyn Emitter> = Arc::new(NoopEmitter);
        let highlights = Highlights::default();
        let mut hourly = highlights
            .enqueue_show(&root, &show, vec![part.clone()], 3600.0, Some(false), &emitter)
            .unwrap()
            .unwrap();
        assert!(
            highlights
                .enqueue_show(
                    &root,
                    &show,
                    vec![part.clone(), tail.clone()],
                    3700.0,
                    Some(true),
                    &emitter
                )
                .unwrap()
                .is_none()
        );
        hourly.covered_parts = 1;
        hourly.covered_seconds = 3600.0;
        highlights.update(&root, &mut hourly, "done", 100, &emitter);
        highlights.active.lock().remove(&hourly.id);
        let restarted = Highlights::default();
        assert!(
            restarted
                .enqueue_show(&root, &show, vec![part.clone()], 3600.0, Some(true), &emitter)
                .unwrap()
                .is_none()
        );
        let manual = restarted
            .enqueue_show(&root, &show, vec![part.clone()], 3600.0, None, &emitter)
            .unwrap()
            .unwrap();
        assert_eq!(manual.id, hourly.id);
        restarted.active.lock().remove(&manual.id);
        let next = restarted
            .enqueue_show(&root, &show, vec![part, tail], 3700.0, Some(true), &emitter)
            .unwrap()
            .unwrap();
        assert_eq!(next.id, hourly.id);
        assert_eq!(next.covered_parts, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn archives_broadcast_with_and_without_highlights_and_resumes_trash() {
        use axum::{Router, body::Bytes, extract::DefaultBodyLimit, routing::post};
        let root = std::env::temp_dir().canonicalize().unwrap()
            .join(format!("str-show-archive-{}", rand::random::<u64>()));
        fs::create_dir_all(&root).unwrap();
        let mut fixture = Vec::new();
        for (id, size) in ["96x64", "64x96"].into_iter().enumerate() {
            let path = root.join(format!("fixture{id}.mp4"));
            let mut cmd = ffmpeg();
            cmd.args(["-f", "lavfi", "-i", &format!("testsrc2=size={size}:rate=10"),
                "-f", "lavfi", "-i", "sine=frequency=440", "-t", "3",
                "-c:v", "libx264", "-c:a", "aac"]).arg(&path);
            checked(cmd, "archive fixture").await.unwrap();
            fixture.push(path);
        }
        let emitter: Arc<dyn Emitter> = Arc::new(NoopEmitter);
        let shows = super::super::shows::Shows::default();
        for (room, hits) in [("chaturbate~hit_room", true), ("empty", false), ("invalid", false), ("collision", false)] {
            let app = Router::new().route("/pixels", post(move |bytes: Bytes| async move {
                let tags = if hits { vec!["breasts"] } else { vec![] };
                axum::Json(vec![tags; bytes.len() / FRAME_SIZE])
            })).layer(DefaultBodyLimit::max(FRAME_SIZE * BATCH));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
            let mut manager = Highlights::default();
            manager.model.mock_endpoint = Some(format!("http://{addr}"));
            let dir = root.join(room).join(chrono::Local::now().date_naive().to_string());
            fs::create_dir_all(&dir).unwrap();
            let mut sources = Vec::new();
            let mut previous: Option<Timeline> = None;
            for index in 0..2 {
                let base = dir.join(format!("part{index}"));
                let source = base.with_extension("mp4");
                fs::copy(&fixture[if hits { index } else { 0 }], &source).unwrap();
                let mut part = shows.register(&root, room, &base, previous.as_ref()).unwrap().timeline;
                part.seconds = 3.0;
                if index == 1 { part.gaps.push(0.5); }
                part.attach(&base, "mp4").unwrap();
                mark_export_complete(&source, &source);
                sources.push(source);
                previous = Some(part);
            }
            shows.observe(&root, room, false, 0).unwrap();
            shows.seal_elapsed(&root, room, 1800).unwrap();
            let show = shows.list(&root, room).unwrap().remove(0);
            assert!(show.all_parts_ready(&sources));
            let job = manager.enqueue_broadcast(&root, room, &show.id, sources.clone(),
                6.0, true, false, &emitter).unwrap().unwrap();
            let archive = job.show_archive.clone().unwrap();
            let rooted = archive.room_exports().unwrap();
            assert_eq!(archive.directory.parent(), Some(dir.as_path()));
            fs::write(dir.join(".DS_Store"), b"finder").unwrap();
            fs::write(archive.directory.join(".DS_Store"), b"finder").unwrap();
            let next_broadcast = dir.join("next-broadcast");
            let user_file = dir.join("notes.txt");
            if hits {
                fs::create_dir(&next_broadcast).unwrap();
                fs::write(&user_file, b"keep this").unwrap();
            }
            let transaction = super::super::show_archive::transaction(&root, &job.id);
            if hits {
                fs::create_dir_all(&transaction).unwrap();
                fs::write(transaction.join("trash-failure"), []).unwrap();
            }
            if room == "invalid" {
                fs::write(&sources[1], b"corrupt").unwrap();
            }
            if room == "collision" {
                fs::write(&rooted.recording, b"unrelated").unwrap();
            }
            manager.run(&root, job, None, &emitter).await;
            let mut saved = manager.broadcast_job(&root, &show.id).unwrap();
            if room == "invalid" {
                assert_eq!(saved.phase, "failed", "{:?}", saved.detail);
                assert!(sources.iter().all(|p| p.is_file()));
                assert!(!archive.recording.exists() && !archive.highlight.exists());
                server.abort();
                continue;
            }
            if room == "collision" {
                assert_eq!(saved.phase, "failed");
                assert_eq!(fs::read(&rooted.recording).unwrap(), b"unrelated");
                assert!(sources.iter().all(|p| p.is_file()));
                fs::remove_file(&rooted.recording).unwrap();
            }
            if hits {
                assert_eq!(saved.phase, "failed");
                assert!(rooted.recording.is_file() && rooted.highlight.is_file());
                assert!(archive.recording.is_file() && archive.highlight.is_file());
                assert!(transaction.join("ready.json").is_file());
                fs::remove_file(transaction.join("trash-failure")).unwrap();
            }
            if hits || room == "collision" {
                // A fresh manager must resume from the prepared transaction even after
                // the originals have moved into the recoverable staging bundle.
                let restarted = Highlights::default();
                let retry = restarted.enqueue_broadcast(&root, room, &show.id, vec![],
                    6.0, true, true, &emitter).unwrap().unwrap();
                restarted.run(&root, retry, None, &emitter).await;
                saved = restarted.broadcast_job(&root, &show.id).unwrap();
            }
            assert_eq!(saved.phase, if hits { "done" } else { "empty" }, "{:?}", saved.detail);
            assert_eq!(saved.recording_output.as_ref(), Some(&rooted.recording));
            assert_eq!(saved.output.as_ref(), hits.then_some(&rooted.highlight));
            assert!(!archive.directory.exists());
            if hits {
                assert!(next_broadcast.is_dir());
                assert_eq!(fs::read(&user_file).unwrap(), b"keep this");
                assert!(dir.join(".DS_Store").is_file());
                fs::remove_dir(&next_broadcast).unwrap();
                manager.clean_completed_archives(&root);
                assert!(dir.is_dir(), "user files must prevent cleanup");
                fs::remove_file(&user_file).unwrap();
                manager.clean_completed_archives(&root);
            }
            assert!(!dir.exists(), "completed date directory must be removed");
            assert_eq!(rooted.highlight.is_file(), hits);
            assert!(sources.iter().all(|p| !p.exists()));
            assert!(!transaction.exists());
            let trash = transaction.parent().unwrap().join("test-trash").join(&saved.id);
            for source in &sources {
                assert!(trash.join(source.strip_prefix(&root).unwrap()).is_file());
            }
            let timeline = Timeline::from_video(&rooted.recording).unwrap();
            assert!(source_protected(&rooted.recording));
            assert!(validate_sources(&root, vec![rooted.recording.clone()]).is_ok());
            if hits {
                assert!(validate_sources(&root, vec![rooted.highlight.clone()]).is_err());
            }
            assert!((timeline.seconds - 6.0).abs() < 0.3);
            assert!(timeline.gaps.iter().any(|gap| (gap - 3.5).abs() < 0.15));
            let room_dir = root.join(room);
            let entries: Vec<_> = fs::read_dir(&room_dir).unwrap().flatten()
                .map(|entry| entry.path()).filter(|file| file.is_file()).collect();
            assert_eq!(entries.len(), if hits { 2 } else { 1 });
            for path in &entries {
                assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("mp4"));
                assert!(crate::commands::recording_cmd::completed_recording_path(&root, path).is_ok());
            }
            // An older, verified archive may still have both outputs in the date folder.
            if hits {
                fs::create_dir_all(&archive.directory).unwrap();
                fs::rename(&rooted.recording, &archive.recording).unwrap();
                fs::rename(&rooted.highlight, &archive.highlight).unwrap();
                let mut legacy = saved.clone();
                legacy.recording_output = Some(archive.recording.clone());
                legacy.output = Some(archive.highlight.clone());
                legacy.show_archive = Some(archive.clone());
                atomic_json(&Highlights::manifest(&root, &saved.id), &legacy).unwrap();
                manager.clean_completed_archives(&root);
                assert!(!dir.exists());
                assert_eq!(manager.broadcast_job(&root, &show.id).unwrap().output, saved.output);
            }
            // A second startup cleanup must preserve the relocated files and never recreate sidecars.
            manager.clean_completed_archives(&root);
            assert_eq!(fs::read_dir(&room_dir).unwrap().flatten().filter(|entry| entry.path().is_file()).count(), entries.len());
            for path in std::iter::once(&rooted.recording).chain(saved.output.iter()) {
                let mut cmd = ffmpeg_command();
                cmd.args(["-xerror", "-i"]).arg(path)
                    .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"]);
                checked(cmd, "verify finalized archive decodes with audio").await.unwrap();
            }
            if hits {
                let regen = manager.enqueue_broadcast(&root, room, &show.id, vec![rooted.recording.clone()],
                    6.0, true, true, &emitter).unwrap().unwrap();
                manager.run(&root, regen, None, &emitter).await;
                let regenerated = manager.broadcast_job(&root, &show.id).unwrap();
                assert_eq!(regenerated.phase, "done", "{:?}", regenerated.detail);
                assert_eq!(regenerated.output.as_ref(), Some(&rooted.highlight));
                assert!(!archive.directory.exists());
            }
            server.abort();
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn sealed_highlights_keep_originals_even_after_verified_export() {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!("str-final-{}", rand::random::<u64>()));
        fs::create_dir_all(&root).unwrap();
        let fixture = root.join("fixture.mp4");
        let mut synth = ffmpeg();
        synth.args(["-f", "lavfi", "-i", "testsrc2=size=96x64:rate=10", "-f", "lavfi", "-i",
            "sine=frequency=440", "-t", "2", "-c:v", "libx264", "-c:a", "aac"]).arg(&fixture);
        checked(synth, "fixture").await.unwrap();
        let manager = Highlights::default();
        let emitter: Arc<dyn Emitter> = Arc::new(NoopEmitter);
        let shows = super::super::shows::Shows::default();
        for room in ["success", "empty", "failure"] {
            let dir = root.join(room);
            fs::create_dir(&dir).unwrap();
            let mut sources = vec![];
            for stem in ["part01", "part02"] {
                let base = dir.join(stem);
                let source = base.with_extension("mp4");
                fs::copy(&fixture, &source).unwrap();
                let part = shows.register(&root, room, &base, None).unwrap();
                part.timeline.attach(&base, "mp4").unwrap();
                mark_export_complete(&source, &source);
                sources.push(source);
            }
            let show = shows.list(&root, room).unwrap().remove(0);
            let job = manager.enqueue_show(&root, &show, sources.clone(), 3600., Some(false), &emitter).unwrap().unwrap();
            for (i, source) in sources.iter().enumerate() {
                let cache = Highlights::work_root(&root).join(format!("{}-scan-{i}.cache", job.id));
                ScanCache::write(&cache, source, if room == "empty" { b"0000" } else { b"1111" }.to_vec()).unwrap();
            }
            manager.run(&root, job, Some(3600.), &emitter).await;
            assert!(sources.iter().all(|p| p.exists()));
            shows.observe(&root, room, false, 0).unwrap();
            shows.seal_elapsed(&root, room, 3600).unwrap();
            let show = shows.list(&root, room).unwrap().remove(0);
            assert!(show.all_parts_ready(&sources));
            let job = manager.enqueue_show(&root, &show, sources.clone(), 3600., Some(true), &emitter).unwrap().unwrap();
            assert!(job.final_export);
            if room == "failure" {
                fs::write(&sources[1], b"broken video").unwrap();
            }
            manager.run(&root, job, Some(3600.), &emitter).await;
            let finished = manager.list(&root).into_iter().find(|j| j.session_id.as_ref() == Some(&show.id)).unwrap();
            assert_eq!(finished.phase, match room { "empty" => "empty", "failure" => "failed", _ => "done" }, "{:?}", finished.detail);
            assert!(sources.iter().all(|p| p.exists()));
            if room == "success" {
                let path = finished.output.unwrap();
                assert_eq!(path.parent().unwrap(), dir.join("精选").join(chrono::Local::now().format("%Y-%m-%d").to_string()));
                assert!(crate::commands::recording_cmd::completed_recording_path(&root, &path).is_ok());
                let mut decode = ffmpeg_command();
                decode.args(["-xerror", "-i"]).arg(path).args(["-map", "0:v", "-map", "0:a", "-f", "null", "-"]);
                checked(decode, "decode after deletion").await.unwrap();
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn completed_day_merges_parts_in_actual_start_order_and_clears_the_date_directory() {
        use axum::{Router, body::Bytes, extract::DefaultBodyLimit, routing::post};
        let root = std::env::temp_dir().canonicalize().unwrap()
            .join(format!("str-daily-archive-{}", rand::random::<u64>()));
        let date = "2026-12-13".parse().unwrap();
        let day = super::super::archive::Day::new("hiroryota", date).unwrap();
        let day_dir = day.directory(&root);
        fs::create_dir_all(&day_dir).unwrap();
        let early = day_dir.join("z-early.mp4");
        let late = day_dir.join("a-late.mp4");
        for (path, color, start) in [
            (&early, "red", "2026-12-13T13:00:00Z"),
            (&late, "blue", "2026-12-13T17:00:00Z"),
        ] {
            let mut synth = ffmpeg();
            synth.args(["-f", "lavfi", "-i", &format!("color={color}:size=96x64:rate=10"),
                "-f", "lavfi", "-i", "sine=frequency=440", "-t", "3",
                "-c:v", "libx264", "-c:a", "aac"]).arg(path);
            checked(synth, "generate daily source").await.unwrap();
            crate::recording::meta::ensure_meta(path, start);
            mark_export_complete(path, path);
        }
        let pending = day_dir.join("hiroryota_20261214_030000_part01");
        fs::create_dir(&pending).unwrap();
        assert!(super::super::archive::daily_sources(&root, &day).unwrap().is_empty());
        fs::remove_dir(pending).unwrap();
        let sources = super::super::archive::daily_sources(&root, &day).unwrap();
        assert_eq!(sources, vec![early.clone(), late.clone()]);
        let app = Router::new().route("/pixels", post(|bytes: Bytes| async move {
            axum::Json(vec![vec!["breasts"]; bytes.len() / FRAME_SIZE])
        })).layer(DefaultBodyLimit::max(FRAME_SIZE * BATCH));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut manager = Highlights::default();
        manager.model.mock_endpoint = Some(format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let emitter: Arc<dyn Emitter> = Arc::new(NoopEmitter);
        let old_slot = day_dir.join("210000");
        fs::create_dir(&old_slot).unwrap();
        let old_highlight = old_slot.join("01_hiroryota_2026-12-13_210000.mp4");
        fs::copy(&early, &old_highlight).unwrap();
        crate::recording::meta::ensure_meta(&old_highlight, "2026-12-13T13:00:00Z");
        mark_export_complete(&old_highlight, &early);
        let mut old_job = Highlights::make_job(vec![early.clone(), late.clone()]);
        old_job.show_archive = Some(super::super::show_archive::ShowArchive {
            directory: old_slot.clone(),
            recording: old_slot.join("00_hiroryota_2026-12-13_210000.mp4"),
            highlight: old_highlight.clone(),
            room: day.room.clone(),
            started_at: "2026-12-13T13:00:00Z".into(),
        });
        old_job.output = Some(old_highlight);
        old_job.phase = "failed".into();
        atomic_json(&old_slot.join(".str-show.json"), &old_job.id).unwrap();
        manager.write(&root, &old_job, &emitter).unwrap();
        let session = day.archive_session();
        let job = manager.enqueue_archive(&root, &day.room, &session, sources, 0.0, true,
            false, Some(&day), &emitter).unwrap().unwrap();
        manager.run(&root, job, None, &emitter).await;
        let saved = manager.broadcast_job(&root, &session).unwrap();
        assert_eq!(saved.phase, "done", "{:?}", saved.detail);
        let whole = root.join("hiroryota/hiroryota_2026-12-13.mp4");
        let highlight = root.join("hiroryota/hiroryota_2026-12-13_精选.mp4");
        assert_eq!(saved.recording_output.as_ref(), Some(&whole));
        assert_eq!(saved.output.as_ref(), Some(&highlight));
        assert!(!day_dir.exists());
        assert!(super::super::show_archive::is_highlight(&highlight));
        let timeline = Timeline::from_video(&whole).unwrap();
        assert!((timeline.seconds - 6.0).abs() < 0.15);
        assert_eq!(timeline.gaps.len(), 1);
        let frame = |seek: &str| {
            std::process::Command::new(crate::core::runtime::tool("ffmpeg"))
                .args(["-v", "error", "-ss", seek, "-i"]).arg(&whole)
                .args(["-frames:v", "1", "-pix_fmt", "rgb24", "-f", "rawvideo", "-"])
                .output().unwrap().stdout
        };
        let first = frame("0.5");
        let second = frame("4.0");
        assert!(first[0] > first[2] && second[2] > second[0]);
        server.abort();
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn daily_export_combines_two_captures_and_a_saved_legacy_highlight() {
        use super::super::archive::Day;
        let root = std::env::temp_dir().canonicalize().unwrap()
            .join(format!("str-day-{}", rand::random::<u64>()));
        let date = chrono::NaiveDate::from_ymd_opt(2026, 10, 17).unwrap();
        let day = Day::new("chaturbate~alice", date).unwrap();
        let directory = day.directory(&root);
        fs::create_dir_all(&directory).unwrap();
        assert_ne!(Day::new("alice", date).unwrap().export(&root), day.export(&root));
        let one = directory.join("first.mp4");
        let two = directory.join("second.mp4");
        let mut synth = ffmpeg();
        synth.args(["-f", "lavfi", "-i", "testsrc2=size=96x64:rate=10", "-f", "lavfi", "-i",
            "sine=frequency=440", "-t", "2", "-c:v", "libx264", "-c:a", "aac"]).arg(&one);
        checked(synth, "generate source").await.unwrap();
        fs::copy(&one, &two).unwrap();
        let first_stamp = "2026-10-17T04:00:00Z";
        let second_stamp = "2026-10-17T08:00:00Z";
        for (source, stamp) in [(&one, first_stamp), (&two, second_stamp)] {
            crate::recording::meta::ensure_meta(source, stamp);
            crate::recording::meta::set_status(source, "finish");
        }
        let legacy = Highlights::work_root(&root).join("old.mp4");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::copy(&one, &legacy).unwrap();
        crate::recording::meta::ensure_meta(&legacy, "2026-10-17T06:00:00Z");
        crate::recording::meta::set_status(&legacy, "finish");
        let manager = Highlights::default();
        let emitter: Arc<dyn Emitter> = Arc::new(NoopEmitter);
        let mut old = Highlights::make_job(vec![directory.join("missing.mp4")]);
        old.output = Some(legacy.clone());
        old.phase = "done".into();
        manager.write(&root, &old, &emitter).unwrap();
        let job = manager.enqueue_day(&root, &day, false, &emitter).unwrap().unwrap();
        assert_eq!(job.sources, vec![one.clone(), legacy.clone(), two.clone()]);
        assert_eq!(job.previous_highlights, [legacy.clone()]);
        for (index, source) in [(0, &one), (1, &legacy), (2, &two)] {
            ScanCache::write(&Highlights::work_root(&root).join(format!("{}-scan-{index}.cache", job.id)),
                source, b"1100".to_vec()).unwrap();
        }
        assert!(manager.enqueue_day(&root, &day, true, &emitter).unwrap().is_none());
        manager.run(&root, job, None, &emitter).await;
        let finished = manager.list(&root).into_iter().find(|job| job.day.as_ref() == Some(&day)).unwrap();
        assert_eq!(finished.phase, "done", "{:?}", finished.detail);
        let export = finished.output.unwrap();
        assert_eq!(export, directory.join("01_alice_2026-10-17.mp4"));
        assert!((Media::read(&export).await.unwrap().duration - 6.0).abs() < 0.35);
        assert!(manager.enqueue_day(&root, &day, false, &emitter).unwrap().is_none());
        assert!(one.exists() && two.exists() && legacy.exists());
        assert!(validate_sources(&root, vec![export]).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn pauses_running_and_queued_highlights_and_restarts_each_once() {
        use axum::{Router, body::Bytes, extract::DefaultBodyLimit, routing::post};
        use std::sync::atomic::{AtomicBool, Ordering};
        let root = std::env::temp_dir().canonicalize().unwrap()
            .join(format!("str-task-control-{}", rand::random::<u64>()));
        fs::create_dir_all(&root).unwrap();
        let fixture = root.join("fixture.mp4");
        let mut cmd = ffmpeg();
        cmd.args(["-f", "lavfi", "-i", "testsrc2=size=96x64:rate=10", "-f", "lavfi", "-i",
            "sine=frequency=440", "-t", "2", "-c:v", "libx264", "-c:a", "aac"]).arg(&fixture);
        checked(cmd, "create task fixture").await.unwrap();

        let scanning = Arc::new(tokio::sync::Notify::new());
        let allow_response = Arc::new(AtomicBool::new(false));
        let app = Router::new().route("/pixels", post({
            let scanning = scanning.clone();
            let allow_response = allow_response.clone();
            move |bytes: Bytes| {
                let scanning = scanning.clone();
                let allow_response = allow_response.clone();
                async move {
                    scanning.notify_one();
                    if !allow_response.load(Ordering::SeqCst) {
                        std::future::pending::<()>().await;
                    }
                    axum::Json(vec![Vec::<String>::new(); bytes.len() / FRAME_SIZE])
                }
            }
        })).layer(DefaultBodyLimit::max(FRAME_SIZE * BATCH));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let mut highlights = Highlights::default();
        highlights.model.mock_endpoint = Some(format!("http://{addr}"));
        let highlights = Arc::new(highlights);
        let emitter: Arc<dyn Emitter> = Arc::new(NoopEmitter);
        let held = highlights.workers.acquire().await.unwrap();
        let mut workers = tokio::task::JoinSet::new();
        let mut sources = Vec::new();
        for name in ["first", "second"] {
            let day = super::super::archive::Day::new(name,
                chrono::NaiveDate::from_ymd_opt(2026, 10, 17).unwrap()).unwrap();
            let dir = day.directory(&root);
            fs::create_dir_all(&dir).unwrap();
            let source = dir.join("source.mp4");
            fs::copy(&fixture, &source).unwrap();
            mark_export_complete(&source, &source);
            sources.push(source);
            let job = highlights.enqueue_day(&root, &day, false, &emitter).unwrap().unwrap();
            let (highlights, root, emitter) = (highlights.clone(), root.clone(), emitter.clone());
            workers.spawn(async move { highlights.run(&root, job, None, &emitter).await; });
        }
        tokio::time::timeout(std::time::Duration::from_secs(20), scanning.notified()).await.unwrap();
        let active = highlights.list(&root);
        assert_eq!(active.iter().filter(|job| job.phase == "waiting").count(), 1);
        assert_eq!(active.iter().filter(|job| job.phase == "analysis").count(), 1);
        highlights.set_paused(true);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(worker) = workers.join_next().await { worker.unwrap(); }
        }).await.unwrap();
        assert!(highlights.is_idle());
        assert!(highlights.list(&root).iter().all(|job| job.phase == "cancelled"));
        assert!(sources.iter().all(|path| path.is_file()));
        assert!(highlights.restart_cancelled(&root, &emitter).0.is_empty());

        drop(held);
        allow_response.store(true, Ordering::SeqCst);
        highlights.set_paused(false);
        let (jobs, failures) = highlights.restart_cancelled(&root, &emitter);
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(jobs.len(), 2);
        assert!(highlights.restart_cancelled(&root, &emitter).0.is_empty());
        for job in jobs { highlights.run(&root, job, None, &emitter).await; }
        assert!(highlights.is_idle());
        assert!(highlights.list(&root).iter().all(|job| job.phase == "empty"));
        server.abort();
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn skips_an_audio_only_cut_and_publishes_the_valid_video() {
        use super::super::archive::Day;
        let root = std::env::temp_dir().canonicalize().unwrap()
            .join(format!("str-audio-only-cut-{}", rand::random::<u64>()));
        let day = Day::new("room", chrono::NaiveDate::from_ymd_opt(2026, 10, 17).unwrap()).unwrap();
        let directory = day.directory(&root);
        fs::create_dir_all(&directory).unwrap();
        let source = directory.join("source.mp4");
        let mut synth = ffmpeg();
        // Use an audio-only tail. FFmpeg versions differ in whether a delayed
        // video stream acquires an initial frame during muxing or seeking.
        synth.args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6",
            "-f", "lavfi", "-i", "testsrc2=size=96x64:rate=30:duration=3",
            "-map", "1:v:0", "-map", "0:a:0", "-c:v", "libx264", "-c:a", "aac"])
            .arg(&source);
        checked(synth, "generate recording with an audio-only tail").await.unwrap();
        crate::recording::meta::ensure_meta(&source, "2026-10-17T04:00:00Z");
        crate::recording::meta::set_status(&source, "finish");
        let mut timeline = Timeline::new("test-session".into(), 1, false);
        timeline.gaps.extend([3.0, 4.0]);
        timeline.attach(&source.with_extension(""), "mp4").unwrap();

        let manager = Highlights::default();
        let emitter: Arc<dyn Emitter> = Arc::new(NoopEmitter);
        let job = manager.enqueue_day(&root, &day, false, &emitter).unwrap().unwrap();
        let frames = b"111111001111".to_vec();
        let cache = Highlights::work_root(&root).join(format!("{}-scan-0.cache", job.id));
        ScanCache::write(&cache, &source, frames).unwrap();

        manager.run(&root, job, None, &emitter).await;
        let finished = manager.list(&root).pop().unwrap();
        assert_eq!(finished.phase, "done", "{:?}", finished.detail);
        assert_eq!(finished.detail.as_deref(), Some("已跳过 1 个缺少视频轨的片段。"));
        let published = Media::read(&finished.output.unwrap()).await.unwrap();
        assert!((published.duration - 3.0).abs() < 0.5);
        assert!(source.is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pads_and_merges_ranges_within_media_regions() {
        let mut gate = Gate::default();
        for frame in 0..100 {
            let time = frame as f64 / 2.0;
            if time == 25.0 {
                gate.boundary(time);
            }
            gate.sample(time, matches!(frame, 16 | 18 | 36 | 37 | 52 | 53 | 97));
        }
        gate.boundary(50.0);
        assert_eq!(gate.ranges, [(0.0, 25.0), (25.0, 39.5)]);
    }

    #[test]
    fn applies_extra_context_only_below_ten_seconds() {
        // Each hit sample represents 0.5 seconds.
        for (hit_frames, expected) in [
            (19, (5.0, 37.0)),
            (20, (10.0, 32.5)),
            (21, (10.0, 33.0)),
        ] {
            let mut gate = Gate::default();
            for frame in 0..100 {
                gate.sample(frame as f64 / 2.0, (30..30 + hit_frames).contains(&frame));
            }
            gate.boundary(50.0);
            assert_eq!(gate.ranges, [expected]);
        }
    }

    #[tokio::test]
    async fn exports_short_hit_with_context_across_two_continuous_parts() {
        let root = std::env::temp_dir().canonicalize().unwrap()
            .join(format!("str-short-context-{}", rand::random::<u64>()));
        let room = root.join("room");
        fs::create_dir_all(&room).unwrap();
        let first = room.join("first.mp4");
        let second = room.join("second.mp4");
        let mut synth = ffmpeg();
        synth.args(["-f", "lavfi", "-i", "testsrc2=size=96x64:rate=10", "-f", "lavfi", "-i",
            "sine=frequency=440", "-t", "15", "-c:v", "libx264", "-c:a", "aac"]).arg(&first);
        checked(synth, "generate synthetic source").await.unwrap();
        fs::copy(&first, &second).unwrap();

        let shows = super::super::shows::Shows::default();
        let first_part = shows.register(&root, "room", &first.with_extension(""), None).unwrap();
        let second_part = shows.register(&root, "room", &second.with_extension(""),
            Some(&first_part.timeline)).unwrap();
        first_part.timeline.attach(&first.with_extension(""), "mp4").unwrap();
        second_part.timeline.attach(&second.with_extension(""), "mp4").unwrap();

        let manager = Highlights::default();
        let emitter: Arc<dyn Emitter> = Arc::new(NoopEmitter);
        let show = shows.list(&root, "room").unwrap().remove(0);
        let job = manager.enqueue_show(&root, &show, vec![first.clone(), second.clone()],
            30.0, None, &emitter).unwrap().unwrap();
        // Identical model-cache format to production, with a confirmed hit at 12.0–12.5s.
        let mut hits = vec![b'0'; 30];
        hits[24..26].fill(b'1');
        for (index, (source, frames)) in [(&first, hits), (&second, vec![b'0'; 30])].into_iter().enumerate() {
            let cache = Highlights::work_root(&root).join(format!("{}-scan-{index}.cache", job.id));
            ScanCache::write(&cache, source, frames).unwrap();
        }
        manager.run(&root, job, Some(30.0), &emitter).await;
        let finished = manager.list(&root).remove(0);
        assert_eq!(finished.phase, "done", "{:?}", finished.detail);
        let export = finished.output.unwrap();
        let media = Media::read(&export).await.unwrap();
        assert!((media.duration - 23.5).abs() < 0.25, "duration {}", media.duration);
        assert!(first.is_file() && second.is_file());
        let mut decode = ffmpeg_command();
        decode.args(["-xerror", "-i"]).arg(export).args(["-map", "0:v", "-map", "0:a", "-f", "null", "-"]);
        checked(decode, "decode expanded clip with audio").await.unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn does_not_confirm_a_hit_across_a_stream_gap() {
        let mut gate = Gate::default();
        gate.sample(12.0, true);
        gate.boundary(12.25);
        gate.sample(12.5, true);
        gate.boundary(30.0);
        assert!(gate.ranges.is_empty());
    }
}
