//! Dated JSON snapshot persistence and check-time tracking.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use jiff::SignedDuration;
use jiff::Timestamp;
use serde_json::Value;

use crate::model::{format_utc_timestamp, parse_timestamp};

/// How long a check stays fresh before the report downloads the table again.
const MAX_AGE_HOURS: i64 = 24;

/// File that records when the tables were last checked, kept beside the price snapshots.
const CHECKED_FILE: &str = "last-checked";

/// A book read from a snapshot folder, plus the names of the `.json` files that could not be used.
#[derive(Debug)]
pub struct Loaded<B> {
    /// The book built from every usable snapshot.
    pub book: B,
    /// File names of `.json` files that could not be read or parsed. They were ignored.
    pub skipped: Vec<String>,
}

/// What saving a snapshot did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refresh {
    /// Every entry matched the newest snapshot, so nothing was saved.
    Unchanged,
    /// At least one entry changed, so a new snapshot was saved.
    Updated,
}

/// Reads every valid snapshot in `dir` and builds a book via `build`. Missing folders produce an empty book.
///
/// # Errors
///
/// Returns an error when `dir` exists but cannot be read.
pub(crate) fn read_book<S: Send, B>(
    dir: &Path,
    parse: impl Fn(&Value) -> Option<S> + Sync,
    build: impl FnOnce(Vec<S>) -> B,
) -> io::Result<Loaded<B>> {
    let (snapshots, skipped) = read_snapshots(dir, parse)?;
    Ok(Loaded {
        book: build(snapshots),
        skipped,
    })
}

/// Reads every JSON file in `dir` that `parse` accepts, and returns the names of those it skipped. A missing folder holds none.
///
/// # Errors
///
/// Returns an error when `dir` exists but cannot be read.
fn read_chunks_parallel<T: Send>(
    paths: &[PathBuf],
    workers: usize,
    read_one: &(impl Fn(&Path) -> Result<T, String> + Sync),
) -> Vec<Result<T, String>> {
    if paths.is_empty() {
        return Vec::new();
    }
    let chunk_size = paths.len().div_ceil(workers.max(1));
    let mut chunks = paths.chunks(chunk_size);
    let first = chunks.next().unwrap_or(&[]);
    let mut collected = Vec::with_capacity(paths.len());
    std::thread::scope(|scope| {
        let mut entries_out = Vec::new();
        for chunk in chunks {
            let handle = std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    chunk.iter().map(|path| read_one(path)).collect::<Vec<_>>()
                })
                .ok();
            entries_out.push((chunk, handle));
        }
        collected.extend(first.iter().map(|path| read_one(path)));
        for (chunk, handle) in entries_out {
            match handle {
                Some(handle) => match handle.join() {
                    Ok(chunk_out) => collected.extend(chunk_out),
                    Err(payload) => std::panic::resume_unwind(payload),
                },
                None => collected.extend(chunk.iter().map(|path| read_one(path))),
            }
        }
    });
    collected
}

pub(crate) fn read_snapshots<T: Send>(
    dir: &Path,
    parse: impl Fn(&Value) -> Option<T> + Sync,
) -> io::Result<(Vec<T>, Vec<String>)> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(err) => return Err(err),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            paths.push(path);
        }
    }
    paths.sort();
    let read_one = |path: &Path| {
        let parsed = fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| parse(&value));
        parsed.ok_or_else(|| {
            path.file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
        })
    };
    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(paths.len());
    let results = read_chunks_parallel(&paths, workers, &read_one);
    let mut snapshots = Vec::new();
    let mut skipped = Vec::new();
    for result in results {
        match result {
            Ok(snapshot) => snapshots.push(snapshot),
            Err(name) => skipped.push(name),
        }
    }
    skipped.sort();
    Ok((snapshots, skipped))
}

