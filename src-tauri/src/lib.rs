mod autostart;
mod cron;
mod db;
mod logging;
mod metrics;
mod models;
mod runner;
mod runtime;
mod scheduler;
mod settings;
mod state;
mod triggers;
mod update;
mod windows;

use models::{
    RunRecord, RunStateEvent, RuntimeInfo, RuntimeMeta, Schedule, ScheduleEdit, SchedulePreview,
    Script, ScriptEdit, Trigger, TriggerEdit, TriggerEvent,
};
use state::AppState;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
use update::UpdateInfo;
use uuid::Uuid;

fn now_ms() -> i64 {
    db::now_ms()
}

fn new_script_record(
    id: String,
    name: String,
    path: String,
    runtime_id: String,
    cwd: Option<String>,
    sort_order: i64,
    stop_timeout_sec: i64,
) -> Script {
    let created_at = now_ms();
    Script {
        id,
        name,
        path,
        runtime_id,
        args: Vec::new(),
        cwd,
        env: Default::default(),
        interpreter_path: None,
        process_match: None,
        stop_timeout_sec,
        timeout_sec: None,
        stop_mode: "graceful".into(),
        max_instances: 1,
        instance_policy: "parallel".into(),
        success_codes: "0".into(),
        content_hash: None,
        sort_order,
        enabled: true,
        created_at,
        updated_at: created_at,
        status: "stopped".into(),
        last_error: None,
        last_run_id: None,
    }
}

fn emit_changed(app: &AppHandle) {
    let _ = app.emit("scripts-changed", ());
}

const LOG_TAIL_CHUNK: usize = 64 * 1024;
const LOG_TAIL_MAX_BYTES: usize = 2 * 1024 * 1024;

fn read_log_tail(path: &str, max_lines: usize) -> Result<Vec<String>, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("读取日志失败: {e}"))?;
    let length = file.metadata().map(|value| value.len()).unwrap_or(0);
    let wanted = max_lines.max(1);
    let mut buffer: Vec<u8> = Vec::new();
    let mut position = length;
    let mut newlines = 0usize;
    // Read backward in chunks to avoid loading the whole file.
    while position > 0 && buffer.len() < LOG_TAIL_MAX_BYTES {
        let read = LOG_TAIL_CHUNK
            .min(position as usize)
            .min(LOG_TAIL_MAX_BYTES - buffer.len());
        if read == 0 {
            break;
        }
        position -= read as u64;
        let mut chunk = vec![0u8; read];
        file.seek(SeekFrom::Start(position))
            .map_err(|e| format!("读取日志失败: {e}"))?;
        file.read_exact(&mut chunk)
            .map_err(|e| format!("读取日志失败: {e}"))?;
        newlines += chunk.iter().filter(|value| **value == b'\n').count();
        chunk.extend_from_slice(&buffer);
        buffer = chunk;
        if newlines > wanted {
            break;
        }
    }
    let text = logging::decode_output(&buffer);
    let mut lines = text.lines().collect::<Vec<_>>();
    if position > 0 && !lines.is_empty() {
        // Drop the partial first line at a chunk boundary.
        lines.remove(0);
    }
    let start = lines.len().saturating_sub(wanted);
    Ok(lines[start..]
        .iter()
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect())
}

#[tauri::command]
fn list_scripts(state: State<AppState>) -> Result<Vec<Script>, String> {
    let mut scripts = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::list_scripts(&conn)?
    };
    // The stored status is the latest run row; a run that never got finalized
    // would otherwise stay "running". Live handles are the source of truth.
    let live: std::collections::HashSet<String> = state
        .runs
        .lock()
        .map(|runs| runs.values().map(|run| run.script_id.clone()).collect())
        .unwrap_or_default();
    for script in &mut scripts {
        let marked_active = matches!(script.status.as_str(), "running" | "starting" | "stopping");
        if live.contains(&script.id) {
            if !marked_active {
                script.status = "running".into();
            }
        } else if marked_active {
            script.status = "stopped".into();
        }
    }
    Ok(scripts)
}

#[tauri::command]
fn list_runtime_catalog() -> Vec<RuntimeMeta> {
    runtime::catalog()
}

