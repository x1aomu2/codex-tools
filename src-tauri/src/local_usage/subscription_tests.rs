use super::UsageLedger;
use crate::models::{
    ActivationRecord, BillingMode, CostStatus, PricingMatchKind, PricingScopeKind, SavePricingRule,
    UsageGroupBy, UsageOverview, UsageQuery, UsageRange, UsageSourceKind,
};
use serde_json::json;
use std::{fs, io::Write, path::PathBuf};

const MODEL: &str = "gpt-6.3-astra";

struct Fixture {
    temp: tempfile::TempDir,
    ledger: UsageLedger,
    path: PathBuf,
    start: i64,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
        let start = chrono::DateTime::parse_from_rfc3339("2026-12-13T00:00:00Z")
            .unwrap()
            .timestamp_millis();
        let path = temp.path().join("sessions/2026/12/13/rollout.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        ledger.refresh(temp.path(), start).unwrap();
        // The same OpenAI-looking header and Plus snapshot must not opt in API keys.
        fs::write(
            &path,
            concat!(
                r#"{"type":"session_meta","payload":{"id":"speed","model_provider":"openai"}}"#,
                "\n"
            ),
        )
        .unwrap();
        Self {
            temp,
            ledger,
            path,
            start,
        }
    }

    fn activate(&self, kind: UsageSourceKind, auth: Option<&str>, offset: i64) {
        let provider = kind == UsageSourceKind::Provider;
        self.ledger
            .record_activation(ActivationRecord {
                effective_at_ms: self.start + offset,
                source_kind: kind,
                provider_id: provider.then(|| "relay".to_owned()),
                account_id: Some("local".into()),
                model_provider: Some(if provider { "custom" } else { "openai" }.into()),
                display_name_snapshot: "fixture".into(),
                auth_source: auth.map(str::to_owned),
            })
            .unwrap();
    }

    fn append(&self, offset: i64, tier: Option<&str>) {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&self.path)
            .unwrap();
        if let Some(tier) = tier {
            let settings = json!({"type":"event_msg","payload":{
                "type":"thread_settings_applied","thread_id":"speed",
                "thread_settings":{"model":MODEL,"model_provider_id":"openai","service_tier":tier}
            }});
            writeln!(file, "{settings}").unwrap();
        }
        let usage = json!({"type":"event_msg","timestamp":self.start + offset,"payload":{
            "type":"token_count","rate_limits":{"plan_type":"plus"},
            "info":{"last_token_usage":{
                "input_tokens":10000,"cached_input_tokens":8000,"cache_write_input_tokens":0,
                "output_tokens":1000,"reasoning_output_tokens":300,"total_tokens":11000
            }}
        }});
        writeln!(file, "{usage}").unwrap();
    }

    fn range(&self) -> UsageRange {
        UsageRange {
            start_at_ms: self.start,
            end_at_ms: self.start + 60_000,
        }
    }

    fn refresh(&self) -> UsageOverview {
        let result = self
            .ledger
            .refresh(self.temp.path(), self.range().end_at_ms)
            .unwrap();
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        self.ledger
            .query(UsageQuery {
                range: self.range(),
                group_by: UsageGroupBy::Account,
            })
            .unwrap()
    }
}

#[test]
fn official_logins_split_speed_preserve_cursor_and_reprice_idempotently() {
    for (auth, tier) in [("openai_oauth", "priority"), ("proxy_import", "fast")] {
        let fixture = Fixture::new();
        fixture.activate(UsageSourceKind::Official, Some(auth), 1);
        fixture.append(1000, Some("default"));
        let first = fixture.refresh();
        assert_eq!(first.subscription_rows.len(), 1);
        let standard = &first.subscription_rows[0];
        assert_eq!(standard.speed, "standard");
        assert_eq!(standard.estimated_microcredits, Some(1_480_000));
        assert_eq!(standard.included_multiplier_tenths, Some(10));

        fixture.append(2000, Some(tier));
        let second = fixture.refresh();
        assert_eq!(second.subscription_rows.len(), 2);
        fixture.append(3000, None);
        let before = fixture.refresh();
        fixture.ledger.reprice(fixture.range()).unwrap();
        let after = fixture.refresh();
        for overview in [before, after] {
            assert_eq!(overview.totals.requests, 3);
            assert_eq!(overview.totals.tokens.total_tokens, 33_000);
            assert_eq!(overview.subscription_rows.len(), 2);
            let fast = overview
                .subscription_rows
                .iter()
                .find(|r| r.speed == "fast")
                .unwrap();
            assert_eq!(fast.requested_tier.as_deref(), Some(tier));
            assert_eq!(fast.actual_tier, None);
            assert_eq!(fast.plan_type.as_deref(), Some("plus"));
            assert_eq!(fast.model, MODEL);
            assert_eq!(fast.requests, 2);
            assert_eq!(fast.tokens.total_tokens, 22_000);
            assert_eq!(fast.included_multiplier_tenths, Some(20));
            assert_eq!(fast.credit_multiplier_tenths, Some(20));
            assert_eq!(fast.estimated_microcredits, Some(5_920_000));
            assert!(fast.rule_version.is_some());
        }
    }
}