/// Saves a snapshot in `dir` when it differs from the newest saved snapshot.
///
/// # Errors
///
/// Returns an error when `dir` cannot be read or written.
pub(crate) fn save_if_changed<S: Send>(
    dir: &Path,
    fetched: Timestamp,
    parse: impl Fn(&Value) -> Option<S> + Sync,
    sort_key: impl Fn(&S) -> Timestamp,
    matches_newest: impl FnOnce(&S) -> bool,
    to_json: impl FnOnce() -> Value,
) -> io::Result<Refresh> {
    let (snapshots, _) = read_snapshots(dir, parse)?;
    if snapshots
        .iter()
        .max_by_key(|snapshot| sort_key(snapshot))
        .is_some_and(matches_newest)
    {
        return Ok(Refresh::Unchanged);
    }
    write_snapshot(dir, fetched, &to_json())
}

/// Looks up a value in the snapshot in effect at `at`: first the latest snapshot fetched by `at`, then earlier snapshots (newest first, for retired models), then later snapshots (oldest first, for models used before the next snapshot was fetched). `snapshots` must be sorted oldest first.
pub(crate) fn lookup_in_effect<'a, S, T>(
    snapshots: &'a [S],
    at: Timestamp,
    fetched: impl Fn(&S) -> Timestamp,
    mut lookup: impl FnMut(&'a S) -> Option<T>,
) -> Option<T> {
    let idx = snapshots.partition_point(|snapshot| fetched(snapshot) <= at);
    snapshots[..idx]
        .iter()
        .rev()
        .chain(&snapshots[idx..])
        .find_map(&mut lookup)
}

#[cfg(test)]
fn snapshot_in_effect<S>(
    snapshots: &[S],
    at: Timestamp,
    fetched: impl Fn(&S) -> Timestamp,
) -> Option<&S> {
    lookup_in_effect(snapshots, at, fetched, Some)
}

/// Writes `json` into `dir` as a new snapshot named for `fetched`, creating `dir` first if needed. The snapshot appears in one step, so a crash never leaves a partial `.json` file for readers to parse.
///
/// # Errors
///
/// Returns an error when `dir` cannot be created or written.
pub(crate) fn write_snapshot(dir: &Path, fetched: Timestamp, json: &Value) -> io::Result<Refresh> {
    write_atomic(dir, &snapshot_file_name(fetched), &json.to_string())?;
    Ok(Refresh::Updated)
}

/// Writes `text` to `dir/name` via a synced temp file and rename so a crash never leaves a partial file.
fn write_atomic(dir: &Path, name: &str, text: &str) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    // The temp name ends in `.tmp`, so `read_snapshots` never reads it.
    let temp = dir.join(format!(".{name}.tmp"));
    let result = write_synced(&temp, text).and_then(|()| fs::rename(&temp, dir.join(name)));
    if result.is_err() {
        // Best effort: a leftover temp file is ignored by readers.
        let _ = fs::remove_file(&temp);
    }
    result
}

fn write_synced(path: &Path, text: &str) -> io::Result<()> {
    let mut file = fs::File::create(path)?;
    io::Write::write_all(&mut file, text.as_bytes())?;
    file.sync_all()
}

/// Removes the snapshot that `write_snapshot` wrote for `fetched`.
///
/// # Errors
///
/// Returns an error when the snapshot cannot be removed.
pub(crate) fn remove_snapshot(dir: &Path, fetched: Timestamp) -> io::Result<()> {
    fs::remove_file(dir.join(snapshot_file_name(fetched)))
}

fn snapshot_file_name(fetched: Timestamp) -> String {
    format!("{}.json", fetched.strftime("%Y%m%dT%H%M%SZ"))
}

/// When the tables were last checked, or `None` if they never were.
#[must_use]
pub fn last_checked(dir: &Path) -> Option<Timestamp> {
    let text = fs::read_to_string(dir.join(CHECKED_FILE)).ok()?;
    parse_timestamp(text.trim())
}

/// True when the tables have not been checked within the last day.
#[must_use]
pub fn is_stale(dir: &Path, now: Timestamp) -> bool {
    last_checked(dir).is_none_or(|checked| {
        now.duration_since(checked) > SignedDuration::from_hours(MAX_AGE_HOURS)
    })
}

/// Records `now` as the time the tables were last checked.
///
/// # Errors
///
/// Returns an error when `dir` cannot be written.
pub fn record_check(dir: &Path, now: Timestamp) -> io::Result<()> {
    write_atomic(dir, CHECKED_FILE, &format_utc_timestamp(now))
}

