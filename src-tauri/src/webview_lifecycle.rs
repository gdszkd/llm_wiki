use std::collections::HashMap;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, Runtime, WebviewWindowBuilder};

use crate::commands::file_sync::FileSyncPayload;
use crate::{api_server, clip_server, commands, TrayAvailabilityState, WINDOW_VISIBILITY_EVENT};

pub(crate) const IDLE_HIBERNATE_DELAY: Duration = Duration::from_secs(60);
pub(crate) const BACKGROUND_WAKE_GRACE: Duration = Duration::from_secs(90);
const MONITOR_TICK_INTERVAL: Duration = Duration::from_secs(15);
const GRAPH_CACHE_EVICT_EVERY_TICKS: u64 = 2; // ~30s
const SCHEDULED_IMPORT_CHECK_EVERY_TICKS: u64 = 4; // ~60s
pub(crate) const SCHEDULED_IMPORT_WAKE_COOLDOWN: Duration = Duration::from_secs(300);
const HIDE_UNMOUNT_GRACE_MS: u64 = 50;
const MAIN_WINDOW_LABEL: &str = "main";

pub struct WebviewLifecycleState {
    inner: Mutex<WebviewLifecycleInner>,
}

struct WebviewLifecycleInner {
    user_visible: bool,
    webview_ready: bool,
    hibernated: bool,
    hibernating: bool,
    allow_exit: bool,
    recreating: bool,
    frontend_busy: bool,
    hidden_since: Option<Instant>,
    last_activity_at: Instant,
    last_wake_at: Instant,
    last_scheduled_wake: HashMap<String, (Option<i64>, Instant)>,
    pending_file_sync: Vec<FileSyncPayload>,
}

