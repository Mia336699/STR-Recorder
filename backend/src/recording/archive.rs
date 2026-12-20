//! Calendar-day recording paths and restartable import of the previous layout.
use super::{highlights, meta, naming};
use crate::{config::settings::AppState, core::error::Result};
use chrono::{DateTime, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, path::{Path, PathBuf}};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Day {
    pub room: String,
    pub date: NaiveDate,
}

pub fn local_date(time: &str) -> Option<NaiveDate> {
    DateTime::parse_from_rfc3339(time).ok().map(|time| time.with_timezone(&Local).date_naive())
}

pub fn session_time(id: &str) -> Option<&str> {
    id.rsplit_once('-').map(|(stamp, _)| stamp)
}

impl Day {
    pub fn new(room: &str, date: NaiveDate) -> Option<Self> {
        (crate::streaming::identity::normalize(room).ok().as_deref() == Some(room))
            .then(|| Self { room: room.to_owned(), date })
    }

    pub fn directory(&self, root: &Path) -> PathBuf {
        root.join(&self.room).join(self.date.to_string())
    }

    pub fn export(&self, root: &Path) -> PathBuf {
        let name = self.room.strip_prefix("chaturbate~").unwrap_or(&self.room);
        self.directory(root).join(format!("01_{name}_{}.mp4", self.date))
    }

    pub(super) fn archive_session(&self) -> String {
        format!("daily:{}/{}", self.room, self.date)
    }

    pub fn from_path(root: &Path, path: &Path) -> Option<Self> {
        let (room, directory) = room_directory(root, path)?;
        if directory.strip_prefix(root).ok()?.components().count() != 2 { return None; }
        let date = directory.file_name()?.to_str()?.parse::<NaiveDate>().ok()?;
        Self::new(room, date)
    }
}

fn room_directory<'a>(root: &Path, path: &'a Path) -> Option<(&'a str, &'a Path)> {
    let parent = path.parent()?;
    let room = match parent.strip_prefix(root).ok()?.components().count() {
        1 => parent,
        2 => parent.parent()?,
        _ => return None,
    };
    Some((room.file_name()?.to_str()?, parent))
}

pub fn known_day(root: &Path, path: &Path, session: Option<&str>) -> Option<Day> {
    if let Some(day) = Day::from_path(root, path) {
        return Some(day);
    }
    let (room, _) = room_directory(root, path)?;
    let date = session.and_then(session_time).and_then(local_date)
        .or_else(|| {
            let m = meta::read_meta(path)?;
            m.group_started_at.as_deref().and_then(local_date).or_else(|| local_date(&m.started_at))
        })
        .or_else(|| naming::parse(path.file_stem()?.to_str()?).map(|(stamp, _)| stamp.date()))?;
    Day::new(room, date)
}

pub fn is_daily_export(path: &Path) -> bool {
    if super::show_archive::is_highlight(path) { return true; }
    let Some(root) = path.ancestors().nth(3) else { return false };
    Day::from_path(root, path).is_some_and(|day| day.export(root) == path)
}

pub fn is_video(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| matches!(ext, "mp4" | "ts" | "mkv"))
}

pub fn entries(directory: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(directory).into_iter().flatten().flatten().map(|entry| entry.path())
}

