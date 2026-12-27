use crate::usage_log::TokenUsage;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub(crate) const SOURCE_URL: &str = "https://developers.openai.com/api/docs/pricing.md";
pub(crate) const MAX_DOCUMENT_BYTES: usize = 512 * 1024;
// v4 could concatenate a linked footnote with a price or drop a column.
// Require a fresh document before accepting conditional cache responses.
pub(crate) const PARSER_VERSION: u32 = 5;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OfficialPricingCatalog {
    #[serde(default)]
    pub parser_version: u32,
    pub version: i64,
    pub content_sha256: String,
    pub source_url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub fetched_at_ms: i64,
    pub models: BTreeMap<String, OfficialModelRate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OfficialModelRate {
    pub model: String,
    pub short: TokenRates,
    pub long: Option<TokenRates>,
    pub long_context_threshold: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenRates {
    pub input: Option<i64>,
    pub cached_input: Option<i64>,
    pub cache_write: Option<i64>,
    #[serde(default, rename = "cacheWrite12h")]
    pub cache_write_12h: Option<i64>,
    pub output: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedCatalog {
    pub models: BTreeMap<String, OfficialModelRate>,
    pub content_sha256: String,
}

// Use the visible heading text and source offsets. Markdown formatting is
// irrelevant to billing modes, and fenced examples are not headings.
fn standard_pricing_section(document: &str) -> &str {
    let mut standard = None;
    let mut depth = 0;
    let mut events = Parser::new(document).into_offset_iter();
    while let Some((event, range)) = events.next() {
        // Only a top-level heading starts the section. A nested mode heading
        // can still introduce a nonstandard table inside it.
        let level = match event {
            Event::Start(Tag::Heading { level, .. }) if depth == 0 || standard.is_some() => level,
            Event::Start(_) => {
                depth += 1;
                continue;
            }
            Event::End(_) => {
                depth -= 1;
                continue;
            }
            _ => continue,
        };
        let mut title = String::new();
        for (event, _) in events.by_ref() {
            match event {
                Event::Text(text) | Event::Code(text) => title.push_str(&text),
                Event::SoftBreak | Event::HardBreak => title.push(' '),
                Event::End(TagEnd::Heading(_)) => break,
                _ => {}
            }
        }
        title.make_ascii_lowercase();
        if let Some((standard_level, start)) = standard {
            let mut words = title
                .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .filter(|word| !word.is_empty());
            if (depth == 0 && level <= standard_level)
                || words.clone().rev().take(2).eq(["data", "pricing"])
                || matches!(
                    words.next(),
                    Some("batch" | "priority" | "flex" | "fast" | "ultrafast")
                )
            {
                return &document[start..range.start];
            }
        } else if title.split_whitespace().eq(["standard", "pricing", "data"]) {
            standard = Some((level, range.end));
        }
    }
    standard.map_or("", |(_, start)| &document[start..])
}

pub(crate) fn parse_markdown(document: &str) -> Result<ParsedCatalog, String> {
    // The published Markdown can put a new table header immediately after the last row.
    let mut section = String::new();
    let mut lines = standard_pricing_section(document).lines().peekable();
    while let Some(line) = lines.next() {
        // A decorated Model label can still start an adjacent table. Let
        // GFM confirm the header and delimiter before separating the rows.
        if let Some(next) = lines.peek().filter(|next| {
            next.contains('|')
                && next
                    .trim_start_matches([' ', '\t', '|', ':'])
                    .starts_with('-')
        }) {
            let pair = format!("{line}\n{next}\n");
            let candidate = markdown_tables(&pair, |_, _| Ok(""))?;
            if candidate
                .first()
                .and_then(|table| table.first())
                .and_then(|header| header.first())
                .is_some_and(|cell| cell.eq_ignore_ascii_case("Model"))
            {
                section.push('\n');
            }
        }
        section.push_str(line);
        section.push('\n');
    }
    let mut models = BTreeMap::new();
    // Preserve tags so the decimal parser rejects ambiguous amounts such as
    // $1<sup>2</sup>. Markup in an unused notes column need not stop a sync.
    for table in markdown_tables(&section, |html, header| Ok(if header { "" } else { html }))? {
        let header = &table[0];
        // Resolve each billable column once across all of its aliases.
        // Unrelated notes columns need not have unique labels.
        let index = |names: &[&str]| -> Result<Option<usize>, String> {
            let mut matches = header
                .iter()
                .enumerate()
                .filter(|(_, label)| names.iter().any(|name| label.eq_ignore_ascii_case(name)));
            let first = matches.next().map(|(i, _)| i);
            if matches.next().is_some() {
                return Err(format!(
                    "官方标准价目表的 {} 列重复，已停止更新。",
                    names[0]
                ));
            }
            Ok(first)
        };
        let input = index(&["Short context input", "Input"]);
        let output = index(&["Short context output", "Output"]);
        let model = index(&["Model"])?;
        if model.is_none() && (matches!(input, Ok(None)) || matches!(output, Ok(None))) {
            continue;
        }
        let (Some(model_index), Some(short_input), Some(short_output)) = (model, input?, output?)
        else {
            return Err("官方标准价目表缺少模型、输入或输出列，已停止更新。".into());
        };
        if table.len() == 1 {
            return Err("官方标准价目表没有模型行，已停止更新。".into());
        }
        // A missing optional column is valid. An ambiguous annotation on a
        // known column must not silently disable the corresponding price.
        let optional = |names: &[&str]| -> Result<Option<usize>, String> {
            for name in names {
                if header.iter().any(|label| {
                    label.len() > name.len()
                        && label.as_bytes()[..name.len()].eq_ignore_ascii_case(name.as_bytes())
                }) {
                    return Err(format!(
                        "官方标准价目表的 {name} 列含有无法确认的标记，已停止更新。"
                    ));
                }
            }
            index(names)
        };
        let short_cached = optional(&["Short context cached input", "Cached input"])?;
        let short_write = optional(&["Short context cache writes", "Short context 30m write"])?;
        let short_write_12h = optional(&["Short context 12h write"])?;
        let long_input = optional(&["Long context input"])?;
        let long_cached = optional(&["Long context cached input"])?;
        let long_write = optional(&["Long context cache writes", "Long context 30m write"])?;
        let long_write_12h = optional(&["Long context 12h write"])?;
        let long_output = optional(&["Long context output"])?;

        for values in table.iter().skip(1) {
            let name = values.get(model_index).map_or("", String::as_str);
            if name.contains('<') && name.contains('>') {
                return Err("官方标准价目表中的模型名称含有无法识别的标记，已停止更新。".into());
            }
            let model = normalize_model(name);
            if model.is_empty() || model == "model" {
                return Err("官方标准价目表缺少模型名称，已停止更新。".into());
            }
            let short = TokenRates {
                input: parse_price(values.get(short_input))?,
                cached_input: parse_optional_column(values, short_cached)?,
                cache_write: parse_optional_column(values, short_write)?,
                cache_write_12h: parse_optional_column(values, short_write_12h)?,
                output: parse_price(values.get(short_output))?,
            };
            let long = match long_input {
                Some(long_input) if values.get(long_input).is_some_and(|value| !is_dash(value)) => {
                    Some(TokenRates {
                        input: parse_price(values.get(long_input))?,
                        cached_input: parse_optional_column(values, long_cached)?,
                        cache_write: parse_optional_column(values, long_write)?,
                        cache_write_12h: parse_optional_column(values, long_write_12h)?,
                        output: parse_optional_column(values, long_output)?,
                    })
                }
                _ => None,
            };
            let rate = OfficialModelRate {
                model: model.clone(),
                short,
                long,
                long_context_threshold: long_input.map(|_| 272_000),
            };
            if models.get(&model).is_some_and(|old| old != &rate) {
                return Err("同一模型存在不同的标准价格，已停止更新。".into());
            }
            models.insert(model, rate);
        }
    }
    if models.is_empty() {
        return Err("官方价格表没有有效模型。".into());
    }
    Ok(ParsedCatalog {
        models,
        content_sha256: sha256(document.as_bytes()),
    })
}

// API prices use plain cell text. Subscription rates also use HTML line
// breaks to list multiple models in a single cell.
pub(crate) fn markdown_tables(
    section: &str,
    inline_html: fn(&str, bool) -> Result<&str, String>,
) -> Result<Vec<Vec<Vec<String>>>, String> {
    let mut tables = Vec::new();
    let mut table: Vec<Vec<String>> = Vec::new();
    let mut row = Vec::new();
    let mut cell = None::<String>;
    let mut model_cell = false;
    let mut link_start = None;
    let mut sup_start = None;
    let mut marked = Vec::new();
    for (event, range) in Parser::new_ext(section, Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(Tag::TableRow) if !table.is_empty() => {
                // GFM silently pads or truncates rows. Both published schemas
                // use flat cells, so reject width drift before losing prices.
                let line = section[range].trim();
                let line = line.strip_prefix('|').unwrap_or(line);
                let line = line.strip_suffix('|').unwrap_or(line);
                if line.split('|').count() != table[0].len() {
                    return Err("价格表数据列数与表头不符，已停止更新。".into());
                }
            }
            Event::Start(Tag::TableCell) => {
                cell = Some(String::new());
                model_cell = table
                    .first()
                    .and_then(|header| header.get(row.len()))
                    .is_some_and(|name| name.eq_ignore_ascii_case("Model"));
                link_start = None;
                sup_start = None;
                marked.clear();
            }
            Event::Start(Tag::Link { .. }) if table.is_empty() || model_cell => {
                if sup_start.is_none() {
                    link_start = cell.as_ref().map(String::len);
                }
            }
            Event::End(TagEnd::Link) if table.is_empty() || model_cell => {
                if let (Some(start), Some(cell)) = (link_start.take(), &cell) {
                    marked.push(start..cell.len());
                }
            }
            // Keep a whole linked amount intact. A link or formatting span
            // embedded between digits must not form a different decimal.
            Event::Start(Tag::Link { .. } | Tag::Strong | Tag::Emphasis)
            | Event::End(TagEnd::Link | TagEnd::Strong | TagEnd::Emphasis)
                if !table.is_empty() && !model_cell =>
            {
                if let Some(cell) = cell.as_mut() {
                    cell.push(' ');
                }
            }
            Event::Start(Tag::Image { .. }) => {
                if let Some(cell) = cell.as_mut() {
                    if model_cell {
                        return Err("价目表的模型名称含有图片，已停止更新。".into());
                    }
                    // Alt text is not a quoted rate, even when it is numeric.
                    cell.push('!');
                }
            }
            Event::Code(value) if !table.is_empty() && !model_cell => {
                if let Some(cell) = cell.as_mut() {
                    cell.push(' ');
                    cell.push_str(&value);
                    cell.push(' ');
                }
            }
            Event::Text(value) | Event::Code(value) => {
                if let Some(cell) = cell.as_mut() {
                    cell.push_str(&value);
                }
            }
            Event::InlineHtml(value) => {
                if let Some(cell) = cell.as_mut() {
                    if table.is_empty() && link_start.is_none() {
                        // pulldown-cmark has already identified an inline HTML tag.
                        // Only its name matters, including when attributes follow.
                        let tag = value
                            .trim_matches(['<', '>'])
                            .split_ascii_whitespace()
                            .next();
                        if tag.is_some_and(|tag| tag.eq_ignore_ascii_case("sup")) {
                            sup_start = Some(cell.len());
                        } else if tag.is_some_and(|tag| tag.eq_ignore_ascii_case("/sup")) {
                            if let Some(start) = sup_start.take() {
                                marked.push(start..cell.len());
                            }
                        }
                    }
                    cell.push_str(inline_html(&value, table.is_empty())?);
                }
            }
            Event::End(TagEnd::TableCell) => {
                if let Some(mut value) = cell.take() {
                    if table.is_empty() {
                        // Only a trailing sequence of closed numeric annotations
                        // can be removed. Never eat adjacent unmarked digits.
                        for span in marked.iter().rev() {
                            let label = value[span.clone()].trim();
                            if span.start == 0
                                || !value[span.end..].trim().is_empty()
                                || label.is_empty()
                                || !label.bytes().all(|b| b.is_ascii_digit())
                            {
                                break;
                            }
                            value.truncate(span.start);
                        }
                    } else if model_cell {
                        // An inline note must not invent a model ID that falls
                        // back to a more expensive family. Each linked name
                        // occupies a complete line in a multi-model cell.
                        for span in &marked {
                            let before = value[..span.start].rsplit('\n').next().unwrap_or("");
                            let after = value[span.end..].split('\n').next().unwrap_or("");
                            if !before.trim().is_empty() || !after.trim().is_empty() {
                                return Err("价目表的模型名称包含不完整的链接，已停止更新。".into());
                            }
                        }
                    }
                    row.push(value.trim().to_owned());
                }
            }
            Event::End(TagEnd::TableRow | TagEnd::TableHead) => {
                table.push(std::mem::take(&mut row));
            }
            Event::End(TagEnd::Table) => tables.push(std::mem::take(&mut table)),
            _ => {}
        }
    }
    Ok(tables)
}

pub(crate) fn build_catalog(
    document: &str,
    fetched_at_ms: i64,
    etag: Option<String>,
    last_modified: Option<String>,
) -> Result<OfficialPricingCatalog, String> {
    let parsed = parse_markdown(document)?;
    Ok(OfficialPricingCatalog {
        parser_version: PARSER_VERSION,
        version: fetched_at_ms,
        content_sha256: parsed.content_sha256,
        source_url: SOURCE_URL.into(),
        etag,
        last_modified,
        fetched_at_ms,
        models: parsed.models,
    })
}

pub(crate) fn resolve_model<'a>(
    catalog: &'a OfficialPricingCatalog,
    model: &str,
) -> Option<&'a OfficialModelRate> {
    let normalized = normalize_model(model);
    catalog.models.get(&normalized).or_else(|| {
        catalog
            .models
            .iter()
            .filter(|(candidate, _)| {
                normalized.starts_with(candidate.as_str())
                    && normalized.as_bytes().get(candidate.len()) == Some(&b'-')
            })
            .max_by_key(|(candidate, _)| candidate.len())
            .map(|(_, rate)| rate)
    })
}