impl Default for WebviewLifecycleState {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            inner: Mutex::new(WebviewLifecycleInner {
                user_visible: true,
                webview_ready: false,
                hibernated: false,
                hibernating: false,
                allow_exit: false,
                recreating: false,
                frontend_busy: false,
                hidden_since: None,
                last_activity_at: now,
                last_wake_at: now,
                last_scheduled_wake: HashMap::new(),
                pending_file_sync: Vec::new(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct HibernateInputs {
    user_visible: bool,
    frontend_busy: bool,
    recreating: bool,
    tray_available: bool,
    hidden_elapsed: Option<Duration>,
    idle_elapsed: Duration,
    wake_elapsed: Duration,
    has_pending_file_sync: bool,
    has_pending_clips: bool,
    has_active_agent_or_cli: bool,
}

fn should_hibernate(inputs: HibernateInputs) -> bool {
    if inputs.user_visible
        || inputs.frontend_busy
        || inputs.recreating
        || !inputs.tray_available
        || inputs.has_pending_file_sync
        || inputs.has_pending_clips
        || inputs.has_active_agent_or_cli
    {
        return false;
    }
    let Some(hidden_elapsed) = inputs.hidden_elapsed else {
        return false;
    };
    hidden_elapsed >= IDLE_HIBERNATE_DELAY
        && inputs.idle_elapsed >= IDLE_HIBERNATE_DELAY
        && inputs.wake_elapsed >= BACKGROUND_WAKE_GRACE
}

fn should_prevent_exit_flags(allow_exit: bool, hibernating: bool, hibernated: bool) -> bool {
    !allow_exit && (hibernating || hibernated)
}

fn merge_file_sync_payload(buffer: &mut Vec<FileSyncPayload>, incoming: FileSyncPayload) {
    if let Some(existing) = buffer
        .iter_mut()
        .find(|item| item.project_id == incoming.project_id)
    {
        for task in incoming.tasks {
            if let Some(pos) = existing.tasks.iter().position(|t| t.id == task.id) {
                existing.tasks[pos] = task;
            } else {
                existing.tasks.push(task);
            }
        }
    } else {
        buffer.push(incoming);
    }
}

fn find_due_scheduled_imports(
    state_json: &Value,
    now_ms: i64,
    last_wakes: &HashMap<String, (Option<i64>, Instant)>,
    now_instant: Instant,
) -> Vec<(String, Option<i64>)> {
    let Some(obj) = state_json.as_object() else {
        return Vec::new();
    };
    let mut due = Vec::new();
    for (key, value) in obj {
        if !key.starts_with("scheduledImportConfig:") && key != "scheduledImportConfig" {
            continue;
        }
        let Some(cfg) = value.as_object() else {
            continue;
        };
        let enabled = cfg.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let path = cfg
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let interval_min = cfg.get("interval").and_then(Value::as_f64).unwrap_or(0.0);
        if !enabled || path.is_empty() || !interval_min.is_finite() || interval_min <= 0.0 {
            continue;
        }
        let last_scan = cfg.get("lastScan").and_then(Value::as_i64);
        let interval_ms = (interval_min * 60_000.0).max(1.0) as i64;
        let is_due = match last_scan {
            None => true,
            Some(prev) => now_ms.saturating_sub(prev) >= interval_ms,
        };
        if !is_due {
            continue;
        }
        if let Some((prev_scan, woken_at)) = last_wakes.get(key) {
            if *prev_scan == last_scan
                && now_instant.saturating_duration_since(*woken_at) < SCHEDULED_IMPORT_WAKE_COOLDOWN
            {
                continue;
            }
        }
        due.push((key.clone(), last_scan));
    }
    due
}

fn current_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn is_tray_available<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.try_state::<TrayAvailabilityState>()
        .and_then(|s| s.0.lock().ok().map(|v| *v))
        .unwrap_or(false)
}

fn has_active_agent_or_cli<R: Runtime>(app: &AppHandle<R>) -> bool {
    let agent_active = app
        .try_state::<crate::agent::cancel::AgentCancellationRegistry>()
        .map(|s| s.has_active())
        .unwrap_or(false);
    let claude_active = app
        .try_state::<commands::claude_cli::ClaudeCliState>()
        .map(|s| s.has_active())
        .unwrap_or(false);
    let codex_active = app
        .try_state::<commands::codex_cli::CodexCliState>()
        .map(|s| s.has_active())
        .unwrap_or(false);
    agent_active || claude_active || codex_active
}

pub(crate) fn mark_explicit_quit<R: Runtime>(app: &AppHandle<R>) {
    if let Some(state) = app.try_state::<WebviewLifecycleState>() {
        if let Ok(mut inner) = state.inner.lock() {
            inner.allow_exit = true;
        }
    }
}

pub(crate) fn should_prevent_exit<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.try_state::<WebviewLifecycleState>()
        .and_then(|state| {
            state
                .inner
                .lock()
                .ok()
                .map(|inner| should_prevent_exit_flags(inner.allow_exit, inner.hibernating, inner.hibernated))
        })
        .unwrap_or(false)
}

pub(crate) fn is_user_visible<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.try_state::<WebviewLifecycleState>()
        .and_then(|state| state.inner.lock().ok().map(|inner| inner.user_visible))
        .unwrap_or(true)
}

fn build_main_window<R: Runtime>(app: &AppHandle<R>, visible: bool, focused: bool) -> Result<(), String> {
    if let Some(existing) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        if visible {
            crate::show_and_emit_main_window(&existing);
        }
        return Ok(());
    }
    let Some(mut cfg) = app.config().app.windows.first().cloned() else {
        return Err("Missing window configuration in tauri.conf.json".to_string());
    };
    if cfg.label.trim().is_empty() {
        cfg.label = MAIN_WINDOW_LABEL.to_string();
    }
    cfg.visible = visible;
    cfg.focus = focused;
    let window = WebviewWindowBuilder::from_config(app, &cfg)
        .map_err(|e| format!("Failed to prepare main window builder: {e}"))?
        .visible(visible)
        .focused(focused)
        .build()
        .map_err(|e| format!("Failed to recreate main window: {e}"))?;
    if visible {
        crate::show_and_emit_main_window(&window);
    }
    Ok(())
}

fn clear_recreating_flag<R: Runtime>(app: &AppHandle<R>) {
    if let Some(state) = app.try_state::<WebviewLifecycleState>() {
        if let Ok(mut inner) = state.inner.lock() {
            inner.recreating = false;
        }
    }
}

