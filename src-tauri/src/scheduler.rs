use crate::cron;
use crate::db;
use crate::logging;
use crate::models::{LifecycleEvent, Schedule, StartOptions};
use crate::runner;
use crate::state::AppState;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::broadcast::error::RecvError;

const CATCH_UP_LIMIT: usize = 10;

pub(crate) fn schedule_lock(app: &AppHandle, id: &str) -> Arc<Mutex<()>> {
    let state = app.state::<AppState>();
    let mut locks = state.schedule_results.lock().unwrap_or_else(|e| e.into_inner());
    locks.entry(id.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
}

pub fn wake(app: &AppHandle) {
    // `notify_one` keeps a permit if the loop is busy, so the wake-up is not lost.
    app.state::<AppState>().scheduler_wake.notify_one();
}

pub(crate) fn next_after(
    kind: &str,
    expression: &str,
    timezone: &str,
    restart_delay_sec: i64,
    after_ms: i64,
) -> Result<Option<i64>, String> {
    match kind {
        "once" => Ok(None),
        "loop" => {
            let delay = restart_delay_sec.max(0) * 1000;
            let delay = if delay > 0 {
                delay
            } else {
                cron::parse_interval(expression)?
            };
            Ok(Some(after_ms + delay))
        }
        "cron" | "interval" => cron::next_run_ms(kind, expression, timezone, after_ms).map(Some),
        other => Err(format!("未知计划类型: {other}")),
    }
}

pub(crate) fn initial_next(
    kind: &str,
    expression: &str,
    timezone: &str,
    restart_delay_sec: i64,
    after_ms: i64,
) -> Result<Option<i64>, String> {
    match kind {
        "once" => cron::parse_once(expression, timezone).map(Some),
        "loop" => Ok(Some(after_ms)),
        _ => next_after(kind, expression, timezone, restart_delay_sec, after_ms),
    }
}

fn next_for_schedule(schedule: &Schedule, after_ms: i64) -> Result<Option<i64>, String> {
    next_after(
        &schedule.kind,
        &schedule.expression,
        &schedule.timezone,
        schedule.restart_delay_sec,
        after_ms,
    )
}

fn next_interval_after_due(due: i64, now: i64, period: i64) -> i64 {
    if due > now {
        return due;
    }
    let steps = now.saturating_sub(due) / period + 1;
    due.saturating_add(period.saturating_mul(steps))
}

fn loop_failure_policy(previous: i64, max_restarts: i64, backoff: bool, normal_delay: i64) -> (i64, i64, bool) {
    let failures = previous.saturating_add(1);
    let exhausted = max_restarts > 0 && failures > max_restarts;
    let delay = if backoff && !exhausted {
        [1, 2, 5, 10, 30].get((failures - 1).min(4) as usize).copied().unwrap_or(30)
    } else { normal_delay };
    (failures, delay, exhausted)
}

fn collect_missed(schedule: &Schedule, next: i64, now: i64) -> Result<(Vec<i64>, i64), String> {
    let mut missed = Vec::new();
    let mut cursor = next;
    while cursor <= now.saturating_sub(2000) && missed.len() < CATCH_UP_LIMIT {
        missed.push(cursor);
        let Some(value) = next_for_schedule(schedule, cursor)? else { break };
        if value <= cursor { break; }
        cursor = value;
    }
    Ok((missed, cursor))
}

fn ensure_next(app: &AppHandle, schedule: &mut Schedule) -> Result<(), String> {
    if !schedule.enabled {
        return Ok(());
    }
    if matches!(schedule.kind.as_str(), "once" | "loop")
        && schedule.last_status.as_deref() == Some("running") {
        return Ok(());
    }
    if schedule.last_status.as_deref() == Some("queued") {
        return Ok(());
    }
    if schedule.next_run_at.is_some() {
        return Ok(());
    }
    if schedule.kind == "once" {
        // A one-shot is done once it ran; the lifecycle handler disables it.
        // Seeding again here would put `next_run_at` in the past and the run
        // would be treated as missed and skipped.
        if schedule.last_run_id.is_some() || schedule.last_run_at.is_some() {
            return Ok(());
        }
        // Never reseed a one-shot that is currently running: the run is not
        // missed, and a past timestamp would fire it again.
        if runner::active_count(app, &schedule.script_id) > 0 {
            return Ok(());
        }
    }
    // A loop re-arms from the lifecycle event of its own run. Seeding it here
    // while an instance is alive fires an immediate duplicate start every
    // scheduler pass, which the skip policy rejects and logs.
    if schedule.kind == "loop" && runner::active_count(app, &schedule.script_id) > 0 {
        return Ok(());
    }
    let now = db::now_ms();
    let next = initial_next(
        &schedule.kind,
        &schedule.expression,
        &schedule.timezone,
        schedule.restart_delay_sec,
        now,
    )?;
    if next.is_some() {
        let state = app.state::<AppState>();
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::set_schedule_next(&conn, &schedule.id, next)?;
        schedule.next_run_at = next;
    }
    Ok(())
}

fn load_schedules(app: &AppHandle) -> Result<Vec<Schedule>, String> {
    let state = app.state::<AppState>();
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    db::list_schedules(&conn)
}

fn fire_once(app: &AppHandle, schedule: &mut Schedule, scheduled_at: i64, pending: bool) -> Result<(), String> {
    let now = db::now_ms();
    let state = app.state::<AppState>();
    let script = {
        let state = app.state::<AppState>();
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_script(&conn, &schedule.script_id)?
    };
    let Some(script) = script else {
        mark_error(app, schedule, "计划关联的脚本不存在")?;
        if pending { let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?; db::remove_pending_schedule(&conn, &schedule.id, scheduled_at)?; }
        if schedule.kind == "once" {
            let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
            db::set_schedule_enabled(&conn, &schedule.id, false)?;
            schedule.enabled = false;
        }
        return Ok(());
    };
    if !script.enabled {
        mark_error(app, schedule, "计划关联的脚本已禁用")?;
        if pending {
            let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
            db::remove_pending_schedule(&conn, &schedule.id, scheduled_at)?;
            if schedule.kind == "once" { db::set_schedule_enabled(&conn, &schedule.id, false)?; schedule.enabled = false; }
            return Ok(());
        }
        let next = if matches!(schedule.kind.as_str(), "once" | "loop") {
            None
        } else {
            next_for_schedule(schedule, now)?
        };
        set_next(app, schedule, next)?;
        if schedule.kind == "once" {
            let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
            db::set_schedule_enabled(&conn, &schedule.id, false)?;
            schedule.enabled = false;
        }
        return Ok(());
    }
    if schedule.overlap_policy == "queue" && runner::active_count(app, &script.id) >= script.max_instances.max(1) as usize {
        if pending { return Ok(()); }
        let next = if matches!(schedule.kind.as_str(), "once" | "loop") {
            None
        } else {
            next_for_schedule(schedule, scheduled_at)?
        };
        let mut conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        let tx = conn.transaction().map_err(|e| format!("保存等待计划失败: {e}"))?;
        db::add_pending_schedule(&tx, &schedule.id, scheduled_at)?;
        db::mark_schedule_waiting(&tx, &schedule.id)?;
        db::set_schedule_next(&tx, &schedule.id, next)?;
        tx.commit().map_err(|e| format!("保存等待计划失败: {e}"))?;
        schedule.next_run_at = next;
        schedule.last_status = Some("queued".into());
        schedule.last_run_id = None;
        let _ = app.emit("schedules-changed", ());
        return Ok(());
    }
    let next = if matches!(schedule.kind.as_str(), "once" | "loop") {
        None
    } else {
        next_for_schedule(schedule, if schedule.kind == "interval" { scheduled_at } else { now.max(scheduled_at) })?
    };
    let options = StartOptions {
        source: if schedule.kind == "loop" {
            "loop".into()
        } else {
            "schedule".into()
        },
        source_id: Some(schedule.id.clone()),
        timeout_sec: schedule.timeout_sec.or(script.timeout_sec),
        success_codes: schedule.success_codes.clone(),
        overlap_policy: if pending { "skip".into() } else { schedule.overlap_policy.clone() },
        pending_due_at: pending.then_some(scheduled_at),
        schedule_next: Some(if pending { schedule.next_run_at } else { next }),
        manual_schedule: false,
    };
    let script_max_instances = script.max_instances.max(1) as usize;
    match runner::start_with(app, script, options) {
        Ok(event) => {
            let state = app.state::<AppState>();
            let mut run_id = event.run_id.clone();
            let mut status = if event.status == "queued" {
                "queued"
            } else {
                "running"
            };
            {
                let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
                if pending {
                    let following = if matches!(schedule.kind.as_str(), "once" | "loop") { None } else { schedule.next_run_at };
                    schedule.next_run_at = following;
                } else if event.status == "queued" {
                    db::set_schedule_next(&conn, &schedule.id, next)?;
                    if let Some(current) = db::get_schedule(&conn, &schedule.id)?
                        && current.last_run_id.as_deref() != Some(run_id.as_str())
                        && let Some(real) = current.last_run_id {
                            run_id = real;
                            status = "running";
                        }
                } else if event.source.as_deref() == Some("adopted") {
                    db::mark_schedule_started(&conn, &schedule.id, &run_id, now, next)?;
                }
                // The queued entry may have started before the placeholder was stored.
                if event.status == "queued" && status == "queued"
                    && let Some(real) = runner::queued_alias(app, &run_id)
                {
                    db::rebind_schedule_run(&conn, &run_id, &real)?;
                    run_id = real;
                    status = "running";
                }
            }
            schedule.last_run_at = Some(now);
            schedule.last_run_id = Some(run_id);
            schedule.last_status = Some(status.into());
            if !pending { schedule.next_run_at = next; }
            let _ = app.emit("schedules-changed", ());
        }
        Err(error) => {
            logging::app_log("WARN", &format!("计划 {} 启动失败: {error}", schedule.name));
            if pending && runner::active_count(app, &schedule.script_id) >= script_max_instances {
                return Ok(());
            }
            if schedule.kind == "loop" {
                let mut conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
                let tx = conn.transaction().map_err(|e| format!("保存循环启动失败事务失败: {e}"))?;
                let previous = db::schedule_failure_count(&tx, &schedule.id)?;
                let normal_delay = if schedule.restart_delay_sec > 0 { schedule.restart_delay_sec } else {
                    cron::parse_interval(&schedule.expression).map(|value| value / 1000).unwrap_or(1)
                };
                let (failures, delay, exhausted) = loop_failure_policy(previous, schedule.max_restarts, schedule.backoff, normal_delay);
                let next = if exhausted { None } else { Some(db::now_ms().saturating_add(delay.max(1).saturating_mul(1000))) };
                let detail = if exhausted { format!("{error}；达到最大重启次数 {}，循环已停止", schedule.max_restarts) } else { error.clone() };
                db::record_loop_start_failure(&tx, &schedule.id, &detail, next, failures, exhausted)?;
                if pending { db::remove_pending_schedule(&tx, &schedule.id, scheduled_at)?; }
                tx.commit().map_err(|e| format!("保存循环启动失败事务失败: {e}"))?;
                schedule.next_run_at = next;
                schedule.last_status = Some("failed".into());
                schedule.enabled &= !exhausted;
                let _ = app.emit("schedules-changed", ());
                return Ok(());
            }
            mark_error(app, schedule, &error)?;
            if pending {
                let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
                db::remove_pending_schedule(&conn, &schedule.id, scheduled_at)?;
                if schedule.kind == "once" { db::set_schedule_enabled(&conn, &schedule.id, false)?; schedule.enabled = false; }
                return Ok(());
            }
            let next = if schedule.kind == "loop" {
                Some(now + schedule.restart_delay_sec.max(1) * 1000)
            } else if schedule.kind == "once" {
                None
            } else {
                next_for_schedule(schedule, now)?
            };
            set_next(app, schedule, next)?;
            if schedule.kind == "once"
                && let Ok(conn) = state.db.lock()
            {
                let _ = db::set_schedule_enabled(&conn, &schedule.id, false);
            }
        }
    }
    Ok(())
}

fn mark_error(app: &AppHandle, schedule: &Schedule, error: &str) -> Result<(), String> {
    let state = app.state::<AppState>();
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    db::mark_schedule_result(&conn, &schedule.id, "skipped", Some(error))?;
    drop(conn);
    let _ = app.emit("schedules-changed", ());
    Ok(())
}

fn set_next(app: &AppHandle, schedule: &mut Schedule, next: Option<i64>) -> Result<(), String> {
    let state = app.state::<AppState>();
    let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
    db::set_schedule_next(&conn, &schedule.id, next)?;
    drop(conn);
    schedule.next_run_at = next;
    Ok(())
}

fn queue_missed_once(conn: &mut rusqlite::Connection, schedule: &mut Schedule, due: i64, now: i64) -> Result<(), String> {
    let following = if schedule.kind == "interval" {
        Some(next_interval_after_due(due, now, cron::parse_interval(&schedule.expression)?))
    } else { next_for_schedule(schedule, now)? };
    let tx = conn.transaction().map_err(|e| format!("保存补跑事务失败: {e}"))?;
    db::add_pending_schedule(&tx, &schedule.id, due)?;
    db::set_schedule_next(&tx, &schedule.id, following)?;
    tx.commit().map_err(|e| format!("保存补跑事务失败: {e}"))?;
    schedule.next_run_at = following;
    Ok(())
}

fn handle_due(app: &AppHandle, schedule: &mut Schedule, now: i64) -> Result<(), String> {
    if matches!(schedule.kind.as_str(), "once" | "loop")
        && schedule.last_status.as_deref() == Some("running") {
        return Ok(());
    }
    let pending = {
        let state = app.state::<AppState>();
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::pending_schedule(&conn, &schedule.id)?
    };
    if let Some(due) = pending {
        // Even while busy, inspect the current script so deletion or disabling
        // cannot leave an unserviceable pending entry forever.
        fire_once(app, schedule, due, true)?;
        return Ok(());
    }
    let Some(mut next) = schedule.next_run_at else {
        ensure_next(app, schedule)?;
        return Ok(());
    };
    if next > now {
        return Ok(());
    }
    // Loop timestamps represent one pending restart, not a recurring wall
    // clock occurrence. A delayed scheduler must execute it once instead of
    // applying catch-up rules or multiplying retries.
    if schedule.kind == "loop" {
        fire_once(app, schedule, next, false)?;
        return Ok(());
    }
    // A queued one-shot only waits for a free instance slot: its 2-second
    // retry timestamp must not be mistaken for a missed execution.
    if schedule.last_status.as_deref() == Some("queued")
    {
        if runner::active_count(app, &schedule.script_id) > 0 {
            set_next(app, schedule, Some(now + 2000))?;
        } else {
            fire_once(app, schedule, next, false)?;
        }
        return Ok(());
    }

    // Collect missed wall-clock runs, ignoring the last two seconds.
    let (missed, cursor) = collect_missed(schedule, next, now)?;
    if !missed.is_empty() {
        match schedule.catch_up.as_str() {
            "all" => {
                if schedule.overlap_policy == "queue" && matches!(schedule.kind.as_str(), "interval" | "cron") {
                    let state = app.state::<AppState>();
                    let mut conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
                    let tx = conn.transaction().map_err(|e| format!("保存补跑事务失败: {e}"))?;
                    for due in &missed { db::add_pending_schedule(&tx, &schedule.id, *due)?; }
                    let following = if schedule.kind == "interval" {
                        Some(next_interval_after_due(cursor, now, cron::parse_interval(&schedule.expression)?))
                    } else { next_for_schedule(schedule, now)? };
                    db::set_schedule_next(&tx, &schedule.id, following)?;
                    tx.commit().map_err(|e| format!("保存补跑事务失败: {e}"))?;
                    schedule.next_run_at = following;
                    return Ok(());
                }
                for scheduled_at in &missed {
                    next = next_for_schedule(schedule, *scheduled_at)?.unwrap_or(next);
                    fire_once(app, schedule, *scheduled_at, false)?;
                }
                if schedule.last_status.as_deref() != Some("queued") && !matches!(schedule.kind.as_str(), "once" | "loop") {
                    // Bound one catch-up batch to ten; discard older excess
                    // occurrences while keeping the interval's original phase.
                    let following = if schedule.kind == "interval" {
                        Some(next_interval_after_due(cursor, now, cron::parse_interval(&schedule.expression)?))
                    } else {
                        next_for_schedule(schedule, now)?
                    };
                    set_next(app, schedule, following)?;
                }
                return Ok(());
            }
            "once" => {
                if schedule.overlap_policy == "queue" && matches!(schedule.kind.as_str(), "interval" | "cron") {
                    let state = app.state::<AppState>();
                    let mut conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
                    queue_missed_once(&mut conn, schedule, missed[0], now)?;
                    return Ok(());
                }
                fire_once(app, schedule, missed[0], false)?;
                if schedule.last_status.as_deref() != Some("queued") && schedule.kind == "interval" {
                    let period = cron::parse_interval(&schedule.expression)?;
                    set_next(app, schedule, Some(next_interval_after_due(missed[0], now, period)))?;
                }
                return Ok(());
            }
            _ => {
                if schedule.kind == "once" {
                    if let Ok(conn) = app.state::<AppState>().db.lock() {
                        let _ = db::mark_schedule_result(
                            &conn,
                            &schedule.id,
                            "skipped",
                            Some("已错过一次性执行时间"),
                        );
                        let _ = db::set_schedule_enabled(&conn, &schedule.id, false);
                    }
                    schedule.enabled = false;
                    schedule.last_status = Some("skipped".into());
                    let _ = app.emit("schedules-changed", ());
                    return Ok(());
                }
                next = if schedule.kind == "interval" {
                    let period = cron::parse_interval(&schedule.expression)?;
                    next_interval_after_due(next, now, period)
                } else {
                    next_for_schedule(schedule, now)?.unwrap_or(now)
                };
                set_next(app, schedule, Some(next))?;
                let _ = app.emit("schedules-changed", ());
                return Ok(());
            }
        }
    }

    fire_once(app, schedule, next, false)?;
    let _ = next;
    Ok(())
}

fn scheduler_loop(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            let schedules = match load_schedules(&app) {
                Ok(values) => values,
                Err(error) => {
                    logging::app_log("ERROR", &format!("读取计划失败: {error}"));
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    continue;
                }
            };
            let mut wake_at: Option<i64> = None;
            for schedule in schedules {
                if !schedule.enabled {
                    continue;
                }
                // Starting and stopping scripts blocks (sleeps, process snapshots,
                // SQLite), so it runs on the blocking pool.
                let task_app = app.clone();
                let task = tauri::async_runtime::spawn_blocking(move || {
                    let state = task_app.state::<AppState>();
                    let lock = schedule_lock(&task_app, &schedule.id);
                    let _guard = lock.lock().ok()?;
                    let mut schedule = {
                        let conn = state.db.lock().ok()?;
                        db::get_schedule(&conn, &schedule.id).ok().flatten()?
                    };
                    if !schedule.enabled { return Some(schedule); }
                    if let Err(error) = ensure_next(&task_app, &mut schedule) {
                        logging::app_log("ERROR", &format!("计算计划时间失败: {error}"));
                        return None;
                    }
                    if let Err(error) = handle_due(&task_app, &mut schedule, db::now_ms()) {
                        logging::app_log(
                            "ERROR",
                            &format!("执行计划 {} 失败: {error}", schedule.name),
                        );
                    }
                    Some(schedule)
                })
                .await;
                let Ok(Some(schedule)) = task else {
                    continue;
                };
                let pending = app.state::<AppState>().db.lock().ok()
                    .and_then(|conn| db::pending_schedule(&conn, &schedule.id).ok().flatten()).is_some();
                if pending {
                    let retry = db::now_ms() + 2000;
                    wake_at = Some(wake_at.map_or(retry, |current| current.min(retry)));
                } else if let Some(next) = schedule.next_run_at {
                    if !(matches!(schedule.kind.as_str(), "once" | "loop") && schedule.last_status.as_deref() == Some("running")) {
                        wake_at = Some(wake_at.map_or(next, |current| current.min(next)));
                    }
                }
            }
            let wait = wake_at
                .map(|next| (next - db::now_ms()).clamp(250, 60_000) as u64)
                .unwrap_or(60_000);
            let state = app.state::<AppState>();
            tokio::select! {
                _ = state.scheduler_wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(wait)) => {}
            }
        }
    });
}

