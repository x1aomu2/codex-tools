use crate::{
    activation::{codex_running_check, ensure_codex_stopped_if},
    codex,
    models::{
        AppError, PageResult, RepairResult, RepairScan, SessionAction, SessionDeletePreview,
        SessionMutationResult, SessionSummary, SessionSyncStatus,
    },
    provider_sync,
    session_bridge::SessionBridge,
    session_index::{self, SessionIndex},
    state::ActivationLock,
    storage::Store,
};
use std::path::PathBuf;
use tauri::State;

const MAX_SESSION_QUERY_CHARS: usize = 256;

/// 不能缓存此判断：Codex 可能在 rollout 与 SQLite 两次写入之间重新启动，或
/// 激活操作已切换到其他连接。修复引擎会在每一次实际写入之前调用它。
fn may_write_now(
    running: &impl Fn() -> Result<bool, AppError>,
    home: &std::path::Path,
    expected: &str,
) -> Result<bool, AppError> {
    if running()? {
        return Ok(false);
    }
    Ok(provider_sync::checked_provider(home)? == expected)
}

pub(crate) async fn scan_home(home: PathBuf) -> Result<RepairScan, AppError> {
    tokio::task::spawn_blocking(move || provider_sync::scan(&home))
        .await
        .map_err(|error| AppError::Internal(error.to_string()))
}

pub(crate) async fn repair_home_with_paths(
    store: &Store,
    home: PathBuf,
    target_provider: String,
    scope_key: String,
) -> Result<(RepairResult, Vec<PathBuf>), AppError> {
    let configured_app = store.codex_app_setting()?;
    let running = codex_running_check(configured_app.as_deref());
    ensure_codex_stopped_if(running()?)?;
    tokio::task::spawn_blocking(move || {
        provider_sync::repair_confirmed(
            &home,
            &target_provider,
            &scope_key,
            configured_app.as_deref(),
            || running().map(|running| !running),
        )
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))?
}

pub(crate) async fn repair_home_after_activation(
    store: &Store,
    home: PathBuf,
    target_provider: String,
) -> RepairResult {
    repair_home_after_activation_with_paths(store, home, target_provider)
        .await
        .0
}

pub(crate) async fn repair_home_after_activation_with_paths(
    store: &Store,
    home: PathBuf,
    target_provider: String,
) -> (RepairResult, Vec<PathBuf>) {
    repair_home_after_activation_with_commit(store, home, target_provider, || Ok(())).await
}

pub(crate) async fn repair_home_after_activation_with_commit(
    store: &Store,
    home: PathBuf,
    target_provider: String,
    finish: impl FnOnce() -> Result<(), AppError> + Send + 'static,
) -> (RepairResult, Vec<PathBuf>) {
    let configured_app = match store.codex_app_setting() {
        Ok(configured_app) => configured_app,
        Err(error) => {
            return (
                RepairResult {
                    target_provider,
                    warnings: vec![format!("会话归属未自动修复：{error}")],
                    ..RepairResult::default()
                },
                Vec::new(),
            );
        }
    };
    let running = codex_running_check(configured_app.as_deref());
    if let Err(error) = running().and_then(ensure_codex_stopped_if) {
        return (
            RepairResult {
                target_provider,
                warnings: vec![format!("会话归属未自动修复：{error}")],
                ..RepairResult::default()
            },
            Vec::new(),
        );
    }
    let expected_configured_provider = provider_sync::configured_provider(&home);
    let repair_target = target_provider.clone();
    let notice_home = home.clone();
    let result = tokio::task::spawn_blocking(move || {
        provider_sync::repair_after_connection_switch_with_commit(
            &home,
            &repair_target,
            None,
            configured_app.as_deref(),
            || may_write_now(&running, &home, &expected_configured_provider),
            finish,
        )
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))
    .and_then(|result| result);
    match result {
        Ok((result, affected_paths)) => {
            store.record_repair_notice(notice_home, &result);
            (result, affected_paths)
        }
        Err(error) => (
            RepairResult {
                target_provider,
                warnings: vec![format!("会话归属未自动修复：{error}")],
                ..RepairResult::default()
            },
            Vec::new(),
        ),
    }
}