#[tauri::command]
async fn detect_runtimes(
    state: State<'_, AppState>,
    force: bool,
) -> Result<Vec<RuntimeInfo>, String> {
    if !force
        && let Ok(cache) = state.runtime_cache.lock()
        && let Some((cached_at, cached)) = cache.as_ref()
        && cached_at.elapsed() < std::time::Duration::from_secs(3600)
        && cached.iter().all(runtime::cached_signature_valid)
    {
        return Ok(cached.clone());
    }
    let detected = tauri::async_runtime::spawn_blocking(runtime::detect_all)
        .await
        .map_err(|e| format!("运行时检测任务失败: {e}"))?;
    if let Ok(mut cache) = state.runtime_cache.lock() {
        *cache = Some((std::time::Instant::now(), detected.clone()));
    }
    Ok(detected)
}

#[tauri::command]
fn create_script_from_path(
    app: AppHandle,
    state: State<AppState>,
    path: String,
) -> Result<Script, String> {
    let source = PathBuf::from(&path);
    if !source.exists() || !source.is_file() {
        return Err(format!("脚本文件不存在: {path}"));
    }
    let extension = source
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let spec = runtime::spec_for_extension(extension)
        .ok_or_else(|| format!("无法根据扩展名识别脚本类型: .{extension}"))?;
    let canonical = std::fs::canonicalize(&source).unwrap_or(source.clone());
    let path_key = canonical.display().to_string();
    let name = source
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("未命名脚本")
        .to_string();
    let cwd = source.parent().map(|p| p.display().to_string());
    let script = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        if db::path_exists(&conn, &path_key)? {
            return Err("脚本已在列表中".to_string());
        }
        let sort_order = db::max_sort_order(&conn)? + 1;
        let stop_timeout = settings::get_i64(&conn, "default_stop_timeout", 3).clamp(1, 60);
        let script = new_script_record(
            Uuid::new_v4().to_string(),
            name,
            path_key,
            spec.id.to_string(),
            cwd,
            sort_order,
            stop_timeout,
        );
        db::insert_script(&conn, &script)?;
        script
    };
    emit_changed(&app);
    Ok(script)
}

#[tauri::command]
fn create_new_script(
    app: AppHandle,
    state: State<AppState>,
    name: String,
    runtime_id: String,
    content: String,
) -> Result<Script, String> {
    if name.trim().is_empty() {
        return Err("脚本名称不能为空".to_string());
    }
    let spec =
        runtime::find_spec(&runtime_id).ok_or_else(|| format!("未知运行时: {runtime_id}"))?;
    let extension = spec.extensions.first().copied().unwrap_or("txt");
    let safe_name = name
        .trim()
        .chars()
        .map(|ch| if "<>:\"/\\|?*".contains(ch) { '_' } else { ch })
        .collect::<String>();
    let safe_name = if safe_name.is_empty() {
        "script".to_string()
    } else {
        safe_name
    };
    let script_dir = state.data_dir.join("scripts");
    std::fs::create_dir_all(&script_dir).map_err(|e| format!("创建脚本目录失败: {e}"))?;
    let mut path = script_dir.join(format!("{safe_name}.{extension}"));
    let mut counter = 1;
    while path.exists() {
        path = script_dir.join(format!("{safe_name}-{counter}.{extension}"));
        counter += 1;
    }
    std::fs::write(&path, content).map_err(|e| format!("写入脚本文件失败: {e}"))?;
    let path_text = path.display().to_string();
    let cwd = path.parent().map(|p| p.display().to_string());
    let script = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        let sort_order = db::max_sort_order(&conn)? + 1;
        let stop_timeout = settings::get_i64(&conn, "default_stop_timeout", 3).clamp(1, 60);
        let script = new_script_record(
            Uuid::new_v4().to_string(),
            safe_name,
            path_text,
            spec.id.to_string(),
            cwd,
            sort_order,
            stop_timeout,
        );
        db::insert_script(&conn, &script)?;
        script
    };
    emit_changed(&app);
    Ok(script)
}

#[tauri::command]
async fn update_script(
    app: AppHandle,
    id: String,
    edit: ScriptEdit,
) -> Result<Script, String> {
    if edit.name.trim().is_empty() {
        return Err("脚本名称不能为空".to_string());
    }
    runner::validate_success_codes(&edit.success_codes)?;
    let task_app = app.clone();
    let script = tauri::async_runtime::spawn_blocking(move || {
        let lock = runner::script_lock(&task_app, &id);
        let _guard = lock.lock().map_err(|_| "脚本状态锁失败".to_string())?;
        let state = task_app.state::<AppState>();
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::update_script(&conn, &id, &edit)?;
        db::get_script(&conn, &id)?.ok_or_else(|| "脚本不存在".to_string())
    }).await.map_err(|e| format!("更新脚本失败: {e}"))??;
    emit_changed(&app);
    Ok(script)
}

