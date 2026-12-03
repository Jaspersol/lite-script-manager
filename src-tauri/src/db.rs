use crate::models::{
    RunRecord, Schedule, ScheduleEdit, Script, ScriptEdit, Trigger, TriggerEdit, TriggerEvent,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn open(data_dir: &Path) -> Result<Connection, String> {
    std::fs::create_dir_all(data_dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
    let db_path = data_dir.join("litescriptmanager.sqlite3");
    let conn = Connection::open(db_path).map_err(|e| format!("打开数据库失败: {e}"))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=ON;
         CREATE TABLE IF NOT EXISTS scripts (
             id TEXT PRIMARY KEY,
             name TEXT NOT NULL,
             path TEXT NOT NULL,
             runtime_id TEXT NOT NULL,
             args_json TEXT NOT NULL DEFAULT '[]',
             cwd TEXT,
             env_json TEXT NOT NULL DEFAULT '{}',
             interpreter_path TEXT,
             process_match TEXT,
             stop_timeout_sec INTEGER NOT NULL DEFAULT 3,
             timeout_sec INTEGER,
             stop_mode TEXT NOT NULL DEFAULT 'graceful',
             max_instances INTEGER NOT NULL DEFAULT 1,
             instance_policy TEXT NOT NULL DEFAULT 'parallel',
             success_codes TEXT NOT NULL DEFAULT '0',
             content_hash TEXT,
             sort_order INTEGER NOT NULL DEFAULT 0,
             enabled INTEGER NOT NULL DEFAULT 1,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS runs (
             id TEXT PRIMARY KEY,
             script_id TEXT NOT NULL,
             status TEXT NOT NULL,
             pid INTEGER,
             started_at INTEGER NOT NULL,
             ended_at INTEGER,
             exit_code INTEGER,
             log_path TEXT,
             error TEXT,
             trigger_source TEXT NOT NULL DEFAULT 'manual',
             trigger_id TEXT,
             stop_reason TEXT,
             peak_memory_bytes INTEGER,
             cpu_time_ms INTEGER,
             timeout_sec INTEGER,
             log_bytes INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_runs_script_started ON runs(script_id, started_at DESC);
         CREATE INDEX IF NOT EXISTS idx_runs_status ON runs(status);
         CREATE INDEX IF NOT EXISTS idx_runs_started ON runs(started_at DESC);
         CREATE TABLE IF NOT EXISTS schedules (
             id TEXT PRIMARY KEY,
             name TEXT NOT NULL,
             script_id TEXT NOT NULL,
             kind TEXT NOT NULL,
             expression TEXT NOT NULL,
             timezone TEXT NOT NULL DEFAULT 'local',
             enabled INTEGER NOT NULL DEFAULT 1,
             overlap_policy TEXT NOT NULL DEFAULT 'skip',
             catch_up TEXT NOT NULL DEFAULT 'none',
             timeout_sec INTEGER,
             success_codes TEXT NOT NULL DEFAULT '0',
             restart_delay_sec INTEGER NOT NULL DEFAULT 0,
             max_restarts INTEGER NOT NULL DEFAULT 0,
             backoff INTEGER NOT NULL DEFAULT 0,
             next_run_at INTEGER,
             last_run_at INTEGER,
             last_status TEXT,
             last_error TEXT,
             last_run_id TEXT,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_schedules_next ON schedules(enabled, next_run_at);
         CREATE TABLE IF NOT EXISTS schedule_pending (
             schedule_id TEXT NOT NULL REFERENCES schedules(id) ON DELETE CASCADE,
             due_at INTEGER NOT NULL,
             PRIMARY KEY (schedule_id, due_at)
         );
         CREATE TABLE IF NOT EXISTS triggers (
             id TEXT PRIMARY KEY,
             name TEXT NOT NULL,
             enabled INTEGER NOT NULL DEFAULT 1,
             event_type TEXT NOT NULL,
             config_json TEXT NOT NULL DEFAULT '{}',
             actions_json TEXT NOT NULL DEFAULT '[]',
             cooldown_sec INTEGER NOT NULL DEFAULT 0,
             last_triggered_at INTEGER,
             last_result TEXT,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS trigger_events (
             id TEXT PRIMARY KEY,
             trigger_id TEXT NOT NULL,
             fired_at INTEGER NOT NULL,
             event TEXT NOT NULL,
             result TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_trigger_events_time ON trigger_events(fired_at DESC);
         CREATE TABLE IF NOT EXISTS settings (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );",
    )
    .map_err(|e| format!("初始化数据库失败: {e}"))?;

    for (column, definition) in [
        ("interpreter_path", "TEXT"),
        ("process_match", "TEXT"),
        ("stop_timeout_sec", "INTEGER NOT NULL DEFAULT 3"),
        ("timeout_sec", "INTEGER"),
        ("stop_mode", "TEXT NOT NULL DEFAULT 'graceful'"),
        ("max_instances", "INTEGER NOT NULL DEFAULT 1"),
        ("instance_policy", "TEXT NOT NULL DEFAULT 'parallel'"),
        ("success_codes", "TEXT NOT NULL DEFAULT '0'"),
        ("content_hash", "TEXT"),
    ] {
        add_column_if_missing(&conn, "scripts", column, definition)?;
    }
    for (column, definition) in [
        ("trigger_source", "TEXT NOT NULL DEFAULT 'manual'"),
        ("trigger_id", "TEXT"),
        ("stop_reason", "TEXT"),
        ("peak_memory_bytes", "INTEGER"),
        ("cpu_time_ms", "INTEGER"),
        ("timeout_sec", "INTEGER"),
        ("log_bytes", "INTEGER"),
    ] {
        add_column_if_missing(&conn, "runs", column, definition)?;
    }
    add_column_if_missing(&conn, "schedules", "failure_count", "INTEGER NOT NULL DEFAULT 0")?;

    // Runs still open at startup died with the previous session (their Job
    // Object closed with the process). That is an interruption, not a script failure.
    let _ = conn.execute(
        "UPDATE runs SET status='stopped', stop_reason='app_exit', ended_at=?1
         WHERE status IN ('running','stopping','starting','queued')",
        params![now_ms()],
    );
    // The in-memory dispatch queue does not survive a restart. Restore a
    // pending retry instead of leaving a placeholder marked as running forever.
    recover_queued_schedules(&conn, now_ms())?;
    // Older builds stored Windows exit codes as signed i32, so codes above
    // i32::MAX (e.g. 0xC0000005) were persisted as negative numbers. Reinterpret
    // those bits as unsigned; rows that are already positive are untouched.
    let _ = conn.execute(
        "UPDATE runs SET exit_code = exit_code + 4294967296 WHERE exit_code < 0",
        [],
    );
    set_setting(&conn, "app_version", env!("CARGO_PKG_VERSION"))?;
    Ok(conn)
}

fn recover_queued_schedules(conn: &Connection, now: i64) -> Result<(), String> {
    conn.execute(
        "UPDATE schedules SET last_status='queued', last_error='应用重启后等待重新执行',
             last_run_id=NULL, next_run_at=?1, updated_at=?1
         WHERE last_status='running' AND last_run_id LIKE 'queued-%'",
        params![now],
    ).map_err(|e| format!("恢复排队计划失败: {e}"))?;
    Ok(())
}

fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<(), String> {
    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name=?2",
            params![table, column],
            |row| row.get(0),
        )
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    if exists == 0 {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
            [],
        )
        .map_err(|e| format!("升级数据库字段 {column} 失败: {e}"))?;
    }
    Ok(())
}

const SCRIPT_SELECT: &str = "SELECT s.id, s.name, s.path, s.runtime_id, s.args_json, s.cwd,
        s.env_json, s.interpreter_path, s.process_match, s.stop_timeout_sec, s.timeout_sec,
        s.stop_mode, s.max_instances, s.instance_policy, s.success_codes, s.content_hash,
        s.sort_order, s.enabled, s.created_at, s.updated_at,
        r.id, r.status, r.error, r.exit_code
     FROM scripts s
     LEFT JOIN runs r ON r.id = (
         SELECT id FROM runs WHERE script_id = s.id ORDER BY started_at DESC LIMIT 1
     )";

fn script_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Script> {
    let args_json: String = row.get(4)?;
    let env_json: String = row.get(6)?;
    let last_run_id: Option<String> = row.get(20)?;
    let last_status: Option<String> = row.get(21)?;
    let last_error: Option<String> = row.get(22)?;
    let last_exit: Option<u32> = row.get(23)?;
    let mut script = Script {
        id: row.get(0)?,
        name: row.get(1)?,
        path: row.get(2)?,
        runtime_id: row.get(3)?,
        args: serde_json::from_str(&args_json).unwrap_or_default(),
        cwd: row.get(5)?,
        env: serde_json::from_str(&env_json).unwrap_or_default(),
        interpreter_path: row.get(7)?,
        process_match: row.get(8)?,
        stop_timeout_sec: row.get(9)?,
        timeout_sec: row.get(10)?,
        stop_mode: row.get(11)?,
        max_instances: row.get(12)?,
        instance_policy: row.get(13)?,
        success_codes: row.get(14)?,
        content_hash: row.get(15)?,
        sort_order: row.get(16)?,
        enabled: row.get::<_, i64>(17)? != 0,
        created_at: row.get(18)?,
        updated_at: row.get(19)?,
        status: "stopped".into(),
        last_error: None,
        last_run_id: None,
    };
    if let Some(run_id) = last_run_id {
        script.last_run_id = Some(run_id);
        let status = last_status.unwrap_or_default();
        script.status = match status.as_str() {
            "running" | "starting" | "stopping" | "queued" => status.clone(),
            "failed" => "failed".into(),
            _ => "stopped".into(),
        };
        script.last_error = last_error.or_else(|| {
            if status == "failed" {
                Some(match last_exit {
                    Some(code) => format!("上次运行退出码 {code}"),
                    None => "上次运行失败".to_string(),
                })
            } else {
                None
            }
        });
    }
    Ok(script)
}

pub fn list_scripts(conn: &Connection) -> Result<Vec<Script>, String> {
    let sql = format!("{SCRIPT_SELECT} ORDER BY s.sort_order ASC, s.created_at ASC");
    let mut statement = conn
        .prepare(&sql)
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    let rows = statement
        .query_map([], script_from_row)
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| format!("数据库操作失败: {e}"))
}

pub fn get_script(conn: &Connection, id: &str) -> Result<Option<Script>, String> {
    conn.query_row(
        &format!("{SCRIPT_SELECT} WHERE s.id=?1"),
        params![id],
        script_from_row,
    )
    .optional()
    .map_err(|e| format!("数据库操作失败: {e}"))
}

pub fn insert_script(conn: &Connection, script: &Script) -> Result<(), String> {
    conn.execute(
        "INSERT INTO scripts (id, name, path, runtime_id, args_json, cwd, env_json, interpreter_path,
                              process_match, stop_timeout_sec, timeout_sec, stop_mode, max_instances,
                              instance_policy, success_codes, content_hash, sort_order, enabled,
                              created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        params![
            script.id,
            script.name,
            script.path,
            script.runtime_id,
            serde_json::to_string(&script.args).unwrap_or_else(|_| "[]".into()),
            script.cwd,
            serde_json::to_string(&script.env).unwrap_or_else(|_| "{}".into()),
            script.interpreter_path,
            script.process_match,
            script.stop_timeout_sec,
            script.timeout_sec,
            script.stop_mode,
            script.max_instances,
            script.instance_policy,
            script.success_codes,
            script.content_hash,
            script.sort_order,
            if script.enabled { 1 } else { 0 },
            script.created_at,
            script.updated_at,
        ],
    )
    .map_err(|e| format!("保存脚本失败: {e}"))?;
    Ok(())
}

pub fn update_script(conn: &Connection, id: &str, edit: &ScriptEdit) -> Result<(), String> {
    conn.execute(
        "UPDATE scripts SET name=?2, args_json=?3, cwd=?4, interpreter_path=?5,
                            process_match=?6, stop_timeout_sec=?7, timeout_sec=?8,
                            stop_mode=?9, max_instances=?10, instance_policy=?11,
                            success_codes=?12, enabled=?13, updated_at=?14
         WHERE id=?1",
        params![
            id,
            edit.name,
            serde_json::to_string(&edit.args).unwrap_or_else(|_| "[]".into()),
            edit.cwd,
            edit.interpreter_path,
            edit.process_match,
            edit.stop_timeout_sec.max(1),
            edit.timeout_sec,
            edit.stop_mode,
            edit.max_instances.max(1),
            edit.instance_policy,
            edit.success_codes,
            if edit.enabled { 1 } else { 0 },
            now_ms(),
        ],
    )
    .map_err(|e| format!("更新脚本失败: {e}"))?;
    Ok(())
}

pub fn set_script_hash(conn: &Connection, id: &str, hash: Option<&str>) -> Result<(), String> {
    conn.execute(
        "UPDATE scripts SET content_hash=?2, updated_at=?3 WHERE id=?1",
        params![id, hash, now_ms()],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

/// Removes a script together with its schedules and every trigger action that
/// still references it. Actions left empty disable the trigger, so a deleted
/// script cannot be fired from a half-broken action list.
pub fn delete_script(conn: &mut Connection, id: &str) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    tx.execute("DELETE FROM schedules WHERE script_id=?1", params![id])
        .map_err(|e| format!("数据库操作失败: {e}"))?;

    let triggers = {
        let mut statement = tx
            .prepare("SELECT id, actions_json FROM triggers")
            .map_err(|e| format!("数据库操作失败: {e}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("数据库操作失败: {e}"))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| format!("数据库操作失败: {e}"))?
    };
    for (trigger_id, actions_json) in triggers {
        let Ok(mut actions) = serde_json::from_str::<Vec<serde_json::Value>>(&actions_json) else {
            continue;
        };
        let before = actions.len();
        actions
            .retain(|action| action.get("script_id").and_then(|value| value.as_str()) != Some(id));
        if actions.len() == before {
            continue;
        }
        let encoded = serde_json::to_string(&actions).unwrap_or_else(|_| "[]".into());
        if actions.is_empty() {
            tx.execute(
                "UPDATE triggers SET actions_json='[]', enabled=0, updated_at=?2 WHERE id=?1",
                params![trigger_id, now_ms()],
            )
            .map_err(|e| format!("数据库操作失败: {e}"))?;
        } else {
            tx.execute(
                "UPDATE triggers SET actions_json=?2, updated_at=?3 WHERE id=?1",
                params![trigger_id, encoded, now_ms()],
            )
            .map_err(|e| format!("数据库操作失败: {e}"))?;
        }
    }

    tx.execute("DELETE FROM scripts WHERE id=?1", params![id])
        .map_err(|e| format!("删除脚本失败: {e}"))?;
    tx.commit().map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

pub fn reorder_scripts(conn: &mut Connection, ids: &[String]) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    for (index, id) in ids.iter().enumerate() {
        tx.execute(
            "UPDATE scripts SET sort_order=?2, updated_at=?3 WHERE id=?1",
            params![id, index as i64, now_ms()],
        )
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    }
    tx.commit().map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

pub fn max_sort_order(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT COALESCE(MAX(sort_order), -1) FROM scripts",
        [],
        |row| row.get(0),
    )
    .map_err(|e| format!("数据库操作失败: {e}"))
}

pub fn path_exists(conn: &Connection, path: &str) -> Result<bool, String> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM scripts WHERE path=?1",
            params![path],
            |row| row.get(0),
        )
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(count > 0)
}

#[allow(clippy::too_many_arguments)]
pub fn insert_run(
    conn: &Connection,
    run_id: &str,
    script_id: &str,
    pid: Option<u32>,
    started_at: i64,
    log_path: &str,
    source: &str,
    source_id: Option<&str>,
    timeout_sec: Option<i64>,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO runs (id, script_id, status, pid, started_at, log_path, trigger_source, trigger_id, timeout_sec)
         VALUES (?1, ?2, 'running', ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            run_id,
            script_id,
            pid.map(|p| p as i64),
            started_at,
            log_path,
            source,
            source_id,
            timeout_sec
        ],
    )
    .map_err(|e| format!("写入运行记录失败: {e}"))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn finish_run(
    conn: &Connection,
    run_id: &str,
    status: &str,
    exit_code: Option<u32>,
    error: Option<&str>,
    stop_reason: Option<&str>,
    peak_memory_bytes: Option<i64>,
    cpu_time_ms: Option<i64>,
    log_bytes: Option<i64>,
) -> Result<(), String> {
    let changed = conn
        .execute(
            "UPDATE runs SET status=?2, ended_at=?3, exit_code=?4, error=?5, stop_reason=?6,
                         peak_memory_bytes=?7, cpu_time_ms=?8, log_bytes=?9 WHERE id=?1",
            params![
                run_id,
                status,
                now_ms(),
                exit_code,
                error,
                stop_reason,
                peak_memory_bytes,
                cpu_time_ms,
                log_bytes
            ],
        )
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    if changed != 1 {
        return Err(format!("运行记录不存在: {run_id}"));
    }
    Ok(())
}

pub fn get_run_log_path(conn: &Connection, run_id: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT log_path FROM runs WHERE id=?1 AND log_path IS NOT NULL",
        params![run_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| format!("数据库操作失败: {e}"))
}

fn run_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRecord> {
    Ok(RunRecord {
        id: row.get(0)?,
        script_id: row.get(1)?,
        script_name: row.get(2)?,
        status: row.get(3)?,
        pid: row.get::<_, Option<i64>>(4)?.map(|p| p as u32),
        started_at: row.get(5)?,
        ended_at: row.get(6)?,
        exit_code: row.get(7)?,
        log_path: row.get(8)?,
        error: row.get(9)?,
        source: row.get(10)?,
        source_id: row.get(11)?,
        stop_reason: row.get(12)?,
        peak_memory_bytes: row.get(13)?,
        cpu_time_ms: row.get(14)?,
        timeout_sec: row.get(15)?,
        log_bytes: row.get(16)?,
    })
}

const RUN_SELECT: &str = "SELECT r.id, r.script_id, COALESCE(s.name, r.script_id), r.status, r.pid,
        r.started_at, r.ended_at, r.exit_code, r.log_path, r.error, r.trigger_source,
        r.trigger_id, r.stop_reason, r.peak_memory_bytes, r.cpu_time_ms, r.timeout_sec, r.log_bytes
     FROM runs r LEFT JOIN scripts s ON s.id=r.script_id";

pub fn list_runs(
    conn: &Connection,
    script_id: Option<&str>,
    status: Option<&str>,
    source: Option<&str>,
    limit: i64,
) -> Result<Vec<RunRecord>, String> {
    let mut statement = conn
        .prepare(&format!(
            "{RUN_SELECT}
             WHERE (?1 IS NULL OR r.script_id=?1)
               AND (?2 IS NULL OR r.status=?2)
               AND (?3 IS NULL OR r.trigger_source=?3)
             ORDER BY r.started_at DESC LIMIT ?4"
        ))
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    let rows = statement
        .query_map(
            params![script_id, status, source, limit.clamp(1, 5000)],
            run_record,
        )
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| format!("数据库操作失败: {e}"))
}

pub fn get_run(conn: &Connection, run_id: &str) -> Result<Option<RunRecord>, String> {
    conn.query_row(
        &format!("{RUN_SELECT} WHERE r.id=?1"),
        params![run_id],
        run_record,
    )
    .optional()
    .map_err(|e| format!("数据库操作失败: {e}"))
}

pub fn clear_runs(conn: &Connection, before_ms: Option<i64>) -> Result<usize, String> {
    let changed = if let Some(before) = before_ms {
        conn.execute(
            "DELETE FROM runs WHERE status IN ('exited', 'failed', 'stopped') AND started_at < ?1",
            params![before],
        )
    } else {
        conn.execute(
            "DELETE FROM runs WHERE status IN ('exited', 'failed', 'stopped')",
            [],
        )
    }
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(changed)
}

const SCHEDULE_SELECT: &str = "SELECT id, name, script_id, kind, expression, timezone, enabled,
        overlap_policy, catch_up, timeout_sec, success_codes, restart_delay_sec, max_restarts,
        backoff, next_run_at, last_run_at, last_status, last_error, last_run_id, created_at,
        updated_at FROM schedules";

fn schedule_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Schedule> {
    Ok(Schedule {
        id: row.get(0)?,
        name: row.get(1)?,
        script_id: row.get(2)?,
        kind: row.get(3)?,
        expression: row.get(4)?,
        timezone: row.get(5)?,
        enabled: row.get::<_, i64>(6)? != 0,
        overlap_policy: row.get(7)?,
        catch_up: row.get(8)?,
        timeout_sec: row.get(9)?,
        success_codes: row.get(10)?,
        restart_delay_sec: row.get(11)?,
        max_restarts: row.get(12)?,
        backoff: row.get::<_, i64>(13)? != 0,
        next_run_at: row.get(14)?,
        last_run_at: row.get(15)?,
        last_status: row.get(16)?,
        last_error: row.get(17)?,
        last_run_id: row.get(18)?,
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
    })
}

pub fn list_schedules(conn: &Connection) -> Result<Vec<Schedule>, String> {
    let mut statement = conn
        .prepare(&format!("{SCHEDULE_SELECT} ORDER BY created_at ASC"))
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    let rows = statement
        .query_map([], schedule_from_row)
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| format!("数据库操作失败: {e}"))
}

pub fn get_schedule(conn: &Connection, id: &str) -> Result<Option<Schedule>, String> {
    conn.query_row(
        &format!("{SCHEDULE_SELECT} WHERE id=?1"),
        params![id],
        schedule_from_row,
    )
    .optional()
    .map_err(|e| format!("数据库操作失败: {e}"))
}

pub fn insert_schedule(conn: &Connection, schedule: &Schedule) -> Result<(), String> {
    conn.execute(
        "INSERT INTO schedules (id, name, script_id, kind, expression, timezone, enabled,
            overlap_policy, catch_up, timeout_sec, success_codes, restart_delay_sec, max_restarts,
            backoff, next_run_at, last_run_at, last_status, last_error, last_run_id, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
        params![
            schedule.id, schedule.name, schedule.script_id, schedule.kind, schedule.expression,
            schedule.timezone, if schedule.enabled { 1 } else { 0 }, schedule.overlap_policy,
            schedule.catch_up, schedule.timeout_sec, schedule.success_codes,
            schedule.restart_delay_sec, schedule.max_restarts, if schedule.backoff { 1 } else { 0 },
            schedule.next_run_at, schedule.last_run_at, schedule.last_status, schedule.last_error,
            schedule.last_run_id, schedule.created_at, schedule.updated_at
        ],
    )
    .map_err(|e| format!("保存计划失败: {e}"))?;
    Ok(())
}

pub fn update_schedule(
    conn: &Connection,
    id: &str,
    edit: &ScheduleEdit,
    next_run_at: Option<i64>,
) -> Result<(), String> {
    let tx = conn.unchecked_transaction().map_err(|e| format!("更新计划事务失败: {e}"))?;
    tx.execute("DELETE FROM schedule_pending WHERE schedule_id=?1", params![id])
        .map_err(|e| format!("清理等待计划失败: {e}"))?;
    let affected = tx.execute(
        "UPDATE schedules SET name=?2, script_id=?3, kind=?4, expression=?5, timezone=?6,
            enabled=?7, overlap_policy=?8, catch_up=?9, timeout_sec=?10, success_codes=?11,
            restart_delay_sec=?12, max_restarts=?13, backoff=?14, next_run_at=?15, updated_at=?16,
            last_status=CASE WHEN last_status IN ('queued','running') OR last_run_id LIKE 'queued-%' THEN NULL ELSE last_status END,
            last_error=CASE WHEN last_status IN ('queued','running') OR last_run_id LIKE 'queued-%' THEN NULL ELSE last_error END,
            last_run_id=CASE WHEN last_status IN ('queued','running') OR last_run_id LIKE 'queued-%' THEN NULL ELSE last_run_id END
            ,failure_count=0
         WHERE id=?1",
        params![
            id,
            edit.name,
            edit.script_id,
            edit.kind,
            edit.expression,
            edit.timezone,
            if edit.enabled { 1 } else { 0 },
            edit.overlap_policy,
            edit.catch_up,
            edit.timeout_sec,
            edit.success_codes,
            edit.restart_delay_sec.max(0),
            edit.max_restarts.max(0),
            if edit.backoff { 1 } else { 0 },
            next_run_at,
            now_ms()
        ],
    )
    .map_err(|e| format!("更新计划失败: {e}"))?;
    if affected == 0 { return Err("计划不存在".into()); }
    tx.commit().map_err(|e| format!("更新计划事务失败: {e}"))?;
    Ok(())
}

pub fn add_pending_schedule(conn: &Connection, id: &str, due_at: i64) -> Result<(), String> {
    conn.execute("INSERT OR IGNORE INTO schedule_pending(schedule_id,due_at) VALUES (?1,?2)", params![id, due_at])
        .map_err(|e| format!("保存等待计划失败: {e}"))?;
    Ok(())
}

pub fn pending_schedule(conn: &Connection, id: &str) -> Result<Option<i64>, String> {
    conn.query_row("SELECT MIN(due_at) FROM schedule_pending WHERE schedule_id=?1", params![id], |row| row.get(0))
        .map_err(|e| format!("读取等待计划失败: {e}"))
}

pub fn schedule_queue_claim_valid(conn: &Connection, id: &str, queued_id: &str, manual: bool) -> Result<bool, String> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM schedules WHERE id=?1 AND (enabled=1 OR ?3) AND last_run_id=?2)",
        params![id, queued_id, manual], |row| row.get(0),
    ).map_err(|e| format!("检查计划排队状态失败: {e}"))
}