pub(crate) fn show_or_recreate_main_window<R: Runtime>(app: &AppHandle<R>) {
    let need_create = {
        let Some(state) = app.try_state::<WebviewLifecycleState>() else {
            if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
                crate::show_and_emit_main_window(&window);
            }
            return;
        };
        let Ok(mut inner) = state.inner.lock() else {
            return;
        };
        inner.user_visible = true;
        inner.hidden_since = None;
        inner.hibernated = false;
        inner.hibernating = false;
        inner.last_activity_at = Instant::now();
        if app.get_webview_window(MAIN_WINDOW_LABEL).is_some() {
            false
        } else if inner.recreating {
            return;
        } else {
            inner.recreating = true;
            inner.webview_ready = false;
            true
        }
    };

    if !need_create {
        if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
            crate::show_and_emit_main_window(&window);
        }
        return;
    }

    let app_handle = app.clone();
    let app_for_err = app.clone();
    if let Err(err) = app.run_on_main_thread(move || {
        let res = build_main_window(&app_handle, true, true);
        if let Err(e) = res {
            eprintln!("[webview] failed to recreate visible main window: {e}");
        }
        clear_recreating_flag(&app_handle);
    }) {
        eprintln!("[webview] failed to dispatch main window recreate: {err}");
        clear_recreating_flag(&app_for_err);
    }
}

pub(crate) fn hide_main_window<R: Runtime>(window: &tauri::Window<R>) {
    let app = window.app_handle().clone();
    if let Some(state) = app.try_state::<WebviewLifecycleState>() {
        if let Ok(mut inner) = state.inner.lock() {
            let now = Instant::now();
            inner.user_visible = false;
            inner.hidden_since = Some(now);
            inner.last_activity_at = now;
        }
    }
    // Emit hidden visibility BEFORE `window.hide()` so React unmounts
    // `<AppLayout />` and flushes PreviewPanel writes before macOS WKWebView
    // throttles timers and JS execution on `orderOut`.
    let _ = window.emit(WINDOW_VISIBILITY_EVENT, false);
    api_server::evict_expired_graph_caches();
    release_os_memory();

    let win = window.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(HIDE_UNMOUNT_GRACE_MS)).await;
        if !is_user_visible(&app) {
            let _ = win.hide();
        }
    });
}

pub(crate) fn wake_background_webview<R: Runtime>(app: &AppHandle<R>, reason: &str) {
    let should_create = {
        let Some(state) = app.try_state::<WebviewLifecycleState>() else {
            return;
        };
        let Ok(mut inner) = state.inner.lock() else {
            return;
        };
        let now = Instant::now();
        inner.last_activity_at = now;
        if app.get_webview_window(MAIN_WINDOW_LABEL).is_some() || inner.recreating {
            false
        } else {
            inner.recreating = true;
            inner.user_visible = false;
            inner.hibernated = false;
            inner.webview_ready = false;
            inner.hidden_since = Some(now);
            inner.last_wake_at = now;
            true
        }
    };
    if !should_create {
        return;
    }
    let app_handle = app.clone();
    let app_for_err = app.clone();
    let reason_owned = reason.to_string();
    if let Err(err) = app.run_on_main_thread(move || {
        match build_main_window(&app_handle, false, false) {
            Ok(()) => eprintln!("[webview] woke hidden webview (reason={reason_owned})"),
            Err(e) => eprintln!("[webview] failed to wake hidden webview ({reason_owned}): {e}"),
        }
        clear_recreating_flag(&app_handle);
    }) {
        eprintln!("[webview] failed to dispatch hidden webview wake ({reason}): {err}");
        clear_recreating_flag(&app_for_err);
    }
}

pub(crate) fn dispatch_or_buffer_file_sync<R: Runtime>(app: &AppHandle<R>, payload: FileSyncPayload) {
    let emit_now = {
        let Some(state) = app.try_state::<WebviewLifecycleState>() else {
            let _ = app.emit(commands::file_sync::EVENT_CHANGED, payload);
            return;
        };
        let Ok(mut inner) = state.inner.lock() else {
            return;
        };
        let now = Instant::now();
        inner.last_activity_at = now;
        if inner.webview_ready && app.get_webview_window(MAIN_WINDOW_LABEL).is_some() {
            true
        } else {
            merge_file_sync_payload(&mut inner.pending_file_sync, payload.clone());
            false
        }
    };
    if emit_now {
        let _ = app.emit(commands::file_sync::EVENT_CHANGED, payload);
    } else {
        wake_background_webview(app, "file-sync");
    }
}

