//! Durable, per-room broadcast identity and ordering, independent of capture restarts.
use super::highlights::{Timeline, atomic_json};
use crate::core::error::Result;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

pub const CHECKPOINT: f64 = 3600.0;
const GRACE_SECS: i64 = 30 * 60;

#[derive(Clone, Serialize, Deserialize)]
pub struct Show {
    pub id: String,
    offline_since: Option<i64>,
    #[serde(default)]
    offline_checkpoint: Option<usize>,
    pub sealed: bool,
    #[serde(default)]
    pub dated_highlights: bool,
    #[serde(default)]
    pub per_show_archive: bool,
    parts: Vec<PathBuf>,
}

#[derive(Default)]
pub struct Shows(Mutex<()>);

pub struct RegisteredPart {
    pub timeline: Timeline,
    pub previous_seconds: f64,
    pub recent_segments: std::collections::HashSet<(u32, [u8; 32])>,
}

impl Shows {
    fn file(output: &Path, room: &str) -> PathBuf {
        output.join(".str-shows").join(format!("{room}.json"))
    }

    fn update<T>(
        &self,
        output: &Path,
        room: &str,
        edit: impl FnOnce(&mut Vec<Show>) -> (T, bool),
    ) -> Result<T> {
        let _guard = self.0.lock();
        let path = Self::file(output, room);
        let mut shows = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        let (value, changed) = edit(&mut shows);
        if changed {
            fs::create_dir_all(path.parent().unwrap())?;
            atomic_json(&path, &shows)?;
        }
        Ok(value)
    }

    pub fn observe(&self, output: &Path, room: &str, online: bool, now: i64) -> Result<()> {
        self.update(output, room, |shows| {
            let Some(show) = shows.last_mut().filter(|s| !s.sealed) else {
                return ((), false);
            };
            let backfilled = show.restore_offline_checkpoint();
            let changed = match show.offline_since {
                Some(start) if now - start >= GRACE_SECS => {
                    show.sealed = true;
                    true
                }
                Some(_) if online => {
                    show.offline_since = None;
                    true
                }
                None if !online => {
                    show.offline_since = Some(now);
                    show.offline_checkpoint = Some(show.parts.len());
                    true
                }
                _ => false,
            };
            ((), changed || backfilled)
        })
    }

    pub fn finish_offline_capture(&self, output: &Path, room: &str, last: &Timeline) -> Result<()> {
        self.update(output, room, |shows| {
            let Some(show) = shows.iter_mut().find(|show| show.id == last.session) else {
                return ((), false);
            };
            let part = last.part as usize;
            if show
                .offline_checkpoint
                .is_some_and(|checkpoint| checkpoint >= part)
            {
                return ((), false);
            }
            show.offline_checkpoint = Some(part);
            ((), true)
        })
    }

    pub fn deadline(&self, output: &Path, room: &str) -> Result<Option<i64>> {
        self.update(output, room, |shows| {
            (
                shows
                    .last()
                    .filter(|s| !s.sealed)
                    .and_then(|s| s.offline_since)
                    .map(|since| since + GRACE_SECS),
                false,
            )
        })
    }

    pub fn seal_elapsed(&self, output: &Path, room: &str, now: i64) -> Result<()> {
        self.update(output, room, |shows| {
            let Some(show) = shows.last_mut().filter(|s| !s.sealed) else {
                return ((), false);
            };
            if show
                .offline_since
                .is_some_and(|since| now - since >= GRACE_SECS)
            {
                show.restore_offline_checkpoint();
                show.sealed = true;
                ((), true)
            } else {
                ((), false)
            }
        })
    }

    pub fn register(
        &self,
        output: &Path,
        room: &str,
        dir: &Path,
        previous: Option<&Timeline>,
    ) -> Result<RegisteredPart> {
        let now = chrono::Utc::now();
        self.update(output, room, |shows| {
            let index =
                previous.and_then(|timeline| shows.iter().position(|s| !s.sealed && s.id == timeline.session));
            let show = if let Some(index) = index {
                &mut shows[index]
            } else {
                if let Some(show) = shows.last_mut().filter(|s| !s.sealed) {
                    show.restore_offline_checkpoint();
                    if show
                        .offline_since
                        .is_some_and(|start| now.timestamp() - start >= GRACE_SECS)
                    {
                        show.sealed = true;
                    } else {
                        show.offline_since = None;
                    }
                }
                if shows.last().is_none_or(|s| s.sealed) {
                    shows.push(Show {
                        id: format!("{}-{:016x}", now.to_rfc3339(), rand::random::<u64>()),
                        offline_since: None,
                        offline_checkpoint: None,
                        sealed: false,
                        dated_highlights: true,
                        per_show_archive: true,
                        parts: vec![],
                    });
                }
                shows.last_mut().unwrap()
            };
            let mut previous_seconds = 0.0;
            let mut recent_segments = std::collections::HashSet::new();
            for old in show.parts.iter().rev().filter_map(|dir| part_timeline(dir)) {
                previous_seconds += old.seconds;
                if previous.is_none() && recent_segments.len() < 32 {
                    recent_segments.extend(
                        old.recent_segments
                            .into_iter()
                            .rev()
                            .take(32 - recent_segments.len()),
                    );
                }
            }
            let mut timeline = Timeline::new(
                show.id.clone(),
                show.parts.len() as u64 + 1,
                previous.is_none() && !show.parts.is_empty(),
            );
            timeline.per_show_archive = show.per_show_archive;
            show.parts.push(dir.to_path_buf());
            // A rotation already in progress when offline was observed belongs
            // to the capture being stopped. A fresh capture clears offline_since.
            if previous.is_some() && show.offline_since.is_some() {
                show.offline_checkpoint = Some(show.parts.len());
            }
            (
                RegisteredPart {
                    timeline,
                    previous_seconds,
                    recent_segments,
                },
                true,
            )
        })
    }

