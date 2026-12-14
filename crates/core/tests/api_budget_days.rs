//! Tests for the multi-day token ledger (`crates/core/src/api_budget.rs`, section E).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use manga_lens_core::api_budget::{Budget, BudgetError, Day, FILE, MAX_HOLDS, Usage};
use serde_json::Value;

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    #[expect(clippy::unwrap_used, reason = "test helper: creating a unique tempdir under std::env::temp_dir")]
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("manga-lens-{prefix}-{pid}-{nanos}-{id}"));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ignored = fs::remove_dir_all(&self.path);
    }
}

#[expect(clippy::unwrap_used, reason = "test helper: valid literal calendar dates")]
fn day(year: u16, month: u8, day: u8) -> Day {
    Day::new(year, month, day).unwrap()
}

#[test]
fn day_prev_handles_month_year_leap_and_min_boundaries() {
    assert_eq!(day(2026, 3, 1).prev(), day(2026, 2, 28));
    assert_eq!(day(2028, 3, 1).prev(), day(2028, 2, 29));
    assert_eq!(day(2028, 2, 29).prev(), day(2028, 2, 28));
    assert_eq!(day(2027, 1, 1).prev(), day(2026, 12, 31));
    assert_eq!(day(0, 1, 1).prev(), day(0, 1, 1));
}

#[test]
fn forward_jump_then_back_counts_future_spend_and_enforces_cap() {
    let dir = TempDir::new("budget-forward-back");
    let d9 = day(2026, 12, 9);
    let d10 = day(2026, 12, 10);
    let budget = Budget::load(dir.path(), d9);

    budget.reserve(30, Some(100), d9).unwrap().settle(Some(30)).unwrap();
    budget.reserve(40, Some(100), d10).unwrap().settle(Some(40)).unwrap();

    assert_eq!(budget.usage(d9), Usage { used: 70, held: 0, estimated: false });
    assert!(matches!(budget.reserve(11, Some(80), d9), Err(BudgetError::Cap { cap: 80 })));

    let ok = budget.reserve(10, Some(80), d9).unwrap();
    assert_eq!(budget.usage(d9), Usage { used: 70, held: 10, estimated: false });
    ok.settle(Some(10)).unwrap();
    assert_eq!(budget.usage(d9), Usage { used: 80, held: 0, estimated: false });
}

#[test]
fn genuine_midnight_does_not_count_yesterday() {
    let dir = TempDir::new("budget-midnight");
    let d9 = day(2026, 12, 9);
    let d10 = day(2026, 12, 10);
    let budget = Budget::load(dir.path(), d9);

    budget.reserve(30, Some(100), d9).unwrap().settle(Some(30)).unwrap();
    assert_eq!(budget.usage(d10), Usage { used: 0, held: 0, estimated: false });

    budget.reserve(15, Some(100), d10).unwrap().settle(Some(15)).unwrap();
    assert_eq!(budget.usage(d10), Usage { used: 15, held: 0, estimated: false });
}

#[test]
fn clock_back_one_and_two_days_keeps_counts_three_days_drops_far_bucket() {
    let dir = TempDir::new("budget-clock-back");
    let d7 = day(2026, 12, 7);
    let d8 = day(2026, 12, 8);
    let d9 = day(2026, 12, 9);
    let d10 = day(2026, 12, 10);
    let budget = Budget::load(dir.path(), d10);

    budget.reserve(20, Some(100), d10).unwrap().settle(Some(20)).unwrap();

    // 1 and 2 days back keep d10 in [T, T+2].
    assert_eq!(budget.usage(d9), Usage { used: 20, held: 0, estimated: false });
    assert_eq!(budget.usage(d8), Usage { used: 20, held: 0, estimated: false });
    let reloaded_2_back = Budget::load(dir.path(), d8);
    assert_eq!(reloaded_2_back.usage(d8), Usage { used: 20, held: 0, estimated: false });

    // 3 days back: d10 is outside [d7-2, d7+2] = [d5, d9], so it is dropped.
    assert_eq!(reloaded_2_back.usage(d7), Usage { used: 0, held: 0, estimated: false });
    reloaded_2_back.reserve(5, Some(100), d7).unwrap().settle(Some(5)).unwrap();
    assert_eq!(reloaded_2_back.usage(d7), Usage { used: 5, held: 0, estimated: false });
    assert_eq!(reloaded_2_back.usage(d10), Usage { used: 0, held: 0, estimated: false });

    let reloaded_fresh = Budget::load(dir.path(), d10);
    assert_eq!(reloaded_fresh.usage(d10), Usage { used: 0, held: 0, estimated: false });
}

