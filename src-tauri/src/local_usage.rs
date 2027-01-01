use crate::{
    models::{
        ActivationRecord, AppError, BillingMode, CostStatus, OutputSpeed, PricingMatchKind,
        PricingRule, PricingScope, PricingScopeKind, QuotaEstimate, QuotaEstimateWindowResult,
        RepriceResult, SavePricingRule, TokenBreakdown, UsageGroupBy, UsageOverview, UsageQuery,
        UsageRange, UsageRefreshResult, UsageRow, UsageSourceKind, UsageTotals, UsageTrend,
        UsageTrendPoint, UsageWarning,
    },
    official_pricing::OfficialPricingCatalog,
    pricing::{
        PricingContext, PricingOutcome, PricingRuleRecord, official_pricing_rule_name,
        parse_usd_microusd, price_for_source,
    },
    provider_sync,
    storage::{secure_directory, secure_file},
    usage_log::{
        LineResult, ParsedUsageEvent, ParserState, UsageBoundaryState, is_inter_agent_trigger_line,
        parse_line,
    },
};
use chrono::{Local, TimeZone, Timelike, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::time::Instant;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, btree_map::Entry},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use uuid::Uuid;

#[cfg(test)]
mod large_file_tests;
mod subscription;
#[cfg(test)]
mod subscription_tests;

const SCHEMA_VERSION: i64 = 10;
const OFFICIAL_IDENTITY_PROVIDER_ID: &str = "__official__";
const MISSING_IDENTITY_PROVIDER_ID: &str = "__missing_provider__";
const MAX_WARNINGS_PER_ROLLOUT: usize = 100;
const MAX_METADATA_SCAN_BYTES: usize = 4 * 1024 * 1024;
const MAX_RECORD_LINE_BYTES: usize = 8 * 1024 * 1024;
const COLLECTION_EPOCH_METADATA_KEY: &str = "usage_collection_started_at_ms";
const COLLECTION_VERSION_METADATA_KEY: &str = "usage_collection_started_version";
const COLLECTION_MODE_METADATA_KEY: &str = "usage_collection_mode";
const PARSER_VERSION_METADATA_KEY: &str = "usage_parser_version";
const PENDING_PARSER_PATHS: &str = "usage_parser_pending_paths";
const COLLECTION_MODE: &str = "after_update";
const COLLECTION_VERSION: &str = env!("CARGO_PKG_VERSION");
const PARSER_VERSION: &str = "6";
const USAGE_RETENTION_DAYS: i64 = 90;
const USAGE_RETENTION_MS: i64 = USAGE_RETENTION_DAYS * 24 * 60 * 60 * 1000;
const FREELIST_VACUUM_THRESHOLD: i64 = 1024;
const INCREMENTAL_VACUUM_LIMIT: i64 = 256;
const UPSERT_USAGE_CURSOR_SQL: &str = r#"
    INSERT INTO usage_cursors(
        rollout_id, last_path, byte_offset, next_event_ordinal,
        last_model, last_model_provider, usage_boundary_passed,
        usage_boundary_state, subagent_boundary_mode,
        file_length, file_modified_at_ms, prefix_sha256, updated_at_ms, last_cumulative_usage, speed_state
    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
    ON CONFLICT(rollout_id) DO UPDATE SET
      last_path = excluded.last_path,
      byte_offset = excluded.byte_offset,
      next_event_ordinal = excluded.next_event_ordinal,
      last_model = excluded.last_model,
      last_model_provider = excluded.last_model_provider,
      usage_boundary_passed = excluded.usage_boundary_passed,
      usage_boundary_state = excluded.usage_boundary_state,
      subagent_boundary_mode = excluded.subagent_boundary_mode,
      file_length = excluded.file_length,
      file_modified_at_ms = excluded.file_modified_at_ms,
      prefix_sha256 = excluded.prefix_sha256,
      updated_at_ms = excluded.updated_at_ms,
      last_cumulative_usage = excluded.last_cumulative_usage,
      speed_state = excluded.speed_state
"#;

struct BoundedLine {
    bytes: Vec<u8>,
    bytes_read: usize,
    complete: bool,
    truncated: bool,
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_content_bytes: usize,
    mut consume: impl FnMut(&[u8]),
) -> std::io::Result<BoundedLine> {
    // Keep enough room for a valid maximum-length line plus CRLF.
    let capacity = max_content_bytes.saturating_add(2);
    let mut bytes = Vec::new();
    let mut bytes_read = 0usize;
    let mut complete = false;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        let consumed = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |position| position + 1);
        let chunk = &available[..consumed];
        consume(chunk);
        bytes_read = bytes_read.saturating_add(consumed);
        let retained = capacity.saturating_sub(bytes.len()).min(consumed);
        bytes.extend_from_slice(&chunk[..retained]);
        complete = chunk.ends_with(b"\n");
        reader.consume(consumed);
        if complete {
            break;
        }
    }

    Ok(BoundedLine {
        bytes,
        bytes_read,
        complete,
        truncated: bytes_read > capacity,
    })
}

#[derive(Clone)]
pub(crate) struct UsageLedger {
    database_path: Arc<PathBuf>,
    refresh_lock: Arc<Mutex<()>>,
}

// Keep committed parse warnings across incremental scans. The cursor itself
// records incomplete tails, while transient read errors are retried.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct RolloutGaps {
    seen_at_ms: i64,
    warnings: Vec<UsageWarning>,
    pending_boundary: Option<UsageWarning>,
    // Only unambiguous per-event errors can be narrowed to a time and account.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scoped: Vec<i64>,
    // A line with no usable timestamp stays unscoped even after a full replay.
    #[serde(default)]
    scope_checked: bool,
    #[serde(default)]
    omitted: usize,
    // Preserve separate bursts across account switches. Only the overflow
    // beyond the range budget is approximated by its enclosing interval.
    omitted_ranges: Option<Vec<(i64, i64)>>,
}

impl RolloutGaps {
    fn needs_warning_replay(&self) -> bool {
        !self.scope_checked
            && (self.warnings.len() >= MAX_WARNINGS_PER_ROLLOUT
                || self.scoped.len() != self.warnings.len())
    }

    // Legacy scans persisted a rendered summary in the last display slot.
    // Recover exactly that suffix; an earlier parse error was never collected.
    fn legacy_warning_count(&self) -> Option<usize> {
        let count = self.warnings.len();
        let (visible, omitted) = if count < MAX_WARNINGS_PER_ROLLOUT {
            (count, self.omitted)
        } else {
            let omitted = self
                .warnings
                .last()?
                .message
                .strip_prefix("此会话另有 ")?
                .strip_suffix(" 条日志警告未显示。")?
                .parse::<usize>()
                .ok()?;
            if omitted == 0 {
                return None;
            }
            (count - 1, omitted)
        };
        // Keep the one-off queue bounded even with corrupt or very old
        // summaries. Unverifiable warnings remain unscoped.
        visible
            .checked_add(omitted)
            .filter(|&n| n > 0 && n <= MAX_WARNINGS_PER_ROLLOUT * MAX_WARNINGS_PER_ROLLOUT)
    }

    fn record(&mut self, message: String, time: Option<i64>, now: i64) {
        self.seen_at_ms = now;
        let time = time.filter(|t| (1..=now).contains(t));
        if self.warnings.len() < MAX_WARNINGS_PER_ROLLOUT - 1 {
            self.scoped.extend(time);
            self.warnings.push(UsageWarning {
                path: None,
                message,
            });
        } else {
            if self.omitted == 0 {
                self.omitted_ranges = Some(Vec::new());
            }
            if let Some(t) = time {
                if let Some(ranges) = self.omitted_ranges.as_mut() {
                    let full = ranges.len() >= MAX_WARNINGS_PER_ROLLOUT;
                    match ranges.last_mut() {
                        Some((first, last))
                            if full || (*first..=last.saturating_add(1)).contains(&t) =>
                        {
                            *first = (*first).min(t);
                            *last = (*last).max(t);
                        }
                        _ => ranges.push((t, t)),
                    }
                }
            } else {
                self.omitted_ranges = None;
            }
            self.omitted = self.omitted.saturating_add(1);
        }
    }
}

const SCAN_GAPS: &str = "unresolved_rollout_warnings";
const CURSOR_RECHECKS: &str = "usage_cursor_rechecks_v1";
const ACCOUNT_RECHECKS: &str = "cumulative_attribution_v4";
const UNCONFIRMED_DELTA: &str = "累计用量（账号未确认）";
// Earlier ledgers stored only the rendered warning text, without a kind.
const PENDING_BOUNDARY_WARNING: &str =
    "子任务日志尚未到达真实任务边界，已暂不统计继承历史 Token；后续刷新会继续处理。";

struct FileRefreshResult {
    events_added: usize,
    events_skipped: usize,
    file_skipped: bool,
    warnings: Vec<UsageWarning>,
}

#[derive(Clone, Copy)]
struct UsageScanContext<'a> {
    now_utc_ms: i64,
    collection_epoch: i64,
    activations: &'a [ActivationSnapshot],
    pricing_rules: &'a [PricingRuleRecord],
    official_catalog: Option<&'a OfficialPricingCatalog>,
    subscription_catalogs: &'a [crate::subscription_pricing::Catalog],
}

#[derive(Debug, Clone)]
struct DiscoveredRollout {
    rollout_id: String,
    logical_rollout_id: String,
    model_provider: Option<String>,
    is_subagent: bool,
    boundary_marker_required: bool,
    parent_rollout_id: Option<String>,
}

struct RepriceEvent {
    event_id: String,
    unattributed: bool,
    occurred_at_ms: i64,
    model: String,
    provider_id: Option<String>,
    account_id: Option<String>,
    usage: crate::usage_log::TokenUsage,
    usage_quality: String,
    source_kind: UsageSourceKind,
}

#[derive(Debug, Clone)]
struct StoredCursor {
    last_path: String,
    byte_offset: u64,
    next_event_ordinal: u64,
    last_model: Option<String>,
    last_model_provider: Option<String>,
    usage_boundary_passed: bool,
    usage_boundary: i64,
    subagent_boundary_mode: i64,
    file_length: u64,
    file_modified_at_ms: Option<i64>,
    prefix_sha256: Option<String>,
    last_cumulative_usage: Option<crate::usage_log::TokenUsage>,
    context: Option<CursorContext>,
}

// Keep the existing speed_state JSON readable in both directions. The
// collection cutoff belongs to this physical cursor, never to its last path.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CursorContext {
    #[serde(flatten)]
    speed: crate::usage_log::SpeedState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pre_collection_bytes: Option<u64>,
    // None is a cursor from before message timings were collected.
    #[serde(default)]
    reply: Option<crate::usage_log::ReplyState>,
}

#[derive(Debug, Clone)]
struct UsageAggregate {
    key: String,
    output_speeds: Vec<OutputSpeed>,
    model: String,
    source_kind: UsageSourceKind,
    provider_id: Option<String>,
    account_id: Option<String>,
    source_name: String,
    tokens: TokenBreakdown,
    requests: u64,
    estimated_cost_microusd: u64,
    has_estimated: bool,
    has_subscription: bool,
    has_unpriced: bool,
    has_partial: bool,
    has_unattributed: bool,
    pricing_rule_name: Option<String>,
    pricing_rule_version: Option<u64>,
}

struct QuotaEstimateAccumulator {
    window_seconds: i64,
    reset_at: i64,
    used_percent: f64,
    valid: bool,
    events: u64,
    cost_microusd: u64,
    reason: Option<String>,
}

fn scaled_quota_estimate(cost_microusd: u64, used_percent: f64) -> Option<u64> {
    let value = (cost_microusd as f64) * 100.0 / used_percent;
    (value.is_finite() && value <= u64::MAX as f64).then(|| value.round() as u64)
}

#[derive(Debug, Clone)]
struct ActivationSnapshot {
    effective_at_ms: i64,
    source_kind: UsageSourceKind,
    provider_id: Option<String>,
    account_id: Option<String>,
    #[allow(dead_code)]
    model_provider: Option<String>,
    display_name_snapshot: String,
    auth_source: Option<String>,
}

enum ActivationResolution {
    Matched(ActivationSnapshot),
    Missing,
}

#[derive(Debug, Clone)]
enum AttributionOutcome {
    Confirmed(ActivationSnapshot),
    Combined(UsageSourceKind),
    SourceOnly {
        source_kind: UsageSourceKind,
        display_name: String,
        allows_pricing: bool,
    },
    Unknown,
}

impl UsageLedger {
    pub(crate) fn open(app_data_root: &Path) -> anyhow::Result<Self> {
        fs::create_dir_all(app_data_root)?;
        secure_directory(app_data_root)?;
        let database_path = app_data_root.join("usage.sqlite3");
        let ledger = Self {
            database_path: Arc::new(database_path),
            refresh_lock: Arc::new(Mutex::new(())),
        };
        let connection = Connection::open(ledger.database_path.as_ref())?;
        // WAL can allocate the first page before the schema exists. Only a
        // genuinely empty database can opt in without rebuilding the file.
        let pages: i64 = connection.pragma_query_value(None, "page_count", |row| row.get(0))?;
        if pages == 0 {
            connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        }
        Self::configure_connection(&connection)?;
        initialize_schema(&connection)?;
        // Additive cache, derived only from existing ledger events. Old
        // versions can still use the ledger without knowing this table.
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS usage_output_samples (
               event_id TEXT PRIMARY KEY REFERENCES usage_events(event_id) ON DELETE CASCADE,
               tier TEXT NOT NULL, confirmed INTEGER NOT NULL,
               tokens INTEGER NOT NULL CHECK(tokens>0),
               duration_ms INTEGER NOT NULL CHECK(duration_ms>0)
             ) WITHOUT ROWID;",
        )?;
        secure_file(&ledger.database_path)?;
        Ok(ledger)
    }

    pub(crate) fn refresh(
        &self,
        codex_home: &Path,
        now_utc_ms: i64,
    ) -> Result<UsageRefreshResult, AppError> {
        let _guard = self
            .refresh_lock
            .lock()
            .map_err(|_| AppError::Internal("本机用量刷新锁已损坏，请重启应用。".into()))?;
        self.refresh_unlocked(codex_home, now_utc_ms)
    }

    /// 额度估算需要把本次增量扫描和紧随其后的读取固定在同一刷新锁内，
    /// 不能让其它刷新在两者之间插入新的用量事件。
    pub(crate) fn refresh_and_estimate_account_quota(
        &self,
        codex_home: &Path,
        refresh_now_utc_ms: i64,
        canonical_account_id: &str,
        windows: &[(i64, i64, f64)],
        quota_snapshot_at_ms: i64,
    ) -> Result<Vec<QuotaEstimateWindowResult>, AppError> {
        self.refresh_and_estimate_account_quota_with_after_refresh(
            codex_home,
            refresh_now_utc_ms,
            canonical_account_id,
            windows,
            quota_snapshot_at_ms,
            || {},
        )
    }

    fn refresh_and_estimate_account_quota_with_after_refresh(
        &self,
        codex_home: &Path,
        refresh_now_utc_ms: i64,
        canonical_account_id: &str,
        windows: &[(i64, i64, f64)],
        quota_snapshot_at_ms: i64,
        after_refresh: impl FnOnce(),
    ) -> Result<Vec<QuotaEstimateWindowResult>, AppError> {
        let _guard = self
            .refresh_lock
            .lock()
            .map_err(|_| AppError::Internal("本机用量刷新锁已损坏，请重启应用。".into()))?;
        self.refresh_unlocked(codex_home, refresh_now_utc_ms)?;
        after_refresh();
        self.estimate_account_quota(canonical_account_id, windows, quota_snapshot_at_ms)
    }

    fn refresh_unlocked(
        &self,
        codex_home: &Path,
        now_utc_ms: i64,
    ) -> Result<UsageRefreshResult, AppError> {
        let started = Instant::now();
        let connection = self.open_connection().map_err(AppError::from)?;
        initialize_schema(&connection).map_err(AppError::from)?;
        Self::scan_usage(connection, codex_home, now_utc_ms, started)
    }

    fn scan_usage(
        mut connection: Connection,
        codex_home: &Path,
        now_utc_ms: i64,
        started: Instant,
    ) -> Result<UsageRefreshResult, AppError> {
        let mut result = UsageRefreshResult {
            files_scanned: 0,
            files_skipped: 0,
            files_opened: 0,
            events_added: 0,
            events_skipped: 0,
            events_pruned: 0,
            partial_lines: 0,
            warnings: vec![],
            last_refreshed_at_ms: now_utc_ms,
            elapsed_ms: 0,
            retention_days: 0,
            database_compacted: false,
        };
        let mut paths = provider_sync::rollout_files(codex_home);
        paths.sort();
        paths.dedup();

        let collection_epoch = match read_collection_epoch(&connection)? {
            Some(epoch) => epoch,
            None => {
                initialize_collection_epoch(&mut connection, &paths, now_utc_ms)?;
                now_utc_ms
            }
        };

        // Take the writer lock before choosing rates. A catalog update either reprices
        // this scan after commit or supplies the rates used by the scan itself.
        let mut transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| AppError::Internal(format!("开始保存本机用量事务失败：{error}")))?;
        let activations = load_activations(&transaction)?;
        let subscription_catalogs = if activations.iter().any(subscription::official_login) {
            subscription::catalogs(&transaction)?
        } else {
            Vec::new()
        };
        let official_catalog = load_official_catalog(&transaction)?;
        let pricing_rules = load_pricing_rule_records(&transaction)?;
        let mut gaps = load_rollout_gaps(&transaction, now_utc_ms)?;
        gaps.retain(|_, gap| gap.seen_at_ms >= now_utc_ms.saturating_sub(USAGE_RETENTION_MS));
        // Scan the old cursor index once. An offline duplicate must not
        // force another full GROUP BY on every refresh.
        let saved = read_metadata(&transaction, CURSOR_RECHECKS)?;
        let mut rechecks = match &saved {
            Some(value) => serde_json::from_str(value).map_err(anyhow::Error::from)?,
            None => {
                let mut stmt = transaction.prepare(
                    "SELECT last_path FROM usage_cursors WHERE last_path<>'' GROUP BY last_path HAVING COUNT(*)>1"
                ).map_err(anyhow::Error::from)?;
                stmt.query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))
                    .map_err(anyhow::Error::from)?
                    .collect::<rusqlite::Result<BTreeSet<_>>>()
                    .map_err(anyhow::Error::from)?
            }
        };
        // Older ledgers could price a combined delta at the last login even
        // though the subscription check already rejected it. Recheck those
        // candidate logs once by physical ID, even if archived or offline.
        let saved_accounts = read_metadata(&transaction, ACCOUNT_RECHECKS)?;
        let mut pending_accounts: BTreeSet<String> = if let Some(value) = &saved_accounts {
            serde_json::from_str(value).map_err(anyhow::Error::from)?
        } else {
            let mut stmt = transaction.prepare(
                "SELECT DISTINCT e.rollout_id FROM usage_events e
                 WHERE e.event_ordinal>0 AND (e.source_kind='provider'
                     OR (e.source_kind='official' AND e.account_id IS NOT NULL))
                   AND NOT EXISTS (SELECT 1 FROM subscription_usage s WHERE s.event_id=e.event_id AND s.complete=1)",
            ).map_err(anyhow::Error::from)?;
            stmt.query_map([], |r| r.get(0))
                .map_err(anyhow::Error::from)?
                .collect::<rusqlite::Result<_>>()
                .map_err(anyhow::Error::from)?
        };
        // Older ledgers could lack times even below the display limit.
        // Re-read only those affected logs, without dropping their events.
        rechecks.extend(
            gaps.values()
                .filter(|g| g.needs_warning_replay())
                .filter_map(|g| g.warnings.first()?.path.as_ref().map(PathBuf::from)),
        );
        // Older scans used the raw log quality instead of the stored fallback
        // quality. Correct only those statuses once, without changing any prices.
        if transaction.execute(
            "INSERT OR IGNORE INTO usage_metadata(key,value) VALUES ('stored_quality_status_v1','1')", []
        ).map_err(anyhow::Error::from)? != 0 {
            transaction.execute(
                "UPDATE usage_events SET cost_status='partial'
                 WHERE usage_quality='compatible_fallback' AND model_provider IS NULL
                   AND cost_status IN ('estimated','subscription','unpriced')", []
            ).map_err(anyhow::Error::from)?;
        }
        let mut pending = pending_parser_upgrades(&transaction, &paths)?;
        let had_pending = !pending.is_empty();
        let context = UsageScanContext {
            now_utc_ms,
            collection_epoch,
            activations: &activations,
            pricing_rules: &pricing_rules,
            official_catalog: official_catalog.as_ref(),
            subscription_catalogs: &subscription_catalogs,
        };
        for path in paths {
            result.files_scanned += 1;
            let upgrading = pending.contains(&path);
            match refresh_file(
                &mut transaction,
                &path,
                context,
                upgrading,
                &mut gaps,
                &mut rechecks,
                &mut pending_accounts,
            ) {
                Ok(file_result) => {
                    pending.remove(&path);
                    result.events_added += file_result.events_added;
                    result.events_skipped += file_result.events_skipped;
                    result.files_skipped += usize::from(file_result.file_skipped);
                    result.warnings.extend(file_result.warnings);
                }
                Err(FileRefreshError::Database(error)) if upgrading => {
                    return Err(AppError::Internal(format!(
                        "升级用量解析器失败，原账本已保留（{}）：{error}",
                        path.display()
                    )));
                }
                Err(error) => {
                    result.files_skipped += 1;
                    result.warnings.push(UsageWarning {
                        path: Some(path.display().to_string()),
                        message: if upgrading {
                            format!("{error} 已保留原用量，下次刷新时重试。")
                        } else {
                            error.to_string()
                        },
                    });
                }
            }
        }
        let checked = serde_json::to_string(&pending_accounts).map_err(anyhow::Error::from)?;
        if saved_accounts.as_ref() != Some(&checked) {
            transaction
                .execute(
                    "INSERT OR REPLACE INTO usage_metadata(key,value) VALUES (?1,?2)",
                    params![ACCOUNT_RECHECKS, checked],
                )
                .map_err(anyhow::Error::from)?;
        }
        let remaining = serde_json::to_string(&rechecks).map_err(anyhow::Error::from)?;
        if saved.as_ref() != Some(&remaining) {
            transaction
                .execute(
                    "INSERT OR REPLACE INTO usage_metadata(key,value) VALUES (?1,?2)",
                    params![CURSOR_RECHECKS, remaining],
                )
                .map_err(anyhow::Error::from)?;
        }
        if !pending.is_empty() {
            let remaining = serde_json::to_string(&pending).map_err(anyhow::Error::from)?;
            transaction
                .execute(
                    "INSERT INTO usage_metadata(key,value) VALUES (?1,?2)
                ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE value <> excluded.value",
                    params![PENDING_PARSER_PATHS, remaining],
                )
                .map_err(anyhow::Error::from)?;
        } else if had_pending {
            transaction
                .execute(
                    "DELETE FROM usage_metadata WHERE key=?1",
                    [PENDING_PARSER_PATHS],
                )
                .map_err(anyhow::Error::from)?;
        }
        transaction
            .execute(
                "INSERT INTO usage_metadata(key,value) VALUES (?1,?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE value <> excluded.value",
                params![
                    SCAN_GAPS,
                    serde_json::to_string(&gaps).map_err(anyhow::Error::from)?
                ],
            )
            .map_err(anyhow::Error::from)?;
        for gap in gaps.into_values() {
            let omitted = (gap.omitted > 0).then(|| UsageWarning {
                path: gap.warnings.first().and_then(|w| w.path.clone()),
                message: format!("此会话另有 {} 条日志警告未显示。", gap.omitted),
            });
            result.warnings.extend(gap.warnings);
            result.warnings.extend(omitted);
            result.warnings.extend(gap.pending_boundary);
        }
        // Count committed tails even if a file is unchanged or temporarily unavailable.
        result.partial_lines = transaction.query_row(
            "SELECT COUNT(*) FROM usage_cursors WHERE byte_offset < file_length AND last_path<>'' AND updated_at_ms >= ?1",
            [now_utc_ms.saturating_sub(USAGE_RETENTION_MS)], |row| row.get(0)
        ).map_err(anyhow::Error::from)?;

        result.files_opened = result.files_scanned.saturating_sub(result.files_skipped);
        result.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let mut persisted_warnings = result.warnings.clone();
        if result.partial_lines > 0 {
            persisted_warnings.push(UsageWarning {
                path: None,
                message: format!(
                    "有 {} 条日志行尚未写完，将在下一次刷新时继续读取。",
                    result.partial_lines
                ),
            });
        }
        transaction
            .execute(
                "INSERT INTO usage_metadata(key, value) VALUES ('last_refresh_warnings', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![
                    serde_json::to_string(&persisted_warnings)
                        .map_err(|error| AppError::Internal(error.to_string()))?
                ],
            )
            .map_err(|error| AppError::Internal(format!("保存用量扫描警告失败：{error}")))?;
        transaction
            .execute(
                "INSERT INTO usage_metadata(key, value) VALUES ('last_refreshed_at_ms', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![now_utc_ms.to_string()],
            )
            .map_err(|error| AppError::Internal(format!("保存本机用量刷新时间失败：{error}")))?;
        transaction
            .execute(
                "INSERT INTO usage_metadata(key, value) VALUES ('last_refresh_warning_count', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![
                    result
                        .warnings
                        .len()
                        .saturating_add(result.partial_lines)
                        .to_string()
                ],
            )
            .map_err(|error| AppError::Internal(format!("保存本机用量刷新告警失败：{error}")))?;
        transaction
            .commit()
            .map_err(|error| AppError::Internal(format!("提交本机用量事务失败：{error}")))?;

        // 成功扫描后清理超过保留期的明细。保留游标，旧日志不会被重新导入；
        // 即使清理 90 天前的数据，也不会删除任何 Codex 原始会话。
        result.retention_days = USAGE_RETENTION_DAYS;
        let cutoff_ms = now_utc_ms.saturating_sub(USAGE_RETENTION_MS);
        result.events_pruned = connection
            .execute(
                "DELETE FROM usage_events WHERE occurred_at_ms < ?1",
                params![cutoff_ms],
            )
            .map_err(|error| AppError::Internal(format!("清理过期本机用量失败：{error}")))?;

        // Existing NONE/FULL ledgers keep their mode. Never rebuild them during a scan.
        let mode: i64 = connection
            .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
            .map_err(|error| AppError::Internal(format!("读取本机用量回收模式失败：{error}")))?;
        if mode != 2 {
            return Ok(result);
        }
        let freelist_before: i64 = connection
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .map_err(|error| AppError::Internal(format!("读取本机用量空闲页失败：{error}")))?;
        if freelist_before > FREELIST_VACUUM_THRESHOLD {
            // SQLite yields once per reclaimed page. Drive the statement to
            // completion instead of stopping at the first result.
            connection
                .pragma(None, "incremental_vacuum", INCREMENTAL_VACUUM_LIMIT, |_| {
                    Ok(())
                })
                .map_err(|error| AppError::Internal(format!("本机用量增量压缩失败：{error}")))?;
            let freelist_after: i64 = connection
                .query_row("PRAGMA freelist_count", [], |row| row.get(0))
                .map_err(|error| AppError::Internal(format!("读取本机用量空闲页失败：{error}")))?;
            result.database_compacted = freelist_after < freelist_before;
        }

        Ok(result)
    }

    pub(crate) fn query(&self, query: UsageQuery) -> Result<UsageOverview, AppError> {
        query.range.validate()?;
        // WAL writers can commit during a refresh. Totals, tier rows and
        // timestamps must all describe one consistent ledger snapshot.
        let mut db = self.open_read_connection()?;
        let connection = db.transaction().map_err(anyhow::Error::from)?;

        let collection_epoch = read_collection_epoch(&connection)?;
        let effective_start = collection_epoch
            .map(|epoch| query.range.start_at_ms.max(epoch))
            .unwrap_or(query.range.end_at_ms);
        let (aggregates, totals) = query_aggregates(
            &connection,
            effective_start,
            query.range.end_at_ms,
            query.group_by,
        )?;
        let models = query_models(&connection, effective_start, query.range.end_at_ms)?;
        // 趋势与 totals 共用同一套口径；SQL 按本机自然日/小时分桶聚合，
        // 不再把范围内全部事件载入 Rust。
        let hourly_trend = range_is_single_local_day(&query.range);
        let mut trend_points = query_trend_points(
            &connection,
            effective_start,
            query.range.end_at_ms,
            hourly_trend,
        )?;
        if hourly_trend {
            ensure_hourly_points(&mut trend_points, &query.range);
        }

        let last_refreshed_at_ms = connection
            .query_row(
                "SELECT value FROM usage_metadata WHERE key = 'last_refreshed_at_ms'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| AppError::Internal(format!("读取本机用量刷新时间失败：{error}")))?
            .and_then(|value| value.parse::<i64>().ok());
        let collection_started_version =
            read_metadata(&connection, COLLECTION_VERSION_METADATA_KEY)?;
        let warnings = read_metadata(&connection, "last_refresh_warnings")?
            .map(|value| {
                serde_json::from_str(&value)
                    .map_err(|error| AppError::Internal(format!("读取用量扫描警告失败：{error}")))
            })
            .transpose()?
            .unwrap_or_default();

        let rows = aggregates
            .into_values()
            .map(|aggregate| {
                let cost_status = aggregate_cost_status(&aggregate);
                UsageRow {
                    key: aggregate.key,
                    output_speeds: aggregate.output_speeds,
                    model: aggregate.model,
                    source_kind: aggregate.source_kind,
                    provider_id: aggregate.provider_id,
                    account_id: aggregate.account_id,
                    source_name: aggregate.source_name,
                    tokens: aggregate.tokens,
                    requests: aggregate.requests,
                    estimated_cost_microusd: (aggregate.has_estimated
                        || aggregate.estimated_cost_microusd > 0)
                        .then_some(aggregate.estimated_cost_microusd),
                    cost_status,
                    pricing_rule_name: aggregate.pricing_rule_name,
                    pricing_rule_version: aggregate.pricing_rule_version,
                }
            })
            .collect();

        let (subscription_rows, subscription_pricing_warning) =
            subscription::rows_and_warning(&connection, effective_start, query.range.end_at_ms)?;
        Ok(UsageOverview {
            subscription_rows,
            subscription_pricing_warning,
            range: query.range,
            totals,
            rows,
            models,
            last_refreshed_at_ms,
            collection_started_at_ms: collection_epoch,
            collection_started_version,
            warnings,
            trend_points: trend_points.into_values().collect(),
        })
    }

    /// 单次读取目标账号最早额度窗口到额度快照时刻的已归属事件，再对每个窗口聚合。
    /// 此处绝不触发日志刷新、额度请求或价格网络刷新。
    pub(crate) fn estimate_account_quota(
        &self,
        canonical_account_id: &str,
        windows: &[(i64, i64, f64)],
        quota_snapshot_at_ms: i64,
    ) -> Result<Vec<QuotaEstimateWindowResult>, AppError> {
        if windows.is_empty() {
            return Ok(vec![]);
        }
        let mut db = self.open_read_connection().map_err(AppError::from)?;
        let connection = db.transaction().map_err(anyhow::Error::from)?;
        let collection_epoch = read_collection_epoch(&connection)?;
        let warning_count = read_metadata(&connection, "last_refresh_warning_count")?
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let warning_times = if warning_count == 0 {
            Some(Vec::new())
        } else {
            scoped_warning_times(&connection, canonical_account_id, warning_count)?
        };
        let earliest_start = windows
            .iter()
            .map(|(seconds, reset_at, _)| {
                reset_at
                    .saturating_mul(1_000)
                    .saturating_sub(seconds.saturating_mul(1_000))
            })
            .min()
            .unwrap_or(quota_snapshot_at_ms);
        let latest_end = windows
            .iter()
            .map(|(_, reset_at, _)| reset_at.saturating_mul(1_000).min(quota_snapshot_at_ms))
            .max()
            .unwrap_or(quota_snapshot_at_ms);
        let mut states = windows
            .iter()
            .map(
                |(window_seconds, reset_at, used_percent)| QuotaEstimateAccumulator {
                    window_seconds: *window_seconds,
                    reset_at: *reset_at,
                    used_percent: *used_percent,
                    valid: true,
                    events: 0,
                    cost_microusd: 0,
                    reason: None,
                },
            )
            .collect::<Vec<_>>();

        let mut statement = connection
            .prepare(
                "WITH pending AS (
                   SELECT value FROM json_each((SELECT value FROM usage_metadata WHERE key=?3))
                 ), identity_map AS (
                   SELECT source_kind, provider_id, local_account_id, canonical_account_id
                   FROM (
                     SELECT source_kind, provider_id, local_account_id, canonical_account_id,
                            ROW_NUMBER() OVER (
                              PARTITION BY source_kind, provider_id, local_account_id
                              ORDER BY created_at_ms DESC, rowid DESC
                            ) AS identity_rank
                     FROM account_identity_aliases
                   )
                   WHERE identity_rank = 1
                 )
                 SELECT usage_events.occurred_at_ms, usage_events.cost_status,
                        CASE WHEN usage_events.usage_quality = 'complete'
                             AND (usage_events.event_ordinal=0
                                  OR usage_events.rollout_id NOT IN (SELECT value FROM pending)
                                  OR EXISTS(SELECT 1 FROM subscription_usage s WHERE s.event_id=usage_events.event_id AND s.complete=1))
                             THEN usage_events.estimated_cost_microusd END,
                        CASE WHEN usage_events.source_kind='official' THEN identity_map.canonical_account_id END
                   FROM usage_events
              LEFT JOIN identity_map
                     ON identity_map.source_kind = usage_events.source_kind
                    AND identity_map.provider_id = CASE
                      WHEN usage_events.source_kind = 'official' THEN '__official__'
                      WHEN TRIM(COALESCE(usage_events.provider_id, '')) = '' THEN '__missing_provider__'
                      ELSE TRIM(usage_events.provider_id)
                    END
                    AND identity_map.local_account_id = usage_events.account_id
                  WHERE usage_events.occurred_at_ms >= ?1
                    AND usage_events.occurred_at_ms < ?2
                     AND (usage_events.source_kind = 'official'
                          OR (usage_events.source_kind='unattributed' AND usage_events.source_name=?4)
                          OR (usage_events.source_kind='provider' AND usage_events.event_ordinal>0
                              AND usage_events.rollout_id IN (SELECT value FROM pending)))
               ORDER BY usage_events.occurred_at_ms, usage_events.event_ordinal",
            )
            .map_err(|error| AppError::Internal(format!("读取额度估算用量失败：{error}")))?;
        let rows = statement
            .query_map(
                params![
                    earliest_start,
                    latest_end,
                    ACCOUNT_RECHECKS,
                    UNCONFIRMED_DELTA
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .map_err(|error| AppError::Internal(format!("读取额度估算用量失败：{error}")))?;
        for row in rows {
            let (occurred_at_ms, cost_status, cost_microusd, event_canonical_account_id) =
                row.map_err(|error| AppError::Internal(format!("读取额度估算用量失败：{error}")))?;
            for state in &mut states {
                let start = state
                    .reset_at
                    .saturating_mul(1_000)
                    .saturating_sub(state.window_seconds.saturating_mul(1_000));
                let end = state
                    .reset_at
                    .saturating_mul(1_000)
                    .min(quota_snapshot_at_ms);
                if occurred_at_ms < start || occurred_at_ms >= end {
                    continue;
                }
                match event_canonical_account_id.as_deref() {
                    Some(account_id) if account_id == canonical_account_id => {}
                    Some(_) => continue,
                    None => {
                        state.valid = false;
                        state.reason =
                            Some("窗口内存在无法确认账号归属的官方本机用量，无法安全估算。".into());
                        continue;
                    }
                }
                state.events = state.events.saturating_add(1);
                if cost_status != "estimated" || cost_microusd.is_none() {
                    state.valid = false;
                    state.reason =
                        Some("窗口内存在未完整定价、订阅、部分或未归属的本机用量。".into());
                    continue;
                }
                state.cost_microusd = state
                    .cost_microusd
                    .saturating_add(cost_microusd.unwrap_or_default().max(0) as u64);
            }
        }

        Ok(states
            .into_iter()
            .map(|state| {
                let start = state
                    .reset_at
                    .saturating_mul(1_000)
                    .saturating_sub(state.window_seconds.saturating_mul(1_000));
                let reason = if state.used_percent < 10.0 {
                    Some("额度已用比例低于 10%，样本不足，暂不估算。".into())
                } else if warning_times.as_ref().is_none_or(|times| {
                    let end = state
                        .reset_at
                        .saturating_mul(1_000)
                        .min(quota_snapshot_at_ms);
                    times
                        .iter()
                        .any(|&(first, last)| first < end && last >= start)
                }) {
                    Some("最近一次本机用量刷新或解析有告警，请刷新并确认用量完整后再估算。".into())
                } else if collection_epoch.is_none_or(|epoch| epoch > start) {
                    Some("本机用量采集起点晚于该额度窗口起点，无法完整估算。".into())
                } else if !state.valid {
                    state.reason
                } else if state.events == 0 {
                    Some("该额度窗口内没有可用于估算的本机用量。".into())
                } else {
                    None
                };
                let estimated_total_microusd = if reason.is_none() {
                    let Some(value) =
                        scaled_quota_estimate(state.cost_microusd, state.used_percent)
                    else {
                        return QuotaEstimateWindowResult {
                            window_seconds: state.window_seconds,
                            reset_at: state.reset_at,
                            success: false,
                            estimate: None,
                            reason: Some("估算金额超出可安全表示的范围。".into()),
                        };
                    };
                    value
                } else {
                    0
                };
                match reason {
                    Some(reason) => QuotaEstimateWindowResult {
                        window_seconds: state.window_seconds,
                        reset_at: state.reset_at,
                        success: false,
                        estimate: None,
                        reason: Some(reason),
                    },
                    None => QuotaEstimateWindowResult {
                        window_seconds: state.window_seconds,
                        reset_at: state.reset_at,
                        success: true,
                        estimate: Some(QuotaEstimate {
                            window_seconds: state.window_seconds,
                            reset_at: state.reset_at,
                            estimated_total_microusd,
                            estimated_at: quota_snapshot_at_ms / 1_000,
                            calculation_version:
                                crate::models::CURRENT_QUOTA_ESTIMATE_CALCULATION_VERSION,
                        }),
                        reason: None,
                    },
                }
            })
            .collect())
    }

    /// 按本机自然日或小时聚合用量事件，返回趋势序列（受统计周期起点约束）。
    pub(crate) fn trend(&self, range: UsageRange) -> Result<UsageTrend, AppError> {
        range.validate()?;
        let connection = self.open_read_connection().map_err(AppError::from)?;

        let collection_epoch = read_collection_epoch(&connection)?;
        let effective_start = collection_epoch
            .map(|epoch| range.start_at_ms.max(epoch))
            .unwrap_or(range.end_at_ms);
        let mut statement = connection
            .prepare(
                "SELECT occurred_at_ms, source_kind,
                        input_tokens, cached_input_tokens, cache_write_input_tokens,
                        output_tokens, reasoning_output_tokens, total_tokens,
                        cost_status, estimated_cost_microusd
                 FROM usage_events
                WHERE occurred_at_ms >= ?1 AND occurred_at_ms < ?2
                 ORDER BY occurred_at_ms, event_ordinal",
            )
            .map_err(|error| AppError::Internal(format!("读取本机用量趋势失败：{error}")))?;

        let rows = statement
            .query_map(params![effective_start, range.end_at_ms], |row| {
                let tokens = TokenBreakdown {
                    input_tokens: i64_to_u64(row.get(2)?)?,
                    cached_input_tokens: i64_to_u64(row.get(3)?)?,
                    cache_write_input_tokens: i64_to_u64(row.get(4)?)?,
                    output_tokens: i64_to_u64(row.get(5)?)?,
                    reasoning_output_tokens: i64_to_u64(row.get(6)?)?,
                    total_tokens: i64_to_u64(row.get(7)?)?,
                };
                Ok(DbTrendRow {
                    occurred_at_ms: row.get(0)?,
                    source_kind: parse_source_kind(&row.get::<_, String>(1)?),
                    tokens,
                    cost_status: parse_cost_status(&row.get::<_, String>(8)?),
                    estimated_cost_microusd: row
                        .get::<_, Option<i64>>(9)?
                        .map(i64_to_u64)
                        .transpose()?,
                })
            })
            .map_err(|error| AppError::Internal(format!("读取本机用量趋势失败：{error}")))?;

        let mut points = BTreeMap::<i64, UsageTrendPoint>::new();
        let hourly_trend = range_is_single_local_day(&range);
        for row in rows {
            let row =
                row.map_err(|error| AppError::Internal(format!("读取本机用量趋势失败：{error}")))?;
            accumulate_trend_point(
                &mut points,
                row.occurred_at_ms,
                &row.tokens,
                row.cost_status,
                row.estimated_cost_microusd,
                row.source_kind,
                hourly_trend,
            );
        }
        Ok(UsageTrend {
            range,
            points: points.into_values().collect(),
        })
    }

    pub(crate) fn begin_activation(
        &self,
        activation: &ActivationRecord,
    ) -> Result<String, AppError> {
        validate_activation(activation)?;
        let connection = self.open_connection().map_err(AppError::from)?;
        initialize_schema(&connection).map_err(AppError::from)?;
        let id = Uuid::new_v4().to_string();
        insert_activation_row(&connection, &id, activation, "pending")?;
        Ok(id)
    }

    pub(crate) fn sync_official_account_identities(
        &self,
        accounts: &[(String, String)],
    ) -> Result<(), AppError> {
        let connection = self.open_connection().map_err(AppError::from)?;
        initialize_schema(&connection).map_err(AppError::from)?;
        let now = Utc::now().timestamp_millis();
        let mut aliases = BTreeSet::new();
        for (local_account_id, canonical_account_id) in accounts {
            if local_account_id.trim().is_empty() || canonical_account_id.trim().is_empty() {
                continue;
            }
            aliases.insert((local_account_id.trim(), canonical_account_id.trim()));
            // 使用规范身份写入的激活记录同样是已确认归属，不能因没有内部 UUID 别名而被误判。
            aliases.insert((canonical_account_id.trim(), canonical_account_id.trim()));
        }
        for (local_account_id, canonical_account_id) in aliases {
            connection
                .execute(
                    "INSERT INTO account_identity_aliases(
                        source_kind, provider_id, local_account_id,
                        canonical_account_id, identity_source, created_at_ms
                     ) VALUES ('official', ?1, ?2, ?3, 'official_external_id', ?4)
                     ON CONFLICT(source_kind, provider_id, local_account_id) DO UPDATE SET
                        canonical_account_id = excluded.canonical_account_id,
                        identity_source = excluded.identity_source,
                        created_at_ms = excluded.created_at_ms
                     WHERE account_identity_aliases.canonical_account_id IS NOT excluded.canonical_account_id
                        OR account_identity_aliases.identity_source IS NOT excluded.identity_source",
                    params![
                        OFFICIAL_IDENTITY_PROVIDER_ID,
                        local_account_id,
                        canonical_account_id,
                        now
                    ],
                )
                .map_err(|error| AppError::Internal(format!("保存账号归一化映射失败：{error}")))?;
        }
        Ok(())
    }

    pub(crate) fn confirm_activation(&self, id: &str) -> Result<(), AppError> {
        let connection = self.open_connection().map_err(AppError::from)?;
        initialize_schema(&connection).map_err(AppError::from)?;
        update_activation_status(&connection, id, "confirmed")
    }

    pub(crate) fn cancel_activation(&self, id: &str) -> Result<(), AppError> {
        let connection = self.open_connection().map_err(AppError::from)?;
        initialize_schema(&connection).map_err(AppError::from)?;
        update_activation_status(&connection, id, "cancelled")
    }

    pub(crate) fn record_activation(&self, activation: ActivationRecord) -> Result<(), AppError> {
        validate_activation(&activation)?;
        let connection = self.open_connection().map_err(AppError::from)?;
        initialize_schema(&connection).map_err(AppError::from)?;
        let duplicate = connection
            .query_row(
                "SELECT source_kind, provider_id, account_id, model_provider,
                        display_name_snapshot, auth_source
                 FROM activation_history
                 WHERE status = 'confirmed'
                 ORDER BY effective_at_ms DESC, created_at_ms DESC
                 LIMIT 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| AppError::Internal(format!("检查账号激活记录失败：{error}")))?;
        let duplicate = duplicate.is_some_and(
            |(source_kind, provider_id, account_id, model_provider, display_name, auth_source)| {
                source_kind == source_kind_text(activation.source_kind)
                    && provider_id == activation.provider_id
                    && account_id == activation.account_id
                    && model_provider == activation.model_provider
                    && display_name == activation.display_name_snapshot.trim()
                    && auth_source == activation.auth_source
            },
        );
        if duplicate {
            return Ok(());
        }
        let id = Uuid::new_v4().to_string();
        insert_activation_row(&connection, &id, &activation, "confirmed")
    }

    pub(crate) fn usage_list_pricing_rules(
        &self,
        scope: Option<PricingScope>,
    ) -> Result<Vec<PricingRule>, AppError> {
        let connection = self.open_read_connection().map_err(AppError::from)?;
        let rules = load_pricing_rule_dtos(&connection)?;
        Ok(rules
            .into_iter()
            .filter(|rule| {
                rule.active
                    && scope.as_ref().is_none_or(|scope| {
                        rule.scope_kind == scope.scope_kind
                            && rule.provider_id == scope.provider_id
                            && rule.account_id == scope.account_id
                    })
            })
            .collect())
    }

    pub(crate) fn official_pricing_catalog(
        &self,
    ) -> Result<Option<OfficialPricingCatalog>, AppError> {
        let connection = self.open_read_connection().map_err(AppError::from)?;
        load_official_catalog(&connection).map_err(AppError::from)
    }

    pub(crate) fn sync_official_pricing_catalog(
        &self,
        incoming: Option<OfficialPricingCatalog>,
        now_utc_ms: i64,
    ) -> Result<(Option<OfficialPricingCatalog>, bool), AppError> {
        let mut connection = self.open_connection().map_err(AppError::from)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(anyhow::Error::from)?;
        Self::sync_pricing_transaction(tx, incoming, now_utc_ms)
    }

    fn sync_pricing_transaction(
        tx: rusqlite::Transaction<'_>,
        incoming: Option<OfficialPricingCatalog>,
        now_utc_ms: i64,
    ) -> Result<(Option<OfficialPricingCatalog>, bool), AppError> {
        let mut active = load_official_catalog(&tx)?;
        let mut changed_rates = false;
        if let Some(mut catalog) = incoming {
            if let Some(version) = tx
                .query_row(
                    "SELECT version FROM official_pricing_catalogs WHERE content_sha256 = ?1",
                    [&catalog.content_sha256],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(anyhow::Error::from)?
            {
                catalog.version = version;
            }
            changed_rates = active
                .as_ref()
                .is_none_or(|old| old.version != catalog.version || old.models != catalog.models);
            tx.execute(
                "UPDATE official_pricing_catalogs SET active = 0 WHERE active = 1 AND version <> ?1",
                [catalog.version],
            ).map_err(anyhow::Error::from)?;
            tx.execute(
                "INSERT INTO official_pricing_catalogs(
                    version, content_sha256, source_url, etag, last_modified, fetched_at_ms, normalized_json, active)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)
                 ON CONFLICT(content_sha256) DO UPDATE SET etag=excluded.etag, last_modified=excluded.last_modified,
                    fetched_at_ms=excluded.fetched_at_ms, normalized_json=excluded.normalized_json, active=1",
                params![catalog.version, catalog.content_sha256, catalog.source_url, catalog.etag, catalog.last_modified,
                    catalog.fetched_at_ms, serde_json::to_string(&catalog).map_err(anyhow::Error::from)?],
            ).map_err(anyhow::Error::from)?;
            tx.execute(
                "DELETE FROM official_pricing_catalogs WHERE active = 0 AND version NOT IN (
                    SELECT version FROM official_pricing_catalogs ORDER BY active DESC, fetched_at_ms DESC LIMIT 3)",
                [],
            )
                .map_err(anyhow::Error::from)?;
            active = Some(catalog);
        }
        let mut usage_repriced = false;
        if let Some(catalog) = active.as_ref() {
            let applied = read_metadata(&tx, "official_pricing_repriced_version")?;
            // v2 stopped at the fetch timestamp even if a scan committed later
            // events before this transaction acquired the writer lock.
            let version = format!("3:{}", catalog.version);
            if changed_rates || applied.as_deref() != Some(version.as_str()) {
                let start = read_collection_epoch(&tx)?.unwrap_or(now_utc_ms);
                // Local API rules may have been retired outside the user's
                // selected repricing range. Catalog sync must not replay them.
                usage_repriced = Self::reprice_in_transaction(
                    &tx,
                    start,
                    i64::MAX,
                    Some(catalog),
                    Some(UsageSourceKind::Official),
                )?
                .events_repriced
                    > 0;
                tx.execute("INSERT INTO usage_metadata(key,value) VALUES ('official_pricing_repriced_version',?1)
                    ON CONFLICT(key) DO UPDATE SET value=excluded.value", [version]).map_err(anyhow::Error::from)?;
            }
        }
        tx.commit().map_err(anyhow::Error::from)?;
        Ok((active, usage_repriced))
    }

    pub(crate) fn usage_save_pricing_rule(
        &self,
        input: SavePricingRule,
    ) -> Result<PricingRule, AppError> {
        let now = Utc::now().timestamp_millis();
        let (mut input, mut internal) = normalize_pricing_input(input, now)?;
        let mut connection = self.open_connection().map_err(AppError::from)?;
        initialize_schema(&connection).map_err(AppError::from)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| AppError::Internal(format!("开始保存美元价格规则失败：{error}")))?;
        // A new active version may have arrived after the editor rendered its comparison.
        let (version, conflicts): (i64, i64) = transaction.query_row(
"SELECT COALESCE(MAX(version), 0) + 1, COUNT(CASE WHEN active=1 AND id<>?6 THEN 1 END) FROM pricing_rules
                 WHERE scope_kind = ?1 AND provider_id IS ?2 AND account_id IS ?3
                   AND model_pattern = ?4 AND match_kind = ?5",
                params![
                    pricing_scope_text(internal.scope_kind),
                    internal.provider_id,
                    internal.account_id,
                    internal.model_pattern,
pricing_match_text(internal.match_kind),
                input.id.trim(),
            ],
|row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| AppError::Internal(format!("读取美元价格规则版本失败：{error}")))?;
        let changed = || AppError::InvalidConfig("价格规则已变化，请刷新后重新确认。".into());
        if conflicts > 0 {
            return Err(changed());
        }
        if !input.id.trim().is_empty() {
            let retired = transaction
                .execute(
                    "UPDATE pricing_rules SET active=0, updated_at_ms=?1 WHERE id=?2 AND active=1",
                    params![now, input.id.trim()],
                )
                .map_err(|error| AppError::Internal(format!("停用旧美元价格规则失败：{error}")))?;
            if retired != 1 {
                return Err(changed());
            }
        }
        internal.id = Uuid::new_v4().to_string();
        internal.version = version;
        internal.active = true;
        transaction
            .execute(
                "INSERT INTO pricing_rules(
                    id, version, active, scope_kind, provider_id, account_id,
                    model_pattern, match_kind, billing_mode,
                    input_microusd_per_million, cached_read_microusd_per_million,
                    cache_write_microusd_per_million, output_microusd_per_million,
                    request_fee_microusd, cache_write_included_in_input,
                    effective_from_ms, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, ?7, ?8,
                           ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    internal.id,
                    internal.version,
                    pricing_scope_text(internal.scope_kind),
                    internal.provider_id,
                    internal.account_id,
                    internal.model_pattern,
                    pricing_match_text(internal.match_kind),
                    billing_mode_text(internal.billing_mode),
                    internal.input_microusd_per_million,
                    internal.cached_read_microusd_per_million,
                    internal.cache_write_microusd_per_million,
                    internal.output_microusd_per_million,
                    internal.request_fee_microusd,
                    if internal.cache_write_included_in_input {
                        1
                    } else {
                        0
                    },
                    internal.effective_from_ms,
                    now,
                    now,
                ],
            )
            .map_err(|error| AppError::Internal(format!("保存美元价格规则失败：{error}")))?;
        transaction
            .commit()
            .map_err(|error| AppError::Internal(format!("提交美元价格规则失败：{error}")))?;
        input.id = internal.id.clone();
        input.version = u64::try_from(internal.version).unwrap_or_default();
        input.active = true;
        input.created_at_ms = now;
        input.updated_at_ms = now;
        Ok(input)
    }

    pub(crate) fn usage_delete_pricing_rule(&self, id: &str) -> Result<(), AppError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(AppError::InvalidConfig("美元价格规则 ID 不能为空。".into()));
        }
        let connection = self.open_connection().map_err(AppError::from)?;
        initialize_schema(&connection).map_err(AppError::from)?;
        let changed = connection
            .execute(
                "UPDATE pricing_rules SET active = 0, updated_at_ms = ?1 WHERE id = ?2 AND active = 1",
                params![Utc::now().timestamp_millis(), id],
            )
            .map_err(|error| AppError::Internal(format!("停用美元价格规则失败：{error}")))?;
        if changed == 0 {
            return Err(AppError::InvalidConfig(
                "美元价格规则不存在或已经停用。".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn reprice(&self, range: UsageRange) -> Result<RepriceResult, AppError> {
        range.validate()?;
        let mut connection = self.open_connection().map_err(AppError::from)?;
        initialize_schema(&connection).map_err(AppError::from)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(anyhow::Error::from)?;
        let collection_epoch = read_collection_epoch(&transaction)?;
        let effective_start = collection_epoch
            .map(|epoch| range.start_at_ms.max(epoch))
            .unwrap_or(range.end_at_ms);
        let catalog = load_official_catalog(&transaction)?;
        let result = Self::reprice_in_transaction(
            &transaction,
            effective_start,
            range.end_at_ms,
            catalog.as_ref(),
            None,
        )?;
        let catalogs = subscription::catalogs(&transaction)?;
        subscription::reprice(&transaction, effective_start, range.end_at_ms, &catalogs)
            .map_err(anyhow::Error::from)?;
        transaction.commit().map_err(anyhow::Error::from)?;
        Ok(result)
    }

    fn reprice_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        effective_start: i64,
        end: i64,
        official_catalog: Option<&OfficialPricingCatalog>,
        source_filter: Option<UsageSourceKind>,
    ) -> Result<RepriceResult, AppError> {
        let rules = if source_filter == Some(UsageSourceKind::Official) {
            Vec::new()
        } else {
            load_pricing_rule_records(transaction)?
        };
        let rule_labels = pricing_rule_labels(&rules);
        // The label index has no versions. Only a matched, unpriced event
        // needs this lookup, and the rules are fixed for this transaction.
        let unpriced_versions = std::cell::LazyCell::new(|| {
            rules
                .iter()
                .map(|rule| (rule.id.as_str(), rule.version))
                .collect::<HashMap<_, _>>()
        });
        let mut statement = transaction
            .prepare(
                "SELECT event_id, occurred_at_ms, model, provider_id, account_id,
                        input_tokens, cached_input_tokens, cache_write_input_tokens,
                        output_tokens, reasoning_output_tokens, total_tokens,
                        usage_quality, source_kind, cost_status='unattributed'
                 FROM usage_events
                 WHERE occurred_at_ms >= ?1 AND occurred_at_ms < ?2
                   AND (?3 IS NULL OR source_kind = ?3)",
            )
            .map_err(|error| AppError::Internal(format!("读取待重算用量失败：{error}")))?;
        let source = source_filter.map(source_kind_text);
        let events = statement
            .query_map(params![effective_start, end, source], |row| {
                Ok(RepriceEvent {
                    event_id: row.get(0)?,
                    occurred_at_ms: row.get(1)?,
                    model: row.get(2)?,
                    provider_id: row.get(3)?,
                    account_id: row.get(4)?,
                    usage: crate::usage_log::TokenUsage {
                        input_tokens: i64_to_u64(row.get(5)?)?,
                        cached_input_tokens: i64_to_u64(row.get(6)?)?,
                        cache_write_input_tokens: i64_to_u64(row.get(7)?)?,
                        output_tokens: i64_to_u64(row.get(8)?)?,
                        reasoning_output_tokens: i64_to_u64(row.get(9)?)?,
                        total_tokens: i64_to_u64(row.get(10)?)?,
                    },
                    usage_quality: row.get(11)?,
                    source_kind: parse_source_kind(&row.get::<_, String>(12)?),
                    unattributed: row.get(13)?,
                })
            })
            .map_err(|error| AppError::Internal(format!("读取待重算用量失败：{error}")))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| AppError::Internal(format!("读取待重算用量失败：{error}")))?;
        drop(statement);
        let mut result = RepriceResult {
            events_repriced: 0,
            estimated_cost_microusd: 0,
            unpriced_events: 0,
        };
        for event in events {
            if event.source_kind == UsageSourceKind::Unattributed
                || (event.source_kind == UsageSourceKind::Official
                    && event.unattributed
                    && event.account_id.is_none())
                || (event.source_kind == UsageSourceKind::Provider
                    && event.provider_id.is_none()
                    && event.account_id.is_none())
            {
                transaction
                    .execute(
                        "UPDATE usage_events SET cost_status = 'unattributed',
                                estimated_cost_microusd = NULL,
                                pricing_rule_id = NULL, pricing_rule_version = NULL,
                                pricing_rule_name = NULL WHERE event_id = ?1",
                        params![event.event_id],
                    )
                    .map_err(|error| AppError::Internal(format!("更新未归属用量失败：{error}")))?;
                result.events_repriced += 1;
                continue;
            }
            let outcome = price_for_source(
                event.source_kind,
                &rules,
                official_catalog,
                &event.usage,
                &PricingContext {
                    model: &event.model,
                    provider_id: event.provider_id.as_deref(),
                    account_id: event.account_id.as_deref(),
                    effective_at_ms: event.occurred_at_ms,
                },
            );
            let status = event_cost_status(&event.usage_quality, Some(&outcome));
            let (rule_id, version, cost, is_unpriced) = match outcome {
                PricingOutcome::Estimated {
                    cost_microusd,
                    rule_id,
                    version,
                } => (Some(rule_id), Some(version), Some(cost_microusd), false),
                PricingOutcome::Subscription { rule_id, version } => {
                    (Some(rule_id), Some(version), None, false)
                }
                PricingOutcome::Unpriced { rule_id, .. } => {
                    let version = rule_id
                        .as_deref()
                        .and_then(|id| unpriced_versions.get(id).copied());
                    (rule_id, version, None, true)
                }
            };
            let rule_name = pricing_rule_label_from(rule_id.as_deref(), &rule_labels);
            transaction
                .execute(
                    "UPDATE usage_events SET cost_status = ?1,
                            estimated_cost_microusd = ?2,
                            pricing_rule_id = ?3, pricing_rule_version = ?4,
                            pricing_rule_name = ?5 WHERE event_id = ?6",
                    params![status, cost, rule_id, version, rule_name, event.event_id],
                )
                .map_err(|error| AppError::Internal(format!("更新用量价格失败：{error}")))?;
            result.events_repriced += 1;
            result.estimated_cost_microusd = result
                .estimated_cost_microusd
                .saturating_add(u64::try_from(cost.unwrap_or(0)).unwrap_or_default());
            if is_unpriced {
                result.unpriced_events += 1;
            }
        }
        Ok(result)
    }

    fn open_connection(&self) -> anyhow::Result<Connection> {
        let connection = Connection::open(self.database_path.as_ref())?;
        Self::configure_connection(&connection)?;
        Ok(connection)
    }

    fn configure_connection(connection: &Connection) -> anyhow::Result<()> {
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        Ok(())
    }

    fn open_read_connection(&self) -> anyhow::Result<Connection> {
        self.open_connection()
    }
}

