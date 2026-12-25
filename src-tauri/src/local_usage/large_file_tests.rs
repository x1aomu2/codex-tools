use super::{
    UsageLedger,
    tests::{cumulative_snapshot, query, rollout_prefix, write_rollout},
};
use std::{fs, io::Write};

#[test]
fn oversized_history_is_distinguished_from_possible_usage() {
    for (prefix, ignored) in [
        (
            r#"{"timestamp":"2026-08-01T10:00:00Z","type":"compacted","payload":{"replacement_history":[{"type":"token_count"}"#,
            true,
        ),
        (
            r#"{ "type": "response_item", "payload": {"type":"message""#,
            true,
        ),
        (
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"type":"compacted""#,
            false,
        ),
        (r#"{"payload":{"type":"response_item","payload":{}"#, false),
        (
            r#"{"type":"turn_context","payload":{"type":"response_item""#,
            false,
        ),
    ] {
        assert_eq!(
            super::oversized_non_usage_record(prefix.as_bytes()),
            ignored
        );
    }
}

#[test]
fn legacy_cursor_hashes_the_checked_prefix_and_excludes_duplicate_snapshots() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
    let start = 1_785_578_400_000;
    ledger.refresh(&home, start).unwrap();
    let first = cumulative_snapshot("2026-08-01T10:00:01Z", 100, 8, 1);
    let path = write_rollout(&home, &format!("{}{first}", rollout_prefix()));
    ledger.refresh(&home, start + 1000).unwrap();
    let db = ledger.open_connection().unwrap();
    db.execute("UPDATE usage_cursors SET prefix_sha256=NULL", [])
        .unwrap();
    for n in 2..=3 {
        let next = cumulative_snapshot("2026-08-01T10:00:02Z", 100, 8, n);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        write!(file, "{next}{next}").unwrap();
        let result = ledger.refresh(&home, start + n as i64 * 1000).unwrap();
        assert!(result.warnings.is_empty());
        assert_eq!(result.events_added, 1);
        assert_eq!(query(&ledger).totals.tokens.total_tokens, 108 * n);
    }
}

#[test]
fn bounded_warnings_do_not_hide_later_usage() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    let ledger = UsageLedger::open(&temp.path().join("app")).unwrap();
    let start = 1_785_578_400_000;
    ledger.refresh(&home, start).unwrap();
    let bad_count = super::MAX_WARNINGS_PER_ROLLOUT + 10;
    let bad = "invalid\n".repeat(bad_count);
    let event = cumulative_snapshot("2026-08-01T10:00:01Z", 100, 8, 1);
    write_rollout(&home, &format!("{}{bad}{event}", rollout_prefix()));
    let result = ledger.refresh(&home, start + 1000).unwrap();
    assert_eq!(result.warnings.len(), super::MAX_WARNINGS_PER_ROLLOUT);
    assert_eq!(result.events_skipped, bad_count);
    assert!(result.warnings.last().unwrap().message.contains("11"));
    assert_eq!(result.events_added, 1);
    assert_eq!(query(&ledger).totals.tokens.total_tokens, 108);
}

#[test]
fn large_rollout_resumes_after_an_image_and_matches_a_first_scan() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex");
    let app = temp.path().join("app");
    let ledger = UsageLedger::open(&app).unwrap();
    let fresh = UsageLedger::open(&temp.path().join("fresh")).unwrap();
    let start = 1_785_578_400_000;
    // Both ledgers must start collecting before the log exists.
    ledger.refresh(&home, start).unwrap();
    fresh.refresh(&home, start).unwrap();

    let first = cumulative_snapshot("2026-08-01T10:00:01Z", 100, 8, 1);
    let path = write_rollout(&home, &format!("{}{first}", rollout_prefix()));
    assert_eq!(ledger.refresh(&home, start + 1000).unwrap().events_added, 1);
    drop(ledger);

    {
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        // Stream a valid JSON record past the old limit without a 256 MiB allocation.
        file.write_all(
            br#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,"#,
        )
        .unwrap();
        let chunk = vec![b'A'; 1024 * 1024];
        for _ in 0..256 {
            file.write_all(&chunk).unwrap();
        }
        file.write_all(b"\"}]}}\n").unwrap();
        // The duplicate snapshot must use the baseline saved before the image.
        file.write_all(first.as_bytes()).unwrap();
        file.write_all(cumulative_snapshot("2026-08-01T10:00:02Z", 100, 8, 2).as_bytes())
            .unwrap();
    }

    let resumed = UsageLedger::open(&app).unwrap();
    for (ledger, expected_added) in [(&resumed, 1), (&fresh, 2)] {
        let result = ledger.refresh(&home, start + 2000).unwrap();
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert_eq!(result.events_added, expected_added);
        let totals = query(ledger).totals;
        assert_eq!(totals.requests, 2);
        assert_eq!(totals.tokens.total_tokens, 216);

        let again = ledger.refresh(&home, start + 3000).unwrap();
        assert!(again.warnings.is_empty(), "{:?}", again.warnings);
        assert_eq!(again.files_opened, 0);
        assert_eq!(again.events_added, 0);
        assert_eq!(query(ledger).totals.tokens.total_tokens, 216);
    }
}