#[test]
fn midnight_race_holds_on_yesterday_and_counts_both_for_yesterday() {
    let dir = TempDir::new("budget-midnight-race");
    let d1 = day(2026, 12, 1);
    let d2 = day(2026, 12, 2);
    let budget = Budget::load(dir.path(), d2);

    budget.reserve(30, Some(100), d2).unwrap().settle(Some(30)).unwrap();

    let late_hold = budget.reserve(10, Some(100), d1).unwrap();
    assert_eq!(budget.usage(d1), Usage { used: 30, held: 10, estimated: false });
    assert_eq!(budget.usage(d2), Usage { used: 30, held: 0, estimated: false });

    late_hold.settle(Some(8)).unwrap();
    assert_eq!(budget.usage(d1), Usage { used: 38, held: 0, estimated: false });
    assert_eq!(budget.usage(d2), Usage { used: 30, held: 0, estimated: false });

    let reloaded = Budget::load(dir.path(), d1);
    assert_eq!(reloaded.usage(d1), Usage { used: 38, held: 0, estimated: false });
    assert_eq!(reloaded.usage(d2), Usage { used: 30, held: 0, estimated: false });
}

#[test]
fn holds_per_day_survive_reload_and_fold_into_their_own_day() {
    let dir = TempDir::new("budget-holds-reload");
    let d1 = day(2026, 12, 1);
    let d2 = day(2026, 12, 2);
    let budget = Budget::load(dir.path(), d1);

    let hold_d1 = budget.reserve(15, Some(100), d1).unwrap();
    let hold_d2 = budget.reserve(25, Some(100), d2).unwrap();
    #[expect(clippy::mem_forget, reason = "simulate crash before Hold::drop runs")]
    std::mem::forget(hold_d1);
    #[expect(clippy::mem_forget, reason = "simulate crash before Hold::drop runs")]
    std::mem::forget(hold_d2);

    let reloaded = Budget::load(dir.path(), d1);
    assert_eq!(reloaded.usage(d1), Usage { used: 40, held: 0, estimated: true });
    assert_eq!(reloaded.usage(d2), Usage { used: 25, held: 0, estimated: true });
}

#[test]
fn failed_reserve_leaves_usage_and_file_unchanged() {
    let dir = TempDir::new("budget-failed-reserve");
    let d1 = day(2026, 12, 1);
    let d2 = day(2026, 12, 2);
    let budget = Budget::load(dir.path(), d1);

    budget.reserve(50, Some(100), d1).unwrap().settle(Some(50)).unwrap();
    let ledger_path = dir.path().join(FILE);
    let before_cap = fs::read(&ledger_path).unwrap();

    assert!(matches!(budget.reserve(60, Some(100), d1), Err(BudgetError::Cap { cap: 100 })));
    assert_eq!(budget.usage(d1), Usage { used: 50, held: 0, estimated: false });
    assert_eq!(fs::read(&ledger_path).unwrap(), before_cap);

    let mut holds = Vec::with_capacity(MAX_HOLDS);
    for i in 0..MAX_HOLDS {
        let target_day = if i % 2 == 0 { d1 } else { d2 };
        holds.push(budget.reserve(1, None, target_day).unwrap());
    }
    let before_busy = fs::read(&ledger_path).unwrap();
    let usage_before_busy = budget.usage(d1);

    assert!(matches!(budget.reserve(1, None, d1), Err(BudgetError::Busy)));
    assert_eq!(budget.usage(d1), usage_before_busy);
    assert_eq!(fs::read(&ledger_path).unwrap(), before_busy);

    for hold in holds {
        hold.settle(Some(1)).unwrap();
    }
}

