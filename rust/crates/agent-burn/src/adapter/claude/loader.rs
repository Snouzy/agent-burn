//! Loads Claude file scans across threads, serving unchanged files from the
//! scan cache, scanning only the new lines of files that grew, and storing
//! fresh scans while the workers run.

use std::{
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

use super::{
    cache::{CachedFile, FileStamp, ScanCache, ScanCacheReader, encode_scan, file_stamp},
    chunk_indexes_by_weight,
    scan::{FileScan, ResumePoint, ScannedLine, scan_usage_file},
};

/// Cached scans are far smaller than their files, so they weigh less when
/// files are spread across threads.
const CACHED_WEIGHT_DIVISOR: u64 = 32;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct ScanStats {
    /// Files served from the cache without reading them.
    pub(super) cached: usize,
    /// Files that grew, scanned from where their cached scan ended.
    pub(super) resumed: usize,
    /// Files scanned from the start.
    pub(super) parsed: usize,
}

struct ScanJob<'a> {
    path: &'a Path,
    /// The UTF-8 path, used as the cache key. Other paths are never cached.
    key: Option<&'a str>,
    /// Taken before reading, so a file that changes mid-read is scanned
    /// again on the next run.
    stamp: Option<FileStamp>,
    cached: Option<&'a CachedFile>,
}

impl ScanJob<'_> {
    /// Whether the cached scan covers the whole unchanged file.
    fn is_fresh(&self) -> bool {
        self.cached.is_some_and(|cached| {
            Some(cached.stamp) == self.stamp && cached.resume.offset == cached.stamp.size
        })
    }

    /// Whether the file may have only grown since its cached scan.
    fn may_resume(&self) -> bool {
        self.cached.is_some_and(|cached| {
            self.stamp
                .is_some_and(|stamp| stamp.size >= cached.resume.offset)
        })
    }

    fn weight(&self) -> u64 {
        let size = self.stamp.map_or(0, |stamp| stamp.size);
        match self.cached {
            Some(cached) if self.may_resume() => {
                size.saturating_sub(cached.resume.offset) + size / CACHED_WEIGHT_DIVISOR
            }
            _ => size,
        }
    }
}

struct FreshScan {
    key: String,
    stamp: FileStamp,
    resume: ResumePoint,
    data: Vec<u8>,
}

/// Scans every file and maps each scan with `consume`, keeping `files` order.
pub(super) fn load_scans<T, F>(
    files: &[PathBuf],
    cache_path: Option<&Path>,
    single_thread: bool,
    consume: F,
) -> (Vec<T>, ScanStats)
where
    T: Send,
    F: Fn(&Path, Vec<ScannedLine>) -> T + Sync,
{
    let mut cache = cache_path.and_then(ScanCache::open);
    let cached_files = cache.as_ref().map(ScanCache::entries).unwrap_or_default();
    let jobs = files
        .iter()
        .map(|path| {
            let key = path.to_str();
            ScanJob {
                path,
                key,
                stamp: file_stamp(path),
                cached: key.and_then(|key| cached_files.get(key)),
            }
        })
        .collect::<Vec<_>>();

    let worker_count = if single_thread {
        1
    } else {
        thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(files.len())
    };
    let (results, stats) = match cache.as_mut() {
        None => run_jobs(&jobs, worker_count, None, &consume, |_| {}),
        Some(cache) => {
            let reader_path = cache.path().to_path_buf();
            run_jobs(&jobs, worker_count, Some(&reader_path), &consume, |scan| {
                cache.store(&scan.key, scan.stamp, &scan.resume, &scan.data);
            })
        }
    };
    if let Some(mut cache) = cache {
        let current = files
            .iter()
            .filter_map(|path| path.to_str())
            .collect::<crate::fast::FxHashSet<_>>();
        cache.prune(
            cached_files
                .keys()
                .map(String::as_str)
                .filter(|path| !current.contains(path)),
        );
        cache.commit();
    }
    (results, stats)
}

