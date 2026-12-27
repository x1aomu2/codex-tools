//! Only confirmed ChatGPT logins get a subscription breakdown. Keep it separate
//! from the original USD reference cost, including during upgrades and repricing.
use super::{ActivationSnapshot, UsageLedger, classify_model_provider, read_metadata};
use crate::{
    models::{AppError, SubscriptionUsageRow, TokenBreakdown, UsageSourceKind},
    subscription_pricing::{BASELINE, Catalog, eligible_model, quote},
    usage_log::{ParsedUsageEvent, UsageQuality},
};
use rusqlite::{Connection, OptionalExtension, params};

const WARNING_KEY: &str = "subscription_pricing_warning";
const REQUEST_KEY: &str = "subscription_pricing_last_request_ms";

fn pricing_warning(
    db: &Connection,
    candidates: Vec<(String, String, i64)>,
) -> anyhow::Result<Option<String>> {
    if let Some(error) = read_metadata(db, WARNING_KEY)? {
        return Ok(Some(error));
    }
    // Compare only the models and speeds in this view, including on the first
    // download. A retired model unrelated to this usage must not raise an alert.
    if candidates.is_empty() {
        return Ok(None);
    }
    let mut stmt = db
        .prepare("SELECT normalized_json FROM subscription_catalogs ORDER BY fetched_at_ms DESC")?;
    let mut snapshots = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let Some(json) = snapshots.next().transpose()? else {
        return Ok(None);
    };
    let current: Catalog = serde_json::from_str(&json)?;
    let missing = candidates
        .into_iter()
        .filter(|(model, speed, _)| !current.covers(model, speed))
        .collect::<std::collections::BTreeSet<_>>();
    if missing.is_empty() {
        return Ok(None);
    }
    let lost = |old: &Catalog| {
        missing
            .iter()
            .any(|(model, speed, at)| old.fetched_at_ms <= *at && old.covers(model, speed))
    };
    let message = "新订阅价目缺少部分模型或速度档位，对应用量无法估算积分。";
    if current.fetched_at_ms >= BASELINE.fetched_at_ms && lost(&BASELINE) {
        return Ok(Some(message.into()));
    }
    for previous in snapshots {
        if lost(&serde_json::from_str(&previous?)?) {
            return Ok(Some(message.into()));
        }
    }
    Ok(None)
}

pub(super) fn official_login(a: &ActivationSnapshot) -> bool {
    a.source_kind == UsageSourceKind::Official
        && a.provider_id.is_none()
        && a.account_id
            .as_ref()
            .is_some_and(|id| !id.trim().is_empty())
        && matches!(
            a.auth_source.as_deref(),
            Some("openai_oauth" | "proxy_import")
        )
}

pub(super) fn compatible_provider(provider: Option<&str>) -> bool {
    provider.is_none() || classify_model_provider(provider) == Some(UsageSourceKind::Official)
}

pub(super) fn speed(tier: Option<&str>) -> &str {
    match tier {
        Some("default" | "standard") => "standard",
        Some("priority" | "fast") => "fast",
        Some(other) => other,
        None => "unknown",
    }
}