#[tauri::command]
fn pin_script_hash(
    app: AppHandle,
    state: State<AppState>,
    id: String,
    pinned: bool,
) -> Result<Option<String>, String> {
    let path = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_script(&conn, &id)?
            .ok_or_else(|| "脚本不存在".to_string())?
            .path
    };
    let hash = if pinned {
        Some(logging::sha256_file(std::path::Path::new(&path))?)
    } else {
        None
    };
    {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::set_script_hash(&conn, &id, hash.as_deref())?;
    }
    emit_changed(&app);
    Ok(hash)
}

#[tauri::command]
async fn delete_script(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    delete_file: bool,
) -> Result<(), String> {
    let path = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_script(&conn, &id)?
            .ok_or_else(|| "脚本不存在".to_string())?
            .path
    };
    // Stop the process tree before the row disappears, otherwise the running
    // process keeps going with no UI entry left to stop it.
    let stop_app = app.clone();
    let stop_id = id.clone();
    tauri::async_runtime::spawn_blocking(move || runner::delete_script(&stop_app, &stop_id))
        .await
        .map_err(|e| format!("停止脚本失败: {e}"))??;
    if delete_file {
        let path = PathBuf::from(path);
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| format!("删除脚本文件失败: {e}"))?;
        }
    }
    scheduler::wake(&app);
    emit_changed(&app);
    // Trigger actions that referenced the script may have been trimmed.
    let _ = app.emit("triggers-changed", ());
    Ok(())
}

#[tauri::command]
fn reorder_scripts(app: AppHandle, state: State<AppState>, ids: Vec<String>) -> Result<(), String> {
    let mut conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    db::reorder_scripts(&mut conn, &ids)?;
    drop(conn);
    emit_changed(&app);
    Ok(())
}

/// Spawns blocking process work off the event-loop thread, which would
/// otherwise stall window messages and freeze the panel.
#[tauri::command]
async fn run_script(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<RunStateEvent, String> {
    let script = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_script(&conn, &id)?.ok_or_else(|| "脚本不存在".to_string())?
    };
    tauri::async_runtime::spawn_blocking(move || runner::start(&app, script))
        .await
        .map_err(|e| format!("启动任务失败: {e}"))?
}

#[tauri::command]
async fn stop_script(app: AppHandle, state: State<'_, AppState>, id: String) -> Result<(), String> {
    let script_exists = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_script(&conn, &id)?.is_some()
    };
    if !script_exists {
        return Err("脚本不存在".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || runner::stop(&app, &id))
        .await
        .map_err(|e| format!("停止任务失败: {e}"))?
}

#[tauri::command]
async fn stop_all_scripts(app: AppHandle) {
    let _ = tauri::async_runtime::spawn_blocking(move || runner::stop_all(&app, false)).await;
}

#[tauri::command]
async fn adopt_external_runs(app: AppHandle) -> Result<usize, String> {
    tauri::async_runtime::spawn_blocking(move || runner::adopt_external(&app))
        .await
        .map_err(|e| format!("接管任务失败: {e}"))?
}

#[tauri::command]
fn set_log_streaming(state: State<AppState>, visible: bool) {
    state
        .log_streaming
        .store(visible, std::sync::atomic::Ordering::Relaxed);
}

#[tauri::command]
async fn get_run_log(
    state: State<'_, AppState>,
    run_id: String,
    max_lines: usize,
) -> Result<Vec<String>, String> {
    let active = state
        .runs
        .lock()
        .ok()
        .and_then(|runs| runs.get(&run_id).map(|run| run.ring.snapshot()))
        .unwrap_or_default();
    if !active.is_empty() {
        let start = active.len().saturating_sub(max_lines.max(1));
        return Ok(active[start..]
            .iter()
            .map(|line| format!("[{}] {}", line.stream, line.line))
            .collect());
    }
    let path = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_run_log_path(&conn, &run_id)?
    };
    let Some(path) = path.filter(|value| !value.is_empty()) else {
        return Ok(Vec::new());
    };
    tauri::async_runtime::spawn_blocking(move || read_log_tail(&path, max_lines))
        .await
        .map_err(|e| format!("读取日志任务失败: {e}"))?
}

