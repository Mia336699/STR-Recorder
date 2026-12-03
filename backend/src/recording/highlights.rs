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

const LABELS: [&str; 6] = [
    "oral",
    "intercourse",
    "masturbation",
    "breast",
    "vulva",
    "male_genitals",
];
const WORK_DIRECTORY: &str = ".str-highlights";
const EXPORT_DIRECTORY: &str = "精选";

pub(crate) fn is_highlight_directory(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == WORK_DIRECTORY || name == EXPORT_DIRECTORY)
}

const FRAME_SIZE: usize = 448 * 448 * 3;
const BATCH: usize = 4;

#[derive(Default)]
struct Service(tokio::sync::Mutex<Option<(tokio::process::Child, String)>>);

impl Service {
    pub async fn endpoint(&self) -> Result<String> {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut process = self.0.lock().await;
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
            .ok_or("NudeNet / JoyTag startup failed. Check the installed models.")?;
        #[derive(Deserialize)]
        struct Ready {
            port: u16,
            labels: Vec<String>,
        }
        let ready: Ready = serde_json::from_str(&line)?;
        if ready.port == 0 || !LABELS.iter().all(|l| ready.labels.iter().any(|v| v == l)) {
            return Err("Missing detector labels".into());
        }
        let endpoint = format!("http://127.0.0.1:{}/pixels", ready.port);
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
    gaps: Vec<f64>,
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
    path.with_file_name(format!(".{filename}.{name}"))
}

pub fn protect_source(path: &Path) -> Result<()> {
    fs::write(sidecar(path, "preserve"), [])?;
    Ok(())
}

pub fn source_protected(path: &Path) -> bool {
    sidecar(path, "preserve").is_file()
}

// Identity is captured before analysis and compared again immediately before unlinking.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct FileIdentity {
    bytes: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl FileIdentity {
    fn read(path: &Path) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let meta = path.symlink_metadata()?;
        if !meta.is_file() || path.canonicalize()? != path {
            return Err("文件已移动或被替换。".into());
        }
        Ok(Self {
            bytes: meta.len(), modified: meta.modified()?,
            #[cfg(unix)] device: meta.dev(),
            #[cfg(unix)] inode: meta.ino(),
        })
    }
}

fn file_digest(path: &Path) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut file = fs::File::open(path)?;
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buffer)?;
        if n == 0 { break; }
        hash.update(&buffer[..n]);
    }
    Ok(hash.finalize().into())
}

#[derive(Clone, Serialize, Deserialize)]
struct Cleanup {
    export: FileIdentity,
    export_digest: [u8; 32],
    originals: Vec<FileIdentity>,
    next: usize,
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
    cleanup: Option<Cleanup>,
}

pub(super) struct Highlights {
    active: Mutex<HashMap<String, Job>>,
    workers: tokio::sync::Semaphore,
    model: Service,
}