fn run_jobs<T, F>(
    jobs: &[ScanJob<'_>],
    worker_count: usize,
    reader_path: Option<&Path>,
    consume: &F,
    mut store: impl FnMut(FreshScan),
) -> (Vec<T>, ScanStats)
where
    T: Send,
    F: Fn(&Path, Vec<ScannedLine>) -> T + Sync,
{
    let weights = jobs.iter().map(ScanJob::weight).collect::<Vec<_>>();
    let chunks = chunk_indexes_by_weight(&weights, worker_count.max(1));
    let (sender, receiver) = mpsc::channel::<FreshScan>();
    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let sender = reader_path.is_some().then(|| sender.clone());
            handles.push(scope.spawn(move || {
                let reader = reader_path.and_then(ScanCacheReader::open);
                let mut stats = ScanStats::default();
                let results = chunk
                    .into_iter()
                    .map(|index| {
                        let job = &jobs[index];
                        let lines = scan_job(job, reader.as_ref(), sender.as_ref(), &mut stats);
                        (index, consume(job.path, lines))
                    })
                    .collect::<Vec<_>>();
                (results, stats)
            }));
        }
        drop(sender);
        // Store fresh scans while the workers run, so they never pile up.
        for scan in receiver {
            store(scan);
        }

        let mut stats = ScanStats::default();
        let mut results = Vec::with_capacity(jobs.len());
        results.resize_with(jobs.len(), || None);
        for handle in handles {
            let (chunk_results, chunk_stats) = handle.join().expect("Claude scan worker panicked");
            stats.cached += chunk_stats.cached;
            stats.resumed += chunk_stats.resumed;
            stats.parsed += chunk_stats.parsed;
            for (index, result) in chunk_results {
                results[index] = Some(result);
            }
        }
        let results = results
            .into_iter()
            .map(|result| result.expect("Claude scan workers return every file"))
            .collect();
        (results, stats)
    })
}

fn scan_job(
    job: &ScanJob<'_>,
    reader: Option<&ScanCacheReader>,
    sender: Option<&mpsc::Sender<FreshScan>>,
    stats: &mut ScanStats,
) -> Vec<ScannedLine> {
    if let (Some(reader), Some(key), Some(cached)) = (reader, job.key, job.cached) {
        if job.is_fresh()
            && let Some(lines) = reader.load(key, cached.stamp)
        {
            stats.cached += 1;
            return lines;
        }
        if job.may_resume()
            && let Some(lines) = resume_job(job, key, cached, reader, sender)
        {
            stats.resumed += 1;
            return lines;
        }
    }
    stats.parsed += 1;
    let Some(scan) = scan_usage_file(job.path, None) else {
        return Vec::new();
    };
    finish_scan(job, Vec::new(), scan, sender)
}

/// Scans only the bytes after the cached scan, or `None` when the file was
/// rewritten rather than appended to.
fn resume_job(
    job: &ScanJob<'_>,
    key: &str,
    cached: &CachedFile,
    reader: &ScanCacheReader,
    sender: Option<&mpsc::Sender<FreshScan>>,
) -> Option<Vec<ScannedLine>> {
    let scan = scan_usage_file(job.path, Some(&cached.resume))?;
    let lines = reader.load(key, cached.stamp)?;
    let changed = scan.resume.offset != cached.resume.offset || job.stamp != Some(cached.stamp);
    Some(finish_scan(job, lines, scan, sender.filter(|_| changed)))
}

