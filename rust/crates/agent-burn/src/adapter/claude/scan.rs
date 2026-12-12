//! Raw, pricing-independent scan of one Claude JSONL file.
//!
//! A scan keeps only what daily summaries need from each usage line: the cwd
//! when it changes, the paths its tool calls touched, and the usage record.
//! Costs, dates, and repository roots depend on pricing, the timezone, and the
//! filesystem, so they are derived from scans on every run (see `daily.rs`),
//! which lets scans be cached across runs.

use std::{
    borrow::Cow,
    fs::File,
    hash::{Hash, Hasher},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use memchr::memmem;
use rustc_hash::FxHasher;
use serde::{Deserialize, Serialize};

use crate::{
    CacheCreationRaw, Speed, TimestampMs, TokenUsageRaw, parse_ts_timestamp, touched_paths,
};

use super::{has_unsupported_null_field, is_semver_prefix};

/// One usage line that can change a daily summary. Lines that change nothing
/// (no new cwd, no touched path, no valid usage) are dropped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct ScannedLine {
    /// The line's cwd, kept only when it differs from the previous one.
    #[serde(rename = "c", default, skip_serializing_if = "Option::is_none")]
    pub(super) cwd: Option<String>,
    /// Absolute paths the line's tool calls referenced, in line order.
    #[serde(rename = "p", default, skip_serializing_if = "Vec::is_empty")]
    pub(super) touched: Vec<String>,
    /// The usage record, when the line has a valid one.
    #[serde(rename = "u", default, skip_serializing_if = "Option::is_none")]
    pub(super) usage: Option<ScannedUsage>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct ScannedUsage {
    #[serde(rename = "t")]
    timestamp_ms: i64,
    #[serde(rename = "k")]
    tokens: ScannedTokens,
    #[serde(rename = "m", default, skip_serializing_if = "Option::is_none")]
    pub(super) model: Option<String>,
    /// `costUSD` as raw bits, so the cached value is exactly the parsed one.
    #[serde(rename = "x", default, skip_serializing_if = "Option::is_none")]
    cost_usd_bits: Option<u64>,
    #[serde(rename = "i", default, skip_serializing_if = "Option::is_none")]
    pub(super) message_id: Option<String>,
    #[serde(rename = "r", default, skip_serializing_if = "Option::is_none")]
    pub(super) request_id: Option<String>,
    #[serde(rename = "s", default, skip_serializing_if = "Option::is_none")]
    pub(super) is_sidechain: Option<bool>,
}

impl ScannedUsage {
    pub(super) fn timestamp(&self) -> TimestampMs {
        TimestampMs::from_millis(self.timestamp_ms)
    }

    pub(super) fn usage(&self) -> TokenUsageRaw {
        self.tokens.to_raw()
    }

    pub(super) fn cost_usd(&self) -> Option<f64> {
        self.cost_usd_bits.map(f64::from_bits)
    }
}

/// `TokenUsageRaw` as a compact array:
/// `[input, output, cache_creation_input, cache_read_input, speed, cache_creation]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct ScannedTokens(u64, u64, u64, u64, u8, Option<(u64, u64)>);

const SPEED_NONE: u8 = 0;
const SPEED_STANDARD: u8 = 1;
const SPEED_FAST: u8 = 2;

impl ScannedTokens {
    fn from_raw(usage: TokenUsageRaw) -> Self {
        let speed = match usage.speed {
            None => SPEED_NONE,
            Some(Speed::Standard) => SPEED_STANDARD,
            Some(Speed::Fast) => SPEED_FAST,
        };
        Self(
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_creation_input_tokens,
            usage.cache_read_input_tokens,
            speed,
            usage.cache_creation.map(|cache| {
                (
                    cache.ephemeral_5m_input_tokens,
                    cache.ephemeral_1h_input_tokens,
                )
            }),
        )
    }

    fn to_raw(self) -> TokenUsageRaw {
        TokenUsageRaw {
            input_tokens: self.0,
            output_tokens: self.1,
            cache_creation_input_tokens: self.2,
            cache_read_input_tokens: self.3,
            speed: match self.4 {
                SPEED_STANDARD => Some(Speed::Standard),
                SPEED_FAST => Some(Speed::Fast),
                _ => None,
            },
            cache_creation: self.5.map(|(five_minutes, one_hour)| CacheCreationRaw {
                ephemeral_5m_input_tokens: five_minutes,
                ephemeral_1h_input_tokens: one_hour,
            }),
        }
    }
}

/// Bytes before a resume offset that must be unchanged to resume a scan.
const RESUME_CHECK_WINDOW: u64 = 4096;

/// Where a scan of complete lines ended, so a file that grew can be scanned
/// from there instead of from the start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResumePoint {
    /// Bytes of complete (newline-terminated) lines scanned.
    pub(super) offset: u64,
    /// The scanner's cwd after those lines.
    pub(super) cwd: Option<String>,
    /// Hash of the bytes just before `offset`, to detect rewritten files.
    pub(super) check: u64,
}