fn lifecycle_loop(app: AppHandle, failures: Arc<Mutex<HashMap<String, i64>>>) {
    let mut rx = app.state::<AppState>().lifecycle_tx.subscribe();
    tauri::async_runtime::spawn(async move {
        reconcile_blocking(&app, &failures).await;
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            let received = tokio::select! {
                event = rx.recv() => event,
                _ = interval.tick() => {
                    reconcile_blocking(&app, &failures).await;
                    continue;
                }
            };
            let event = match received {
                Ok(event) => event,
                Err(RecvError::Lagged(count)) => {
                    logging::app_log("WARN", &format!("计划生命周期消息积压，丢失 {count} 条，正在对账"));
                    reconcile_blocking(&app, &failures).await;
                    continue;
                }
                Err(RecvError::Closed) => break,
            };
            let task_app = app.clone();
            let task_failures = failures.clone();
            let _ = tauri::async_runtime::spawn_blocking(move || process_lifecycle(&task_app, &event, &task_failures)).await;
        }
    });
}

async fn reconcile_blocking(app: &AppHandle, failures: &Arc<Mutex<HashMap<String, i64>>>) {
    let app = app.clone();
    let failures = failures.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || reconcile(&app, &failures)).await;
}

fn process_lifecycle(app: &AppHandle, event: &LifecycleEvent, failures: &Arc<Mutex<HashMap<String, i64>>>) {
            let schedules = if let Some(id) = event.source_id.as_ref().filter(|_| matches!(event.source.as_str(), "schedule" | "loop")) {
                // Take the lock before reading: the starter may still be
                // persisting this event's run association.
                let lock = schedule_lock(&app, id);
                let Ok(_guard) = lock.lock() else { return };
                let current = app.state::<AppState>().db.lock().ok()
                    .and_then(|conn| db::get_schedule(&conn, id).ok().flatten());
                if let Some(current) = current.filter(|s| s.last_run_id.as_deref() == Some(event.run_id.as_str())) {
                    update_schedule_result(&app, &current, &event, &failures);
                }
                wake(&app);
                return;
            } else {
                match load_schedules(&app) { Ok(values) => values, Err(_) => return }
            };
            for schedule in schedules {
                if schedule.last_run_id.as_deref() != Some(event.run_id.as_str()) {
                    continue;
                }
                let lock = schedule_lock(&app, &schedule.id);
                let Ok(_guard) = lock.lock() else { continue };
                let current = app.state::<AppState>().db.lock().ok()
                    .and_then(|conn| db::get_schedule(&conn, &schedule.id).ok().flatten());
                if let Some(current) = current.filter(|s| s.last_run_id.as_deref() == Some(event.run_id.as_str())) {
                    update_schedule_result(&app, &current, &event, &failures);
                }
            }
            wake(&app);
}