    /// A rotation can reserve the next part immediately before the stream ends.
    /// Only the recorder that owns the still-empty directory may release that slot.
    pub fn discard_empty_tail(&self, output: &Path, room: &str, dir: &Path, last: &Timeline) -> Result<()> {
        if last.seconds != 0.0 || fs::read_dir(dir)?.any(|entry| {
            entry.map_or(true, |entry| entry.path().extension().is_some_and(|ext| ext == "ts"))
        }) { return Ok(()); }
        self.update(output, room, |shows| {
            let Some(show) = shows.iter_mut().find(|s| s.id == last.session) else { return ((), false) };
            if show.parts.last().map(PathBuf::as_path) != Some(dir) { return ((), false); }
            show.parts.pop();
            show.offline_checkpoint = show.offline_checkpoint.map(|limit| limit.min(show.parts.len()));
            ((), true)
        })
    }

    pub fn open_date(&self, output: &Path, room: &str, now: i64) -> Result<Option<chrono::NaiveDate>> {
        Ok(self.list(output, room)?.last().filter(|show| !show.sealed
            && show.offline_since.is_none_or(|since| now - since < GRACE_SECS))
            .and_then(|show| super::archive::session_time(&show.id))
            .and_then(super::archive::local_date))
    }

    pub(super) fn last_confirmed_end(&self, output: &Path, room: &str) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
        self.update(output, room, |shows| {
            let last = shows.iter().filter_map(|show| show.offline_since).max()
                .and_then(|timestamp| chrono::DateTime::from_timestamp(timestamp, 0));
            (last, false)
        })
    }

    pub fn list(&self, output: &Path, room: &str) -> Result<Vec<Show>> {
        self.update(output, room, |shows| (shows.clone(), false))
    }
}

fn merged_part(dir: &Path) -> Option<PathBuf> {
    ["mp4", "mkv", "ts"]
        .into_iter()
        .map(|ext| dir.with_extension(ext))
        .find(|path| path.is_file())
}

fn part_timeline(dir: &Path) -> Option<Timeline> {
    Timeline::for_directory(dir)
        .or_else(|| merged_part(dir).and_then(|path| Timeline::from_video(&path)))
}

impl Show {
    pub fn all_parts_ready(&self, sources: &[PathBuf]) -> bool {
        self.sealed && sources.len() == self.parts.len() && !sources.is_empty()
            && self.parts.iter().zip(sources).enumerate().all(|(index, (dir, path))| {
                !dir.exists() && Timeline::from_video(path).is_some_and(|t|
                    t.session == self.id && t.part == index as u64 + 1)
            })
    }

    fn restore_offline_checkpoint(&mut self) -> bool {
        if self.offline_since.is_some() && self.offline_checkpoint.is_none() {
            self.offline_checkpoint = Some(self.parts.len());
            return true;
        }
        false
    }

    pub fn offline_checkpoint(&self) -> Option<usize> {
        self.offline_checkpoint
            .or_else(|| (self.offline_since.is_some() || self.sealed).then_some(self.parts.len()))
    }