fn initialize_schema(connection: &Connection) -> anyhow::Result<()> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        anyhow::bail!("本机用量数据库版本较新，当前版本无法读取。")
    }
    if version == 0 {
        connection.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS usage_metadata (
               key TEXT PRIMARY KEY,
               value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS account_identity_aliases (
               source_kind TEXT NOT NULL,
               provider_id TEXT NOT NULL CHECK (length(provider_id) > 0),
               local_account_id TEXT NOT NULL,
               canonical_account_id TEXT NOT NULL,
               identity_source TEXT NOT NULL,
               created_at_ms INTEGER NOT NULL,
               PRIMARY KEY (source_kind, provider_id, local_account_id)
             );
             CREATE TABLE IF NOT EXISTS usage_events (
               event_id TEXT PRIMARY KEY,
               rollout_id TEXT NOT NULL,
               event_ordinal INTEGER NOT NULL,
               occurred_at_ms INTEGER NOT NULL,
               model TEXT NOT NULL,
               model_provider TEXT,
               source_kind TEXT NOT NULL CHECK (source_kind IN ('official', 'provider', 'unattributed')),
               provider_id TEXT,
               account_id TEXT,
               source_name TEXT NOT NULL,
               input_tokens INTEGER NOT NULL CHECK (input_tokens >= 0),
               cached_input_tokens INTEGER NOT NULL CHECK (cached_input_tokens >= 0),
               cache_write_input_tokens INTEGER NOT NULL CHECK (cache_write_input_tokens >= 0),
               output_tokens INTEGER NOT NULL CHECK (output_tokens >= 0),
               reasoning_output_tokens INTEGER NOT NULL CHECK (reasoning_output_tokens >= 0),
               total_tokens INTEGER NOT NULL CHECK (total_tokens >= 0),
               usage_quality TEXT NOT NULL CHECK (usage_quality IN ('complete', 'partial', 'compatible_fallback')),
               pricing_rule_id TEXT,
               pricing_rule_version INTEGER,
               pricing_rule_name TEXT,
               estimated_cost_microusd INTEGER CHECK (estimated_cost_microusd IS NULL OR estimated_cost_microusd >= 0),
               cost_status TEXT NOT NULL CHECK (cost_status IN ('estimated', 'subscription', 'unpriced', 'partial', 'unattributed', 'zero')),
               created_at_ms INTEGER NOT NULL,
               UNIQUE (rollout_id, event_ordinal)
             );
              CREATE INDEX IF NOT EXISTS usage_events_time_idx
                ON usage_events(occurred_at_ms);
              CREATE INDEX IF NOT EXISTS usage_events_time_ordinal_idx
                ON usage_events(occurred_at_ms, event_ordinal);
             CREATE INDEX IF NOT EXISTS usage_events_account_idx
               ON usage_events(account_id, occurred_at_ms);
             CREATE INDEX IF NOT EXISTS usage_events_provider_idx
               ON usage_events(provider_id, occurred_at_ms);
             CREATE INDEX IF NOT EXISTS usage_events_model_idx
               ON usage_events(model, occurred_at_ms);
              CREATE TABLE IF NOT EXISTS usage_cursors (
               rollout_id TEXT PRIMARY KEY,
               last_path TEXT NOT NULL,
               byte_offset INTEGER NOT NULL,
               next_event_ordinal INTEGER NOT NULL,
               last_model TEXT,
               last_model_provider TEXT,
               usage_boundary_passed INTEGER NOT NULL DEFAULT 1
                 CHECK (usage_boundary_passed IN (0, 1)),
               usage_boundary_state INTEGER NOT NULL DEFAULT 0
                 CHECK (usage_boundary_state IN (0, 1, 2, 3)),
               subagent_boundary_mode INTEGER NOT NULL DEFAULT 0
                 CHECK (subagent_boundary_mode IN (0, 1, 2)),
                file_length INTEGER NOT NULL,
                file_modified_at_ms INTEGER,
                prefix_sha256 TEXT,
                 updated_at_ms INTEGER NOT NULL,
                 last_cumulative_usage TEXT
              );
              CREATE INDEX IF NOT EXISTS usage_cursors_path_idx
                ON usage_cursors(last_path, file_length, file_modified_at_ms);
             CREATE TABLE IF NOT EXISTS activation_history (
               id TEXT PRIMARY KEY,
               effective_at_ms INTEGER NOT NULL,
               source_kind TEXT NOT NULL CHECK (source_kind IN ('official', 'provider', 'unattributed')),
               provider_id TEXT,
               account_id TEXT,
               model_provider TEXT,
               display_name_snapshot TEXT NOT NULL,
               auth_source TEXT,
               status TEXT NOT NULL CHECK (status IN ('pending', 'confirmed', 'cancelled')),
               created_at_ms INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS activation_history_time_idx
               ON activation_history(effective_at_ms);
             CREATE TABLE IF NOT EXISTS pricing_rules (
               id TEXT PRIMARY KEY,
               version INTEGER NOT NULL,
               active INTEGER NOT NULL,
               scope_kind TEXT NOT NULL CHECK (scope_kind IN ('account_model', 'provider_model', 'global_model', 'provider_default')),
               provider_id TEXT,
               account_id TEXT,
               model_pattern TEXT NOT NULL,
               match_kind TEXT NOT NULL CHECK (match_kind IN ('exact', 'prefix')),
               billing_mode TEXT NOT NULL CHECK (billing_mode IN ('token', 'unpriced')),
               input_microusd_per_million INTEGER,
               cached_read_microusd_per_million INTEGER,
               cache_write_microusd_per_million INTEGER,
               output_microusd_per_million INTEGER,
               request_fee_microusd INTEGER,
               cache_write_included_in_input INTEGER NOT NULL,
               effective_from_ms INTEGER NOT NULL,
               created_at_ms INTEGER NOT NULL,
               updated_at_ms INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS official_pricing_catalogs (
               version INTEGER PRIMARY KEY,
               content_sha256 TEXT NOT NULL UNIQUE,
               source_url TEXT NOT NULL,
               etag TEXT,
               last_modified TEXT,
               fetched_at_ms INTEGER NOT NULL,
               normalized_json TEXT NOT NULL,
               active INTEGER NOT NULL CHECK (active IN (0, 1))
             );
             CREATE INDEX IF NOT EXISTS official_pricing_catalog_active_idx
               ON official_pricing_catalogs(active, fetched_at_ms DESC);
              PRAGMA user_version = 9;
             COMMIT;",
        )?;
        return subscription::migrate(connection, false);
    }
    // 旧版数据库（v1–v3）按序迁移到 v4，保留用户已有的用量历史与定价规则，
    // 而不是让用户删除数据库重新采集。
    if version == 1 {
        connection.execute_batch(
            "BEGIN;
             ALTER TABLE usage_cursors
               ADD COLUMN usage_boundary_passed INTEGER NOT NULL DEFAULT 1
                 CHECK (usage_boundary_passed IN (0, 1));
             ALTER TABLE usage_cursors
               ADD COLUMN usage_boundary_state INTEGER NOT NULL DEFAULT 0
                 CHECK (usage_boundary_state IN (0, 1, 2, 3));
             PRAGMA user_version = 3;
             COMMIT;",
        )?;
    }
    if version == 2 {
        connection.execute_batch(
            "BEGIN;
             ALTER TABLE usage_cursors
               ADD COLUMN usage_boundary_state INTEGER NOT NULL DEFAULT 0
                 CHECK (usage_boundary_state IN (0, 1, 2, 3));
             PRAGMA user_version = 3;
             COMMIT;",
        )?;
    }
    if version == 3 {
        connection.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS official_pricing_catalogs (
               version INTEGER PRIMARY KEY,
               content_sha256 TEXT NOT NULL UNIQUE,
               source_url TEXT NOT NULL,
               etag TEXT,
               last_modified TEXT,
               fetched_at_ms INTEGER NOT NULL,
               normalized_json TEXT NOT NULL,
               active INTEGER NOT NULL CHECK (active IN (0, 1))
             );
             CREATE INDEX IF NOT EXISTS official_pricing_catalog_active_idx
               ON official_pricing_catalogs(active, fetched_at_ms DESC);
             PRAGMA user_version = 4;
             COMMIT;",
        )?;
    }
    // subagent_boundary_mode was introduced in v5. Keep this condition tied to
    // that migration instead of SCHEMA_VERSION so opening a v5 database during
    // later upgrades does not try to add the existing column again.
    if version > 0 && version < 5 {
        connection.execute_batch(
            "BEGIN;
             ALTER TABLE usage_cursors
               ADD COLUMN subagent_boundary_mode INTEGER NOT NULL DEFAULT 0
                 CHECK (subagent_boundary_mode IN (0, 1, 2));
             COMMIT;",
        )?;
    }
    if version < 5 {
        connection.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS account_identity_aliases (
               source_kind TEXT NOT NULL,
               provider_id TEXT,
               local_account_id TEXT NOT NULL,
               canonical_account_id TEXT NOT NULL,
               identity_source TEXT NOT NULL,
               created_at_ms INTEGER NOT NULL,
               PRIMARY KEY (source_kind, provider_id, local_account_id)
             );
             CREATE TABLE IF NOT EXISTS official_pricing_catalogs (
               version INTEGER PRIMARY KEY,
               content_sha256 TEXT NOT NULL UNIQUE,
               source_url TEXT NOT NULL,
               etag TEXT,
               last_modified TEXT,
               fetched_at_ms INTEGER NOT NULL,
               normalized_json TEXT NOT NULL,
               active INTEGER NOT NULL CHECK (active IN (0, 1))
             );
             CREATE INDEX IF NOT EXISTS official_pricing_catalog_active_idx
               ON official_pricing_catalogs(active, fetched_at_ms DESC);
             PRAGMA user_version = 5;
             COMMIT;",
        )?;
    }
    if version > 0 && version < 6 {
        connection.execute_batch(
            "BEGIN;
             ALTER TABLE pricing_rules RENAME TO pricing_rules_v5;
             CREATE TABLE pricing_rules (
               id TEXT PRIMARY KEY,
               version INTEGER NOT NULL,
               active INTEGER NOT NULL,
               scope_kind TEXT NOT NULL CHECK (scope_kind IN ('account_model', 'provider_model', 'global_model', 'provider_default')),
               provider_id TEXT,
               account_id TEXT,
               model_pattern TEXT NOT NULL,
               match_kind TEXT NOT NULL CHECK (match_kind IN ('exact', 'prefix')),
               billing_mode TEXT NOT NULL CHECK (billing_mode IN ('token', 'unpriced')),
               input_microusd_per_million INTEGER,
               cached_read_microusd_per_million INTEGER,
               cache_write_microusd_per_million INTEGER,
               output_microusd_per_million INTEGER,
               request_fee_microusd INTEGER,
               cache_write_included_in_input INTEGER NOT NULL,
               effective_from_ms INTEGER NOT NULL,
               created_at_ms INTEGER NOT NULL,
               updated_at_ms INTEGER NOT NULL
             );
             INSERT INTO pricing_rules(
               id, version, active, scope_kind, provider_id, account_id,
               model_pattern, match_kind, billing_mode,
               input_microusd_per_million, cached_read_microusd_per_million,
               cache_write_microusd_per_million, output_microusd_per_million,
               request_fee_microusd, cache_write_included_in_input,
               effective_from_ms, created_at_ms, updated_at_ms
             )
             SELECT
               id, version, active, scope_kind, provider_id, account_id,
               model_pattern, match_kind,
               CASE billing_mode WHEN 'subscription' THEN 'unpriced' ELSE billing_mode END,
               input_microusd_per_million, cached_read_microusd_per_million,
               cache_write_microusd_per_million, output_microusd_per_million,
               request_fee_microusd, cache_write_included_in_input,
               effective_from_ms, created_at_ms, updated_at_ms
             FROM pricing_rules_v5;
             DROP TABLE pricing_rules_v5;
             PRAGMA user_version = 6;
             COMMIT;",
        )?;
    }
    if version > 0 && version < 7 {
        connection.execute_batch(
            "BEGIN;
             ALTER TABLE usage_cursors ADD COLUMN prefix_sha256 TEXT;
             PRAGMA user_version = 7;
             COMMIT;",
        )?;
    }
    if version > 0 && version < 8 {
        let aliases_exist: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master
                           WHERE type = 'table' AND name = 'account_identity_aliases')",
            [],
            |row| row.get(0),
        )?;
        if aliases_exist {
            let migration = format!(
                "BEGIN;
             ALTER TABLE account_identity_aliases RENAME TO account_identity_aliases_v7;
             CREATE TABLE account_identity_aliases (
               source_kind TEXT NOT NULL,
               provider_id TEXT NOT NULL CHECK (length(provider_id) > 0),
               local_account_id TEXT NOT NULL,
               canonical_account_id TEXT NOT NULL,
               identity_source TEXT NOT NULL,
               created_at_ms INTEGER NOT NULL,
               PRIMARY KEY (source_kind, provider_id, local_account_id)
             );
             INSERT INTO account_identity_aliases(
               source_kind, provider_id, local_account_id,
               canonical_account_id, identity_source, created_at_ms
             )
             SELECT source_kind, normalized_provider_id, local_account_id,
                    canonical_account_id, identity_source, created_at_ms
             FROM (
               SELECT account_identity_aliases_v7.*,
                      CASE
                        WHEN source_kind = 'official' THEN '{official_provider_id}'
                        WHEN TRIM(COALESCE(provider_id, '')) = '' THEN '{missing_provider_id}'
                        ELSE TRIM(provider_id)
                      END AS normalized_provider_id,
                      ROW_NUMBER() OVER (
                        PARTITION BY source_kind,
                                     CASE
                                       WHEN source_kind = 'official' THEN '{official_provider_id}'
                                       WHEN TRIM(COALESCE(provider_id, '')) = '' THEN '{missing_provider_id}'
                                       ELSE TRIM(provider_id)
                                     END,
                                     local_account_id
                        ORDER BY created_at_ms DESC, rowid DESC
                      ) AS identity_rank
               FROM account_identity_aliases_v7
             )
             WHERE identity_rank = 1;
             DROP TABLE account_identity_aliases_v7;
             PRAGMA user_version = 8;
             COMMIT;",
            official_provider_id = OFFICIAL_IDENTITY_PROVIDER_ID,
            missing_provider_id = MISSING_IDENTITY_PROVIDER_ID,
            );
            connection.execute_batch(&migration)?;
        } else {
            connection.execute_batch(
                "BEGIN;
                 CREATE TABLE account_identity_aliases (
                   source_kind TEXT NOT NULL,
                   provider_id TEXT NOT NULL CHECK (length(provider_id) > 0),
                   local_account_id TEXT NOT NULL,
                   canonical_account_id TEXT NOT NULL,
                   identity_source TEXT NOT NULL,
                   created_at_ms INTEGER NOT NULL,
                   PRIMARY KEY (source_kind, provider_id, local_account_id)
                 );
                 PRAGMA user_version = 8;
                 COMMIT;",
            )?;
        }
    }
    if version > 0 && version < 9 {
        let cursors_exist: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'usage_cursors')",
            [], |row| row.get(0),
        )?;
        let migration = if cursors_exist {
            "BEGIN; ALTER TABLE usage_cursors ADD COLUMN last_cumulative_usage TEXT;
             PRAGMA user_version = 9; COMMIT;"
        } else {
            "PRAGMA user_version = 9;"
        };
        connection.execute_batch(migration)?;
    }
    if version < 10 {
        subscription::migrate(connection, true)?;
    }
    // 只有目标表与列已存在时才补建索引。CREATE INDEX IF NOT EXISTS 在表或列
    // 不存在时仍会报错，极简旧版夹具/降级库可能缺表或缺列。
    let usage_events_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master
                       WHERE type = 'table' AND name = 'usage_events')",
        [],
        |row| row.get(0),
    )?;
    if usage_events_exists {
        connection.execute_batch(
            "CREATE INDEX IF NOT EXISTS usage_events_time_ordinal_idx
               ON usage_events(occurred_at_ms, event_ordinal);",
        )?;
    }
    let cursor_path_columns: i64 = connection.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('usage_cursors')
         WHERE name IN ('last_path', 'file_length', 'file_modified_at_ms')",
        [],
        |row| row.get(0),
    )?;
    if cursor_path_columns == 3 {
        connection.execute_batch(
            "CREATE INDEX IF NOT EXISTS usage_cursors_path_idx
               ON usage_cursors(last_path, file_length, file_modified_at_ms);",
        )?;
    }
    Ok(())
}