#[cfg(test)]
mod tests {
    use jiff::civil::Date;

    use serde_json::json;

    use super::*;
    use crate::testing::ScratchDir;

    fn at(day: i8) -> Timestamp {
        Date::new(2026, 10, day)
            .unwrap()
            .at(12, 0, 0, 0)
            .to_zoned(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    #[test]
    fn snapshot_in_effect_picks_latest_before_or_earliest() {
        let items = [at(5), at(10)];
        assert_eq!(snapshot_in_effect(&items, at(1), |&t| t), Some(&at(5)));
        assert_eq!(snapshot_in_effect(&items, at(7), |&t| t), Some(&at(5)));
        assert_eq!(snapshot_in_effect(&items, at(10), |&t| t), Some(&at(10)));
        assert_eq!(snapshot_in_effect(&items, at(15), |&t| t), Some(&at(10)));
        assert_eq!(snapshot_in_effect::<Timestamp>(&[], at(10), |&t| t), None);
    }

    #[test]
    fn equal_timestamps_tie_break_deterministically_by_filename() {
        let dir = ScratchDir::new("snapshots-tie-break");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.json"), r#"{"id":"a"}"#).unwrap();
        fs::write(dir.join("b.json"), r#"{"id":"b"}"#).unwrap();
        let (loaded, skipped) =
            read_snapshots(&dir, |v| v["id"].as_str().map(str::to_owned)).unwrap();
        assert_eq!(skipped, Vec::<String>::new());
        assert_eq!(loaded, vec!["a".to_owned(), "b".to_owned()]);
    }

    #[test]
    fn stale_after_twenty_four_hours() {
        let dir = ScratchDir::new("snapshots-stale");
        assert!(is_stale(&dir, at(10)));
        record_check(&dir, at(10)).unwrap();
        assert_eq!(last_checked(&dir), Some(at(10)));
        let day = SignedDuration::from_hours(24);
        assert!(!is_stale(&dir, at(10) + day));
        assert!(is_stale(&dir, at(10) + day + SignedDuration::from_secs(1)));
    }

    #[test]
    fn write_and_remove_snapshot_round_trip() {
        let dir = ScratchDir::new("snapshots-write-remove");
        let saved = write_snapshot(&dir, at(10), &json!({"v": 1})).unwrap();
        assert_eq!(saved, Refresh::Updated);
        let (items, skipped) = read_snapshots(&dir, |v| v["v"].as_u64()).unwrap();
        assert_eq!(items, [1]);
        assert_eq!(skipped, Vec::<String>::new());
        remove_snapshot(&dir, at(10)).unwrap();
        let (items, _) = read_snapshots(&dir, |v| v["v"].as_u64()).unwrap();
        assert_eq!(items, Vec::<u64>::new());
    }

    #[test]
    fn save_if_changed_compares_against_the_newest_snapshot() {
        let dir = ScratchDir::new("snapshots-save-if-changed");
        let parse = |v: &Value| Some((parse_timestamp(v["t"].as_str()?)?, v["v"].as_u64()?));
        let _ = write_snapshot(&dir, at(5), &json!({"t": "2026-10-05T12:00:00Z", "v": 1})).unwrap();
        let _ =
            write_snapshot(&dir, at(10), &json!({"t": "2026-10-10T12:00:00Z", "v": 2})).unwrap();

        let same_as_newest = save_if_changed(
            &dir,
            at(12),
            parse,
            |&(t, _)| t,
            |&(_, v)| v == 2,
            || json!({"t": "2026-10-12T12:00:00Z", "v": 2}),
        )
        .unwrap();
        assert_eq!(same_as_newest, Refresh::Unchanged);

        let reverted_to_older = save_if_changed(
            &dir,
            at(15),
            parse,
            |&(t, _)| t,
            |&(_, v)| v == 1,
            || json!({"t": "2026-10-15T12:00:00Z", "v": 1}),
        )
        .unwrap();
        assert_eq!(reverted_to_older, Refresh::Updated);
    }
}