#[cfg(test)]
pub(crate) fn calculate(
    catalog: &OfficialPricingCatalog,
    usage: &TokenUsage,
    model: &str,
) -> Result<i64, String> {
    let rate =
        resolve_model(catalog, model).ok_or_else(|| "官方价格目录暂未收录此模型。".to_owned())?;
    calculate_with_rate(rate, usage)
}

pub(crate) fn calculate_with_rate(
    rate: &OfficialModelRate,
    usage: &TokenUsage,
) -> Result<i64, String> {
    let rates = if rate
        .long_context_threshold
        .is_some_and(|threshold| usage.input_tokens > threshold)
    {
        rate.long.as_ref().unwrap_or(&rate.short)
    } else {
        &rate.short
    };
    let input = rates.input.ok_or("官方价格缺少输入价格。")?;
    let cached = usage.cached_input_tokens;
    let cache_write = usage.cache_write_input_tokens;
    let normal_input =
        usage
            .input_tokens
            .saturating_sub(cached)
            .saturating_sub(if rates.cache_write.is_some() {
                cache_write
            } else {
                0
            });
    let mut total = cost(normal_input, Some(input))?;
    total = total
        .checked_add(cost(cached, rates.cached_input)?)
        .ok_or("官方价格计算超出整数范围。")?;
    if rates.cache_write.is_some() {
        total = total
            .checked_add(cost(cache_write, rates.cache_write)?)
            .ok_or("官方价格计算超出整数范围。")?;
    }
    total = total
        .checked_add(cost(usage.output_tokens, rates.output)?)
        .ok_or("官方价格计算超出整数范围。")?;
    Ok(total)
}