fn read_metadata(connection: &Connection, key: &str) -> Result<Option<String>, AppError> {
    connection
        .query_row(
            "SELECT value FROM usage_metadata WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| AppError::Internal(format!("读取本机用量元数据失败：{error}")))
}

fn read_collection_epoch(connection: &Connection) -> Result<Option<i64>, AppError> {
    Ok(read_metadata(connection, COLLECTION_EPOCH_METADATA_KEY)?
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0))
}

// None keeps the conservative global block for old ledgers, unreadable files,
// incomplete tails, ambiguous counters or warnings without a proven time.
fn scoped_warning_times(
    connection: &Connection,
    account: &str,
    count: usize,
) -> Result<Option<Vec<(i64, i64)>>, AppError> {
    let Some(raw) = read_metadata(connection, SCAN_GAPS)? else {
        return Ok(None);
    };
    let gaps: BTreeMap<String, RolloutGaps> =
        serde_json::from_str(&raw).map_err(anyhow::Error::from)?;
    if gaps.values().any(|g| {
        g.pending_boundary.is_some()
            || g.scoped.len() != g.warnings.len()
            || (g.omitted > 0) != g.omitted_ranges.as_ref().is_some_and(|r| !r.is_empty())
    }) || gaps
        .values()
        .map(|g| g.warnings.len() + usize::from(g.omitted > 0))
        .sum::<usize>()
        != count
    {
        return Ok(None);
    }
    let mut statement = connection
        .prepare(
            "SELECT local_account_id, canonical_account_id FROM account_identity_aliases
         WHERE source_kind='official' AND provider_id='__official__'
         ORDER BY created_at_ms, rowid",
        )
        .map_err(anyhow::Error::from)?;
    let aliases = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(anyhow::Error::from)?
        .collect::<rusqlite::Result<HashMap<_, _>>>()
        .map_err(anyhow::Error::from)?;
    let activations = load_activations(connection)?;
    let affects = |active: &ActivationSnapshot| match active.source_kind {
        UsageSourceKind::Provider => false,
        UsageSourceKind::Unattributed => true,
        UsageSourceKind::Official => active
            .account_id
            .as_ref()
            .and_then(|id| aliases.get(id))
            .is_none_or(|mapped| mapped == account),
    };
    let mut ranges = Vec::new();
    for gap in gaps.into_values() {
        ranges.extend(
            gap.scoped
                .into_iter()
                .filter(|&t| activation_at(&activations, t).is_none_or(affects))
                .map(|t| (t, t)),
        );
        for (mut first, last) in gap.omitted_ranges.unwrap_or_default() {
            // Intersect with each activation before checking quota windows.
            let start = activations.partition_point(|a| a.effective_at_ms <= first);
            let mut active = start.checked_sub(1).map(|i| &activations[i]);
            for next in activations[start..]
                .iter()
                .take_while(|a| a.effective_at_ms <= last)
            {
                if first < next.effective_at_ms && active.is_none_or(affects) {
                    ranges.push((first, next.effective_at_ms - 1));
                }
                first = next.effective_at_ms;
                active = Some(next);
            }
            if active.is_none_or(affects) {
                ranges.push((first, last));
            }
        }
    }
    Ok(Some(ranges))
}

fn load_rollout_gaps(
    connection: &Connection,
    now: i64,
) -> Result<BTreeMap<String, RolloutGaps>, AppError> {
    if let Some(raw) = read_metadata(connection, SCAN_GAPS)? {
        return serde_json::from_str(&raw)
            .map_err(|e| AppError::Internal(format!("读取会话扫描警告失败：{e}")));
    }
    // Import the previous release's last scan only when a cursor was actually
    // committed for the warned path. An I/O failure doesn't advance a cursor.
    let mut gaps = BTreeMap::<String, RolloutGaps>::new();
    if let Some(raw) = read_metadata(connection, "last_refresh_warnings")? {
        let warnings: Vec<UsageWarning> =
            serde_json::from_str(&raw).map_err(anyhow::Error::from)?;
        let refreshed = read_metadata(connection, "last_refreshed_at_ms")?
            .and_then(|raw| raw.parse::<i64>().ok())
            .unwrap_or(now);
        let mut stmt = connection
            .prepare("SELECT rollout_id FROM usage_cursors WHERE last_path=?1 AND updated_at_ms=?2")
            .map_err(anyhow::Error::from)?;
        for warning in warnings {
            let Some(path) = &warning.path else { continue };
            let id: Option<String> = stmt
                .query_row(params![path, refreshed], |row| row.get(0))
                .optional()
                .map_err(anyhow::Error::from)?;
            if let Some(id) = id {
                let gap = gaps.entry(id).or_default();
                gap.seen_at_ms = refreshed;
                if warning.message == PENDING_BOUNDARY_WARNING {
                    gap.pending_boundary = Some(warning);
                } else {
                    gap.warnings.push(warning);
                }
            }
        }
    }
    Ok(gaps)
}

