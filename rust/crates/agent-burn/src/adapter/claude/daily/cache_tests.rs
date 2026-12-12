use std::{fs, path::Path};

use agent_burn_test_support::{EnvVarGuard, Fixture, fs_fixture};

use super::load_daily_summaries_cached;
use crate::cli::{CostMode, SharedArgs};

fn usage_line(timestamp: &str, id: &str, input: u64) -> String {
    format!(
        r#"{{"cwd":"/dev/app","timestamp":"{timestamp}","version":"1.2.3","sessionId":"s","message":{{"id":"{id}","model":"claude-sonnet-4-20250514","usage":{{"input_tokens":{input},"output_tokens":5}}}},"requestId":"req-{id}","costUSD":0.25}}"#
    )
}

fn display_utc() -> SharedArgs {
    SharedArgs {
        mode: CostMode::Display,
        timezone: Some("UTC".to_string()),
        ..SharedArgs::default()
    }
}

fn load(root: &Path, cache: Option<&Path>, shared: &SharedArgs) -> String {
    let _env = EnvVarGuard::set("CLAUDE_CONFIG_DIR", root);
    let summaries = load_daily_summaries_cached(shared, None, true, cache).unwrap();
    serde_json::to_string(&summaries).unwrap()
}

fn cached_file_count(cache: &Path) -> i64 {
    let connection = sqlite::open(cache).unwrap();
    let mut statement = connection.prepare("SELECT COUNT(*) FROM files").unwrap();
    statement.next().unwrap();
    statement.read::<i64, _>(0).unwrap()
}

/// Claude terminates every log line, the last one included.
fn two_session_fixture() -> Fixture {
    fs_fixture!({
        "projects/app/a.jsonl": format!(
            "{}\n{}\n",
            usage_line("2026-03-10T06:00:00.000Z", "m1", 10),
            usage_line("2026-03-10T06:01:00.000Z", "m2", 20),
        ),
        "projects/web/b.jsonl": format!("{}\n", usage_line("2026-03-11T06:00:00.000Z", "m3", 40)),
    })
}

#[test]
fn warm_loads_match_uncached_loads() {
    let fixture = fs_fixture!({
        "projects/app/session.jsonl": [
            usage_line("2026-03-10T06:00:00.000Z", "m1", 10),
            r#"{"cwd":"/dev/web","sessionId":"s","version":"1.2.3","type":"progress","data":{"message":{"type":"assistant","timestamp":"2026-03-10T06:00:01.000Z","message":{"model":"claude-haiku-4-5-20251001","id":"m2","usage":{"input_tokens":20,"output_tokens":2,"speed":"fast"}},"requestId":"req-m2","costUSD":0.5}},"timestamp":"2026-03-10T06:00:01.001Z"}"#.to_string(),
        ]
        .join("\n"),
        "projects/app/session/subagents/side.jsonl": r#"{"timestamp":"2026-03-10T06:00:02.000Z","version":"1.2.3","sessionId":"s","isSidechain":true,"message":{"id":"m1","model":"claude-sonnet-4-20250514","usage":{"input_tokens":999,"output_tokens":5}},"requestId":"req-replay","costUSD":3}"#,
    });
    let cache = fixture.path("cache/claude-usage.sqlite");

    let uncached = load(fixture.root(), None, &display_utc());
    let cold = load(fixture.root(), Some(&cache), &display_utc());
    let warm = load(fixture.root(), Some(&cache), &display_utc());

    assert_eq!(cold, uncached);
    assert_eq!(warm, uncached);
    assert_eq!(cached_file_count(&cache), 2);
}

#[test]
fn serves_unchanged_files_from_the_cache() {
    let fixture = two_session_fixture();
    let cache = fixture.path("cache/claude-usage.sqlite");
    let cold = load(fixture.root(), Some(&cache), &display_utc());
    let file = fixture.path("projects/web/b.jsonl");
    let modified = fs::metadata(&file).unwrap().modified().unwrap();
    // Same size and mtime: only a cache hit can still report 40 input tokens.
    fs::write(
        &file,
        format!("{}\n", usage_line("2026-03-11T06:00:00.000Z", "m3", 99)),
    )
    .unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();

    let warm = load(fixture.root(), Some(&cache), &display_utc());

    assert_eq!(warm, cold);
    assert_ne!(warm, load(fixture.root(), None, &display_utc()));
}

#[test]
fn parses_modified_files_again() {
    let fixture = two_session_fixture();
    let cache = fixture.path("cache/claude-usage.sqlite");
    let cold = load(fixture.root(), Some(&cache), &display_utc());
    let _ = fixture.write_file(
        "projects/web/b.jsonl",
        [
            usage_line("2026-03-11T06:00:00.000Z", "m3", 40),
            usage_line("2026-03-11T07:00:00.000Z", "m4", 80),
        ]
        .join("\n"),
    );

    let warm = load(fixture.root(), Some(&cache), &display_utc());

    assert_ne!(warm, cold);
    assert_eq!(warm, load(fixture.root(), None, &display_utc()));
}

#[test]
fn drops_deleted_files_from_results_and_cache() {
    let fixture = two_session_fixture();
    let cache = fixture.path("cache/claude-usage.sqlite");
    let _ = load(fixture.root(), Some(&cache), &display_utc());
    fs::remove_file(fixture.path("projects/web/b.jsonl")).unwrap();

    let warm = load(fixture.root(), Some(&cache), &display_utc());

    assert_eq!(warm, load(fixture.root(), None, &display_utc()));
    assert_eq!(cached_file_count(&cache), 1);
}

#[test]
fn replaces_a_corrupt_cache() {
    let fixture = two_session_fixture();
    let cache = fixture.write_file("cache/claude-usage.sqlite", "not a database");
    let uncached = load(fixture.root(), None, &display_utc());

    let first = load(fixture.root(), Some(&cache), &display_utc());
    let second = load(fixture.root(), Some(&cache), &display_utc());

    assert_eq!(first, uncached);
    assert_eq!(second, uncached);
    assert_eq!(cached_file_count(&cache), 2);
}

#[test]
fn falls_back_to_parsing_when_the_cache_cannot_be_created() {
    let fixture = two_session_fixture();
    let blocker = fixture.write_file("cache", "a file where the cache folder should be");
    let cache = blocker.join("claude-usage.sqlite");

    let loaded = load(fixture.root(), Some(&cache), &display_utc());

    assert_eq!(loaded, load(fixture.root(), None, &display_utc()));
}

#[test]
fn applies_pricing_and_timezone_to_cached_scans() {
    let fixture = fs_fixture!({
        "projects/app/session.jsonl": usage_line("2026-03-10T20:00:00.000Z", "m1", 1_000_000),
    });
    let cache = fixture.path("cache/claude-usage.sqlite");
    let tokyo_priced = SharedArgs {
        mode: CostMode::Calculate,
        offline: true,
        timezone: Some("Asia/Tokyo".to_string()),
        ..SharedArgs::default()
    };
    let cold = load(fixture.root(), Some(&cache), &display_utc());

    let warm = load(fixture.root(), Some(&cache), &tokyo_priced);

    assert_ne!(warm, cold);
    assert!(warm.contains(r#""date":"2026-03-11""#));
    assert_eq!(warm, load(fixture.root(), None, &tokyo_priced));
}
