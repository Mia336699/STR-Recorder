//! Tauri 命令层 / Tauri Command Layer
//!
//! 将 backend commands/ 模块中的业务函数包装为 `#[tauri::command]`，
//! 供前端通过 `invoke()` 调用。命令名与 server 模式下 HTTP 路由的语义一一对应。
//!
//! Wraps backend commands/ functions as `#[tauri::command]` for frontend
//! invocation via `invoke()`. Command names correspond to HTTP route semantics in server mode.

use crate::state::DesktopState;
use std::sync::Arc;
use tauri::State;

use stripchat_recorder_lib::{
    commands::{recording_cmd, settings_cmd},
    config::settings::Settings,
    core::{emitter::EmitterExt, error::AppError},
    postprocess::pipeline::PipelineConfig,
};

type CmdResult<T> = std::result::Result<T, String>;

fn map_err(e: AppError) -> String {
    e.to_string()
}

// ─── Streamers ────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn list_streamers(state: State<'_, DesktopState>) -> CmdResult<serde_json::Value> {
    let streamers = state.app_state.get_streamers();
    let has_any_status = streamers
        .iter()
        .any(|s| state.monitor.get_status(&s.username).is_some());

    // 若无任何缓存状态则触发一次轮询（非阻塞）
    // If no cached status exists, trigger a poll (non-blocking)
    if !has_any_status && !streamers.is_empty() {
        let monitor = Arc::clone(&state.monitor);
        let emitter = Arc::clone(&state.emitter);
        tokio::spawn(async move {
            monitor.poll_all_with_emitter(&emitter).await;
        });
    }

    let result: Vec<serde_json::Value> = streamers
        .into_iter()
        .map(|s| {
            let status = state.monitor.get_status(&s.username);
            serde_json::json!({
                "username": s.username,
                "auto_record": s.auto_record,

                "added_at": s.added_at,
                "last_stream_ended_at": state.monitor.last_stream_ended_at(&s.username),
                "is_online": status.as_ref().map(|st| st.is_online).unwrap_or(false),
                "is_recording": state.recorder.is_recording(&s.username),
                "is_recordable": status.as_ref().map(|st| st.is_recordable).unwrap_or(false),
                "viewers": status.as_ref().map(|st| st.viewers).unwrap_or(0),
                "status": status.as_ref().map(|st| st.status.clone()).unwrap_or_default(),
                "thumbnail_url": status.and_then(|st| st.thumbnail_url),
            })
        })
        .collect();
    Ok(serde_json::Value::Array(result))
}