pub(super) fn migrate(db: &Connection, backfill: bool) -> anyhow::Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS subscription_catalogs (
           fetched_at_ms INTEGER PRIMARY KEY,
           normalized_json TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS subscription_usage (
           event_id TEXT PRIMARY KEY REFERENCES usage_events(event_id) ON DELETE CASCADE,
           requested_tier TEXT, actual_tier TEXT, plan_type TEXT,
           speed TEXT NOT NULL DEFAULT 'unknown',
           free_review INTEGER NOT NULL DEFAULT 0, complete INTEGER NOT NULL DEFAULT 0,
           included_tenths INTEGER, credit_tenths INTEGER, microcredits INTEGER,
           rule_version TEXT
         );",
    )?;
    // Some early databases have only a subset of the ledger tables.
    let has_cursors: bool = tx.query_row(
        "SELECT COUNT(*) > 0 AND SUM(name = 'speed_state') = 0 FROM pragma_table_info('usage_cursors')",
        [], |r| r.get(0),
    )?;
    if has_cursors {
        tx.execute_batch("ALTER TABLE usage_cursors ADD COLUMN speed_state TEXT;")?;
    }
    if backfill && tx.query_row(
        "SELECT COUNT(*) = 2 FROM sqlite_master WHERE type='table' AND name IN ('usage_events','activation_history')",
        [], |r| r.get::<_,bool>(0),
    )? {
        // Seed only proven logins. When a source file has disappeared the old
        // token counts stay visible, with no invented tier, plan or charge.
        tx.execute_batch(
            "INSERT OR IGNORE INTO subscription_usage(event_id)
             SELECT e.event_id FROM usage_events e JOIN activation_history a
             ON a.rowid = (SELECT rowid FROM activation_history
                           WHERE status='confirmed' AND effective_at_ms <= e.occurred_at_ms
                           ORDER BY effective_at_ms DESC, created_at_ms DESC, rowid DESC LIMIT 1)
             WHERE e.source_kind='official' AND e.provider_id IS NULL AND TRIM(e.account_id)<>''
               AND a.source_kind='official' AND a.provider_id IS NULL AND a.account_id=e.account_id
               AND a.auth_source IN ('openai_oauth','proxy_import')
               AND (e.model_provider IS NULL OR LOWER(TRIM(e.model_provider))
                    IN ('openai','official','openai_oauth','openai-official'));",
        )?;
    }
    tx.pragma_update(None, "user_version", super::SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn catalogs(db: &Connection) -> anyhow::Result<Vec<Catalog>> {
    let mut stmt =
        db.prepare("SELECT normalized_json FROM subscription_catalogs ORDER BY fetched_at_ms")?;
    stmt.query_map([], |r| r.get::<_, String>(0))?
        .map(|json| Ok(serde_json::from_str(&json?)?))
        .collect()
}

impl UsageLedger {
    pub(crate) fn has_subscription_history(&self) -> Result<bool, AppError> {
        let db = self.open_read_connection()?;
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM subscription_usage)",
            [],
            |row| row.get(0),
        )
        .map_err(anyhow::Error::from)
        .map_err(AppError::from)
    }

    pub(crate) fn sync_subscription_catalog(
        &self,
        requested_at_ms: i64,
        incoming: Option<Catalog>,
    ) -> Result<bool, AppError> {
        let mut db = self.open_connection()?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(anyhow::Error::from)?;
        // Request order is separate from the rate's effective time. Even an
        // unchanged response or failure supersedes an older in-flight request.
        if read_metadata(&tx, REQUEST_KEY)?.is_some_and(|value| {
            value
                .parse::<i64>()
                .is_ok_and(|latest| requested_at_ms <= latest)
        }) {
            return Ok(false);
        }
        tx.execute(
            "INSERT OR REPLACE INTO usage_metadata(key,value) VALUES (?1,?2)",
            params![REQUEST_KEY, requested_at_ms.to_string()],
        )
        .map_err(anyhow::Error::from)?;
        let was_failed = read_metadata(&tx, WARNING_KEY)?.is_some();
        let mut changed = false;
        if let Some(catalog) = incoming {
            let previous = tx.query_row(
                "SELECT normalized_json FROM subscription_catalogs ORDER BY fetched_at_ms DESC LIMIT 1",
                [], |r| r.get::<_, String>(0),
            ).optional().map_err(anyhow::Error::from)?
                .map(|json| serde_json::from_str::<Catalog>(&json)).transpose().map_err(anyhow::Error::from)?;
            // A delayed response cannot replace a newer catalog or clear its warning.
            if previous.as_ref().is_some_and(|old| {
                catalog.fetched_at_ms < old.fetched_at_ms
                    || (catalog.fetched_at_ms == old.fetched_at_ms && !old.same_rates(&catalog))
            }) {
                return Ok(false);
            }
            if previous
                .as_ref()
                .is_none_or(|old| !old.same_rates(&catalog))
            {
                tx.execute("INSERT INTO subscription_catalogs(fetched_at_ms,normalized_json) VALUES (?1,?2)",
                           params![catalog.fetched_at_ms, serde_json::to_string(&catalog).map_err(anyhow::Error::from)?])
                    .map_err(anyhow::Error::from)?;
                // Usually empty. Cover a simultaneous scan committed after fetch.
                reprice(&tx, catalog.fetched_at_ms, i64::MAX, &[catalog])
                    .map_err(anyhow::Error::from)?;
                changed = true;
            }
            if was_failed {
                tx.execute("DELETE FROM usage_metadata WHERE key=?1", [WARNING_KEY])
                    .map_err(anyhow::Error::from)?;
                changed = true;
            }
        } else if !was_failed {
            tx.execute(
                "INSERT INTO usage_metadata(key,value) VALUES (?1,?2)",
                params![
                    WARNING_KEY,
                    "订阅价目同步失败，仍按上次可用价目试算。请重试同步官方价格。"
                ],
            )
            .map_err(anyhow::Error::from)?;
            changed = true;
        }
        tx.commit().map_err(anyhow::Error::from)?;
        Ok(changed)
    }
}

