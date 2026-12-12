//! Every Claude Code account managed by claude-swap (`cswap`), not only the
//! signed-in one. Agent Burn reads `cswap list --json`, which serves cswap's
//! own cached readings of the OAuth usage endpoint, so listing the accounts
//! adds no request to that rate-limited endpoint.

use std::{
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};

use super::limits::{ClaudeUsageLimits, UsageWindow, parse_reset_time};
use crate::{TimestampMs, home};

const LIST_TIMEOUT_SECONDS: u64 = 10;

/// Managed accounts for `summary --value --json`, omitted when offline, when
/// cswap is not installed, or when it manages fewer than two accounts. `live`
/// is Agent Burn's own reading of the signed-in account; it stands in for the
/// active row when cswap has no current reading of it.
pub(crate) fn load_accounts(offline: bool, live: Option<&ClaudeUsageLimits>) -> Option<Value> {
    if offline {
        return None;
    }
    let body = run_cswap_list()?;
    let accounts = parse_accounts(&body, live, crate::utc_now())?;
    (accounts.len() > 1).then_some(Value::Array(accounts))
}

fn cswap_path() -> Option<PathBuf> {
    // The app starts the CLI with launchd's short PATH, so look in uv's tool
    // directory before searching PATH.
    let local = home::home_dir().map(|home| home.join(".local/bin/cswap"));
    let on_path = std::env::var_os("PATH").into_iter().flat_map(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join("cswap"))
            .collect::<Vec<_>>()
    });
    local.into_iter().chain(on_path).find(|path| path.is_file())
}

fn run_cswap_list() -> Option<String> {
    let mut child = Command::new(cswap_path()?)
        .args(["list", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut body = String::new();
        let _ = sender.send(stdout.read_to_string(&mut body).map(|_| body));
    });
    let Ok(Ok(body)) = receiver.recv_timeout(Duration::from_secs(LIST_TIMEOUT_SECONDS)) else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    child.wait().ok()?.success().then_some(body)
}

fn parse_accounts(
    body: &str,
    live: Option<&ClaudeUsageLimits>,
    now: TimestampMs,
) -> Option<Vec<Value>> {
    let value = serde_json::from_str::<Value>(body).ok()?;
    let accounts = value.get("accounts")?.as_array()?;
    Some(
        accounts
            .iter()
            .filter_map(|account| account_json(account, live, now))
            .collect(),
    )
}

fn account_json(
    account: &Value,
    live: Option<&ClaudeUsageLimits>,
    now: TimestampMs,
) -> Option<Value> {
    let email = account.get("email")?.as_str()?;
    let active = account.get("active").and_then(Value::as_bool) == Some(true);
    let current = account.get("usage").filter(|usage| !usage.is_null());
    let mut row = json!({
        "number": account.get("number").and_then(Value::as_u64),
        "email": email,
        "alias": account.get("alias").and_then(Value::as_str),
        "active": active,
        "error": account.get("usageError").and_then(Value::as_str),
    });
    let meters = match (current, live.filter(|_| active)) {
        (Some(usage), _) => cswap_meters(usage, timestamp(account, "usageFetchedAt"), false, now),
        (None, Some(live)) => live_meters(live),
        (None, None) => match account
            .get("lastGoodUsage")
            .filter(|usage| !usage.is_null())
        {
            Some(usage) => cswap_meters(usage, timestamp(account, "lastGoodFetchedAt"), true, now),
            None => json!({ "scoped": [], "stale": true }),
        },
    };
    if let (Some(row), Value::Object(meters)) = (row.as_object_mut(), meters) {
        row.extend(meters);
    }
    Some(row)
}