fn cost(tokens: u64, price: Option<i64>) -> Result<i64, String> {
    if tokens == 0 {
        return Ok(0);
    }
    let price = price.ok_or("官方价格目录缺少必要价格。")?;
    if price < 0 {
        return Err("官方价格目录包含负价格。".into());
    }
    i64::try_from((tokens as i128) * (price as i128) / 1_000_000)
        .map_err(|_| "官方价格计算超出数据库范围。".into())
}

fn parse_optional_column(values: &[String], index: Option<usize>) -> Result<Option<i64>, String> {
    match index {
        Some(index) => parse_price(values.get(index)),
        None => Ok(None),
    }
}

fn parse_price(value: Option<&String>) -> Result<Option<i64>, String> {
    let Some(value) = value else { return Ok(None) };
    if is_dash(value) || value.eq_ignore_ascii_case("free") {
        return Ok(None);
    }
    let value = value.trim();
    let amount = value.strip_prefix('$').unwrap_or(value);
    if amount.starts_with(char::is_whitespace) {
        return Err("官方价格的美元符号与金额之间不能有空格。".into());
    }
    crate::pricing::parse_usd_microusd(amount)
        .map(Some)
        .map_err(|error| format!("官方价格无效：{error}"))
}

fn is_dash(value: &str) -> bool {
    matches!(value.trim(), "-" | "—" | "–" | "")
}