pub(super) fn record(
    db: &Connection,
    id: &str,
    login: &ActivationSnapshot,
    event: &ParsedUsageEvent,
    catalogs: &[Catalog],
) -> rusqlite::Result<()> {
    let tier = speed(
        event
            .actual_tier
            .as_deref()
            .or(event.requested_tier.as_deref()),
    );
    let quote = if !event.free_review && event.quality == UsageQuality::Complete {
        quote(
            &event.model,
            tier,
            event.plan_type.as_deref(),
            event.occurred_at_ms,
            &event.usage,
            catalogs,
        )
    } else {
        None
    };
    // During enrichment, match the original immutable event and login. Never
    // reassign a third-party record if the activation timeline has changed.
    db.prepare_cached(
        "INSERT INTO subscription_usage(event_id,requested_tier,actual_tier,plan_type,speed,free_review,complete,
                                         included_tenths,credit_tenths,microcredits,rule_version)
         SELECT event_id,?2,?3,?4,?5,?6,?12,?7,?8,?9,?10 FROM usage_events WHERE event_id=?1
             AND source_kind='official' AND account_id=?11 AND provider_id IS NULL
             AND (model_provider IS NULL OR LOWER(TRIM(model_provider))
                  IN ('openai','official','openai_oauth','openai-official'))
         ON CONFLICT(event_id) DO UPDATE SET
            requested_tier=excluded.requested_tier,actual_tier=excluded.actual_tier,plan_type=excluded.plan_type,
            speed=excluded.speed,free_review=excluded.free_review,complete=excluded.complete,included_tenths=excluded.included_tenths,
            credit_tenths=excluded.credit_tenths,microcredits=excluded.microcredits,rule_version=excluded.rule_version"
    )?.execute(params![
        id, event.requested_tier, event.actual_tier, event.plan_type, tier, event.free_review,
        quote.as_ref().map(|q| q.included_multiplier_tenths),
        quote.as_ref().map(|q| q.credit_multiplier_tenths),
        quote.as_ref().map(|q| q.microcredits), quote.as_ref().map(|q| &q.version), login.account_id,
        event.quality == UsageQuality::Complete,
    ])?;
    Ok(())
}

pub(super) fn reprice(
    db: &Connection,
    start: i64,
    end: i64,
    catalogs: &[Catalog],
) -> rusqlite::Result<()> {
    let mut select = db.prepare(
        "SELECT s.event_id,e.model,s.speed,s.plan_type,e.occurred_at_ms,
                e.input_tokens,e.cached_input_tokens,e.cache_write_input_tokens,e.output_tokens,
                e.reasoning_output_tokens,e.total_tokens
         FROM subscription_usage s JOIN usage_events e USING(event_id)
         WHERE e.source_kind='official' AND e.provider_id IS NULL AND e.account_id IS NOT NULL
           AND e.occurred_at_ms>=?1 AND e.occurred_at_ms<?2 AND s.complete=1
           AND s.free_review=0",
    )?;
    let mut update = db.prepare(
        "UPDATE subscription_usage SET included_tenths=?2, credit_tenths=?3, microcredits=?4, rule_version=?5
         WHERE event_id=?1 AND (included_tenths IS NOT ?2 OR credit_tenths IS NOT ?3 OR microcredits IS NOT ?4 OR rule_version IS NOT ?5)"
    )?;
    let mut events = select.query(params![start, end])?;
    while let Some(row) = events.next()? {
        let usage = crate::usage_log::TokenUsage {
            input_tokens: row.get(5)?,
            cached_input_tokens: row.get(6)?,
            cache_write_input_tokens: row.get(7)?,
            output_tokens: row.get(8)?,
            reasoning_output_tokens: row.get(9)?,
            total_tokens: row.get(10)?,
        };
        let q = quote(
            &row.get::<_, String>(1)?,
            &row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?.as_deref(),
            row.get(4)?,
            &usage,
            catalogs,
        );
        update.execute(params![
            row.get::<_, String>(0)?,
            q.as_ref().map(|v| v.included_multiplier_tenths),
            q.as_ref().map(|v| v.credit_multiplier_tenths),
            q.as_ref().map(|v| v.microcredits),
            q.as_ref().map(|v| &v.version)
        ])?;
    }
    Ok(())
}