fn pending_parser_upgrades(
    connection: &Connection,
    paths: &[PathBuf],
) -> Result<BTreeSet<PathBuf>, AppError> {
    let saved = read_metadata(connection, PENDING_PARSER_PATHS)?;
    let mut pending: BTreeSet<PathBuf> = match saved {
        Some(value) => serde_json::from_str(&value).map_err(anyhow::Error::from)?,
        None => BTreeSet::new(),
    };
    if read_metadata(connection, PARSER_VERSION_METADATA_KEY)?.as_deref() != Some(PARSER_VERSION) {
        let mut stmt = connection
            .prepare("SELECT last_path FROM usage_cursors WHERE last_path<>''")
            .map_err(anyhow::Error::from)?;
        for path in stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(anyhow::Error::from)?
        {
            pending.insert(PathBuf::from(path.map_err(anyhow::Error::from)?));
        }
        pending.extend(paths.iter().cloned());
        connection.execute("INSERT INTO usage_metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![PARSER_VERSION_METADATA_KEY, PARSER_VERSION]).map_err(anyhow::Error::from)?;
    }
    Ok(pending)
}

fn clear_upgrading_rollout(
    connection: &Connection,
    path: &Path,
    discovered: &DiscoveredRollout,
    collection_epoch: i64,
) -> rusqlite::Result<Vec<String>> {
    connection.execute(
        "DELETE FROM usage_events WHERE rollout_id = ?1 AND occurred_at_ms >= ?2",
        params![discovered.rollout_id, collection_epoch],
    )?;
    for previous_owner in
        std::iter::once(&discovered.logical_rollout_id).chain(discovered.parent_rollout_id.iter())
    {
        connection.execute(
            "DELETE FROM usage_events WHERE occurred_at_ms >= ?1 AND rollout_id = ?2
             AND EXISTS(SELECT 1 FROM usage_cursors WHERE rollout_id = ?2 AND last_path = ?3)",
            params![collection_epoch, previous_owner, path.display().to_string()],
        )?;
    }
    connection.prepare(
        "DELETE FROM usage_cursors WHERE rollout_id = ?1 OR last_path = ?2 RETURNING rollout_id"
    )?.query_map(params![discovered.rollout_id, path.display().to_string()], |row| row.get(0))?.collect()
}

fn initialize_collection_epoch(
    connection: &mut Connection,
    paths: &[PathBuf],
    now_utc_ms: i64,
) -> Result<(), AppError> {
    let transaction = connection
        .transaction()
        .map_err(|error| AppError::Internal(format!("初始化本机用量统计周期失败：{error}")))?;

    transaction
        .execute(
            "INSERT INTO usage_metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO NOTHING",
            params![COLLECTION_EPOCH_METADATA_KEY, now_utc_ms.to_string()],
        )
        .map_err(|error| AppError::Internal(format!("保存本机用量统计起点失败：{error}")))?;
    transaction
        .execute(
            "INSERT INTO usage_metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO NOTHING",
            params![COLLECTION_VERSION_METADATA_KEY, COLLECTION_VERSION],
        )
        .map_err(|error| AppError::Internal(format!("保存本机用量版本失败：{error}")))?;
    transaction
        .execute(
            "INSERT INTO usage_metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO NOTHING",
            params![COLLECTION_MODE_METADATA_KEY, COLLECTION_MODE],
        )
        .map_err(|error| AppError::Internal(format!("保存本机用量统计模式失败：{error}")))?;
    transaction
        .execute(
            "INSERT INTO usage_metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO NOTHING",
            params![PARSER_VERSION_METADATA_KEY, PARSER_VERSION],
        )
        .map_err(|error| AppError::Internal(format!("保存本机用量解析器版本失败：{error}")))?;

    for path in paths {
        let Ok(metadata) = fs::metadata(path) else {
            continue;
        };
        let Some(discovered) = discover_rollout(path)
            .map_err(|error| AppError::Internal(format!("初始化本机用量文件游标失败：{error}")))?
        else {
            continue;
        };
        let replayed_state = rollout_state(path, metadata.len(), initial_parser_state(&discovered))
            .map_err(|error| AppError::Internal(format!("初始化本机用量上下文失败：{error}")))?;
        let usage_boundary = replayed_state.usage_boundary;
        let rollout_id = discovered.rollout_id.clone();
        let prefix_sha256 = rollout_prefix_hasher(path, metadata.len())
            .map_err(|error| AppError::Internal(format!("初始化会话文件指纹失败：{error}")))?
            .0
            .finalize_hex();
        let (next_event_ordinal, last_model, last_model_provider) = transaction
            .query_row(
                "SELECT COALESCE(MAX(event_ordinal), -1) + 1, model, model_provider
                 FROM usage_events WHERE rollout_id = ?1",
                params![rollout_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .map_err(|error| AppError::Internal(format!("读取本机用量文件状态失败：{error}")))?;
        transaction
            .execute(
                UPSERT_USAGE_CURSOR_SQL,
                params![
                    rollout_id,
                    path.display().to_string(),
                    i64::try_from(metadata.len()).map_err(|_| {
                        AppError::Internal("会话文件大小超过数据库范围。".into())
                    })?,
                    next_event_ordinal
                        .max(0)
                        .max(i64::try_from(replayed_state.next_event_ordinal).unwrap_or(i64::MAX)),
                    replayed_state.model.or(last_model),
                    replayed_state
                        .model_provider
                        .or(last_model_provider)
                        .or(discovered.model_provider.clone()),
                    i64::from(usage_boundary_passed(usage_boundary)),
                    usage_boundary_code(usage_boundary),
                    subagent_boundary_mode(&discovered),
                    i64::try_from(metadata.len()).map_err(|_| {
                        AppError::Internal("会话文件大小超过数据库范围。".into())
                    })?,
                    metadata
                        .modified()
                        .ok()
                        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
                        .and_then(|value| i64::try_from(value.as_millis()).ok()),
                    prefix_sha256,
                    now_utc_ms,
                    serde_json::to_string(&replayed_state.last_cumulative_usage)
                        .map_err(|error| AppError::Internal(error.to_string()))?,
                    serde_json::to_string(&CursorContext {
                        speed: replayed_state.speed,
                        reply: Some(replayed_state.reply),
                        pre_collection_bytes: Some(metadata.len()),
                    })
                    .map_err(anyhow::Error::from)?,
                ],
            )
            .map_err(|error| AppError::Internal(format!("保存本机用量文件游标失败：{error}")))?;
    }

    transaction
        .commit()
        .map_err(|error| AppError::Internal(format!("提交本机用量统计周期失败：{error}")))?;
    Ok(())
}

fn validate_activation(activation: &ActivationRecord) -> Result<(), AppError> {
    if activation.effective_at_ms <= 0 || activation.display_name_snapshot.trim().is_empty() {
        return Err(AppError::InvalidConfig(
            "账号激活记录缺少有效时间或名称。".into(),
        ));
    }
    Ok(())
}

fn insert_activation_row(
    connection: &Connection,
    id: &str,
    activation: &ActivationRecord,
    status: &str,
) -> Result<(), AppError> {
    connection
        .execute(
            "INSERT INTO activation_history(
                id, effective_at_ms, source_kind, provider_id, account_id,
                model_provider, display_name_snapshot, auth_source,
                status, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                id,
                activation.effective_at_ms,
                source_kind_text(activation.source_kind),
                activation.provider_id,
                activation.account_id,
                activation.model_provider,
                activation.display_name_snapshot.trim(),
                activation.auth_source,
                status,
                Utc::now().timestamp_millis(),
            ],
        )
        .map_err(|error| AppError::Internal(format!("保存账号激活记录失败：{error}")))?;
    Ok(())
}

fn update_activation_status(
    connection: &Connection,
    id: &str,
    status: &str,
) -> Result<(), AppError> {
    if id.trim().is_empty() {
        return Err(AppError::InvalidConfig("账号切换记录 ID 不能为空。".into()));
    }
    connection
        .execute(
            "UPDATE activation_history SET status = ?1
             WHERE id = ?2 AND status = 'pending'",
            params![status, id.trim()],
        )
        .map_err(|error| AppError::Internal(format!("更新账号切换记录失败：{error}")))?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
enum FileRefreshError {
    #[error("{0}")]
    File(String),
    #[error("保存本机用量失败：{0}")]
    Database(#[from] rusqlite::Error),
}

impl From<String> for FileRefreshError {
    fn from(message: String) -> Self {
        Self::File(message)
    }
}

impl From<&str> for FileRefreshError {
    fn from(message: &str) -> Self {
        Self::File(message.to_owned())
    }
}

// Only the top-level type is relevant for these two envelopes. Compaction can
// embed older records (including token_count) and response items can contain
// large images. An unfamiliar header still gets the normal oversize warning.
fn oversized_non_usage_record(line: &[u8]) -> bool {
    const PAYLOAD: &[u8] = br#""payload""#;
    let prefix = &line[..line.len().min(512)];
    let Some(end) = prefix
        .windows(PAYLOAD.len())
        .position(|part| part == PAYLOAD)
    else {
        return false;
    };
    let Some(header) = prefix[..end].trim_ascii_end().strip_suffix(b",") else {
        return false;
    };
    let mut header = header.to_vec();
    header.push(b'}');
    serde_json::from_slice::<serde_json::Value>(&header).is_ok_and(|value| {
        matches!(
            value.get("type").and_then(|kind| kind.as_str()),
            Some("response_item" | "compacted")
        )
    })
}

fn refresh_file(
    transaction: &mut rusqlite::Transaction<'_>,
    path: &Path,
    context: UsageScanContext<'_>,
    upgrading: bool,
    gaps: &mut BTreeMap<String, RolloutGaps>,
    rechecks: &mut BTreeSet<PathBuf>,
    pending_accounts: &mut BTreeSet<String>,
) -> Result<FileRefreshResult, FileRefreshError> {
    let UsageScanContext {
        now_utc_ms,
        collection_epoch,
        ..
    } = context;
    let metadata = fs::metadata(path).map_err(|error| format!("无法读取会话文件：{error}"))?;
    let file_modified_at_ms = file_modified_at_ms(&metadata);
    // 先按路径和文件戳命中游标，避免每次刷新都读取 JSONL 头部来发现 rollout_id。
    // 只有新增、追加、截断或替换的文件才进入 discover_rollout/增量解析。
    let recheck = rechecks.contains(path);
    if !upgrading
        && !recheck
        && unchanged_cursor_matches(
            transaction,
            path,
            metadata.len(),
            file_modified_at_ms,
            pending_accounts,
        )?
    {
        return Ok(FileRefreshResult {
            events_added: 0,
            events_skipped: 0,
            file_skipped: true,
            warnings: vec![],
        });
    }
    let Some(discovered) = discover_rollout(path)? else {
        if upgrading {
            return Err("会话文件缺少有效 session_meta.id。".into());
        }
        return Ok(FileRefreshResult {
            events_added: 0,
            events_skipped: 0,
            file_skipped: false,
            warnings: vec![UsageWarning {
                path: Some(path.display().to_string()),
                message: "会话文件缺少有效 session_meta.id，未统计 Token。".into(),
            }],
        });
    };
    let rollout_id = discovered.rollout_id.clone();

    let recheck = recheck || pending_accounts.contains(&rollout_id);
    let cursor = if upgrading {
        None
    } else {
        load_cursor(transaction, &rollout_id)?
    };
    let new_path_owner = recheck
        || cursor
            .as_ref()
            .is_none_or(|c| c.last_path != path.to_string_lossy());
    let mut rebuild_rollout = discovered.is_subagent
        && discovered.boundary_marker_required
        && cursor
            .as_ref()
            .is_some_and(|cursor| cursor.subagent_boundary_mode == 2);
    let mut prefix_hasher = Sha256::new();
    let mut inside_initial_line = false;
    let mut rerouted = false;
    let mut cutoff_verified = false;
    if !rebuild_rollout {
        rebuild_rollout = match cursor.as_ref() {
            Some(cursor) if cursor.byte_offset <= metadata.len() => {
                match cursor.prefix_sha256.as_deref() {
                    Some(expected) => {
                        (prefix_hasher, inside_initial_line) =
                            rollout_prefix_hasher(path, cursor.byte_offset)?;
                        let current = prefix_hasher.clone().finalize_hex();
                        cutoff_verified = current == expected;
                        if !cutoff_verified && !inside_initial_line && cursor.context.is_some() {
                            // Never opt a new custom event into subscription pricing.
                            // A proven route-only change keeps the committed rows intact.
                            if let (Some(old), Some(new)) = (
                                cursor.last_model_provider.as_deref(),
                                discovered.model_provider.as_deref(),
                            ) {
                                rerouted = provider_sync::is_routing_only_change(
                                    path,
                                    cursor.byte_offset,
                                    old,
                                    new,
                                    expected,
                                    &current,
                                );
                                // Only the byte-for-byte inverse proves that the
                                // collection boundary stayed in the same place.
                                cutoff_verified = rerouted;
                                // A single reverse substitution cannot reconstruct
                                // a previously mixed history. Compare its ordered
                                // event and speed evidence without buffering the log.
                                if !rerouted && matches!(new, "openai" | "custom") {
                                    let mut verified = Sha256::new();
                                    rerouted = committed_prefix_matches(
                                        transaction,
                                        path,
                                        &discovered,
                                        cursor,
                                        collection_epoch,
                                        &mut verified,
                                        Some(new),
                                    )? && verified.finalize_hex() == current;
                                }
                            }
                        }
                        current != expected && !rerouted
                    }
                    None => !committed_prefix_matches(
                        transaction,
                        path,
                        &discovered,
                        cursor,
                        collection_epoch,
                        &mut prefix_hasher,
                        None,
                    )?,
                }
            }
            Some(_) => true,
            None => false,
        };
    }
    // v9 cursors have no speed context. Replay their original events without
    // deleting or repricing any previously recorded API usage.
    let enrich_speed = cursor
        .as_ref()
        .is_some_and(|cursor| cursor.context.is_none());
    let enrich_replies = cursor.as_ref().is_some_and(|c| {
        c.context
            .as_ref()
            .is_none_or(|context| context.reply.is_none())
    });
    if !recheck
        && !enrich_replies
        && !rebuild_rollout
        && !rerouted
        && !enrich_speed
        && cursor.as_ref().is_some_and(|cursor| {
            cursor.last_path == path.display().to_string()
                && cursor.file_length == metadata.len()
                && cursor.byte_offset == metadata.len()
                && cursor.file_modified_at_ms == file_modified_at_ms
                && cursor.prefix_sha256.is_some()
        })
    {
        return Ok(FileRefreshResult {
            events_added: 0,
            events_skipped: 0,
            file_skipped: true,
            warnings: vec![],
        });
    }
    // A verified prefix may need warning times or speed context, never new
    // charges. This also protects events pruned or predating collection.
    let committed_end = cursor
        .as_ref()
        .filter(|_| !rebuild_rollout)
        .map_or(0, |c| c.byte_offset);
    // A verified cutoff inside a line predates collection, including v9
    // cursors without speed state. Wait for its newline before replaying.
    let initial_tail = inside_initial_line && !rebuild_rollout;
    // Never let an old cutoff hide errors in a rewritten or unverifiable log.
    let pre_collection_bytes = cursor
        .as_ref()
        .filter(|_| cutoff_verified)
        .and_then(|c| c.context.as_ref()?.pre_collection_bytes)
        .filter(|&end| end <= committed_end);
    // A displaced rollout lost its warnings, but errors preceding collection
    // were never warnings. Old cursors without a cutoff still replay in full.
    let warning_start = if cursor.as_ref().is_some_and(|c| c.last_path.is_empty()) {
        pre_collection_bytes.unwrap_or(0)
    } else {
        committed_end
    };
    // Legacy initial scans could advance ordinals but skip all complete
    // snapshots. Recover that context once, only when this log changes.
    let missing_baseline = !discovered.is_subagent
        && cursor.as_ref().is_some_and(|c| {
            c.next_event_ordinal > 0
                && c.last_cumulative_usage.is_none()
                && c.context
                    .as_ref()
                    .is_some_and(|context| context.speed.previous_usage_ms.is_none())
        });
    let (offset, mut state) = match cursor {
        Some(mut cursor)
            if initial_tail
                || (!rebuild_rollout
                    && !missing_baseline
                    && !enrich_speed
                    && !enrich_replies
                    && !recheck
                    && !gaps
                        .get(&rollout_id)
                        .is_some_and(RolloutGaps::needs_warning_replay)
                    && warning_start == committed_end
                    && cursor.byte_offset <= metadata.len()) =>
        {
            (
                cursor.byte_offset,
                ParserState {
                    rollout_id: Some(rollout_id.clone()),
                    model_provider: cursor.last_model_provider,
                    model: cursor.last_model,
                    next_event_ordinal: cursor.next_event_ordinal,
                    usage_boundary: if discovered.is_subagent {
                        usage_boundary_from_cursor(
                            cursor.usage_boundary,
                            cursor.usage_boundary_passed,
                        )
                    } else {
                        UsageBoundaryState::Regular
                    },
                    boundary_marker_required: discovered.boundary_marker_required,
                    last_cumulative_usage: cursor.last_cumulative_usage,
                    reply: cursor
                        .context
                        .as_mut()
                        .and_then(|context| context.reply.take())
                        .unwrap_or_default(),
                    speed: cursor
                        .context
                        .map(|context| context.speed)
                        .unwrap_or_default(),
                    parent_rollout_id: discovered.parent_rollout_id.clone(),
                },
            )
        }
        _ => {
            prefix_hasher = Sha256::new();
            (0, initial_parser_state(&discovered))
        }
    };

    if rerouted && offset > 0 {
        if let Some(provider) = &discovered.model_provider {
            state.observe_provider(provider);
        }
    }
    let mut file = File::open(path).map_err(|error| format!("无法打开会话文件：{error}"))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|error| format!("无法定位会话文件游标：{error}"))?;
    // Stop at the scan's original EOF even if Codex keeps appending to this log.
    let mut reader = BufReader::new(file.take(metadata.len() - offset));

    // Keep events and the cursor atomic without buffering a whole session in RAM.
    let savepoint = transaction.savepoint()?;
    let mut previous_owners = Vec::new();
    if upgrading {
        previous_owners = clear_upgrading_rollout(&savepoint, path, &discovered, collection_epoch)?;
    } else if rebuild_rollout {
        savepoint.execute(
            "DELETE FROM usage_events WHERE rollout_id = ?1",
            params![rollout_id],
        )?;
    }
    let mut current_offset = offset;
    let mut events_added = 0;
    // A legacy refresh can have started after earlier malformed lines. Recover
    // evidence only for its recorded suffix, never add pre-collection warnings.
    let legacy_count = gaps
        .get(&rollout_id)
        .filter(|g| offset == 0 && committed_end > 0 && g.needs_warning_replay())
        .and_then(RolloutGaps::legacy_warning_count);
    let mut warning_tail = std::collections::VecDeque::new();
    let mut gap = if committed_end == 0 {
        RolloutGaps::default()
    } else {
        gaps.get(&rollout_id).cloned().unwrap_or_default()
    };
    let mut events_skipped = 0;
    let mut inherited_events_skipped = 0;

    loop {
        if current_offset == committed_end && legacy_count == Some(warning_tail.len()) {
            let mut recovered = RolloutGaps {
                pending_boundary: gap.pending_boundary.clone(),
                ..RolloutGaps::default()
            };
            for (message, time) in warning_tail.drain(..) {
                recovered.record(message, time, gap.seen_at_ms);
            }
            if recovered.warnings.iter().map(|w| &w.message).eq(gap
                .warnings
                .iter()
                .take(MAX_WARNINGS_PER_ROLLOUT - 1)
                .map(|w| &w.message))
            {
                gap = recovered;
            }
        }
        let mut line_hasher = prefix_hasher.clone();
        let line = read_bounded_line(&mut reader, MAX_RECORD_LINE_BYTES, |chunk| {
            line_hasher.update(chunk);
        })
        .map_err(|error| format!("读取会话文件失败：{error}"))?;
        if line.bytes_read == 0 {
            break;
        }
        if !line.complete {
            if upgrading {
                return Err("会话日志末行尚未写完。".into());
            }
            break;
        }
        prefix_hasher = line_hasher;
        let before_collection = initial_tail && current_offset == offset;
        // A line already in progress at activation predates collection too.
        let skip_warning = current_offset < warning_start;
        current_offset = current_offset.saturating_add(line.bytes_read as u64);
        if before_collection {
            // Reconstruct model, ordinal, boundary and cumulative usage. The
            // completed line itself must produce neither a charge nor a warning.
            state = rollout_state(path, current_offset, initial_parser_state(&discovered))?;
            continue;
        }
        let trimmed = line.bytes.strip_suffix(b"\n").unwrap_or(&line.bytes);
        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
        if trimmed.is_empty() {
            continue;
        }
        let parsed = if line.truncated || trimmed.len() > MAX_RECORD_LINE_BYTES {
            if oversized_non_usage_record(trimmed) {
                continue;
            }
            if upgrading {
                return Err("会话日志行超过 8 MB。".into());
            }
            state.reply = Default::default();
            Err("跳过超过 8 MB 的会话日志行。".to_owned())
        } else {
            parse_line(trimmed, &mut state)
        };
        match parsed.unwrap_or_else(|message| LineResult::Warning(message, None)) {
            LineResult::Event(event)
                if current_offset <= committed_end
                    && !enrich_speed
                    && !(recheck
                        && event.combined_since_ms.is_some()
                        && activation_at(context.activations, event.occurred_at_ms)
                            .is_some_and(|login| {
                                combined_source(context.activations, &event, login).is_some()
                            })) =>
            {
                // Backfill only an existing, byte-verified event. Never reinsert
                // old tokens or change their pricing or login attribution.
                if enrich_replies
                    && event.reply.is_some()
                    && event.occurred_at_ms >= collection_epoch
                {
                    record_output_sample(
                        &savepoint,
                        &event_id(&rollout_id, &event),
                        &event,
                        collection_epoch,
                    )?;
                }
            }
            LineResult::Event(event) => {
                if event.occurred_at_ms < collection_epoch
                    || (enrich_speed
                        && event.occurred_at_ms < now_utc_ms.saturating_sub(USAGE_RETENTION_MS))
                {
                    events_skipped += 1;
                } else if insert_event(
                    &savepoint,
                    &rollout_id,
                    &event,
                    context,
                    current_offset <= committed_end,
                )? {
                    events_added += 1;
                }
            }
            LineResult::Ignored => {}
            LineResult::SkippedInheritedUsage => {
                if current_offset <= committed_end && skip_warning {
                    continue;
                }
                events_skipped += 1;
                inherited_events_skipped += 1;
            }
            LineResult::Warning(message, time) => {
                if upgrading {
                    return Err(message.into());
                }
                if current_offset <= committed_end && skip_warning {
                    if let Some(count) = legacy_count {
                        if warning_tail.len() == count {
                            warning_tail.pop_front();
                        }
                        warning_tail.push_back((message, time));
                    }
                    continue;
                }
                events_skipped += 1;
                gap.record(message, time, now_utc_ms);
            }
        }
    }

    if reader.get_ref().limit() != 0 {
        return Err("读取会话文件时文件被截短，下次扫描将重试。".into());
    }
    if !upgrading && new_path_owner {
        // Detach only the path. Keep the prefix digest so an old ID that
        // reappears elsewhere can still detect rewrites and rebuild its events.
        previous_owners = savepoint.prepare_cached(
            "UPDATE usage_cursors SET last_path='' WHERE last_path=?1 AND rollout_id<>?2 RETURNING rollout_id"
        )?.query_map(params![path.display().to_string(),rollout_id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
    }
    savepoint.execute(
        UPSERT_USAGE_CURSOR_SQL,
        params![
            rollout_id,
            path.display().to_string(),
            i64::try_from(current_offset).map_err(|_| "会话文件游标超过数据库范围。")?,
            i64::try_from(state.next_event_ordinal)
                .map_err(|_| "Token 事件序号超过数据库范围。")?,
            state.model,
            state.model_provider,
            i64::from(usage_boundary_passed(state.usage_boundary)),
            usage_boundary_code(state.usage_boundary),
            subagent_boundary_mode(&discovered),
            i64::try_from(metadata.len()).map_err(|_| "会话文件大小超过数据库范围。")?,
            file_modified_at_ms,
            prefix_hasher.finalize_hex(),
            now_utc_ms,
            serde_json::to_string(&state.last_cumulative_usage)
                .map_err(|error| format!("保存累计 Token 基线失败：{error}"))?,
            serde_json::to_string(&CursorContext {
                speed: state.speed,
                reply: Some(state.reply),
                pre_collection_bytes,
            })
            .map_err(|error| format!("保存订阅速度状态失败：{error}"))?,
        ],
    )?;
    savepoint.commit()?;

    // Mutate the in-memory index only after the matching cursor has committed.
    // A failed replay leaves the original evidence intact.
    rechecks.remove(path);
    pending_accounts.remove(&rollout_id);
    for owner in previous_owners {
        gaps.remove(&owner);
    }
    gaps.remove(&rollout_id);
    if !matches!(
        state.usage_boundary,
        UsageBoundaryState::AwaitingSubagentTaskStart
            | UsageBoundaryState::AwaitingSubagentBoundaryMarker
    ) {
        gap.pending_boundary = None;
    } else if inherited_events_skipped > 0 {
        gap.seen_at_ms = now_utc_ms;
        gap.pending_boundary = Some(UsageWarning {
            path: Some(path.display().to_string()),
            message: PENDING_BOUNDARY_WARNING.into(),
        });
    }
    if !gap.warnings.is_empty() || gap.pending_boundary.is_some() {
        gap.scope_checked = true;
        for warning in gap
            .warnings
            .iter_mut()
            .chain(gap.pending_boundary.iter_mut())
        {
            warning.path = Some(path.display().to_string());
        }
        gaps.insert(rollout_id, gap);
    }
    Ok(FileRefreshResult {
        events_added,
        events_skipped,
        file_skipped: false,
        warnings: vec![],
    })
}

fn file_modified_at_ms(metadata: &fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|value| i64::try_from(value.as_millis()).ok())
}

trait Sha256Hex {
    fn finalize_hex(self) -> String;
}

impl Sha256Hex for Sha256 {
    fn finalize_hex(self) -> String {
        format!("{:x}", self.finalize())
    }
}

fn rollout_prefix_hasher(path: &Path, length: u64) -> Result<(Sha256, bool), String> {
    let file = File::open(path).map_err(|error| format!("无法打开会话文件：{error}"))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file.take(length));
    let mut hasher = Sha256::new();
    let mut inside_line = false;
    loop {
        let bytes = reader
            .fill_buf()
            .map_err(|error| format!("验证会话文件前缀失败：{error}"))?;
        if bytes.is_empty() {
            break;
        }
        inside_line = !bytes.ends_with(b"\n");
        hasher.update(bytes);
        let length = bytes.len();
        reader.consume(length);
    }
    if reader.get_ref().limit() != 0 {
        return Err("验证会话文件前缀时文件长度发生变化。".into());
    }
    Ok((hasher, inside_line))
}

fn initial_parser_state(discovered: &DiscoveredRollout) -> ParserState {
    ParserState {
        rollout_id: Some(discovered.rollout_id.clone()),
        model_provider: discovered.model_provider.clone(),
        model: None,
        next_event_ordinal: 0,
        usage_boundary: if discovered.is_subagent {
            UsageBoundaryState::AwaitingSubagentTaskStart
        } else {
            UsageBoundaryState::Regular
        },
        boundary_marker_required: discovered.boundary_marker_required,
        last_cumulative_usage: None,
        speed: Default::default(),
        reply: Default::default(),
        parent_rollout_id: discovered.parent_rollout_id.clone(),
    }
}

fn committed_prefix_matches(
    connection: &Connection,
    path: &Path,
    discovered: &DiscoveredRollout,
    cursor: &StoredCursor,
    collection_epoch: i64,
    hasher: &mut Sha256,
    reroute: Option<&str>,
) -> Result<bool, String> {
    let file = File::open(path).map_err(|error| format!("无法打开会话文件：{error}"))?;
    let mut reader = BufReader::new(file);
    let mut state = initial_parser_state(discovered);
    let mut offset = 0u64;
    let mut statement = connection
        .prepare(
            "SELECT e.event_ordinal, e.event_id, e.model_provider, s.event_id IS NOT NULL,
                    s.requested_tier, s.actual_tier, s.plan_type, s.free_review, s.complete
               FROM usage_events e LEFT JOIN subscription_usage s USING(event_id)
              WHERE e.rollout_id = ?1 ORDER BY e.event_ordinal",
        )
        .map_err(|error| format!("读取待验证会话用量失败：{error}"))?;
    let mut stored_events = statement
        .query_map(params![discovered.rollout_id], |row| {
            let speed = if reroute.is_some() && row.get::<_, bool>(3)? {
                Some((
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, bool>(7)?,
                    row.get::<_, bool>(8)?,
                ))
            } else {
                None
            };
            Ok((
                i64_to_u64(row.get(0)?)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                speed,
            ))
        })
        .map_err(|error| format!("验证会话用量失败：{error}"))?;

    let mut original_routes = (false, false);
    while offset < cursor.byte_offset {
        let line = read_bounded_line(&mut reader, MAX_RECORD_LINE_BYTES, |chunk| {
            hasher.update(chunk)
        })
        .map_err(|error| format!("验证会话文件前缀失败：{error}"))?;
        if line.bytes_read == 0
            || !line.complete
            || offset.saturating_add(line.bytes_read as u64) > cursor.byte_offset
        {
            return Ok(false);
        }
        offset = offset.saturating_add(line.bytes_read as u64);
        let trimmed = line.bytes.strip_suffix(b"\n").unwrap_or(&line.bytes);
        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
        if reroute.is_some() && (line.truncated || trimmed.len() > MAX_RECORD_LINE_BYTES) {
            return Ok(false);
        }
        if trimmed.is_empty() || line.truncated || trimmed.len() > MAX_RECORD_LINE_BYTES {
            continue;
        }
        let parsed = parse_line(trimmed, &mut state);
        if reroute.is_some()
            && (matches!(parsed, Err(_) | Ok(LineResult::Warning(..)))
                || state.model_provider.as_deref() != reroute)
        {
            return Ok(false);
        }
        if let Ok(LineResult::Event(event)) = parsed {
            if event.occurred_at_ms >= collection_epoch {
                let stored = stored_events
                    .next()
                    .transpose()
                    .map_err(|error| format!("验证会话用量失败：{error}"))?;
                let Some((ordinal, id, route, speed)) = stored else {
                    return Ok(false);
                };
                if ordinal != event.ordinal || id != event_id(&discovered.rollout_id, &event) {
                    return Ok(false);
                }
                if reroute.is_some() {
                    match route.as_deref() {
                        Some("openai") => original_routes.0 = true,
                        Some("custom") => original_routes.1 = true,
                        _ => return Ok(false),
                    }
                    if let Some(old) = speed {
                        if old
                            != (
                                event.requested_tier,
                                event.actual_tier,
                                event.plan_type,
                                event.free_review,
                                event.quality == crate::usage_log::UsageQuality::Complete,
                            )
                        {
                            return Ok(false);
                        }
                    }
                }
            }
        }
    }

    let expected_boundary = if discovered.is_subagent {
        usage_boundary_from_cursor(cursor.usage_boundary, cursor.usage_boundary_passed)
    } else {
        UsageBoundaryState::Regular
    };
    if state.rollout_id.as_deref() != Some(discovered.rollout_id.as_str())
        || state.model != cursor.last_model
        || (reroute.is_none() && state.model_provider != cursor.last_model_provider)
        || (reroute.is_some()
            && (original_routes != (true, true)
                || state.last_cumulative_usage != cursor.last_cumulative_usage
                || Some(&state.speed) != cursor.context.as_ref().map(|context| &context.speed)))
        || state.next_event_ordinal != cursor.next_event_ordinal
        || state.usage_boundary != expected_boundary
    {
        return Ok(false);
    }

    stored_events
        .next()
        .transpose()
        .map(|extra| extra.is_none())
        .map_err(|error| format!("验证会话用量失败：{error}"))
}

fn rollout_state(path: &Path, length: u64, mut state: ParserState) -> Result<ParserState, String> {
    let file = File::open(path).map_err(|error| format!("无法打开会话文件：{error}"))?;
    let mut reader = BufReader::new(file.take(length));
    loop {
        let line = read_bounded_line(&mut reader, MAX_RECORD_LINE_BYTES, |_| {})
            .map_err(|error| format!("读取子任务边界失败：{error}"))?;
        if !line.complete {
            if reader.get_ref().limit() != 0 {
                return Err("重读会话上下文时文件被截短，下次扫描将重试。".into());
            }
            return Ok(state);
        }
        if line.truncated {
            continue;
        }
        let line = line.bytes.strip_suffix(b"\n").unwrap_or(&line.bytes);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.len() > MAX_RECORD_LINE_BYTES {
            continue;
        }
        let _ = parse_line(line, &mut state);
    }
}

fn usage_boundary_code(value: UsageBoundaryState) -> i64 {
    match value {
        UsageBoundaryState::Regular => 0,
        UsageBoundaryState::AwaitingSubagentTaskStart => 1,
        UsageBoundaryState::AwaitingSubagentBoundaryMarker => 2,
        UsageBoundaryState::Started => 3,
    }
}

fn usage_boundary_from_cursor(code: i64, passed: bool) -> UsageBoundaryState {
    match code {
        1 => UsageBoundaryState::AwaitingSubagentTaskStart,
        2 => UsageBoundaryState::AwaitingSubagentBoundaryMarker,
        3 => UsageBoundaryState::Started,
        _ if passed => UsageBoundaryState::Started,
        _ => UsageBoundaryState::AwaitingSubagentTaskStart,
    }
}

fn usage_boundary_passed(value: UsageBoundaryState) -> bool {
    matches!(
        value,
        UsageBoundaryState::Regular | UsageBoundaryState::Started
    )
}

fn subagent_boundary_mode(discovered: &DiscoveredRollout) -> i64 {
    if !discovered.is_subagent {
        0
    } else if discovered.boundary_marker_required {
        1
    } else {
        2
    }
}

fn discover_rollout(path: &Path) -> Result<Option<DiscoveredRollout>, String> {
    let file = File::open(path).map_err(|error| format!("无法打开会话文件：{error}"))?;
    let mut reader = BufReader::new(file);
    let mut lines = Vec::<Vec<u8>>::new();
    let mut scanned = 0usize;
    loop {
        if scanned >= MAX_METADATA_SCAN_BYTES {
            break;
        }
        let line = read_bounded_line(&mut reader, MAX_METADATA_SCAN_BYTES, |_| {})
            .map_err(|error| format!("读取会话元数据失败：{error}"))?;
        if line.bytes_read == 0 {
            break;
        }
        scanned = scanned.saturating_add(line.bytes_read);
        if !line.complete {
            break;
        }
        if !line.truncated {
            lines.push(line.bytes);
        }
    }
    let boundary_marker_required = lines.iter().any(|line| is_inter_agent_trigger_line(line));
    let mut state = ParserState {
        boundary_marker_required,
        ..ParserState::default()
    };
    for line in lines {
        let _ = parse_line(&line, &mut state);
        // Later settings in the look-ahead buffer are not the initial
        // provider. The actual scan applies them in stream order.
        if state.rollout_id.is_some() {
            break;
        }
    }
    let Some(rollout_id) = state.rollout_id else {
        return Ok(None);
    };
    let is_subagent = state.usage_boundary != UsageBoundaryState::Regular;
    // Paginated logs share a logical ID but have independent physical cursors.
    // Only trust a filename identity when its logical UUID matches the header.
    let physical_id = provider_sync::rollout_ids_from_path(path)
        .ok()
        .filter(|(logical, _)| logical == &rollout_id)
        .map(|(_, physical)| physical)
        .unwrap_or_else(|| rollout_id.clone());
    Ok(Some(DiscoveredRollout {
        rollout_id: physical_id,
        logical_rollout_id: rollout_id,
        model_provider: state.model_provider,
        is_subagent,
        boundary_marker_required: is_subagent && boundary_marker_required,
        parent_rollout_id: state.parent_rollout_id,
    }))
}

fn load_cursor(connection: &Connection, rollout_id: &str) -> Result<Option<StoredCursor>, String> {
    connection
        .query_row(
            "SELECT last_path, byte_offset, next_event_ordinal, last_model,
                    last_model_provider, usage_boundary_passed, usage_boundary_state,
                    subagent_boundary_mode, file_length, file_modified_at_ms, prefix_sha256, last_cumulative_usage, speed_state
             FROM usage_cursors WHERE rollout_id = ?1",
            params![rollout_id],
            |row| {
                let byte_offset = i64_to_u64(row.get::<_, i64>(1)?)?;
                let next_event_ordinal = i64_to_u64(row.get::<_, i64>(2)?)?;
                Ok(StoredCursor {
                    last_path: row.get(0)?,
                    byte_offset,
                    next_event_ordinal,
                    last_model: row.get(3)?,
                    last_model_provider: row.get(4)?,
                    usage_boundary_passed: row.get::<_, i64>(5)? != 0,
                    usage_boundary: row.get(6)?,
                    subagent_boundary_mode: row.get(7)?,
                    file_length: i64_to_u64(row.get::<_, i64>(8)?)?,
                    file_modified_at_ms: row.get(9)?,
                    prefix_sha256: row.get(10)?,
                    last_cumulative_usage: row.get::<_, Option<String>>(11)?
                        .map(|value| serde_json::from_str(&value).map_err(|error|
                            rusqlite::Error::FromSqlConversionFailure(11, rusqlite::types::Type::Text, Box::new(error))))
                        .transpose()?.flatten(),
                    context: row.get::<_, Option<String>>(12)?
                        .map(|value| serde_json::from_str(&value).map_err(|error|
                            rusqlite::Error::FromSqlConversionFailure(12, rusqlite::types::Type::Text, Box::new(error))))
                        .transpose()?,
                })
            },
        )
        .optional()
        .map_err(|error| format!("读取本机用量游标失败：{error}"))
}

fn unchanged_cursor_matches(
    connection: &Connection,
    path: &Path,
    file_length: u64,
    modified_at_ms: Option<i64>,
    pending_accounts: &BTreeSet<String>,
) -> Result<bool, String> {
    let file_length = i64::try_from(file_length).map_err(|_| "会话文件大小超过数据库范围。")?;
    connection
        .query_row(
            "SELECT rollout_id FROM usage_cursors
             WHERE last_path = ?1
               AND file_length = ?2
               AND file_modified_at_ms IS ?3
               AND prefix_sha256 IS NOT NULL
               AND (json_type(speed_state,'$.reply')='object' OR NOT EXISTS (
                     SELECT 1 FROM usage_events e WHERE e.rollout_id=usage_cursors.rollout_id
                     AND e.output_tokens>e.reasoning_output_tokens))
               AND (speed_state IS NOT NULL OR NOT EXISTS (
                     SELECT 1 FROM usage_events e JOIN subscription_usage s USING (event_id)
                     WHERE e.rollout_id=usage_cursors.rollout_id))
             LIMIT 1",
            params![path.display().to_string(), file_length, modified_at_ms],
            |row| {
                Ok(pending_accounts.is_empty()
                    || !pending_accounts.contains(&row.get::<_, String>(0)?))
            },
        )
        .optional()
        .map(|value| value.unwrap_or(false))
        .map_err(|error| format!("读取本机用量文件游标失败：{error}"))
}

fn load_activations(connection: &Connection) -> anyhow::Result<Vec<ActivationSnapshot>> {
    let mut statement = connection.prepare(
        "SELECT effective_at_ms, source_kind, provider_id, account_id,
                model_provider, display_name_snapshot, auth_source
         FROM activation_history
         WHERE status = 'confirmed'
         ORDER BY effective_at_ms ASC, created_at_ms ASC, rowid ASC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(ActivationSnapshot {
            effective_at_ms: row.get(0)?,
            source_kind: parse_source_kind(&row.get::<_, String>(1)?),
            provider_id: row.get(2)?,
            account_id: row.get(3)?,
            model_provider: row.get(4)?,
            display_name_snapshot: row.get(5)?,
            auth_source: row.get(6)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn load_pricing_rule_records(connection: &Connection) -> anyhow::Result<Vec<PricingRuleRecord>> {
    let mut statement = connection.prepare(
        "SELECT id, version, active, scope_kind, provider_id, account_id,
                model_pattern, match_kind, billing_mode,
                input_microusd_per_million, cached_read_microusd_per_million,
                cache_write_microusd_per_million, output_microusd_per_million,
                request_fee_microusd, cache_write_included_in_input,
                effective_from_ms
         FROM pricing_rules
         WHERE active = 1",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(PricingRuleRecord {
            id: row.get(0)?,
            version: row.get(1)?,
            active: row.get::<_, i64>(2)? != 0,
            scope_kind: parse_pricing_scope(&row.get::<_, String>(3)?),
            provider_id: row.get(4)?,
            account_id: row.get(5)?,
            model_pattern: row.get(6)?,
            match_kind: parse_pricing_match(&row.get::<_, String>(7)?),
            billing_mode: parse_billing_mode(&row.get::<_, String>(8)?),
            input_microusd_per_million: row.get(9)?,
            cached_read_microusd_per_million: row.get(10)?,
            cache_write_microusd_per_million: row.get(11)?,
            output_microusd_per_million: row.get(12)?,
            request_fee_microusd: row.get(13)?,
            cache_write_included_in_input: row.get::<_, i64>(14)? != 0,
            effective_from_ms: row.get(15)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn load_official_catalog(
    connection: &Connection,
) -> anyhow::Result<Option<OfficialPricingCatalog>> {
    let json = connection
        .query_row(
            "SELECT normalized_json FROM official_pricing_catalogs
             WHERE active = 1 ORDER BY fetched_at_ms DESC LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    json.map(|value| serde_json::from_str(&value).map_err(Into::into))
        .transpose()
}

fn load_pricing_rule_dtos(connection: &Connection) -> Result<Vec<PricingRule>, AppError> {
    let mut statement = connection
        .prepare(
            "SELECT id, version, active, scope_kind, provider_id, account_id,
                    model_pattern, match_kind, billing_mode,
                    input_microusd_per_million, cached_read_microusd_per_million,
                    cache_write_microusd_per_million, output_microusd_per_million,
                    request_fee_microusd, cache_write_included_in_input,
                    effective_from_ms, created_at_ms, updated_at_ms
             FROM pricing_rules ORDER BY updated_at_ms DESC, version DESC",
        )
        .map_err(|error| AppError::Internal(format!("读取美元价格规则失败：{error}")))?;
    let rows = statement
        .query_map([], |row| {
            Ok(PricingRule {
                id: row.get(0)?,
                version: i64_to_u64(row.get(1)?)?,
                active: row.get::<_, i64>(2)? != 0,
                scope_kind: parse_pricing_scope(&row.get::<_, String>(3)?),
                provider_id: row.get(4)?,
                account_id: row.get(5)?,
                model_pattern: row.get(6)?,
                match_kind: parse_pricing_match(&row.get::<_, String>(7)?),
                billing_mode: parse_billing_mode(&row.get::<_, String>(8)?),
                input_usd_per_million: microusd_to_usd(row.get(9)?),
                cached_read_usd_per_million: microusd_to_usd(row.get(10)?),
                cache_write_usd_per_million: microusd_to_usd(row.get(11)?),
                output_usd_per_million: microusd_to_usd(row.get(12)?),
                request_fee_usd: microusd_to_usd(row.get(13)?),
                cache_write_included_in_input: row.get::<_, i64>(14)? != 0,
                effective_from_ms: row.get(15)?,
                created_at_ms: row.get(16)?,
                updated_at_ms: row.get(17)?,
            })
        })
        .map_err(|error| AppError::Internal(format!("读取美元价格规则失败：{error}")))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| AppError::Internal(format!("读取美元价格规则失败：{error}")))
}

fn normalize_pricing_input(
    mut input: SavePricingRule,
    now: i64,
) -> Result<(PricingRule, PricingRuleRecord), AppError> {
    if input.billing_mode == BillingMode::Subscription {
        return Err(AppError::InvalidConfig(
            "订阅制价格规则已不再支持，请选择按 Token 计价或不计价。".into(),
        ));
    }
    input.model_pattern = input.model_pattern.trim().to_owned();
    if input.scope_kind == PricingScopeKind::ProviderDefault {
        input.model_pattern = "*".into();
    } else if input.model_pattern.is_empty() {
        return Err(AppError::InvalidConfig("请填写模型匹配规则。".into()));
    }
    match input.scope_kind {
        PricingScopeKind::AccountModel
            if input.account_id.as_deref().unwrap_or_default().is_empty() =>
        {
            return Err(AppError::InvalidConfig(
                "账号级价格规则缺少账号 ID。".into(),
            ));
        }
        PricingScopeKind::ProviderModel | PricingScopeKind::ProviderDefault
            if input.provider_id.as_deref().unwrap_or_default().is_empty() =>
        {
            return Err(AppError::InvalidConfig(
                "服务级价格规则缺少 Provider ID。".into(),
            ));
        }
        _ => {}
    }
    if input.scope_kind == PricingScopeKind::GlobalModel {
        input.provider_id = None;
        input.account_id = None;
    }
    let input_microusd_per_million =
        parse_optional_price(input.input_usd_per_million.as_deref(), "输入")?;
    let cached_read_microusd_per_million =
        parse_optional_price(input.cached_read_usd_per_million.as_deref(), "缓存读取")?;
    let cache_write_microusd_per_million =
        parse_optional_price(input.cache_write_usd_per_million.as_deref(), "缓存写入")?;
    let output_microusd_per_million =
        parse_optional_price(input.output_usd_per_million.as_deref(), "输出")?;
    let request_fee_microusd =
        parse_optional_price(input.request_fee_usd.as_deref(), "请求固定费")?;
    input.input_usd_per_million = microusd_to_usd(input_microusd_per_million);
    input.cached_read_usd_per_million = microusd_to_usd(cached_read_microusd_per_million);
    input.cache_write_usd_per_million = microusd_to_usd(cache_write_microusd_per_million);
    input.output_usd_per_million = microusd_to_usd(output_microusd_per_million);
    input.request_fee_usd = microusd_to_usd(request_fee_microusd);
    input.effective_from_ms = if input.effective_from_ms > 0
        || (input.effective_from_ms == 0 && !input.id.trim().is_empty())
    {
        input.effective_from_ms
    } else {
        now
    };
    let internal = PricingRuleRecord {
        id: input.id.clone(),
        version: i64::try_from(input.version).unwrap_or_default(),
        active: true,
        scope_kind: input.scope_kind,
        provider_id: input.provider_id.clone(),
        account_id: input.account_id.clone(),
        model_pattern: input.model_pattern.clone(),
        match_kind: input.match_kind,
        billing_mode: input.billing_mode,
        input_microusd_per_million,
        cached_read_microusd_per_million,
        cache_write_microusd_per_million,
        output_microusd_per_million,
        request_fee_microusd,
        cache_write_included_in_input: input.cache_write_included_in_input,
        effective_from_ms: input.effective_from_ms,
    };
    Ok((input, internal))
}

fn parse_optional_price(value: Option<&str>, label: &str) -> Result<Option<i64>, AppError> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let parsed = parse_usd_microusd(value)
        .map_err(|error| AppError::InvalidConfig(format!("{label}价格无效：{error}")))?;
    if parsed > 1_000_000_000_000 {
        return Err(AppError::InvalidConfig(format!(
            "{label}价格超过允许上限。"
        )));
    }
    Ok(Some(parsed))
}

fn microusd_to_usd(value: Option<i64>) -> Option<String> {
    let value = value?;
    if value < 0 {
        return None;
    }
    let whole = value / 1_000_000;
    let fraction = value % 1_000_000;
    if fraction == 0 {
        return Some(whole.to_string());
    }
    let fraction = format!("{fraction:06}").trim_end_matches('0').to_owned();
    Some(format!("{whole}.{fraction}"))
}

fn activation_at(activations: &[ActivationSnapshot], time: i64) -> Option<&ActivationSnapshot> {
    let index = activations.partition_point(|activation| activation.effective_at_ms <= time);
    index
        .checked_sub(1)
        .and_then(|index| activations.get(index))
}

fn resolve_activation(
    activations: &[ActivationSnapshot],
    event: &ParsedUsageEvent,
) -> ActivationResolution {
    let Some(activation) = activation_at(activations, event.occurred_at_ms) else {
        return ActivationResolution::Missing;
    };
    // The confirmed activation timeline is the authoritative account source.
    // `model_provider` can be `custom` even when the active account is official
    // (for example, custom model names used through the official session).
    ActivationResolution::Matched(activation.clone())
}

fn source_only_attribution(event: &ParsedUsageEvent) -> AttributionOutcome {
    let Some(source_kind) = classify_model_provider(event.model_provider.as_deref()) else {
        return AttributionOutcome::Unknown;
    };
    match source_kind {
        UsageSourceKind::Official => AttributionOutcome::SourceOnly {
            source_kind,
            display_name: "官方 OpenAI（账号未确认）".into(),
            allows_pricing: true,
        },
        UsageSourceKind::Provider => AttributionOutcome::SourceOnly {
            source_kind,
            display_name: "API 服务（账号未确认）".into(),
            allows_pricing: false,
        },
        UsageSourceKind::Unattributed => AttributionOutcome::Unknown,
    }
}

fn combined_source(
    history: &[ActivationSnapshot],
    event: &ParsedUsageEvent,
    login: &ActivationSnapshot,
) -> Option<UsageSourceKind> {
    let start = event.combined_since_ms?;
    if start == 0 {
        return Some(UsageSourceKind::Unattributed);
    }
    if start >= login.effective_at_ms {
        return None;
    }
    // A rename can add a history row without changing the login. Check every
    // activation in the interval so A → B → A still counts as a switch.
    let Some(first) = history
        .partition_point(|a| a.effective_at_ms <= start)
        .checked_sub(1)
    else {
        return Some(UsageSourceKind::Unattributed);
    };
    let mut changed = false;
    for active in history[first..]
        .iter()
        .take_while(|a| a.effective_at_ms <= event.occurred_at_ms)
    {
        if active.source_kind != login.source_kind {
            // An API login at the end cannot exclude earlier official usage.
            return Some(UsageSourceKind::Unattributed);
        }
        changed |= active.account_id != login.account_id
            || active.provider_id != login.provider_id
            || active.auth_source != login.auth_source
            || active.model_provider != login.model_provider;
    }
    changed.then_some(login.source_kind)
}

fn resolve_attribution(
    activations: &[ActivationSnapshot],
    event: &ParsedUsageEvent,
) -> AttributionOutcome {
    match resolve_activation(activations, event) {
        ActivationResolution::Matched(activation) => {
            combined_source(activations, event, &activation).map_or(
                AttributionOutcome::Confirmed(activation),
                AttributionOutcome::Combined,
            )
        }
        ActivationResolution::Missing => source_only_attribution(event),
    }
}

fn classify_model_provider(value: Option<&str>) -> Option<UsageSourceKind> {
    let value = value?.trim().to_ascii_lowercase();
    match value.as_str() {
        "openai" | "official" | "openai_oauth" | "openai-official" => {
            Some(UsageSourceKind::Official)
        }
        "custom" | "proxy" | "relay" | "openrouter" => Some(UsageSourceKind::Provider),
        _ => None,
    }
}

fn to_internal_usage(event: &ParsedUsageEvent) -> crate::usage_log::TokenUsage {
    event.usage
}

fn parse_pricing_scope(value: &str) -> PricingScopeKind {
    match value {
        "account_model" => PricingScopeKind::AccountModel,
        "provider_model" => PricingScopeKind::ProviderModel,
        "provider_default" => PricingScopeKind::ProviderDefault,
        _ => PricingScopeKind::GlobalModel,
    }
}

fn parse_pricing_match(value: &str) -> PricingMatchKind {
    match value {
        "prefix" => PricingMatchKind::Prefix,
        _ => PricingMatchKind::Exact,
    }
}

fn parse_billing_mode(value: &str) -> BillingMode {
    match value {
        "subscription" => BillingMode::Subscription,
        "unpriced" => BillingMode::Unpriced,
        _ => BillingMode::Token,
    }
}

fn pricing_scope_text(value: PricingScopeKind) -> &'static str {
    match value {
        PricingScopeKind::AccountModel => "account_model",
        PricingScopeKind::ProviderModel => "provider_model",
        PricingScopeKind::GlobalModel => "global_model",
        PricingScopeKind::ProviderDefault => "provider_default",
    }
}

fn pricing_match_text(value: PricingMatchKind) -> &'static str {
    match value {
        PricingMatchKind::Exact => "exact",
        PricingMatchKind::Prefix => "prefix",
    }
}

fn billing_mode_text(value: BillingMode) -> &'static str {
    match value {
        BillingMode::Token => "token",
        BillingMode::Subscription => "subscription",
        BillingMode::Unpriced => "unpriced",
    }
}

fn unpriced_rule_version(rule_id: Option<&str>, rules: &[PricingRuleRecord]) -> Option<i64> {
    rule_id
        .and_then(|id| rules.iter().find(|rule| rule.id == id))
        .map(|rule| rule.version)
}

fn event_cost_status(usage_quality: &str, price: Option<&PricingOutcome>) -> &'static str {
    match price {
        None => "unattributed",
        Some(_) if usage_quality != "complete" => "partial",
        Some(PricingOutcome::Estimated { .. }) => "estimated",
        Some(PricingOutcome::Subscription { .. }) => "subscription",
        Some(PricingOutcome::Unpriced { .. }) => "unpriced",
    }
}

fn record_output_sample(
    connection: &Connection,
    id: &str,
    event: &ParsedUsageEvent,
    collection_epoch: i64,
) -> rusqlite::Result<()> {
    let Some(reply) = event
        .reply
        .as_ref()
        .filter(|r| r.started_ms >= collection_epoch)
    else {
        return Ok(());
    };
    let tier = subscription::speed(
        event
            .actual_tier
            .as_deref()
            .or(event.requested_tier.as_deref()),
    );
    connection
        .prepare_cached(
            "INSERT OR IGNORE INTO usage_output_samples(event_id,tier,confirmed,tokens,duration_ms)
         SELECT event_id,?2,?3,?4,?5 FROM usage_events WHERE event_id=?1",
        )?
        .execute(params![
            id,
            tier,
            event.actual_tier.is_some(),
            reply.tokens.get(),
            reply.duration_ms()
        ])?;
    Ok(())
}

fn insert_event(
    connection: &rusqlite::Connection,
    rollout_id: &str,
    event: &ParsedUsageEvent,
    context: UsageScanContext<'_>,
    enrich_only: bool,
) -> Result<bool, FileRefreshError> {
    let UsageScanContext {
        now_utc_ms: created_at_ms,
        activations,
        pricing_rules,
        official_catalog,
        subscription_catalogs,
        ..
    } = context;
    let event_id = event_id(rollout_id, event);
    let attribution = resolve_attribution(activations, event);
    let sync_subscription = || -> rusqlite::Result<()> {
        record_output_sample(connection, &event_id, event, context.collection_epoch)?;
        match &attribution {
            AttributionOutcome::Confirmed(login)
                if subscription::official_login(login)
                    && subscription::compatible_provider(event.model_provider.as_deref()) =>
            {
                subscription::record(connection, &event_id, login, event, subscription_catalogs)?;
            }
            _ if enrich_only => {
                // A migrated placeholder must not outlive contrary log evidence.
                connection.execute(
                    "DELETE FROM subscription_usage WHERE event_id=?1",
                    [&event_id],
                )?;
            }
            _ => {}
        }
        Ok(())
    };
    if enrich_only {
        if let AttributionOutcome::Combined(source) = &attribution {
            // Detach only the exact, verified event. Replaying a prefix must
            // neither resurrect pruned tokens nor reprice its other rows.
            connection.execute(
                "UPDATE usage_events SET account_id=NULL, provider_id=NULL, source_kind=?3,
                source_name=?2, cost_status='unattributed', estimated_cost_microusd=NULL,
                pricing_rule_id=NULL, pricing_rule_version=NULL, pricing_rule_name=NULL
                WHERE event_id=?1 AND source_kind IN ('official','provider')",
                params![event_id, UNCONFIRMED_DELTA, source_kind_text(*source)],
            )?;
        }
        // record uses INSERT ... SELECT from the original event and login.
        sync_subscription()?;
        return Ok(false);
    }
    let usage_quality = match (event.quality, event.model_provider.is_none()) {
        (crate::usage_log::UsageQuality::Complete, true) => "compatible_fallback",
        (crate::usage_log::UsageQuality::Complete, false) => "complete",
        (crate::usage_log::UsageQuality::Partial, _) => "partial",
        (crate::usage_log::UsageQuality::CompatibleFallback, _) => "compatible_fallback",
    };
    let (source_kind, provider_id, account_id, source_name, pricing) = match &attribution {
        AttributionOutcome::Confirmed(value) => {
            let provider_id = value.provider_id.as_deref();
            let account_id = value.account_id.as_deref();
            (
                source_kind_text(value.source_kind),
                provider_id,
                account_id,
                value.display_name_snapshot.as_str(),
                Some(price_for_source(
                    value.source_kind,
                    pricing_rules,
                    official_catalog,
                    &to_internal_usage(event),
                    &PricingContext {
                        model: &event.model,
                        provider_id,
                        account_id,
                        effective_at_ms: event.occurred_at_ms,
                    },
                )),
            )
        }
        AttributionOutcome::SourceOnly {
            source_kind,
            display_name,
            allows_pricing,
        } => (
            source_kind_text(*source_kind),
            None,
            None,
            display_name.as_str(),
            (*allows_pricing).then(|| {
                price_for_source(
                    *source_kind,
                    pricing_rules,
                    official_catalog,
                    &to_internal_usage(event),
                    &PricingContext {
                        model: &event.model,
                        provider_id: None,
                        account_id: None,
                        effective_at_ms: event.occurred_at_ms,
                    },
                )
            }),
        ),
        AttributionOutcome::Combined(source) => (
            source_kind_text(*source),
            None,
            None,
            UNCONFIRMED_DELTA,
            None,
        ),
        AttributionOutcome::Unknown => ("unattributed", None, None, "未归属", None),
    };
    let cost_status = event_cost_status(usage_quality, pricing.as_ref());
    let (pricing_rule_id, pricing_rule_version, pricing_rule_name, estimated_cost): (
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<i64>,
    ) = match pricing {
        Some(PricingOutcome::Estimated {
            cost_microusd,
            rule_id,
            version,
        }) => (
            Some(rule_id.clone()),
            Some(version),
            pricing_rule_label(Some(&rule_id), pricing_rules),
            Some(cost_microusd),
        ),
        Some(PricingOutcome::Subscription { rule_id, version }) => (
            Some(rule_id.clone()),
            Some(version),
            pricing_rule_label(Some(&rule_id), pricing_rules),
            None,
        ),
        Some(PricingOutcome::Unpriced { rule_id, .. }) => (
            rule_id.clone(),
            unpriced_rule_version(rule_id.as_deref(), pricing_rules),
            pricing_rule_label(rule_id.as_deref(), pricing_rules),
            None,
        ),
        None => (None, None, None, None),
    };
    let affected = connection.execute(
        "INSERT OR IGNORE INTO usage_events(
                event_id, rollout_id, event_ordinal, occurred_at_ms, model,
                model_provider, source_kind, provider_id, account_id, source_name,
                input_tokens, cached_input_tokens, cache_write_input_tokens,
                output_tokens, reasoning_output_tokens, total_tokens, usage_quality,
                pricing_rule_id, pricing_rule_version, pricing_rule_name,
                estimated_cost_microusd, cost_status, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                       ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                       ?18, ?19, ?20, ?21, ?22, ?23)",
        params![
            event_id,
            rollout_id,
            i64::try_from(event.ordinal).map_err(|_| "Token 事件序号超过数据库范围。")?,
            event.occurred_at_ms,
            event.model,
            event.model_provider,
            source_kind,
            provider_id,
            account_id,
            source_name,
            u64_db(event.usage.input_tokens)?,
            u64_db(event.usage.cached_input_tokens)?,
            u64_db(event.usage.cache_write_input_tokens)?,
            u64_db(event.usage.output_tokens)?,
            u64_db(event.usage.reasoning_output_tokens)?,
            u64_db(event.usage.total_tokens)?,
            usage_quality,
            pricing_rule_id,
            pricing_rule_version,
            pricing_rule_name,
            estimated_cost,
            cost_status,
            created_at_ms,
        ],
    )?;
    if affected > 0 {
        sync_subscription()?;
    }
    Ok(affected > 0)
}

fn event_id(rollout_id: &str, event: &ParsedUsageEvent) -> String {
    let mut hasher = Sha256::new();
    hasher.update(rollout_id.as_bytes());
    hasher.update(event.ordinal.to_le_bytes());
    hasher.update(event.occurred_at_ms.to_le_bytes());
    hasher.update(event.model.as_bytes());
    hasher.update(event.usage.input_tokens.to_le_bytes());
    hasher.update(event.usage.cached_input_tokens.to_le_bytes());
    hasher.update(event.usage.cache_write_input_tokens.to_le_bytes());
    hasher.update(event.usage.output_tokens.to_le_bytes());
    hasher.update(event.usage.reasoning_output_tokens.to_le_bytes());
    hasher.update(event.usage.total_tokens.to_le_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn pricing_rule_label(id: Option<&str>, rules: &[PricingRuleRecord]) -> Option<String> {
    let id = id?;
    official_pricing_rule_name(id).or_else(|| {
        rules
            .iter()
            .find(|rule| rule.id == id)
            .map(|rule| rule.model_pattern.clone())
    })
}

fn pricing_rule_labels(rules: &[PricingRuleRecord]) -> HashMap<&str, &str> {
    rules
        .iter()
        .map(|rule| (rule.id.as_str(), rule.model_pattern.as_str()))
        .collect()
}

fn pricing_rule_label_from(id: Option<&str>, labels: &HashMap<&str, &str>) -> Option<String> {
    let id = id?;
    official_pricing_rule_name(id).or_else(|| labels.get(id).map(|label| (*label).to_owned()))
}

#[derive(Debug)]
struct DbTrendRow {
    occurred_at_ms: i64,
    source_kind: UsageSourceKind,
    tokens: TokenBreakdown,
    cost_status: CostStatus,
    estimated_cost_microusd: Option<u64>,
}

fn add_tokens(target: &mut TokenBreakdown, source: &TokenBreakdown) {
    target.input_tokens = target.input_tokens.saturating_add(source.input_tokens);
    target.cached_input_tokens = target
        .cached_input_tokens
        .saturating_add(source.cached_input_tokens);
    target.cache_write_input_tokens = target
        .cache_write_input_tokens
        .saturating_add(source.cache_write_input_tokens);
    target.output_tokens = target.output_tokens.saturating_add(source.output_tokens);
    target.reasoning_output_tokens = target
        .reasoning_output_tokens
        .saturating_add(source.reasoning_output_tokens);
    target.total_tokens = target.total_tokens.saturating_add(source.total_tokens);
}

/// 把单条用量事件累加到按本机自然日或小时分桶的趋势点里（totals 与 trend
/// 共用同一套聚合规则，避免两趟查询产生不同口径）。
fn accumulate_trend_point(
    points: &mut BTreeMap<i64, UsageTrendPoint>,
    occurred_at_ms: i64,
    tokens: &TokenBreakdown,
    cost_status: CostStatus,
    estimated_cost_microusd: Option<u64>,
    source_kind: UsageSourceKind,
    hourly: bool,
) {
    let Some(bucket_start) = (if hourly {
        local_hour_start_ms(occurred_at_ms)
    } else {
        local_day_start_ms(occurred_at_ms)
    }) else {
        return;
    };
    let point = match points.entry(bucket_start) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(UsageTrendPoint {
            day_start_ms: bucket_start,
            tokens: TokenBreakdown::default(),
            requests: 0,
            estimated_cost_microusd: 0,
            unpriced_tokens: 0,
            partial_tokens: 0,
            unattributed_tokens: 0,
        }),
    };
    add_tokens(&mut point.tokens, tokens);
    point.requests = point.requests.saturating_add(1);
    if cost_status == CostStatus::Estimated
        || (cost_status == CostStatus::Partial && estimated_cost_microusd.is_some())
    {
        point.estimated_cost_microusd = point
            .estimated_cost_microusd
            .saturating_add(estimated_cost_microusd.unwrap_or(0));
    }
    if cost_status == CostStatus::Unpriced {
        point.unpriced_tokens = point.unpriced_tokens.saturating_add(tokens.total_tokens);
    }
    if cost_status == CostStatus::Partial {
        point.partial_tokens = point.partial_tokens.saturating_add(tokens.total_tokens);
    }
    if cost_status == CostStatus::Unattributed || source_kind == UsageSourceKind::Unattributed {
        point.unattributed_tokens = point
            .unattributed_tokens
            .saturating_add(tokens.total_tokens);
    }
}

fn range_is_single_local_day(range: &UsageRange) -> bool {
    let Some(start) = Local.timestamp_millis_opt(range.start_at_ms).single() else {
        return false;
    };
    let Some(end) = Local
        .timestamp_millis_opt(range.end_at_ms.saturating_sub(1))
        .single()
    else {
        return false;
    };
    start.date_naive() == end.date_naive()
}

fn local_hour_start_ms(occurred_at_ms: i64) -> Option<i64> {
    let local = Local.timestamp_millis_opt(occurred_at_ms).single()?;
    // 在已有时间点上截断，保留该时间点的 UTC 偏移，避免 DST 回拨时
    // 两个同名小时被合并，也避免把 DST 跳跃时刻错误地当成 UTC 时间。
    local
        .with_minute(0)
        .and_then(|value| value.with_second(0))
        .and_then(|value| value.with_nanosecond(0))
        .map(|value| value.timestamp_millis())
}

fn ensure_hourly_points(points: &mut BTreeMap<i64, UsageTrendPoint>, range: &UsageRange) {
    // Include the last partial hour even when the range starts mid-hour.
    let Some(mut cursor) = local_hour_start_ms(range.start_at_ms) else {
        return;
    };
    while cursor < range.end_at_ms {
        if let Some(bucket_start) = local_hour_start_ms(cursor) {
            points
                .entry(bucket_start)
                .or_insert_with(|| UsageTrendPoint {
                    day_start_ms: bucket_start,
                    tokens: TokenBreakdown::default(),
                    requests: 0,
                    estimated_cost_microusd: 0,
                    unpriced_tokens: 0,
                    partial_tokens: 0,
                    unattributed_tokens: 0,
                });
        }
        let next = cursor.saturating_add(60 * 60 * 1000);
        if next <= cursor {
            break;
        }
        cursor = next;
    }
}

fn local_day_start_ms(occurred_at_ms: i64) -> Option<i64> {
    let local = Local.timestamp_millis_opt(occurred_at_ms).single()?;
    let midnight = local
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("本机日期的午夜时刻应有效");
    Some(
        Local
            .from_local_datetime(&midnight)
            .single()
            .or_else(|| Local.from_local_datetime(&midnight).earliest())
            .map(|value| value.timestamp_millis())
            .unwrap_or_else(|| {
                // 极少数时区在午夜发生 DST 跳变时兜底：直接按当地日期构造。
                midnight.and_utc().timestamp_millis()
            }),
    )
}

fn aggregate_cost_status(aggregate: &UsageAggregate) -> CostStatus {
    if aggregate.requests == 0 {
        CostStatus::Zero
    } else if aggregate.has_unattributed {
        CostStatus::Unattributed
    } else if aggregate.has_partial {
        CostStatus::Partial
    } else if aggregate.has_unpriced {
        CostStatus::Unpriced
    } else if aggregate.has_estimated {
        CostStatus::Estimated
    } else if aggregate.has_subscription {
        CostStatus::Subscription
    } else {
        CostStatus::Unpriced
    }
}

struct UsageAggregateRow {
    key: String,
    requests: u64,
    tokens: TokenBreakdown,
    aggregate_cost_microusd: u64,
    status_cost_microusd: u64,
    unpriced_tokens: u64,
    subscription_tokens: u64,
    partial_tokens: u64,
    unattributed_tokens: u64,
    first_model: String,
    first_source_kind: String,
    first_provider_id: Option<String>,
    first_account_id: Option<String>,
    first_source_name: String,
    first_pricing_rule_name: Option<String>,
    has_estimated: bool,
    has_subscription: bool,
    has_unpriced: bool,
    has_partial: bool,
    has_unattributed: bool,
    has_source_delta: bool,
    resolved_pricing_rule_version: Option<u64>,
}

/// 用 SQL 按 key 聚合范围内全部用量事件（SUM/GROUP BY + 窗口函数取每组首行
/// 元数据），只把“分组数”行载入 Rust，避免把范围内全部事件逐行读入后聚合。
fn query_aggregates(
    connection: &Connection,
    start_ms: i64,
    end_ms: i64,
    group_by: UsageGroupBy,
) -> Result<(BTreeMap<String, UsageAggregate>, UsageTotals), AppError> {
    let canonical_account_expr =
        "COALESCE(identity_map.canonical_account_id, usage_events.account_id)";
    let key_expr = match group_by {
        UsageGroupBy::Model => "('model:' || usage_events.model)".to_string(),
        UsageGroupBy::Account => format!(
            "('account:' || usage_events.source_kind || ':' ||
             COALESCE(usage_events.provider_id, '') || ':' ||
             COALESCE({canonical_account_expr}, 'unattributed'))"
        ),
    };
    let identity_map = r#"WITH identity_map AS (
  SELECT source_kind, provider_id, local_account_id, canonical_account_id
  FROM (
    SELECT source_kind, provider_id, local_account_id, canonical_account_id,
           ROW_NUMBER() OVER (
             PARTITION BY source_kind, provider_id, local_account_id
             ORDER BY created_at_ms DESC, rowid DESC
           ) AS identity_rank
    FROM account_identity_aliases
  )
  WHERE identity_rank = 1
)"#;
    let scope = r#"LEFT JOIN identity_map
    ON identity_map.source_kind = usage_events.source_kind
   AND identity_map.provider_id = CASE
     WHEN usage_events.source_kind = 'official' THEN '__official__'
     WHEN TRIM(COALESCE(usage_events.provider_id, '')) = '' THEN '__missing_provider__'
     ELSE TRIM(usage_events.provider_id)
   END
   AND identity_map.local_account_id = usage_events.account_id
  WHERE usage_events.occurred_at_ms >= ?1
    AND usage_events.occurred_at_ms < ?2"#;
    let sql = format!(
        r#"{identity_map},
ranked AS (
  SELECT
    usage_events.*,
    {canonical_account_expr} AS canonical_account_id,
    {key_expr} AS grp_key,
    ROW_NUMBER() OVER (
      PARTITION BY {key_expr}
      ORDER BY usage_events.occurred_at_ms, usage_events.event_ordinal
    ) AS first_rn
  FROM usage_events
  {scope}
)
SELECT
  grp_key,
  COUNT(*) AS requests,
  COALESCE(SUM(input_tokens), 0) AS input_tokens,
  COALESCE(SUM(cached_input_tokens), 0) AS cached_input_tokens,
  COALESCE(SUM(cache_write_input_tokens), 0) AS cache_write_input_tokens,
  COALESCE(SUM(output_tokens), 0) AS output_tokens,
  COALESCE(SUM(reasoning_output_tokens), 0) AS reasoning_output_tokens,
  COALESCE(SUM(total_tokens), 0) AS total_tokens,
  COALESCE(SUM(estimated_cost_microusd), 0) AS aggregate_cost_microusd,
  COALESCE(SUM(CASE WHEN cost_status = 'estimated'
                     OR (cost_status = 'partial' AND estimated_cost_microusd IS NOT NULL)
                    THEN estimated_cost_microusd ELSE 0 END), 0) AS status_cost_microusd,
  COALESCE(SUM(CASE WHEN cost_status = 'unpriced' THEN total_tokens ELSE 0 END), 0) AS unpriced_tokens,
  COALESCE(SUM(CASE WHEN cost_status = 'subscription' THEN total_tokens ELSE 0 END), 0) AS subscription_tokens,
  COALESCE(SUM(CASE WHEN cost_status = 'partial' THEN total_tokens ELSE 0 END), 0) AS partial_tokens,
  COALESCE(SUM(CASE WHEN cost_status = 'unattributed' OR source_kind = 'unattributed'
                    THEN total_tokens ELSE 0 END), 0) AS unattributed_tokens,
  MAX(CASE WHEN first_rn = 1 THEN model END) AS first_model,
  MAX(CASE WHEN first_rn = 1 THEN source_kind END) AS first_source_kind,
  MAX(CASE WHEN first_rn = 1 THEN provider_id END) AS first_provider_id,
  MAX(CASE WHEN first_rn = 1 THEN canonical_account_id END) AS first_account_id,
  MAX(CASE WHEN first_rn = 1 THEN source_name END) AS first_source_name,
  MAX(CASE WHEN first_rn = 1 THEN pricing_rule_name END) AS first_pricing_rule_name,
  MAX(CASE WHEN cost_status = 'estimated'
                OR (cost_status = 'partial' AND estimated_cost_microusd IS NOT NULL)
           THEN 1 ELSE 0 END) AS has_estimated,
  MAX(CASE WHEN cost_status = 'subscription' THEN 1 ELSE 0 END) AS has_subscription,
  MAX(CASE WHEN cost_status = 'unpriced' THEN 1 ELSE 0 END) AS has_unpriced,
  MAX(CASE WHEN cost_status = 'partial' THEN 1 ELSE 0 END) AS has_partial,
  MAX(CASE WHEN cost_status = 'unattributed' OR source_kind = 'unattributed' THEN 1 ELSE 0 END) AS has_unattributed,
  CASE WHEN ?3 = 1 THEN
    (COUNT(DISTINCT source_kind) > 1
     OR (COUNT(DISTINCT provider_id) + CASE WHEN COUNT(*) > COUNT(provider_id) THEN 1 ELSE 0 END) > 1
     OR (COUNT(DISTINCT canonical_account_id) + CASE WHEN COUNT(*) > COUNT(canonical_account_id) THEN 1 ELSE 0 END) > 1)
  ELSE 0 END AS has_source_delta,
  CASE WHEN COUNT(DISTINCT COALESCE(pricing_rule_version, -1)) = 1
       THEN MAX(pricing_rule_version) ELSE NULL END AS resolved_pricing_rule_version
FROM ranked
GROUP BY grp_key"#,
        canonical_account_expr = canonical_account_expr,
        key_expr = key_expr,
    );
    let is_model_group = group_by == UsageGroupBy::Model;
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| AppError::Internal(format!("读取本机用量失败：{error}")))?;
    let rows = statement
        .query_map(params![start_ms, end_ms, is_model_group], |row| {
            Ok(UsageAggregateRow {
                key: row.get(0)?,
                requests: i64_to_u64(row.get(1)?)?,
                tokens: TokenBreakdown {
                    input_tokens: i64_to_u64(row.get(2)?)?,
                    cached_input_tokens: i64_to_u64(row.get(3)?)?,
                    cache_write_input_tokens: i64_to_u64(row.get(4)?)?,
                    output_tokens: i64_to_u64(row.get(5)?)?,
                    reasoning_output_tokens: i64_to_u64(row.get(6)?)?,
                    total_tokens: i64_to_u64(row.get(7)?)?,
                },
                aggregate_cost_microusd: i64_to_u64(row.get(8)?)?,
                status_cost_microusd: i64_to_u64(row.get(9)?)?,
                unpriced_tokens: i64_to_u64(row.get(10)?)?,
                subscription_tokens: i64_to_u64(row.get(11)?)?,
                partial_tokens: i64_to_u64(row.get(12)?)?,
                unattributed_tokens: i64_to_u64(row.get(13)?)?,
                first_model: row.get(14)?,
                first_source_kind: row.get(15)?,
                first_provider_id: row.get(16)?,
                first_account_id: row.get(17)?,
                first_source_name: row.get(18)?,
                first_pricing_rule_name: row.get(19)?,
                has_estimated: row.get(20)?,
                has_subscription: row.get(21)?,
                has_unpriced: row.get(22)?,
                has_partial: row.get(23)?,
                has_unattributed: row.get(24)?,
                has_source_delta: row.get(25)?,
                resolved_pricing_rule_version: row
                    .get::<_, Option<i64>>(26)?
                    .map(i64_to_u64)
                    .transpose()?,
            })
        })
        .map_err(|error| AppError::Internal(format!("读取本机用量失败：{error}")))?;

    let mut aggregates = BTreeMap::<String, UsageAggregate>::new();
    let mut totals = UsageTotals {
        tokens: TokenBreakdown::default(),
        requests: 0,
        estimated_cost_microusd: 0,
        subscription_tokens: 0,
        unpriced_tokens: 0,
        partial_tokens: 0,
        unattributed_tokens: 0,
    };
    for row in rows {
        let row = row.map_err(|error| AppError::Internal(format!("读取本机用量失败：{error}")))?;
        let multi_source = row.has_source_delta;
        let aggregate = UsageAggregate {
            key: row.key.clone(),
            output_speeds: Vec::new(),
            model: if group_by == UsageGroupBy::Model {
                row.first_model.clone()
            } else {
                "多个模型".into()
            },
            source_kind: if multi_source {
                UsageSourceKind::Unattributed
            } else {
                parse_source_kind(&row.first_source_kind)
            },
            provider_id: if multi_source {
                None
            } else {
                row.first_provider_id.clone()
            },
            account_id: if multi_source {
                None
            } else {
                row.first_account_id.clone()
            },
            source_name: if multi_source {
                "多个账号/来源".into()
            } else {
                row.first_source_name.clone()
            },
            tokens: row.tokens.clone(),
            requests: row.requests,
            estimated_cost_microusd: row.aggregate_cost_microusd,
            has_estimated: row.has_estimated,
            has_subscription: row.has_subscription,
            has_unpriced: row.has_unpriced,
            has_partial: row.has_partial,
            has_unattributed: row.has_unattributed,
            pricing_rule_name: row.first_pricing_rule_name.clone(),
            pricing_rule_version: row.resolved_pricing_rule_version,
        };
        // 各分组互斥且覆盖全范围，按分组累加即得到与逐事件累加一致的总量。
        add_tokens(&mut totals.tokens, &row.tokens);
        totals.requests = totals.requests.saturating_add(row.requests);
        totals.estimated_cost_microusd = totals
            .estimated_cost_microusd
            .saturating_add(row.status_cost_microusd);
        totals.unpriced_tokens = totals.unpriced_tokens.saturating_add(row.unpriced_tokens);
        totals.subscription_tokens = totals
            .subscription_tokens
            .saturating_add(row.subscription_tokens);
        totals.partial_tokens = totals.partial_tokens.saturating_add(row.partial_tokens);
        totals.unattributed_tokens = totals
            .unattributed_tokens
            .saturating_add(row.unattributed_tokens);
        aggregates.insert(aggregate.key.clone(), aggregate);
    }
    // Only timed messages enter this denominator. Reuse the same time and
    // identity filters as the ledger, including merged account aliases.
    if !aggregates.is_empty() {
        let sql = format!(
            "{identity_map}
             SELECT {key_expr} AS grp_key, s.tier, SUM(s.tokens), SUM(s.duration_ms),
                    COUNT(*), SUM(s.confirmed)
             FROM usage_output_samples s JOIN usage_events USING(event_id)
             {scope}
             GROUP BY grp_key, s.tier
             ORDER BY grp_key, CASE s.tier WHEN 'standard' THEN 0 WHEN 'fast' THEN 1
               WHEN 'ultrafast' THEN 2 WHEN 'unknown' THEN 4 ELSE 3 END, s.tier"
        );
        let mut statement = connection.prepare(&sql).map_err(anyhow::Error::from)?;
        let mut rows = statement
            .query(params![start_ms, end_ms])
            .map_err(anyhow::Error::from)?;
        while let Some(row) = rows.next().map_err(anyhow::Error::from)? {
            let key: String = row.get(0).map_err(anyhow::Error::from)?;
            if let Some(group) = aggregates.get_mut(&key) {
                group.output_speeds.push(OutputSpeed {
                    tier: row.get(1).map_err(anyhow::Error::from)?,
                    tokens: row.get(2).map_err(anyhow::Error::from)?,
                    duration_ms: row.get(3).map_err(anyhow::Error::from)?,
                    samples: row.get(4).map_err(anyhow::Error::from)?,
                    confirmed: row.get(5).map_err(anyhow::Error::from)?,
                });
            }
        }
    }
    Ok((aggregates, totals))
}

fn query_models(
    connection: &Connection,
    start_ms: i64,
    end_ms: i64,
) -> Result<Vec<String>, AppError> {
    let mut statement = connection
        .prepare(
            "SELECT DISTINCT model
             FROM usage_events
             WHERE occurred_at_ms >= ?1
               AND occurred_at_ms < ?2
             ORDER BY model",
        )
        .map_err(|error| AppError::Internal(format!("读取用量模型列表失败：{error}")))?;
    let models = statement
        .query_map(params![start_ms, end_ms], |row| row.get::<_, String>(0))
        .map_err(|error| AppError::Internal(format!("读取用量模型列表失败：{error}")))?;
    models
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|error| AppError::Internal(format!("读取用量模型列表失败：{error}")))
}