#[test]
fn speed_rows_split_existing_api_prices_without_rebilling_or_including_provider_usage() {
    let fixture = Fixture::new();
    fixture.activate(UsageSourceKind::Official, Some("openai_oauth"), 1);
    fixture.append(1000, Some("default"));
    fixture.append(2000, Some("priority"));
    fixture.append(3000, None);
    fixture.append(4000, Some("ultrafast"));
    fixture.append(5000, Some("flex"));
    fixture.activate(UsageSourceKind::Provider, Some("api_key"), 5500);
    fixture.append(6000, Some("priority"));
    fixture.refresh();

    // API price snapshots are independent of the subscription rate card.
    let db = fixture.ledger.open_connection().unwrap();
    db.execute(
        "UPDATE usage_events SET
            cost_status=CASE occurred_at_ms-?1
                WHEN 3000 THEN 'unpriced' WHEN 4000 THEN 'partial'
                WHEN 5000 THEN 'unpriced' ELSE 'estimated' END,
            estimated_cost_microusd=CASE occurred_at_ms-?1
                WHEN 1000 THEN 0 WHEN 2000 THEN 122 WHEN 4000 THEN 112 WHEN 6000 THEN 600 END",
        [fixture.start],
    )
    .unwrap();
    let view = fixture
        .ledger
        .query(UsageQuery {
            range: fixture.range(),
            group_by: UsageGroupBy::Model,
        })
        .unwrap();
    assert_eq!(view.rows.len(), 1);
    assert_eq!(view.totals.requests, 6);
    assert_eq!(view.totals.estimated_cost_microusd, 834);
    assert_eq!(view.rows[0].estimated_cost_microusd, Some(834));
    assert_eq!(view.subscription_rows.len(), 4);
    for (speed, requests, price, partial) in [
        ("standard", 1, Some(0), false),
        ("fast", 2, Some(122), true),
        ("ultrafast", 1, Some(112), true),
        ("flex", 1, None, false),
    ] {
        let row = view
            .subscription_rows
            .iter()
            .find(|r| r.speed == speed)
            .unwrap();
        assert_eq!(row.requests, requests);
        assert_eq!(row.estimated_cost_microusd, price);
        assert_eq!(row.partial_cost, partial);
    }
}

#[test]
fn provider_key_uses_only_original_custom_price_even_with_plus_and_fast_metadata() {
    let fixture = Fixture::new();
    fixture.activate(UsageSourceKind::Provider, Some("api_key"), 1);
    fixture
        .ledger
        .usage_save_pricing_rule(SavePricingRule {
            id: String::new(),
            version: 0,
            active: true,
            scope_kind: PricingScopeKind::ProviderModel,
            provider_id: Some("relay".into()),
            account_id: None,
            model_pattern: MODEL.into(),
            match_kind: PricingMatchKind::Exact,
            billing_mode: BillingMode::Token,
            input_usd_per_million: Some("2".into()),
            cached_read_usd_per_million: Some("1".into()),
            cache_write_usd_per_million: None,
            output_usd_per_million: Some("8".into()),
            request_fee_usd: None,
            cache_write_included_in_input: true,
            effective_from_ms: fixture.start,
            created_at_ms: 0,
            updated_at_ms: 0,
        })
        .unwrap();
    fixture.append(1000, Some("priority"));
    let before = fixture.refresh();
    fixture.ledger.reprice(fixture.range()).unwrap();
    for overview in [before, fixture.refresh()] {
        assert!(overview.subscription_rows.is_empty());
        assert_eq!(overview.rows.len(), 1);
        let provider = &overview.rows[0];
        assert_eq!(provider.source_kind, UsageSourceKind::Provider);
        assert_eq!(provider.cost_status, CostStatus::Estimated);
        // $2/M uncached, $1/M cached and $8/M output. No speed multiplier.
        assert_eq!(provider.estimated_cost_microusd, Some(20_000));
    }
}

