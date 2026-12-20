//! Verified whole-show exports and recoverable retirement of split recordings.
use super::{
    archive::Day,
    highlights::{
        Media, Timeline, atomic_json, checked, encode, ffmpeg, ffmpeg_command, mark_export_complete,
    },
    meta,
};
use crate::core::{error::Result, runtime};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use tokio::process::Command;

const OWNER: &str = ".str-show.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShowArchive {
    pub directory: PathBuf,
    pub recording: PathBuf,
    pub highlight: PathBuf,
    pub room: String,
    pub started_at: String,
}

impl ShowArchive {
    pub(super) fn reserve(root: &Path, room: &str, session: &str, id: &str) -> Result<Self> {
        let started = super::archive::session_time(session).ok_or("场次缺少开播时间")?;
        let local = DateTime::parse_from_rfc3339(started)
            .map_err(|_| "场次开播时间无效")?
            .with_timezone(&Local);
        let day = Day::new(room, local.date_naive()).ok_or("直播间名称无效")?;
        let parent = day.directory(root);
        fs::create_dir_all(&parent)?;
        if parent.canonicalize()? != parent {
            return Err("日期目录不能是符号链接".into());
        }
        let time = local.format("%H%M%S").to_string();
        let name = room.strip_prefix("chaturbate~").unwrap_or(room);
        for n in 1..=10_000 {
            let slot = if n == 1 {
                time.clone()
            } else {
                format!("{time}_{n:02}")
            };
            let directory = parent.join(&slot);
            let label = format!("{name}_{}_{slot}", day.date);
            let archive = Self {
                recording: directory.join(format!("00_{label}.mp4")),
                highlight: directory.join(format!("01_{label}.mp4")),
                directory,
                room: room.into(),
                started_at: started.into(),
            };
            let final_paths = archive.room_exports()?;
            if owns(&archive.directory, id) {
                return Ok(archive);
            }
            if catalog(&archive.directory).is_some()
                || [&final_paths.recording, &final_paths.highlight]
                    .iter()
                    .any(|path| path.symlink_metadata().is_ok())
            {
                continue;
            }
            match fs::create_dir(&archive.directory) {
                Ok(()) => {
                    atomic_json(&archive.directory.join(OWNER), &id)?;
                    return Ok(archive);
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err("无法保留场次文件夹".into())
    }

    pub(super) fn reserve_day(root: &Path, day: &Day, id: &str, started_at: &str) -> Result<Self> {
        let parent = day.directory(root);
        if parent.canonicalize()? != parent {
            return Err("日期目录不能是符号链接".into());
        }
        let directory = parent.join(".str-day");
        let name = day.room.strip_prefix("chaturbate~").unwrap_or(&day.room);
        let label = format!("{name}_{}", day.date);
        let archive = Self {
            recording: directory.join(format!("{label}.mp4")),
            highlight: directory.join(format!("{label}_精选.mp4")),
            room: day.room.clone(),
            directory,
            started_at: started_at.into(),
        };
        if !owns(&archive.directory, id) {
            let exports = archive.room_exports()?;
            if [&exports.recording, &exports.highlight].iter().any(|path| path.symlink_metadata().is_ok()) {
                return Err("直播间根目录已存在同名成片。".into());
            }
            fs::create_dir(&archive.directory)?;
            atomic_json(&archive.directory.join(OWNER), &id)?;
        }
        Ok(archive)
    }

    pub(super) fn room_exports(&self) -> Result<Self> {
        let room = self.directory.ancestors().nth(2).ok_or("直播间目录缺失")?;
        let mut archive = self.clone();
        archive.recording = room.join(self.recording.file_name().ok_or("完整录像名称缺失")?);
        archive.highlight = room.join(self.highlight.file_name().ok_or("精选名称缺失")?);
        Ok(archive)
    }

    pub(super) fn in_room_root(&self) -> bool {
        self.recording.parent() == self.directory.ancestors().nth(2)
    }

    pub(super) fn verify(&self, root: &Path, id: &str) -> Result<()> {
        let room = root.join(&self.room);
        let local_paths = self.recording.parent() == Some(&self.directory)
            && self.highlight.parent() == Some(&self.directory);
        let final_paths = self.recording.parent() == Some(room.as_path())
            && self.highlight.parent() == Some(room.as_path())
            && catalog(&self.directory).is_some_and(|expected| {
                [&self.recording, &self.highlight]
                    .iter()
                    .all(|path| room_video_catalog(path).as_ref() == Some(&expected))
            });
        if self.directory.ancestors().nth(2) != Some(room.as_path())
            || room.canonicalize().ok().as_deref() != Some(room.as_path())
            || !owns(&self.directory, id)
            || !(local_paths || final_paths)
        {
            return Err("场次归档目录已变更".into());
        }
        Ok(())
    }
}

const CATALOG: &str = ".str-show-catalog";

fn catalog_path(directory: &Path) -> Option<PathBuf> {
    let day = directory.parent()?;
    day.file_name()?
        .to_str()?
        .parse::<chrono::NaiveDate>()
        .ok()?;
    let room = day.parent()?;
    Some(
        room.parent()?
            .join(CATALOG)
            .join(room.file_name()?)
            .join(day.file_name()?)
            .join(directory.file_name()?),
    )
}

pub(crate) fn catalog(directory: &Path) -> Option<PathBuf> {
    catalog_path(directory).filter(|path| path.join(OWNER).is_file())
}

/// Match room-root exports to the catalog of their original date and slot.
pub(crate) fn room_video_catalog(video: &Path) -> Option<PathBuf> {
    if video.extension()?.to_str()? != "mp4" {
        return None;
    }
    let room = video.parent()?;
    let room_name = room.file_name()?.to_str()?;
    let name = room_name.strip_prefix("chaturbate~").unwrap_or(room_name);
    let stem = video.file_stem()?.to_str()?;
    if let Some(date) = stem.strip_prefix(name).and_then(|s| s.strip_prefix('_')) {
        let date = date.strip_suffix("_精选").unwrap_or(date);
        if date.parse::<chrono::NaiveDate>().is_ok() {
            return catalog(&room.join(date).join(".str-day"));
        }
    }
    let label = stem
        .strip_prefix("00_")
        .or_else(|| stem.strip_prefix("01_"))?;
    let label = label.strip_prefix(name)?.strip_prefix('_')?;
    let (date, slot) = label.split_once('_')?;
    let time = slot.split_once('_').map_or(slot, |(time, _)| time);
    if chrono::NaiveTime::parse_from_str(time, "%H%M%S").is_err()
        || time.len() != 6
        || slot.strip_prefix(time).is_some_and(|suffix| {
            !suffix.is_empty()
                && !suffix
                    .strip_prefix('_')
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
    {
        return None;
    }
    catalog(&room.join(date).join(slot))
}

pub(crate) fn sidecar_path(video: &Path, name: &str) -> PathBuf {
    let parent = video.parent().unwrap_or_else(|| Path::new(""));
    room_video_catalog(video)
        .or_else(|| catalog(parent))
        .unwrap_or_else(|| parent.to_owned())
        .join(name)
}

pub(super) fn remove_local_sidecars(root: &Path, archive: &ShowArchive, id: &str) -> Result<()> {
    archive.verify(root, id)?;
    let destination = catalog_path(&archive.directory).ok_or("无效的场次目录")?;
    fs::create_dir_all(&destination)?;
    if destination.canonicalize()? != destination {
        return Err("场次索引目录不能是符号链接".into());
    }
    let mut names = vec![".str-highlight-owner.json".to_string()];
    for video in [&archive.recording, &archive.highlight] {
        let file = video
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("无效的成片名称")?;
        let stem = video
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or("无效的成片名称")?;
        names.extend([
            format!(".{stem}.json"),
            format!(".{file}.timeline"),
            format!(".{file}.preserve"),
        ]);
    }
    if !destination.join(OWNER).is_file() {
        for name in &names {
            let local = archive.directory.join(name);
            if local.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
                fs::copy(&local, destination.join(name))?;
            }
        }
        // Readers switch only after the complete index is in place.
        atomic_json(&destination.join(OWNER), &id)?;
    }
    for name in names
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(OWNER))
    {
        match fs::remove_file(archive.directory.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn owns(directory: &Path, id: &str) -> bool {
    let installed = catalog(directory);
    let safe_directory = directory.canonicalize().ok().as_deref() == Some(directory);
    let removed_directory = directory.symlink_metadata().is_err() && installed.is_some();
    (safe_directory || removed_directory)
        && fs::read(
            installed
                .unwrap_or_else(|| directory.to_owned())
                .join(OWNER),
        )
        .ok()
        .and_then(|bytes| serde_json::from_slice::<String>(&bytes).ok())
        .as_deref()
            == Some(id)
}

pub(crate) fn is_highlight(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.starts_with("01_") || s.ends_with("_精选.mp4"))
        && (room_video_catalog(path).is_some()
            || path
                .parent()
                .is_some_and(|dir| dir.join(OWNER).is_file() || catalog(dir).is_some()))
}

pub(super) fn place_in_room(
    root: &Path,
    archive: &ShowArchive,
    id: &str,
    has_highlight: bool,
) -> Result<ShowArchive> {
    remove_local_sidecars(root, archive, id)?;
    let rooted = archive.room_exports()?;
    rooted.verify(root, id)?;
    // Check both destinations before writing either. hard_link still prevents
    // an overwrite if something claims a destination after this check.
    for (source, target) in [
        (&archive.recording, &rooted.recording),
        (&archive.highlight, &rooted.highlight),
    ] {
        if target.symlink_metadata().is_ok() && !same_file(source, target) {
            return Err(format!("直播间根目录已存在同名文件：{}", target.display()).into());
        }
    }
    publish(&archive.recording, &rooted.recording, None)?;
    if has_highlight {
        publish(&archive.highlight, &rooted.highlight, None)?;
        crate::commands::recording_cmd::completed_recording_path(root, &rooted.highlight)?;
    }
    crate::commands::recording_cmd::completed_recording_path(root, &rooted.recording)?;
    Ok(rooted)
}

pub(crate) fn has_root_copy(video: &Path) -> bool {
    let Some(directory) = video
        .parent()
        .filter(|directory| catalog(directory).is_some())
    else {
        return false;
    };
    let Some(room) = directory.ancestors().nth(2) else {
        return false;
    };
    let Some(name) = video.file_name() else {
        return false;
    };
    same_file(video, &room.join(name))
}

/// Remove an empty working directory, allowing only Finder's regular metadata
/// file. A final non-recursive remove keeps new captures and user files safe.
fn remove_finished_directory(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(meta) if !meta.is_dir() || path.canonicalize()? != path => return Ok(()),
        Ok(_) => {}
    }
    match fs::remove_dir(path) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) if error.kind() == ErrorKind::DirectoryNotEmpty => {}
        Err(error) => return Err(error.into()),
    }
    let mut entries = fs::read_dir(path)?;
    let Some(entry) = entries.next().transpose()? else { return Ok(()) };
    if entry.file_name() != ".DS_Store" || !entry.file_type()?.is_file()
        || entries.next().transpose()?.is_some()
    {
        return Ok(());
    }
    match fs::remove_file(entry.path()) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn discard_nested_copies(root: &Path, archive: &ShowArchive, id: &str) -> Result<()> {
    archive.verify(root, id)?;
    if !archive.in_room_root() {
        return Ok(());
    }
    crate::commands::recording_cmd::completed_recording_path(root, &archive.recording)?;
    for target in [&archive.recording, &archive.highlight] {
        let local = archive
            .directory
            .join(target.file_name().ok_or("成片名称缺失")?);
        if same_file(&local, target) {
            fs::remove_file(local)?;
        }
    }
    remove_finished_directory(&archive.directory)?;
    let day = archive.directory.parent().ok_or("缺少日期目录")?;
    remove_finished_directory(day)
}

pub(super) fn transaction(root: &Path, id: &str) -> PathBuf {
    root.join(".str-show-archive").join(id)
}

#[derive(Serialize, Deserialize)]
pub(super) struct Prepared {
    pub has_highlight: bool,
    files: Vec<PathBuf>,
    timeline: Timeline,
    retiring: bool,
    trashed: bool,
}

pub(super) fn prepared(directory: &Path) -> Result<Option<Prepared>> {
    match fs::read(directory.join("ready.json")) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn check_transaction(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    if dir.canonicalize()? != dir {
        return Err("归档暂存目录不能是符号链接".into());
    }
    Ok(())
}

pub(super) async fn prepare(
    root: &Path,
    dir: &Path,
    session: &str,
    parts: &[PathBuf],
    day: Option<&Day>,
    replaced: &[PathBuf],
) -> Result<Prepared> {
    check_transaction(dir)?;
    let mut media = Vec::with_capacity(parts.len());
    let mut files = Vec::new();
    for part in parts {
        if !part.starts_with(root) || part.canonicalize()? != *part {
            return Err("原分卷路径已变更".into());
        }
        let item = Media::read(part).await?;
        let belongs = match day {
            Some(day) => Day::from_path(root, part).as_ref() == Some(day)
                || room_video_catalog(part).is_some_and(|catalog| {
                    catalog.parent().and_then(Path::file_name).is_some_and(|date| date == day.date.to_string().as_str())
                        && part.parent() == Some(root.join(&day.room).as_path())
                        && !is_highlight(part)
                }),
            None => item.timeline.as_ref().is_some_and(|t| t.session == session && t.per_show_archive),
        };
        if !belongs {
            return Err("原分卷不属于当前场次".into());
        }
        files.push(part.clone());
        files.extend(
            meta::meta_path_for(part)
                .into_iter()
                .filter(|p| p.is_file()),
        );
        let name = part.file_name().unwrap().to_string_lossy();
        for suffix in ["timeline", "preserve"] {
            let sidecar = part.with_file_name(format!(".{name}.{suffix}"));
            if sidecar.is_file() {
                files.push(sidecar);
            }
        }
        if day.is_some() && room_video_catalog(part).is_some()
            && let Some(name) = part.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix("00_"))
        {
            let highlight = part.with_file_name(format!("01_{name}"));
            if is_highlight(&highlight) && highlight.is_file() {
                files.push(highlight);
            }
        }
        media.push(item);
    }
    if let Some(day) = day {
        let directory = day.directory(root);
        for path in replaced {
            let Some(parent) = path.parent() else { continue };
            if !(parent == directory || parent.parent() == Some(directory.as_path()))
                || path.canonicalize().ok().as_ref() != Some(path)
            {
                continue;
            }
            files.push(path.clone());
            if !super::archive::is_video(path) { continue; }
            let stem = path.file_stem().unwrap().to_string_lossy();
            let local_meta = path.with_file_name(format!(".{stem}.json"));
            if local_meta.symlink_metadata().is_ok_and(|m| m.is_file()) { files.push(local_meta); }
            files.extend(meta::meta_path_for(path).filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_file())));
            let name = path.file_name().unwrap().to_string_lossy();
            for suffix in ["timeline", "preserve"] {
                let sidecar = path.with_file_name(format!(".{name}.{suffix}"));
                if sidecar.symlink_metadata().is_ok_and(|m| m.is_file()) { files.push(sidecar); }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    files.retain(|file| seen.insert(file.clone()));
    for name in ["whole.mp4", "highlight.mp4", "previous.mp4"] {
        let path = dir.join(name);
        if path.exists() {
            fs::remove_file(path)?;
        }
    }
    let timeline = merge(dir, session, &media).await?;
    timeline.attach(&dir.join("whole"), "mp4")?;
    Ok(Prepared {
        has_highlight: false,
        files,
        timeline,
        retiring: false,
        trashed: false,
    })
}

pub(super) fn stage_highlight(
    dir: &Path,
    mut state: Prepared,
    highlight: Option<&Path>,
    previous: Option<&Path>,
) -> Result<Prepared> {
    if let Some(path) = highlight {
        fs::hard_link(path, dir.join("highlight.mp4"))?;
    }
    if let Some(path) = previous.filter(|p| owns_highlight(p)) {
        fs::hard_link(path, dir.join("previous.mp4"))?;
    }
    state.has_highlight = highlight.is_some();
    atomic_json(&dir.join("ready.json"), &state)?;
    Ok(state)
}

async fn stream_signature(path: &Path) -> Result<serde_json::Value> {
    let output = Command::new(runtime::tool("ffprobe"))
        .kill_on_drop(true)
        .args(["-v", "error", "-show_data_hash", "sha256", "-show_entries",
            "stream=codec_name,codec_type,profile,width,height,pix_fmt,field_order,r_frame_rate,time_base,sample_rate,channels,channel_layout,extradata_hash",
            "-of", "json"])
        .arg(path).output().await?;
    if !output.status.success() {
        return Err("无法检查原分卷媒体格式".into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

async fn concat(dir: &Path, paths: &[PathBuf], output: &Path) -> Result<()> {
    let mut list = String::new();
    for (i, path) in paths.iter().enumerate() {
        let name = format!("join-{i:06}.mp4");
        let link = dir.join(&name);
        if link.exists() {
            fs::remove_file(&link)?;
        }
        fs::hard_link(path, &link)?;
        list.push_str(&format!("file '{name}'\n"));
    }
    let playlist = dir.join("whole.txt");
    fs::write(&playlist, list)?;
    let mut cmd = ffmpeg();
    cmd.args(["-f", "concat", "-safe", "1", "-i"])
        .arg(playlist)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "0:a:0",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
        ])
        .arg(output);
    checked(cmd, "合并完整录像").await
}

async fn verify_whole(path: &Path, expected: f64, parts: usize) -> Result<()> {
    let media = Media::read(path).await?;
    if media.video_codec != "h264"
        || media.audio_codec.as_deref() != Some("aac")
        || (media.duration - expected).abs() > 0.1 * parts as f64 + 0.5
    {
        return Err("完整录像的音视频轨或时长校验失败".into());
    }
    let mut cmd = ffmpeg_command();
    cmd.args(["-xerror", "-i"])
        .arg(path)
        .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"]);
    checked(cmd, "完整解码整场录像").await
}

async fn merge(dir: &Path, session: &str, media: &[Media]) -> Result<Timeline> {
    let first = media.first().ok_or("没有可拼接的原分卷")?;
    let mut signatures = Vec::new();
    for item in media {
        signatures.push(stream_signature(&item.path).await?);
    }
    let compatible = media
        .iter()
        .all(|m| m.video_codec == "h264" && m.audio_codec.as_deref() == Some("aac"))
        && signatures
            .iter()
            .all(|signature| signature == &signatures[0])
        && signatures[0]["streams"]
            .as_array()
            .is_some_and(|streams| streams.len() == 2);
    let original_duration: f64 = media.iter().map(|m| m.duration).sum();
    let output = dir.join("whole.mp4");
    let originals: Vec<_> = media.iter().map(|m| m.path.clone()).collect();
    let mut lengths: Vec<_> = media.iter().map(|m| m.duration).collect();
    let copied = compatible
        && concat(dir, &originals, &output).await.is_ok()
        && verify_whole(&output, original_duration, media.len())
            .await
            .is_ok();
    if !copied {
        let canvas = (first.width.max(2) & !1, first.height.max(2) & !1);
        let mut normalized = Vec::new();
        for (i, item) in media.iter().enumerate() {
            let file = dir.join(format!("normalized-{i:06}.mp4"));
            encode(item, &file, 0.0, item.duration, canvas).await?;
            verify_whole(&file, item.duration, 1).await?;
            lengths[i] = Media::read(&file).await?.duration;
            normalized.push(file);
        }
        concat(dir, &normalized, &output).await?;
        verify_whole(&output, original_duration, media.len()).await?;
    }

    let mut timeline = Timeline::new(session.into(), 1, false);
    timeline.per_show_archive = true;
    for (index, (item, length)) in media.iter().zip(lengths).enumerate() {
        if index > 0 && !item.follows(&media[index - 1]) {
            timeline.gaps.push(timeline.seconds);
        }
        if let Some(input) = &item.timeline {
            timeline.gaps.extend(
                input
                    .gaps
                    .iter()
                    .filter(|&&gap| gap >= 0.0 && gap <= length)
                    .map(|gap| timeline.seconds + gap),
            );
        }
        timeline.seconds += length;
    }
    timeline.gaps.sort_by(f64::total_cmp);
    timeline.gaps.dedup();
    // Once whole.mp4 is validated, it is the only merge artifact needed for recovery.
    for (i, _) in media.iter().enumerate() {
        for name in [format!("join-{i:06}.mp4"), format!("normalized-{i:06}.mp4")] {
            let file = dir.join(name);
            if file.is_file() {
                fs::remove_file(file)?;
            }
        }
    }
    Ok(timeline)
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(a)
        .ok()
        .zip(fs::symlink_metadata(b).ok())
        .is_some_and(|(a, b)| {
            a.is_file() && b.is_file() && a.dev() == b.dev() && a.ino() == b.ino()
        })
}

#[cfg(not(unix))]
fn same_file(_: &Path, _: &Path) -> bool {
    false
}

fn publish(link: &Path, destination: &Path, previous: Option<&Path>) -> Result<()> {
    if same_file(link, destination) {
        return Ok(());
    }
    if let Some(old) = previous.filter(|old| same_file(old, destination)) {
        let staged = old.with_file_name("replacement.mp4");
        if staged.exists() {
            fs::remove_file(&staged)?;
        }
        fs::hard_link(link, &staged)?;
        fs::rename(staged, destination)?;
    } else {
        fs::hard_link(link, destination)?;
    }
    Ok(())
}

#[cfg(unix)]
fn fingerprint(path: &Path) -> Option<(u64, u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    meta.is_file().then(|| {
        (
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.mtime(),
            meta.mtime_nsec(),
        )
    })
}

#[cfg(not(unix))]
fn fingerprint(_: &Path) -> Option<(u64, u64, u64, i64, i64)> {
    None
}

fn highlight_marker(path: &Path) -> PathBuf {
    sidecar_path(path, ".str-highlight-owner.json")
}

pub(super) fn owns_highlight(path: &Path) -> bool {
    let saved = fs::read(highlight_marker(path))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    fingerprint(path).is_some_and(|actual| Some(actual) == saved)
}

fn mark_highlight(path: &Path) -> Result<()> {
    let identity = fingerprint(path).ok_or("无法识别归档精选文件")?;
    atomic_json(&highlight_marker(path), &identity)
}

pub(super) fn publish_preview(temporary: &Path, destination: &Path) -> Result<()> {
    if destination.symlink_metadata().is_ok() {
        if !owns_highlight(destination) {
            return Err("场次精选文件名已被占用。".into());
        }
        fs::rename(temporary, destination)?;
    } else {
        fs::hard_link(temporary, destination)?;
    }
    mark_highlight(destination)
}

pub(super) fn legacy_slot_markers(archive: &ShowArchive, id: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let owner = archive.directory.join(OWNER);
    if fs::read(&owner).ok()
        .and_then(|bytes| serde_json::from_slice::<String>(&bytes).ok())
        .as_deref() == Some(id)
    {
        paths.push(owner);
    }
    if owns_highlight(&archive.highlight) {
        let marker = highlight_marker(&archive.highlight);
        if marker.parent() == Some(archive.directory.as_path()) {
            paths.push(marker);
        }
    }
    paths
}

pub(super) fn linked_recording(archive: &ShowArchive, transaction: &Path) -> bool {
    same_file(&archive.recording, &transaction.join("whole.mp4"))
}

pub(super) fn published_highlight(archive: &ShowArchive, transaction: &Path) -> bool {
    same_file(&archive.highlight, &transaction.join("highlight.mp4"))
}

pub(super) fn finish(
    root: &Path,
    arch: &ShowArchive,
    id: &str,
    dir: &Path,
    state: &mut Prepared,
    pp: Option<&crate::config::settings::AppState>,
) -> Result<()> {
    check_transaction(dir)?;
    arch.verify(root, id)?;
    let first = state.files.first().ok_or("缺少归档来源")?;
    let previous = dir.join("previous.mp4");
    publish(&dir.join("whole.mp4"), &arch.recording, None)?;
    meta::ensure_meta(&arch.recording, &arch.started_at);
    mark_export_complete(&arch.recording, first);
    let mut recording_meta = meta::read_meta(&arch.recording).ok_or("未保存完整录像元数据")?;
    recording_meta.video_duration_secs = Some(state.timeline.seconds.round() as u64);
    let metadata_path = meta::meta_path_for(&arch.recording).ok_or("完整录像元数据路径无效")?;
    atomic_json(&metadata_path, &recording_meta)?;
    state
        .timeline
        .attach(&arch.recording.with_extension(""), "mp4")?;
    super::highlights::protect_source(&arch.recording)?;
    if state.has_highlight {
        publish(&dir.join("highlight.mp4"), &arch.highlight, Some(&previous))?;
        mark_highlight(&arch.highlight)?;
        meta::ensure_meta(&arch.highlight, &arch.started_at);
        mark_export_complete(&arch.highlight, first);
        if meta::read_meta(&arch.highlight).is_none() {
            return Err("未保存精选元数据".into());
        }
    } else if arch.highlight.exists() && !same_file(&arch.highlight, &previous) {
        return Err("精选路径被其他文件占用".into());
    }
    place_in_room(root, arch, id, state.has_highlight)?;
    if state.trashed {
        return clean_retired_slots(arch, state);
    }
    // Holding this gate prevents another post-process job from claiming a split file
    // while it moves. Existing tasks get another chance when the archive is retried.
    let tasks = pp.map(|state| state.pp_tasks.write());
    if tasks.as_ref().is_some_and(|tasks| {
        state.files.iter().any(|file| {
            tasks
                .get(file.to_string_lossy().as_ref())
                .is_some_and(|task| matches!(task.status.as_str(), "waiting" | "running"))
        })
    }) {
        return Err("原分卷正在后处理，完成后可重试归档。".into());
    }
    let bag = dir.join(format!(
        "{}-{}-原始分卷",
        arch.room,
        arch.directory.file_name().unwrap().to_string_lossy()
    ));
    if state.retiring
        && !bag.exists()
        && state
            .files
            .iter()
            .all(|source| source.symlink_metadata().is_err())
    {
        // The native move is atomic on this volume. The intent and original
        // locations were persisted before the staging bundle left this directory.
        state.trashed = true;
        atomic_json(&dir.join("ready.json"), state)?;
        return clean_retired_slots(arch, state);
    }
    fs::create_dir_all(&bag)?;
    if bag.canonicalize()? != bag {
        return Err("废纸篓暂存目录已变更".into());
    }
    if !state.has_highlight && same_file(&previous, &arch.highlight) {
        let old = bag.join(arch.highlight.file_name().unwrap());
        if !same_file(&arch.highlight, &old) {
            fs::hard_link(&arch.highlight, &old)?;
        }
        fs::remove_file(&arch.highlight)?;
        meta::delete_meta(&arch.highlight);
        let _ = fs::remove_file(highlight_marker(&arch.highlight));
    }
    for source in &state.files {
        let relative = source
            .strip_prefix(root)
            .map_err(|_| "原分卷超出录制目录")?;
        if relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err("废纸篓路径无效".into());
        }
        let destination = bag.join(relative);
        let parent = destination.parent().unwrap();
        fs::create_dir_all(parent)?;
        if parent.canonicalize()? != parent {
            return Err("废纸篓路径已变更".into());
        }
        if source.symlink_metadata().is_ok() {
            if source.canonicalize()? != *source {
                return Err("原分卷路径已变更".into());
            }
            if !same_file(source, &destination) {
                fs::hard_link(source, &destination)?;
            }
            fs::remove_file(source)?;
        } else if !destination.is_file() {
            return Err("缺少待回收的分卷或关联文件".into());
        }
    }
    atomic_json(&bag.join("还原路径.json"), &state.files)?;
    state.retiring = true;
    atomic_json(&dir.join("ready.json"), state)?;
    move_to_trash(&bag)?;
    state.trashed = true;
    atomic_json(&dir.join("ready.json"), state)?;
    clean_retired_slots(arch, state)
}

fn clean_retired_slots(archive: &ShowArchive, state: &Prepared) -> Result<()> {
    if archive.directory.file_name().is_some_and(|name| name == ".str-day") {
        let date = archive.directory.parent();
        for slot in state.files.iter().filter_map(|file| file.parent())
            .filter(|slot| slot != &archive.directory && slot.parent() == date)
        {
            remove_finished_directory(slot)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn native_trash(path: &Path) -> Result<Option<PathBuf>> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    objc2::rc::autoreleasepool(|_| {
        let text = NSString::from_str(path.to_str().ok_or("废纸篓路径无法读取")?);
        let url = NSURL::fileURLWithPath_isDirectory(&text, true);
        let mut result = None;
        NSFileManager::defaultManager()
            .trashItemAtURL_resultingItemURL_error(&url, Some(&mut result))
            .map_err(|err| format!("移入废纸篓失败：{err}"))?;
        Ok(result
            .and_then(|url| url.path())
            .map(|path| PathBuf::from(path.to_string())))
    })
}

#[cfg(all(target_os = "macos", not(test)))]
fn move_to_trash(path: &Path) -> Result<()> {
    native_trash(path).map(|_| ())
}

#[cfg(test)]
fn move_to_trash(path: &Path) -> Result<()> {
    let directory = path.parent().unwrap();
    if directory.join("trash-failure").exists() {
        return Err("模拟废纸篓不可用".into());
    }
    let trash = directory.parent().unwrap().join("test-trash");
    fs::create_dir_all(&trash)?;
    fs::rename(path, trash.join(directory.file_name().unwrap()))?;
    Ok(())
}

#[cfg(all(not(target_os = "macos"), not(test)))]
fn move_to_trash(_: &Path) -> Result<()> {
    Err("当前系统不支持此归档废纸篓操作，原分卷仍在暂存包中。".into())
}

#[cfg(all(unix, test))]
#[test]
fn archive_paths_never_replace_unknown_videos() {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("str-archive-collision-{}", rand::random::<u64>()));
    let session = "2026-12-11T12:00:00+08:00-example";
    let first = ShowArchive::reserve(&root, "room", session, "first").unwrap();
    let rooted = first.room_exports().unwrap();
    fs::write(&rooted.recording, b"existing").unwrap();
    let second = ShowArchive::reserve(&root, "room", session, "second").unwrap();
    assert_ne!(first.directory, second.directory);
    assert_ne!(rooted.recording, second.room_exports().unwrap().recording);
    assert_eq!(fs::read(&rooted.recording).unwrap(), b"existing");
    assert_eq!(
        ShowArchive::reserve(&root, "room", session, "first")
            .unwrap()
            .directory,
        first.directory
    );

    let staged = root.join("staged.mp4");
    fs::write(&staged, b"generated").unwrap();
    publish_preview(&staged, &first.highlight).unwrap();
    assert!(owns_highlight(&first.highlight));
    let foreign = root.join("foreign.mp4");
    fs::write(&foreign, b"external").unwrap();
    fs::rename(&foreign, &first.highlight).unwrap();
    assert!(!owns_highlight(&first.highlight));
    assert!(publish_preview(&staged, &first.highlight).is_err());
    assert!(publish(&staged, &first.highlight, None).is_err());
    assert_eq!(fs::read(first.highlight).unwrap(), b"external");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(all(unix, test))]
#[test]
fn same_day_archives_only_remove_date_after_both_finish() {
    let root = std::env::temp_dir()
        .canonicalize().unwrap()
        .join(format!("str-archive-same-day-{}", rand::random::<u64>()));
    let stamp = "2026-12-14T12:00:00+08:00-example";
    let first = ShowArchive::reserve(&root, "room", stamp, "first").unwrap();
    let second = ShowArchive::reserve(&root, "room", stamp, "second").unwrap();
    let day = first.directory.parent().unwrap();
    assert_eq!(second.directory.parent(), Some(day));
    fs::write(day.join(".DS_Store"), b"finder").unwrap();

    // This fixture tests directory and collision handling. Media decode is
    // covered by the end-to-end recording archive test.
    for archive in [&first, &second] {
        fs::write(&archive.recording, b"complete recording").unwrap();
        meta::ensure_meta(&archive.recording, &archive.started_at);
        meta::set_status(&archive.recording, "finish");
    }
    let first_root = place_in_room(&root, &first, "first", false).unwrap();
    discard_nested_copies(&root, &first_root, "first").unwrap();
    assert!(day.is_dir() && second.recording.is_file());

    let second_root = place_in_room(&root, &second, "second", false).unwrap();
    discard_nested_copies(&root, &second_root, "second").unwrap();
    assert!(!day.exists());
    assert_ne!(first_root.recording, second_root.recording);
    assert!(first_root.recording.is_file() && second_root.recording.is_file());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(all(target_os = "macos", test))]
#[test]
#[ignore = "uses the native macOS Trash for a disposable fixture"]
fn native_trash_preserves_fixture() {
    let dir = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("str-trash-check-{}", rand::random::<u64>()));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("fixture.txt"), "disposable").unwrap();
    let trashed = native_trash(&dir)
        .unwrap()
        .expect("system returned Trash destination");
    assert!(!dir.exists());
    let restored = dir.with_extension("restored");
    let result = std::process::Command::new("/bin/mv")
        .args([trashed.as_path(), &restored])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        fs::read(restored.join("fixture.txt")).unwrap(),
        b"disposable"
    );
    fs::remove_dir_all(restored).unwrap();
}