#[derive(Debug)]
pub(super) struct FileScan {
    /// Scans of the complete lines read.
    pub(super) lines: Vec<ScannedLine>,
    /// Scans of a trailing line that is still being written, if any. They
    /// count for this run, but are never cached.
    pub(super) tail: Vec<ScannedLine>,
    pub(super) resume: ResumePoint,
}

/// Scans a file line by line, so large session logs are never held in memory
/// whole. With `from`, scanning resumes at its offset, or returns `None` when
/// the bytes before it changed. An unreadable file scans as empty.
pub(super) fn scan_usage_file(path: &Path, from: Option<&ResumePoint>) -> Option<FileScan> {
    let Ok(mut file) = File::open(path) else {
        return from.is_none().then(FileScan::empty);
    };
    let mut scanner = Scanner::default();
    let mut offset = 0;
    if let Some(from) = from {
        if window_check(&mut file, from.offset) != Some(from.check) {
            return None;
        }
        file.seek(SeekFrom::Start(from.offset)).ok()?;
        scanner.cwd.clone_from(&from.cwd);
        offset = from.offset;
    }
    let mut reader = BufReader::with_capacity(256 * 1024, &mut file);
    let mut complete = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.last() == Some(&b'\n') {
            offset += line.len() as u64;
            line.pop();
            scanner.push_line(&line);
        } else {
            complete = Some((scanner.lines.len(), scanner.cwd.clone()));
            scanner.push_line(&line);
            break;
        }
    }
    drop(reader);
    let (complete_count, cwd) =
        complete.unwrap_or_else(|| (scanner.lines.len(), scanner.cwd.clone()));
    let tail = scanner.lines.split_off(complete_count);
    Some(FileScan {
        lines: scanner.lines,
        tail,
        resume: ResumePoint {
            offset,
            cwd,
            check: window_check(&mut file, offset).unwrap_or_default(),
        },
    })
}

impl FileScan {
    fn empty() -> Self {
        Self {
            lines: Vec::new(),
            tail: Vec::new(),
            resume: ResumePoint {
                offset: 0,
                cwd: None,
                check: 0,
            },
        }
    }
}

/// Hash of the bytes before `end` (at most `RESUME_CHECK_WINDOW` of them).
fn window_check(file: &mut File, end: u64) -> Option<u64> {
    let start = end.saturating_sub(RESUME_CHECK_WINDOW);
    let mut window = vec![0; usize::try_from(end - start).ok()?];
    file.seek(SeekFrom::Start(start)).ok()?;
    file.read_exact(&mut window).ok()?;
    let mut hasher = FxHasher::default();
    end.hash(&mut hasher);
    window.hash(&mut hasher);
    Some(hasher.finish())
}