/// Launches a helper whose output nobody reads. Standard streams are
/// explicitly null on purpose: Rust's spawn makes inherited std handles
/// inheritable, so a slot holding a handle this process cannot use — the
/// app's stdin after the console it was started from went away — fails with
/// `ERROR_INVALID_HANDLE` before the child exists.
fn spawn_silent(program: &str, arg: &str) -> Result<(), String> {
    use std::process::Stdio;
    std::process::Command::new(program)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开文件失败: {e}"))
}

#[cfg(windows)]
pub(crate) fn spawn_opener(program: &str, path: &str) -> Result<(), String> {
    // Used by the updater module as well.
    spawn_silent(program, path)
}

#[cfg(not(windows))]
pub(crate) fn spawn_opener(_program: &str, path: &str) -> Result<(), String> {
    spawn_silent("xdg-open", path)
}

#[tauri::command]
fn open_log_file(state: State<AppState>, run_id: String) -> Result<(), String> {
    let path = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_run_log_path(&conn, &run_id)?
    }
    .filter(|value| !value.is_empty())
    .ok_or_else(|| "该运行没有日志文件".to_string())?;
    if !std::path::Path::new(&path).exists() {
        return Err("日志文件不存在".to_string());
    }
    spawn_opener("explorer.exe", &path)
}

#[tauri::command]
async fn reveal_log_file(state: State<'_, AppState>, run_id: String) -> Result<(), String> {
    let path = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_run_log_path(&conn, &run_id)?
    }
    .filter(|value| !value.is_empty())
    .ok_or_else(|| "该运行没有日志文件".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let path = std::path::Path::new(&path);
        if !path.is_file() { return Err("日志文件不存在".to_string()); }
        #[cfg(windows)]
        { reveal_file_windows(path) }
        #[cfg(not(windows))]
        {
            let parent = path.parent().ok_or_else(|| "日志文件不存在".to_string())?;
            spawn_opener("xdg-open", &parent.to_string_lossy())
        }
    }).await.map_err(|e| format!("定位日志任务失败: {e}"))?
}

#[cfg(windows)]
fn reveal_file_windows(path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::{
        ILClone, ILFindLastID, ILFree, ILRemoveLastID, SHOpenFolderAndSelectItems,
        SHParseDisplayName,
    };

    let path = path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    // This runs on the blocking pool. Keep the COM apartment and both item
    // lists alive until Explorer has handled the selection request.
    let status = unsafe {
        let initialized = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        if initialized < 0 {
            return Err(format!("初始化资源管理器失败: 0x{:08X}", initialized as u32));
        }

        let mut file = null_mut();
        let parsed = SHParseDisplayName(path.as_ptr(), null_mut(), &mut file, 0, null_mut());
        let status = if parsed < 0 {
            parsed
        } else {
            // Pass the absolute parent item and the file's ID relative to it.
            let child = ILFindLastID(file).cast_const();
            let folder = ILClone(file);
            let status = if folder.is_null() {
                windows_sys::Win32::Foundation::E_OUTOFMEMORY
            } else {
                let status = if ILRemoveLastID(folder) != 0 {
                    SHOpenFolderAndSelectItems(folder, 1, &child, 0)
                } else {
                    windows_sys::Win32::Foundation::E_INVALIDARG
                };
                ILFree(folder);
                status
            };
            CoTaskMemFree(file.cast());
            status
        };
        CoUninitialize();
        status
    };
    if status < 0 {
        return Err(format!("定位日志文件失败: 0x{:08X}", status as u32));
    }
    Ok(())
}

#[tauri::command]
fn open_script_in_editor(state: State<AppState>, id: String) -> Result<(), String> {
    let path = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_script(&conn, &id)?.map(|script| script.path)
    }
    .ok_or_else(|| "脚本不存在".to_string())?;
    if !std::path::Path::new(&path).exists() {
        return Err("脚本文件不存在".to_string());
    }
    spawn_opener("notepad.exe", &path)
}

#[tauri::command]
fn list_runs(
    state: State<AppState>,
    script_id: Option<String>,
    status: Option<String>,
    source: Option<String>,
    limit: Option<i64>,
) -> Result<Vec<RunRecord>, String> {
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    db::list_runs(
        &conn,
        script_id.as_deref(),
        status.as_deref(),
        source.as_deref(),
        limit.unwrap_or(200),
    )
}