#[tauri::command]
pub async fn add_streamer(
    username: String,
    auto_record: Option<bool>,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    let settings = state.app_state.get_settings();
    let username = stripchat_recorder_lib::streaming::identity::normalize_with_mirror(&username, settings.sc_mirror_url.as_deref()).map_err(map_err)?;
    if username.is_empty() {
        return Err("用户名不能为空".to_string());
    }
    let api = stripchat_recorder_lib::streaming::platform::StreamApi::new_api_only(
        settings.api_proxy_url.as_deref(),
        settings.cdn_proxy_url.as_deref(),
        settings.sc_mirror_url.as_deref(),
    )
    .map_err(map_err)?;
    api.get_stream_info(&username, false).await.map_err(map_err)?;
    state.app_state.add_streamer_with_auto_record(&username, Some(auto_record.unwrap_or(false))).map_err(map_err)?;
    state.emitter.emit("streamer-added", &serde_json::json!({ "username": username }));
    let emitter = Arc::clone(&state.emitter);
    let monitor = Arc::clone(&state.monitor);
    tokio::spawn(async move {
        monitor.poll_one_with_emitter(&username, &emitter).await;
    });
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn remove_streamer(
    username: String,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    stripchat_recorder_lib::commands::streamer_cmd::remove_streamer(username.clone(), &state.app_state, &state.recorder)
        .await.map_err(map_err)?;
    if let Some(previews) = &state.previews { previews.stop_username(&username).await; }
    state.emitter.emit("streamer-removed", &serde_json::json!({ "username": username }));
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn set_auto_record(
    username: String,
    enabled: bool,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    state.app_state.set_auto_record(&username, enabled).map_err(map_err)?;
    state.emitter.emit(
        "auto-record-changed",
        &serde_json::json!({ "username": username, "enabled": enabled }),
    );
    if enabled {
        let monitor = Arc::clone(&state.monitor);
        let emitter = Arc::clone(&state.emitter);
        tokio::spawn(async move { monitor.try_start_pending_with_emitter(&emitter).await; });
    }
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn start_recording(
    username: String,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    start_room(&state, &username, true).await
}

async fn start_room(
    state: &DesktopState, username: &str, allow_cached: bool,
) -> CmdResult<serde_json::Value> {
    let (playlist_url, audio_url) = if let Some(url) = allow_cached.then(|| state.monitor.get_cached_playlist_url(username)).flatten() {
        url
    } else {
        let settings = state.app_state.get_settings();
        let api = stripchat_recorder_lib::streaming::platform::StreamApi::new_api_only(
            settings.api_proxy_url.as_deref(),
            settings.cdn_proxy_url.as_deref(),
            settings.sc_mirror_url.as_deref(),
        )
        .map_err(map_err)?
        .with_mouflon_keys(state.app_state.get_mouflon_keys())
        .with_resolution_selection(
            settings.preferred_resolution,
            &settings.resolution_preference,
        );
        let info = api.get_stream_info(username, true).await.map_err(map_err)?;
        info.playlist_url
            .map(|url| (url,info.audio_playlist_url))
            .ok_or_else(|| format!("Stream offline: {}", username))?
    };
    let path = state
        .recorder
        .start_recording_with_audio(username, &playlist_url, audio_url, Arc::clone(&state.emitter))
        .await
        .map_err(map_err)?;
    Ok(serde_json::json!({ "path": path }))
}

#[tauri::command]
pub async fn stop_recording(
    username: String,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    let _ = state.app_state.set_auto_record(&username, false);
    state.emitter.emit(
        "auto-record-changed",
        &serde_json::json!({ "username": username, "enabled": false }),
    );
    state.recorder.stop_recording(&username).await.map_err(map_err)?;
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn verify_streamer(
    username: String,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    let settings = state.app_state.get_settings();
    let api = stripchat_recorder_lib::streaming::platform::StreamApi::new_api_only(
        settings.api_proxy_url.as_deref(),
        settings.cdn_proxy_url.as_deref(),
        settings.sc_mirror_url.as_deref(),
    )
    .map_err(map_err)?;
    match api.get_stream_info(&username, false).await {
        Ok(info) => Ok(serde_json::json!({ "exists": true, "is_online": info.is_online, "is_recordable": info.is_recordable, "status": info.status })),
        Err(AppError::UserNotFound(_)) => Ok(serde_json::json!({ "exists": false })),
        Err(e) => Err(e.to_string()),
    }
}

// ─── Settings ─────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn get_settings(state: State<'_, DesktopState>) -> CmdResult<Settings> {
    Ok(state.app_state.get_settings())
}

#[tauri::command]
pub async fn save_settings_cmd(
    new_settings: Settings,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    if new_settings.output_dir != state.app_state.get_settings().output_dir
        && !state.startup_done.load(std::sync::atomic::Ordering::SeqCst)
    {
        return Err("请等启动时的录像恢复完成后再更换录制目录。".into());
    }
    state.recorder.update_settings(new_settings).await.map_err(map_err)?;
    state.recorder.refresh_highlights(&state.emitter);
    state.emitter.emit("settings-updated", &state.app_state.get_settings());
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn get_disk_space(state: State<'_, DesktopState>) -> CmdResult<serde_json::Value> {
    let output_dir = state.app_state.get_settings().output_dir;
    let result = tokio::task::spawn_blocking(move || {
        settings_cmd::get_disk_space_inner(&output_dir)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(map_err)?;
    Ok(serde_json::to_value(result).unwrap())
}

// ─── Mouflon Keys ─────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn list_mouflon_keys(state: State<'_, DesktopState>) -> CmdResult<serde_json::Value> {
    Ok(serde_json::to_value(state.app_state.get_mouflon_keys_store()).unwrap())
}

#[tauri::command]
pub async fn add_mouflon_key(
    pkey: String,
    pdkey: String,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    state.app_state.add_mouflon_key(&pkey, &pdkey).map_err(map_err)?;
    state.emitter.emit("mouflon-keys-updated", &state.app_state.get_mouflon_keys_store());
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn remove_mouflon_key(
    pkey: String,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    state.app_state.remove_mouflon_key(&pkey).map_err(map_err)?;
    state.emitter.emit("mouflon-keys-updated", &state.app_state.get_mouflon_keys_store());
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub fn import_local_mouflon_keys(
    json: String,
    state: State<'_, DesktopState>,
) -> CmdResult<stripchat_recorder_lib::config::settings::MouflonImportSummary> {
    let summary = state.app_state.import_local_mouflon_keys(&json).map_err(map_err)?;
    if summary.added > 0 {
        state.emitter.emit("mouflon-keys-updated", &state.app_state.get_mouflon_keys_store());
    }
    Ok(summary)
}

#[tauri::command]
pub async fn sync_mouflon_keys(state: State<'_, DesktopState>) -> CmdResult<serde_json::Value> {
    let settings = state.app_state.get_settings();
    let url = settings
        .mouflon_sync_url
        .as_deref()
        .filter(|u| !u.is_empty())
        .ok_or("未配置 mouflon_sync_url")?
        .to_string();
    let token = settings.mouflon_sync_token.clone();
    let updated = state
        .app_state
        .sync_mouflon_keys_from_worker(&url, token.as_deref())
        .await
        .map_err(map_err)?;
    if updated {
        state.emitter.emit("mouflon-keys-updated", &state.app_state.get_mouflon_keys_store());
    }
    Ok(serde_json::json!({ "updated": updated }))
}

// ─── Recordings ───────────────────────────────────────────────────────────────

#[tauri::command]
pub fn tasks_paused(state: State<'_, DesktopState>) -> bool {
    state.recorder.tasks_paused()
}

#[tauri::command]
pub async fn cancel_all_tasks(state: State<'_, DesktopState>) -> CmdResult<()> {
    state.recorder.pause_tasks().await;
    Ok(())
}

#[tauri::command]
pub async fn restart_all_tasks(state: State<'_, DesktopState>) -> CmdResult<Vec<String>> {
    let (rooms, mut errors) = state.recorder.restart_tasks(&state.emitter).await.map_err(map_err)?;
    for room in rooms {
        if state.recorder.is_recording(&room)
            || !state.app_state.get_streamers().iter().any(|streamer| streamer.username == room)
        {
            continue;
        }
        if let Err(error) = start_room(&state, &room, false).await {
            errors.push(format!("{room}: {error}"));
        }
    }
    Ok(errors)
}

#[tauri::command]
pub async fn list_highlights(state: State<'_, DesktopState>) -> CmdResult<Vec<stripchat_recorder_lib::recording::highlights::Job>> {
    Ok(state.recorder.list_highlights())
}

#[tauri::command]
pub async fn generate_highlights(paths: Vec<std::path::PathBuf>, state: State<'_, DesktopState>) -> CmdResult<()> {
    state.recorder.generate_highlights(paths, state.emitter.clone()).map_err(map_err)
}

#[tauri::command]
pub async fn retry_recording_merge(path: std::path::PathBuf, state: State<'_, DesktopState>) -> CmdResult<()> {
    if !state.startup_done.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("请等启动恢复完成后再重试。".into());
    }
    state.recorder.retry_merge(&path, state.emitter.clone()).await.map_err(map_err)
}

#[tauri::command]
pub async fn regenerate_show_highlights(source: std::path::PathBuf, state: State<'_, DesktopState>) -> CmdResult<()> {
    state.recorder.regenerate_show(source, state.emitter.clone()).await.map_err(map_err)
}

#[tauri::command]
pub async fn list_recordings(state: State<'_, DesktopState>) -> CmdResult<serde_json::Value> {
    let app_state = Arc::clone(&state.app_state);
    let recorder = Arc::clone(&state.recorder);
    let files = tokio::task::spawn_blocking(move || {
        recording_cmd::list_recordings_inner(&app_state, &recorder)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(files).unwrap())
}

#[tauri::command]
pub async fn get_merging_dirs(state: State<'_, DesktopState>) -> CmdResult<serde_json::Value> {
    let settings = state.app_state.get_settings();
    let merge_format = settings.merge_format.clone();

    let make_entry = |path: &std::path::PathBuf, status: &str| {
        let path_str = path.to_string_lossy().to_string();
        let stem = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        let username = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();
        let parent = path.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        let sep = if path_str.contains('\\') { "\\" } else { "/" };
        let merged_path = format!("{}{}{}.{}", parent, sep, stem, merge_format);
        serde_json::json!({
            "session_dir": path_str,
            "merged_path": merged_path,
            "merge_format": merge_format,
            "username": username,
            "status": status,
        })
    };

    let mut result: Vec<serde_json::Value> = state
        .recorder
        .merging_dirs
        .read()
        .iter()
        .map(|p| make_entry(p, "merging"))
        .collect();
    result.extend(
        state.recorder.waiting_merge_dirs.read().iter().map(|p| make_entry(p, "waiting")),
    );
    Ok(serde_json::json!(result))
}

#[tauri::command]
pub async fn delete_recording(
    path: String,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    let recorder = Arc::clone(&state.recorder);
    let app_state = Arc::clone(&state.app_state);
    let path_clone = path.clone();
    tokio::task::spawn_blocking(move || {
        recording_cmd::delete_recording_inner(&path_clone, &recorder, &app_state)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(map_err)?;
    state.emitter.emit("recording-deleted", &serde_json::json!({ "path": path }));
    Ok(serde_json::json!({ "ok": true }))
}

// ─── Post-processing ──────────────────────────────────────────────────────────

#[tauri::command]
pub async fn run_postprocess_cmd(
    path: String,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    if state.exiting.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("Application is finalizing recordings".into());
    }
    state.recorder.queue_postprocess(path.into(), state.emitter.clone(), false).map_err(map_err)?;
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn run_postprocess_batch(
    paths: Vec<String>,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    if state.exiting.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("Application is finalizing recordings".into());
    }
    for path in paths {
        state.recorder.queue_postprocess(path.into(), state.emitter.clone(), false).map_err(map_err)?;
    }
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn cancel_postprocess(
    path: String,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    state.app_state.pp_task_cancel(&path);
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn get_postprocess_tasks(state: State<'_, DesktopState>) -> CmdResult<serde_json::Value> {
    Ok(serde_json::to_value(state.app_state.get_pp_tasks()).unwrap())
}

// ─── Pipeline ─────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn get_pipeline(state: State<'_, DesktopState>) -> CmdResult<PipelineConfig> {
    Ok(state.app_state.get_pipeline())
}

#[tauri::command]
pub async fn save_pipeline(
    pipeline: PipelineConfig,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    state.app_state.update_pipeline(pipeline).map_err(map_err)?;
    state.emitter.emit("pipeline-updated", &state.app_state.get_pipeline());
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn list_modules() -> CmdResult<serde_json::Value> {
    let modules = tokio::task::spawn_blocking(
        stripchat_recorder_lib::postprocess::pipeline::discover_modules,
    )
    .await
    .unwrap_or_default();
    Ok(serde_json::to_value(modules).unwrap())
}

// ─── Locale ───────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn get_locale(locale_code: String) -> CmdResult<serde_json::Value> {
    let lc = locale_code.clone();
    let (locale, warning) = tokio::task::spawn_blocking(move || {
        let data = stripchat_recorder_lib::locale::manager::get_full_locale(&lc);
        let warning = stripchat_recorder_lib::locale::manager::validate_locale_file(&lc);
        (data, warning)
    })
    .await
    .map_err(|e| e.to_string())?;

    let mut result = locale;
    if let Some(w) = warning {
        result["warning"] = serde_json::Value::String(w);
    }
    Ok(result)
}

#[tauri::command]
pub async fn list_locales() -> CmdResult<serde_json::Value> {
    let locales = tokio::task::spawn_blocking(
        stripchat_recorder_lib::locale::manager::list_available_locales,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(locales).unwrap())
}

// ─── Startup Warnings ─────────────────────────────────────────────────────────

#[tauri::command]
pub async fn get_startup_warnings(state: State<'_, DesktopState>) -> CmdResult<serde_json::Value> {
    let app_state = Arc::clone(&state.app_state);
    let result = tokio::task::spawn_blocking(move || {
        let data = app_state.data.read();
        let missing_pp_results: Vec<String> = data
            .pp_results
            .iter()
            .filter(|p| !std::path::Path::new(p.as_str()).exists())
            .cloned()
            .collect();
        serde_json::json!({
            "missing_streamers": [],
            "missing_pp_results": missing_pp_results,
        })
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(result)
}

#[tauri::command]
pub async fn remove_missing_pp_results(
    paths: Vec<String>,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    let mut data = state.app_state.data.write();
    data.pp_results.retain(|p| !paths.contains(p));
    drop(data);
    state.app_state.save().map_err(map_err)?;
    Ok(serde_json::json!({ "ok": true }))
}

// ─── File Ops ─────────────────────────────────────────────────────────────────

/// 打开录制文件（用系统默认播放器）/ Open a recording file with the system default player
#[tauri::command]
pub async fn open_recording(
    path: String,
    app: tauri::AppHandle,
) -> CmdResult<serde_json::Value> {
    use tauri_plugin_opener::OpenerExt;
    app.opener().open_path(&path, None::<&str>).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "ok": true }))
}

/// 在文件管理器中打开输出目录 / Open the output directory in the file manager
#[tauri::command]
pub async fn open_output_dir(
    app: tauri::AppHandle,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    use tauri_plugin_opener::OpenerExt;
    let output_dir = state.app_state.get_settings().output_dir;
    app.opener().open_path(&output_dir, None::<&str>).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "ok": true }))
}

/// 读取输出目录中的图片文件（base64 编码，用于缩略图显示）
/// Read an image file in the output directory as base64 (for thumbnail display)
#[tauri::command]
pub async fn read_output_file(
    path: String,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    let settings = state.app_state.get_settings();
    let output_dir = std::path::Path::new(&settings.output_dir);
    let requested = std::path::Path::new(&path);

    // 安全检查：确保请求的文件在输出目录范围内
    // Safety check: ensure requested file is within the output directory
    let canonical_output = output_dir.canonicalize().map_err(|e| e.to_string())?;
    let canonical_requested = requested.canonicalize().map_err(|_| "文件不存在".to_string())?;
    if !canonical_requested.starts_with(&canonical_output) {
        return Err("访问被拒绝".to_string());
    }

    let data = std::fs::read(&canonical_requested).map_err(|e| e.to_string())?;
    let ext = canonical_requested
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let mime = match ext {
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        _ => "application/octet-stream",
    };
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&data);
    Ok(serde_json::json!({
        "data": format!("data:{};base64,{}", mime, b64),
        "mime": mime,
    }))
}

/// 获取模块输出路径 / Get module output paths
#[tauri::command]
pub async fn get_module_outputs(
    path: String,
    state: State<'_, DesktopState>,
) -> CmdResult<serde_json::Value> {
    let video_path = std::path::Path::new(&path);
    let pipeline = state.app_state.get_pipeline();
    let mut outputs: std::collections::HashMap<String, String> = std::collections::HashMap::new();

    for node in &pipeline.nodes {
        if !node.enabled {
            continue;
        }
        if node.module_id == "contact_sheet" {
            let format = node
                .params
                .get("format")
                .and_then(|v| v.as_str())
                .unwrap_or("webp");
            if let (Some(parent), Some(stem)) = (
                video_path.parent(),
                video_path.file_stem().and_then(|s| s.to_str()),
            ) {
                let img_path = parent.join(format!("{}.{}", stem, format));
                if img_path.exists() {
                    outputs.insert(node.module_id.clone(), img_path.to_string_lossy().to_string());
                }
            }
        }
    }

    Ok(serde_json::to_value(outputs).unwrap())
}

// Live previews are separate from recording and accept only already-added rooms.
#[tauri::command]
pub async fn start_live_preview(username: String, request_id: String, state: State<'_, DesktopState>) -> CmdResult<stripchat_recorder_lib::preview::PreviewStarted> {
    if state.exiting.load(std::sync::atomic::Ordering::SeqCst) { return Err("Application is exiting".into()); }
    if !state.app_state.get_streamers().iter().any(|s| s.username == username) { return Err("Room is not in the streamer list".into()); }
    state.previews.as_ref().ok_or_else(|| "直播预览暂不可用，请重启应用".to_string())?.start(&username, &request_id)
}
#[tauri::command]
pub async fn stop_live_preview(preview_id: String, state: State<'_, DesktopState>) -> CmdResult<()> {
    if let Some(previews) = &state.previews { previews.stop(&preview_id).await; } Ok(())
}
#[tauri::command]
pub async fn stop_all_live_previews(state: State<'_, DesktopState>) -> CmdResult<()> {
    if let Some(previews) = &state.previews { previews.stop_all().await; } Ok(())
}
#[tauri::command]
pub fn get_live_preview_status(preview_id: String, state: State<'_, DesktopState>) -> Option<stripchat_recorder_lib::preview::PreviewStatus> {
    state.previews.as_ref().and_then(|previews| previews.status(&preview_id))
}


#[tauri::command]
pub async fn authorize_recording_media(path: String, state: State<'_, DesktopState>, app: tauri::AppHandle) -> CmdResult<String> {
    use tauri::Manager;
    let output = state.app_state.get_settings().output_dir;
    let path = recording_cmd::completed_recording_path(std::path::Path::new(&output), std::path::Path::new(&path)).map_err(map_err)?;
    if state.recorder.is_file_locked(&path) { return Err("File is being finalized".into()); }
    app.asset_protocol_scope().allow_file(&path).map_err(|e|e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn inspect_recording(path: String, state: State<'_, DesktopState>) -> CmdResult<serde_json::Value> {
    let output = state.app_state.get_settings().output_dir;
    let path = recording_cmd::completed_recording_path(std::path::Path::new(&output), std::path::Path::new(&path)).map_err(map_err)?;
    let result = tokio::time::timeout(std::time::Duration::from_secs(8), tokio::process::Command::new(stripchat_recorder_lib::core::runtime::tool("ffprobe"))
        .args(["-v","error","-show_entries","stream=codec_name,codec_type,width,height","-of","json"]).arg(&path).kill_on_drop(true).output()).await
        .map_err(|_|"Media inspection timed out".to_string())?.map_err(|e|e.to_string())?;
    if !result.status.success() { return Err("Unable to inspect this media file".into()); }
    serde_json::from_slice(&result.stdout).map_err(|e|e.to_string())
}


#[tauri::command]
pub async fn reveal_recording(path: String, state: State<'_, DesktopState>, app: tauri::AppHandle) -> CmdResult<()> {
    use tauri_plugin_opener::OpenerExt;
    let output = state.app_state.get_settings().output_dir;
    let path = recording_cmd::completed_recording_path(std::path::Path::new(&output), std::path::Path::new(&path)).map_err(map_err)?;
    app.opener().reveal_item_in_dir(path).map_err(|e|e.to_string())
}


#[tauri::command]
pub async fn choose_recording_directory(title: String, state: State<'_, DesktopState>, app: tauri::AppHandle) -> CmdResult<Option<String>> {
    use tauri_plugin_dialog::DialogExt;
    let directory=state.app_state.get_settings().output_dir;
    tokio::task::spawn_blocking(move || {
        let mut chooser=app.dialog().file().set_title(title);
        if std::path::Path::new(&directory).is_dir() { chooser=chooser.set_directory(directory); }
        // Calling the native Rust picker avoids automatically granting a directory-wide asset scope.
        chooser.blocking_pick_folder().map(|path| path.into_path().map(|p|p.to_string_lossy().into_owned()).map_err(|e|e.to_string())).transpose()
    }).await.map_err(|e|e.to_string())?
}

/// Check the bundled executables by running their version command; no network or shell.
#[tauri::command]
pub async fn get_runtime_tools() -> CmdResult<Vec<serde_json::Value>> {
    async fn check(name: &str) -> serde_json::Value {
        let mut command = tokio::process::Command::new(stripchat_recorder_lib::core::runtime::tool(name));
        command.arg("-version").kill_on_drop(true);
        match tokio::time::timeout(std::time::Duration::from_secs(5), command.output()).await {
            Ok(Ok(output)) if output.status.success() => serde_json::json!({"name":name,"available":true,"version":String::from_utf8_lossy(&output.stdout).lines().next().unwrap_or("")}),
            Ok(Ok(output)) => serde_json::json!({"name":name,"available":false,"error":format!("Exit status: {}",output.status)}),
            Ok(Err(error)) => serde_json::json!({"name":name,"available":false,"error":error.to_string()}),
            Err(_) => serde_json::json!({"name":name,"available":false,"error":"Version check timed out"}),
        }
    }
    let (ffmpeg, ffprobe) = tokio::join!(check("ffmpeg"), check("ffprobe"));
    Ok(vec![ffmpeg, ffprobe])
}