// A local date is not necessarily 24 hours long. At a midnight gap use the
// first valid local minute. An entirely skipped date has no bucket.
fn daily_bucket_starts(
    first: chrono::NaiveDate,
    last: chrono::NaiveDate,
    resolve: impl Fn(chrono::NaiveDateTime) -> Option<i64>,
) -> Vec<i64> {
    first
        .iter_days()
        .take_while(|day| *day <= last)
        .filter_map(|day| {
            (0..1440).find_map(|minute| resolve(day.and_hms_opt(minute / 60, minute % 60, 0)?))
        })
        .collect()
}

/// 先把范围内的本机自然日/小时桶边界在 Rust 里枚举出来（桶数量远小于事件数），
/// 再让 SQLite 按桶聚合，避免把范围内全部事件载入 Rust；口径与逐事件累加一致。
fn query_trend_points(
    connection: &Connection,
    start_ms: i64,
    end_ms: i64,
    hourly: bool,
) -> Result<BTreeMap<i64, UsageTrendPoint>, AppError> {
    if start_ms >= end_ms {
        return Ok(BTreeMap::new());
    }
    let buckets = if hourly {
        std::iter::successors(local_hour_start_ms(start_ms), |&current| {
            local_hour_start_ms(current.checked_add(3_600_000)?).filter(|&next| next > current)
        })
        .take_while(|&current| current < end_ms)
        .collect()
    } else {
        let local_date = |ms| {
            Local
                .timestamp_millis_opt(ms)
                .single()
                .map(|t| t.date_naive())
        };
        let (Some(first), Some(last)) = (local_date(start_ms), local_date(end_ms - 1)) else {
            return Ok(BTreeMap::new());
        };
        daily_bucket_starts(first, last, |time| {
            Local
                .from_local_datetime(&time)
                .earliest()
                .map(|t| t.timestamp_millis())
        })
    };
    if buckets.is_empty() {
        return Ok(BTreeMap::new());
    }

    let mut sql = String::from(
        "SELECT CASE
",
    );
    let mut values = Vec::<rusqlite::types::Value>::new();
    for (index, bucket) in buckets.iter().enumerate() {
        let bucket_end = buckets.get(index + 1).copied().unwrap_or(end_ms);
        let start_param = index * 2 + 1;
        let end_param = start_param + 1;
        sql.push_str(&format!(
            " WHEN usage_events.occurred_at_ms >= ?{start_param} AND usage_events.occurred_at_ms < ?{end_param} THEN ?{start_param}
"
        ));
        values.push(rusqlite::types::Value::Integer(*bucket));
        values.push(rusqlite::types::Value::Integer(bucket_end));
    }
    let range_start_param = buckets.len() * 2 + 1;
    let range_end_param = range_start_param + 1;
    sql.push_str(
        " ELSE NULL END AS bucket_start_ms,
",
    );
    sql.push_str(&format!(
        "  COUNT(*) AS requests,
           COALESCE(SUM(input_tokens), 0) AS input_tokens,
           COALESCE(SUM(cached_input_tokens), 0) AS cached_input_tokens,
           COALESCE(SUM(cache_write_input_tokens), 0) AS cache_write_input_tokens,
           COALESCE(SUM(output_tokens), 0) AS output_tokens,
           COALESCE(SUM(reasoning_output_tokens), 0) AS reasoning_output_tokens,
           COALESCE(SUM(total_tokens), 0) AS total_tokens,
           COALESCE(SUM(CASE WHEN cost_status = 'estimated' OR (cost_status = 'partial' AND estimated_cost_microusd IS NOT NULL) THEN estimated_cost_microusd ELSE 0 END), 0) AS estimated_cost_microusd,
           COALESCE(SUM(CASE WHEN cost_status = 'unpriced' THEN total_tokens ELSE 0 END), 0) AS unpriced_tokens,
           COALESCE(SUM(CASE WHEN cost_status = 'partial' THEN total_tokens ELSE 0 END), 0) AS partial_tokens,
           COALESCE(SUM(CASE WHEN cost_status = 'unattributed' OR source_kind = 'unattributed' THEN total_tokens ELSE 0 END), 0) AS unattributed_tokens
     FROM usage_events
    WHERE usage_events.occurred_at_ms >= ?{range_start_param}
      AND usage_events.occurred_at_ms < ?{range_end_param}
    GROUP BY bucket_start_ms",
    ));
    values.push(rusqlite::types::Value::Integer(start_ms));
    values.push(rusqlite::types::Value::Integer(end_ms));

    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| AppError::Internal(format!("读取本机用量趋势失败：{error}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            Ok(UsageTrendPoint {
                day_start_ms: row.get::<_, i64>(0)?,
                requests: i64_to_u64(row.get(1)?)?,
                tokens: TokenBreakdown {
                    input_tokens: i64_to_u64(row.get(2)?)?,
                    cached_input_tokens: i64_to_u64(row.get(3)?)?,
                    cache_write_input_tokens: i64_to_u64(row.get(4)?)?,
                    output_tokens: i64_to_u64(row.get(5)?)?,
                    reasoning_output_tokens: i64_to_u64(row.get(6)?)?,
                    total_tokens: i64_to_u64(row.get(7)?)?,
                },
                estimated_cost_microusd: i64_to_u64(row.get(8)?)?,
                unpriced_tokens: i64_to_u64(row.get(9)?)?,
                partial_tokens: i64_to_u64(row.get(10)?)?,
                unattributed_tokens: i64_to_u64(row.get(11)?)?,
            })
        })
        .map_err(|error| AppError::Internal(format!("读取本机用量趋势失败：{error}")))?;
    let mut points = BTreeMap::<i64, UsageTrendPoint>::new();
    for row in rows {
        let row =
            row.map_err(|error| AppError::Internal(format!("读取本机用量趋势失败：{error}")))?;
        points.insert(row.day_start_ms, row);
    }
    Ok(points)
}

fn parse_source_kind(value: &str) -> UsageSourceKind {
    match value {
        "official" => UsageSourceKind::Official,
        "provider" => UsageSourceKind::Provider,
        _ => UsageSourceKind::Unattributed,
    }
}

fn source_kind_text(value: UsageSourceKind) -> &'static str {
    match value {
        UsageSourceKind::Official => "official",
        UsageSourceKind::Provider => "provider",
        UsageSourceKind::Unattributed => "unattributed",
    }
}

fn parse_cost_status(value: &str) -> CostStatus {
    match value {
        "estimated" => CostStatus::Estimated,
        "subscription" => CostStatus::Subscription,
        "unpriced" => CostStatus::Unpriced,
        "partial" => CostStatus::Partial,
        "zero" => CostStatus::Zero,
        _ => CostStatus::Unattributed,
    }
}

fn i64_to_u64(value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Integer,
            Box::new(std::fmt::Error),
        )
    })
}

fn u64_db(value: u64) -> Result<i64, String> {
    i64::try_from(value).map_err(|_| "Token 数超过 SQLite 整数范围。".into())
}

#[cfg(test)]
mod tests {
    use super::{
        ActivationSnapshot, COLLECTION_EPOCH_METADATA_KEY, UsageLedger, file_modified_at_ms,
        read_bounded_line, scaled_quota_estimate,
    };
    use crate::models::{
        ActivationRecord, AppError, BillingMode, CostStatus, PricingMatchKind, PricingScopeKind,
        SavePricingRule, UsageGroupBy, UsageQuery, UsageRange, UsageSourceKind,
    };
    use crate::official_pricing::build_catalog;
    use crate::usage_log::{ParsedUsageEvent, TokenUsage, UsageQuality};
    use chrono::DateTime;
    use rusqlite::params;
    use std::{fs, io::Cursor, path::Path, sync::mpsc, thread, time::Duration};

    #[test]
    fn bounded_line_drains_oversized_records_without_retaining_them() {
        let mut reader = Cursor::new(b"abcdef\nnext\n");
        let mut consumed = Vec::new();
        let oversized =
            read_bounded_line(&mut reader, 4, |chunk| consumed.extend_from_slice(chunk)).unwrap();

        assert_eq!(oversized.bytes_read, 7);
        assert!(oversized.complete);
        assert!(oversized.truncated);
        assert_eq!(oversized.bytes.len(), 6);
        assert_eq!(consumed, b"abcdef\n");

        let next = read_bounded_line(&mut reader, 4, |_| {}).unwrap();
        assert_eq!(next.bytes, b"next\n");
        assert!(!next.truncated);
    }