#[test]
fn speed_requires_a_confirmed_official_login_at_the_time_of_each_event() {
    let fixture = Fixture::new();
    fixture.append(1000, Some("fast")); // Only the log says OpenAI.
    fixture.activate(UsageSourceKind::Official, None, 1500);
    fixture.append(2000, None);
    fixture.activate(UsageSourceKind::Official, Some("api_key"), 2500);
    fixture.append(3000, None);
    fixture.activate(UsageSourceKind::Official, Some("openai_oauth"), 3500);
    fixture.append(4000, None);
    fixture.activate(UsageSourceKind::Provider, Some("api_key"), 4500);
    fixture.append(5000, None);
    let overview = fixture.refresh();
    assert_eq!(overview.totals.requests, 5);
    assert_eq!(overview.subscription_rows.len(), 1);
    assert_eq!(overview.subscription_rows[0].requests, 1);
    assert_eq!(
        overview.subscription_rows[0].estimated_microcredits,
        Some(2_960_000)
    );
}

#[test]
fn a_later_provider_or_foreign_snapshot_cannot_move_earlier_usage_into_subscription() {
    let f = Fixture::new();
    f.activate(UsageSourceKind::Official, Some("openai_oauth"), 1);
    f.append(1000, Some("fast"));
    let mut log = fs::read_to_string(&f.path)
        .unwrap()
        .replace("openai", "custom");
    log = log.replace(r#""model_provider_id":"custom","#, "");
    fs::write(&f.path, log).unwrap();
    f.append(2000, Some("default"));
    let other = json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":"parent",
        "thread_settings":{"model":"other","model_provider_id":"custom","service_tier":"priority"}}});
    writeln!(
        fs::OpenOptions::new().append(true).open(&f.path).unwrap(),
        "{other}"
    )
    .unwrap();
    f.append(3000, None);
    let view = f.refresh();
    assert_eq!(view.totals.requests, 3);
    assert_eq!(view.subscription_rows.len(), 1);
    assert_eq!(view.subscription_rows[0].model, MODEL);
    assert_eq!(view.subscription_rows[0].speed, "standard");
    assert_eq!(view.subscription_rows[0].requests, 2);
}

#[test]
fn cumulative_gap_spanning_api_login_is_not_billed_to_last_official_account() {
    let f = Fixture::new();
    f.activate(UsageSourceKind::Provider, Some("api_key"), 1);
    f.activate(UsageSourceKind::Official, Some("openai_oauth"), 1500);
    let append = |ms, i, total| {
        let usage = |n| {
            json!({"input_tokens":n,"cached_input_tokens":0,"output_tokens":0,
            "cache_write_input_tokens":0,"reasoning_output_tokens":0,"total_tokens":n})
        };
        let item = json!({"type":"event_msg","timestamp":f.start+ms,"payload":{"type":"token_count",
            "rate_limits":{"plan_type":"plus"},"info":{"last_token_usage":usage(i),"total_token_usage":usage(total)}}});
        writeln!(
            fs::OpenOptions::new().append(true).open(&f.path).unwrap(),
            "{item}"
        )
        .unwrap();
    };
    let setup = json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":"speed",
        "thread_settings":{"model":MODEL,"service_tier":"fast"}}});
    writeln!(
        fs::OpenOptions::new().append(true).open(&f.path).unwrap(),
        "{setup}"
    )
    .unwrap();
    append(1000_i64, 10, 10);
    assert!(f.refresh().subscription_rows.is_empty());
    append(2000, 5, 65);
    let mixed = f.refresh();
    assert_eq!(mixed.totals.tokens.total_tokens, 65);
    assert!(mixed.subscription_rows.is_empty());
    append(3000, 5, 70);
    let recovered = f.refresh();
    assert_eq!(recovered.subscription_rows[0].tokens.total_tokens, 5);
}