#[tauri::command]
fn clear_runs(
    app: AppHandle,
    state: State<AppState>,
    before_ms: Option<i64>,
) -> Result<usize, String> {
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    let count = db::clear_runs(&conn, before_ms)?;
    drop(conn);
    let _ = app.emit("runs-changed", ());
    Ok(count)
}

#[tauri::command]
fn list_schedules(state: State<AppState>) -> Result<Vec<Schedule>, String> {
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    db::list_schedules(&conn)
}

fn schedule_next_for_edit(edit: &ScheduleEdit) -> Result<Option<i64>, String> {
    scheduler::initial_next(
        &edit.kind,
        &edit.expression,
        &edit.timezone,
        edit.restart_delay_sec,
        now_ms(),
    )
}

#[tauri::command]
fn create_schedule(
    app: AppHandle,
    state: State<AppState>,
    edit: ScheduleEdit,
) -> Result<Schedule, String> {
    if edit.name.trim().is_empty() {
        return Err("计划名称不能为空".to_string());
    }
    runner::validate_success_codes(&edit.success_codes)?;
    {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        if db::get_script(&conn, &edit.script_id)?.is_none() {
            return Err("计划关联的脚本不存在".to_string());
        }
    }
    let next = schedule_next_for_edit(&edit)?;
    let now = now_ms();
    let schedule = Schedule {
        id: Uuid::new_v4().to_string(),
        name: edit.name,
        script_id: edit.script_id,
        kind: edit.kind,
        expression: edit.expression,
        timezone: edit.timezone,
        enabled: edit.enabled,
        overlap_policy: edit.overlap_policy,
        catch_up: edit.catch_up,
        timeout_sec: edit.timeout_sec,
        success_codes: edit.success_codes,
        restart_delay_sec: edit.restart_delay_sec,
        max_restarts: edit.max_restarts,
        backoff: edit.backoff,
        next_run_at: next,
        last_run_at: None,
        last_status: None,
        last_error: None,
        last_run_id: None,
        created_at: now,
        updated_at: now,
    };
    {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::insert_schedule(&conn, &schedule)?;
    }
    scheduler::wake(&app);
    let _ = app.emit("schedules-changed", ());
    Ok(schedule)
}

#[tauri::command]
async fn update_schedule(
    app: AppHandle,
    id: String,
    edit: ScheduleEdit,
) -> Result<Schedule, String> {
    if edit.name.trim().is_empty() {
        return Err("计划名称不能为空".to_string());
    }
    runner::validate_success_codes(&edit.success_codes)?;
    let next = schedule_next_for_edit(&edit)?;
    let task_app = app.clone();
    let schedule = tauri::async_runtime::spawn_blocking(move || {
        let state = task_app.state::<AppState>();
        let lock = scheduler::schedule_lock(&task_app, &id);
        let _guard = lock.lock().map_err(|_| "计划状态锁失败".to_string())?;
        let old_script_id = {
            let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
            db::get_schedule(&conn, &id)?.ok_or_else(|| "计划不存在".to_string())?.script_id
        };
        let script_lock = runner::script_lock(&task_app, &old_script_id);
        let _script_guard = script_lock.lock().map_err(|_| "脚本状态锁失败".to_string())?;
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        if db::get_script(&conn, &edit.script_id)?.is_none() {
            return Err("计划关联的脚本不存在".to_string());
        }
        db::update_schedule(&conn, &id, &edit, next)?;
        db::get_schedule(&conn, &id)?.ok_or_else(|| "计划不存在".to_string())
    }).await.map_err(|e| format!("更新计划失败: {e}"))??;
    scheduler::wake(&app);
    let _ = app.emit("schedules-changed", ());
    Ok(schedule)
}

#[tauri::command]
async fn delete_schedule(app: AppHandle, id: String) -> Result<(), String> {
    let task_app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = task_app.state::<AppState>();
        let lock = scheduler::schedule_lock(&task_app, &id);
        let _guard = lock.lock().map_err(|_| "计划状态锁失败".to_string())?;
        let old_script_id = {
            let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
            db::get_schedule(&conn, &id)?.ok_or_else(|| "计划不存在".to_string())?.script_id
        };
        let script_lock = runner::script_lock(&task_app, &old_script_id);
        let _script_guard = script_lock.lock().map_err(|_| "脚本状态锁失败".to_string())?;
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::delete_schedule(&conn, &id)
    }).await.map_err(|e| format!("删除计划失败: {e}"))??;
    scheduler::wake(&app);
    let _ = app.emit("schedules-changed", ());
    Ok(())
}