/// Gather a complete inventory before handing work to the destructive archive transaction.
pub(super) fn daily_sources(root: &Path, day: &Day) -> Result<Vec<PathBuf>> {
    let directory = day.directory(root);
    if !directory.is_dir() { return Ok(Vec::new()); }
    if directory.canonicalize()? != directory {
        return Err("日期目录不能是符号链接".into());
    }
    let mut sources = Vec::new();
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let path = entry.path();
        let stem = path.file_stem().and_then(|name| name.to_str()).unwrap_or_default();
        let named_part = naming::parse(stem).is_some();
        if entry.file_type()?.is_dir() && named_part {
            return Ok(Vec::new());
        }
        if !is_video(&path) || is_daily_export(&path) || !(named_part || meta::read_meta(&path).is_some()) {
            continue;
        }
        if !entry.file_type()?.is_file() { return Err("原分卷路径不是普通文件。".into()); }
        let Ok(path) = crate::commands::recording_cmd::completed_recording_path(root, &path) else {
            return Ok(Vec::new());
        };
        sources.push(path);
    }
    for path in entries(&root.join(&day.room)) {
        if path.file_name().and_then(|s| s.to_str()).is_some_and(|s| s.starts_with("00_"))
            && super::show_archive::room_video_catalog(&path).is_some_and(|catalog| {
                catalog.parent().and_then(Path::file_name).is_some_and(|name| name == day.date.to_string().as_str())
            })
        {
            sources.push(crate::commands::recording_cmd::completed_recording_path(root, &path)?);
        }
    }
    let mut ordered = Vec::new();
    for path in sources {
        let started = meta::read_meta(&path).and_then(|m| DateTime::parse_from_rfc3339(&m.started_at).ok())
            .ok_or("录像缺少实际开始时间，无法安全归档。")?;
        ordered.push((started, path));
    }
    ordered.sort();
    Ok(ordered.into_iter().map(|(_, path)| path).collect())
}

#[derive(Serialize, Deserialize)]
struct Move {
    old: PathBuf,
    new: PathBuf,
    files: Vec<(PathBuf, PathBuf)>,
}

fn choose_move(root: &Path, old: PathBuf, day: Day) -> Option<Move> {
    let directory = day.directory(root);
    let parent = old.parent()?;
    let stem = old.file_stem()?.to_str()?;
    let name = old.file_name()?.to_str()?;
    let extension = old.extension()?.to_str()?;
    let mut related = vec![old.clone()];
    related.extend(entries(parent).filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_file())
        && p.file_name().and_then(|s| s.to_str()).is_some_and(|s|
            s == format!(".{stem}.json") || s == format!(".{name}.timeline")
            || s == format!(".{name}.preserve")
            || p.file_stem().and_then(|s| s.to_str()) == Some(stem)
                && matches!(p.extension().and_then(|s| s.to_str()), Some("png" | "jpg" | "jpeg" | "webp")))));
    for index in 0..10_000 {
        let next_stem = if index == 0 { stem.to_owned() } else { format!("{stem}_归档{index}") };
        let new = directory.join(format!("{next_stem}.{extension}"));
        let files: Vec<_> = related.iter().map(|p| {
            let file = p.file_name().unwrap().to_string_lossy();
            let next_name = if let Some(suffix) = file.strip_prefix('.') {
                format!(".{}", suffix.replacen(stem, &next_stem, 1))
            } else {
                file.replacen(stem, &next_stem, 1)
            };
            (p.clone(), directory.join(next_name))
        }).collect();
        if files.iter().all(|(_, dest)| dest.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)) {
            return Some(Move { old, new, files });
        }
    }
    None
}

fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((a.symlink_metadata(), b.symlink_metadata()), (Ok(a), Ok(b))
            if a.is_file() && b.is_file() && a.dev() == b.dev() && a.ino() == b.ino())
    }
    #[cfg(not(unix))]
    { let _ = (a, b); false }
}

fn same_location(path: &Path, canonical: &Path) -> bool {
    path == canonical || path.file_name() == canonical.file_name()
        && path.parent().and_then(|parent| parent.canonicalize().ok()).as_deref() == canonical.parent()
}

fn rewrite(value: &mut serde_json::Value, old: &Path, new: &Path) -> bool {
    match value {
        serde_json::Value::String(text) if same_location(Path::new(text.as_str()), old) => {
            *text = new.to_string_lossy().into_owned();
            true
        }
        serde_json::Value::Array(items) => items.iter_mut().fold(false, |changed, v| rewrite(v, old, new) || changed),
        serde_json::Value::Object(items) => items.values_mut().fold(false, |changed, v| rewrite(v, old, new) || changed),
        _ => false,
    }
}