#[cfg(test)]
pub(super) fn scan_usage_bytes(content: &[u8]) -> Vec<ScannedLine> {
    let mut scanner = Scanner::default();
    for line in crate::fast::byte_lines(content) {
        scanner.push_line(line);
    }
    scanner.lines
}

struct Scanner {
    usage_marker: memmem::Finder<'static>,
    tool_use_marker: memmem::Finder<'static>,
    cwd: Option<String>,
    lines: Vec<ScannedLine>,
}

impl Default for Scanner {
    fn default() -> Self {
        Self {
            usage_marker: memmem::Finder::new(br#""usage":{"#),
            tool_use_marker: memmem::Finder::new(br#""tool_use""#),
            cwd: None,
            lines: Vec::new(),
        }
    }
}

impl Scanner {
    fn push_line(&mut self, line: &[u8]) {
        if self.usage_marker.find(line).is_none() || has_unsupported_null_field(line) {
            return;
        }
        let Ok(data) = serde_json::from_slice::<DailyUsageLine>(line) else {
            return;
        };
        let data = data.into_entry();
        let cwd = match data.cwd.as_deref() {
            Some(line_cwd) if self.cwd.as_deref() != Some(line_cwd) => {
                self.cwd = Some(line_cwd.to_string());
                Some(line_cwd.to_string())
            }
            _ => None,
        };
        let touched = if self.tool_use_marker.find(line).is_some() {
            touched_tool_paths(line)
        } else {
            Vec::new()
        };
        let usage = parse_ts_timestamp(&data.timestamp)
            .filter(|_| is_valid_daily_usage_entry(&data))
            .map(|timestamp| ScannedUsage {
                timestamp_ms: timestamp.as_millis(),
                tokens: ScannedTokens::from_raw(data.message.usage),
                model: data.message.model,
                cost_usd_bits: data.cost_usd.map(f64::to_bits),
                message_id: data.message.id,
                request_id: data.request_id,
                is_sidechain: data.is_sidechain,
            });
        if cwd.is_some() || !touched.is_empty() || usage.is_some() {
            self.lines.push(ScannedLine {
                cwd,
                touched,
                usage,
            });
        }
    }
}

fn touched_tool_paths(line: &[u8]) -> Vec<String> {
    let mut paths = Vec::new();
    for key in ["file_path", "path", "notebook_path"] {
        paths.extend(touched_paths::key_paths(line, key).map(str::to_string));
    }
    paths.extend(touched_paths::cd_paths(line).map(str::to_string));
    paths
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DailyUsageEntry<'a> {
    #[serde(borrow, default)]
    cwd: Option<Cow<'a, str>>,
    timestamp: String,
    message: DailyUsageMessage,
    version: Option<String>,
    session_id: Option<String>,
    #[serde(rename = "costUSD")]
    cost_usd: Option<f64>,
    request_id: Option<String>,
    is_sidechain: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum DailyUsageLine<'a> {
    #[serde(borrow)]
    Direct(DailyUsageEntry<'a>),
    #[serde(borrow)]
    AgentProgress(DailyAgentProgressEntry<'a>),
}

impl<'a> DailyUsageLine<'a> {
    fn into_entry(self) -> DailyUsageEntry<'a> {
        match self {
            DailyUsageLine::Direct(entry) => entry,
            DailyUsageLine::AgentProgress(entry) => DailyUsageEntry {
                cwd: entry.cwd,
                timestamp: entry.data.message.timestamp,
                message: entry.data.message.message,
                version: None,
                session_id: None,
                cost_usd: entry.data.message.cost_usd,
                request_id: entry.data.message.request_id,
                is_sidechain: entry.data.message.is_sidechain,
            },
        }
    }
}

#[derive(Debug, Deserialize)]
struct DailyAgentProgressEntry<'a> {
    #[serde(borrow, default)]
    cwd: Option<Cow<'a, str>>,
    data: DailyAgentProgressData,
}

#[derive(Debug, Deserialize)]
struct DailyAgentProgressData {
    message: DailyAgentProgressMessage,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DailyAgentProgressMessage {
    timestamp: String,
    message: DailyUsageMessage,
    #[serde(rename = "costUSD")]
    cost_usd: Option<f64>,
    request_id: Option<String>,
    is_sidechain: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct DailyUsageMessage {
    usage: TokenUsageRaw,
    model: Option<String>,
    id: Option<String>,
}

fn is_valid_daily_usage_entry(data: &DailyUsageEntry<'_>) -> bool {
    if data
        .version
        .as_deref()
        .is_some_and(|version| !is_semver_prefix(version))
    {
        return false;
    }
    let empty = |value: &Option<String>| value.as_deref().is_some_and(str::is_empty);
    !(empty(&data.session_id)
        || empty(&data.request_id)
        || empty(&data.message.id)
        || empty(&data.message.model))
}

#[cfg(test)]
mod tests {
    use super::{DailyUsageLine, ScannedLine, scan_usage_bytes};

    #[test]
    fn propagates_sidechain_metadata_from_agent_progress_lines() {
        let data = serde_json::from_str::<DailyUsageLine>(
            r#"{"data":{"message":{"timestamp":"2026-03-29T07:00:00.000Z","requestId":"req-sidechain","isSidechain":true,"message":{"usage":{"input_tokens":0,"output_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":20},"model":"claude-sonnet-4-20250514","id":"msg-sidechain"}}}}"#,
        )
        .unwrap()
        .into_entry();

        assert_eq!(data.is_sidechain, Some(true));
    }

    #[test]
    fn scanned_lines_round_trip_through_the_cache_encoding() {
        let lines = scan_usage_bytes(
            [
                r#"{"cwd":"/dev/app","timestamp":"2026-03-10T06:00:00.000Z","version":"1.2.3","sessionId":"s","message":{"id":"m1","model":"claude-opus-4-6","content":[{"type":"tool_use","input":{"file_path":"/dev/app/a.rs"}}],"usage":{"input_tokens":1,"output_tokens":2,"cache_creation_input_tokens":3,"cache_read_input_tokens":4,"speed":"fast","cache_creation":{"ephemeral_5m_input_tokens":5,"ephemeral_1h_input_tokens":6}}},"requestId":"r1","costUSD":0.1,"isSidechain":true}"#,
                r#"{"cwd":"/dev/app","timestamp":"bad","message":{"id":"m2","usage":{"input_tokens":1,"output_tokens":0}}}"#,
                r#"{"cwd":"/dev/web","timestamp":"2026-03-10T06:01:00.000Z","message":{"usage":{"input_tokens":7,"output_tokens":0,"speed":"standard"}}}"#,
            ]
            .join("\n")
            .as_bytes(),
        );

        let encoded = serde_json::to_vec(&lines).unwrap();
        let decoded = serde_json::from_slice::<Vec<ScannedLine>>(&encoded).unwrap();

        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].touched, vec!["/dev/app/a.rs".to_string()]);
        assert_eq!(lines[1].cwd.as_deref(), Some("/dev/web"));
        assert_eq!(decoded, lines);
    }

    #[test]
    fn keeps_exact_cost_bits_through_the_cache_encoding() {
        let lines = scan_usage_bytes(
            br#"{"timestamp":"2026-03-10T06:00:00.000Z","message":{"usage":{"input_tokens":1,"output_tokens":0}},"costUSD":0.30000000000000004}"#,
        );

        let encoded = serde_json::to_vec(&lines).unwrap();
        let decoded = serde_json::from_slice::<Vec<ScannedLine>>(&encoded).unwrap();

        assert_eq!(
            decoded[0]
                .usage
                .as_ref()
                .unwrap()
                .cost_usd()
                .map(f64::to_bits),
            Some(0.300_000_000_000_000_04_f64.to_bits())
        );
    }
}