pub(crate) fn mark_webview_ready_and_drain<R: Runtime>(app: &AppHandle<R>) {
    let drained = {
        let Some(state) = app.try_state::<WebviewLifecycleState>() else {
            return;
        };
        let Ok(mut inner) = state.inner.lock() else {
            return;
        };
        inner.webview_ready = true;
        let pending = std::mem::take(&mut inner.pending_file_sync);
        if !pending.is_empty() {
            inner.last_activity_at = Instant::now();
        }
        pending
    };
    for payload in drained {
        let _ = app.emit(commands::file_sync::EVENT_CHANGED, payload);
    }
}

pub(crate) fn record_background_activity<R: Runtime>(app: &AppHandle<R>, busy: bool) {
    let Some(state) = app.try_state::<WebviewLifecycleState>() else {
        return;
    };
    if let Ok(mut inner) = state.inner.lock() {
        let was_busy = inner.frontend_busy;
        inner.frontend_busy = busy;
        if busy || was_busy {
            inner.last_activity_at = Instant::now();
        }
    };
}

#[cfg(target_os = "macos")]
extern "C" {
    fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
}

pub(crate) fn release_os_memory() {
    #[cfg(target_os = "macos")]
    unsafe {
        let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

fn read_app_state_json<R: Runtime>(app: &AppHandle<R>) -> Option<Value> {
    let dir = app.path().app_data_dir().ok()?;
    let raw = std::fs::read_to_string(dir.join("app-state.json")).ok()?;
    serde_json::from_str::<Value>(&raw).ok()
}

fn maybe_hibernate_webview<R: Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) else {
        return;
    };
    let tray_ok = is_tray_available(app);
    let clips_pending = clip_server::has_pending_clips();
    let agent_busy = has_active_agent_or_cli(app);

    let proceed = {
        let Some(state) = app.try_state::<WebviewLifecycleState>() else {
            return;
        };
        let Ok(mut inner) = state.inner.lock() else {
            return;
        };
        let now = Instant::now();
        let inputs = HibernateInputs {
            user_visible: inner.user_visible,
            frontend_busy: inner.frontend_busy,
            recreating: inner.recreating,
            tray_available: tray_ok,
            hidden_elapsed: inner.hidden_since.map(|t| now.saturating_duration_since(t)),
            idle_elapsed: now.saturating_duration_since(inner.last_activity_at),
            wake_elapsed: now.saturating_duration_since(inner.last_wake_at),
            has_pending_file_sync: !inner.pending_file_sync.is_empty(),
            has_pending_clips: clips_pending,
            has_active_agent_or_cli: agent_busy,
        };
        if !should_hibernate(inputs) {
            return;
        }
        inner.hibernating = true;
        inner.hibernated = true;
        inner.webview_ready = false;
        true
    };

    if !proceed {
        return;
    }

    let (tx, rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let win_to_destroy = window.clone();
    if let Err(err) = app.run_on_main_thread(move || {
        let res = win_to_destroy.destroy().map_err(|e| e.to_string());
        let _ = tx.send(res);
    }) {
        eprintln!("[webview] failed to dispatch hibernate destroy: {err}");
        if let Some(state) = app.try_state::<WebviewLifecycleState>() {
            if let Ok(mut inner) = state.inner.lock() {
                inner.hibernating = false;
                inner.hibernated = false;
            }
        }
        return;
    }

    let destroy_res = rx.recv_timeout(Duration::from_secs(5));
    if let Some(state) = app.try_state::<WebviewLifecycleState>() {
        if let Ok(mut inner) = state.inner.lock() {
            inner.hibernating = false;
            if !matches!(destroy_res, Ok(Ok(()))) {
                inner.hibernated = false;
            }
        }
    }

    if matches!(destroy_res, Ok(Ok(()))) {
        api_server::clear_all_graph_caches();
        commands::search_index::evict_all_project_indexes();
        release_os_memory();
        eprintln!("[webview] hibernated idle hidden webview to free RAM");
    } else {
        eprintln!("[webview] hibernate destroy did not complete cleanly: {destroy_res:?}");
    }
}

fn maybe_wake_for_scheduled_import<R: Runtime>(app: &AppHandle<R>) {
    if app.get_webview_window(MAIN_WINDOW_LABEL).is_some() {
        return;
    }
    let Some(state_json) = read_app_state_json(app) else {
        return;
    };
    let now_ms = current_epoch_ms();
    let now_instant = Instant::now();
    let should_wake = {
        let Some(state) = app.try_state::<WebviewLifecycleState>() else {
            return;
        };
        let Ok(mut inner) = state.inner.lock() else {
            return;
        };
        let due = find_due_scheduled_imports(
            &state_json,
            now_ms,
            &inner.last_scheduled_wake,
            now_instant,
        );
        if due.is_empty() {
            false
        } else {
            for (key, last_scan) in due {
                inner.last_scheduled_wake.insert(key, (last_scan, now_instant));
            }
            true
        }
    };
    if should_wake {
        wake_background_webview(app, "scheduled-import");
    }
}

pub(crate) fn start_lifecycle_monitor<R: Runtime>(app: AppHandle<R>) {
    std::thread::Builder::new()
        .name("webview-lifecycle".to_string())
        .spawn(move || {
            let mut tick: u64 = 0;
            loop {
                std::thread::sleep(MONITOR_TICK_INTERVAL);
                tick = tick.wrapping_add(1);
                if tick % GRAPH_CACHE_EVICT_EVERY_TICKS == 0 {
                    api_server::evict_expired_graph_caches();
                }
                if app.get_webview_window(MAIN_WINDOW_LABEL).is_some() {
                    maybe_hibernate_webview(&app);
                } else if tick % SCHEDULED_IMPORT_CHECK_EVERY_TICKS == 0 {
                    maybe_wake_for_scheduled_import(&app);
                }
            }
        })
        .expect("failed to spawn webview-lifecycle monitor thread");
}

#[tauri::command]
pub fn get_window_visibility(app: AppHandle) -> bool {
    is_user_visible(&app)
}

#[tauri::command]
pub fn webview_mark_ready(app: AppHandle) {
    mark_webview_ready_and_drain(&app);
}

#[tauri::command]
pub fn report_background_activity(app: AppHandle, busy: bool) {
    record_background_activity(&app, busy);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::file_sync::{FileChangeKind, FileChangeStatus, FileChangeTask};
    use serde_json::json;

    fn sample_task(id: &str, path: &str) -> FileChangeTask {
        FileChangeTask {
            id: id.to_string(),
            project_id: "p1".to_string(),
            path: path.to_string(),
            kind: FileChangeKind::Modified,
            status: FileChangeStatus::Pending,
            hash_before: None,
            hash_after: None,
            size: None,
            mtime_ms: None,
            created_at: 1,
            updated_at: 1,
            retry_count: 0,
            error: None,
            needs_rerun: false,
        }
    }

    fn ready_inputs() -> HibernateInputs {
        HibernateInputs {
            user_visible: false,
            frontend_busy: false,
            recreating: false,
            tray_available: true,
            hidden_elapsed: Some(IDLE_HIBERNATE_DELAY),
            idle_elapsed: IDLE_HIBERNATE_DELAY,
            wake_elapsed: BACKGROUND_WAKE_GRACE,
            has_pending_file_sync: false,
            has_pending_clips: false,
            has_active_agent_or_cli: false,
        }
    }

    #[test]
    fn should_hibernate_respects_all_guards() {
        assert!(should_hibernate(ready_inputs()));

        let mut x = ready_inputs();
        x.user_visible = true;
        assert!(!should_hibernate(x));

        let mut x = ready_inputs();
        x.frontend_busy = true;
        assert!(!should_hibernate(x));

        let mut x = ready_inputs();
        x.recreating = true;
        assert!(!should_hibernate(x));

        let mut x = ready_inputs();
        x.tray_available = false;
        assert!(!should_hibernate(x));

        let mut x = ready_inputs();
        x.hidden_elapsed = Some(Duration::from_secs(59));
        assert!(!should_hibernate(x));

        let mut x = ready_inputs();
        x.hidden_elapsed = None;
        assert!(!should_hibernate(x));

        let mut x = ready_inputs();
        x.idle_elapsed = Duration::from_secs(59);
        assert!(!should_hibernate(x));

        let mut x = ready_inputs();
        x.wake_elapsed = Duration::from_secs(89);
        assert!(!should_hibernate(x));

        let mut x = ready_inputs();
        x.has_pending_file_sync = true;
        assert!(!should_hibernate(x));

        let mut x = ready_inputs();
        x.has_pending_clips = true;
        assert!(!should_hibernate(x));

        let mut x = ready_inputs();
        x.has_active_agent_or_cli = true;
        assert!(!should_hibernate(x));
    }

    #[test]
    fn should_prevent_exit_only_during_hibernation() {
        assert!(!should_prevent_exit_flags(false, false, false)); // visible Cmd+Q exits
        assert!(should_prevent_exit_flags(false, true, false)); // destroying to hibernate
        assert!(should_prevent_exit_flags(false, false, true)); // already hibernated
        assert!(!should_prevent_exit_flags(true, true, true)); // explicit Quit exits
        assert!(!should_prevent_exit_flags(true, false, true)); // explicit Quit exits
    }

    #[test]
    fn merge_file_sync_payload_coalesces_by_project_and_task_id() {
        let mut buf = Vec::new();
        merge_file_sync_payload(
            &mut buf,
            FileSyncPayload {
                project_id: "p1".to_string(),
                tasks: vec![sample_task("t1", "raw/sources/a.md")],
            },
        );
        let mut updated = sample_task("t1", "raw/sources/a.md");
        updated.updated_at = 99;
        merge_file_sync_payload(
            &mut buf,
            FileSyncPayload {
                project_id: "p1".to_string(),
                tasks: vec![updated, sample_task("t2", "raw/sources/b.md")],
            },
        );
        merge_file_sync_payload(
            &mut buf,
            FileSyncPayload {
                project_id: "p2".to_string(),
                tasks: vec![sample_task("t3", "raw/sources/c.md")],
            },
        );
        assert_eq!(buf.len(), 2);
        assert_eq!(buf[0].tasks.len(), 2);
        assert_eq!(buf[0].tasks[0].updated_at, 99);
        assert_eq!(buf[1].project_id, "p2");
    }

    #[test]
    fn find_due_scheduled_imports_checks_interval_and_cooldown() {
        let now_ms: i64 = 10_000_000;
        let now_instant = Instant::now();
        let state = json!({
            "scheduledImportConfig:/a": {
                "enabled": true,
                "path": "/src/a",
                "interval": 60,
                "lastScan": now_ms - 60 * 60_000
            },
            "scheduledImportConfig:/b": {
                "enabled": true,
                "path": "/src/b",
                "interval": 60,
                "lastScan": now_ms - 59 * 60_000
            },
            "scheduledImportConfig:/c": {
                "enabled": false,
                "path": "/src/c",
                "interval": 60,
                "lastScan": null
            },
            "scheduledImportConfig:/d": {
                "enabled": true,
                "path": "",
                "interval": 60,
                "lastScan": null
            },
            "scheduledImportConfig:/e": {
                "enabled": true,
                "path": "/src/e",
                "interval": 30,
                "lastScan": null
            }
        });

        let mut wakes = HashMap::new();
        let due = find_due_scheduled_imports(&state, now_ms, &wakes, now_instant);
        let keys: Vec<_> = due.iter().map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"scheduledImportConfig:/a"));
        assert!(keys.contains(&"scheduledImportConfig:/e"));
        assert_eq!(keys.len(), 2);

        // Cooldown suppresses repeated wake with the same lastScan.
        wakes.insert(
            "scheduledImportConfig:/a".to_string(),
            (Some(now_ms - 60 * 60_000), now_instant),
        );
        let due2 = find_due_scheduled_imports(
            &state,
            now_ms,
            &wakes,
            now_instant + Duration::from_secs(60),
        );
        let keys2: Vec<_> = due2.iter().map(|(k, _)| k.as_str()).collect();
        assert!(!keys2.contains(&"scheduledImportConfig:/a"));
        assert!(keys2.contains(&"scheduledImportConfig:/e"));

        // After cooldown expires, /a becomes due again.
        let due3 = find_due_scheduled_imports(
            &state,
            now_ms,
            &wakes,
            now_instant + SCHEDULED_IMPORT_WAKE_COOLDOWN,
        );
        let keys3: Vec<_> = due3.iter().map(|(k, _)| k.as_str()).collect();
        assert!(keys3.contains(&"scheduledImportConfig:/a"));
    }
}