pub(super) fn rows_and_warning(
    db: &Connection,
    start: i64,
    end: i64,
) -> anyhow::Result<(Vec<SubscriptionUsageRow>, Option<String>)> {
    let mut stmt = db.prepare(
        "WITH aliases AS (
           SELECT local_account_id,canonical_account_id FROM account_identity_aliases
            WHERE source_kind='official' AND provider_id=?3
         ), local_ids AS (
           SELECT canonical_account_id, MIN(local_account_id) AS local_id FROM aliases
            WHERE local_account_id<>canonical_account_id GROUP BY canonical_account_id HAVING COUNT(*)=1
         ), grouped AS (
           SELECT COALESCE(a.canonical_account_id,e.account_id) AS owner, MIN(e.source_name) AS name,
                  e.model,s.requested_tier,s.actual_tier,s.speed,s.plan_type,s.free_review,
                  s.included_tenths,s.credit_tenths,s.rule_version,SUM(s.microcredits) AS credits,
                  SUM(CASE WHEN e.cost_status IN ('estimated','partial') THEN e.estimated_cost_microusd
                           WHEN e.cost_status='zero' THEN 0 END) AS api_cost,
                  MAX(e.cost_status NOT IN ('estimated','zero') OR
                      (e.cost_status='estimated' AND e.estimated_cost_microusd IS NULL)) AS incomplete,
                  COUNT(*) AS requests, SUM(e.input_tokens) AS inputs,SUM(e.cached_input_tokens) AS cached,
                  SUM(e.cache_write_input_tokens) AS writes,SUM(e.output_tokens) AS outputs,
                  SUM(e.reasoning_output_tokens) AS reasoning,SUM(e.total_tokens) AS total,
                  MIN(e.event_id) AS row_key,
                  MAX(e.occurred_at_ms) FILTER (
                     WHERE s.microcredits IS NULL AND s.free_review=0 AND s.complete=1
                       AND e.total_tokens=e.input_tokens+e.output_tokens
                       AND e.cached_input_tokens<=e.input_tokens
                       AND e.reasoning_output_tokens<=e.output_tokens
                  ) AS latest_quotable
           FROM subscription_usage s JOIN usage_events e USING(event_id)
           LEFT JOIN aliases a ON a.local_account_id=e.account_id
           WHERE e.source_kind='official' AND e.provider_id IS NULL AND e.account_id IS NOT NULL
             AND e.occurred_at_ms>=?1 AND e.occurred_at_ms<?2
           GROUP BY owner,e.model,s.requested_tier,s.actual_tier,s.speed,s.plan_type,s.free_review,
                    s.included_tenths,s.credit_tenths,s.rule_version,s.microcredits IS NULL
         )
         SELECT g.*, l.local_id FROM grouped g LEFT JOIN local_ids l ON l.canonical_account_id=g.owner
         ORDER BY g.total DESC, g.row_key"
    )?;
    let mut candidates = Vec::new();
    let records = stmt.query_map(
        params![start, end, super::OFFICIAL_IDENTITY_PROVIDER_ID],
        |row| {
            let free: bool = row.get("free_review")?;
            let amount: Option<u64> = row.get("credits")?;
            let estimated_cost_microusd: Option<u64> = row.get("api_cost")?;
            let record = SubscriptionUsageRow {
                key: row.get("row_key")?,
                account_id: row.get("owner")?,
                local_account_id: row.get("local_id")?,
                source_name: row.get("name")?,
                model: row.get("model")?,
                requested_tier: row.get("requested_tier")?,
                actual_tier: row.get("actual_tier")?,
                speed: row.get("speed")?,
                plan_type: row.get("plan_type")?,
                requests: row.get("requests")?,
                estimated_cost_microusd,
                partial_cost: estimated_cost_microusd.is_some()
                    && row.get::<_, bool>("incomplete")?,
                tokens: TokenBreakdown {
                    input_tokens: row.get("inputs")?,
                    cached_input_tokens: row.get("cached")?,
                    cache_write_input_tokens: row.get("writes")?,
                    output_tokens: row.get("outputs")?,
                    reasoning_output_tokens: row.get("reasoning")?,
                    total_tokens: row.get("total")?,
                },
                included_multiplier_tenths: row.get("included_tenths")?,
                credit_multiplier_tenths: row.get("credit_tenths")?,
                estimated_microcredits: if free { Some(0) } else { amount },
                rule_version: row.get("rule_version")?,
                status: if free {
                    "free"
                } else if amount.is_some() {
                    "estimated"
                } else {
                    "unpriced"
                }
                .into(),
            };
            // Reuse the grouped query so incomplete or pre-catalog events
            // cannot be mistaken for a newly removed price.
            if let Some(at) = row.get::<_, Option<i64>>("latest_quotable")? {
                candidates.extend(
                    eligible_model(&record.model, &record.speed, record.plan_type.as_deref())
                        .map(|(model, _)| (model, record.speed.clone(), at)),
                );
            }
            Ok(record)
        },
    )?;
    let rows = records.collect::<rusqlite::Result<Vec<_>>>()?;
    let warning = if rows.is_empty() {
        None
    } else {
        pricing_warning(db, candidates)?
    };
    Ok((rows, warning))
}