fn reconcile(app: &AppHandle, failures: &Arc<Mutex<HashMap<String, i64>>>) {
    let state = app.state::<AppState>();
    let Ok(schedules) = load_schedules(app) else { return };
    for schedule in schedules {
        if schedule.last_status.as_deref() != Some("running") { continue; }
        let lock = schedule_lock(app, &schedule.id);
        let Ok(_guard) = lock.lock() else { continue };
        let Some(schedule) = state.db.lock().ok().and_then(|conn| db::get_schedule(&conn, &schedule.id).ok().flatten()) else { continue };
        if schedule.last_status.as_deref() != Some("running") { continue; }
        let Some(run_id) = &schedule.last_run_id else { continue };
        let run = state.db.lock().ok().and_then(|conn| db::get_run(&conn, run_id).ok().flatten());
        if let Some(run) = run.filter(|run| matches!(run.status.as_str(), "exited" | "failed" | "stopped")) {
            let event = LifecycleEvent {
                run_id: run.id, script_id: run.script_id, status: run.status,
                exit_code: run.exit_code, source: run.source, source_id: run.source_id,
            };
            update_schedule_result(app, &schedule, &event, failures);
        }
    }
    wake(app);
}

fn update_schedule_result(
    app: &AppHandle,
    schedule: &Schedule,
    event: &LifecycleEvent,
    _failures: &Arc<Mutex<HashMap<String, i64>>>,
) {
    if !matches!(event.status.as_str(), "exited" | "failed" | "stopped") {
        return;
    }
    // Reconciliation and the live event may observe the same completion.
    if schedule.last_status.as_deref() != Some("running") {
        return;
    }
    let state = app.state::<AppState>();
    if schedule.kind == "loop" && event.source == "loop" {
        let reason = {
            let conn = state.db.lock().ok();
            conn.and_then(|conn| db::get_run(&conn, &event.run_id).ok().flatten())
                .and_then(|run| run.stop_reason)
        };
        let failure_count = state.db.lock().ok()
            .and_then(|conn| db::schedule_failure_count(&conn, &schedule.id).ok())
            .unwrap_or(0);
        // An application restart interrupts the current attempt; it is not a
        // successful execution and must not reset an existing failure streak.
        let mut next_failure = if event.status == "stopped" && reason.as_deref() == Some("app_exit") { failure_count } else { 0 };
        let mut delay = schedule.restart_delay_sec.max(0);
        if delay == 0 {
            delay = cron::parse_interval(&schedule.expression)
                .map(|value| value / 1000)
                .unwrap_or(1);
        }
        let mut error = None;
        if event.status == "failed" {
            let (failures, failure_delay, exhausted) = loop_failure_policy(failure_count, schedule.max_restarts, schedule.backoff, delay);
            next_failure = failures;
            delay = failure_delay;
            if exhausted {
                error = Some(format!(
                    "达到最大重启次数 {}，循环已停止",
                    schedule.max_restarts
                ));
            }
            logging::app_log(
                "WARN",
                &format!(
                    "循环 {} 第 {} 次失败，{} 秒后重试",
                    schedule.name, next_failure, delay
                ),
            );
        }

        let stopped_by_user = event.status == "stopped"
            && reason
                .as_deref()
                .is_some_and(|value| matches!(value, "user"));
        let exhausted = error
            .as_deref()
            .is_some_and(|value| value.starts_with("达到最大重启次数"));
        let can_restart = (matches!(event.status.as_str(), "exited" | "failed")
            || (event.status == "stopped" && reason.as_deref() == Some("app_exit")))
            && !stopped_by_user && !exhausted;
        let next = if can_restart {
            Some(db::now_ms() + delay.max(1) * 1000)
        } else {
            None
        };
        if let Ok(conn) = state.db.lock() {
            if let Err(error) = db::finish_schedule_run(
                &conn,
                &schedule.id,
                &event.run_id,
                &event.status,
                error.as_deref(),
                next,
                exhausted || stopped_by_user,
                next_failure,
            ) {
                logging::app_log("ERROR", &format!("保存循环计划结果失败: {error}"));
            }
        }
    } else if schedule.last_run_id.as_deref() == Some(event.run_id.as_str())
        && let Ok(conn) = state.db.lock()
    {
        if let Err(error) = db::finish_non_loop_schedule(&conn, &schedule.id, &event.run_id, &event.status, schedule.kind == "once") {
            logging::app_log("ERROR", &format!("保存计划结果失败: {error}"));
        }
    }
    let _ = app.emit("schedules-changed", ());
}