pub fn remove_pending_schedule(conn: &Connection, id: &str, due_at: i64) -> Result<(), String> {
    conn.execute("DELETE FROM schedule_pending WHERE schedule_id=?1 AND due_at=?2", params![id, due_at])
        .map_err(|e| format!("更新等待计划失败: {e}"))?;
    Ok(())
}

pub fn set_schedule_enabled(conn: &Connection, id: &str, enabled: bool) -> Result<(), String> {
    conn.execute(
        "UPDATE schedules SET enabled=?2, updated_at=?3 WHERE id=?1",
        params![id, if enabled { 1 } else { 0 }, now_ms()],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

pub fn set_schedule_next(conn: &Connection, id: &str, next: Option<i64>) -> Result<(), String> {
    conn.execute(
        "UPDATE schedules SET next_run_at=?2, updated_at=?3 WHERE id=?1",
        params![id, next, now_ms()],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

pub fn mark_schedule_started(
    conn: &Connection,
    id: &str,
    run_id: &str,
    started_at: i64,
    next: Option<i64>,
) -> Result<(), String> {
    conn.execute(
        "UPDATE schedules SET last_run_at=?2, last_status='running', last_error=NULL,
            last_run_id=?3, next_run_at=?4, updated_at=?5 WHERE id=?1",
        params![id, started_at, run_id, next, now_ms()],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

pub fn mark_schedule_result(
    conn: &Connection,
    id: &str,
    status: &str,
    error: Option<&str>,
) -> Result<(), String> {
    conn.execute(
        "UPDATE schedules SET last_status=?2, last_error=?3, updated_at=?4 WHERE id=?1",
        params![id, status, error, now_ms()],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

pub fn schedule_failure_count(conn: &Connection, id: &str) -> Result<i64, String> {
    conn.query_row("SELECT failure_count FROM schedules WHERE id=?1", params![id], |row| row.get(0))
        .map_err(|e| format!("读取计划失败计数失败: {e}"))
}

pub fn record_loop_start_failure(conn: &Connection, id: &str, error: &str, next: Option<i64>, failures: i64, exhausted: bool) -> Result<(), String> {
    conn.execute(
        "UPDATE schedules SET last_status='failed', last_error=?2, last_run_id=NULL,
         next_run_at=?3, failure_count=?4, enabled=CASE WHEN ?5 THEN 0 ELSE enabled END, updated_at=?6 WHERE id=?1",
        params![id, error, next, failures, exhausted, now_ms()],
    ).map_err(|e| format!("保存循环启动失败状态失败: {e}"))?;
    Ok(())
}

pub fn finish_schedule_run(conn: &Connection, id: &str, run_id: &str, status: &str, error: Option<&str>, next: Option<i64>, disable: bool, failures: i64) -> Result<bool, String> {
    let changed = conn.execute(
        "UPDATE schedules SET last_status=?3, last_error=?4, next_run_at=?5,
         enabled=CASE WHEN ?6 THEN 0 ELSE enabled END, failure_count=?7, updated_at=?8
         WHERE id=?1 AND last_run_id=?2 AND last_status='running'",
        params![id, run_id, status, error, next, disable, failures, now_ms()],
    ).map_err(|e| format!("保存计划结果失败: {e}"))?;
    Ok(changed == 1)
}

pub fn finish_non_loop_schedule(conn: &Connection, id: &str, run_id: &str, status: &str, disable: bool) -> Result<bool, String> {
    let changed = conn.execute(
        "UPDATE schedules SET last_status=?3, last_error=NULL,
         enabled=CASE WHEN ?4 THEN 0 ELSE enabled END, updated_at=?5
         WHERE id=?1 AND last_run_id=?2 AND last_status='running'",
        params![id, run_id, status, disable, now_ms()],
    ).map_err(|e| format!("保存计划结果失败: {e}"))?;
    Ok(changed == 1)
}

pub fn mark_schedule_waiting(conn: &Connection, id: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE schedules SET last_status='queued', last_error='等待现有实例结束',
            last_run_id=NULL, updated_at=?2 WHERE id=?1",
        params![id, now_ms()],
    ).map_err(|e| format!("保存等待状态失败: {e}"))?;
    Ok(())
}

/// Points a schedule that stored a `queued-*` placeholder at the real run.
pub fn rebind_schedule_run(conn: &Connection, queued_id: &str, run_id: &str) -> Result<(), String> {
    conn.execute(
        "UPDATE schedules SET last_run_id=?2, last_status='running', last_error=NULL, updated_at=?3
         WHERE last_run_id=?1",
        params![queued_id, run_id, now_ms()],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

pub fn mark_schedule_result_by_run(
    conn: &Connection,
    run_id: &str,
    status: &str,
    error: Option<&str>,
) -> Result<(), String> {
    conn.execute(
        "UPDATE schedules SET last_status=?2, last_error=?3, updated_at=?4 WHERE last_run_id=?1",
        params![run_id, status, error, now_ms()],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

pub fn delete_schedule(conn: &Connection, id: &str) -> Result<(), String> {
    conn.execute("DELETE FROM schedules WHERE id=?1", params![id])
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

const TRIGGER_SELECT: &str = "SELECT id, name, enabled, event_type, config_json, actions_json,
        cooldown_sec, last_triggered_at, last_result, created_at, updated_at FROM triggers";

fn trigger_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Trigger> {
    Ok(Trigger {
        id: row.get(0)?,
        name: row.get(1)?,
        enabled: row.get::<_, i64>(2)? != 0,
        event_type: row.get(3)?,
        config_json: row.get(4)?,
        actions_json: row.get(5)?,
        cooldown_sec: row.get(6)?,
        last_triggered_at: row.get(7)?,
        last_result: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

pub fn list_triggers(conn: &Connection) -> Result<Vec<Trigger>, String> {
    let mut statement = conn
        .prepare(&format!("{TRIGGER_SELECT} ORDER BY created_at ASC"))
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    let rows = statement
        .query_map([], trigger_from_row)
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| format!("数据库操作失败: {e}"))
}

pub fn get_trigger(conn: &Connection, id: &str) -> Result<Option<Trigger>, String> {
    conn.query_row(
        &format!("{TRIGGER_SELECT} WHERE id=?1"),
        params![id],
        trigger_from_row,
    )
    .optional()
    .map_err(|e| format!("数据库操作失败: {e}"))
}

pub fn insert_trigger(conn: &Connection, trigger: &Trigger) -> Result<(), String> {
    conn.execute(
        "INSERT INTO triggers (id, name, enabled, event_type, config_json, actions_json,
            cooldown_sec, last_triggered_at, last_result, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            trigger.id,
            trigger.name,
            if trigger.enabled { 1 } else { 0 },
            trigger.event_type,
            trigger.config_json,
            trigger.actions_json,
            trigger.cooldown_sec,
            trigger.last_triggered_at,
            trigger.last_result,
            trigger.created_at,
            trigger.updated_at
        ],
    )
    .map_err(|e| format!("保存触发器失败: {e}"))?;
    Ok(())
}

pub fn update_trigger(conn: &Connection, id: &str, edit: &TriggerEdit) -> Result<(), String> {
    conn.execute(
        "UPDATE triggers SET name=?2, enabled=?3, event_type=?4, config_json=?5,
            actions_json=?6, cooldown_sec=?7, updated_at=?8 WHERE id=?1",
        params![
            id,
            edit.name,
            if edit.enabled { 1 } else { 0 },
            edit.event_type,
            edit.config_json,
            edit.actions_json,
            edit.cooldown_sec.max(0),
            now_ms()
        ],
    )
    .map_err(|e| format!("更新触发器失败: {e}"))?;
    Ok(())
}

pub fn set_trigger_enabled(conn: &Connection, id: &str, enabled: bool) -> Result<(), String> {
    let changed = conn.execute(
        "UPDATE triggers SET enabled=?2, updated_at=?3 WHERE id=?1",
        params![id, if enabled { 1 } else { 0 }, now_ms()],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    if changed == 0 { return Err("目标触发器不存在".into()); }
    Ok(())
}

pub fn delete_trigger(conn: &Connection, id: &str) -> Result<(), String> {
    conn.execute(
        "DELETE FROM trigger_events WHERE trigger_id=?1",
        params![id],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    conn.execute("DELETE FROM triggers WHERE id=?1", params![id])
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

pub fn record_trigger_event(
    conn: &Connection,
    id: &str,
    trigger_id: &str,
    event: &str,
    result: &str,
) -> Result<(), String> {
    let tx = conn.unchecked_transaction().map_err(|e| format!("记录触发器事务失败: {e}"))?;
    tx.execute(
        "INSERT INTO trigger_events (id, trigger_id, fired_at, event, result) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, trigger_id, now_ms(), event, result],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    let changed = tx.execute(
        "UPDATE triggers SET last_triggered_at=?2, last_result=?3, updated_at=?2 WHERE id=?1",
        params![trigger_id, now_ms(), result],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    if changed == 0 { return Err("触发器不存在，无法保存触发记录".into()); }
    tx.commit().map_err(|e| format!("记录触发器事务失败: {e}"))?;
    Ok(())
}

pub fn list_trigger_events(conn: &Connection, limit: i64) -> Result<Vec<TriggerEvent>, String> {
    let mut statement = conn
        .prepare(
            "SELECT e.id, e.trigger_id, COALESCE(t.name, e.trigger_id), e.fired_at, e.event, e.result
             FROM trigger_events e LEFT JOIN triggers t ON t.id=e.trigger_id
             ORDER BY e.fired_at DESC LIMIT ?1",
        )
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    let rows = statement
        .query_map(params![limit.clamp(1, 1000)], |row| {
            Ok(TriggerEvent {
                id: row.get(0)?,
                trigger_id: row.get(1)?,
                trigger_name: row.get(2)?,
                fired_at: row.get(3)?,
                event: row.get(4)?,
                result: row.get(5)?,
            })
        })
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| format!("数据库操作失败: {e}"))
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )
    .map_err(|e| format!("数据库操作失败: {e}"))?;
    Ok(())
}

pub fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT value FROM settings WHERE key=?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
    .map_err(|e| format!("数据库操作失败: {e}"))
}

pub fn get_settings(conn: &Connection) -> Result<HashMap<String, String>, String> {
    let mut statement = conn
        .prepare("SELECT key, value FROM settings")
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|e| format!("数据库操作失败: {e}"))?;
    rows.collect::<rusqlite::Result<HashMap<_, _>>>()
        .map_err(|e| format!("数据库操作失败: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_log_path_returns_none_instead_of_a_type_error() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE runs (id TEXT PRIMARY KEY, log_path TEXT); INSERT INTO runs VALUES ('missing', NULL), ('present', 'run.log');").unwrap();
        assert_eq!(get_run_log_path(&conn, "missing").unwrap(), None);
        assert_eq!(get_run_log_path(&conn, "present").unwrap().as_deref(), Some("run.log"));
        assert_eq!(get_run_log_path(&conn, "unknown").unwrap(), None);
    }

    #[test]
    fn restart_recovers_only_unstarted_queue_placeholders() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE schedules (id TEXT, last_status TEXT, last_error TEXT, last_run_id TEXT, next_run_at INTEGER, updated_at INTEGER);
            INSERT INTO schedules VALUES ('queued', 'running', NULL, 'queued-123', NULL, 0),
              ('real', 'running', NULL, 'real-run', NULL, 0),
              ('finished', 'exited', NULL, 'queued-old', NULL, 0);").unwrap();
        recover_queued_schedules(&conn, 1234).unwrap();
        let queued: (String, Option<String>, i64) = conn.query_row("SELECT last_status, last_run_id, next_run_at FROM schedules WHERE id='queued'", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
        assert_eq!(queued, ("queued".into(), None, 1234));
        let unchanged: i64 = conn.query_row("SELECT COUNT(*) FROM schedules WHERE id != 'queued' AND updated_at=0", [], |row| row.get(0)).unwrap();
        assert_eq!(unchanged, 2);
    }

    #[test]
    fn pending_occurrences_survive_reopening_database() {
        let dir = std::env::temp_dir().join(format!("lsm-pending-{}", uuid::Uuid::new_v4()));
        {
            let conn = open(&dir).unwrap();
            conn.execute("INSERT INTO schedules (id,name,script_id,kind,expression,created_at,updated_at) VALUES ('s','s','script','interval','3s',0,0)", []).unwrap();
            for due in [1000, 4000, 7000] { add_pending_schedule(&conn, "s", due).unwrap(); }
        }
        {
            let conn = open(&dir).unwrap();
            assert_eq!(pending_schedule(&conn, "s").unwrap(), Some(1000));
            remove_pending_schedule(&conn, "s", 1000).unwrap();
            assert_eq!(pending_schedule(&conn, "s").unwrap(), Some(4000));
            delete_schedule(&conn, "s").unwrap();
            assert_eq!(pending_schedule(&conn, "s").unwrap(), None);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn loop_failure_count_and_result_are_atomic_and_persistent() {
        let dir = std::env::temp_dir().join(format!("lsm-loop-{}", uuid::Uuid::new_v4()));
        {
            let conn = open(&dir).unwrap();
            conn.execute("INSERT INTO schedules (id,name,script_id,kind,expression,created_at,updated_at,last_status,last_run_id) VALUES ('s','s','x','loop','1s',0,0,'running','r1')", []).unwrap();
            assert!(finish_schedule_run(&conn, "s", "r1", "failed", None, Some(1234), false, 1).unwrap());
            assert!(!finish_schedule_run(&conn, "s", "r1", "failed", None, Some(9999), false, 2).unwrap());
            record_loop_start_failure(&conn, "s", "spawn failed", Some(2345), 2, false).unwrap();
        }
        {
            let conn = open(&dir).unwrap();
            assert_eq!(schedule_failure_count(&conn, "s").unwrap(), 2);
            assert_eq!(get_schedule(&conn, "s").unwrap().unwrap().next_run_at, Some(2345));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_shot_finishes_and_disables_atomically_once() {
        let dir = std::env::temp_dir().join(format!("lsm-once-{}", uuid::Uuid::new_v4()));
        {
            let conn = open(&dir).unwrap();
            conn.execute("INSERT INTO schedules (id,name,script_id,kind,expression,created_at,updated_at,last_status,last_run_id) VALUES ('s','s','x','once','1',0,0,'running','r1')", []).unwrap();
            assert!(!finish_non_loop_schedule(&conn, "s", "old", "exited", true).unwrap());
            assert!(finish_non_loop_schedule(&conn, "s", "r1", "exited", true).unwrap());
            assert!(!finish_non_loop_schedule(&conn, "s", "r1", "failed", true).unwrap());
        }
        {
            let conn = open(&dir).unwrap();
            let schedule = get_schedule(&conn, "s").unwrap().unwrap();
            assert!(!schedule.enabled);
            assert_eq!(schedule.last_status.as_deref(), Some("exited"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trigger_record_rolls_back_when_trigger_is_missing() {
        let dir = std::env::temp_dir().join(format!("lsm-trigger-{}", uuid::Uuid::new_v4()));
        let conn = open(&dir).unwrap();
        assert!(set_trigger_enabled(&conn, "missing", true).is_err());
        assert!(record_trigger_event(&conn, "event", "missing", "manual", "failed").is_err());
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM trigger_events", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
        drop(conn);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clearing_history_preserves_active_runs_and_their_final_results() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE runs (id TEXT PRIMARY KEY, status TEXT NOT NULL, started_at INTEGER NOT NULL, ended_at INTEGER, exit_code INTEGER, error TEXT, stop_reason TEXT, peak_memory_bytes INTEGER, cpu_time_ms INTEGER, log_bytes INTEGER, log_path TEXT);\
            INSERT INTO runs (id, status, started_at, log_path) VALUES ('active', 'running', 1, 'active.log'), ('old', 'exited', 1, 'old.log'), ('new', 'failed', 10, 'new.log');").unwrap();
        assert_eq!(clear_runs(&conn, Some(5)).unwrap(), 1);
        assert_eq!(clear_runs(&conn, None).unwrap(), 1);
        let path: String = conn
            .query_row("SELECT log_path FROM runs WHERE id='active'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(path, "active.log");
        finish_run(
            &conn,
            "active",
            "exited",
            Some(0),
            None,
            None,
            None,
            None,
            Some(42),
        )
        .unwrap();
        let result: (String, Option<u32>, Option<i64>) = conn
            .query_row(
                "SELECT status, exit_code, log_bytes FROM runs WHERE id='active'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(result, ("exited".into(), Some(0), Some(42)));
        assert!(
            finish_run(
                &conn, "missing", "exited", None, None, None, None, None, None
            )
            .is_err()
        );
    }

    #[test]
    fn single_row_queries_and_schedule_update() {
        let dir = std::env::temp_dir().join(format!("lsm-db-{}", uuid::Uuid::new_v4()));
        let conn = open(&dir).expect("open database");
        let now = now_ms();
        let script = Script {
            id: "script-1".into(),
            name: "demo".into(),
            path: "demo.py".into(),
            runtime_id: "python".into(),
            args: vec!["--flag".into()],
            cwd: None,
            env: HashMap::new(),
            interpreter_path: None,
            process_match: None,
            stop_timeout_sec: 3,
            timeout_sec: None,
            stop_mode: "graceful".into(),
            max_instances: 1,
            instance_policy: "parallel".into(),
            success_codes: "0".into(),
            content_hash: None,
            sort_order: 0,
            enabled: true,
            created_at: now,
            updated_at: now,
            status: "stopped".into(),
            last_error: None,
            last_run_id: None,
        };
        insert_script(&conn, &script).expect("insert script");
        let loaded = get_script(&conn, "script-1").expect("get script");
        assert_eq!(
            loaded.expect("script present").args,
            vec!["--flag".to_string()]
        );
        assert!(get_script(&conn, "missing").expect("get missing").is_none());

        let schedule = Schedule {
            id: "schedule-1".into(),
            name: "demo schedule".into(),
            script_id: "script-1".into(),
            kind: "cron".into(),
            expression: "0 9 * * *".into(),
            timezone: "local".into(),
            enabled: true,
            overlap_policy: "skip".into(),
            catch_up: "none".into(),
            timeout_sec: None,
            success_codes: "0".into(),
            restart_delay_sec: 0,
            max_restarts: 0,
            backoff: false,
            next_run_at: Some(1),
            last_run_at: None,
            last_status: None,
            last_error: None,
            last_run_id: None,
            created_at: now,
            updated_at: now,
        };
        insert_schedule(&conn, &schedule).expect("insert schedule");
        mark_schedule_started(&conn, "schedule-1", "queued-old", now, Some(1)).unwrap();
        assert!(schedule_queue_claim_valid(&conn, "schedule-1", "queued-old", false).unwrap());
        set_schedule_enabled(&conn, "schedule-1", false).unwrap();
        assert!(!schedule_queue_claim_valid(&conn, "schedule-1", "queued-old", false).unwrap());
        assert!(schedule_queue_claim_valid(&conn, "schedule-1", "queued-old", true).unwrap());
        set_schedule_enabled(&conn, "schedule-1", true).unwrap();
        mark_schedule_started(&conn, "schedule-1", "old-run", now, Some(1)).unwrap();
        for due in [10, 20, 30] { add_pending_schedule(&conn, "schedule-1", due).unwrap(); }
        add_pending_schedule(&conn, "schedule-1", 20).unwrap();
        assert_eq!(pending_schedule(&conn, "schedule-1").unwrap(), Some(10));
        remove_pending_schedule(&conn, "schedule-1", 10).unwrap();
        assert_eq!(pending_schedule(&conn, "schedule-1").unwrap(), Some(20));
        {
            let tx = conn.unchecked_transaction().unwrap();
            remove_pending_schedule(&tx, "schedule-1", 20).unwrap();
            insert_run(&tx, "pending-run", "script-1", None, now, "test.log", "schedule", Some("schedule-1"), None).unwrap();
            // A failed launch transaction must leave the occurrence available.
            tx.rollback().unwrap();
        }
        assert_eq!(pending_schedule(&conn, "schedule-1").unwrap(), Some(20));
        assert!(get_run(&conn, "pending-run").unwrap().is_none());
        {
            let tx = conn.unchecked_transaction().unwrap();
            remove_pending_schedule(&tx, "schedule-1", 20).unwrap();
            insert_run(&tx, "pending-run", "script-1", None, now, "test.log", "schedule", Some("schedule-1"), None).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(pending_schedule(&conn, "schedule-1").unwrap(), Some(30));
        assert!(get_run(&conn, "pending-run").unwrap().is_some());
        let edit = ScheduleEdit {
            name: "updated".into(),
            script_id: "script-1".into(),
            kind: "cron".into(),
            expression: "*/5 * * * *".into(),
            timezone: "local".into(),
            enabled: true,
            overlap_policy: "skip".into(),
            catch_up: "none".into(),
            timeout_sec: None,
            success_codes: "0".into(),
            restart_delay_sec: 0,
            max_restarts: 0,
            backoff: false,
        };
        update_schedule(&conn, "schedule-1", &edit, Some(12_345)).expect("update schedule");
        assert!(!schedule_queue_claim_valid(&conn, "schedule-1", "queued-old", true).unwrap());
        assert_eq!(pending_schedule(&conn, "schedule-1").unwrap(), None);
        let updated = get_schedule(&conn, "schedule-1").unwrap().unwrap();
        assert_eq!(updated.last_run_id, None);
        assert_eq!(updated.last_status, None);
        assert_eq!(updated.next_run_at, Some(12_345));
        let loaded = get_schedule(&conn, "schedule-1")
            .expect("get schedule")
            .expect("schedule present");
        assert_eq!(loaded.name, "updated");
        assert_eq!(loaded.expression, "*/5 * * * *");
        assert_eq!(loaded.next_run_at, Some(12_345));

        insert_trigger(
            &conn,
            &Trigger {
                id: "trigger-1".into(),
                name: "mixed".into(),
                enabled: true,
                event_type: "process".into(),
                config_json: "{}".into(),
                actions_json:
                    r#"[{"type":"run_script","script_id":"script-1"},{"type":"notify","title":"a","message":"b"}]"#
                        .into(),
                cooldown_sec: 0,
                last_triggered_at: None,
                last_result: None,
                created_at: now,
                updated_at: now,
            },
        )
        .expect("insert mixed trigger");
        insert_trigger(
            &conn,
            &Trigger {
                id: "trigger-2".into(),
                name: "only-deleted-script".into(),
                enabled: true,
                event_type: "process".into(),
                config_json: "{}".into(),
                actions_json: r#"[{"type":"run_script","script_id":"script-1"}]"#.into(),
                cooldown_sec: 0,
                last_triggered_at: None,
                last_result: None,
                created_at: now,
                updated_at: now,
            },
        )
        .expect("insert single-action trigger");

        let mut conn = conn;
        delete_script(&mut conn, "script-1").expect("delete script");
        assert!(get_script(&conn, "script-1").expect("get script").is_none());
        assert!(
            get_schedule(&conn, "schedule-1")
                .expect("get schedule")
                .is_none()
        );
        let mixed = get_trigger(&conn, "trigger-1")
            .expect("get trigger")
            .expect("trigger present");
        assert!(mixed.enabled);
        let actions: Vec<serde_json::Value> =
            serde_json::from_str(&mixed.actions_json).expect("actions json");
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0].get("type").and_then(|value| value.as_str()),
            Some("notify")
        );
        let orphan = get_trigger(&conn, "trigger-2")
            .expect("get trigger")
            .expect("trigger present");
        assert!(!orphan.enabled, "a trigger with no actions is disabled");
        assert_eq!(orphan.actions_json, "[]");

        drop(conn);
        std::fs::remove_dir_all(dir).expect("remove database dir");
    }
}