#[test]
fn v9_enriches_only_eligible_history_without_rewriting_api_or_missing_events() {
    let fixture = Fixture::new();
    fixture.activate(UsageSourceKind::Official, Some("openai_oauth"), 1);
    fixture.append(1000, Some("priority"));
    fixture.activate(UsageSourceKind::Provider, Some("api_key"), 1500);
    fixture.append(2000, Some("fast"));
    let before = fixture.refresh();
    let db = fixture.ledger.open_connection().unwrap();
    // Reproduce the pre-upgrade ledger. Triggers protect both the original
    // USD snapshots and the original event IDs during the enrichment scan.
    db.execute_batch(
        "DROP TABLE subscription_usage;
         DROP TABLE subscription_catalogs;
         ALTER TABLE usage_cursors DROP COLUMN speed_state;
         PRAGMA user_version=9;
         CREATE TRIGGER protect_old_usage BEFORE UPDATE ON usage_events BEGIN
           SELECT RAISE(ABORT,'changed original event'); END;
         CREATE TRIGGER keep_old_usage BEFORE DELETE ON usage_events BEGIN
           SELECT RAISE(ABORT,'deleted original event'); END;",
    )
    .unwrap();
    let original = fixture.path.with_extension("old");
    fs::rename(&fixture.path, &original).unwrap();
    super::initialize_schema(&db).unwrap();
    let missing = fixture.refresh();
    assert_eq!(missing.totals.requests, before.totals.requests);
    assert_eq!(missing.subscription_rows.len(), 1);
    assert_eq!(missing.subscription_rows[0].speed, "unknown");
    assert_eq!(missing.subscription_rows[0].estimated_microcredits, None);
    fs::rename(&original, &fixture.path).unwrap();
    for overview in [fixture.refresh(), fixture.refresh()] {
        assert_eq!(overview.totals.tokens, before.totals.tokens);
        assert_eq!(overview.subscription_rows.len(), 1);
        assert_eq!(
            overview.subscription_rows[0].estimated_microcredits,
            Some(2_960_000)
        );
        assert_eq!(overview.subscription_rows[0].speed, "fast");
    }
}

#[test]
fn subscription_sync_preserves_event_time_versions_and_recovers_from_failure() {
    use crate::subscription_pricing::{parse_catalog, tests::CARD};
    let fixture = Fixture::new();
    assert!(!fixture.ledger.has_subscription_history().unwrap());
    fixture.activate(UsageSourceKind::Official, Some("proxy_import"), 1);
    fixture.append(1000, Some("fast"));
    fixture.append(3000, None);
    let card = CARD.replace("GPT-6.2 Astra", "GPT-6.3 Astra");
    let catalog = parse_catalog(&card, fixture.start + 2000).unwrap();
    assert_eq!(fixture.refresh().subscription_rows.len(), 1);
    assert!(fixture.ledger.has_subscription_history().unwrap());
    assert!(
        fixture
            .ledger
            .sync_subscription_catalog(Some(catalog.clone()))
            .unwrap()
    );
    assert!(
        !fixture
            .ledger
            .sync_subscription_catalog(Some(catalog.clone()))
            .unwrap()
    );
    assert!(fixture.ledger.sync_subscription_catalog(None).unwrap());
    let failed = fixture.refresh();
    assert!(failed.subscription_pricing_warning.is_some());
    assert!(
        fixture
            .ledger
            .sync_subscription_catalog(Some(catalog))
            .unwrap()
    );
    fixture.ledger.reprice(fixture.range()).unwrap();
    let restored = fixture.refresh();
    assert!(restored.subscription_pricing_warning.is_none());
    for result in [failed, restored] {
        let mut amounts: Vec<_> = result
            .subscription_rows
            .iter()
            .map(|row| row.estimated_microcredits)
            .collect();
        amounts.sort();
        assert_eq!(amounts, [Some(2_960_000), Some(3_160_000)]);
    }
}

#[test]
fn conflicting_provider_and_only_explicit_free_reviews_are_isolated() {
    let fixture = Fixture::new();
    fixture.activate(UsageSourceKind::Official, Some("openai_oauth"), 1);
    fixture.append(1000, Some("fast"));
    let original = fs::read_to_string(&fixture.path).unwrap();
    fs::write(&fixture.path, original.replace("openai", "custom")).unwrap();
    assert!(fixture.refresh().subscription_rows.is_empty());
    let review = original.replace(
        r#""id":"speed""#,
        r#""id":"speed","thread_source":"guardian_review""#,
    );
    fs::write(&fixture.path, review).unwrap();
    let free = fixture.refresh();
    assert_eq!(free.totals.tokens.total_tokens, 11_000);
    assert_eq!(free.subscription_rows[0].status, "free");
    assert_eq!(free.subscription_rows[0].estimated_microcredits, Some(0));
    fixture.ledger.reprice(fixture.range()).unwrap();
    assert_eq!(
        fixture.refresh().subscription_rows[0].estimated_microcredits,
        Some(0)
    );
}