#[tauri::command]
#[tracing::instrument(name = "sessions_scan", skip_all)]
pub(crate) async fn sessions_scan(store: State<'_, Store>) -> Result<RepairScan, AppError> {
    let home = codex::home(&store.codex_home_setting()?);
    let result = scan_home(home.clone()).await.map(|mut scan| {
        scan.previous_repair_notice = store.repair_notice(&home);
        scan
    });
    match &result {
        Ok(scan) => tracing::info!(
            operation = "sessions_scan",
            outcome = "ok",
            rollout_files = scan.rollout_files,
            warning_count = scan.warnings.len()
        ),
        Err(_) => tracing::warn!(operation = "sessions_scan", outcome = "error"),
    }
    result
}

#[tauri::command]
pub(crate) async fn sessions_prepare_repair(
    store: State<'_, Store>,
    target_provider: String,
) -> Result<crate::models::SessionRepairPreview, AppError> {
    let home = codex::home(&store.codex_home_setting()?);
    tokio::task::spawn_blocking(move || {
        provider_sync::prepare_manual_repair(&home, &target_provider)
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?
}

#[tauri::command]
#[tracing::instrument(name = "sessions_repair", skip_all)]
pub(crate) async fn sessions_repair(
    store: State<'_, Store>,
    index: State<'_, SessionIndex>,
    activation: State<'_, ActivationLock>,
    target_provider: String,
    scope_key: String,
) -> Result<RepairResult, AppError> {
    let _guard = activation.0.lock().await;
    let home = codex::home(&store.codex_home_setting()?);
    let index = index.inner().clone();
    let result = repair_home_with_paths(&store, home.clone(), target_provider, scope_key).await;
    match result {
        Ok((repair, affected_paths)) => {
            store.record_repair_notice(home.clone(), &repair);
            if let Err(error) = index.refresh_paths(&home, &affected_paths) {
                index.invalidate();
                let _ = error;
                tracing::warn!(
                    operation = "sessions_repair_index_refresh",
                    outcome = "fallback"
                );
            }
            tracing::info!(
                operation = "sessions_repair",
                outcome = "ok",
                files_modified = repair.files_modified,
                rows_updated = repair.rows_updated,
                warning_count = repair.warnings.len()
            );
            Ok(repair)
        }
        Err(error) => {
            tracing::warn!(operation = "sessions_repair", outcome = "error");
            Err(error)
        }
    }
}

#[tauri::command]
pub(crate) async fn sessions_list(
    store: State<'_, Store>,
    index: State<'_, SessionIndex>,
    query: Option<String>,
    page: Option<usize>,
    page_size: Option<usize>,
    refresh: Option<bool>,
    status: Option<String>,
) -> Result<PageResult<SessionSummary>, AppError> {
    let home = codex::home(&store.codex_home_setting()?);
    let index = index.inner().clone();
    if refresh.unwrap_or(false) {
        index.invalidate();
    }
    let query = query.unwrap_or_default();
    if query.chars().count() > MAX_SESSION_QUERY_CHARS {
        return Err(AppError::InvalidConfig(
            "会话搜索内容不能超过 256 个字符。".into(),
        ));
    }
    let page = page.unwrap_or(1).max(1);
    let page_size = page_size.unwrap_or(25).clamp(1, 100);
    let archived = match status.as_deref().unwrap_or("active") {
        "active" => false,
        "archived" => true,
        _ => {
            return Err(AppError::InvalidConfig(
                "会话状态只能是 active 或 archived。".into(),
            ));
        }
    };
    tokio::task::spawn_blocking(move || {
        session_index::session_page(&index, &home, &query, page, page_size, archived)
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))?
}

fn validate_thread_id(id: &str) -> Result<(), AppError> {
    uuid::Uuid::parse_str(id)
        .map_err(|_| AppError::InvalidConfig("会话 ID 无效，请刷新列表。".into()))?;
    Ok(())
}

#[tauri::command]
pub(crate) async fn sessions_sync_status(
    store: State<'_, Store>,
    bridge: State<'_, SessionBridge>,
    thread_ids: Vec<String>,
) -> Result<SessionSyncStatus, AppError> {
    if thread_ids.len() > 100 {
        return Err(AppError::InvalidConfig(
            "每次最多查询 100 条会话状态。".into(),
        ));
    }
    let home = codex::home(&store.codex_home_setting()?);
    let mut unresolved = std::collections::HashSet::new();
    let mut blocked = std::collections::HashSet::new();
    {
        // A status read must never remove a newer write's duplicate-submission guard.
        let operation = bridge.operation.try_lock().ok();
        let uncertain = bridge.uncertain.lock().await.clone();
        for (id, (action, affected)) in &uncertain {
            // Keep a recovery entry even when the original row has moved off this page.
            // Probe only requested roots, never replay the mutation from a status read.
            if operation.is_some()
                && thread_ids.contains(id)
                && bridge
                    .confirm_applied(action, id, affected, &home)
                    .await
                    .unwrap_or(false)
            {
                bridge.uncertain.lock().await.remove(id);
            } else {
                unresolved.insert(id.clone());
                blocked.extend(affected.iter().cloned());
            }
        }
    }
    let mut status = bridge.status(&thread_ids, &home);
    if !status.connected {
        let configured = store.codex_app_setting()?;
        status.message =
            match tokio::task::spawn_blocking(move || codex_running_check(configured.as_deref())())
                .await
            {
                Ok(Ok(false)) => "会话同步未连接，请启动 Codex。".into(),
                Ok(Ok(true)) => {
                    "会话同步未连接。请先保存工作并完全退出 Codex，再点击“启动 Codex”。".into()
                }
                _ => status.message,
            };
    }
    status.pending_thread_ids = unresolved.iter().cloned().collect();
    for thread in &mut status.threads {
        if unresolved.contains(&thread.thread_id) || blocked.contains(&thread.thread_id) {
            thread.state = "unknown".into();
            thread.blocked_reason = Some("上次操作结果尚未确认，为避免重复提交暂不能操作。".into());
        }
    }
    Ok(status)
}

async fn ensure_indexed(
    index: &SessionIndex,
    home: &std::path::Path,
    id: &str,
) -> Result<(), AppError> {
    validate_thread_id(id)?;
    let sessions = index
        .load_recent(home)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    if !sessions.iter().any(|t| t.id == id) {
        return Err(AppError::InvalidConfig(
            "此会话不在当前本地会话范围内，请刷新列表。".into(),
        ));
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn sessions_prepare_delete(
    store: State<'_, Store>,
    index: State<'_, SessionIndex>,
    bridge: State<'_, SessionBridge>,
    thread_id: String,
) -> Result<SessionDeletePreview, AppError> {
    let home = codex::home(&store.codex_home_setting()?);
    ensure_indexed(&index, &home, &thread_id).await?;
    let (affected, blocked_reason) = bridge.affected(&thread_id, &home).await?;
    Ok(SessionDeletePreview {
        thread_id,
        affected_threads: affected,
        blocked_reason,
    })
}

fn verify_delete_scope(
    confirmed_thread_ids: Option<Vec<String>>,
    ids: &[String],
) -> Result<(), AppError> {
    let mut confirmed = confirmed_thread_ids
        .ok_or_else(|| AppError::InvalidConfig("永久删除必须先确认受影响的会话。".into()))?;
    let mut current = ids.to_vec();
    confirmed.sort();
    confirmed.dedup();
    current.sort();
    current.dedup();
    if confirmed != current {
        return Err(AppError::InvalidConfig(
            "派生会话范围已变化，请重新核对删除范围。".into(),
        ));
    }
    Ok(())
}
impl SessionMutationResult {
    fn pending(message: impl Into<String>) -> Self {
        Self {
            pending: true,
            message: message.into(),
        }
    }
    fn confirmed(message: &str) -> Self {
        Self {
            pending: false,
            message: message.to_owned(),
        }
    }
}
fn overlaps_pending(
    ids: &[String],
    pending: &std::collections::HashMap<String, (String, Vec<String>)>,
) -> bool {
    if pending.is_empty() {
        return false;
    }
    let targets: std::collections::HashSet<_> = ids.iter().collect();
    pending.iter().any(|(root, (_, children))| {
        targets.contains(root) || children.iter().any(|id| targets.contains(id))
    })
}

#[tauri::command]
pub(crate) async fn sessions_mutate(
    app: tauri::AppHandle,
    store: State<'_, Store>,
    index: State<'_, SessionIndex>,
    bridge: State<'_, SessionBridge>,
    thread_id: String,
    action: SessionAction,
    confirmed_thread_ids: Option<Vec<String>>,
) -> Result<SessionMutationResult, AppError> {
    validate_thread_id(&thread_id)?;
    // try_lock rejects queued duplicate clicks instead of replaying the write later.
    let _operation = bridge
        .operation
        .try_lock()
        .map_err(|_| AppError::InvalidConfig("正在处理会话操作，请稍候。".into()))?;
    let home = codex::home(&store.codex_home_setting()?);
    let (method, label) = match action {
        SessionAction::Archive => ("thread/archive", "已归档会话"),
        SessionAction::Unarchive => ("thread/unarchive", "已取消归档"),
        SessionAction::Delete => ("thread/delete", "已永久删除会话"),
    };
    let short_action = method.strip_prefix("thread/").unwrap_or_default();
    let pending = bridge.uncertain.lock().await.get(&thread_id).cloned();
    if let Some((previous, ids)) = pending {
        if bridge.refresh_catalog(&app).await.is_ok()
            && bridge
                .confirm_applied(&previous, &thread_id, &ids, &home)
                .await
                .unwrap_or(false)
        {
            bridge.uncertain.lock().await.remove(&thread_id);
            // Reconcile the previously submitted write; never submit it a second time.
            if previous == short_action {
                return Ok(SessionMutationResult::confirmed(label));
            }
        } else {
            return Ok(SessionMutationResult::pending(
                "上次操作结果待确认，未重复提交。",
            ));
        }
    }
    ensure_indexed(&index, &home, &thread_id).await?;
    let root = bridge.thread(&thread_id, &home)?;
    if action == SessionAction::Archive && root.archived
        || action == SessionAction::Unarchive && !root.archived
    {
        return Ok(SessionMutationResult::confirmed(label));
    }
    let affected = if action == SessionAction::Unarchive {
        vec![crate::models::SessionAffectedThread {
            id: root.id,
            title: root.title,
        }]
    } else {
        let (affected, blocked_reason) = bridge.affected(&thread_id, &home).await?;
        if let Some(reason) = blocked_reason {
            return Err(AppError::InvalidConfig(reason));
        }
        affected
    };
    let ids: Vec<_> = affected.iter().map(|t| t.id.clone()).collect();
    if action == SessionAction::Delete {
        verify_delete_scope(confirmed_thread_ids, &ids)?;
    }
    if overlaps_pending(&ids, &*bridge.uncertain.lock().await) {
        return Err(AppError::InvalidConfig(
            "关联会话仍有待确认的操作，请先重新核对。".into(),
        ));
    }
    let attempt = match bridge.mutate(method, &thread_id, &ids).await {
        Ok(outcome)
            if outcome
                .get("dispatched")
                .and_then(serde_json::Value::as_bool)
                == Some(false) =>
        {
            return Err(AppError::InvalidConfig(
                outcome
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("无法确认运行状态。")
                    .into(),
            ));
        }
        Ok(outcome) if outcome.get("error").is_some() => Err(AppError::Internal(
            outcome
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("会话操作结果未知。")
                .into(),
        )),
        Ok(outcome)
            if outcome
                .get("dispatched")
                .and_then(serde_json::Value::as_bool)
                == Some(true) =>
        {
            Ok(outcome)
        }
        Ok(_) => Err(AppError::Internal(
            "会话操作响应无效，结果尚未确认。".into(),
        )),
        Err(error) => Err(error),
    };
    match attempt {
        Ok(outcome) => {
            let native_confirmed =
                bridge.record_success(short_action, &thread_id, &ids, &home, &outcome);
            // The response precedes native notifications. Reconcile once to verify
            // partial subtree behavior and make the returned success authoritative.
            if let Err(error) = bridge.refresh_catalog(&app).await {
                bridge
                    .uncertain
                    .lock()
                    .await
                    .insert(thread_id.clone(), (short_action.into(), ids));
                return Ok(SessionMutationResult::pending(format!(
                    "已提交，暂时无法核对。{error}"
                )));
            }
            if !native_confirmed
                && !bridge
                    .confirm_applied(short_action, &thread_id, &ids, &home)
                    .await
                    .unwrap_or(false)
            {
                bridge
                    .uncertain
                    .lock()
                    .await
                    .insert(thread_id, (short_action.into(), ids));
                return Ok(SessionMutationResult::pending(
                    "Codex 已接收操作，正在等待会话状态更新。",
                ));
            }
            Ok(SessionMutationResult::confirmed(label))
        }
        Err(error) => {
            {
                bridge
                    .uncertain
                    .lock()
                    .await
                    .insert(thread_id.clone(), (short_action.into(), ids));
                // A read may confirm success after a lost response; it never repeats a write.
                if bridge.refresh_catalog(&app).await.is_ok()
                    && bridge
                        .confirm_applied(
                            short_action,
                            &thread_id,
                            &affected.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
                            &home,
                        )
                        .await
                        .unwrap_or(false)
                {
                    bridge.uncertain.lock().await.remove(&thread_id);
                    return Ok(SessionMutationResult::confirmed(label));
                }
            }
            Ok(SessionMutationResult::pending(error.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::fs;

    #[test]
    fn ipc_delete_pending_blocks_only_overlapping_subtrees() {
        let pending = std::collections::HashMap::from([(
            "root".into(),
            ("delete".into(), vec!["child".into()]),
        )]);
        assert!(overlaps_pending(&["root".into()], &pending));
        assert!(overlaps_pending(
            &["other".into(), "child".into()],
            &pending
        ));
        assert!(!overlaps_pending(&["unrelated".into()], &pending));
    }
    #[test]
    fn ipc_delete_unverified_response_is_not_a_confirmed_result() {
        let pending = serde_json::to_value(SessionMutationResult::pending("同步中断")).unwrap();
        assert_eq!(pending["pending"], true);
        assert_eq!(pending["message"], "同步中断");
        assert!(!SessionMutationResult::confirmed("已永久删除").pending);
    }
    #[test]
    fn ipc_delete_requires_the_exact_confirmed_set() {
        for case in crate::ipc_fixture::cases()["deleteCases"]
            .as_array()
            .unwrap()
        {
            let confirmed = serde_json::from_value(case["ids"].clone()).unwrap();
            assert_eq!(
                case["valid"],
                verify_delete_scope(confirmed, &["session-0".into()]).is_ok()
            );
        }
        assert!(
            verify_delete_scope(
                Some(vec!["child".into(), "root".into()]),
                &["root".into(), "child".into()]
            )
            .is_ok()
        );
        assert!(
            verify_delete_scope(
                Some(vec!["root".into(), "old".into()]),
                &["root".into(), "new".into()]
            )
            .is_err()
        );
    }

    #[test]
    fn successful_background_repair_notices_follow_only_the_matching_home() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let home = temp.path().join("synthetic");
        let mut repair = RepairResult {
            warnings: vec!["first warning".into(), "second warning".into()],
            repair_complete: true,
            ..Default::default()
        };
        store.clone().record_repair_notice(home.clone(), &repair);
        let text = store.repair_notice(&home).unwrap();
        assert!(text.contains("first warning") && text.contains("second warning"));
        assert_eq!(store.repair_notice(temp.path()), None);
        assert_eq!(repair.warnings.len(), 2);
        repair.warnings.clear();
        repair.repair_complete = false;
        store.record_repair_notice(home.clone(), &repair);
        assert_eq!(store.repair_notice(&home), Some(text));
        repair.repair_complete = true;
        store.record_repair_notice(home.clone(), &repair);
        assert_eq!(store.repair_notice(&home), None);
    }

    #[test]
    fn repair_guard_rechecks_the_process_and_current_provider_at_each_write() {
        let temp = tempfile::tempdir().unwrap();
        let running = std::cell::Cell::new(false);
        let check = || Ok(running.get());
        let unknown = || Err(AppError::Internal("process query failed".into()));
        assert!(may_write_now(&unknown, temp.path(), "openai").is_err());
        assert!(may_write_now(&check, temp.path(), "openai").unwrap());
        running.set(true);
        assert!(!may_write_now(&check, temp.path(), "openai").unwrap());
        running.set(false);
        fs::write(temp.path().join("config.toml"), "model_provider='custom'").unwrap();
        assert!(!may_write_now(&check, temp.path(), "openai").unwrap());
        fs::write(temp.path().join("config.toml"), "model_provider=[").unwrap();
        assert!(may_write_now(&check, temp.path(), "openai").is_err());
    }

    #[tokio::test]
    async fn post_activation_switch_preserves_rollout_and_thread_history_projection() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex-home");
        let sessions = home.join("sessions/2026/08/24");
        let archived = home.join("archived_sessions/2026/08/24");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&archived).unwrap();
        fs::write(home.join("config.toml"), "model_provider = \"custom\"\n").unwrap();

        let active_rollout = sessions.join("rollout.jsonl");
        let archived_rollout = archived.join("rollout.jsonl");
        let active_bytes = br#"{ "type": "session_meta", "payload": { "id": "active", "model_provider": "openai" } }
{"type":"event_msg","payload":{"type":"user_message","message":"keep active ordinal"}}
{"type":"response_item","payload":{"type":"message","id":"msg_active","role":"assistant","content":[]}}
"#;
        let archived_bytes =
            br#"{"type":"session_meta","payload":{"id":"archived","model_provider":"openai"}}
{"type":"event_msg","payload":{"type":"user_message","message":"keep archived ordinal"}}
"#;
        let thread_history = home.join("thread_history_1.sqlite");
        fs::write(&active_rollout, active_bytes).unwrap();
        fs::write(&archived_rollout, archived_bytes).unwrap();
        let history = Connection::open(&thread_history).unwrap();
        history
            .execute_batch(
                "CREATE TABLE thread_history_projection_state(
                     thread_id TEXT, next_rollout_byte_offset INTEGER, next_rollout_ordinal INTEGER
                 );
                 CREATE TABLE thread_items(
                     thread_id TEXT, turn_id TEXT, item_id TEXT, rollout_ordinal INTEGER, item_json TEXT
                 );
                 CREATE TABLE thread_turns(
                     thread_id TEXT, turn_id TEXT, rollout_ordinal INTEGER, rollout_byte_offset INTEGER,
                     rollout_end_ordinal INTEGER, rollout_end_byte_offset INTEGER
                 );
                 INSERT INTO thread_history_projection_state VALUES('active',1,1),('archived',1,1);
                 INSERT INTO thread_items VALUES('active','turn','item',1,'{}'),('archived','turn','item',1,'{}');
                 INSERT INTO thread_turns VALUES('active','turn',1,1,2,2),('archived','turn',1,1,2,2);",
            )
            .unwrap();
        drop(history);
        let history_before = fs::read(&thread_history).unwrap();

        let store = Store::open(temp.path().join("data")).unwrap();
        store
            .settings_save_codex_app_path(Some(
                temp.path().join("missing-codex.exe").display().to_string(),
            ))
            .unwrap();
        let repair = repair_home_after_activation(&store, home.clone(), "custom".into()).await;

        assert!(
            repair.repair_complete,
            "等长切换不应因历史预检产生不完整修复：{:?}",
            repair.warnings
        );
        assert!(
            repair.warnings.is_empty(),
            "等长切换不应读取或干预不相关 projection：{:?}",
            repair.warnings
        );
        assert_eq!(repair.files_scanned, 2);
        assert_eq!(repair.files_modified, 2);
        assert_eq!(repair.session_meta_updated, 2);
        let active_after = fs::read(&active_rollout).unwrap();
        let archived_after = fs::read(&archived_rollout).unwrap();
        // provider 切换只改等长元数据，完整 transcript 与所有 response_item 保留。
        assert_eq!(active_after.len(), active_bytes.len());
        assert_eq!(archived_after.len(), archived_bytes.len());
        assert!(String::from_utf8_lossy(&active_after).contains("model_provider"));
        assert!(String::from_utf8_lossy(&active_after).contains("custom"));
        assert!(String::from_utf8_lossy(&archived_after).contains("model_provider"));
        assert!(String::from_utf8_lossy(&archived_after).contains("custom"));
        assert!(String::from_utf8_lossy(&active_after).contains("keep active ordinal"));
        assert!(String::from_utf8_lossy(&archived_after).contains("keep archived ordinal"));
        assert_ne!(active_after.as_slice(), active_bytes);
        assert_ne!(archived_after.as_slice(), archived_bytes);
        assert_eq!(fs::read(thread_history).unwrap(), history_before);
    }

    #[tokio::test]
    async fn post_activation_repair_rejects_invalid_target() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();

        let result = repair_home_after_activation(
            &store,
            temp.path().join("codex-home"),
            "unsupported".into(),
        )
        .await;

        assert_eq!(result.target_provider, "unsupported");
        assert_eq!(result.files_scanned, 0);
        assert_eq!(result.warnings.len(), 1);
        assert!(result.warnings[0].contains("只能在 OpenAI"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn automatic_repair_reports_missing_configured_cli_and_rolls_back() {
        if std::env::var_os("CODEX_BIN").is_some() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex-home");
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(home.join("config.toml"), "model_provider = \"custom\"\n").unwrap();
        let id = "00000000-0000-7000-8000-0000000000ad";
        let rollout = sessions.join(format!("rollout-2026-09-05T12-00-00-{id}.jsonl"));
        let rollout_before = format!(
            concat!(
                "{{\"timestamp\":\"2026-09-05T12:00:00.000Z\",\"ordinal\":0,\"type\":\"session_meta\",\"payload\":{{\"id\":\"{}\",\"model_provider\":\"codex_tools_openai_relay\",\"history_mode\":\"paginated\"}}}}\n",
                "{{\"timestamp\":\"2026-09-05T12:00:00.000Z\",\"ordinal\":1,\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_started\",\"turn_id\":\"turn-one\"}}}}\n",
                "{{\"timestamp\":\"2026-09-05T12:00:00.000Z\",\"ordinal\":2,\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"message\":\"keep\"}}}}\n"
            ),
            id
        );
        fs::write(&rollout, &rollout_before).unwrap();

        let state = home.join("state_5.sqlite");
        let database = Connection::open(&state).unwrap();
        database
            .execute_batch(&format!(
                "CREATE TABLE threads(
                     id TEXT PRIMARY KEY,
                     model_provider TEXT,
                     history_mode TEXT,
                     archived INTEGER,
                     source TEXT
                 );
                INSERT INTO threads VALUES('{id}','codex_tools_openai_relay','paginated',0,NULL);",
            ))
            .unwrap();
        drop(database);

        let history = home.join("thread_history_1.sqlite");
        let database = Connection::open(&history).unwrap();
        database
            .execute_batch(
                "CREATE TABLE thread_history_projection_state(
                     thread_id TEXT PRIMARY KEY,
                     next_rollout_byte_offset INTEGER,
                     next_rollout_ordinal INTEGER
                 );
                 CREATE TABLE thread_items(
                     thread_id TEXT,
                     rollout_ordinal INTEGER,
                     item_json TEXT
                 );
                 CREATE TABLE thread_turns(
                     thread_id TEXT,
                     rollout_ordinal INTEGER,
                     rollout_byte_offset INTEGER,
                     rollout_end_ordinal INTEGER,
                     rollout_end_byte_offset INTEGER
                 );",
            )
            .unwrap();
        drop(database);

        let app = temp.path().join("Custom/Codex.exe");
        fs::create_dir_all(app.parent().unwrap()).unwrap();
        fs::write(&app, b"desktop").unwrap();
        let store = Store::open(temp.path().join("data")).unwrap();
        store
            .settings_save_codex_app_path(Some(app.display().to_string()))
            .unwrap();

        let repair = repair_home_after_activation(&store, home, "custom".into()).await;

        assert!(
            repair
                .warnings
                .iter()
                .any(|warning| warning.contains("无法定位 Codex 内置 CLI")),
            "warnings: {:?}",
            repair.warnings
        );
        assert_eq!(fs::read_to_string(&rollout).unwrap(), rollout_before);
        for database_path in [&state, &history] {
            let database = Connection::open_with_flags(
                database_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            let integrity: String = database
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap();
            assert_eq!(integrity, "ok");
        }
        let provider: String = Connection::open(&state)
            .unwrap()
            .query_row(
                "SELECT model_provider FROM threads WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(provider, "codex_tools_openai_relay");
    }
}