#[tauri::command]
async fn run_schedule_now(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<String, String> {
    let schedule = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_schedule(&conn, &id)?.ok_or_else(|| "计划不存在".to_string())?
    };
    tauri::async_runtime::spawn_blocking(move || scheduler::run_now(&app, &schedule))
        .await
        .map_err(|e| format!("启动任务失败: {e}"))?
}

#[tauri::command]
fn preview_schedule(
    kind: String,
    expression: String,
    timezone: Option<String>,
    count: Option<usize>,
) -> SchedulePreview {
    match cron::preview(
        &kind,
        &expression,
        timezone.as_deref().unwrap_or("local"),
        now_ms(),
        count.unwrap_or(5),
    ) {
        Ok(next) => SchedulePreview { next, error: None },
        Err(error) => SchedulePreview {
            next: Vec::new(),
            error: Some(error),
        },
    }
}

#[tauri::command]
fn list_triggers(state: State<AppState>) -> Result<Vec<Trigger>, String> {
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    db::list_triggers(&conn)
}

fn validate_trigger_edit(edit: &TriggerEdit) -> Result<(), String> {
    if edit.name.trim().is_empty() {
        return Err("触发器名称不能为空".to_string());
    }
    serde_json::from_str::<serde_json::Value>(&edit.config_json)
        .map_err(|e| format!("触发器条件 JSON 无效: {e}"))?;
    let actions: Vec<serde_json::Value> = serde_json::from_str(&edit.actions_json)
        .map_err(|e| format!("触发器动作 JSON 无效: {e}"))?;
    const ALLOWED: &[&str] = &[
        "run_script",
        "stop_script",
        "restart_script",
        "enable_trigger",
        "disable_trigger",
        "notify",
    ];
    for action in actions {
        let kind = action
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        if !ALLOWED.contains(&kind) {
            return Err(format!("不允许的触发器动作: {kind}"));
        }
    }
    Ok(())
}

#[tauri::command]
fn create_trigger(
    app: AppHandle,
    state: State<AppState>,
    edit: TriggerEdit,
) -> Result<Trigger, String> {
    validate_trigger_edit(&edit)?;
    let now = now_ms();
    let trigger = Trigger {
        id: Uuid::new_v4().to_string(),
        name: edit.name,
        enabled: edit.enabled,
        event_type: edit.event_type,
        config_json: edit.config_json,
        actions_json: edit.actions_json,
        cooldown_sec: edit.cooldown_sec.max(0),
        last_triggered_at: None,
        last_result: None,
        created_at: now,
        updated_at: now,
    };
    {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::insert_trigger(&conn, &trigger)?;
    }
    triggers::wake(&app);
    let _ = app.emit("triggers-changed", ());
    Ok(trigger)
}

#[tauri::command]
fn update_trigger(
    app: AppHandle,
    state: State<AppState>,
    id: String,
    edit: TriggerEdit,
) -> Result<Trigger, String> {
    validate_trigger_edit(&edit)?;
    {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::update_trigger(&conn, &id, &edit)?;
    }
    triggers::wake(&app);
    let _ = app.emit("triggers-changed", ());
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    db::get_trigger(&conn, &id)?.ok_or_else(|| "触发器不存在".to_string())
}

#[tauri::command]
fn delete_trigger(app: AppHandle, state: State<AppState>, id: String) -> Result<(), String> {
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    db::delete_trigger(&conn, &id)?;
    drop(conn);
    triggers::wake(&app);
    let _ = app.emit("triggers-changed", ());
    Ok(())
}

#[tauri::command]
async fn trigger_now(app: AppHandle, id: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || triggers::fire_manual(&app, &id))
        .await
        .map_err(|e| format!("启动任务失败: {e}"))?
}

#[tauri::command]
fn list_trigger_events(
    state: State<AppState>,
    limit: Option<i64>,
) -> Result<Vec<TriggerEvent>, String> {
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    db::list_trigger_events(&conn, limit.unwrap_or(100))
}

#[tauri::command]
fn get_settings(state: State<AppState>) -> Result<HashMap<String, String>, String> {
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    settings::all(&conn)
}