fn normalize_model(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    let value = value
        .split_once('(')
        .map(|(value, _)| value)
        .unwrap_or(&value);
    value
        .strip_prefix("openai/")
        .unwrap_or(value)
        .trim()
        .to_owned()
}

fn sha256(value: &[u8]) -> String {
    Sha256::digest(value)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{build_catalog, calculate, parse_markdown, resolve_model};
    use crate::usage_log::TokenUsage;

    const FIXTURE: &str = "# Pricing\n\n### Standard pricing data\n\n| Model | Short context input | Short context cached input | Short context cache writes | Short context output | Long context input | Long context cached input | Long context cache writes | Long context output |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n| gpt-live-test-2030 | $7.77 | $0.77 | $9.99 | $17.70 | $15.54 | $1.54 | $19.98 | $35.40 |\n| gpt-no-write | $1.00 | $0.10 | - | $2.00 | - | - | - | - |\n\n### Batch pricing data\n\n| Model | Short context input | Short context output |\n| --- | --- | --- |\n| should-not-match | $0.01 | $0.02 |";

    #[test]
    fn official_prices_preserve_markers_precision_and_checked_range() {
        let parse = |text: &str| super::parse_price(Some(&text.to_owned()));
        assert_eq!(super::parse_price(None).unwrap(), None);
        for marker in ["", "-", "—", "–", "Free", "FREE"] {
            assert_eq!(parse(marker).unwrap(), None);
        }
        for (text, micros) in [
            ("$0", 0),
            ("0.000001", 1),
            (" $1.234567 ", 1_234_567),
            ("$9223372036854.775807", i64::MAX),
        ] {
            assert_eq!(parse(text).unwrap(), Some(micros));
        }
        for text in [
            "$",
            "$$1",
            "$ 1",
            "$-1",
            "+1",
            "1e2",
            "$0.0000001",
            "$9223372036854.775808",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn parses_unknown_model_and_standard_table_only() {
        let catalog = build_catalog(FIXTURE, 123, None, None).unwrap();
        assert!(catalog.models.contains_key("gpt-live-test-2030"));
        assert!(!catalog.models.contains_key("should-not-match"));
    }

    #[test]
    fn adjacent_standard_tables_use_their_own_headers_and_default_cache_duration() {
        let document = "### Batch pricing data\n| Model | Input | Output |\n| --- | --- | --- |\n| ignored | $1 | $2 |\n\n### Standard pricing data\n| Model | Short context input | Short context output | Short context 30m write | Short context 12h write | Long context input | Long context 30m write |\n| --- | --- | --- | --- | --- | --- | --- |\n| wide | $2 | $10 | $2.50 | $5 | $4 | $5 |\n| Model | Input | Output | Cached input |\n| --- | --- | --- | --- |\n| compact | $1 | $4 | $0.10 |\n\n### Priority pricing data\n| Model | Input | Output |\n| --- | --- | --- |\n| compact | $3 | $8 |";
        let parsed = parse_markdown(document).unwrap();
        assert_eq!(parsed.models.len(), 2);
        assert_eq!(parsed.models["wide"].short.cache_write, Some(2_500_000));
        assert_eq!(parsed.models["wide"].short.cache_write_12h, Some(5_000_000));
        assert_eq!(
            parsed.models["wide"].long.as_ref().unwrap().cache_write,
            Some(5_000_000)
        );
        assert_eq!(parsed.models["compact"].short.input, Some(1_000_000));
        assert_eq!(parsed.models["compact"].short.cached_input, Some(100_000));
        assert!(parsed.models["compact"].long.is_none());
        let annotated = document.replace(
            "| Model | Input | Output | Cached input |",
            "| Model[2](#a) | Input | Output | Cached input |",
        );
        assert_eq!(parse_markdown(&annotated).unwrap().models, parsed.models);
    }

    #[test]
    fn rejects_duplicate_price_columns_after_normalizing_footnotes_and_aliases() {
        let doc = |left: &str, right: &str| {
            format!(
                "### Standard pricing data\n| Model | Input | Output | {left} | {right}[2](#note) |\n| --- | --- | --- | --- | --- |\n| example | $1 | $2 | $3 | $4 |"
            )
        };
        for (left, right) in [
            ("Notes", "Model"),
            ("Notes", "Input"),
            ("Notes", "Short context output"),
            ("Long context input", "long context input"),
            ("Cached input", "Short context cached input"),
            ("Short context cache writes", "Short context 30m write"),
        ] {
            assert!(
                parse_markdown(&doc(left, right)).is_err(),
                "{left}, {right}"
            );
        }
        let notes = doc("Notes", "Notes");
        assert_eq!(
            parse_markdown(&notes).unwrap().models["example"]
                .short
                .input,
            Some(1_000_000)
        );
    }

    #[test]
    fn calculates_dynamic_unknown_model_and_long_context() {
        let catalog = build_catalog(FIXTURE, 123, None, None).unwrap();
        let cost = calculate(
            &catalog,
            &TokenUsage {
                input_tokens: 272_001,
                cached_input_tokens: 1,
                cache_write_input_tokens: 1,
                output_tokens: 2,
                reasoning_output_tokens: 1,
                total_tokens: 272_003,
            },
            "gpt-live-test-2030",
        )
        .unwrap();
        assert_eq!(cost, 4_226_954);
        assert_eq!(
            resolve_model(&catalog, "gpt-live-test-2030-2026-01-01")
                .unwrap()
                .model,
            "gpt-live-test-2030"
        );
    }

    #[test]
    fn model_resolution_prefers_the_longest_matching_family() {
        let fixture = FIXTURE.replace(
            "| gpt-no-write |",
            "| gpt-live | $1.00 | $0.10 | - | $2.00 | - | - | - | - |\n| gpt-no-write |",
        );
        let catalog = build_catalog(&fixture, 123, None, None).unwrap();

        assert_eq!(
            resolve_model(&catalog, "gpt-live-test-2030-2026-01-01")
                .unwrap()
                .model,
            "gpt-live-test-2030"
        );
    }

    #[test]
    fn missing_cache_write_price_is_charged_as_input_once() {
        let catalog = build_catalog(FIXTURE, 123, None, None).unwrap();
        let cost = calculate(
            &catalog,
            &TokenUsage {
                input_tokens: 100,
                cached_input_tokens: 20,
                cache_write_input_tokens: 10,
                output_tokens: 10,
                reasoning_output_tokens: 0,
                total_tokens: 110,
            },
            "gpt-no-write",
        )
        .unwrap();
        assert_eq!(cost, 102);
    }

    #[test]
    fn formatted_headings_isolate_nonstandard_models_from_standard_prices() {
        let standard = "| Model | Input | Output |\n|---|---|---|\n| standard-only | $1 | $2 |";
        let other = standard.replace("standard-only", "other-only");
        for heading in [
            "#### **Priority pricing data**",
            "#### [Batch](#batch) pricing data",
            "#### `Flex` pricing",
            "#### **Fast** pricing *data* ####",
            "#### **Fast** pricing",
            "#### Batch: 50% off",
            "#### [Priority](#priority): expedited",
            "#### **Flex**—discounted",
            "#### Fast（preview）",
            "#### Ultrafast:preview",
            "#### Other pricing data:",
            "- note\n  #### Priority pricing data",
            "> #### **Priority pricing data**",
            "Priority pricing data\n---------------------",
        ] {
            let text = format!("### Standard pricing data\n{standard}\n\n{heading}\n\n{other}");
            let parsed = parse_markdown(&text).unwrap();
            assert_eq!(parsed.models.len(), 1, "{heading}");
            assert!(parsed.models.contains_key("standard-only"));
        }
        let text = format!(
            "> ### Standard pricing data\n\n{other}\n\n```md\n### Standard pricing data\n{other}\n```\n\n### **Standard** pricing data\n\n```md\n#### Priority pricing data\n```\n\n#### *More models*\n{standard}"
        );
        let parsed = parse_markdown(&text).unwrap();
        assert_eq!(parsed.models.len(), 1);
        assert!(parsed.models.contains_key("standard-only"));
    }

    #[test]
    fn formatted_headers_do_not_silently_drop_optional_prices() {
        let formatted = FIXTURE
            .replace("Long context input", "<b>Long context input</b>")
            .replace(
                "Short context cache writes",
                "<em>Short context cache writes</em>",
            );
        assert_eq!(
            parse_markdown(&formatted).unwrap().models,
            parse_markdown(FIXTURE).unwrap().models
        );
    }

    #[test]
    fn markdown_notes_cannot_append_digits_to_a_price() {
        let linked = FIXTURE
            .replace("gpt-live-test-2030", "[gpt-live-test-2030](#model)")
            .replace("$7.77", "[**$7.77**](#rate)");
        assert_eq!(
            parse_markdown(&linked).unwrap().models,
            parse_markdown(FIXTURE).unwrap().models
        );
        for amount in [
            "$1[2](#note)",
            "[$1](#rate)2",
            "$1![2](note.png)",
            "$1`2`",
            "$1**2**",
        ] {
            assert!(
                parse_markdown(&FIXTURE.replace("$7.77", amount)).is_err(),
                "{amount}"
            );
        }
    }

    #[test]
    fn numeric_header_footnotes_keep_long_context_and_cache_prices() {
        let expected = parse_markdown(FIXTURE).unwrap().models;
        for header in [
            "Long context input",
            "Short context cached input",
            "Short context cache writes",
            "Long context cached input",
            "Long context cache writes",
        ] {
            for note in [
                "<sup>2</sup>",
                "[2](#note)",
                "<sup>[2](#note)</sup>",
                "[1](#a)[2](#b)",
                "<sup class=\"note\">2</sup>",
                "<SUP id='one'>1</SUP> [2](#b)",
            ] {
                assert_eq!(
                    parse_markdown(&FIXTURE.replace(header, &format!("{header}{note}")))
                        .unwrap()
                        .models,
                    expected,
                    "{header}{note}"
                );
            }
        }
        let linked = FIXTURE.replace(
            "Long context input",
            "[**Long context input**](#long)[1](#a)[2](#b)",
        );
        assert_eq!(parse_markdown(&linked).unwrap().models, expected);
    }

    #[test]
    fn unconfirmed_optional_header_suffixes_cannot_hide_an_existing_rate() {
        for header in ["Long context input", "Short context cache writes"] {
            for suffix in ["2", "[1](#a)2", "<sup>2</sup>3", "<sup>2", "[see](#note)"] {
                assert!(
                    parse_markdown(&FIXTURE.replace(header, &format!("{header}{suffix}"))).is_err(),
                    "{header}{suffix}"
                );
            }
        }
    }

    #[test]
    fn model_links_must_cover_the_name_and_notes_columns_remain_optional() {
        let document = "### Standard pricing data\n| Model | Input | Output | Notes<sup>other</sup> |\n| --- | --- | --- | --- |\n| gpt-5 | $7 | $9 | note |\n| gpt-5-mini | $1 | $2 | [1](#a)[2](#b) |";
        let expected = parse_markdown(document).unwrap().models;
        assert_eq!(expected["gpt-5-mini"].short.input, Some(1_000_000));
        for name in ["[gpt-5-mini](#model)", "gpt-5-**mini**", "`gpt-5`-mini"] {
            let styled = document.replace("gpt-5-mini", name);
            assert_eq!(parse_markdown(&styled).unwrap().models, expected);
        }
        for name in [
            "gpt-5-mini[2](#note)",
            "[gpt-5-mini](#model)2",
            "gpt-5-mini![2](pic.png)",
        ] {
            assert!(parse_markdown(&document.replace("gpt-5-mini", name)).is_err());
        }
    }

    #[test]
    fn rejects_html_in_rates_without_mixing_footnotes_into_amounts() {
        let document = "### Standard pricing data\n#### Fasteners\n| Model | Input | Output | Notes |\n| --- | --- | --- | --- |\n| a | **$1** | $2 | note<sup>3</sup> |\n\n#### Batch: 50% off\n| Model | Input | Output |\n| --- | --- | --- |\n| b | $1<sup>2</sup> | $2 |";
        for amount in ["$1<sup>2</sup>", "$1<br>2", "$1<!-- note -->2"] {
            assert!(
                parse_markdown(&document.replace("**$1**", amount)).is_err(),
                "{amount}"
            );
        }
        let parsed = parse_markdown(document).unwrap();
        assert_eq!(parsed.models.len(), 1);
        assert_eq!(parsed.models["a"].short.input, Some(1_000_000));
        assert!(parse_markdown(&document.replace("| a |", "| a<sup>2</sup> |")).is_err());
        for column in ["$0.77", "$9.99", "$15.54", "$35.40"] {
            assert!(parse_markdown(&FIXTURE.replace(column, "$1<sup>2</sup>")).is_err());
        }
    }

    #[test]
    fn standard_subheadings_keep_the_next_table_but_never_cross_pricing_modes() {
        let document = "### Standard pricing data\n| Model | Input | Output |\n|---|---|---|\n| a | $1 | $2 |\n\n#### More models\n| Model | Input | Output |\n|---|---|---|\n| b | $3 | $4 |\n\n#### Batch pricing data\n| Model | Input | Output |\n|---|---|---|\n| b | $20 | $30 |";
        let parsed = parse_markdown(document).unwrap();
        assert_eq!(parsed.models.len(), 2);
        assert_eq!(parsed.models["b"].short.input, Some(3_000_000));
        for title in [
            "Batch pricing data ####",
            "Priority",
            "Batch",
            "Flex pricing",
        ] {
            let other = document.replace("Batch pricing data", title);
            assert_eq!(parse_markdown(&other).unwrap().models, parsed.models);
        }
        for broken in [
            "Model | New input | Output",
            "Model | Input | New output",
            "Name | Input | Output",
        ] {
            let bad = document.replace(
                "More models\n| Model | Input | Output",
                &format!("More models\n| {broken}"),
            );
            assert!(parse_markdown(&bad).is_err());
        }
        for row in [
            "| | $3 | $4 |",
            "| b | $3 |",
            "| b | $3 | $99 | $4 |",
            "| a | $3 | $4 |",
        ] {
            assert!(parse_markdown(&document.replace("| b | $3 | $4 |", row)).is_err());
        }
    }

    #[test]
    fn rejects_missing_standard_table() {
        assert!(
            parse_markdown(
                "# Pricing\n\n| Model | Input | Output |\n| --- | --- | --- |\n| x | $1 | $2 |"
            )
            .is_err()
        );
    }
}
