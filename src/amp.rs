//! Amp CLI display credits and thread usage. No thread titles or messages are stored.
use crate::model::{Read, Session, Source, Tokens, parse_timestamp};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, io, path::Path};

fn cache(path: &Path) -> io::Result<BTreeMap<String, Value>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    }
}

/// Read the saved summaries without launching Amp.
///
/// # Errors
/// Returns an error when the cache is inaccessible or invalid.
pub fn read_sessions(path: &Path) -> io::Result<Read> {
    read_sessions_with_credits(path, &mut Vec::new())
}

pub(crate) fn read_sessions_with_credits(
    path: &Path,
    credits: &mut Vec<Option<f64>>,
) -> io::Result<Read> {
    let mut read = Read::default();
    for row in cache(path)?.into_values() {
        let Some(started) = row["updated"].as_str().and_then(parse_timestamp) else {
            read.skipped += 1;
            continue;
        };
        let total = row["tokens"].as_u64().unwrap_or_default();
        credits.push(
            row["credits"]
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0),
        );
        read.sessions.push(Session {
            source: Source::Amp,
            started,
            project: None,
            model: None,
            tokens: Tokens {
                input: total,
                ..Tokens::default()
            },
            cost_usd: None,
        });
    }
    Ok(read)
}

fn usage(text: &str) -> Option<(u64, f64)> {
    let mut lines = text.lines();
    let cost = lines
        .find_map(|s| s.strip_prefix("Cost: $"))?
        .trim()
        .replace(',', "")
        .parse::<f64>()
        .ok()?;
    let total = lines
        .find_map(|s| s.strip_prefix("Total tokens: "))?
        .trim()
        .replace(',', "")
        .parse()
        .ok()?;
    (cost.is_finite() && cost >= 0.0).then_some((total, cost))
}

/// Save changed thread summaries, including archived threads. A failed request stops the batch.
///
/// # Errors
/// Reports CLI, schema and local storage errors. Previous successful summaries survive.
pub fn sync(path: &Path, command: impl Fn(&[&str]) -> io::Result<String>) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing cache directory"))?;
    fs::create_dir_all(parent)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.try_lock().map_err(io::Error::other)?;
    let mut saved = cache(path)?;
    // The CLI has a limit but no offset. Grow the window until the complete list fits.
    let mut limit = 100_usize;
    let rows = loop {
        let text = command(&[
            "threads",
            "list",
            "--include-archived",
            "--json",
            "--limit",
            &limit.to_string(),
        ])?;
        let rows: Vec<Value> = serde_json::from_str(&text)?;
        if rows.len() < limit {
            break rows;
        }
        limit = limit
            .checked_mul(2)
            .ok_or_else(|| io::Error::other("Amp thread list overflow"))?;
    };
    let mut pending = BTreeMap::new();
    for row in &rows {
        let id = row["id"]
            .as_str()
            .filter(|s| s.starts_with("T-"))
            .ok_or_else(|| io::Error::other("Missing Amp ID"))?;
        let updated = row["updated"]
            .as_str()
            .filter(|s| parse_timestamp(s).is_some())
            .ok_or_else(|| io::Error::other("Invalid Amp timestamp"))?;
        let _ = saved
            .entry(id.to_owned())
            .or_insert_with(|| json!({"updated":updated,"pending":true}));
        let _ = pending.insert(id, updated);
    }
    save(path, &saved)?;
    for (id, updated) in pending {
        if saved
            .get(id)
            .is_some_and(|v| v["updated"] == updated && v["pending"] != true)
        {
            continue;
        }
        let text = command(&["threads", "usage", id, "--details"])?;
        let value = if let Some((total, cost)) = usage(&text) {
            json!({"updated":updated,"tokens":total,"credits":cost,"direct":text.contains("billed directly")})
        } else if text.contains("Usage information is currently unavailable") {
            if saved.get(id).is_some_and(|v| v["tokens"].is_u64()) {
                continue;
            }
            json!({"updated":updated})
        } else {
            return Err(io::Error::other("Unrecognized Amp usage summary"));
        };
        let _ = saved.insert(id.to_owned(), value);
        save(path, &saved)?;
    }
    Ok(())
}