fn apply_hotkey(app: &AppHandle) -> Result<(), String> {
    let hotkey = {
        let state = app.state::<AppState>();
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        settings::get(&conn, "hotkey_show_panel").unwrap_or_default()
    };
    let shortcuts = app.global_shortcut();
    let _ = shortcuts.unregister_all();
    if hotkey.trim().is_empty() {
        return Ok(());
    }
    shortcuts
        .register(hotkey.as_str())
        .map_err(|e| format!("注册快捷键失败: {e}"))
}

#[tauri::command]
fn update_settings(
    app: AppHandle,
    state: State<AppState>,
    values: HashMap<String, String>,
) -> Result<HashMap<String, String>, String> {
    {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        settings::update(&conn, &values)?;
    }
    let prune_app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = prune_app.state::<AppState>();
        logging::auto_prune_logs(&state.db, &state.log_registration, &state.data_dir);
    });
    let autostart_enabled = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        settings::get_bool(&conn, "start_with_windows", false)
    };
    let autostart_result = autostart::apply(autostart_enabled);
    let hotkey_result = apply_hotkey(&app);
    scheduler::wake(&app);
    triggers::wake(&app);
    let _ = app.emit("settings-changed", ());
    autostart_result?;
    hotkey_result?;
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    settings::all(&conn)
}

#[tauri::command]
async fn close_panel(app: AppHandle) {
    windows::close_panel(&app);
}

/// Must be `async`: a synchronous command runs on the event-loop thread, where
/// creating a window deadlocks on Windows.
#[tauri::command]
async fn show_main(app: AppHandle) -> Result<(), String> {
    windows::ensure_main(&app)
        .map(|_| ())
        .map_err(|e| format!("打开主窗口失败: {e}"))
}

#[tauri::command]
fn exit_app(app: AppHandle) {
    windows::exit_app(&app);
}

#[tauri::command]
async fn check_update(app: AppHandle) -> Result<UpdateInfo, String> {
    update::check(&app).await
}

/// Returns the cached result of the last check; never touches the network.
#[tauri::command]
fn last_update_result() -> Option<UpdateInfo> {
    update::last_result()
}

#[tauri::command]
async fn install_update(app: AppHandle) -> Result<(), String> {
    update::install_latest(app).await
}