pub fn start(app: &AppHandle) {
    let failures = Arc::new(Mutex::new(HashMap::new()));
    lifecycle_loop(app.clone(), failures);
    scheduler_loop(app.clone());
    wake(app);
}

pub fn run_now(app: &AppHandle, schedule: &Schedule) -> Result<String, String> {
    let state = app.state::<AppState>();
    let lock = schedule_lock(app, &schedule.id);
    let _result_guard = lock.lock().map_err(|_| "计划状态锁失败".to_string())?;
    let schedule = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_schedule(&conn, &schedule.id)?.ok_or_else(|| "计划不存在".to_string())?
    };
    let script = {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        db::get_script(&conn, &schedule.script_id)?
            .ok_or_else(|| "计划关联的脚本不存在".to_string())?
    };
    let options = StartOptions {
        source: "schedule".into(),
        source_id: Some(schedule.id.clone()),
        timeout_sec: schedule.timeout_sec.or(script.timeout_sec),
        success_codes: schedule.success_codes.clone(),
        overlap_policy: schedule.overlap_policy.clone(),
        pending_due_at: None,
        schedule_next: Some(schedule.next_run_at),
        manual_schedule: true,
    };
    let event = runner::start_with(app, script, options)?;
    let mut run_id = event.run_id.clone();
    {
        let conn = state.db.lock().map_err(|_| "数据库锁失败".to_string())?;
        if event.source.as_deref() == Some("adopted") { db::mark_schedule_started(
            &conn,
            &schedule.id,
            &run_id,
            db::now_ms(),
            schedule.next_run_at,
        )?; }
        if event.status == "queued"
            && let Some(real) = runner::queued_alias(app, &run_id)
        {
            db::rebind_schedule_run(&conn, &run_id, &real)?;
            run_id = real;
        }
    }
    let _ = app.emit("schedules-changed", ());
    Ok(run_id)
}