#[test]
fn write_failure_on_reserve_leaves_usage_unchanged() {
    // Sub-case 1: ledger path itself becomes a directory so atomic rename onto it fails.
    let dir = TempDir::new("budget-write-fail-dir");
    let d1 = day(2026, 12, 1);
    let budget = Budget::load(dir.path(), d1);
    fs::create_dir(dir.path().join(FILE)).unwrap();

    let err = budget.reserve(10, Some(100), d1).unwrap_err();
    assert!(matches!(err, BudgetError::Io(_)), "expected Io, got {err:?}");
    assert_eq!(budget.usage(d1), Usage { used: 0, held: 0, estimated: false });

    // Sub-case 2: ancestor of runtime directory is a regular file.
    let parent = TempDir::new("budget-write-fail-ancestor");
    let blocker = parent.path().join("blocker");
    fs::write(&blocker, b"not a directory").unwrap();
    let runtime = blocker.join("runtime");
    let blocked_budget = Budget::load(&runtime, d1);

    let err2 = blocked_budget.reserve(10, Some(100), d1).unwrap_err();
    assert!(matches!(err2, BudgetError::Io(_)), "expected Io, got {err2:?}");
    assert_eq!(blocked_budget.usage(d1), Usage { used: 0, held: 0, estimated: false });
}

#[test]
fn unreadable_file_fails_closed_for_window_and_recovers_outside() {
    let dir = TempDir::new("budget-unreadable");
    let d7 = day(2026, 12, 7);
    let d8 = day(2026, 12, 8);
    let d9 = day(2026, 12, 9);
    let d10 = day(2026, 12, 10);
    let d11 = day(2026, 12, 11);

    fs::write(dir.path().join(FILE), b"corrupt json").unwrap();
    let budget = Budget::load(dir.path(), d10);

    assert_eq!(budget.usage(d10), Usage { used: u64::MAX, held: 0, estimated: true });
    assert!(matches!(budget.reserve(1, Some(100), d10), Err(BudgetError::Unreadable)));
    assert!(matches!(budget.reserve(1, Some(100), d9), Err(BudgetError::Unreadable)));
    assert!(matches!(budget.reserve(1, Some(100), d8), Err(BudgetError::Unreadable)));
    assert_eq!(budget.usage(d8), Usage { used: u64::MAX, held: 0, estimated: true });

    // Genuine later day (U < d11) starts fresh.
    let hold_d11 = budget.reserve(5, Some(100), d11).unwrap();
    hold_d11.settle(Some(5)).unwrap();
    assert_eq!(budget.usage(d11), Usage { used: 5, held: 0, estimated: false });

    // Reloading corrupt file on d10 and jumping 3 days back (U > d7 + 2) also drops the flag.
    fs::write(dir.path().join(FILE), b"corrupt json").unwrap();
    let budget2 = Budget::load(dir.path(), d10);
    assert!(matches!(budget2.reserve(1, Some(100), d8), Err(BudgetError::Unreadable)));
    let hold_d7 = budget2.reserve(4, Some(100), d7).unwrap();
    hold_d7.settle(Some(4)).unwrap();
    assert_eq!(budget2.usage(d7), Usage { used: 4, held: 0, estimated: false });
}