impl Default for Highlights {
    fn default() -> Self {
        Self {
            active: Mutex::new(HashMap::new()),
            workers: tokio::sync::Semaphore::new(2),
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
        if path.ancestors().take_while(|p| *p != root).any(is_highlight_directory) {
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
                if matches!(job.phase.as_str(), "waiting" | "analysis" | "export") {
                    job.phase = "failed".into();
                    job.detail = Some("任务已中断，可重新生成。".into());
                }
                if job.output.as_ref().is_some_and(|path| !path.is_file()) {
                    job.phase = "failed".into();
                    job.detail = Some("精选视频已移动或删除，可重新生成。".into());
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
            automatic: false, final_export: false, cleanup: None,
        }
    }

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
        if job.cleanup.is_some() || sources.is_empty() || live.values().any(|other| other.sources.iter().any(|path| sources.contains(path))) { return Ok(None); }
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

    pub async fn run(
        &self,
        output: &Path,
        mut job: Job,
        seconds: Option<f64>,
        cleanup_enabled: impl Fn() -> bool,
        emitter: &Arc<dyn Emitter>,
    ) {
        let _permit = self
            .workers
            .acquire()
            .await
            .expect("highlight worker pool remains open");
        let work = Self::work_root(output).join(&job.id);
        let previous_export = job.output.as_ref().and_then(|p| FileIdentity::read(p).ok().map(|id| (p.clone(), id)));
        let result = async {
            if work.exists() {
                fs::remove_dir_all(&work)?;
            }
            fs::create_dir_all(&work)?;
            let identities = if job.final_export {
                Some(job.sources.iter().map(|path| FileIdentity::read(path)).collect::<Result<Vec<_>>>()?)
            } else { None };
            let exported = self.process(output, &work, &mut job, emitter).await?;
            if let (Some(path), Some(originals)) = (&exported, identities) && cleanup_enabled() {
                crate::commands::recording_cmd::completed_recording_path(output, path)?;
                fs::File::open(path)?.sync_all()?;
                let meta = super::meta::meta_path_for(path).ok_or("缺少精选元数据")?;
                fs::File::open(meta)?.sync_all()?;
                #[cfg(unix)]
                for directory in path.ancestors().skip(1).take(3) {
                    fs::File::open(directory)?.sync_all()?;
                }
                job.cleanup = Some(Cleanup {
                    export: FileIdentity::read(path)?, export_digest: file_digest(path)?, originals, next: 0,
                });
                job.output = Some(path.clone());
                job.phase = "cleanup".into();
                self.commit_cleanup(output, &job, emitter)?;
                self.clean_originals(output, &mut job, emitter, false)?;
            }
            Ok::<_, AppError>(exported)
        }
        .await;
        if result.is_ok()
            && let Some(seconds) = seconds
        {
            job.covered_seconds = seconds;
            job.covered_parts = job.sources.len();
        }
        match result {
            Ok(None) => {
                job.output = job.output.take().filter(|path| path.is_file());
                self.update(output, &mut job, "empty", 100, emitter);
            }
            Ok(Some(path)) => {
                job.output = Some(path);
                self.update(output, &mut job, "done", 100, emitter);
                // A cross-midnight update can move the same automatic highlight to a new day.
                if job.automatic && let Some((old, identity)) = previous_export
                    && let Some(new) = &job.output
                    && new != &old && new.parent().and_then(Path::parent) == old.parent().and_then(Path::parent)
                    && new.file_name() == old.file_name() && FileIdentity::read(&old).ok() == Some(identity)
                    && self.commit_cleanup(output, &job, emitter).is_ok()
                    && fs::remove_file(&old).is_ok() {
                    super::meta::delete_meta(&old);
                }
            }
            Err(error) => {
                job.detail = Some(error.to_string());
                let progress = job.progress;
                self.update(output, &mut job, "failed", progress, emitter);
            }
        }
        let _ = fs::remove_dir_all(work);
        self.active.lock().remove(&job.id);
    }

    fn commit_cleanup(&self, root: &Path, job: &Job, emitter: &Arc<dyn Emitter>) -> Result<()> {
        self.write(root, job, emitter)?;
        let manifest = Self::manifest(root, &job.id);
        fs::File::open(&manifest)?.sync_all()?;
        #[cfg(unix)]
        fs::File::open(manifest.parent().unwrap())?.sync_all()?;
        Ok(())
    }

    fn clean_originals(&self, root: &Path, job: &mut Job, emitter: &Arc<dyn Emitter>, recovering: bool) -> Result<()> {
        let path = job.output.as_ref().ok_or("缺少最终精选")?;
        let directory = Self::export_directory(root, &job.sources)?;
        if !job.automatic || !job.final_export
            || path.parent().and_then(Path::parent) != Some(directory.as_path())
            || job.session_id.is_none() { return Err("精选清理记录无效".into()); }
        let journal = job.cleanup.clone().ok_or("缺少清理记录")?;
        if journal.originals.len() != job.sources.len() { return Err("原片清单不完整".into()); }
        if recovering && file_digest(path)? != journal.export_digest {
            return Err("最终精选内容已变更，已暂停清理".into());
        }
        // Check the whole remaining set before the first unlink, then recheck each file.
        for (source, expected) in job.sources.iter().zip(&journal.originals).skip(journal.next) {
            match source.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
                Ok(_) if FileIdentity::read(source)? != *expected => return Err("原录像已变更，已暂停清理".into()),
                Ok(_) => (),
            }
        }
        for index in journal.next..job.sources.len() {
            if FileIdentity::read(path)? != journal.export {
                return Err("最终精选已变更，已暂停清理".into());
            }
            let source = &job.sources[index];
            match source.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
                Ok(_) => {
                    if FileIdentity::read(source)? != journal.originals[index]
                        || !Timeline::from_video(source).is_some_and(|t|
                            Some(&t.session) == job.session_id.as_ref() && t.part == index as u64 + 1)
                    {
                        return Err("原录像已变更，已暂停清理".into());
                    }
                    fs::remove_file(source)?;
                }
            }
            super::meta::delete_meta(source);
            for suffix in ["timeline", "preserve"] {
                let _ = fs::remove_file(sidecar(source, suffix));
            }
            job.cleanup.as_mut().unwrap().next = index + 1;
            self.commit_cleanup(root, job, emitter)?;
        }
        job.cleanup = None;
        Ok(())
    }