fn save(path: &Path, saved: &BTreeMap<String, Value>) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    if temp.is_file() {
        fs::remove_file(&temp)?;
    }
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = options.mode(0o600);
    }
    let mut file = options.write(true).create_new(true).open(&temp)?;
    serde_json::to_writer(&mut file, saved)?;
    file.sync_all()?;
    fs::rename(&temp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn caches_archived_and_unavailable_threads_without_repeating_calls() {
        let dir = crate::testing::ScratchDir::new("amp-sync");
        let path = dir.join("amp.json");
        let run = |args: &[&str]| {
            if args[1] == "list" {
                assert!(args.contains(&"--include-archived"));
                return Ok(r#"[{"id":"T-a","updated":"2026-01-01T00:00:00Z"},{"id":"T-b","updated":"2026-01-01T00:00:00Z"}]"#.to_owned());
            }
            if args[2] == "T-a" {
                Ok("Cost: $1.75\nTotal tokens: 2,345".to_owned())
            } else {
                Ok("Usage information is currently unavailable".to_owned())
            }
        };
        super::sync(&path, run).unwrap();
        super::sync(&path, |args| {
            assert_eq!(args[1], "list");
            run(args)
        })
        .unwrap();
        let mut credits = Vec::new();
        let read = super::read_sessions_with_credits(&path, &mut credits).unwrap();
        assert_eq!(read.sessions.len(), 2);
        assert_eq!(read.sessions[0].tokens.total(), 2345);
        assert_eq!(credits, [Some(1.75), None]);
    }

    #[test]
    fn only_display_totals_count() {
        assert_eq!(
            super::usage("Cost: $1.75\nTotal tokens: 2,345\n| covered | $1.75 |"),
            Some((2345, 1.75))
        );
        assert_eq!(
            super::usage("Usage information is currently unavailable"),
            None
        );
        assert_eq!(
            super::usage(
                "Cost: $-1.00
Total tokens: 10
"
            ),
            None
        );
    }

    #[test]
    fn reads_cache_skips_bad_entries_and_errors_on_directory() {
        let dir = crate::testing::ScratchDir::new("amp-read");
        assert_eq!(
            super::read_sessions(&dir.join("missing.json"))
                .unwrap()
                .sessions
                .len(),
            0
        );
        std::fs::create_dir_all(&dir).unwrap();
        assert!(super::read_sessions(&dir).is_err());

        let path = dir.join("amp.json");
        std::fs::write(
            &path,
            r#"{"T-1":{"updated":"2026-01-01T00:00:00Z","tokens":100,"credits":1.5},"T-bad":{"updated":"nope"},"T-neg":{"updated":"2026-01-02T00:00:00Z","tokens":5,"credits":-2.0}}"#,
        )
        .unwrap();
        let mut credits = Vec::new();
        let read = super::read_sessions_with_credits(&path, &mut credits).unwrap();
        assert_eq!(read.sessions.len(), 2);
        assert_eq!(read.skipped, 1);
        assert_eq!(credits, vec![Some(1.5), None]);
        assert_eq!(super::read_sessions(&path).unwrap().sessions.len(), 2);

        // sync grows --limit when rows.len() == limit (100 -> 200).
        let sync_path = dir.join("grow.json");
        let calls = std::cell::Cell::new(0usize);
        super::sync(&sync_path, |args| {
            assert_eq!(args[1], "list");
            let n = calls.get();
            calls.set(n + 1);
            if n == 0 {
                assert_eq!(args[5], "100");
                let list: Vec<_> = (0..100)
                    .map(|i| serde_json::json!({"id": format!("T-{i}"), "updated": "2026-01-01T00:00:00Z"}))
                    .collect();
                return Ok(serde_json::to_string(&list).unwrap());
            }
            assert_eq!(args[5], "200");
            Ok("[]".to_owned())
        })
        .unwrap();
        assert_eq!(calls.get(), 2);
    }
}