    pub(super) fn rollout_prefix() -> &'static str {
        concat!(
            r#"{"type":"session_meta","payload":{"id":"rollout-ledger","model_provider":"openai"}}"#,
            "\n",
            r#"{"type":"turn_context","payload":{"model":"gpt-5.6-sol"}}"#,
            "\n",
        )
    }

    fn rollout_event() -> &'static str {
        concat!(
            r#"{"type":"turn_context","payload":{"model":"gpt-5.6-sol"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T10:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":20,"cache_write_input_tokens":3,"output_tokens":8,"reasoning_output_tokens":2,"total_tokens":108}}}}"#,
            "\n",
        )
    }

    fn rollout_event_later() -> &'static str {
        concat!(
            r#"{"type":"turn_context","payload":{"model":"gpt-5.6-sol"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T10:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":20,"cache_write_input_tokens":3,"output_tokens":8,"reasoning_output_tokens":2,"total_tokens":108}}}}"#,
            "\n",
        )
    }

    fn provider_switch_event() -> &'static str {
        concat!(
            r#"{"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"model":"gpt-5.6-luna","model_provider_id":"custom"}}}"#,
            "\n",
            r#"{"type":"turn_context","payload":{"model":"gpt-5.6-luna"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-02T04:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":11,"output_tokens":4,"total_tokens":15}}}}"#,
            "\n",
        )
    }

    fn subagent_metadata() -> &'static str {
        r#"{"type":"session_meta","payload":{"id":"subagent-ledger","model_provider":"openai","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent-ledger"}}}}}"#
    }

    fn subagent_prefix_tail() -> &'static str {
        concat!(
            r#"{"type":"turn_context","payload":{"model":"gpt-5.6-sol"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T20:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}"#,
            "\n",
        )
    }

    fn subagent_started_event() -> &'static str {
        concat!(
            r#"{"timestamp":"2026-08-01T20:00:00Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"model":"gpt-5.6-luna","model_provider_id":"custom"}}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T20:00:00Z","type":"event_msg","payload":{"type":"task_started"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T20:00:00Z","type":"turn_context","payload":{"model":"gpt-5.6-luna"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T20:00:00Z","type":"inter_agent_communication_metadata","payload":{"trigger_turn":true}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T20:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":11,"output_tokens":4,"total_tokens":15}}}}"#,
            "\n",
        )
    }

    fn subagent_no_marker_event() -> &'static str {
        concat!(
            r#"{"timestamp":"2026-08-01T20:00:00Z","type":"event_msg","payload":{"type":"task_started"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T20:00:00Z","type":"turn_context","payload":{"model":"gpt-5.6-luna","model_provider":"custom"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T20:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":11,"output_tokens":4,"total_tokens":15}}}}"#,
            "\n",
        )
    }

    fn append_new_usage(home: &Path) {
        use std::io::Write;

        let path = home.join("sessions/2026/08/rollout.jsonl");
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(rollout_event().as_bytes()).unwrap();
    }

    pub(super) fn write_rollout(home: &Path, text: &str) -> std::path::PathBuf {
        let path = home.join("sessions/2026/08/rollout.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn quota_estimate_scales_safely_and_rounds_to_nearest_microusd() {
        assert_eq!(scaled_quota_estimate(250_000, 25.0), Some(1_000_000));
        assert_eq!(scaled_quota_estimate(1, 30.0), Some(3));
        assert_eq!(scaled_quota_estimate(u64::MAX, 0.000_000_1), None);
    }

    fn estimate_test_ledger() -> (tempfile::TempDir, UsageLedger) {
        let temp = tempfile::tempdir().unwrap();
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        (temp, ledger)
    }

    #[test]
    fn combined_quota_refresh_keeps_the_refresh_lock_until_estimation_reads() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        // Check lock ownership at the scan/read boundary, independently of
        // SQLite speed. Always join the writer before removing its database.
        thread::scope(|scope| {
            let (start_tx, start_rx) = mpsc::channel();
            let (locked_tx, locked_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let other = ledger.clone();
            let home = &home;
            let second_refresh = scope.spawn(move || {
                start_rx.recv().unwrap();
                let locked = matches!(
                    other.refresh_lock.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                );
                locked_tx.send(locked).unwrap();
                let result = other.refresh(home, 1_001);
                let _ = done_tx.send(());
                result
            });
            ledger
                .refresh_and_estimate_account_quota_with_after_refresh(
                    home,
                    1_000,
                    "canonical-account",
                    &[(18_000, 2_000, 25.0)],
                    1_000,
                    move || {
                        start_tx.send(()).unwrap();
                        assert!(
                            locked_rx.recv().unwrap(),
                            "quota refresh lock released early"
                        );
                        assert!(matches!(
                            done_rx.recv_timeout(Duration::from_millis(100)),
                            Err(mpsc::RecvTimeoutError::Timeout)
                        ));
                    },
                )
                .unwrap();
            second_refresh.join().unwrap().unwrap();
        });
        temp.close().expect("remove quota estimate database");
    }

    fn set_estimate_metadata(ledger: &UsageLedger, collection_epoch: i64, warning_count: usize) {
        let connection = ledger.open_connection().unwrap();
        connection
            .execute(
                "INSERT INTO usage_metadata(key, value) VALUES (?1, ?2)",
                params![COLLECTION_EPOCH_METADATA_KEY, collection_epoch.to_string()],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO usage_metadata(key, value) VALUES ('last_refresh_warning_count', ?1)",
                params![warning_count.to_string()],
            )
            .unwrap();
    }

    fn insert_estimate_event(
        ledger: &UsageLedger,
        ordinal: i64,
        occurred_at_ms: i64,
        account_id: &str,
        cost_status: &str,
        cost_microusd: Option<i64>,
    ) {
        ledger
            .open_connection()
            .unwrap()
            .execute(
                "INSERT INTO usage_events(
                    event_id, rollout_id, event_ordinal, occurred_at_ms, model, model_provider,
                    source_kind, provider_id, account_id, source_name,
                    input_tokens, cached_input_tokens, cache_write_input_tokens, output_tokens,
                    reasoning_output_tokens, total_tokens, usage_quality, pricing_rule_id,
                    pricing_rule_version, pricing_rule_name, estimated_cost_microusd, cost_status,
                    created_at_ms
                 ) VALUES (?1, 'estimate-rollout', ?2, ?3, 'gpt-5.6', NULL,
                    'official', NULL, ?4, '测试账号', 1, 0, 0, 1, 0, 2, 'complete', NULL,
                    NULL, NULL, ?5, ?6, ?3)",
                params![
                    format!("estimate-{ordinal}"),
                    ordinal,
                    occurred_at_ms,
                    account_id,
                    cost_microusd,
                    cost_status
                ],
            )
            .unwrap();
    }

    #[test]
    fn official_identity_sync_is_idempotent_and_never_duplicates_estimates_or_aggregates() {
        let (_temp, ledger) = estimate_test_ledger();
        let now = 10_000_000_000_i64;
        let reset_at = now / 1_000 + 3_600;
        let window_start = reset_at * 1_000 - 18_000_000;
        set_estimate_metadata(&ledger, window_start - 1, 0);

        ledger
            .sync_official_account_identities(&[("local-a".into(), "canonical-old".into())])
            .unwrap();
        ledger
            .sync_official_account_identities(&[("local-a".into(), "canonical-old".into())])
            .unwrap();
        let connection = ledger.open_connection().unwrap();
        let stable_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM account_identity_aliases
                  WHERE source_kind = 'official'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stable_count, 2);

        ledger
            .sync_official_account_identities(&[("local-a".into(), "canonical-new".into())])
            .unwrap();
        let mapped_account: String = connection
            .query_row(
                "SELECT canonical_account_id FROM account_identity_aliases
                  WHERE source_kind = 'official' AND provider_id = ?1
                    AND local_account_id = 'local-a'",
                params![super::OFFICIAL_IDENTITY_PROVIDER_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mapped_account, "canonical-new");

        insert_estimate_event(&ledger, 1, now - 60_000, "local-a", "estimated", Some(100));
        let estimates = ledger
            .estimate_account_quota("canonical-new", &[(18_000, reset_at, 10.0)], now)
            .unwrap();
        assert_eq!(
            estimates[0]
                .estimate
                .as_ref()
                .unwrap()
                .estimated_total_microusd,
            1_000
        );
        let repeated_estimates = ledger
            .estimate_account_quota("canonical-new", &[(18_000, reset_at, 10.0)], now)
            .unwrap();
        assert_eq!(repeated_estimates[0].success, estimates[0].success);
        assert_eq!(repeated_estimates[0].estimate, estimates[0].estimate);
        assert_eq!(repeated_estimates[0].reason, estimates[0].reason);
        let overview = ledger
            .query(UsageQuery {
                range: UsageRange {
                    start_at_ms: window_start,
                    end_at_ms: now,
                },
                group_by: UsageGroupBy::Account,
            })
            .unwrap();
        assert_eq!(overview.totals.requests, 1);
        assert_eq!(overview.totals.estimated_cost_microusd, 100);
    }

    #[test]
    fn persistent_warning_blocks_only_affected_account_windows_when_proven() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_754_121_000_000_i64;
        let reset = now / 1000 + 3600;
        let epoch = now - 604_800_000;
        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: epoch,
                source_kind: UsageSourceKind::Official,
                provider_id: None,
                account_id: Some("local-a".into()),
                model_provider: Some("openai".into()),
                display_name_snapshot: "A".into(),
                auth_source: Some("openai_oauth".into()),
            })
            .unwrap();
        // A malformed line before the collection epoch was never a scan warning.
        let original = format!("{}{}invalid\n", rollout_prefix(), rollout_event());
        let path = write_rollout(&home, &original);
        ledger.refresh(&home, epoch).unwrap();
        ledger
            .sync_official_account_identities(&[
                ("local-a".into(), "canonical-a".into()),
                ("local-b".into(), "canonical-b".into()),
            ])
            .unwrap();
        insert_estimate_event(&ledger, 1, now - 1000, "local-a", "estimated", Some(10));
        insert_estimate_event(&ledger, 2, now - 1000, "local-b", "estimated", Some(20));
        let bad = serde_json::json!({"type":"token_count","timestamp":now - 25_000_000,
            "payload":{"info":{}}});
        fs::write(&path, format!("{original}{bad}\n")).unwrap();
        let estimate = |account: &str| {
            ledger
                .estimate_account_quota(
                    account,
                    &[(18_000, reset, 25.0), (604_800, reset, 50.0)],
                    now,
                )
                .unwrap()
        };
        assert_eq!(ledger.refresh(&home, now).unwrap().warnings.len(), 1);
        // The legacy ledger only stored the text of the last refresh.
        ledger
            .open_connection()
            .unwrap()
            .execute(
                "DELETE FROM usage_metadata WHERE key=?1",
                [super::SCAN_GAPS],
            )
            .unwrap();
        // Check the same one-off repair together with v9 speed enrichment.
        for (scan, opened) in [(now, 1), (now + 1, 0), (now + 2, 1), (now + 3, 0)] {
            if scan == now + 2 {
                let db = ledger.open_connection().unwrap();
                db.execute("UPDATE usage_cursors SET speed_state=NULL", [])
                    .unwrap();
                db.execute("UPDATE usage_metadata SET value=json_remove(value, '$.\"rollout-ledger\".scoped', '$.\"rollout-ledger\".scope_checked') WHERE key=?1", [super::SCAN_GAPS]).unwrap();
            }
            let result = ledger.refresh(&home, scan).unwrap();
            assert_eq!(
                (
                    result.files_opened,
                    result.events_added,
                    result.warnings.len()
                ),
                (opened, 0, 1)
            );
            let a = estimate("canonical-a");
            assert!(a[0].estimate.is_some(), "{:?}", a[0]);
            assert!(a[1].estimate.is_none());
            assert!(estimate("canonical-b").iter().all(|r| r.estimate.is_some()));
        }
        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: now - 26_000_000,
                source_kind: UsageSourceKind::Provider,
                provider_id: Some("provider".into()),
                account_id: None,
                model_provider: Some("custom".into()),
                display_name_snapshot: "Provider".into(),
                auth_source: None,
            })
            .unwrap();
        assert!(estimate("canonical-a").iter().all(|r| r.estimate.is_some()));
        fs::write(path, format!("{original}{bad}\ninvalid\n")).unwrap();
        assert_eq!(ledger.refresh(&home, now + 4).unwrap().warnings.len(), 2);
        assert!(estimate("canonical-b").iter().all(|r| r.estimate.is_none()));
    }

    #[test]
    fn warning_display_limit_does_not_erase_account_or_window_evidence() {
        use std::io::Write;
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_754_121_000_000_i64;
        let reset = now / 1000 + 3600;
        let epoch = now - 604_800_000;
        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: epoch,
                source_kind: UsageSourceKind::Official,
                provider_id: None,
                account_id: Some("local-a".into()),
                model_provider: Some("openai".into()),
                display_name_snapshot: "A".into(),
                auth_source: Some("openai_oauth".into()),
            })
            .unwrap();
        ledger.refresh(&home, epoch).unwrap();
        ledger
            .sync_official_account_identities(&[
                ("local-a".into(), "canonical-a".into()),
                ("local-b".into(), "canonical-b".into()),
            ])
            .unwrap();
        insert_estimate_event(&ledger, 1, now - 1000, "local-a", "estimated", Some(10));
        insert_estimate_event(&ledger, 2, now - 1000, "local-b", "estimated", Some(20));
        let path = write_rollout(&home, rollout_prefix());
        let append = |count: usize, time: i64| {
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            for i in 0..count {
                writeln!(f, "{}", serde_json::json!({"type":"token_count","timestamp":time + i as i64,"payload":{"info":{}}})).unwrap();
            }
        };
        let estimate = |account| {
            ledger
                .estimate_account_quota(
                    account,
                    &[(18_000, reset, 25.0), (604_800, reset, 50.0)],
                    now,
                )
                .unwrap()
        };
        append(60, now - 25_000_000);
        assert_eq!(ledger.refresh(&home, now).unwrap().warnings.len(), 60);
        append(50, now - 24_000_000);
        for scan in [now + 1, now + 2] {
            let result = ledger.refresh(&home, scan).unwrap();
            assert_eq!(result.warnings.len(), 100);
            assert!(result.warnings[99].message.contains("11 条"));
            assert!(estimate("canonical-a")[0].success);
            assert!(!estimate("canonical-a")[1].success);
            assert!(estimate("canonical-b").iter().all(|w| w.success));
        }
        // Simulate the old 100-item truncated ledger. Its log still contains
        // the original event times, so repair the evidence once on upgrade.
        let old = serde_json::json!({"rollout-ledger":{
            "seen_at_ms":now, "warnings":ledger.refresh(&home, now+2).unwrap().warnings,
            "pending_boundary":null
        }});
        ledger
            .open_connection()
            .unwrap()
            .execute(
                "UPDATE usage_metadata SET value=?1 WHERE key=?2",
                [old.to_string(), super::SCAN_GAPS.to_owned()],
            )
            .unwrap();
        let restored = ledger.refresh(&home, now + 2).unwrap();
        assert_eq!((restored.files_opened, restored.warnings.len()), (1, 100));
        assert!(restored.warnings[99].message.contains("11 条"));
        assert!(estimate("canonical-b").iter().all(|w| w.success));
        assert_eq!(ledger.refresh(&home, now + 2).unwrap().files_opened, 0);
        append(1, now - 5000);
        let result = ledger.refresh(&home, now + 3).unwrap();
        assert!(result.warnings[99].message.contains("12 条"));
        assert!(!estimate("canonical-a")[0].success);
        assert!(estimate("canonical-b")[0].success);
        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: now - 20_000_000,
                source_kind: UsageSourceKind::Official,
                provider_id: None,
                account_id: Some("local-b".into()),
                model_provider: Some("openai".into()),
                display_name_snapshot: "B".into(),
                auth_source: Some("openai_oauth".into()),
            })
            .unwrap();
        assert!(estimate("canonical-a")[0].success);
        assert!(!estimate("canonical-b")[0].success);
        // Both omitted bursts are A's. A brief activation of B between
        // them must not make B's otherwise complete weekly data unusable.
        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: now - 10_000,
                source_kind: UsageSourceKind::Official,
                provider_id: None,
                account_id: Some("local-a".into()),
                model_provider: Some("openai".into()),
                display_name_snapshot: "A".into(),
                auth_source: Some("openai_oauth".into()),
            })
            .unwrap();
        assert!(estimate("canonical-b").iter().all(|w| w.success));
        assert!(!estimate("canonical-a")[0].success);
        writeln!(
            fs::OpenOptions::new().append(true).open(&path).unwrap(),
            "invalid"
        )
        .unwrap();
        ledger.refresh(&home, now + 4).unwrap();
        assert!(!estimate("canonical-a")[0].success);
        assert!(!estimate("canonical-b")[0].success);
    }

    #[test]
    fn old_duplicate_paths_are_verified_once_even_on_an_unchanged_scan() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_754_121_000_000;
        ledger.refresh(&home, now).unwrap();
        let path = write_rollout(&home, rollout_prefix());
        let old_path = path.with_file_name("old.jsonl");
        fs::write(
            &old_path,
            format!(
                "{}invalid\npartial",
                rollout_prefix().replace("rollout-ledger", "old")
            ),
        )
        .unwrap();
        ledger.refresh(&home, now + 1).unwrap();
        fs::remove_file(old_path).unwrap();
        let db = ledger.open_connection().unwrap();
        // Reuse the exact path persisted by directory traversal, including
        // the platform's separators, to reproduce a pre-upgrade duplicate.
        assert_eq!(
            db.execute(
                "UPDATE usage_cursors SET last_path=(SELECT last_path FROM usage_cursors
                 WHERE rollout_id='rollout-ledger') WHERE rollout_id='old'",
                [],
            )
            .unwrap(),
            1
        );
        db.execute(
            "DELETE FROM usage_metadata WHERE key=?1",
            [super::CURSOR_RECHECKS],
        )
        .unwrap();
        let offline = path.with_extension("offline");
        fs::rename(&path, &offline).unwrap();
        for scan in [now + 2, now + 3] {
            let pending = ledger.refresh(&home, scan).unwrap();
            assert_eq!((pending.partial_lines, pending.files_opened), (1, 0));
            assert_ne!(
                super::read_metadata(&db, super::CURSOR_RECHECKS)
                    .unwrap()
                    .as_deref(),
                Some("[]")
            );
        }
        fs::rename(offline, path).unwrap();
        let refresh = ledger.refresh(&home, now + 4).unwrap();
        assert_eq!((refresh.partial_lines, refresh.files_opened), (0, 1));
        assert!(refresh.warnings.is_empty());
        assert_eq!(
            super::read_metadata(&db, super::CURSOR_RECHECKS)
                .unwrap()
                .as_deref(),
            Some("[]")
        );
        assert_eq!(ledger.refresh(&home, now + 5).unwrap().files_opened, 0);
    }

    #[test]
    fn speed_upgrade_ignores_pre_collection_errors_even_at_the_legacy_warning_limit() {
        for count in [0, 1, 100, 110] {
            let (temp, ledger) = estimate_test_ledger();
            let home = temp.path().join("codex");
            let now = 1_785_578_400_000_i64;
            let mut text = format!("{}broken before collection\n", rollout_prefix());
            let path = write_rollout(&home, &text);
            ledger.refresh(&home, now).unwrap();
            for i in 0..count {
                text.push_str(&format!(
                    "{}\n",
                    serde_json::json!({
                        "type":"token_count","timestamp":now+i+1,"payload":{"info":{}}
                    })
                ));
            }
            fs::write(&path, &text).unwrap();
            let first = ledger.refresh(&home, now + 1000).unwrap();
            assert_eq!(first.warnings.len(), count.min(100) as usize);
            let db = ledger.open_connection().unwrap();
            let old = if count == 0 {
                serde_json::json!({})
            } else {
                serde_json::json!({"rollout-ledger":{
                    "seen_at_ms":now+1000,"warnings":first.warnings,"pending_boundary":null
                }})
            };
            db.execute(
                "UPDATE usage_metadata SET value=?1 WHERE key=?2",
                params![old.to_string(), super::SCAN_GAPS],
            )
            .unwrap();
            db.execute("UPDATE usage_cursors SET speed_state=NULL", [])
                .unwrap();
            fs::write(&path, format!("{text}{}", rollout_event_later())).unwrap();
            let next = ledger.refresh(&home, now + 3000).unwrap();
            assert_eq!(next.events_added, 1);
            assert_eq!(
                next.warnings.len(),
                first.warnings.len(),
                "old count {count}"
            );
            assert!(
                super::scoped_warning_times(&db, "other", next.warnings.len())
                    .unwrap()
                    .is_some()
            );
            assert_eq!(ledger.refresh(&home, now + 4000).unwrap().files_opened, 0);
            fs::write(
                &path,
                format!("{text}{}new invalid line\n", rollout_event_later()),
            )
            .unwrap();
            let latest = ledger.refresh(&home, now + 5000).unwrap();
            assert!(
                super::scoped_warning_times(&db, "other", latest.warnings.len())
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn legacy_unscoped_warning_replays_once_without_repricing_or_losing_new_bytes() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_785_578_401_000_i64;
        ledger.refresh(&home, now - 1000).unwrap();
        let text = format!("{}{}invalid\n", rollout_prefix(), rollout_event());
        let path = write_rollout(&home, &text);
        let first = ledger.refresh(&home, now).unwrap();
        assert_eq!(first.events_added, 1);
        let legacy = serde_json::json!({"rollout-ledger":{
            "seen_at_ms": now, "warnings": first.warnings, "pending_boundary": null
        }});
        let db = ledger.open_connection().unwrap();
        db.execute(
            "UPDATE usage_metadata SET value=?1 WHERE key=?2",
            params![legacy.to_string(), super::SCAN_GAPS],
        )
        .unwrap();
        db.execute("UPDATE usage_events SET estimated_cost_microusd=12345", [])
            .unwrap();
        let offline = ledger
            .refresh(&temp.path().join("offline"), now + 1)
            .unwrap();
        assert_eq!((offline.files_opened, offline.warnings.len()), (0, 1));
        fs::write(path, format!("{text}{}", rollout_event_later())).unwrap();
        let result = ledger.refresh(&home, now + 1000).unwrap();
        assert_eq!(
            (
                result.files_opened,
                result.events_added,
                result.warnings.len()
            ),
            (1, 1, 1)
        );
        assert_eq!(
            db.query_row(
                "SELECT estimated_cost_microusd FROM usage_events WHERE event_ordinal=0",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            12345
        );
        let unchanged = ledger.refresh(&home, now + 2000).unwrap();
        assert_eq!((unchanged.files_opened, unchanged.warnings.len()), (0, 1));
    }

    #[test]
    fn warning_replay_does_not_resurrect_pruned_events_or_skip_new_bytes() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let start = 1_785_578_401_000_i64;
        ledger.refresh(&home, start - 1000).unwrap();
        let original = format!("{}{}invalid\n", rollout_prefix(), rollout_event());
        let path = write_rollout(&home, &original);
        assert_eq!(ledger.refresh(&home, start).unwrap().events_added, 1);
        fs::write(
            &path,
            rollout_prefix().replace("rollout-ledger", "new-owner"),
        )
        .unwrap();
        let later = start + 91 * 86_400_000;
        assert_eq!(ledger.refresh(&home, later).unwrap().events_pruned, 1);
        let new_event = rollout_event().replace("2026-08-01", "2026-10-31");
        fs::write(
            path.with_file_name("returned.jsonl"),
            format!("{original}{new_event}"),
        )
        .unwrap();
        let restored = ledger.refresh(&home, later + 1).unwrap();
        assert_eq!((restored.events_added, restored.events_pruned), (1, 0));
        assert_eq!(restored.warnings.len(), 1);
        assert_eq!(ledger.refresh(&home, later + 2).unwrap().files_opened, 0);
    }

    #[test]
    fn displaced_archive_respects_collection_cutoff_but_keeps_new_errors() {
        for (returned, warnings) in [
            ("invalid\n", 0),
            ("invalid\nnew-error\n", 1),
            ("changed\n", 1),
        ] {
            let (temp, ledger) = estimate_test_ledger();
            let home = temp.path().join("codex");
            let now = 1_754_121_000_000_i64;
            let path = write_rollout(&home, &format!("{}invalid\n", rollout_prefix()));
            let first = ledger.refresh(&home, now - 604_800_000).unwrap();
            assert!(first.warnings.is_empty());
            ledger
                .sync_official_account_identities(&[("local-a".into(), "canonical-a".into())])
                .unwrap();
            insert_estimate_event(&ledger, 1, now - 1000, "local-a", "estimated", Some(10));
            let estimate = || {
                ledger
                    .estimate_account_quota(
                        "canonical-a",
                        &[(18_000, now / 1000 + 3600, 25.0)],
                        now,
                    )
                    .unwrap()[0]
                    .success
            };
            // Only B exists during the second scan. A has lost its old path
            // before it appears in the archive on the third scan.
            fs::write(
                &path,
                rollout_prefix().replace("rollout-ledger", "new-owner"),
            )
            .unwrap();
            let second = ledger.refresh(&home, now - 500).unwrap();
            assert!(second.warnings.is_empty());
            assert!(estimate());
            let archived = home.join("archived_sessions/rollout.jsonl");
            fs::create_dir_all(archived.parent().unwrap()).unwrap();
            fs::write(&archived, format!("{}{returned}", rollout_prefix())).unwrap();
            let third = ledger.refresh(&home, now).unwrap();
            assert_eq!(third.warnings.len(), warnings, "{returned:?}");
            assert_eq!(estimate(), warnings == 0, "{returned:?}");
            assert_eq!(third.events_added, 0);
            let repeated = ledger.refresh(&home, now + 1).unwrap();
            assert_eq!(
                (repeated.files_opened, repeated.warnings.len()),
                (0, warnings)
            );
        }
    }

    #[test]
    fn displaced_archive_restores_warnings_recorded_after_collection() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_754_121_000_000_i64;
        let original = format!("{}invalid\n", rollout_prefix());
        let path = write_rollout(&home, &original);
        ledger.refresh(&home, now).unwrap();
        let appended = format!("{original}new-error\n");
        fs::write(&path, &appended).unwrap();
        assert_eq!(ledger.refresh(&home, now + 1).unwrap().warnings.len(), 1);
        fs::write(
            &path,
            rollout_prefix().replace("rollout-ledger", "new-owner"),
        )
        .unwrap();
        assert!(ledger.refresh(&home, now + 2).unwrap().warnings.is_empty());
        let archived = home.join("archived_sessions/rollout.jsonl");
        fs::create_dir_all(archived.parent().unwrap()).unwrap();
        fs::write(&archived, appended).unwrap();
        let restored = ledger.refresh(&home, now + 3).unwrap();
        assert_eq!(restored.warnings.len(), 1);
        assert!(
            restored.warnings[0]
                .path
                .as_deref()
                .unwrap()
                .contains("archived_sessions")
        );
    }

    #[test]
    fn displaced_archive_replays_new_errors_without_legacy_cursor_cutoffs() {
        for missing_speed in [true, false] {
            let (temp, ledger) = estimate_test_ledger();
            let home = temp.path().join("codex");
            let now = 1_754_121_000_000_i64;
            let path = write_rollout(&home, rollout_prefix());
            ledger.refresh(&home, now).unwrap();
            let appended = format!("{}new-error\n", rollout_prefix());
            fs::write(&path, &appended).unwrap();
            assert_eq!(ledger.refresh(&home, now + 1).unwrap().warnings.len(), 1);
            let db = ledger.open_connection().unwrap();
            assert_eq!(
                db.execute(
                    "UPDATE usage_cursors SET speed_state=CASE WHEN ?1 THEN NULL
                 ELSE json_remove(speed_state,'$.pre_collection_bytes') END
                 WHERE rollout_id='rollout-ledger'",
                    [missing_speed],
                )
                .unwrap(),
                1
            );
            fs::write(
                &path,
                rollout_prefix().replace("rollout-ledger", "new-owner"),
            )
            .unwrap();
            assert!(ledger.refresh(&home, now + 2).unwrap().warnings.is_empty());
            let archived = home.join("archived_sessions/rollout.jsonl");
            fs::create_dir_all(archived.parent().unwrap()).unwrap();
            fs::write(&archived, &appended).unwrap();
            let restored = ledger.refresh(&home, now + 3).unwrap();
            assert_eq!(restored.warnings.len(), 1, "missing_speed={missing_speed}");
            assert_eq!(restored.events_added, 0);
            let repeated = ledger.refresh(&home, now + 4).unwrap();
            assert_eq!((repeated.warnings.len(), repeated.files_opened), (1, 0));
        }
    }

    #[test]
    fn displaced_archive_restores_pending_child_boundary_until_task_starts() {
        use std::io::Write;
        for preexisting in [false, true] {
            let (temp, ledger) = estimate_test_ledger();
            let home = temp.path().join("codex");
            let start = 1_785_542_400_000;
            if !preexisting {
                ledger.refresh(&home, start).unwrap();
            }
            let content = format!("{}\n{}", subagent_metadata(), subagent_prefix_tail());
            let path = write_rollout(&home, &content);
            let first = ledger.refresh(&home, start + 1000).unwrap();
            assert_eq!(first.warnings.len(), usize::from(!preexisting));
            fs::write(
                &path,
                rollout_prefix().replace("rollout-ledger", "new-owner"),
            )
            .unwrap();
            assert!(
                ledger
                    .refresh(&home, start + 2000)
                    .unwrap()
                    .warnings
                    .is_empty()
            );
            let archived = home.join("archived_sessions/child.jsonl");
            fs::create_dir_all(archived.parent().unwrap()).unwrap();
            fs::write(&archived, content).unwrap();
            let restored = ledger.refresh(&home, start + 3000).unwrap();
            assert_eq!(restored.warnings.len(), usize::from(!preexisting));
            if !preexisting {
                assert_eq!(
                    restored.warnings[0].message,
                    super::PENDING_BOUNDARY_WARNING
                );
            }
            assert_eq!(restored.events_added, 0);
            fs::OpenOptions::new()
                .append(true)
                .open(&archived)
                .unwrap()
                .write_all(subagent_started_event().as_bytes())
                .unwrap();
            let started = ledger.refresh(&home, start + 4000).unwrap();
            assert!(started.warnings.is_empty());
            assert_eq!(started.events_added, 1);
            let repeated = ledger.refresh(&home, start + 5000).unwrap();
            assert_eq!((repeated.events_added, repeated.files_opened), (0, 0));
            assert_eq!(query(&ledger).totals.tokens.total_tokens, 15);
        }
    }

    #[test]
    fn displaced_archive_keeps_cutoff_only_for_verified_route_edits() {
        for changed in [false, true] {
            let (temp, ledger) = estimate_test_ledger();
            let home = temp.path().join("codex");
            let now = 1_754_121_000_000_i64;
            // The record is valid JSON but lacks last_token_usage.
            let original = format!(
                "{}{}\n",
                rollout_prefix(),
                r#"{"type":"token_count","payload":{"info":{},"note":"abc"}}"#
            );
            let path = write_rollout(&home, &original);
            assert!(ledger.refresh(&home, now).unwrap().warnings.is_empty());
            fs::write(
                &path,
                rollout_prefix().replace("rollout-ledger", "new-owner"),
            )
            .unwrap();
            assert!(ledger.refresh(&home, now + 1).unwrap().warnings.is_empty());
            let archived = home.join("archived_sessions/rollout.jsonl");
            fs::create_dir_all(archived.parent().unwrap()).unwrap();
            let mut repaired = original.replace("openai", "custom");
            if changed {
                repaired = repaired.replace("abc", "xyz");
            }
            fs::write(&archived, repaired).unwrap();
            let restored = ledger.refresh(&home, now + 2).unwrap();
            assert_eq!(restored.warnings.len(), usize::from(changed));
            assert_eq!(restored.events_added, 0);
        }
    }

    #[test]
    fn event_equivalent_reroute_does_not_keep_byte_cutoff() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_785_542_400_000;
        let initial = format!(
            "{}{}\n",
            rollout_prefix(),
            r#"{"type":"response_item","payload":{"note":"abc"}}"#
        );
        let path = write_rollout(&home, &initial);
        ledger.refresh(&home, now).unwrap();
        let mixed = format!("{initial}{}{}", rollout_event(), provider_switch_event());
        fs::write(&path, &mixed).unwrap();
        let later = now + 172_800_000;
        assert_eq!(ledger.refresh(&home, later).unwrap().events_added, 2);
        // Both ordered events and speed evidence match, but arbitrary bytes
        // changed as well. This proves usage identity only, not a byte offset.
        let updated = mixed.replace("openai", "custom").replace("abc", "xyz");
        fs::write(&path, format!("{updated}{{}}\n")).unwrap();
        let result = ledger.refresh(&home, later + 1).unwrap();
        assert_eq!(result.events_added, 0);
        let cursor = super::load_cursor(&ledger.open_connection().unwrap(), "rollout-ledger")
            .unwrap()
            .unwrap();
        assert_eq!(cursor.context.unwrap().pre_collection_bytes, None);
    }

    #[test]
    fn displaced_archive_preserves_partial_cutoff_even_after_warning_retention() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_754_121_000_000_i64;
        let initial = format!("{}unfinished", rollout_prefix());
        let path = write_rollout(&home, &initial);
        ledger.refresh(&home, now).unwrap();
        let completed = format!("{initial}-line\npost-collection-error\n");
        fs::write(&path, &completed).unwrap();
        assert_eq!(ledger.refresh(&home, now + 1).unwrap().warnings.len(), 1);
        // A later successful append can leave a recent cursor even when the
        // original warning has just aged out of the active warning index.
        let later = now + super::USAGE_RETENTION_MS + 1000;
        let updated = format!("{completed}{{}}\n");
        fs::write(&path, &updated).unwrap();
        assert!(ledger.refresh(&home, later).unwrap().warnings.is_empty());
        fs::write(
            &path,
            rollout_prefix().replace("rollout-ledger", "new-owner"),
        )
        .unwrap();
        assert!(
            ledger
                .refresh(&home, later + 1)
                .unwrap()
                .warnings
                .is_empty()
        );
        let archived = home.join("archived_sessions/rollout.jsonl");
        fs::create_dir_all(archived.parent().unwrap()).unwrap();
        fs::write(&archived, format!("{updated}another-error\n")).unwrap();
        let restored = ledger.refresh(&home, later + 2).unwrap();
        assert_eq!(restored.warnings.len(), 2);
        assert_eq!(restored.partial_lines, 0);
    }

    #[test]
    fn displaced_rollout_keeps_its_prefix_check_when_moved_and_rewritten() {
        for moved in ["aaa.jsonl", "zzz.jsonl"] {
            let (temp, ledger) = estimate_test_ledger();
            let home = temp.path().join("codex");
            let now = 1_754_121_000_000;
            ledger.refresh(&home, now).unwrap();
            let original = format!("{}{}", rollout_prefix(), rollout_event());
            let path = write_rollout(&home, &original);
            ledger.refresh(&home, now + 1).unwrap();
            fs::write(
                &path,
                rollout_prefix().replace("rollout-ledger", "new-owner"),
            )
            .unwrap();
            fs::write(
                path.with_file_name(moved),
                original.replace(":100,", ":101,").replace(":108}", ":109}"),
            )
            .unwrap();
            let refresh = ledger.refresh(&home, now + 2).unwrap();
            assert!(refresh.warnings.is_empty());
            assert_eq!(query(&ledger).totals.tokens.total_tokens, 109);
        }
    }

    #[test]
    fn ordinary_replacement_retires_only_the_displaced_cursor_and_keeps_history() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_754_121_000_000;
        ledger.refresh(&home, now).unwrap();
        let text = format!("{}{}invalid\nunfinished", rollout_prefix(), rollout_event());
        let path = write_rollout(&home, &text);
        let first = ledger.refresh(&home, now + 1).unwrap();
        assert_eq!(
            (
                first.partial_lines,
                first.warnings.len(),
                first.events_added
            ),
            (1, 1, 1)
        );
        fs::write(&path, "no metadata\n").unwrap();
        let missing = ledger.refresh(&home, now + 2).unwrap();
        assert_eq!(missing.partial_lines, 1);
        assert!(missing.warnings.len() >= 2);
        let other = rollout_prefix().replace("rollout-ledger", "new-owner");
        fs::write(path, &other).unwrap();
        let replaced = ledger.refresh(&home, now + 3).unwrap();
        assert_eq!(replaced.partial_lines, 0);
        assert!(replaced.warnings.is_empty());
        assert_eq!(query(&ledger).totals.requests, 1);
        let next = ledger.refresh(&home, now + 4).unwrap();
        assert_eq!((next.partial_lines, next.files_opened), (0, 0));
        assert!(next.warnings.is_empty());
    }

    #[test]
    fn nonpositive_times_and_cumulative_gaps_cannot_exempt_other_windows() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_754_121_000_000;
        ledger.refresh(&home, now - 10_000).unwrap();
        for (i, (time, info)) in [
            (0, serde_json::json!({})),
            (-1, serde_json::json!({})),
            (now - 5000, serde_json::json!({"total_token_usage":{}})),
        ]
        .into_iter()
        .enumerate()
        {
            let bad =
                serde_json::json!({"type":"token_count","timestamp":time,"payload":{"info":info}});
            write_rollout(&home, &format!("{}{bad}\n", rollout_prefix()));
            let refresh = ledger.refresh(&home, now + i as i64).unwrap();
            assert_eq!(refresh.warnings.len(), 1);
            assert!(
                super::scoped_warning_times(&ledger.open_connection().unwrap(), "a", 1)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn successful_replay_drops_only_replaced_cursor_warnings() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_754_121_000_000;
        ledger.refresh(&home, now).unwrap();
        let path = write_rollout(&home, &format!("{}invalid\n", rollout_prefix()));
        assert_eq!(ledger.refresh(&home, now + 1).unwrap().warnings.len(), 1);
        ledger
            .open_connection()
            .unwrap()
            .execute(
                "UPDATE usage_metadata SET value='5' WHERE key='usage_parser_version'",
                [],
            )
            .unwrap();
        fs::write(
            path,
            rollout_prefix().replace("rollout-ledger", "new-owner"),
        )
        .unwrap();
        assert!(ledger.refresh(&home, now + 2).unwrap().warnings.is_empty());
    }

    #[test]
    fn estimate_account_quota_isolates_accounts_and_aggregates_windows_in_one_scan() {
        let (_temp, ledger) = estimate_test_ledger();
        let now = 10_000_000_000_i64;
        let reset_at = now / 1_000 + 3_600;
        let seven_day_start = reset_at * 1_000 - 604_800_000;
        set_estimate_metadata(&ledger, seven_day_start - 1, 0);
        ledger
            .sync_official_account_identities(&[
                ("local-a".into(), "canonical-a".into()),
                ("local-b".into(), "canonical-b".into()),
            ])
            .unwrap();
        insert_estimate_event(&ledger, 1, now - 60_000, "local-a", "estimated", Some(250));
        insert_estimate_event(
            &ledger,
            2,
            now - 500_000_000,
            "local-a",
            "estimated",
            Some(700),
        );
        insert_estimate_event(
            &ledger,
            3,
            now - 60_000,
            "local-b",
            "estimated",
            Some(9_999),
        );

        let result = ledger
            .estimate_account_quota(
                "canonical-a",
                &[(18_000, reset_at, 25.0), (604_800, reset_at, 50.0)],
                now,
            )
            .unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(
            result[0]
                .estimate
                .as_ref()
                .unwrap()
                .estimated_total_microusd,
            1_000
        );
        assert_eq!(
            result[1]
                .estimate
                .as_ref()
                .unwrap()
                .estimated_total_microusd,
            1_900
        );
    }

    #[test]
    fn quota_estimate_rejects_unknown_official_usage_and_respects_cycle_snapshot_boundaries() {
        let (_temp, ledger) = estimate_test_ledger();
        let quota_snapshot_at = 10_000_000_000_i64;
        let reset_at = quota_snapshot_at / 1_000 + 3_600;
        let cycle_start = reset_at * 1_000 - 18_000_000;
        set_estimate_metadata(&ledger, cycle_start - 1, 0);
        ledger
            .sync_official_account_identities(&[
                ("local-target".into(), "canonical-target".into()),
                ("local-other".into(), "canonical-other".into()),
            ])
            .unwrap();

        // 周期起点包含，另一账号不得混入；快照之后的事件也不能作为本次额度快照的样本。
        insert_estimate_event(
            &ledger,
            1,
            cycle_start,
            "local-target",
            "estimated",
            Some(250),
        );
        insert_estimate_event(
            &ledger,
            2,
            quota_snapshot_at - 1,
            "local-other",
            "estimated",
            Some(9_999),
        );
        insert_estimate_event(
            &ledger,
            3,
            quota_snapshot_at,
            "local-target",
            "estimated",
            Some(9_999),
        );
        // 无法确认归属的官方用量可能属于目标账号，必须让相应窗口失败，而不是忽略它。
        insert_estimate_event(
            &ledger,
            4,
            quota_snapshot_at - 2,
            "local-unknown",
            "estimated",
            Some(100),
        );

        let result = ledger
            .estimate_account_quota(
                "canonical-target",
                &[(18_000, reset_at, 25.0)],
                quota_snapshot_at,
            )
            .unwrap();

        assert!(!result[0].success);
        assert!(
            result[0]
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("无法确认账号归属"))
        );

        ledger
            .open_connection()
            .unwrap()
            .execute(
                "DELETE FROM usage_events WHERE account_id = 'local-unknown'",
                [],
            )
            .unwrap();
        let isolated = ledger
            .estimate_account_quota(
                "canonical-target",
                &[(18_000, reset_at, 25.0)],
                quota_snapshot_at,
            )
            .unwrap();
        assert!(isolated[0].success);
        // 只留下周期起点的目标账号事件：另一账号与快照截止后的目标事件都不能混入。
        assert_eq!(
            isolated[0]
                .estimate
                .as_ref()
                .unwrap()
                .estimated_total_microusd,
            1_000
        );
    }

    #[test]
    fn v2_estimates_reject_fallback_rows_written_after_the_quality_migration() {
        let (temp, ledger) = estimate_test_ledger();
        let now = 10_000_000_000_i64;
        let reset = now / 1000 + 3600;
        ledger
            .refresh(&temp.path().join("codex"), now - 18_000_000)
            .unwrap();
        ledger
            .sync_official_account_identities(&[("local-a".into(), "canonical-a".into())])
            .unwrap();
        insert_estimate_event(&ledger, 1, now - 1000, "local-a", "estimated", Some(100));
        let estimate = || {
            ledger
                .estimate_account_quota("canonical-a", &[(18_000, reset, 20.0)], now)
                .unwrap()[0]
                .success
        };
        assert!(estimate());
        ledger
            .open_connection()
            .unwrap()
            .execute(
                "UPDATE usage_events SET usage_quality='compatible_fallback'",
                [],
            )
            .unwrap();
        assert!(!estimate());
    }

    #[test]
    fn estimate_account_quota_rejects_each_accuracy_gate() {
        let now = 10_000_000_000_i64;
        let reset_at = now / 1_000 + 3_600;
        let start = reset_at * 1_000 - 18_000_000;
        for (name, used_percent, collection_epoch, warning_count, cost_status, insert_event) in [
            ("低比例", 9.9, start - 1, 0, "estimated", true),
            ("采集过晚", 20.0, start + 1, 0, "estimated", true),
            ("刷新告警", 20.0, start - 1, 1, "estimated", true),
            ("未定价", 20.0, start - 1, 0, "unpriced", true),
            ("部分", 20.0, start - 1, 0, "partial", true),
            ("订阅", 20.0, start - 1, 0, "subscription", true),
            ("未归属", 20.0, start - 1, 0, "unattributed", true),
            ("无事件", 20.0, start - 1, 0, "estimated", false),
        ] {
            let (_temp, ledger) = estimate_test_ledger();
            set_estimate_metadata(&ledger, collection_epoch, warning_count);
            ledger
                .sync_official_account_identities(&[("local-a".into(), "canonical-a".into())])
                .unwrap();
            if insert_event {
                insert_estimate_event(&ledger, 1, now - 60_000, "local-a", cost_status, Some(100));
            }
            let result = ledger
                .estimate_account_quota("canonical-a", &[(18_000, reset_at, used_percent)], now)
                .unwrap();
            assert!(!result[0].success, "{name} 应拒绝估算");
            assert!(result[0].reason.is_some(), "{name} 应说明原因");
        }
    }

    fn save_test_catalog(ledger: &UsageLedger) {
        let catalog = build_catalog(
            "# Pricing\n\n### Standard pricing data\n\n| Model | Short context input | Short context cached input | Short context cache writes | Short context output |\n| --- | --- | --- | --- | --- |\n| gpt-5.6-sol | $1 | $1 | $1 | $1 |",
            20260801,
            None,
            None,
        )
        .unwrap();
        ledger
            .sync_official_pricing_catalog(Some(catalog), 20260801)
            .unwrap();
    }

    #[test]
    fn pricing_failure_rolls_back_catalog_and_not_modified_repairs_legacy_costs_once() {
        let (temp, ledger) = estimate_test_ledger();
        ledger.refresh(&temp.path().join("home"), 1000).unwrap();
        insert_estimate_event(&ledger, 1, 1100, "account", "estimated", Some(1));
        let document = "### Standard pricing data\n| Model | Input | Output |\n| --- | --- | --- |\n| gpt-5.6 | $1 | $4 |";
        let first = build_catalog(document, 1200, Some("v1".into()), None).unwrap();
        let next =
            build_catalog(&document.replace("$4", "$7"), 1300, Some("v2".into()), None).unwrap();
        let db = ledger.open_connection().unwrap();
        let cost = || {
            db.query_row(
                "SELECT estimated_cost_microusd FROM usage_events",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        let fail = "CREATE TRIGGER fail_price BEFORE UPDATE ON usage_events BEGIN SELECT RAISE(ABORT,'injected pricing error'); END";
        ledger
            .sync_official_pricing_catalog(Some(first), 1200)
            .unwrap();
        assert_eq!(cost(), 5);
        db.execute_batch(fail).unwrap();
        assert!(
            ledger
                .sync_official_pricing_catalog(Some(next.clone()), 1300)
                .is_err()
        );
        assert_eq!(
            ledger
                .official_pricing_catalog()
                .unwrap()
                .unwrap()
                .etag
                .as_deref(),
            Some("v1")
        );
        assert_eq!(cost(), 5);
        db.execute_batch("DROP TRIGGER fail_price").unwrap();
        ledger
            .sync_official_pricing_catalog(Some(next), 1400)
            .unwrap();
        assert_eq!(cost(), 8);
        drop(ledger);
        // Both previous markers could leave costs from a racing scan unrepaired.
        for marker in ["1300", "2:1300"] {
            db.execute(
                "UPDATE usage_metadata SET value=?1 WHERE key='official_pricing_repriced_version'",
                [marker],
            )
            .unwrap();
            db.execute("UPDATE usage_events SET estimated_cost_microusd=5", [])
                .unwrap();
            let reopened = UsageLedger::open(&temp.path().join("app")).unwrap();
            assert!(
                reopened
                    .sync_official_pricing_catalog(None, 1500)
                    .unwrap()
                    .1
            );
            assert_eq!(cost(), 8);
            db.execute_batch(fail).unwrap();
            assert!(
                !reopened
                    .sync_official_pricing_catalog(None, 1600)
                    .unwrap()
                    .1
            );
            db.execute_batch("DROP TRIGGER fail_price").unwrap();
        }
    }

    #[test]
    fn official_price_refresh_and_marker_upgrade_preserve_historical_api_costs() {
        let (_temp, ledger) = estimate_test_ledger();
        set_estimate_metadata(&ledger, 1000, 0);
        insert_estimate_event(&ledger, 1, 1100, "official", "estimated", Some(1));
        insert_estimate_event(&ledger, 2, 1101, "api", "estimated", Some(42));
        let db = ledger.open_connection().unwrap();
        db.execute_batch(
            "UPDATE usage_events SET source_kind='provider', provider_id='api',
                pricing_rule_id='retired', pricing_rule_version=7, pricing_rule_name='old rate'
             WHERE event_ordinal=2;
             CREATE TRIGGER protect_api BEFORE UPDATE ON usage_events WHEN OLD.source_kind='provider'
             BEGIN SELECT RAISE(ABORT,'unexpected API reprice'); END;",
        )
        .unwrap();
        let catalog = build_catalog(
            "### Standard pricing data\n| Model | Input | Output |\n| --- | --- | --- |\n| gpt-5.6 | $1 | $4 |",
            1200,
            None,
            None,
        )
        .unwrap();
        assert!(
            ledger
                .sync_official_pricing_catalog(Some(catalog), 1200)
                .unwrap()
                .1
        );
        db.execute_batch(
            "UPDATE usage_metadata SET value='2:1200' WHERE key='official_pricing_repriced_version';
             UPDATE usage_events SET estimated_cost_microusd=1 WHERE event_ordinal=1;",
        )
        .unwrap();
        assert!(ledger.sync_official_pricing_catalog(None, 1300).unwrap().1);
        let costs: (i64, i64) = db
            .query_row(
                "SELECT a.estimated_cost_microusd,b.estimated_cost_microusd
                 FROM usage_events a, usage_events b WHERE a.event_ordinal=1 AND b.event_ordinal=2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(costs, (5, 42));
        db.execute_batch("DROP TRIGGER protect_api").unwrap();
        let manual = ledger
            .reprice(UsageRange {
                start_at_ms: 1101,
                end_at_ms: 1102,
            })
            .unwrap();
        assert_eq!((manual.events_repriced, manual.unpriced_events), (1, 1));
    }

    #[test]
    fn pricing_sync_covers_a_scan_committed_between_fetch_and_write_lock() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("home");
        let event_ms = 1_785_578_401_000;
        let fetched_at = event_ms - 1;
        ledger.refresh(&home, fetched_at - 1).unwrap();
        save_test_catalog(&ledger);
        let catalog = build_catalog(
            "### Standard pricing data\n| Model | Input | Cached input | Output |\n| --- | --- | --- | --- |\n| gpt-5.6-sol | $2 | $2 | $2 |",
            fetched_at,
            None,
            None,
        )
        .unwrap();
        // The scan wins the writer lock and commits a later event at the old rate.
        write_rollout(&home, &format!("{}{}", rollout_prefix(), rollout_event()));
        assert_eq!(ledger.refresh(&home, event_ms).unwrap().events_added, 1);
        let db = ledger.open_connection().unwrap();
        let cost = || {
            db.query_row(
                "SELECT estimated_cost_microusd FROM usage_events WHERE occurred_at_ms=?1",
                [event_ms],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(cost(), 108);
        let (active, repriced) = ledger
            .sync_official_pricing_catalog(Some(catalog), fetched_at)
            .unwrap();
        assert!(repriced);
        assert_eq!(cost(), 216);
        assert!(
            !ledger
                .sync_official_pricing_catalog(active, event_ms)
                .unwrap()
                .1
        );
        assert!(
            !ledger
                .sync_official_pricing_catalog(None, event_ms)
                .unwrap()
                .1
        );
    }

    #[test]
    fn scan_waits_for_pricing_commit_before_reading_rates() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("home");
        let now = 1_785_580_000_000;
        ledger.refresh(&home, now - 2_000_000).unwrap();
        let document = "### Standard pricing data\n| Model | Input | Cached input | Output |\n| --- | --- | --- | --- |\n| gpt-5.6-sol | $1 | $1 | $1 |";
        let old = build_catalog(document, now - 1, None, None).unwrap();
        ledger
            .sync_official_pricing_catalog(Some(old), now)
            .unwrap();
        write_rollout(&home, &format!("{}{}", rollout_prefix(), rollout_event()));
        let new = build_catalog(&document.replace("$1", "$2"), now, None, None).unwrap();
        let mut writer = ledger.open_connection().unwrap();
        let reader = ledger.open_connection().unwrap();
        let tx = writer
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (committed_tx, committed_rx) = mpsc::channel();
        let scan = thread::spawn(move || {
            // SQLite calls this only when the scan actually reaches the competing writer.
            thread_local! {
                static WRITER: std::cell::OnceCell<(mpsc::Sender<()>, mpsc::Receiver<()>)> = const { std::cell::OnceCell::new() };
            }
            WRITER.with(|writer| writer.set((waiting_tx, committed_rx)).unwrap());
            reader
                .busy_handler(Some(|attempt| {
                    attempt == 0
                        && WRITER.with(|writer| {
                            let (waiting, committed) = writer.get().unwrap();
                            waiting.send(()).is_ok()
                                && committed.recv_timeout(Duration::from_secs(5)).is_ok()
                        })
                }))
                .unwrap();
            UsageLedger::scan_usage(reader, &home, now, std::time::Instant::now())
        });
        waiting_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        UsageLedger::sync_pricing_transaction(tx, Some(new), now).unwrap();
        committed_tx.send(()).unwrap();
        assert_eq!(scan.join().unwrap().unwrap().events_added, 1);
        let recorded = || {
            writer
                .query_row(
                    "SELECT pricing_rule_version, estimated_cost_microusd FROM usage_events",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                )
                .unwrap()
        };
        assert_eq!(recorded(), (now, 216));
        assert!(
            !ledger
                .sync_official_pricing_catalog(None, now + 1)
                .unwrap()
                .1
        );
        assert_eq!(recorded(), (now, 216));
    }

    #[test]
    fn reactivating_official_catalog_keeps_exactly_one_active() {
        let temp = tempfile::tempdir().unwrap();
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let catalog_a = build_catalog(
            "# Pricing\n\n### Standard pricing data\n\n| Model | Short context input | Short context output |\n| --- | --- | --- |\n| model-a | $1 | $2 |",
            1,
            None,
            None,
        )
        .unwrap();
        let catalog_b = build_catalog(
            "# Pricing\n\n### Standard pricing data\n\n| Model | Short context input | Short context output |\n| --- | --- | --- |\n| model-b | $2 | $3 |",
            2,
            None,
            None,
        )
        .unwrap();

        ledger
            .sync_official_pricing_catalog(Some(catalog_a.clone()), 1)
            .unwrap();
        ledger
            .sync_official_pricing_catalog(Some(catalog_b), 2)
            .unwrap();
        ledger
            .sync_official_pricing_catalog(Some(catalog_a.clone()), 3)
            .unwrap();

        let connection = ledger.open_connection().unwrap();
        let active: Vec<i64> = connection
            .prepare("SELECT version FROM official_pricing_catalogs WHERE active = 1")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(active, vec![catalog_a.version]);
    }

    #[test]
    fn migrates_v7_null_official_alias_duplicates_to_the_latest_single_mapping() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE account_identity_aliases (
                   source_kind TEXT NOT NULL,
                   provider_id TEXT,
                   local_account_id TEXT NOT NULL,
                   canonical_account_id TEXT NOT NULL,
                   identity_source TEXT NOT NULL,
                   created_at_ms INTEGER NOT NULL,
                   PRIMARY KEY (source_kind, provider_id, local_account_id)
                 );
                 INSERT INTO account_identity_aliases VALUES
                   ('official', NULL, 'local-a', 'canonical-old', 'official_external_id', 10),
                   ('official', NULL, 'local-a', 'canonical-newer', 'official_external_id', 20),
                   ('official', NULL, 'local-a', 'canonical-latest-rowid', 'official_external_id', 20);
                 PRAGMA user_version = 7;",
            )
            .unwrap();

        super::initialize_schema(&connection).unwrap();

        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, super::SCHEMA_VERSION);
        let aliases: Vec<(String, String)> = connection
            .prepare(
                "SELECT provider_id, canonical_account_id
                   FROM account_identity_aliases
                  WHERE source_kind = 'official' AND local_account_id = 'local-a'",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            aliases,
            vec![(
                (super::OFFICIAL_IDENTITY_PROVIDER_ID).into(),
                "canonical-latest-rowid".into()
            )]
        );
    }

    #[test]
    fn migrates_v5_subscription_rules_to_unpriced_without_readding_cursor_column() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE usage_cursors (
                   rollout_id TEXT PRIMARY KEY,
                   subagent_boundary_mode INTEGER NOT NULL DEFAULT 0
                     CHECK (subagent_boundary_mode IN (0, 1, 2))
                 );
                 CREATE TABLE pricing_rules (
                   id TEXT PRIMARY KEY,
                   version INTEGER NOT NULL,
                   active INTEGER NOT NULL,
                   scope_kind TEXT NOT NULL CHECK (scope_kind IN ('account_model', 'provider_model', 'global_model', 'provider_default')),
                   provider_id TEXT,
                   account_id TEXT,
                   model_pattern TEXT NOT NULL,
                   match_kind TEXT NOT NULL CHECK (match_kind IN ('exact', 'prefix')),
                   billing_mode TEXT NOT NULL CHECK (billing_mode IN ('token', 'subscription', 'unpriced')),
                   input_microusd_per_million INTEGER,
                   cached_read_microusd_per_million INTEGER,
                   cache_write_microusd_per_million INTEGER,
                   output_microusd_per_million INTEGER,
                   request_fee_microusd INTEGER,
                   cache_write_included_in_input INTEGER NOT NULL,
                   effective_from_ms INTEGER NOT NULL,
                   created_at_ms INTEGER NOT NULL,
                   updated_at_ms INTEGER NOT NULL
                 );
                 INSERT INTO pricing_rules VALUES (
                   'legacy-subscription', 1, 1, 'global_model', NULL, NULL,
                   'gpt-subscription', 'exact', 'subscription',
                   NULL, NULL, NULL, NULL, NULL, 1, 0, 1, 1
                 );
                 INSERT INTO pricing_rules VALUES (
                   'legacy-token', 1, 1, 'global_model', NULL, NULL,
                   'gpt-token', 'exact', 'token',
                   1000000, NULL, NULL, 2000000, NULL, 1, 0, 1, 1
                 );
                 PRAGMA user_version = 5;",
            )
            .unwrap();

        super::initialize_schema(&connection).unwrap();

        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, super::SCHEMA_VERSION);
        let migrated_mode: String = connection
            .query_row(
                "SELECT billing_mode FROM pricing_rules WHERE id = 'legacy-subscription'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(migrated_mode, "unpriced");
        let token_mode: String = connection
            .query_row(
                "SELECT billing_mode FROM pricing_rules WHERE id = 'legacy-token'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(token_mode, "token");
        let cursor_column_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('usage_cursors')
                 WHERE name = 'subagent_boundary_mode'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cursor_column_count, 1);
        let prefix_hash_column_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('usage_cursors')
                 WHERE name = 'prefix_sha256'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(prefix_hash_column_count, 1);
        assert!(
            connection
                .execute(
                    "UPDATE pricing_rules SET billing_mode = 'subscription'
                     WHERE id = 'legacy-subscription'",
                    [],
                )
                .is_err()
        );
    }

    #[test]
    fn rejects_saving_subscription_pricing_rules() {
        let temp = tempfile::tempdir().unwrap();
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();

        let error = ledger
            .usage_save_pricing_rule(SavePricingRule {
                id: String::new(),
                version: 0,
                active: true,
                scope_kind: PricingScopeKind::GlobalModel,
                provider_id: None,
                account_id: None,
                model_pattern: "gpt-subscription".into(),
                match_kind: PricingMatchKind::Exact,
                billing_mode: BillingMode::Subscription,
                input_usd_per_million: None,
                cached_read_usd_per_million: None,
                cache_write_usd_per_million: None,
                output_usd_per_million: None,
                request_fee_usd: None,
                cache_write_included_in_input: true,
                effective_from_ms: 0,
                created_at_ms: 0,
                updated_at_ms: 0,
            })
            .unwrap_err();

        match error {
            AppError::InvalidConfig(message) => {
                assert!(message.contains("订阅制"));
                assert!(message.contains("Token"));
            }
            other => panic!("expected invalid configuration error, got {other:?}"),
        }
        assert!(ledger.usage_list_pricing_rules(None).unwrap().is_empty());
        let connection = ledger.open_connection().unwrap();
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, super::SCHEMA_VERSION);
    }

    fn test_price_input() -> SavePricingRule {
        SavePricingRule {
            id: String::new(),
            version: 0,
            active: true,
            scope_kind: PricingScopeKind::GlobalModel,
            provider_id: None,
            account_id: None,
            model_pattern: "gpt-test".into(),
            match_kind: PricingMatchKind::Exact,
            billing_mode: BillingMode::Token,
            input_usd_per_million: Some("1".into()),
            cached_read_usd_per_million: None,
            cache_write_usd_per_million: None,
            output_usd_per_million: Some("2".into()),
            request_fee_usd: None,
            cache_write_included_in_input: true,
            effective_from_ms: 0,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }
    #[test]
    fn pricing_rule_rejects_stale_replacement_and_unconfirmed_overlap() {
        let temp = tempfile::tempdir().unwrap();
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let input = test_price_input();
        let saved = ledger.usage_save_pricing_rule(input.clone()).unwrap();
        assert!(ledger.usage_save_pricing_rule(input).is_err());
        let updated = ledger.usage_save_pricing_rule(saved.clone()).unwrap();
        assert_eq!(updated.effective_from_ms, saved.effective_from_ms);
        assert_eq!(updated.version, saved.version + 1);
        assert!(ledger.usage_save_pricing_rule(saved).is_err());
        let rules = ledger.usage_list_pricing_rules(None).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].id, updated.id);
    }
    #[test]
    fn failed_pricing_rule_insert_does_not_deactivate_old_rule() {
        let temp = tempfile::tempdir().unwrap();
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let input = test_price_input();
        let saved = ledger.usage_save_pricing_rule(input.clone()).unwrap();
        let connection = ledger.open_connection().unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_pricing_insert BEFORE INSERT ON pricing_rules
                 BEGIN SELECT RAISE(ABORT, 'forced insert failure'); END;",
            )
            .unwrap();
        drop(connection);

        let mut replacement = input;
        replacement.id = saved.id.clone();
        assert!(ledger.usage_save_pricing_rule(replacement).is_err());

        let connection = ledger.open_connection().unwrap();
        let active: i64 = connection
            .query_row(
                "SELECT active FROM pricing_rules WHERE id = ?1",
                rusqlite::params![saved.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active, 1);
    }

    #[test]
    fn classifies_known_log_providers_without_an_activation_record() {
        assert_eq!(
            super::classify_model_provider(Some("openai")),
            Some(UsageSourceKind::Official)
        );
        assert_eq!(
            super::classify_model_provider(Some("custom")),
            Some(UsageSourceKind::Provider)
        );
        assert_eq!(super::classify_model_provider(Some("unknown")), None);
    }

    #[test]
    fn confirmed_activation_wins_over_conflicting_log_provider() {
        let activation = ActivationSnapshot {
            effective_at_ms: 100,
            source_kind: UsageSourceKind::Provider,
            provider_id: Some("provider-1".into()),
            account_id: Some("account-1".into()),
            model_provider: Some("custom".into()),
            display_name_snapshot: "API 服务 · Key".into(),
            auth_source: Some("api_key".into()),
        };
        let event = ParsedUsageEvent {
            reply: None,
            requested_tier: None,
            combined_since_ms: None,
            actual_tier: None,
            plan_type: None,
            free_review: false,
            ordinal: 0,
            occurred_at_ms: 200,
            model: "gpt-5.6-luna".into(),
            model_provider: Some("openai".into()),
            usage: TokenUsage {
                input_tokens: 1,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 1,
                reasoning_output_tokens: 0,
                total_tokens: 2,
            },
            quality: UsageQuality::Complete,
        };

        assert!(matches!(
            super::resolve_attribution(&[activation], &event),
            super::AttributionOutcome::Confirmed(ActivationSnapshot {
                source_kind: UsageSourceKind::Provider,
                provider_id: Some(_),
                account_id: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn official_activation_keeps_official_pricing_when_log_provider_is_custom() {
        let activation = ActivationSnapshot {
            effective_at_ms: 100,
            source_kind: UsageSourceKind::Official,
            provider_id: None,
            account_id: Some("official-account".into()),
            model_provider: Some("openai".into()),
            display_name_snapshot: "官方账号".into(),
            auth_source: Some("openai_oauth".into()),
        };
        let event = ParsedUsageEvent {
            reply: None,
            requested_tier: None,
            combined_since_ms: None,
            actual_tier: None,
            plan_type: None,
            free_review: false,
            ordinal: 0,
            occurred_at_ms: 200,
            model: "gpt-5.6-luna".into(),
            model_provider: Some("custom".into()),
            usage: TokenUsage {
                input_tokens: 1,
                cached_input_tokens: 0,
                cache_write_input_tokens: 0,
                output_tokens: 1,
                reasoning_output_tokens: 0,
                total_tokens: 2,
            },
            quality: UsageQuality::Complete,
        };

        assert!(matches!(
            super::resolve_attribution(&[activation], &event),
            super::AttributionOutcome::Confirmed(ActivationSnapshot {
                source_kind: UsageSourceKind::Official,
                account_id: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn ignores_usage_that_exists_before_the_collection_epoch() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let old_log = format!("{}{}", rollout_prefix(), rollout_event());
        write_rollout(&home, &old_log);
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        save_test_catalog(&ledger);

        let refreshed = ledger.refresh(&home, 1_754_121_000_000).unwrap();
        let overview = query(&ledger);

        assert_eq!(refreshed.events_added, 0);
        assert_eq!(overview.totals.requests, 0);
        assert!(overview.rows.is_empty());
        assert_eq!(overview.collection_started_at_ms, Some(1_754_121_000_000));
    }

    pub(super) fn query(ledger: &UsageLedger) -> crate::models::UsageOverview {
        ledger
            .query(UsageQuery {
                range: UsageRange {
                    start_at_ms: 1_785_542_400_000,
                    end_at_ms: 1_785_628_800_000,
                },
                group_by: UsageGroupBy::Model,
            })
            .unwrap()
    }

    #[test]
    fn reprice_prices_historical_provider_events_from_the_range_start() {
        // 事件发生在规则创建之前；规则从重算范围起点生效（前端“保存后重算当前范围”的行为），
        // 重算后历史事件也必须按新价格估算。
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let path = write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let collection_epoch = DateTime::parse_from_rfc3339("2026-08-02T03:00:00Z")
            .unwrap()
            .timestamp_millis();
        let activation_at = DateTime::parse_from_rfc3339("2026-08-02T03:59:00Z")
            .unwrap()
            .timestamp_millis();
        let event_at = DateTime::parse_from_rfc3339("2026-08-02T04:00:01Z")
            .unwrap()
            .timestamp_millis();

        ledger.refresh(&home, collection_epoch).unwrap();
        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: activation_at,
                source_kind: UsageSourceKind::Provider,
                provider_id: Some("provider-1".into()),
                account_id: None,
                model_provider: Some("custom".into()),
                display_name_snapshot: "API 服务".into(),
                auth_source: Some("api_key".into()),
            })
            .unwrap();
        {
            use std::io::Write;

            let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(provider_switch_event().as_bytes()).unwrap();
        }
        ledger.refresh(&home, event_at).unwrap();

        // 规则 effective_from = 范围起点（collection_epoch），早于事件时间。
        ledger
            .usage_save_pricing_rule(SavePricingRule {
                id: String::new(),
                version: 0,
                active: true,
                scope_kind: PricingScopeKind::ProviderModel,
                provider_id: Some("provider-1".into()),
                account_id: None,
                model_pattern: "gpt-5.6-luna".into(),
                match_kind: PricingMatchKind::Exact,
                billing_mode: BillingMode::Token,
                input_usd_per_million: Some("2".into()),
                cached_read_usd_per_million: None,
                cache_write_usd_per_million: None,
                output_usd_per_million: Some("8".into()),
                request_fee_usd: None,
                cache_write_included_in_input: true,
                effective_from_ms: collection_epoch,
                created_at_ms: 0,
                updated_at_ms: 0,
            })
            .unwrap();
        assert!(
            collection_epoch < event_at,
            "rule effective_from must precede event"
        );

        let repriced = ledger
            .reprice(UsageRange {
                start_at_ms: collection_epoch,
                end_at_ms: event_at + 1,
            })
            .unwrap();
        assert!(repriced.events_repriced >= 1);

        let overview = ledger
            .query(UsageQuery {
                range: UsageRange {
                    start_at_ms: collection_epoch,
                    end_at_ms: event_at + 1,
                },
                group_by: UsageGroupBy::Model,
            })
            .unwrap();
        let row = overview
            .rows
            .iter()
            .find(|row| row.model == "gpt-5.6-luna")
            .expect("应找到 gpt-5.6-luna 用量行");
        // 事件发生在规则创建之前，重算后必须按新价格估算（partial 表示
        // 日志字段不全但费用已按规则计算），而不是停留在“未配置价格”。
        assert_ne!(row.cost_status, CostStatus::Unpriced);
        assert!(row.estimated_cost_microusd.unwrap_or(0) > 0);
        assert_eq!(row.pricing_rule_name.as_deref(), Some("gpt-5.6-luna"));
    }

    #[test]
    fn refreshes_and_queries_local_usage_through_the_ledger_interface() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        save_test_catalog(&ledger);

        assert_eq!(
            ledger
                .refresh(&home, 1_754_121_000_000)
                .unwrap()
                .events_added,
            0
        );
        append_new_usage(&home);
        let refreshed = ledger.refresh(&home, 1_754_121_001_000).unwrap();
        let overview = query(&ledger);

        assert_eq!(refreshed.files_scanned, 1);
        assert_eq!(
            refreshed.events_added, 1,
            "warnings: {:?}",
            refreshed.warnings
        );
        assert_eq!(overview.totals.requests, 1);
        assert_eq!(overview.totals.tokens.total_tokens, 108);
        assert_eq!(overview.totals.tokens.cached_input_tokens, 20);
        assert_eq!(overview.rows.len(), 1);
        assert_eq!(overview.rows[0].model, "gpt-5.6-sol");
        assert_eq!(overview.rows[0].source_kind, UsageSourceKind::Official);
        assert_eq!(overview.rows[0].source_name, "官方 OpenAI（账号未确认）");
        assert_eq!(
            overview.rows[0].pricing_rule_name.as_deref(),
            Some("OpenAI 官方参考价")
        );
    }

    #[test]
    fn repeated_refresh_does_not_duplicate_events() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();

        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        append_new_usage(&home);
        let refreshed = ledger.refresh(&home, 1_754_121_001_000).unwrap();
        assert_eq!(
            refreshed.events_added, 1,
            "warnings: {:?}",
            refreshed.warnings
        );
        let unchanged = ledger.refresh(&home, 1_754_121_001_000).unwrap();
        assert_eq!(unchanged.events_added, 0);
        assert_eq!(
            unchanged.files_opened, 0,
            "无变化扫描不应读取任何 JSONL 正文"
        );
        assert_eq!(unchanged.files_skipped, unchanged.files_scanned);
        assert_eq!(query(&ledger).totals.requests, 1);
    }

    pub(super) fn cumulative_snapshot(
        timestamp: &str,
        input: u64,
        output: u64,
        cumulative: u64,
    ) -> String {
        let usage = serde_json::json!({
            "input_tokens": input, "cached_input_tokens": 0, "cache_write_input_tokens": 0,
            "output_tokens": output, "reasoning_output_tokens": 0, "total_tokens": input + output
        });
        let mut total = usage.clone();
        total["input_tokens"] = serde_json::json!(input * cumulative);
        total["output_tokens"] = serde_json::json!(output * cumulative);
        total["total_tokens"] = serde_json::json!((input + output) * cumulative);
        format!(
            "{}\n",
            serde_json::json!({
                "timestamp": timestamp, "type": "event_msg", "payload": {
                    "type": "token_count", "info": {"last_token_usage": usage, "total_token_usage": total}
                }
            })
        )
    }

    #[test]
    fn usage_replay_keeps_parent_and_children_separate_across_refreshes() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let app = temp.path().join("app");
        let ledger = UsageLedger::open(&app).unwrap();
        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        let snapshot = cumulative_snapshot("2026-08-01T10:00:01Z", 100, 8, 1);
        let parent = write_rollout(&home, &format!("{}{snapshot}", rollout_prefix()));
        for (child, input) in [("child-a", 11), ("child-b", 22)] {
            let header = serde_json::json!({"type":"session_meta", "payload": {
                "id":child, "model_provider":"openai",
                "source":{"subagent":{"thread_spawn":{"parent_thread_id":"rollout-ledger"}}}
            }});
            let boundary = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n{\"type\":\"inter_agent_communication_metadata\",\"payload\":{\"trigger_turn\":true}}\n";
            fs::write(
                parent.with_file_name(format!("z-{child}.jsonl")),
                format!(
                    "{header}\n{}{snapshot}{boundary}{}",
                    rollout_prefix(),
                    cumulative_snapshot("2026-08-01T10:00:02Z", input, 4, 1)
                ),
            )
            .unwrap();
        }
        ledger.refresh(&home, 1_754_121_001_000).unwrap();
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 149);
        assert_eq!(query(&ledger).totals.requests, 3);
        drop(ledger);
        let ledger = UsageLedger::open(&app).unwrap();
        use std::io::Write;
        let mut file = fs::OpenOptions::new().append(true).open(parent).unwrap();
        file.write_all(cumulative_snapshot("2026-08-01T10:00:03Z", 100, 8, 1).as_bytes())
            .unwrap();
        let refreshed = ledger.refresh(&home, 1_754_121_002_000).unwrap();
        assert_eq!(refreshed.events_added, 0);
        file.write_all(cumulative_snapshot("2026-08-01T10:00:04Z", 100, 8, 2).as_bytes())
            .unwrap();
        ledger.refresh(&home, 1_754_121_003_000).unwrap();
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 257);
        assert_eq!(query(&ledger).totals.requests, 4);
    }

    #[test]
    fn usage_replay_ignores_repeated_cumulative_snapshots() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        write_rollout(
            &home,
            &format!(
                "{}{}{}{}",
                rollout_prefix(),
                cumulative_snapshot("2026-08-01T10:00:01Z", 100, 8, 1),
                cumulative_snapshot("2026-08-01T10:00:02Z", 100, 8, 1),
                cumulative_snapshot("2026-08-01T10:00:03Z", 100, 8, 2)
            ),
        );
        ledger.refresh(&home, 1_754_121_001_000).unwrap();
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 216);
        assert_eq!(query(&ledger).totals.requests, 2);
    }

    #[test]
    fn usage_replay_upgrade_failure_preserves_events_cursors_and_version() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        write_rollout(
            &home,
            &format!(
                "{}{}",
                rollout_prefix(),
                cumulative_snapshot("2026-08-01T10:00:01Z", 100, 8, 1)
            ),
        );
        ledger.refresh(&home, 1_754_121_001_000).unwrap();
        let connection = ledger.open_connection().unwrap();
        connection
            .execute_batch(
                "UPDATE usage_metadata SET value = '5' WHERE key = 'usage_parser_version';
            CREATE TRIGGER fail_rebuild BEFORE INSERT ON usage_events BEGIN
                SELECT RAISE(ABORT, 'simulated insert failure'); END;",
            )
            .unwrap();
        assert!(ledger.refresh(&home, 1_754_121_002_000).is_err());
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 108);
        assert_eq!(
            super::read_metadata(&connection, super::PARSER_VERSION_METADATA_KEY)
                .unwrap()
                .as_deref(),
            Some("5")
        );
        let cursors: i64 = connection
            .query_row("SELECT count(*) FROM usage_cursors", [], |row| row.get(0))
            .unwrap();
        assert_eq!(cursors, 1);
        connection
            .execute_batch("DROP TRIGGER fail_rebuild;")
            .unwrap();
        ledger.refresh(&home, 1_754_121_003_000).unwrap();
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 108);
        assert_eq!(
            super::read_metadata(&connection, super::PARSER_VERSION_METADATA_KEY)
                .unwrap()
                .as_deref(),
            Some(super::PARSER_VERSION)
        );
    }

    #[test]
    fn parser_upgrade_rolls_back_only_the_file_with_an_overflowing_event() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let start = 1_754_121_000_000;
        ledger.refresh(&home, start).unwrap();
        let log = format!("{}{}", rollout_prefix(), rollout_event());
        let broken = write_rollout(&home, &log);
        ledger.refresh(&home, start + 1).unwrap();
        let db = ledger.open_connection().unwrap();
        let cursor = || {
            db.query_row("SELECT byte_offset, prefix_sha256 FROM usage_cursors WHERE rollout_id='rollout-ledger'", [],
            |row| Ok((row.get::<_,i64>(0)?, row.get::<_,String>(1)?))).unwrap()
        };
        let original = cursor();
        db.execute(
            "UPDATE usage_metadata SET value='5' WHERE key='usage_parser_version'",
            [],
        )
        .unwrap();
        fs::write(
            &broken,
            format!(
                "{}{}",
                log,
                rollout_event_later().replace(
                    "\"input_tokens\":100",
                    "\"input_tokens\":9223372036854775808"
                )
            ),
        )
        .unwrap();
        fs::write(
            broken.with_file_name("rollout-healthy.jsonl"),
            log.replace("rollout-ledger", "healthy"),
        )
        .unwrap();
        let result = ledger.refresh(&home, start + 2).unwrap();
        assert_eq!(result.events_added, 1);
        assert_eq!(result.warnings.len(), 1);
        assert!(result.warnings[0].message.contains("SQLite"));
        assert_eq!(cursor(), original);
        assert_eq!(query(&ledger).totals.requests, 2);
        let reopened = UsageLedger::open(&temp.path().join("app")).unwrap();
        assert_eq!(reopened.refresh(&home, start + 3).unwrap().events_added, 0);
        fs::write(&broken, format!("{log}{}", rollout_event_later())).unwrap();
        let repaired = reopened.refresh(&home, start + 4).unwrap();
        assert!(repaired.warnings.is_empty());
        assert_eq!(repaired.events_added, 2);
        assert_eq!(query(&reopened).totals.requests, 3);
        assert_eq!(reopened.refresh(&home, start + 5).unwrap().events_added, 0);
    }

    #[test]
    fn parser_upgrade_isolates_unidentified_log_and_replays_it_once_after_repair() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let root = temp.path().join("app");
        let ledger = UsageLedger::open(&root).unwrap();
        let start = 1_754_121_000_000;
        ledger.refresh(&home, start).unwrap();
        let log = format!("{}{}", rollout_prefix(), rollout_event());
        let broken = write_rollout(&home, &log);
        ledger.refresh(&home, start + 1).unwrap();
        let before = query(&ledger).totals.tokens.total_tokens;
        assert!(before > 0);
        let connection = ledger.open_connection().unwrap();
        connection
            .execute(
                "UPDATE usage_metadata SET value='5' WHERE key='usage_parser_version'",
                [],
            )
            .unwrap();
        fs::write(&broken, "invalid header\n").unwrap();
        let healthy = broken.with_file_name("rollout-healthy.jsonl");
        fs::write(&healthy, log.replace("rollout-ledger", "healthy")).unwrap();
        let result = ledger.refresh(&home, start + 2).unwrap();
        assert_eq!(result.events_added, 1);
        assert_eq!(result.warnings.len(), 1);
        assert_eq!(
            result.warnings[0].path.as_deref().map(std::path::Path::new),
            Some(broken.as_path())
        );
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 2 * before);
        drop(ledger);
        let ledger = UsageLedger::open(&root).unwrap();
        assert_eq!(ledger.refresh(&home, start + 3).unwrap().events_added, 0);
        fs::write(&broken, &log).unwrap();
        let repaired = ledger.refresh(&home, start + 4).unwrap();
        assert_eq!(repaired.events_added, 1);
        assert!(repaired.warnings.is_empty());
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 2 * before);
        assert_eq!(ledger.refresh(&home, start + 5).unwrap().events_added, 0);
    }

    #[test]
    fn usage_replay_upgrade_preserves_history_without_source_files() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        let old = write_rollout(
            &home,
            &format!(
                "{}{}",
                rollout_prefix(),
                cumulative_snapshot("2026-08-01T10:00:01Z", 100, 8, 1)
            ),
        );
        ledger.refresh(&home, 1_754_121_001_000).unwrap();
        fs::remove_file(old).unwrap();
        write_rollout(
            &home,
            &format!(
                "{}{}",
                rollout_prefix().replace("rollout-ledger", "new-rollout"),
                cumulative_snapshot("2026-08-01T10:00:02Z", 11, 4, 1)
            ),
        );
        ledger
            .open_connection()
            .unwrap()
            .execute(
                "UPDATE usage_metadata SET value = '5' WHERE key = 'usage_parser_version'",
                [],
            )
            .unwrap();
        ledger.refresh(&home, 1_754_121_002_000).unwrap();
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 123);
        assert_eq!(query(&ledger).totals.requests, 2);
    }

    #[test]
    fn legacy_boundary_warning_clears_when_child_task_starts() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let start = 1_785_542_400_000;
        ledger.refresh(&home, start).unwrap();
        let path = write_rollout(
            &home,
            &format!("{}\n{}", subagent_metadata(), subagent_prefix_tail()),
        );
        let first = ledger.refresh(&home, start + 1000).unwrap();
        assert_eq!(first.warnings.len(), 1);
        assert_eq!(first.warnings[0].message, super::PENDING_BOUNDARY_WARNING);
        // A pre-upgrade ledger has only the last scan's warnings and cursor.
        ledger
            .open_connection()
            .unwrap()
            .execute(
                "DELETE FROM usage_metadata WHERE key=?1",
                [super::SCAN_GAPS],
            )
            .unwrap();
        let unchanged = ledger.refresh(&home, start + 2000).unwrap();
        assert_eq!(unchanged.warnings.len(), 1);
        assert_eq!(unchanged.files_opened, 0);
        fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(subagent_started_event().as_bytes())
            .unwrap();
        let resolved = ledger.refresh(&home, start + 3000).unwrap();
        assert!(resolved.warnings.is_empty());
        assert_eq!(resolved.events_added, 1);
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 15);
    }

    #[test]
    fn usage_replay_keeps_scan_warnings_visible_in_overview() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        write_rollout(
            &home,
            &format!(
                "{}{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{}}}}}}\n",
                rollout_prefix()
            ),
        );
        let refreshed = ledger.refresh(&home, 1_754_121_001_000).unwrap();
        assert_eq!(refreshed.warnings.len(), 1);
        let overview = query(&ledger);
        assert_eq!(overview.warnings.len(), 1);
        assert_eq!(overview.warnings[0].message, refreshed.warnings[0].message);

        // Simulate opening a ledger written by the old scanner.
        ledger
            .open_connection()
            .unwrap()
            .execute(
                "DELETE FROM usage_metadata WHERE key=?1",
                [super::SCAN_GAPS],
            )
            .unwrap();
        let reopened = UsageLedger::open(&temp.path().join("app")).unwrap();
        assert_eq!(
            reopened
                .refresh(&home, 1_754_121_002_000)
                .unwrap()
                .warnings
                .len(),
            1
        );
        append_new_usage(&home);
        assert_eq!(
            reopened
                .refresh(&home, 1_754_121_003_000)
                .unwrap()
                .warnings
                .len(),
            1
        );
        let count = || {
            super::read_metadata(
                &reopened.open_connection().unwrap(),
                "last_refresh_warning_count",
            )
            .unwrap()
            .unwrap()
        };
        assert_eq!(count(), "1");
        write_rollout(&home, &format!("{}{}", rollout_prefix(), rollout_event()));
        assert!(
            reopened
                .refresh(&home, 1_754_121_004_000)
                .unwrap()
                .warnings
                .is_empty()
        );
        assert_eq!(count(), "0");
        assert_eq!(query(&reopened).totals.requests, 1);
    }

    #[test]
    fn complete_initial_snapshot_is_the_baseline_without_a_task_marker() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_785_578_400_000;
        let initial = format!(
            "{}{}",
            rollout_prefix(),
            cumulative_snapshot("2026-08-01T09:59:59Z", 100, 8, 1)
        );
        let path = write_rollout(&home, &initial);
        assert_eq!(ledger.refresh(&home, now).unwrap().events_added, 0);
        let db = ledger.open_connection().unwrap();
        let baseline = db
            .query_row("SELECT last_cumulative_usage FROM usage_cursors", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap();
        assert_ne!(baseline, "null");
        // Simulate the previous initial scan, which counted the ordinal but
        // ignored the snapshot while waiting for a child task marker.
        db.execute_batch(
            "UPDATE usage_cursors SET last_cumulative_usage='null', speed_state='{}';",
        )
        .unwrap();
        let duplicate = cumulative_snapshot("2026-08-01T10:00:01Z", 100, 8, 1);
        fs::write(&path, format!("{initial}{duplicate}")).unwrap();
        assert_eq!(ledger.refresh(&home, now + 1500).unwrap().events_added, 0);
        let added = cumulative_snapshot("2026-08-01T10:00:02Z", 100, 8, 2);
        fs::write(&path, format!("{initial}{duplicate}{added}")).unwrap();
        assert_eq!(ledger.refresh(&home, now + 3000).unwrap().events_added, 1);
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 108);
        assert_eq!(ledger.refresh(&home, now + 4000).unwrap().files_opened, 0);
    }

    #[test]
    fn cumulative_gap_preserves_tokens_without_charging_the_latest_account() {
        for (switched, returned) in [(true, false), (true, true), (false, false)] {
            let (temp, ledger) = estimate_test_ledger();
            let home = temp.path().join("codex");
            let now = 1_785_578_400_000;
            save_test_catalog(&ledger);
            ledger.refresh(&home, now - 20_000).unwrap();
            let activate = |account: &str, time| {
                ledger
                    .record_activation(ActivationRecord {
                        effective_at_ms: time,
                        source_kind: UsageSourceKind::Official,
                        provider_id: None,
                        account_id: Some(account.into()),
                        model_provider: Some("openai".into()),
                        display_name_snapshot: format!("{account}-{time}"),
                        auth_source: Some("openai_oauth".into()),
                    })
                    .unwrap()
            };
            activate("a", now);
            activate(if switched { "b" } else { "a" }, now + 1500);
            if returned {
                activate("a", now + 1700);
            }
            let latest = if switched && !returned { "b" } else { "a" };
            ledger
                .sync_official_account_identities(&[
                    ("a".into(), "a".into()),
                    ("b".into(), "b".into()),
                ])
                .unwrap();
            let first = cumulative_snapshot("2026-08-01T10:00:01Z", 10, 0, 1);
            let gap = cumulative_snapshot("2026-08-01T10:00:02Z", 5, 0, 13);
            let next = cumulative_snapshot("2026-08-01T10:00:03Z", 5, 0, 14);
            let path = write_rollout(&home, &format!("{}{first}{gap}{next}", rollout_prefix()));
            ledger.refresh(&home, now + 4000).unwrap();
            assert_eq!(query(&ledger).totals.tokens.total_tokens, 70);
            let db = ledger.open_connection().unwrap();
            let id = db
                .query_row(
                    "SELECT account_id FROM usage_events WHERE total_tokens=55",
                    [],
                    |row| row.get::<_, Option<String>>(0),
                )
                .unwrap();
            assert_eq!(id.as_deref(), (!switched).then_some("a"));
            ledger
                .reprice(UsageRange {
                    start_at_ms: now,
                    end_at_ms: now + 4000,
                })
                .unwrap();
            let price = db
                .query_row(
                    "SELECT estimated_cost_microusd FROM usage_events WHERE total_tokens=55",
                    [],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .unwrap();
            assert_eq!(price, (!switched).then_some(55));
            if switched && !returned {
                // A v2 scan assigned the full cumulative gap to the latest login.
                db.execute_batch("UPDATE usage_events SET account_id='b',cost_status='estimated',estimated_cost_microusd=55 WHERE total_tokens=55;
                    DELETE FROM usage_metadata WHERE key='cumulative_attribution_v4';").unwrap();
                let offline = temp.path().join("offline.jsonl");
                fs::rename(&path, &offline).unwrap();
                ledger.refresh(&home, now + 4200).unwrap();
                assert!(
                    !ledger
                        .estimate_account_quota("b", &[(20, now / 1000 + 10, 50.0)], now + 4000)
                        .unwrap()[0]
                        .success
                );
                let archived = home.join("archived_sessions");
                fs::create_dir_all(&archived).unwrap();
                fs::rename(offline, archived.join("moved.jsonl")).unwrap();
                let upgraded = ledger.refresh(&home, now + 4500).unwrap();
                assert_eq!((upgraded.events_added, upgraded.files_opened), (0, 1));
                assert_eq!(query(&ledger).totals.tokens.total_tokens, 70);
                assert_eq!(db.query_row("SELECT count(*) FROM usage_events WHERE account_id IS NULL AND estimated_cost_microusd IS NULL AND total_tokens=55",[], |r|r.get::<_,i64>(0)).unwrap(),1);
                assert_eq!(ledger.refresh(&home, now + 4600).unwrap().files_opened, 0);
            }
            let windows = ledger
                .estimate_account_quota(
                    latest,
                    &[(20, now / 1000 + 10, 50.0), (2, now / 1000 + 5, 50.0)],
                    now + 4000,
                )
                .unwrap();
            assert_eq!(windows[0].success, !switched, "{:?}", windows[0].reason);
            assert!(windows[1].success, "{:?}", windows[1].reason);
        }
    }

    #[test]
    fn official_to_api_gap_blocks_quota_and_rechecks_legacy_provider_rows() {
        let (temp, ledger) = estimate_test_ledger();
        let home = temp.path().join("codex");
        let now = 1_785_578_400_000;
        save_test_catalog(&ledger);
        ledger.refresh(&home, now - 20_000).unwrap();
        ledger
            .sync_official_account_identities(&[("a".into(), "a".into())])
            .unwrap();
        for (provider, offset) in [(false, 0), (true, 1500)] {
            ledger
                .record_activation(ActivationRecord {
                    effective_at_ms: now + offset,
                    source_kind: if provider {
                        UsageSourceKind::Provider
                    } else {
                        UsageSourceKind::Official
                    },
                    provider_id: provider.then(|| "relay".into()),
                    account_id: Some(if provider { "b" } else { "a" }.into()),
                    model_provider: Some(if provider { "custom" } else { "openai" }.into()),
                    display_name_snapshot: "fixture".into(),
                    auth_source: Some(if provider { "api_key" } else { "openai_oauth" }.into()),
                })
                .unwrap();
        }
        let first = cumulative_snapshot("2026-08-01T10:00:01Z", 10, 0, 1);
        let gap = cumulative_snapshot("2026-08-01T10:00:02Z", 5, 0, 13);
        let next = cumulative_snapshot("2026-08-01T10:00:03Z", 5, 0, 14);
        let path = write_rollout(&home, &format!("{}{first}{gap}{next}", rollout_prefix()));
        ledger.refresh(&home, now + 4000).unwrap();
        let db = ledger.open_connection().unwrap();
        let estimate = |end| {
            ledger
                .estimate_account_quota("a", &[(20, now / 1000 + 10, 50.0)], end)
                .unwrap()[0]
                .success
        };
        let check = || {
            let overview = query(&ledger);
            assert_eq!(overview.totals.tokens.total_tokens, 70);
            assert_eq!(overview.totals.unattributed_tokens, 55);
            assert!(estimate(now + 2000)); // the snapshot end is exclusive
            assert!(!estimate(now + 4000));
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM usage_events WHERE total_tokens=55
                      AND source_kind='unattributed' AND account_id IS NULL AND provider_id IS NULL
                      AND cost_status='unattributed' AND estimated_cost_microusd IS NULL
                      AND pricing_rule_id IS NULL",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap(),
                1
            );
        };
        check();
        ledger
            .reprice(UsageRange {
                start_at_ms: now,
                end_at_ms: now + 4000,
            })
            .unwrap();
        check();
        // Older ledgers either charged the last API login or cleared the
        // account but still counted the gap as a provider-only event.
        for billed in [true, false] {
            db.execute_batch(
                "INSERT OR REPLACE INTO usage_metadata VALUES ('cumulative_attribution_v3','[]');
                 DELETE FROM usage_metadata WHERE key='cumulative_attribution_v4';
                 UPDATE usage_events SET source_kind='provider' WHERE total_tokens=55;
                 UPDATE usage_events SET estimated_cost_microusd=123,cost_status='estimated'
                   WHERE total_tokens=5;",
            )
            .unwrap();
            if billed {
                db.execute_batch(
                    "UPDATE usage_events SET account_id='b',provider_id='relay',
                       estimated_cost_microusd=55,cost_status='estimated',pricing_rule_id='legacy'
                     WHERE total_tokens=55;",
                )
                .unwrap();
            }
            let offline = temp.path().join("offline.jsonl");
            fs::rename(&path, &offline).unwrap();
            ledger.refresh(&home, now + 4100).unwrap();
            assert!(!estimate(now + 4000));
            fs::rename(&offline, &path).unwrap();
            let replay = ledger.refresh(&home, now + 4200).unwrap();
            assert_eq!((replay.events_added, replay.files_opened), (0, 1));
            check();
            assert_eq!(
                db.query_row(
                    "SELECT estimated_cost_microusd FROM usage_events
                     WHERE total_tokens=5 AND provider_id='relay' AND account_id='b'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap(),
                123
            );
            assert_eq!(ledger.refresh(&home, now + 4300).unwrap().files_opened, 0);
        }
    }

    #[test]
    fn initial_partial_line_updates_context_without_billing_or_persisting_a_false_warning() {
        for legacy_speed in [false, true] {
            let (temp, ledger) = estimate_test_ledger();
            let home = temp.path().join("codex");
            let now = 1_785_578_400_000_i64;
            let original = format!("{}{}", rollout_prefix(), rollout_event());
            let path = write_rollout(&home, &original[..original.len() - 20]);
            ledger.refresh(&home, now).unwrap();
            if legacy_speed {
                ledger
                    .open_connection()
                    .unwrap()
                    .execute("UPDATE usage_cursors SET speed_state=NULL", [])
                    .unwrap();
            }
            assert_eq!(ledger.refresh(&home, now + 1).unwrap().files_opened, 0);
            fs::write(&path, &original[..original.len() - 4]).unwrap();
            let pending = ledger.refresh(&home, now + 2).unwrap();
            assert_eq!((pending.events_added, pending.partial_lines), (0, 1));
            assert!(pending.warnings.is_empty());
            assert_eq!(ledger.refresh(&home, now + 3).unwrap().files_opened, 0);
            fs::write(&path, format!("{original}{}", rollout_event_later())).unwrap();
            let finished = ledger.refresh(&home, now + 3000).unwrap();
            assert_eq!((finished.events_added, finished.partial_lines), (1, 0));
            assert!(finished.warnings.is_empty());
            assert_eq!(
                ledger
                    .open_connection()
                    .unwrap()
                    .query_row("SELECT event_ordinal FROM usage_events", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                1
            );
            assert_eq!(ledger.refresh(&home, now + 4000).unwrap().files_opened, 0);
        }
    }

    #[test]
    fn partial_tail_stays_visible_until_completed_without_reading_unchanged_files() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        let text = format!("{}{}", rollout_prefix(), rollout_event());
        write_rollout(&home, text.trim_end());
        assert_eq!(
            ledger
                .refresh(&home, 1_754_121_001_000)
                .unwrap()
                .partial_lines,
            1
        );
        let next = ledger.refresh(&home, 1_754_121_002_000).unwrap();
        assert_eq!((next.partial_lines, next.files_opened), (1, 0));
        assert_eq!(query(&ledger).warnings.len(), 1);
        let unavailable = temp.path().join("temporarily-offline");
        assert_eq!(
            ledger
                .refresh(&unavailable, 1_754_121_002_500)
                .unwrap()
                .partial_lines,
            1
        );
        write_rollout(&home, &text);
        let complete = ledger.refresh(&home, 1_754_121_003_000).unwrap();
        assert_eq!((complete.partial_lines, complete.events_added), (0, 1));
        assert!(query(&ledger).warnings.is_empty());
    }

    #[test]
    fn scan_warning_metadata_failure_rolls_back_events_and_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        write_rollout(
            &home,
            &format!("{}{}bad\n", rollout_prefix(), rollout_event()),
        );
        let db = ledger.open_connection().unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_count BEFORE INSERT ON usage_metadata
            WHEN NEW.key='last_refresh_warning_count' BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        )
        .unwrap();
        assert!(ledger.refresh(&home, 1_754_121_001_000).is_err());
        assert_eq!(query(&ledger).totals.requests, 0);
        assert_eq!(
            super::read_metadata(&db, "last_refreshed_at_ms")
                .unwrap()
                .as_deref(),
            Some("1754121000000")
        );
        db.execute_batch("DROP TRIGGER fail_count").unwrap();
        let recovered = ledger.refresh(&home, 1_754_121_002_000).unwrap();
        assert_eq!((recovered.events_added, recovered.warnings.len()), (1, 1));
    }

    #[test]
    fn usage_replay_paginated_files_keep_independent_physical_cursors() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        let logical = "01a0e2e9-a50b-79a2-a0ec-0fef03758d95";
        let physical = "01a0e2eb-a8a1-7492-8005-9ff6e0941e8b";
        let prefix = rollout_prefix().replace("rollout-ledger", logical);
        let first = write_rollout(
            &home,
            &format!(
                "{prefix}{}",
                cumulative_snapshot("2026-08-01T10:00:01Z", 100, 8, 1)
            ),
        );
        let parent = first.parent().unwrap().to_path_buf();
        fs::rename(
            &first,
            parent.join(format!("rollout-2026-08-01T10-00-00-{logical}.jsonl")),
        )
        .unwrap();
        fs::write(
            parent.join(format!(
                "rollout-2026-08-01T10-00-02-{logical}_{physical}.jsonl"
            )),
            format!(
                "{prefix}{}",
                cumulative_snapshot("2026-08-01T10:00:03Z", 100, 8, 2)
            ),
        )
        .unwrap();
        ledger.refresh(&home, 1_754_121_001_000).unwrap();
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 216);
        assert_eq!(query(&ledger).totals.requests, 2);
        let refreshed = ledger.refresh(&home, 1_754_121_002_000).unwrap();
        assert_eq!(refreshed.events_added, 0);
        assert_eq!(refreshed.files_opened, 0);
    }

    #[test]
    #[ignore = "requires a frozen local diagnostic snapshot; never points at live app data"]
    fn usage_replay_diagnostic_snapshot() {
        let snapshot = std::env::var("CODEX_TOOLS_USAGE_SNAPSHOT").expect("snapshot directory");
        let root = Path::new(&snapshot);
        assert!(root.join("snapshot.json").is_file());
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("snapshot.json")).unwrap()).unwrap();
        let ledger = UsageLedger::open(&root.join("data")).unwrap();
        let refreshed = ledger
            .refresh(&root.join("home"), metadata["nowMs"].as_i64().unwrap())
            .unwrap();
        assert!(
            refreshed
                .warnings
                .iter()
                .all(|warning| warning.message == "跳过超过 8 MB 的会话日志行。"),
            "{:?}",
            refreshed.warnings
        );
        let overview = ledger
            .query(UsageQuery {
                range: UsageRange {
                    start_at_ms: metadata["startMs"].as_i64().unwrap(),
                    end_at_ms: metadata["nowMs"].as_i64().unwrap() + 1,
                },
                group_by: UsageGroupBy::Model,
            })
            .unwrap();
        assert_eq!(
            overview.totals.tokens.total_tokens,
            metadata["expectedTotal"].as_u64().unwrap()
        );
        assert_eq!(
            overview.totals.requests,
            metadata["expectedRecords"].as_u64().unwrap()
        );
        let unchanged = ledger
            .refresh(&root.join("home"), metadata["nowMs"].as_i64().unwrap())
            .unwrap();
        assert_eq!(unchanged.events_added, 0);
        assert_eq!(unchanged.files_opened, 0);
        println!(
            "verified snapshot: {} tokens, {} records; unchanged scan opens 0 files",
            overview.totals.tokens.total_tokens, overview.totals.requests
        );
    }

    #[test]
    fn retention_prunes_events_older_than_90_days_without_reimporting() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();

        // 首次刷新建立收集起点；随后追加的事件在保留期内被计入。
        let first_now = 1_785_500_000_000;
        assert_eq!(ledger.refresh(&home, first_now).unwrap().events_added, 0);
        append_new_usage(&home);
        let event_ms = 1_785_578_401_000;
        let appended = ledger.refresh(&home, event_ms).unwrap();
        assert_eq!(appended.events_added, 1);
        assert_eq!(query(&ledger).totals.requests, 1);

        // 推进到事件时间之后 91 天，事件超过 90 天保留期被清理。
        let later_now = event_ms + 91 * 24 * 60 * 60 * 1000;
        let pruned = ledger.refresh(&home, later_now).unwrap();
        assert_eq!(pruned.events_pruned, 1);
        assert_eq!(query(&ledger).totals.requests, 0);

        // 文件未变化，游标仍位于文件末尾，旧事件不会被重新导入。
        let again = ledger.refresh(&home, later_now).unwrap();
        assert_eq!(again.events_added, 0);
        assert_eq!(again.events_pruned, 0);
        assert_eq!(query(&ledger).totals.requests, 0);
    }

    #[test]
    fn canonical_account_aliases_merge_historical_local_account_ids() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let path = write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let collection_epoch = DateTime::parse_from_rfc3339("2026-08-01T09:00:00Z")
            .unwrap()
            .timestamp_millis();
        let first_activation = collection_epoch + 1_000;
        let second_activation = DateTime::parse_from_rfc3339("2026-08-01T10:00:01.500Z")
            .unwrap()
            .timestamp_millis();

        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: first_activation,
                source_kind: UsageSourceKind::Official,
                provider_id: None,
                account_id: Some("local-account-a".into()),
                model_provider: Some("openai".into()),
                display_name_snapshot: "账号 A".into(),
                auth_source: Some("openai_oauth".into()),
            })
            .unwrap();
        ledger.refresh(&home, collection_epoch).unwrap();
        {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(rollout_event().as_bytes()).unwrap();
        }
        ledger.refresh(&home, collection_epoch + 3_000).unwrap();

        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: second_activation,
                source_kind: UsageSourceKind::Official,
                provider_id: None,
                account_id: Some("local-account-b".into()),
                model_provider: Some("openai".into()),
                display_name_snapshot: "账号 B".into(),
                auth_source: Some("openai_oauth".into()),
            })
            .unwrap();
        {
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(rollout_event_later().as_bytes()).unwrap();
        }
        ledger.refresh(&home, collection_epoch + 4_000).unwrap();

        let before = ledger
            .query(UsageQuery {
                range: UsageRange {
                    start_at_ms: collection_epoch,
                    end_at_ms: collection_epoch + 10_000_000,
                },
                group_by: UsageGroupBy::Account,
            })
            .unwrap();
        assert_eq!(before.rows.len(), 2);
        assert_eq!(before.models, vec!["gpt-5.6-sol"]);

        ledger
            .sync_official_account_identities(&[
                ("local-account-a".into(), "external-account-x".into()),
                ("local-account-b".into(), "external-account-x".into()),
            ])
            .unwrap();
        let after = ledger
            .query(UsageQuery {
                range: UsageRange {
                    start_at_ms: collection_epoch,
                    end_at_ms: collection_epoch + 10_000_000,
                },
                group_by: UsageGroupBy::Account,
            })
            .unwrap();
        assert_eq!(after.rows.len(), 1);
        assert_eq!(after.rows[0].requests, 2);
        assert_eq!(after.rows[0].tokens.total_tokens, 216);
    }

    #[test]
    fn model_grouping_merges_the_same_model_across_accounts() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let path = write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let collection_epoch = DateTime::parse_from_rfc3339("2026-08-01T09:00:00Z")
            .unwrap()
            .timestamp_millis();

        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: collection_epoch + 1_000,
                source_kind: UsageSourceKind::Official,
                provider_id: None,
                account_id: Some("account-a".into()),
                model_provider: Some("openai".into()),
                display_name_snapshot: "账号 A".into(),
                auth_source: Some("openai_oauth".into()),
            })
            .unwrap();
        ledger.refresh(&home, collection_epoch).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(rollout_event().as_bytes())
            .unwrap();
        ledger.refresh(&home, collection_epoch + 3_000).unwrap();

        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: collection_epoch + 3_500,
                source_kind: UsageSourceKind::Official,
                provider_id: None,
                account_id: Some("account-b".into()),
                model_provider: Some("openai".into()),
                display_name_snapshot: "账号 B".into(),
                auth_source: Some("openai_oauth".into()),
            })
            .unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(rollout_event_later().as_bytes())
            .unwrap();
        ledger.refresh(&home, collection_epoch + 4_000).unwrap();

        let overview = ledger
            .query(UsageQuery {
                range: UsageRange {
                    start_at_ms: collection_epoch,
                    end_at_ms: collection_epoch + 10_000_000,
                },
                group_by: UsageGroupBy::Model,
            })
            .unwrap();

        assert_eq!(overview.rows.len(), 1);
        assert_eq!(overview.rows[0].model, "gpt-5.6-sol");
        assert_eq!(overview.models, vec!["gpt-5.6-sol"]);
        assert_eq!(overview.rows[0].source_name, "多个账号/来源");
        assert_eq!(overview.rows[0].requests, 2);
        assert_eq!(overview.rows[0].tokens.total_tokens, 216);
    }

    #[test]
    fn subagent_inherited_history_is_not_counted() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let path = write_rollout(&home, &format!("{}\n", subagent_metadata()));
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let collection_epoch = DateTime::parse_from_rfc3339("2026-08-01T19:00:00Z")
            .unwrap()
            .timestamp_millis();
        ledger.refresh(&home, collection_epoch).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(format!("{}{}", subagent_prefix_tail(), subagent_started_event()).as_bytes())
            .unwrap();

        let refreshed = ledger.refresh(&home, collection_epoch + 1_000).unwrap();
        let overview = query(&ledger);

        assert_eq!(
            refreshed.events_added, 1,
            "warnings: {:?}",
            refreshed.warnings
        );
        assert_eq!(overview.totals.requests, 1);
        assert_eq!(overview.totals.tokens.total_tokens, 15);
        assert_eq!(overview.rows.len(), 1);
        assert_eq!(overview.rows[0].source_kind, UsageSourceKind::Provider);
        assert_eq!(overview.rows[0].source_name, "API 服务（账号未确认）");
        assert_eq!(overview.rows[0].estimated_cost_microusd, None);

        let connection = ledger.open_connection().unwrap();
        let stored_boundary: i64 = connection
            .query_row(
                "SELECT usage_boundary_passed FROM usage_cursors WHERE rollout_id = 'subagent-ledger'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_boundary, 1);
        assert!(path.exists());

        connection
            .execute(
                "UPDATE usage_metadata SET value = '3' WHERE key = 'usage_parser_version'",
                [],
            )
            .unwrap();
        let rebuilt = ledger.refresh(&home, collection_epoch + 2_000).unwrap();
        assert_eq!(rebuilt.events_added, 1, "warnings: {:?}", rebuilt.warnings);
        assert_eq!(query(&ledger).totals.requests, 1);
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 15);
    }

    #[test]
    fn subagent_boundary_survives_incremental_refresh() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let path = write_rollout(&home, &format!("{}\n", subagent_metadata()));
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let collection_epoch = DateTime::parse_from_rfc3339("2026-08-01T19:00:00Z")
            .unwrap()
            .timestamp_millis();

        let first = ledger.refresh(&home, collection_epoch).unwrap();
        assert_eq!(first.events_added, 0);
        assert!(first.warnings.is_empty());

        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(subagent_prefix_tail().as_bytes())
            .unwrap();

        let second = ledger.refresh(&home, collection_epoch + 1_000).unwrap();
        assert_eq!(second.events_added, 0);
        assert!(
            second
                .warnings
                .iter()
                .any(|warning| warning.message.contains("真实任务边界"))
        );

        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(subagent_started_event().as_bytes())
            .unwrap();

        let third = ledger.refresh(&home, collection_epoch + 2_000).unwrap();
        assert_eq!(third.events_added, 1, "warnings: {:?}", third.warnings);
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 15);
    }

    #[test]
    fn no_marker_subagent_is_counted_by_incremental_refresh() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let path = write_rollout(&home, &format!("{}\n", subagent_metadata()));
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let collection_epoch = DateTime::parse_from_rfc3339("2026-08-01T19:00:00Z")
            .unwrap()
            .timestamp_millis();

        ledger.refresh(&home, collection_epoch).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(
                format!("{}{}", subagent_prefix_tail(), subagent_no_marker_event()).as_bytes(),
            )
            .unwrap();

        let refreshed = ledger.refresh(&home, collection_epoch + 1_000).unwrap();
        let overview = query(&ledger);

        assert_eq!(
            refreshed.events_added, 1,
            "warnings: {:?}",
            refreshed.warnings
        );
        assert_eq!(overview.totals.requests, 1);
        assert_eq!(overview.totals.tokens.total_tokens, 15);
        assert_eq!(overview.rows[0].model, "gpt-5.6-luna");
        assert_eq!(
            ledger
                .refresh(&home, collection_epoch + 2_000)
                .unwrap()
                .events_added,
            0
        );
    }

    #[test]
    fn parser_upgrade_rebuilds_current_cycle_with_provider_context() {
        use chrono::DateTime;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let path = write_rollout(&home, rollout_prefix());
        let app = temp.path().join("app");
        let ledger = UsageLedger::open(&app).unwrap();
        let collection_epoch = DateTime::parse_from_rfc3339("2026-08-02T03:00:00Z")
            .unwrap()
            .timestamp_millis();
        let activation_at = DateTime::parse_from_rfc3339("2026-08-02T03:59:00Z")
            .unwrap()
            .timestamp_millis();
        let event_at = DateTime::parse_from_rfc3339("2026-08-02T04:00:01Z")
            .unwrap()
            .timestamp_millis();

        ledger.refresh(&home, collection_epoch).unwrap();
        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: activation_at,
                source_kind: UsageSourceKind::Provider,
                provider_id: Some("provider-1".into()),
                account_id: Some("account-1".into()),
                model_provider: Some("custom".into()),
                display_name_snapshot: "API 服务 · Key".into(),
                auth_source: Some("api_key".into()),
            })
            .unwrap();
        {
            use std::io::Write;

            let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(provider_switch_event().as_bytes()).unwrap();
        }
        ledger.refresh(&home, event_at).unwrap();

        let connection = ledger.open_connection().unwrap();
        connection
            .execute(
                "UPDATE usage_events
                 SET model_provider = 'openai', source_kind = 'official',
                     provider_id = NULL, account_id = NULL,
                     source_name = '官方 OpenAI（账号未确认）'
                 WHERE model = 'gpt-5.6-luna'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE usage_cursors SET last_model_provider = 'openai'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "DELETE FROM usage_metadata WHERE key = 'usage_parser_version'",
                [],
            )
            .unwrap();

        ledger.refresh(&home, event_at + 1_000).unwrap();
        let overview = ledger
            .query(UsageQuery {
                range: UsageRange {
                    start_at_ms: collection_epoch,
                    end_at_ms: event_at + 1_000,
                },
                group_by: UsageGroupBy::Model,
            })
            .unwrap();

        assert_eq!(overview.rows.len(), 1);
        assert_eq!(overview.rows[0].source_kind, UsageSourceKind::Provider);
        assert_eq!(overview.rows[0].provider_id.as_deref(), Some("provider-1"));
        assert_eq!(overview.rows[0].account_id.as_deref(), Some("account-1"));
    }

    #[test]
    fn moving_a_rollout_to_archived_sessions_does_not_duplicate_events() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let path = write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();

        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        append_new_usage(&home);
        let refreshed = ledger.refresh(&home, 1_754_121_001_000).unwrap();
        assert_eq!(
            refreshed.events_added, 1,
            "warnings: {:?}",
            refreshed.warnings
        );
        let archived = home.join("archived_sessions/rollout.jsonl");
        fs::create_dir_all(archived.parent().unwrap()).unwrap();
        fs::rename(path, &archived).unwrap();

        assert_eq!(
            ledger
                .refresh(&home, 1_754_121_002_000)
                .unwrap()
                .events_added,
            0
        );
        assert_eq!(query(&ledger).totals.requests, 1);

        fs::OpenOptions::new()
            .append(true)
            .open(&archived)
            .unwrap()
            .write_all(rollout_event_later().as_bytes())
            .unwrap();
        assert_eq!(
            ledger
                .refresh(&home, 1_754_121_003_000)
                .unwrap()
                .events_added,
            1
        );
        assert_eq!(query(&ledger).totals.requests, 2);
    }

    fn assert_rollout_replacement(old_event: &str, replacement: &str, expected_total: u64) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let path = write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();

        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        fs::write(&path, format!("{}{}", rollout_prefix(), old_event)).unwrap();
        ledger.refresh(&home, 1_785_624_001_000).unwrap();
        assert_eq!(query(&ledger).totals.requests, 1);

        fs::write(&path, format!("{}{}", rollout_prefix(), replacement)).unwrap();
        let refreshed = ledger.refresh(&home, 1_785_624_002_000).unwrap();
        let overview = query(&ledger);

        assert_eq!(
            refreshed.events_added, 1,
            "warnings: {:?}",
            refreshed.warnings
        );
        assert_eq!(overview.totals.requests, 1);
        assert_eq!(overview.totals.tokens.total_tokens, expected_total);
    }

    #[test]
    fn same_length_rollout_replacement_rebuilds_events() {
        let replacement = rollout_event().replace("108", "109");
        assert_eq!(replacement.len(), rollout_event().len());
        assert_rollout_replacement(rollout_event(), &replacement, 109);
    }

    #[test]
    fn same_length_same_mtime_replacement_is_skipped_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let path = write_rollout(&home, rollout_prefix());
        let app = temp.path().join("app");
        let ledger = UsageLedger::open(&app).unwrap();
        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        fs::write(&path, format!("{}{}", rollout_prefix(), rollout_event())).unwrap();
        ledger.refresh(&home, 1_785_624_001_000).unwrap();
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 108);

        let original_metadata = fs::metadata(&path).unwrap();
        let original_modified = original_metadata.modified().unwrap();
        let replacement = rollout_event().replace("108", "109");
        fs::write(&path, format!("{}{}", rollout_prefix(), replacement)).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(original_modified))
            .unwrap();
        let replacement_metadata = fs::metadata(&path).unwrap();
        assert_eq!(replacement_metadata.len(), original_metadata.len());
        assert_eq!(
            file_modified_at_ms(&replacement_metadata),
            file_modified_at_ms(&original_metadata)
        );

        drop(ledger);
        let reopened = UsageLedger::open(&app).unwrap();
        let refreshed = reopened.refresh(&home, 1_785_624_002_000).unwrap();

        // 契约：路径+长度+mtime 命中游标时无变化扫描不读取 JSONL 正文，因此
        // 同长度且手工还原 mtime 的内容替换在重启后无法被检测（信息论上不读
        // 正文就无法区分），该边界按计划接受：files_skipped=1、events_added=0。
        assert_eq!(
            refreshed.events_added, 0,
            "warnings: {:?}",
            refreshed.warnings
        );
        assert_eq!(refreshed.files_skipped, 1);
        let overview = query(&reopened);
        assert_eq!(overview.totals.requests, 1);
        assert_eq!(overview.totals.tokens.total_tokens, 108);
    }

    #[test]
    fn longer_rollout_replacement_rebuilds_events() {
        let replacement = rollout_event().replace("108", "1008");
        assert!(replacement.len() > rollout_event().len());
        assert_rollout_replacement(rollout_event(), &replacement, 1008);
    }

    #[test]
    fn truncated_rollout_replacement_removes_old_events() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        let path = write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();

        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        fs::write(&path, format!("{}{}", rollout_prefix(), rollout_event())).unwrap();
        ledger.refresh(&home, 1_785_624_001_000).unwrap();
        assert_eq!(query(&ledger).totals.requests, 1);

        fs::write(&path, rollout_prefix()).unwrap();
        let refreshed = ledger.refresh(&home, 1_785_624_002_000).unwrap();

        assert_eq!(
            refreshed.events_added, 0,
            "warnings: {:?}",
            refreshed.warnings
        );
        assert_eq!(query(&ledger).totals.requests, 0);
    }

    #[test]
    fn activation_lifecycle_keeps_pending_rows_out_of_attribution() {
        let temp = tempfile::tempdir().unwrap();
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let activation = ActivationRecord {
            effective_at_ms: 1_785_542_400_000,
            source_kind: UsageSourceKind::Provider,
            provider_id: Some("provider-1".into()),
            account_id: Some("account-1".into()),
            model_provider: Some("custom".into()),
            display_name_snapshot: "API 服务 · Key".into(),
            auth_source: Some("api_key".into()),
        };

        let pending_id = ledger.begin_activation(&activation).unwrap();
        let connection = ledger.open_connection().unwrap();
        assert_eq!(
            connection
                .query_row(
                    "SELECT status FROM activation_history WHERE id = ?1",
                    [&pending_id],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
            "pending"
        );
        ledger.cancel_activation(&pending_id).unwrap();
        assert_eq!(
            connection
                .query_row(
                    "SELECT status FROM activation_history WHERE id = ?1",
                    [&pending_id],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
            "cancelled"
        );

        let confirmed_id = ledger.begin_activation(&activation).unwrap();
        ledger.confirm_activation(&confirmed_id).unwrap();
        assert_eq!(
            connection
                .query_row(
                    "SELECT status FROM activation_history WHERE id = ?1",
                    [&confirmed_id],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
            "confirmed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn usage_database_permissions_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("app");
        UsageLedger::open(&root).unwrap();
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(root.join("usage.sqlite3"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn partial_zero_is_distinct_from_missing_cost_in_ledger_results() {
        for amount in [None, Some(0), Some(123)] {
            let (_temp, ledger) = estimate_test_ledger();
            let start = 1_785_542_400_000;
            set_estimate_metadata(&ledger, start, 0);
            insert_estimate_event(&ledger, 1, start + 1, "local-a", "partial", amount);
            let overview = query(&ledger);
            assert_eq!(overview.rows[0].cost_status, CostStatus::Partial);
            assert_eq!(
                overview.rows[0].estimated_cost_microusd,
                amount.map(|n| n as u64)
            );
            assert_eq!(overview.totals.partial_tokens, 2);
        }
    }

    #[test]
    fn repricing_keeps_unpriced_rule_metadata_scoped_to_each_transaction() {
        let (_temp, ledger) = estimate_test_ledger();
        let start = 1_785_542_400_000;
        set_estimate_metadata(&ledger, start, 0);
        for n in 1..=4 {
            insert_estimate_event(&ledger, n, start + n, "local-a", "unpriced", None);
        }
        let db = ledger.open_connection().unwrap();
        db.execute_batch(
            "UPDATE usage_events SET source_kind='provider', provider_id='fixture',
                model=CASE event_ordinal WHEN 3 THEN 'missing-rate' WHEN 4 THEN 'unmatched' ELSE 'gpt-5.6' END;
             INSERT INTO pricing_rules(id,version,active,scope_kind,model_pattern,match_kind,
                billing_mode,cache_write_included_in_input,effective_from_ms,created_at_ms,updated_at_ms) VALUES
                ('retired',90,0,'global_model','gpt-5.6','exact','unpriced',1,0,0,0),
                ('current',7,1,'global_model','gpt-5.6','exact','unpriced',1,0,0,0),
                ('incomplete',21,1,'global_model','missing-rate','exact','token',1,0,0,0);"
        ).unwrap();
        for version in [7, 8] {
            db.execute(
                "UPDATE pricing_rules SET version=?1 WHERE id='current'",
                [version],
            )
            .unwrap();
            let result = ledger
                .reprice(UsageRange {
                    start_at_ms: start,
                    end_at_ms: start + 5,
                })
                .unwrap();
            assert_eq!((result.events_repriced, result.unpriced_events), (4, 4));
            let mut stmt = db
                .prepare(
                    "SELECT pricing_rule_id, pricing_rule_name, pricing_rule_version
                FROM usage_events WHERE cost_status='unpriced' AND estimated_cost_microusd IS NULL
                ORDER BY event_ordinal",
                )
                .unwrap();
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            let matched = (
                Some("current".into()),
                Some("gpt-5.6".into()),
                Some(version),
            );
            assert_eq!(
                rows,
                vec![
                    matched.clone(),
                    matched,
                    (
                        Some("incomplete".into()),
                        Some("missing-rate".into()),
                        Some(21)
                    ),
                    (None, None, None),
                ]
            );
        }
    }

    #[test]
    fn initial_price_and_reprice_use_the_same_stored_quality() {
        for (provider, expected) in [(true, CostStatus::Estimated), (false, CostStatus::Partial)] {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().join("codex");
            let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
            save_test_catalog(&ledger);
            ledger.refresh(&home, 1_754_121_000_000).unwrap();
            ledger
                .record_activation(ActivationRecord {
                    effective_at_ms: 1_785_542_400_000,
                    source_kind: UsageSourceKind::Official,
                    provider_id: None,
                    account_id: Some("official-account".into()),
                    model_provider: Some("openai".into()),
                    display_name_snapshot: "fixture".into(),
                    auth_source: Some("openai_oauth".into()),
                })
                .unwrap();
            let prefix = if provider {
                rollout_prefix().to_string()
            } else {
                rollout_prefix().replace(r#","model_provider":"openai""#, "")
            };
            write_rollout(&home, &format!("{}{}", prefix, rollout_event()));
            ledger.refresh(&home, 1_785_624_000_000).unwrap();
            for pass in 0..3 {
                if pass > 0 {
                    ledger
                        .reprice(UsageRange {
                            start_at_ms: 1_785_542_400_000,
                            end_at_ms: 1_785_628_800_000,
                        })
                        .unwrap();
                }
                let row = &query(&ledger).rows[0];
                assert_eq!(row.cost_status, expected);
                assert_eq!(row.estimated_cost_microusd, Some(108));
                assert_eq!(row.pricing_rule_version, Some(20260801));
            }
            if !provider {
                let db = ledger.open_connection().unwrap();
                db.execute_batch(
                    "DELETE FROM usage_metadata WHERE key='stored_quality_status_v1';
                    UPDATE usage_events SET cost_status='estimated';",
                )
                .unwrap();
                ledger.refresh(&home, 1_785_624_001_000).unwrap();
                let repaired = &query(&ledger).rows[0];
                assert_eq!(repaired.cost_status, CostStatus::Partial);
                assert_eq!(repaired.estimated_cost_microusd, Some(108));
            }
        }
    }

    #[test]
    fn attributes_official_usage_and_uses_the_runtime_price_catalog() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        save_test_catalog(&ledger);
        ledger.refresh(&home, 1_754_121_000_000).unwrap();
        append_new_usage(&home);
        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: 1_785_542_400_000,
                source_kind: UsageSourceKind::Official,
                provider_id: None,
                account_id: Some("official-account".into()),
                model_provider: Some("openai".into()),
                display_name_snapshot: "工作账号".into(),
                auth_source: Some("openai_oauth".into()),
            })
            .unwrap();
        ledger.refresh(&home, 1_785_624_000_000).unwrap();
        let overview = query(&ledger);
        assert_eq!(overview.rows[0].source_kind, UsageSourceKind::Official);
        assert_eq!(overview.rows[0].source_name, "工作账号");
        assert_eq!(
            overview.rows[0].cost_status,
            crate::models::CostStatus::Estimated
        );
        assert_eq!(overview.rows[0].estimated_cost_microusd, Some(108));
        assert_eq!(
            overview.rows[0].pricing_rule_name.as_deref(),
            Some("OpenAI 官方参考价")
        );
        assert_eq!(overview.rows[0].pricing_rule_version, Some(20260801));
    }

    fn token_event_full(timestamp: &str, input: u64, output: u64, total: u64) -> String {
        let line = format!(
            "{}\n",
            serde_json::to_string(&serde_json::json!({
                "timestamp": timestamp,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "last_token_usage": {
                            "input_tokens": input,
                            "cached_input_tokens": 0,
                            "cache_write_input_tokens": 0,
                            "output_tokens": output,
                            "reasoning_output_tokens": 0,
                            "total_tokens": total,
                        }
                    }
                }
            }))
            .expect("测试事件 JSON 序列化应成功")
        );
        format!(
            "{}\n{}",
            r#"{"type":"turn_context","payload":{"model":"gpt-5.6-sol"}}"#, line
        )
    }

    fn token_event_partial(timestamp: &str, input: u64, output: u64, total: u64) -> String {
        let line = format!(
            "{}\n",
            serde_json::to_string(&serde_json::json!({
                "timestamp": timestamp,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "last_token_usage": {
                            "input_tokens": input,
                            "output_tokens": output,
                            "total_tokens": total,
                        }
                    }
                }
            }))
            .expect("测试事件 JSON 序列化应成功")
        );
        format!(
            "{}\n{}",
            r#"{"type":"turn_context","payload":{"model":"gpt-5.6-sol"}}"#, line
        )
    }

    fn append_events(home: &Path, lines: &[String]) {
        use std::io::Write;

        let path = home.join("sessions/2026/08/rollout.jsonl");
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        for line in lines {
            file.write_all(line.as_bytes()).unwrap();
        }
    }

    fn trend(ledger: &UsageLedger, start_at_ms: i64, end_at_ms: i64) -> crate::models::UsageTrend {
        ledger
            .trend(UsageRange {
                start_at_ms,
                end_at_ms,
            })
            .unwrap()
    }

    #[test]
    fn daily_buckets_follow_calendar_dates_through_dst_and_skipped_midnights() {
        use chrono::{NaiveDate, Timelike};
        for (month, day, before, after, hours) in [(3, 8, -5, -4, 23), (11, 1, -4, -5, 25)] {
            let first = NaiveDate::from_ymd_opt(2026, month, day).unwrap();
            let last = first + chrono::Days::new(2);
            let starts = super::daily_bucket_starts(first, last, |t| {
                let offset = if t.date() == first { before } else { after };
                Some(t.and_utc().timestamp_millis() - offset * 3_600_000)
            });
            assert_eq!(starts.len(), 3);
            assert_eq!(starts[1] - starts[0], hours * 3_600_000);
            assert_eq!(starts[2] - starts[1], 24 * 3_600_000);
        }
        let first = NaiveDate::from_ymd_opt(2024, 2, 28).unwrap();
        let last = NaiveDate::from_ymd_opt(2024, 3, 1).unwrap();
        let starts = super::daily_bucket_starts(first, last, |t| {
            (t.date() == last || (t.date() == first && t.hour() >= 1))
                .then(|| t.and_utc().timestamp_millis())
        });
        assert_eq!(
            starts,
            [
                first
                    .and_hms_opt(1, 0, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp_millis(),
                last.and_hms_opt(0, 0, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp_millis(),
            ]
        );
    }

    #[test]
    fn ledger_enables_incremental_reclamation_before_wal_and_reclaims_free_pages() {
        let temp = tempfile::tempdir().unwrap();
        let ledger = UsageLedger::open(temp.path()).unwrap();
        let db = ledger.open_connection().unwrap();
        let pages = || {
            db.pragma_query_value(None, "freelist_count", |row| row.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(
            db.pragma_query_value(None, "auto_vacuum", |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
        db.execute_batch(
            "CREATE TABLE scratch (data BLOB);
                          INSERT INTO scratch VALUES(zeroblob(6291456));
                          DROP TABLE scratch;",
        )
        .unwrap();
        let before = pages();
        assert!(before > super::FREELIST_VACUUM_THRESHOLD);
        let result = ledger
            .refresh(&temp.path().join("home"), 1_785_542_400_000)
            .unwrap();
        assert!(result.database_compacted);
        assert_eq!(before - pages(), super::INCREMENTAL_VACUUM_LIMIT);
    }

    #[test]
    fn existing_ledgers_keep_their_reclamation_mode_and_contents_on_reopen() {
        for mode in [0, 1, 2] {
            let temp = tempfile::tempdir().unwrap();
            let db = rusqlite::Connection::open(temp.path().join("usage.sqlite3")).unwrap();
            db.pragma_update(None, "auto_vacuum", mode).unwrap();
            db.execute_batch(
                "CREATE TABLE preserved (v INTEGER); INSERT INTO preserved VALUES (42);",
            )
            .unwrap();
            drop(db);
            for _ in 0..2 {
                let ledger = UsageLedger::open(temp.path()).unwrap();
                ledger
                    .refresh(&temp.path().join("home"), 1_785_542_400_000)
                    .unwrap();
                let db = ledger.open_connection().unwrap();
                assert_eq!(
                    db.pragma_query_value(None, "auto_vacuum", |row| row.get::<_, i64>(0))
                        .unwrap(),
                    mode
                );
                assert_eq!(
                    db.query_row("SELECT v FROM preserved", [], |row| row.get::<_, i64>(0))
                        .unwrap(),
                    42
                );
            }
        }
    }

    #[test]
    fn trend_groups_events_by_local_day_in_ascending_order() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        // 首次刷新建立统计周期与游标，不读取已有事件。
        ledger.refresh(&home, 1_785_542_400_000).unwrap();
        append_events(
            &home,
            &[
                token_event_full("2026-08-01T00:30:00Z", 100, 8, 108),
                token_event_full("2026-08-03T12:00:00Z", 11, 4, 15),
            ],
        );
        ledger.refresh(&home, 1_785_758_400_000).unwrap();
        let result = trend(&ledger, 1_785_542_400_000, 1_785_801_600_000);

        assert_eq!(result.range.start_at_ms, 1_785_542_400_000);
        assert_eq!(result.range.end_at_ms, 1_785_801_600_000);
        assert_eq!(result.points.len(), 2);
        // 按日升序；桶边界必须是本机自然日起点。
        assert!(
            result
                .points
                .windows(2)
                .all(|window| window[0].day_start_ms < window[1].day_start_ms)
        );
        for point in &result.points {
            assert_eq!(
                super::local_day_start_ms(point.day_start_ms),
                Some(point.day_start_ms)
            );
        }
        // 跨日总和与全部事件一致。
        let total_tokens: u64 = result
            .points
            .iter()
            .map(|point| point.tokens.total_tokens)
            .sum();
        let total_requests: u64 = result.points.iter().map(|point| point.requests).sum();
        assert_eq!(total_tokens, 108 + 15);
        assert_eq!(total_requests, 2);
        // 每个事件归属到正确的一天（两个事件相隔超过 2 天，任何时区都落在不同本地日）。
        let day1 = super::local_day_start_ms(1_785_544_200_000).unwrap();
        let day2 = super::local_day_start_ms(1_785_758_400_000).unwrap();
        assert_ne!(day1, day2);
        let first = result
            .points
            .iter()
            .find(|point| point.day_start_ms == day1)
            .expect("应找到第一天的点");
        assert_eq!(first.requests, 1);
        assert_eq!(first.tokens.total_tokens, 108);
        let second = result
            .points
            .iter()
            .find(|point| point.day_start_ms == day2)
            .expect("应找到第二天的点");
        assert_eq!(second.tokens.total_tokens, 15);
    }

    #[test]
    fn out_of_range_timestamp_does_not_create_a_trend_point() {
        assert_eq!(super::local_day_start_ms(i64::MAX), None);
    }

    #[test]
    fn hourly_trend_buckets_use_local_hour_boundaries() {
        use chrono::{Local, TimeZone};

        let first = Local
            .with_ymd_and_hms(2026, 8, 1, 12, 15, 0)
            .single()
            .unwrap()
            .timestamp_millis();
        let same_hour = Local
            .with_ymd_and_hms(2026, 8, 1, 12, 59, 59)
            .single()
            .unwrap()
            .timestamp_millis();
        let next_hour = Local
            .with_ymd_and_hms(2026, 8, 1, 13, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis();

        assert_eq!(
            super::local_hour_start_ms(first),
            super::local_hour_start_ms(same_hour)
        );
        assert_ne!(
            super::local_hour_start_ms(first),
            super::local_hour_start_ms(next_hour)
        );

        let mut points = std::collections::BTreeMap::new();
        super::ensure_hourly_points(
            &mut points,
            &UsageRange {
                start_at_ms: same_hour,
                end_at_ms: next_hour + 60_000,
            },
        );
        assert_eq!(points.len(), 2);
        assert_eq!(points[&next_hour].requests, 0);
    }

    #[test]
    fn trend_respects_collection_epoch_and_range_bounds() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        // 首次刷新前已存在的事件不进入统计周期。
        let pre_existing = format!("{}{}", rollout_prefix(), rollout_event());
        write_rollout(&home, &pre_existing);
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        ledger.refresh(&home, 1_785_542_400_000).unwrap();
        append_events(
            &home,
            &[token_event_full("2026-08-03T12:00:00Z", 11, 4, 15)],
        );
        ledger.refresh(&home, 1_785_758_400_000).unwrap();

        // 只查询 8/2 一天：既排除周期前的旧事件，也排除范围外的新事件。
        let result = trend(&ledger, 1_785_628_800_000, 1_785_715_200_000);
        assert!(result.points.is_empty());

        // 查询 8/3：只包含新事件。
        let result = trend(&ledger, 1_785_715_200_000, 1_785_801_600_000);
        assert_eq!(result.points.len(), 1);
        assert_eq!(result.points[0].requests, 1);
        assert_eq!(result.points[0].tokens.total_tokens, 15);
    }

    #[test]
    fn trend_tracks_cost_and_attention_tokens() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex");
        write_rollout(&home, rollout_prefix());
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        save_test_catalog(&ledger);
        ledger.refresh(&home, 1_785_542_400_000).unwrap();
        // 第一天：完整字段 + 官方参考价 → 有估算、无未定价。
        ledger
            .record_activation(ActivationRecord {
                effective_at_ms: 1_785_542_400_000,
                source_kind: UsageSourceKind::Official,
                provider_id: None,
                account_id: Some("official-account".into()),
                model_provider: Some("openai".into()),
                display_name_snapshot: "工作账号".into(),
                auth_source: Some("openai_oauth".into()),
            })
            .unwrap();
        append_events(
            &home,
            &[
                token_event_full("2026-08-01T00:30:00Z", 100, 8, 108),
                token_event_partial("2026-08-03T12:00:00Z", 11, 4, 15),
            ],
        );
        ledger.refresh(&home, 1_785_758_400_000).unwrap();

        let result = trend(&ledger, 1_785_542_400_000, 1_785_801_600_000);
        assert_eq!(result.points.len(), 2);
        let estimated = result
            .points
            .iter()
            .find(|point| point.tokens.total_tokens == 108)
            .expect("完整事件的一天");
        assert!(estimated.estimated_cost_microusd > 0);
        assert_eq!(estimated.unpriced_tokens, 0);
        assert_eq!(estimated.partial_tokens, 0);
        let partial = result
            .points
            .iter()
            .find(|point| point.tokens.total_tokens == 15)
            .expect("字段不全事件的一天");
        assert_eq!(partial.partial_tokens, 15);
    }
}