    pub fn resume_cleanup(&self, root: &Path, emitter: &Arc<dyn Emitter>) {
        for mut job in self.list(root) {
            if job.cleanup.is_none() || job.id.len() != 64 || !job.id.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
            let mut active = self.active.lock();
            if active.contains_key(&job.id) { continue; }
            // Reload while holding admission: another worker may have finished since list().
            let Ok(bytes) = fs::read(Self::manifest(root, &job.id)) else { continue };
            let Ok(fresh) = serde_json::from_slice::<Job>(&bytes) else { continue };
            if fresh.id != job.id || fresh.cleanup.is_none() { continue; }
            job = fresh;
            active.insert(job.id.clone(), job.clone());
            drop(active);
            match self.clean_originals(root, &mut job, emitter, true) {
                Ok(()) => { job.detail = None; self.update(root, &mut job, "done", 100, emitter); }
                Err(e) => { job.detail = Some(e.to_string()); self.update(root, &mut job, "failed", 100, emitter); }
            }
            self.active.lock().remove(&job.id);
        }
    }

    async fn process(
        &self,
        output: &Path,
        work: &Path,
        job: &mut Job,
        emitter: &Arc<dyn Emitter>,
    ) -> Result<Option<PathBuf>> {
        self.update(output, job, "analysis", 0, emitter);
        let mut endpoint = None;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        let mut media = Vec::new();
        for source in &job.sources {
            media.push(Media::read(source).await?);
        }
        let total = media.iter().map(|m| m.duration).sum::<f64>();
        let mut offset = 0.0;
        let mut gate = Gate::default();
        let mut percent = 0;
        for index in 0..media.len() {
            let item = &media[index];
            if index > 0 && !item.follows(&media[index - 1]) {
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
            let cached = job.session_id.as_ref().and_then(|_| {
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
                if job.session_id.is_some() {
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
        for (i, &(index, start, duration)) in cuts.iter().enumerate() {
            let name = format!("clip-{i:06}.mp4");
            encode(&media[index], &work.join(&name), start, duration, canvas).await?;
            list.push_str(&format!("file '{name}'\n"));
            expected += duration;
            self.update(
                output,
                job,
                "export",
                ((i + 1) * 100 / cuts.len()) as u32,
                emitter,
            );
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
            || (expected - final_media.duration).abs() > (0.1 * cuts.len() as f64 + 0.5)
        {
            return Err("精选文件音视频校验失败".into());
        }
        let mut verify = ffmpeg_command();
        verify
            .args(["-xerror", "-i"])
            .arg(&temporary)
            .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"]);
        checked(verify, "验证精选文件可解码").await?;
        Self::publish_export(output, job, &temporary)
    }

    fn publish_export(output: &Path, job: &Job, temporary: &Path) -> Result<Option<PathBuf>> {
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

fn mark_export_complete(path: &Path, source: &Path) {
    let started = crate::recording::meta::read_meta(source).map(|m| m.started_at)
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
    crate::recording::meta::ensure_meta(path, &started);
    crate::recording::meta::set_status(path, "finish");
}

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
        if cache.source != source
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

struct Media {
    path: PathBuf,
    timeline: Option<Timeline>,
    duration: f64,
    width: u32,
    height: u32,
    video_codec: String,
    audio_codec: Option<String>,
}

impl Media {
    async fn read(path: &Path) -> Result<Self> {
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

    fn follows(&self, previous: &Self) -> bool {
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

fn ffmpeg_command() -> Command {
    let mut cmd = Command::new(runtime::tool("ffmpeg"));
    cmd.kill_on_drop(true)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    cmd
}

fn ffmpeg() -> Command {
    let mut cmd = ffmpeg_command();
    cmd.arg("-y");
    cmd
}

async fn checked(mut cmd: Command, stage: &str) -> Result<()> {
    let output = cmd.output().await?;
    if output.status.success() {
        return Ok(());
    }
    Err(AppError::Other(format!(
        "{stage}失败。{}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

async fn scan(
    item: &Media,
    client: &reqwest::Client,
    endpoint: &str,
    mut sample: impl FnMut(f64, bool),
) -> Result<()> {
    let mut cmd = ffmpeg_command();
    cmd.args(["-xerror", "-i"]).arg(&item.path)
        .args(["-map", "0:v:0", "-an", "-vf",
            "setpts=PTS-STARTPTS,fps=2:start_time=0,scale=448:448:force_original_aspect_ratio=decrease:flags=bicubic,pad=448:448:(ow-iw)/2:(oh-ih)/2:white",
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
            .post(endpoint)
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

async fn encode(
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

    #[tokio::test]
    async fn sealed_highlights_delete_only_verified_originals() {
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
        for room in ["success", "empty", "failure", "disabled"] {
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
            manager.run(&root, job, Some(3600.), || true, &emitter).await;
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
            if room == "success" {
                // Simulate a checkpoint published before local midnight.
                let mut job = job;
                let old = job.output.take().unwrap();
                let yesterday = old.parent().unwrap().parent().unwrap().join("2000-01-01");
                fs::create_dir(&yesterday).unwrap();
                let old_path = yesterday.join(old.file_name().unwrap());
                fs::rename(old, &old_path).unwrap();
                job.output = Some(old_path.clone());
                manager.run(&root, job, Some(3600.), || true, &emitter).await;
                assert!(!old_path.exists());
            } else {
                manager.run(&root, job, Some(3600.), || room != "disabled", &emitter).await;
            }
            let finished = manager.list(&root).into_iter().find(|j| j.session_id.as_ref() == Some(&show.id)).unwrap();
            assert_eq!(finished.phase, match room { "empty" => "empty", "failure" => "failed", _ => "done" }, "{:?}", finished.detail);
            assert!(sources.iter().all(|p| p.exists() == (room != "success")));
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

    #[test]
    fn cleanup_restarts_and_keeps_replacements() {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!("str-resume-{}", rand::random::<u64>()));
        let room = root.join("room");
        let directory = room.join("精选/2026-12-02");
        fs::create_dir_all(&directory).unwrap();
        let export = directory.join("highlight.mp4");
        fs::write(&export, b"validated export").unwrap();
        let sources: Vec<_> = ["one.mp4", "two.mp4"].iter().map(|name| room.join(name)).collect();
        for (i, path) in sources.iter().enumerate() {
            fs::write(path, b"original").unwrap();
            Timeline::new("show".into(), i as u64 + 1, false).attach(&path.with_extension(""), "mp4").unwrap();
        }
        let mut job = Highlights::make_job(sources.clone());
        job.output = Some(export.clone());
        job.session_id = Some("show".into());
        job.automatic = true;
        job.final_export = true;
        job.cleanup = Some(Cleanup { export: FileIdentity::read(&export).unwrap(), export_digest: file_digest(&export).unwrap(),
            originals: sources.iter().map(|p| FileIdentity::read(p).unwrap()).collect(), next: 0 });
        let emitter: Arc<dyn Emitter> = Arc::new(NoopEmitter);
        let manager = Highlights::default();
        manager.commit_cleanup(&root, &job, &emitter).unwrap();
        fs::remove_file(&sources[0]).unwrap(); // Crash between unlink and cursor persistence.
        let saved = room.join("saved");
        fs::rename(&sources[1], &saved).unwrap();
        fs::write(&sources[1], b"replacement").unwrap();
        manager.resume_cleanup(&root, &emitter);
        assert_eq!(fs::read(&sources[1]).unwrap(), b"replacement");
        fs::rename(saved, &sources[1]).unwrap();
        let moved = room.join("saved-export");
        fs::rename(&export, &moved).unwrap();
        fs::write(&export, b"corrupted replacement").unwrap();
        manager.resume_cleanup(&root, &emitter);
        assert!(sources[1].exists());
        fs::rename(moved, &export).unwrap();
        manager.resume_cleanup(&root, &emitter);
        assert!(sources.iter().all(|p| !p.exists()));
        assert_eq!(manager.list(&root)[0].phase, "done");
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
        manager.run(&root, job, Some(30.0), || true, &emitter).await;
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