#[test]
fn file_validation_accepts_valid_others_and_rejects_duplicates_or_unknown_fields() {
    let d10 = day(2026, 12, 10);
    let d11 = day(2026, 12, 11);

    // Valid multi-day file.
    let valid_dir = TempDir::new("budget-valid-others");
    fs::write(
        valid_dir.path().join(FILE),
        br#"{"day":"2026-12-10","used":5,"estimated":false,"holds":[],"others":[{"day":"2026-12-11","used":3,"estimated":false}]}"#,
    )
    .unwrap();
    let valid = Budget::load(valid_dir.path(), d10);
    assert_eq!(valid.usage(d10), Usage { used: 8, held: 0, estimated: false });
    assert_eq!(valid.usage(d11), Usage { used: 3, held: 0, estimated: false });

    let invalid_payloads: &[&[u8]] = &[
        // Duplicate day between main and others.
        br#"{"day":"2026-12-10","used":5,"estimated":false,"holds":[],"others":[{"day":"2026-12-10","used":3,"estimated":false}]}"#,
        // Duplicate day inside others.
        br#"{"day":"2026-12-10","used":5,"estimated":false,"holds":[],"others":[{"day":"2026-12-11","used":3,"estimated":false},{"day":"2026-12-11","used":1,"estimated":false}]}"#,
        // Duplicate hold id across main and others.
        br#"{"day":"2026-12-10","used":0,"estimated":false,"holds":[{"id":"dup","tokens":1}],"others":[{"day":"2026-12-11","used":0,"estimated":false,"holds":[{"id":"dup","tokens":2}]}]}"#,
        // Unknown field inside an others entry.
        br#"{"day":"2026-12-10","used":5,"estimated":false,"holds":[],"others":[{"day":"2026-12-11","used":3,"estimated":false,"extra":1}]}"#,
        // Unknown field inside an others hold.
        br#"{"day":"2026-12-10","used":5,"estimated":false,"holds":[],"others":[{"day":"2026-12-11","used":3,"estimated":false,"holds":[{"id":"h1","tokens":1,"extra":1}]}]}"#,
        // Duplicate day outside the kept window still fails closed before windowing.
        br#"{"day":"2026-12-10","used":5,"estimated":false,"holds":[],"others":[{"day":"2026-12-01","used":1,"estimated":false},{"day":"2026-12-01","used":2,"estimated":false}]}"#,
    ];

    for (index, payload) in invalid_payloads.iter().enumerate() {
        let dir = TempDir::new("budget-invalid-others");
        fs::write(dir.path().join(FILE), payload).unwrap();
        let budget = Budget::load(dir.path(), d10);
        assert_eq!(
            budget.usage(d10),
            Usage { used: u64::MAX, held: 0, estimated: true },
            "case {index} must fail closed"
        );
        assert!(
            matches!(budget.reserve(1, Some(100), d10), Err(BudgetError::Unreadable)),
            "case {index} reserve must return Unreadable"
        );
    }
}

#[test]
fn backward_compatibility_omits_others_for_single_day_and_loads_old_format() {
    let dir = TempDir::new("budget-compat");
    let d10 = day(2026, 12, 10);

    // Old-format file loads as before.
    fs::write(
        dir.path().join(FILE),
        br#"{"day":"2026-12-10","used":12,"estimated":false,"holds":[]}"#,
    )
    .unwrap();
    let budget = Budget::load(dir.path(), d10);
    assert_eq!(budget.usage(d10), Usage { used: 12, held: 0, estimated: false });

    // Writing a single day omits the "others" key.
    budget.reserve(8, Some(100), d10).unwrap().settle(Some(8)).unwrap();
    let raw = fs::read(dir.path().join(FILE)).unwrap();
    let parsed: Value = serde_json::from_slice(&raw).unwrap();
    assert!(parsed.get("others").is_none(), "single-day ledger must not write \"others\": {parsed}");
    assert_eq!(parsed["used"], 20);
}