fn cswap_meters(
    usage: &Value,
    fetched_at: Option<TimestampMs>,
    stale: bool,
    now: TimestampMs,
) -> Value {
    let five_hour = cswap_window(usage.get("fiveHour"), now);
    let seven_day = cswap_window(usage.get("sevenDay"), now);
    let spend = usage.get("spend").filter(|spend| !spend.is_null());
    json!({
        "sessionUsedPercent": five_hour.map(|window| window.utilization),
        "sessionResetsAtMs": reset_ms(five_hour),
        "weeklyUsedPercent": seven_day.map(|window| window.utilization),
        "weeklyResetsAtMs": reset_ms(seven_day),
        "scoped": usage
            .get("scoped")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| {
                        let window = cswap_window(Some(entry), now)?;
                        Some(json!({
                            "name": entry.get("name")?.as_str()?,
                            "usedPercent": window.utilization,
                            "resetsAtMs": reset_ms(Some(window)),
                        }))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        "spendUsed": spend.and_then(|spend| spend.get("used")).and_then(Value::as_f64),
        "spendLimit": spend.and_then(|spend| spend.get("limit")).and_then(Value::as_f64),
        "spendUsedPercent": spend.and_then(|spend| spend.get("pct")).and_then(Value::as_f64),
        "spendCurrency": spend.and_then(|spend| spend.get("currency")).and_then(Value::as_str),
        "fetchedAtMs": fetched_at.map(TimestampMs::as_millis),
        "stale": stale,
    })
}

fn live_meters(live: &ClaudeUsageLimits) -> Value {
    json!({
        "sessionUsedPercent": live.five_hour.map(|window| window.utilization),
        "sessionResetsAtMs": reset_ms(live.five_hour),
        "weeklyUsedPercent": live.seven_day.map(|window| window.utilization),
        "weeklyResetsAtMs": reset_ms(live.seven_day),
        "scoped": live
            .scoped
            .iter()
            .map(|window| json!({
                "name": window.name,
                "usedPercent": window.utilization,
                "resetsAtMs": window.resets_at.map(TimestampMs::as_millis),
            }))
            .collect::<Vec<_>>(),
        "spendUsed": live.extra_usage.and_then(|extra| extra.used_usd),
        "spendLimit": live.extra_usage.and_then(|extra| extra.limit_usd),
        "spendUsedPercent": live.extra_usage.and_then(|extra| extra.used_percent),
        "spendCurrency": None::<&str>,
        "fetchedAtMs": crate::utc_now().as_millis(),
        "stale": false,
    })
}

/// A window whose reset time has passed says nothing about the current one,
/// so an old reading of it is dropped rather than shown as current.
fn cswap_window(value: Option<&Value>, now: TimestampMs) -> Option<UsageWindow> {
    let window = value.filter(|window| !window.is_null())?;
    let resets_at = window
        .get("resetsAt")
        .and_then(Value::as_str)
        .and_then(parse_reset_time);
    if resets_at.is_some_and(|reset| reset <= now) {
        return None;
    }
    Some(UsageWindow {
        utilization: window
            .get("pct")?
            .as_f64()
            .filter(|percent| percent.is_finite())?
            .clamp(0.0, 100.0),
        resets_at,
    })
}

fn reset_ms(window: Option<UsageWindow>) -> Option<i64> {
    window
        .and_then(|window| window.resets_at)
        .map(TimestampMs::as_millis)
}

fn timestamp(account: &Value, key: &str) -> Option<TimestampMs> {
    account
        .get(key)
        .and_then(Value::as_str)
        .and_then(parse_reset_time)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"{
      "schemaVersion": 1,
      "activeAccountNumber": 1,
      "accounts": [
        {
          "number": 1, "email": "one@example.com", "active": true,
          "usageStatus": "unavailable", "usage": null,
          "lastGoodUsage": {
            "sevenDay": {"pct": 73.0, "resetsAt": "2026-11-05T06:00:00.109689+00:00"},
            "scoped": [{"pct": 100.0, "resetsAt": "2026-11-05T06:00:00Z", "name": "Fable"}]
          },
          "lastGoodFetchedAt": "2026-11-04T21:38:59Z",
          "usageError": "http-429"
        },
        {
          "number": 2, "email": "two@example.com", "alias": "perso", "active": false,
          "usageStatus": "ok",
          "usage": {
            "fiveHour": {"pct": 12.0, "resetsAt": "2026-11-08T05:00:00Z"},
            "sevenDay": {"pct": 89.0, "resetsAt": "2026-11-13T06:00:00.602643+00:00"},
            "spend": {"used": 1.45, "limit": 250.0, "pct": 0.58, "currency": "EUR"},
            "scoped": [{"pct": 100.0, "resetsAt": "2026-11-13T05:59:59.602801+00:00", "name": "Fable"}]
          },
          "usageFetchedAt": "2026-11-08T01:57:39Z"
        },
        {"number": 3, "email": "three@example.com", "active": false, "usage": null}
      ]
    }"#;

    /// Between the last good reading of account 1 and its weekly reset.
    fn before_reset() -> TimestampMs {
        parse_reset_time("2026-11-04T22:00:00Z").unwrap()
    }

    #[test]
    fn lists_every_cswap_account_with_its_meters() {
        let accounts = parse_accounts(LIST, None, before_reset()).unwrap();
        assert_eq!(accounts.len(), 3);

        let two = &accounts[1];
        assert_eq!(two["number"], 2);
        assert_eq!(two["email"], "two@example.com");
        assert_eq!(two["alias"], "perso");
        assert_eq!(two["active"], false);
        assert_eq!(two["stale"], false);
        assert_eq!(two["sessionUsedPercent"], 12.0);
        assert_eq!(two["weeklyUsedPercent"], 89.0);
        assert_eq!(two["weeklyResetsAtMs"], 1_794_549_600_602_i64);
        assert_eq!(two["scoped"][0]["name"], "Fable");
        assert_eq!(two["scoped"][0]["usedPercent"], 100.0);
        assert_eq!(two["spendUsed"], 1.45);
        assert_eq!(two["spendLimit"], 250.0);
        assert_eq!(two["spendCurrency"], "EUR");
        assert_eq!(two["fetchedAtMs"], 1_794_103_059_000_i64);
    }

    #[test]
    fn falls_back_to_the_last_good_reading_and_marks_it_stale() {
        let accounts = parse_accounts(LIST, None, before_reset()).unwrap();
        let one = &accounts[0];
        assert_eq!(one["active"], true);
        assert_eq!(one["stale"], true);
        assert_eq!(one["error"], "http-429");
        assert_eq!(one["weeklyUsedPercent"], 73.0);
        assert_eq!(one["sessionUsedPercent"], Value::Null);

        let three = &accounts[2];
        assert_eq!(three["stale"], true);
        assert_eq!(three["weeklyUsedPercent"], Value::Null);
        assert_eq!(three["scoped"], json!([]));
    }

    #[test]
    fn uses_the_live_reading_for_the_active_account_when_cswap_has_none() {
        let live = ClaudeUsageLimits {
            seven_day: Some(UsageWindow {
                utilization: 40.0,
                resets_at: None,
            }),
            ..ClaudeUsageLimits::default()
        };
        let accounts = parse_accounts(LIST, Some(&live), before_reset()).unwrap();
        assert_eq!(accounts[0]["weeklyUsedPercent"], 40.0);
        assert_eq!(accounts[0]["stale"], false);
        // Inactive accounts never borrow the signed-in account's reading.
        assert_eq!(accounts[2]["weeklyUsedPercent"], Value::Null);
    }

    #[test]
    fn drops_windows_whose_reset_has_passed() {
        let after_reset = parse_reset_time("2026-11-08T02:00:00Z").unwrap();
        let accounts = parse_accounts(LIST, None, after_reset).unwrap();
        assert_eq!(accounts[0]["weeklyUsedPercent"], Value::Null);
        assert_eq!(accounts[0]["scoped"], json!([]));
        // The 5-hour session of account 2 reset at 05:00; its week still runs.
        let later = parse_reset_time("2026-11-08T06:00:00Z").unwrap();
        let accounts = parse_accounts(LIST, None, later).unwrap();
        assert_eq!(accounts[1]["sessionUsedPercent"], Value::Null);
        assert_eq!(accounts[1]["weeklyUsedPercent"], 89.0);
    }

    #[test]
    fn rejects_output_without_an_accounts_list() {
        assert!(parse_accounts(r#"{"error":"no accounts"}"#, None, before_reset()).is_none());
        assert!(parse_accounts("not json", None, before_reset()).is_none());
    }
}