/// Appends a scan to the cached lines before it, sends the complete lines to
/// the cache, and returns every line, including a partially written last one.
fn finish_scan(
    job: &ScanJob<'_>,
    mut lines: Vec<ScannedLine>,
    scan: FileScan,
    sender: Option<&mpsc::Sender<FreshScan>>,
) -> Vec<ScannedLine> {
    lines.extend(scan.lines);
    if let (Some(sender), Some(key), Some(stamp)) = (sender, job.key, job.stamp)
        && let Some(data) = encode_scan(&lines)
    {
        let _ = sender.send(FreshScan {
            key: key.to_string(),
            stamp,
            resume: scan.resume,
            data,
        });
    }
    lines.extend(scan.tail);
    lines
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write, path::PathBuf};

    use agent_burn_test_support::{Fixture, fs_fixture};

    use super::{ScanStats, load_scans};
    use crate::adapter::claude::scan::ScannedLine;

    fn usage_line(minute: u32, id: &str) -> String {
        format!(
            r#"{{"cwd":"/dev/{id}","timestamp":"2026-03-10T06:{minute:02}:00.000Z","message":{{"id":"{id}","usage":{{"input_tokens":1,"output_tokens":0}}}}}}"#
        )
    }

    fn scan(fixture: &Fixture, cache: bool) -> (Vec<Vec<ScannedLine>>, ScanStats) {
        let files = vec![fixture.path("session.jsonl")];
        let cache_path = fixture.path("cache/claude-usage.sqlite");
        load_scans(
            &files,
            cache.then_some(cache_path.as_path()),
            false,
            |_, lines| lines,
        )
    }

    fn append(path: PathBuf, text: &str) {
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn serves_unchanged_files_without_scanning_them() {
        let fixture = fs_fixture!({ "session.jsonl": format!("{}\n", usage_line(0, "a")) });
        let _ = scan(&fixture, true);

        let (lines, stats) = scan(&fixture, true);

        assert_eq!(
            stats,
            ScanStats {
                cached: 1,
                resumed: 0,
                parsed: 0
            }
        );
        assert_eq!(lines, scan(&fixture, false).0);
    }

    #[test]
    fn scans_only_the_lines_appended_since_the_cached_scan() {
        let fixture = fs_fixture!({ "session.jsonl": format!("{}\n", usage_line(0, "a")) });
        let _ = scan(&fixture, true);
        append(
            fixture.path("session.jsonl"),
            &format!("{}\n", usage_line(1, "b")),
        );

        let (lines, stats) = scan(&fixture, true);

        assert_eq!(
            stats,
            ScanStats {
                cached: 0,
                resumed: 1,
                parsed: 0
            }
        );
        assert_eq!(lines[0].len(), 2);
        assert_eq!(lines, scan(&fixture, false).0);
    }

    #[test]
    fn keeps_the_cwd_across_resumed_scans() {
        let fixture = fs_fixture!({ "session.jsonl": format!("{}\n", usage_line(0, "a")) });
        let _ = scan(&fixture, true);
        append(
            fixture.path("session.jsonl"),
            &format!("{}\n", usage_line(1, "a")),
        );

        let (lines, _) = scan(&fixture, true);

        assert_eq!(lines[0][1].cwd, None);
        assert_eq!(lines, scan(&fixture, false).0);
    }

    #[test]
    fn scans_rewritten_files_from_the_start() {
        let fixture = fs_fixture!({ "session.jsonl": format!("{}\n", usage_line(0, "a")) });
        let _ = scan(&fixture, true);
        let _ = fixture.write_file(
            "session.jsonl",
            format!("{}\n{}\n", usage_line(5, "c"), usage_line(6, "d")),
        );

        let (lines, stats) = scan(&fixture, true);

        assert_eq!(
            stats,
            ScanStats {
                cached: 0,
                resumed: 0,
                parsed: 1
            }
        );
        assert_eq!(lines, scan(&fixture, false).0);
    }

    #[test]
    fn counts_a_partially_written_last_line_without_caching_it() {
        let fixture = fs_fixture!({
            "session.jsonl": format!("{}\n{}", usage_line(0, "a"), usage_line(1, "b")),
        });
        let (first, _) = scan(&fixture, true);
        append(
            fixture.path("session.jsonl"),
            &format!("\n{}\n", usage_line(2, "c")),
        );

        let (lines, stats) = scan(&fixture, true);

        assert_eq!(first[0].len(), 2);
        assert_eq!(
            stats,
            ScanStats {
                cached: 0,
                resumed: 1,
                parsed: 0
            }
        );
        assert_eq!(lines[0].len(), 3);
        assert_eq!(lines, scan(&fixture, false).0);
    }
}