#[tauri::command]
fn open_release_page(url: String) -> Result<(), String> {
    update::open_release_page(&url)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if args.iter().any(|arg| arg == "--show-panel") {
                windows::open_panel(app);
            } else {
                windows::open_main(app);
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state == ShortcutState::Pressed {
                        windows::open_panel(app);
                    }
                })
                .build(),
        )
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            logging::init_app_log(&data_dir);
            let conn = db::open(&data_dir)
                .map_err(|e| Box::<dyn std::error::Error>::from(std::io::Error::other(e)))?;
            let autostart_enabled = settings::get_bool(&conn, "start_with_windows", false);
            let open_panel = settings::get_bool(&conn, "open_panel_on_start", false);
            app.manage(AppState::new(conn, data_dir));
            let prune_app = app.handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                let state = prune_app.state::<AppState>();
                logging::auto_prune_logs(&state.db, &state.log_registration, &state.data_dir);
            });
            let _ = autostart::apply(autostart_enabled);
            windows::setup_tray(app)?;
            scheduler::start(app.handle());
            triggers::start(app.handle());
            if let Err(error) = apply_hotkey(app.handle()) {
                logging::app_log("WARN", &error);
            }
            if open_panel {
                let _ = windows::ensure_panel(app.handle());
            }
            if std::env::args().any(|arg| arg == "--show-main") {
                let _ = windows::ensure_main(app.handle());
            }
            if std::env::args().any(|arg| arg == "--show-panel") {
                windows::open_panel(app.handle());
            }
            // The app usually starts without any window, so the automatic update
            // check has to live here instead of in the frontend.
            let update_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if let Ok(Some(info)) = update::auto_check(&update_handle).await {
                    windows::notify_new_version(&update_handle, &info.latest_version);
                    let _ = update_handle.emit("update-check-result", &info);
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_scripts,
            list_runtime_catalog,
            detect_runtimes,
            create_script_from_path,
            create_new_script,
            update_script,
            pin_script_hash,
            delete_script,
            reorder_scripts,
            run_script,
            stop_script,
            stop_all_scripts,
            adopt_external_runs,
            set_log_streaming,
            get_run_log,
            open_log_file,
            reveal_log_file,
            open_script_in_editor,
            list_runs,
            clear_runs,
            list_schedules,
            create_schedule,
            update_schedule,
            delete_schedule,
            run_schedule_now,
            preview_schedule,
            list_triggers,
            create_trigger,
            update_trigger,
            delete_trigger,
            trigger_now,
            list_trigger_events,
            get_settings,
            update_settings,
            close_panel,
            show_main,
            exit_app,
            check_update,
            last_update_result,
            install_update,
            open_release_page,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::ExitRequested { api, .. } = event
                && let Some(state) = app.try_state::<AppState>()
                && !state.exiting.load(std::sync::atomic::Ordering::SeqCst)
            {
                api.prevent_exit();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::read_log_tail;
    use std::io::Write;

    #[test]
    fn log_tail_starts_on_a_line_boundary() {
        let path = std::env::temp_dir().join(format!("lsm-log-{}.log", uuid::Uuid::new_v4()));
        let padding = "x".repeat(110);
        {
            let mut file =
                std::io::BufWriter::new(std::fs::File::create(&path).expect("create log"));
            for index in 0..5000 {
                writeln!(file, "line {index:04} {padding}").expect("write log line");
            }
            file.flush().expect("flush log");
        }
        let lines = read_log_tail(path.to_str().unwrap(), 500).expect("read tail");
        assert_eq!(lines.len(), 500);
        assert_eq!(lines.first().unwrap(), &format!("line 4500 {padding}"));
        assert_eq!(lines.last().unwrap(), &format!("line 4999 {padding}"));
        std::fs::remove_file(path).expect("remove log");
    }

    #[test]
    fn log_tail_returns_only_requested_lines() {
        let path = std::env::temp_dir().join(format!("lsm-log-{}.log", uuid::Uuid::new_v4()));
        std::fs::write(&path, "first\nsecond\nthird").expect("write log");
        let lines = read_log_tail(path.to_str().unwrap(), 2).expect("read tail");
        assert_eq!(lines, vec!["second".to_string(), "third".to_string()]);
        std::fs::remove_file(path).expect("remove log");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::spawn_silent;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, SetStdHandle};

    const CHILD_ENV: &str = "LSM_DEAD_STD_HANDLE_CHILD";
    const TEST_NAME: &str = "windows_tests::opener_spawns_with_a_dead_inherited_std_handle";

    /// Restores whatever the harness had installed, even on panic.
    struct RestoreStdHandle {
        saved: (u32, HANDLE),
    }

    impl Drop for RestoreStdHandle {
        fn drop(&mut self) {
            unsafe { SetStdHandle(self.saved.0, self.saved.1) };
        }
    }

    /// Regression: "编辑" reported `打开文件失败: 句柄无效。 (os error 6)`.
    /// The app's stdin slot held a handle the process could no longer use, and
    /// Rust's spawn makes inherited std handles inheritable, so the opener's
    /// `CreateProcess` failed before Notepad started. Null stdio avoids it.
    ///
    /// Std handles are per process, so the corruption runs in a child copy of
    /// this test binary; leaving it installed in the harness process would
    /// break every other test that spawns with inherited stdio.
    #[test]
    fn opener_spawns_with_a_dead_inherited_std_handle() {
        if std::env::var_os(CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("current test binary");
            let output = std::process::Command::new(exe)
                .args(["--exact", TEST_NAME])
                .env(CHILD_ENV, "1")
                .output()
                .expect("re-run this test in a child process");
            assert!(
                output.status.success(),
                "isolated run failed:\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let slot = STD_INPUT_HANDLE;
        let _restore = RestoreStdHandle {
            saved: (slot, unsafe { GetStdHandle(slot) }),
        };
        // Install a real handle, then close it: the slot keeps the stale value,
        // which is exactly the state the app was in when the edit failed.
        let file =
            std::fs::File::open(std::env::current_exe().expect("current exe")).expect("open exe");
        let handle = file.as_raw_handle() as HANDLE;
        unsafe { SetStdHandle(slot, handle) };
        drop(file);
        assert_eq!(
            unsafe { GetStdHandle(slot) },
            handle,
            "the closed handle stays in the slot"
        );

        let program =
            std::env::var("COMSPEC").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into());
        spawn_silent(&program, "/c")
            .expect("the opener must not depend on the inherited std handles");
    }
}