    /// A part still on disk is pending recovery or merge. Keep chronological
    /// order even if a later merge finishes first.
    pub fn available(&self, output: &Path, limit: usize) -> (Vec<PathBuf>, f64, bool) {
        let mut ready = Vec::new();
        let mut seconds = 0.0;
        for dir in self.parts.iter().take(limit) {
            let Some(path) = merged_part(dir) else {
                if dir.is_dir() {
                    return (ready, seconds, false);
                }
                continue;
            };
            let Ok(path) = crate::commands::recording_cmd::completed_recording_path(output, &path)
            else {
                return (ready, seconds, false);
            };
            let Some(timeline) = Timeline::from_video(&path) else {
                return (ready, seconds, false);
            };
            let duration = if timeline.seconds > 0.0 {
                timeline.seconds
            } else {
                super::meta::read_meta(&path)
                    .and_then(|meta| meta.video_duration_secs)
                    .unwrap_or(0) as f64
            };
            seconds += duration;
            ready.push(path);
        }
        (ready, seconds, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopening_a_cross_midnight_show_uses_the_original_date() {
        let root = std::env::temp_dir().join(format!("str-open-date-{}", rand::random::<u64>()));
        let room = "alice";
        let path = Shows::file(&root, room);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let stamp = "2026-10-17T12:00:00Z";
        let show = Show { id: format!("{stamp}-fixture"), offline_since: None, offline_checkpoint: None,
            sealed: false, dated_highlights: true, per_show_archive: false, parts: Vec::new() };
        atomic_json(&path, &vec![show]).unwrap();
        let next_day = chrono::DateTime::parse_from_rfc3339(stamp).unwrap().timestamp() + 86_400;
        assert_eq!(Shows::default().open_date(&root, room, next_day).unwrap(), super::super::archive::local_date(stamp));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn upgraded_open_show_remains_exempt_until_next_show() {
        let root = std::env::temp_dir().join(format!("str-upgrade-{}", rand::random::<u64>()));
        let file = Shows::file(&root, "room");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, br#"[{"id":"legacy","sealed":false,"offline_since":null,"parts":[]}]"#).unwrap();
        let book = Shows::default();
        book.register(&root, "room", &root.join("first"), None).unwrap();
        assert!(!book.list(&root, "room").unwrap()[0].dated_highlights);
        book.observe(&root, "room", false, 0).unwrap();
        book.seal_elapsed(&root, "room", 3600).unwrap();
        book.register(&root, "room", &root.join("second"), None).unwrap();
        let shows = book.list(&root, "room").unwrap();
        assert!(shows[0].sealed && !shows[0].dated_highlights && shows[1].dated_highlights);
        assert!(!shows[0].per_show_archive && shows[1].per_show_archive);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_reserved_empty_rotation_does_not_block_finalization() {
        let root = std::env::temp_dir().join(format!("str-empty-tail-{}", rand::random::<u64>()));
        let book = Shows::default();
        let dir = root.join("room/last");
        fs::create_dir_all(&dir).unwrap();
        let last = book.register(&root, "room", &dir, None).unwrap().timeline;
        let fragment = dir.join("room_segment01.ts");
        fs::write(&fragment, b"pending merge").unwrap();
        book.discard_empty_tail(&root, "room", &dir, &last).unwrap();
        assert_eq!(book.list(&root, "room").unwrap()[0].parts.len(), 1);
        fs::remove_file(fragment).unwrap();
        book.discard_empty_tail(&root, "room", &dir, &last).unwrap();
        assert!(book.list(&root, "room").unwrap()[0].parts.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn offline_deadline_survives_restart_and_distinguishes_same_day_shows() {
        let root = std::env::temp_dir().join(format!("str-show-{}", rand::random::<u64>()));
        let room = "chaturbate~test";
        let book = Shows::default();
        let original = book
            .register(&root, room, &root.join("first"), None)
            .unwrap()
            .timeline;
        book.observe(&root, room, false, 100).unwrap();
        let restarted = Shows::default();
        restarted.observe(&root, room, true, 100 + 29 * 60).unwrap();
        assert!(!restarted.list(&root, room).unwrap()[0].sealed);
        assert_eq!(
            restarted.list(&root, room).unwrap()[0].offline_checkpoint(),
            Some(1)
        );
        let resumed = restarted
            .register(&root, room, &root.join("second"), None)
            .unwrap()
            .timeline;
        assert_eq!(original.session, resumed.session);
        assert_eq!(resumed.part, 2);
        assert_eq!(
            restarted.list(&root, room).unwrap()[0].offline_checkpoint(),
            Some(1)
        );
        restarted.observe(&root, room, false, 2000).unwrap();
        restarted
            .observe(&root, room, true, 2000 + GRACE_SECS)
            .unwrap();
        let next = restarted
            .register(&root, room, &root.join("third"), None)
            .unwrap()
            .timeline;
        assert_ne!(original.session, next.session);
        assert!(restarted.list(&root, room).unwrap()[0].sealed);
        assert_eq!(
            restarted.list(&root, room).unwrap()[0].offline_checkpoint(),
            Some(2)
        );
        let other_platform = restarted
            .register(&root, "test", &root.join("different"), None)
            .unwrap();
        assert_ne!(other_platform.timeline.session, next.session);
        fs::remove_dir_all(root).unwrap();
    }
}