fn apply_move(root: &Path, state: &AppState, item: &Move) -> Result<()> {
    let directory = item.new.parent().ok_or("Invalid archive directory")?;
    if Day::from_path(root, &item.new).is_none() || !item.old.starts_with(root) || is_daily_export(&item.old) {
        return Err("无效的归档路径".into());
    }
    fs::create_dir_all(directory)?;
    if directory.canonicalize()? != directory {
        return Err("归档目录是符号链接".into());
    }
    for (old, new) in &item.files {
        if old.parent() != item.old.parent() || new.parent() != Some(directory) { return Err("无效的副文件路径".into()); }
        if same_file(old, new) || !old.exists() && new.symlink_metadata().is_ok_and(|m| m.is_file()) { continue; }
        fs::hard_link(old, new)?;
    }
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    for folder in [".str-shows", ".str-highlights"] {
        for path in entries(&root.join(folder)).filter(|p| p.extension().is_some_and(|e| e == "json")) {
            let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&fs::read(&path)?) else { continue };
            let changed = rewrite(&mut value, &item.old.with_extension(""), &item.new.with_extension(""))
                | rewrite(&mut value, &item.old, &item.new);
            if changed { highlights::atomic_json(&path, &value)?; }
        }
    }
    {
        let mut data = state.data.write();
        for path in &mut data.pp_results {
            if same_location(Path::new(path.as_str()), &item.old) { *path = item.new.to_string_lossy().into_owned(); }
        }
    }
    state.save()?;
    // Never unlink an input unless the same file is already linked at the destination.
    for (old, new) in &item.files {
        if same_file(old, new) { fs::remove_file(old)?; }
    }
    if let Some(path) = meta::meta_path_for(&item.new)
        && let Some(mut value) = meta::read_meta(&item.new)
        && let Some(outputs) = value.module_outputs.as_mut()
    {
        for filename in outputs.values_mut() {
            if let Some((_, dest)) = item.files.iter().find(|(old, _)| same_location(Path::new(filename.as_str()), old)) {
                *filename = dest.to_string_lossy().into_owned();
            }
        }
        highlights::atomic_json(&path, &value)?;
    }
    Ok(())
}

pub fn migrate(root: &Path, state: &AppState) -> Result<Vec<String>> {
    let root = root.canonicalize()?;
    let journal = root.join(".str-archive-moves");
    fs::create_dir_all(&journal)?;
    let mut skipped = Vec::new();
    let mut pending = HashSet::new();
    for path in entries(&journal).filter(|p| p.extension().is_some_and(|e| e == "json")) {
        let item: Move = serde_json::from_slice(&fs::read(&path)?)?;
        pending.insert(item.old.clone());
        match apply_move(&root, state, &item) {
            Ok(()) => fs::remove_file(path)?,
            Err(error) => skipped.push(format!("{} ({error})", item.old.display())),
        }
    }
    for room in entries(&root).filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir())) {
        if room.file_name().and_then(|p| p.to_str()).is_none_or(|n|
            Day::new(n, Local::now().date_naive()).is_none()) { continue; }
        for old in entries(&room).filter(|p| is_video(p) && p.symlink_metadata().is_ok_and(|m| m.is_file())) {
            if pending.contains(&old) || super::show_archive::room_video_catalog(&old).is_some() { continue; }
            let timeline = highlights::Timeline::from_video(&old);
            let day = known_day(&root, &old, timeline.as_ref().map(|t| t.session.as_str()));
            if !meta::read_meta(&old).is_some_and(|m| matches!(m.status.as_str(), "finish" | "pp_error")) { continue; }
            let Some(item) = day.and_then(|day| choose_move(&root, old.clone(), day)) else {
                skipped.push(old.display().to_string());
                continue;
            };
            let path = journal.join(format!("{:016x}.json", rand::random::<u64>()));
            highlights::atomic_json(&path, &item)?;
            match apply_move(&root, state, &item) {
                Ok(()) => fs::remove_file(path)?,
                Err(error) => skipped.push(format!("{} ({error})", old.display())),
            }
        }
    }
    highlights::atomic_json(&journal.join("report.txt"), &skipped)?;
    Ok(skipped)
}