#[cfg(test)]
mod tests {
    use super::{collect_missed, initial_next, loop_failure_policy, next_after, next_interval_after_due, queue_missed_once};
    use crate::db;
    use crate::models::Schedule;

    fn interval_schedule() -> Schedule {
        Schedule {
            id: "s".into(), name: "s".into(), script_id: "script".into(),
            kind: "interval".into(), expression: "3s".into(), timezone: "UTC".into(),
            enabled: true, overlap_policy: "queue".into(), catch_up: "all".into(),
            timeout_sec: None, success_codes: "0".into(), restart_delay_sec: 0,
            max_restarts: 0, backoff: false, next_run_at: Some(1_000), last_run_at: None,
            last_status: None, last_error: None, last_run_id: None, created_at: 0, updated_at: 0,
        }
    }

    #[test]
    fn once_catch_up_queues_one_and_advances_past_missed_intervals() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE schedules (id TEXT PRIMARY KEY, next_run_at INTEGER, updated_at INTEGER); INSERT INTO schedules VALUES ('s', 1000, 0); CREATE TABLE schedule_pending (schedule_id TEXT, due_at INTEGER, PRIMARY KEY(schedule_id, due_at));").unwrap();
        let mut schedule = interval_schedule();
        schedule.expression = "60s".into();
        schedule.catch_up = "once".into();
        let now = 601_500;
        queue_missed_once(&mut conn, &mut schedule, 1_000, now).unwrap();
        assert_eq!(db::pending_schedule(&conn, "s").unwrap(), Some(1_000));
        assert_eq!(schedule.next_run_at, Some(661_000));
        db::remove_pending_schedule(&conn, "s", 1_000).unwrap();
        assert_eq!(db::pending_schedule(&conn, "s").unwrap(), None);
        let saved: i64 = conn.query_row("SELECT next_run_at FROM schedules WHERE id='s'", [], |row| row.get(0)).unwrap();
        assert_eq!(saved, 661_000);
        assert!(collect_missed(&schedule, saved, now).unwrap().0.is_empty());
    }

    #[test]
    fn catch_up_limits_batch_and_preserves_next_interval() {
        let schedule = interval_schedule();
        let (missed, cursor) = collect_missed(&schedule, 1_000, 61_500).unwrap();
        assert_eq!(missed.len(), 10);
        assert_eq!(missed[0], 1_000);
        assert_eq!(missed[9], 28_000);
        assert_eq!(next_interval_after_due(cursor, 61_500, 3_000), 64_000);
        let (few, cursor) = collect_missed(&schedule, 1_000, 8_500).unwrap();
        assert_eq!(few, vec![1_000, 4_000]);
        assert_eq!(next_interval_after_due(cursor, 8_500, 3_000), 10_000);
    }

    #[test]
    fn interval_skip_preserves_original_phase() {
        assert_eq!(next_interval_after_due(1_000, 11_500, 3_000), 13_000);
        assert_eq!(next_interval_after_due(1_000, 10_000, 3_000), 13_000);
        assert_eq!(next_interval_after_due(13_000, 11_500, 3_000), 13_000);
    }

    #[test]
    fn loop_failures_apply_backoff_and_restart_limit() {
        let mut count = 0;
        for expected in [1, 2, 5] {
            let (next, delay, exhausted) = loop_failure_policy(count, 3, true, 42);
            assert_eq!(delay, expected);
            assert!(!exhausted);
            count = next;
        }
        assert_eq!(loop_failure_policy(count, 3, true, 42), (4, 42, true));
        assert_eq!(loop_failure_policy(0, 0, false, 42), (1, 42, false));
    }

    #[test]
    fn loop_uses_restart_delay_or_expression() {
        assert_eq!(
            next_after("loop", "5m", "local", 0, 1_000).unwrap(),
            Some(301_000)
        );
        assert_eq!(
            next_after("loop", "5m", "local", 10, 1_000).unwrap(),
            Some(11_000)
        );
    }

    #[test]
    fn once_has_no_follow_up_run() {
        assert_eq!(
            next_after("once", "2026-01-01 00:00:00", "local", 0, 0).unwrap(),
            None
        );
    }

    #[test]
    fn initial_loop_starts_immediately() {
        assert_eq!(
            initial_next("loop", "1s", "local", 0, 5_000).unwrap(),
            Some(5_000)
        );
    }

    #[test]
    fn rejects_unknown_kind() {
        assert!(next_after("unknown", "", "local", 0, 0).is_err());
    }
}
