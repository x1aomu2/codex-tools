//! ChatGPT subscription estimates. The caller checks the authenticated account.
//! Neither allowance multipliers nor hypothetical credits are API dollar rates.
use crate::{pricing::parse_usd_microusd, usage_log::TokenUsage};
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::LazyLock};

pub(crate) const SOURCE_URL: &str = "https://learn.chatgpt.com/docs/pricing.md";
// The release-day price card is the earliest version bundled with this build.
const BASELINE_MS: i64 = 1_796_947_200_000; // 2026-12-11 UTC
// https://help.openai.com/en/articles/20001275-chatgpt-work-and-codex
// The Business offer specifies a calendar date only. Use UTC for that date.
const BUSINESS_END_MS: i64 = 1_798_761_600_000; // 2027-01-01 UTC
const ULTRA_END_MS: i64 = 1_803_888_000_000; // 2027-03-01 00:00 Pacific

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Catalog {
    pub fetched_at_ms: i64,
    version: String,
    models: BTreeMap<String, Rate>,
}

impl Catalog {
    pub(crate) fn same_rates(&self, other: &Self) -> bool {
        self.models == other.models
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Rate {
    // Microcredits per million uncached input, cached input and output tokens.
    prices: [u64; 3],
    fast: Option<Speed>,
    ultrafast: Option<Speed>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Speed {
    included: u32,
    credits: u32,
    promotional_credits: Option<u32>,
}

impl Speed {
    const fn new(included: u32, credits: u32) -> Self {
        Self {
            included,
            credits,
            promotional_credits: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Quote {
    pub included_multiplier_tenths: u32,
    pub credit_multiplier_tenths: u32,
    pub microcredits: u64,
    pub version: String,
}

// https://learn.chatgpt.com/docs/pricing#speed-multipliers and #token-rates.
static BASELINE: LazyLock<Catalog> = LazyLock::new(|| {
    const C: u64 = 1_000_000;
    let fast = Some(Speed::new(20, 20));
    let fast_25 = Some(Speed::new(25, 20));
    let ultra = Some(Speed {
        promotional_credits: Some(30),
        ..Speed::new(60, 60)
    });
    let ultra_8 = Some(Speed::new(80, 60));
    let models = [
        ("gpt-6.3-astra", [200 * C, 10 * C, 1000 * C], fast, None),
        ("gpt-6.2-astra", [200 * C, 10 * C, 1000 * C], fast, ultra),
        ("gpt-6.2-sol", [50 * C, 5 * C / 2, 250 * C], fast, ultra),
        (
            "gpt-6.1-sol",
            [50 * C, 5 * C / 2, 250 * C],
            fast_25,
            ultra_8,
        ),
        ("gpt-6.1-terra", [25 * C, 5 * C / 4, 125 * C], fast_25, None),
        ("gpt-6-astra", [250 * C, 25 * C, 1250 * C], fast_25, ultra_8),
        ("gpt-6-sol", [50 * C, 5 * C, 250 * C], fast_25, None),
        ("gpt-6-luna", [5 * C / 2, C / 4, 25 * C / 2], fast_25, None),
        ("gpt-5.6-sol", [125 * C, 25 * C / 2, 750 * C], None, None),
        ("gpt-5.6-terra", [50 * C, 5 * C, 300 * C], None, None),
        ("gpt-5.6-luna", [5 * C, C / 2, 30 * C], None, None),
    ]
    .into_iter()
    .map(|(id, prices, fast, ultrafast)| {
        (
            id.to_string(),
            Rate {
                prices,
                fast,
                ultrafast,
            },
        )
    })
    .collect();
    Catalog {
        fetched_at_ms: BASELINE_MS,
        version: "2026-12-11".into(),
        models,
    }
});

pub(crate) fn quote(
    model: &str,
    tier: &str,
    plan: Option<&str>,
    at_ms: i64,
    usage: &TokenUsage,
    catalogs: &[Catalog],
) -> Option<Quote> {
    // Enterprise and Edu billing can depend on a workspace agreement. A plan
    // name alone does not establish that public credit rates apply.
    // See openai/codex, codex-rs/protocol/src/account.rs for wire names.
    let plan = plan?.trim().to_ascii_lowercase().replace('-', "_");
    let business = match plan.as_str() {
        "business"
        | "business_standard"
        | "business_premium"
        | "team"
        | "self_serve_business_prolite" => true,
        "plus" | "pro" | "pro_5x" | "pro_20x" | "pro_100" | "pro_200" | "pro_500" | "prolite"
        | "pro_lite" | "promax" | "pro_max" => false,
        _ => return None,
    };
    let catalog = std::iter::once(&*BASELINE)
        .chain(catalogs)
        .filter(|c| c.fetched_at_ms <= at_ms)
        .max_by_key(|c| c.fetched_at_ms)?;
    let id = model.trim().to_ascii_lowercase();
    let id = id.strip_prefix("openai/").unwrap_or(&id);
    // Only strip an exact date snapshot; never match arbitrary model suffixes.
    let id = id
        .split_at_checked(id.len().saturating_sub(11))
        .filter(|(_, suffix)| {
            suffix.starts_with('-')
                && chrono::NaiveDate::parse_from_str(&suffix[1..], "%Y-%m-%d").is_ok()
        })
        .map_or(id, |(base, _)| base);
    let rate = catalog.models.get(id)?;
    let speed = match tier {
        "standard" => Speed::new(10, 10),
        "fast" if business && at_ms < BUSINESS_END_MS => {
            rate.fast?;
            Speed::new(10, 10)
        }
        "fast" => rate.fast?,
        "ultrafast"
            if matches!(plan.as_str(), "promax" | "pro_max" | "pro_500")
                || (matches!(plan.as_str(), "pro" | "pro_20x" | "pro_200")
                    && id == "gpt-6.2-sol") =>
        {
            rate.ultrafast?
        }
        _ => return None,
    };
    let credits = if at_ms < ULTRA_END_MS {
        speed.promotional_credits.unwrap_or(speed.credits)
    } else {
        speed.credits
    };
    // Cache writes have no separate charge. Output already includes reasoning.
    // Sum before rounding to avoid losing fractional cached-input microcredits.
    if usage.input_tokens.checked_add(usage.output_tokens)? != usage.total_tokens
        || usage.reasoning_output_tokens > usage.output_tokens
    {
        return None;
    }
    let tokens = [
        usage.input_tokens.checked_sub(usage.cached_input_tokens)?,
        usage.cached_input_tokens,
        usage.output_tokens,
    ];
    let subtotal = tokens
        .into_iter()
        .zip(rate.prices)
        .try_fold(0_u128, |sum, (n, price)| {
            sum.checked_add(u128::from(n) * u128::from(price))
        })?;
    let scaled = subtotal.checked_mul(u128::from(credits))?;
    let amount = scaled.checked_add(5_000_000)? / 10_000_000;
    Some(Quote {
        included_multiplier_tenths: speed.included,
        credit_multiplier_tenths: credits,
        microcredits: i64::try_from(amount).ok()? as u64,
        version: catalog.version.clone(),
    })
}

fn model_id(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

// Both prices and multipliers are nonnegative, fixed-point decimals. Reuse
// the ledger's six-place decimal parser without converting credits into USD.
fn decimal(text: &str) -> Result<u64, String> {
    let value = parse_usd_microusd(text).map_err(|_| "订阅价目数字格式无效。")?;
    if value <= 0 {
        return Err("订阅价目数字必须大于零。".into());
    }
    Ok(value as u64)
}

fn multiplier(text: &str) -> Result<u32, String> {
    let value = decimal(
        text.trim()
            .strip_suffix('x')
            .ok_or("订阅速度倍率缺少单位。")?,
    )?;
    if value % 100_000 != 0 || value > 100_000_000 {
        return Err("订阅速度倍率超出范围。".into());
    }
    Ok((value / 100_000) as u32)
}

fn price(text: &str) -> Result<u64, String> {
    let digits = text
        .trim()
        .strip_suffix(" credits")
        .ok_or("订阅价格缺少积分单位。")?;
    if digits.contains(',') {
        let mut groups = digits.split('.').next().unwrap_or_default().split(',');
        if !matches!(groups.next().map(str::len), Some(1..=3))
            || !groups.all(|part| part.len() == 3)
            || digits.split_once('.').is_some_and(|(_, f)| f.contains(','))
        {
            return Err("订阅价格千位分隔符无效。".into());
        }
    }
    decimal(&digits.replace(',', ""))
}

fn parse_prices(section: &str) -> Result<BTreeMap<String, Rate>, String> {
    // The published Markdown embeds the credit table as HTML. Check the
    // headings and column order so an API/USD or reordered table fails closed.
    let (header, body) = section.split_once("<tbody>").ok_or("缺少订阅积分表。")?;
    let headings = header
        .split("<th ")
        .skip(1)
        .filter_map(|s| {
            s.split_once('>')?
                .1
                .split_once("</th>")
                .map(|(cell, _)| cell.trim())
        })
        .collect::<Vec<_>>();
    if headings
        != [
            "Credits per 1M tokens",
            "Input Tokens",
            "Cached input tokens",
            "Output Tokens",
        ]
    {
        return Err("订阅积分表列名或顺序有变化。".into());
    }
    let body = body.split_once("</tbody>").ok_or("订阅积分表不完整。")?.0;
    let mut models = BTreeMap::new();
    for row in body.split("<tr>").skip(1) {
        let cells = row
            .split("<td")
            .skip(1)
            .filter_map(|s| {
                s.split_once('>')?
                    .1
                    .split_once("</td>")
                    .map(|(cell, _)| cell.trim())
            })
            .collect::<Vec<_>>();
        let [name, input, cached, output] = cells.as_slice() else {
            return Err("订阅积分行缺少价格。".into());
        };
        // Separate modalities and footnoted promotional models need their own rules.
        if name.contains(['(', '*', '<']) {
            continue;
        }
        let rate = Rate {
            prices: [price(input)?, price(cached)?, price(output)?],
            fast: None,
            ultrafast: None,
        };
        if name.is_empty() || models.insert(model_id(name), rate).is_some() {
            return Err("订阅积分表存在空模型或重复模型。".into());
        }
    }
    Ok(models)
}

fn parse_speeds(
    section: &str,
    models: &mut BTreeMap<String, Rate>,
    ultra: bool,
) -> Result<(), String> {
    let mut rows = section
        .lines()
        .map(str::trim)
        .filter(|s| s.starts_with('|'))
        .map(|line| {
            line.trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect::<Vec<_>>()
        });
    if rows.next().as_deref() != Some(&["Model", "Included usage", "Credits / PAYG"][..])
        || !rows
            .next()
            .is_some_and(|r| r.len() == 3 && r.iter().all(|v| v.starts_with("---")))
    {
        return Err("订阅速度表格式有变化。".into());
    }
    let mut found = false;
    for row in rows {
        let [names, included, credits] = row.as_slice() else {
            return Err("订阅速度行缺少倍率。".into());
        };
        let mut speed = Speed::new(multiplier(included)?, 0);
        if let Some((promo, regular)) = credits.split_once('/') {
            if !ultra || !section.contains("March 1, 2027 (Pacific time)") {
                return Err("订阅促销时段有变化。".into());
            }
            speed.promotional_credits =
                Some(multiplier(promo.trim().trim_end_matches(['\\', '*']))?);
            speed.credits = multiplier(regular)?;
        } else {
            speed.credits = multiplier(credits)?;
        }
        for name in names.split("<br />") {
            let rate = models
                .get_mut(&model_id(name))
                .ok_or("订阅速度表缺少对应模型的积分价。")?;
            let slot = if ultra {
                &mut rate.ultrafast
            } else {
                &mut rate.fast
            };
            if slot.replace(speed).is_some() {
                return Err("订阅速度表有重复模型。".into());
            }
            found = true;
        }
    }
    if !found {
        return Err("订阅速度表为空。".into());
    }
    Ok(())
}

pub(crate) fn parse_catalog(markdown: &str, fetched_at_ms: i64) -> Result<Catalog, String> {
    let (_, pricing) = markdown
        .split_once("## Speed multipliers")
        .ok_or("缺少订阅速度表。")?;
    let (speeds, tokens) = pricing
        .split_once("## Token rates")
        .ok_or("缺少订阅积分价格。")?;
    let (fast, ultra) = speeds
        .split_once("\nUltrafast")
        .ok_or("缺少 Ultrafast 价目。")?;
    if !fast.lines().any(|line| line.trim() == "Fast") {
        return Err("缺少 Fast 价目。".into());
    }
    let mut models = parse_prices(tokens)?;
    parse_speeds(fast, &mut models, false)?;
    parse_speeds(ultra, &mut models, true)?;
    let date = DateTime::from_timestamp_millis(fetched_at_ms).ok_or("订阅价格日期无效。")?;
    Ok(Catalog {
        fetched_at_ms,
        version: date.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        models,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn sample() -> TokenUsage {
        TokenUsage {
            input_tokens: 10_000,
            cached_input_tokens: 8_000,
            cache_write_input_tokens: 100,
            output_tokens: 1_000,
            reasoning_output_tokens: 80,
            total_tokens: 11_000,
        }
    }

    #[test]
    fn charges_each_token_once_and_separates_allowance_from_credit_rates() {
        let q =
            |model, speed| quote(model, speed, Some("plus"), BASELINE_MS, &sample(), &[]).unwrap();
        assert_eq!(q("gpt-6.3-astra", "standard").microcredits, 1_480_000);
        assert_eq!(
            q("openai/gpt-6.3-astra-2026-12-11", "fast").microcredits,
            2_960_000
        );
        let sol = q("gpt-6.1-sol", "fast");
        assert_eq!(
            (
                sol.included_multiplier_tenths,
                sol.credit_multiplier_tenths,
                sol.microcredits
            ),
            (25, 20, 740_000)
        );
    }

    #[test]
    fn uses_event_time_for_both_offers_and_respects_model_and_plan() {
        let q =
            |model, speed, plan, at| quote(model, speed, Some(plan), at, &sample(), &[]).unwrap();
        for plan in [
            "team",
            "Business",
            "business-premium",
            "self_serve_business_prolite",
        ] {
            let promo = q("gpt-6.1-terra", "fast", plan, BUSINESS_END_MS - 1);
            assert_eq!(
                (
                    promo.included_multiplier_tenths,
                    promo.credit_multiplier_tenths
                ),
                (10, 10)
            );
            let normal = q("gpt-6.1-terra", "fast", plan, BUSINESS_END_MS);
            assert_eq!(
                (
                    normal.included_multiplier_tenths,
                    normal.credit_multiplier_tenths
                ),
                (25, 20)
            );
        }
        let before = q("gpt-6.2-sol", "ultrafast", "pro_200", ULTRA_END_MS - 1);
        let after = q("gpt-6.2-sol", "ultrafast", "pro_200", ULTRA_END_MS);
        assert_eq!(
            (
                before.included_multiplier_tenths,
                before.credit_multiplier_tenths
            ),
            (60, 30)
        );
        assert_eq!(
            (
                after.included_multiplier_tenths,
                after.credit_multiplier_tenths
            ),
            (60, 60)
        );
        assert_eq!(after.microcredits, 2 * before.microcredits);
        let old = q("gpt-6-astra", "ultrafast", "promax", ULTRA_END_MS - 1);
        assert_eq!(
            (old.included_multiplier_tenths, old.credit_multiplier_tenths),
            (80, 60)
        );
    }

    #[test]
    fn refuses_unconfirmed_rates_partial_inputs_and_overflow() {
        let q = |model, tier, plan, at, usage| quote(model, tier, plan, at, &usage, &[]);
        let id = "gpt-6.2-astra";
        for plan in [None, Some("enterprise"), Some("edu"), Some("other")] {
            assert!(q(id, "fast", plan, BASELINE_MS, sample()).is_none());
        }
        for (model, tier, plan) in [
            (id, "unknown", "plus"),
            (id, "flex", "pro"),
            (id, "ultrafast", "plus"),
            (id, "ultrafast", "pro_200"),
            ("gpt-6.2-astra-test", "standard", "plus"),
            ("gpt-6.3-astra", "ultrafast", "pro_500"),
        ] {
            assert!(q(model, tier, Some(plan), BASELINE_MS, sample()).is_none());
        }
        assert!(q(id, "standard", Some("pro"), BASELINE_MS - 1, sample()).is_none());
        for invalid in [
            TokenUsage {
                cached_input_tokens: 10_001,
                ..sample()
            },
            TokenUsage {
                total_tokens: 1,
                ..sample()
            },
            TokenUsage {
                output_tokens: u64::MAX - 10_000,
                total_tokens: u64::MAX,
                ..sample()
            },
        ] {
            assert!(q(id, "standard", Some("pro"), BASELINE_MS, invalid).is_none());
        }
    }

    pub(crate) const CARD: &str = r#"## Speed multipliers
Fast
| Model | Included usage | Credits / PAYG |
| --- | --- | --- |
| GPT-6.2 Sol<br />GPT-6.2 Astra | 2.5x | 2x |
Ultrafast
| Model | Included usage | Credits / PAYG |
| --- | --- | --- |
| GPT-6.2 Astra<br />GPT-6.2 Sol | 6x | 3x\* / 6x |
through February 28, 2027. Both cost 6x starting March 1, 2027 (Pacific time).
## Token rates
<table><thead><tr><th scope="col">Credits per 1M tokens</th>
<th scope="col">Input Tokens</th><th scope="col">Cached input tokens</th>
<th scope="col">Output Tokens</th></tr></thead>
<tbody>
<tr><td>GPT-6.2 Sol</td><td>50 credits</td><td>2.5 credits</td><td>250 credits</td></tr>
<tr><td>GPT-6.2 Astra</td><td>250 credits</td>
<td style="text-align:center">10 credits</td><td>1,000 credits</td></tr>
</tbody></table>"#;

    #[test]
    fn historical_quotes_select_the_last_applicable_version_and_never_look_ahead() {
        let at = BASELINE_MS + 100_000;
        let first = parse_catalog(CARD, at).unwrap();
        let latest =
            parse_catalog(&CARD.replace("1,000 credits", "1,500 credits"), at + 1).unwrap();
        assert!(first.same_rates(&parse_catalog(CARD, at + 300).unwrap()));
        assert!(!first.same_rates(&latest));
        let versions = [latest, first];
        let get = |when| {
            quote(
                "gpt-6.2-astra",
                "fast",
                Some("plus"),
                when,
                &sample(),
                &versions,
            )
            .unwrap()
        };
        assert_eq!(get(at - 1).microcredits, 2_960_000);
        assert_eq!(get(at).microcredits, 3_160_000);
        assert_eq!(get(at + 1).microcredits, 4_160_000);
        assert_eq!(get(at).included_multiplier_tenths, 25);
        let ultra = quote(
            "gpt-6.2-sol",
            "ultrafast",
            Some("pro"),
            at,
            &sample(),
            &versions,
        )
        .unwrap();
        assert_eq!(ultra.microcredits, 1_110_000);
    }

    #[test]
    fn rejects_corrupted_documents_instead_of_replacing_the_last_good_snapshot() {
        for bad in [
            CARD.replace("1,000 credits", "1,00 credits"),
            CARD.replace("2.5x", "-1x"),
            CARD.replace("Included usage", "Price"),
            CARD.replace("Output Tokens", "Cost"),
            CARD.replace("GPT-6.2 Sol</td>", "GPT-6.2 Astra</td>"),
            CARD.replace("March 1, 2027", "March 2, 2027"),
            CARD.replace("</tbody>", ""),
        ] {
            assert!(parse_catalog(&bad, BASELINE_MS).is_err());
        }
    }
}
