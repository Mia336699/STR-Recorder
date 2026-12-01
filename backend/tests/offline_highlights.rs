use axum::{Router, extract::Path, routing::get};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use stripchat_recorder_lib::{
    config::settings::AppState,
    core::{emitter::Emitter, runtime},
    recording::recorder::RecorderManager,
};

#[derive(Default)]
struct Activity {
    running: Mutex<HashSet<String>>,
    peak: AtomicUsize,
}

impl Emitter for Activity {
    fn emit_raw(&self, name: &str, json: &str) {
        if name != "highlights-status" {
            return;
        }
        let Ok(job) = serde_json::from_str::<serde_json::Value>(json) else {
            return;
        };
        if job["session_id"].is_null() {
            return;
        }
        let id = job["id"].as_str().unwrap();
        let mut running = self.running.lock().unwrap();
        if matches!(job["phase"].as_str(), Some("analysis" | "export")) {
            running.insert(id.to_owned());
            self.peak.fetch_max(running.len(), Ordering::SeqCst);
        } else {
            running.remove(id);
        }
    }
}

#[tokio::test]
#[ignore = "requires installed models and STR_CLIP_REPLAY_DIR fixture"]
async fn checkpoints_and_tail_update_one_playable_highlight() {
    let Some(fixture) = std::env::var_os("STR_CLIP_REPLAY_DIR").map(PathBuf::from) else {
        return;
    };
    let root = std::env::temp_dir().join(format!("str-offline-{}", rand::random::<u64>()));
    let tools = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .find(|p| p.join("ffmpeg").is_file() && p.join("ffprobe").is_file())
        .unwrap();
    runtime::initialize(root.clone(), tools).unwrap();
    let state = AppState::new().unwrap();
    {
        let mut data = state.data.write();
        data.settings.output_dir = root.join("recordings").to_string_lossy().into();
        data.settings.auto_highlights = true;
        data.settings.max_recording_duration_secs = 0;
        data.pipeline.nodes.clear();
    }
    let room = "offline_fixture";
    state
        .add_streamer_with_auto_record(room, Some(false))
        .unwrap();
    let recorder = RecorderManager::new(state);
    let segments = Arc::new(AtomicUsize::new(6));
    let available = segments.clone();
    let router = Router::new().route(
        "/{file}",
        get(move |Path(file): Path<String>| {
            let fixture = fixture.clone();
            let available = available.clone();
            async move {
                if file == "playlist.m3u8" {
                    let mut playlist =
                        "#EXTM3U\n#EXT-X-TARGETDURATION:600\n#EXT-X-MEDIA-SEQUENCE:0\n".to_owned();
                    // Scale the HLS clock, keeping actual media fixtures short.
                    for i in 0..available.load(Ordering::SeqCst) {
                        playlist.push_str(&format!("#EXTINF:600,\nseg{i:02}.ts\n"));
                    }
                    playlist.into_bytes()
                } else {
                    tokio::fs::read(fixture.join(file)).await.unwrap()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/playlist.m3u8", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let activity = Arc::new(Activity::default());
    let emitter: Arc<dyn Emitter> = activity.clone();
    recorder
        .start_recording_with_emitter(room, &url, emitter.clone())
        .await
        .unwrap();
    wait_for(|| {
        recorder
            .list_highlights()
            .iter()
            .any(|job| job.phase == "done" && job.sources.len() == 1)
    })
    .await;
    let first = recorder.list_highlights().remove(0);
    assert!(recorder.is_recording(room));
    let output = first.output.clone().unwrap();
    let initial_length =
        stripchat_recorder_lib::recording::recorder::get_video_duration(&output).unwrap();
    let caches = root.join("recordings/.str-highlights");
    let first_scan = caches.join(format!("{}-scan-0.cache", first.id));
    let scan_time = std::fs::metadata(&first_scan).unwrap().modified().unwrap();

    segments.store(12, Ordering::SeqCst);
    wait_for(|| {
        recorder
            .list_highlights()
            .iter()
            .any(|job| job.phase == "done" && job.sources.len() == 2)
    })
    .await;
    assert_eq!(recorder.list_highlights()[0].output.as_ref(), Some(&output));
    assert_eq!(
        std::fs::metadata(&first_scan).unwrap().modified().unwrap(),
        scan_time
    );
    let second_length =
        stripchat_recorder_lib::recording::recorder::get_video_duration(&output).unwrap();
    assert!(second_length > initial_length);

    recorder.stop_recording(room).await.unwrap();
    recorder.observe_show(room, None, &emitter);
    recorder.observe_show(room, Some(true), &emitter);
    let resumed_dir = recorder
        .start_recording_with_emitter(room, &url, emitter.clone())
        .await
        .unwrap();
    segments.store(17, Ordering::SeqCst);
    wait_for(|| {
        recorder
            .get_active_sessions()
            .iter()
            .any(|(path, _)| path.join(format!("{room}_segment000016.ts")).exists())
    })
    .await;
    assert!(
        !PathBuf::from(resumed_dir)
            .join(format!("{room}_segment000011.ts"))
            .exists(),
        "resuming must not write previously captured HLS segments"
    );
    recorder.stop_recording(room).await.unwrap();
    assert_eq!(
        recorder.list_highlights()[0].sources.len(),
        2,
        "manual stop is not a seal"
    );
    recorder.observe_show(room, Some(false), &emitter);
    wait_for(|| {
        recorder
            .list_highlights()
            .iter()
            .any(|job| job.phase == "done" && job.sources.len() == 3)
    })
    .await;
    let jobs = recorder.list_highlights();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert_eq!(job.id, first.id);
    assert_eq!(job.output.as_ref(), Some(&output));
    assert!(job.sources.iter().all(|p| p.is_file()));
    let output = &output;
    let length = stripchat_recorder_lib::recording::recorder::get_video_duration(output).unwrap();
    assert!(
        (25..35).contains(&length),
        "unexpected highlight duration {length}"
    );
    assert!(
        stripchat_recorder_lib::commands::recording_cmd::completed_recording_path(
            &root.join("recordings"),
            output
        )
        .is_ok()
    );
    // Neutral legacy file plus an intentionally invalid but metadata-backed input.
    let legacy = root.join("recordings").join(room).join("legacy.ts");
    let neutral = std::env::var_os("STR_CLIP_REPLAY_DIR")
        .map(PathBuf::from)
        .unwrap()
        .join("kind0.ts");
    std::fs::copy(neutral, &legacy).unwrap();
    let bad = legacy.with_file_name("broken.mp4");
    std::fs::write(&bad, b"invalid media").unwrap();
    for path in [&legacy, &bad] {
        stripchat_recorder_lib::recording::meta::ensure_meta(path, "2026-01-01T00:00:00Z");
        stripchat_recorder_lib::recording::meta::set_status(path, "finish");
        recorder
            .generate_highlights(vec![path.clone()], emitter.clone())
            .unwrap();
    }
    let short_rooms = ["short_fixture", "parallel_fixture", "queued_fixture"];
    segments.store(5, Ordering::SeqCst);
    for room in short_rooms {
        recorder
            .start_recording_with_emitter(room, &url, emitter.clone())
            .await
            .unwrap();
    }
    for room in short_rooms {
        wait_for(|| {
            recorder
                .get_active_sessions()
                .iter()
                .any(|(path, _)| path.join(format!("{room}_segment000004.ts")).exists())
        })
        .await;
        recorder.observe_show(room, None, &emitter);
        recorder.observe_show(room, Some(true), &emitter);
        assert!(recorder.is_recording(room));
    }
    for room in short_rooms {
        recorder.observe_show(room, Some(false), &emitter);
    }
    wait_for(|| {
        let jobs = recorder.list_highlights();
        short_rooms.iter().all(|room| {
            jobs.iter().any(|job| {
                job.phase == "done"
                    && job.sources.iter().any(|path| {
                        path.parent()
                            .and_then(|dir| dir.file_name())
                            .is_some_and(|name| name == *room)
                    })
            })
        })
    })
    .await;
    assert_eq!(
        activity.peak.load(Ordering::SeqCst),
        2,
        "different broadcasts run concurrently with a two-worker limit"
    );
    assert!(short_rooms.iter().all(|room| !recorder.is_recording(room)));
    recorder.shutdown().await;
    let jobs = recorder.list_highlights();
    assert_eq!(jobs.len(), 6);
    assert!(
        jobs.iter()
            .any(|j| j.phase == "empty" && j.output.is_none())
    );
    assert!(
        jobs.iter()
            .any(|j| j.phase == "failed" && j.output.is_none())
    );
    assert!(legacy.exists() && bad.exists());
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

async fn wait_for(mut check: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(90), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("expected state not reached");
}