#[test]
fn live_holds_do_not_set_estimated_unless_a_bucket_is_estimated() {
    let dir = TempDir::new("budget-live-holds");
    let d10 = day(2026, 12, 10);
    let d11 = day(2026, 12, 11);
    let budget = Budget::load(dir.path(), d10);

    let h1 = budget.reserve(20, Some(200), d10).unwrap();
    assert_eq!(budget.usage(d10), Usage { used: 0, held: 20, estimated: false });

    let mut h2 = budget.reserve(10, Some(200), d11).unwrap();
    assert_eq!(budget.usage(d10), Usage { used: 0, held: 30, estimated: false });

    h2.mark_unsent();
    drop(h2);
    assert_eq!(budget.usage(d10), Usage { used: 0, held: 20, estimated: false });

    h1.settle(None).unwrap();
    assert_eq!(budget.usage(d10), Usage { used: 20, held: 0, estimated: true });
}

#[test]
fn checked_sums_across_counted_days_return_cap_not_overflow() {
    let dir = TempDir::new("budget-checked-sums");
    let d10 = day(2026, 12, 10);
    let d11 = day(2026, 12, 11);

    let near_max = u64::MAX - 5;
    let json = format!(
        r#"{{"day":"2026-12-10","used":{near_max},"estimated":false,"holds":[],"others":[{{"day":"2026-12-11","used":10,"estimated":false}}]}}"#
    );
    fs::write(dir.path().join(FILE), json.as_bytes()).unwrap();

    let budget = Budget::load(dir.path(), d10);
    let err = budget.reserve(1, Some(u64::MAX), d10).unwrap_err();
    assert!(matches!(err, BudgetError::Cap { cap: u64::MAX }), "expected Cap, got {err:?}");
    assert_eq!(budget.usage(d11), Usage { used: 10, held: 0, estimated: false });
}

#[test]
fn settle_after_a_failed_write_does_not_write_the_file() {
    let dir = TempDir::new("budget-settle-after-failed-write");
    let d10 = day(2026, 12, 10);
    let budget = Budget::load(dir.path(), d10);

    let h1 = budget.reserve(10, Some(1000), d10).unwrap();
    let h2 = budget.reserve(20, Some(1000), d10).unwrap();

    let ledger_path = dir.path().join(FILE);
    fs::remove_file(&ledger_path).unwrap();
    fs::create_dir(&ledger_path).unwrap();

    let err = h1.settle(Some(10)).unwrap_err();
    assert!(matches!(err, BudgetError::Io(_)), "expected Io, got {err:?}");
    assert!(matches!(budget.reserve(1, Some(1000), d10), Err(BudgetError::Unreadable)));

    fs::remove_dir(&ledger_path).unwrap();
    fs::write(&ledger_path, b"sentinel").unwrap();

    h2.settle(Some(20)).unwrap();
    assert_eq!(fs::read(&ledger_path).unwrap(), b"sentinel");
    assert_eq!(budget.usage(d10), Usage { used: u64::MAX, held: 0, estimated: true });
}

#[test]
fn unreadable_mark_survives_later_day_and_blocks_on_clock_back() {
    let dir = TempDir::new("budget-unreadable-survives-later-day");
    let d10 = day(2026, 12, 10);
    let d11 = day(2026, 12, 11);

    fs::write(dir.path().join(FILE), b"corrupt json").unwrap();
    let budget = Budget::load(dir.path(), d10);

    // Dec 10 does not count against Dec 11, so reserving on Dec 11 succeeds.
    let hold_d11 = budget.reserve(5, Some(100), d11).unwrap();
    hold_d11.settle(Some(5)).unwrap();
    assert_eq!(budget.usage(d11), Usage { used: 5, held: 0, estimated: false });

    // Clock moved back to Dec 10: U = Dec 10 is still in [Dec 10 - 2, Dec 10 + 2],
    // so the unreadable mark must still be present and block Dec 10.
    assert!(matches!(budget.reserve(1, Some(100), d10), Err(BudgetError::Unreadable)));
    assert_eq!(budget.usage(d10), Usage { used: u64::MAX, held: 0, estimated: true });
}
