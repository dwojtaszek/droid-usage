//! Reader for Claude Code sessions under `~/.claude/projects`.
//!
//! Each session is a JSONL transcript at `<root>/<encoded-cwd>/<session-id>.jsonl`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::ops::ControlFlow;
use std::path::Path;

use jiff::Timestamp;
use serde_json::Value;

use crate::files::{
    LineError, files_with_suffix, for_each_matching_json_line, map_ordered_parallel,
};
use crate::model::{Parts, Read, Session, Source, Tokens, Usage, parse_timestamp};

/// Reads every Claude Code session under `root` (`~/.claude/projects`).
/// A missing projects directory is normal when Claude Code has not been used.
///
/// # Errors
///
/// Returns an error when `root` exists but cannot be searched.
pub fn read_sessions(root: &Path) -> io::Result<Read> {
    read_sessions_with_parts(root, &mut Parts::default())
}

pub(crate) fn read_sessions_with_parts(root: &Path, details: &mut Parts) -> io::Result<Read> {
    let found = match files_with_suffix(root, ".jsonl") {
        Ok(found) => found,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Read::default()),
        Err(error) => return Err(error),
    };
    let mut read = Read {
        skipped: found.unreadable,
        ..Read::default()
    };
    let parsed = map_ordered_parallel(&found.files, |path| {
        let mut usage = Usage::default();
        File::open(path)
            .ok()
            .and_then(|file| scan(BufReader::new(file), &mut usage))
            .map(|s| (s, usage))
    });
    for item in parsed {
        match item {
            Some((session, usage)) if session.cost_usd.is_none() => {
                read.push_usage(details, session, usage);
            }
            Some((session, _)) => read.sessions.push(session),
            None => read.skipped += 1,
        }
    }
    Ok(read)
}

/// Reads metadata, summed assistant usage, and recorded cost from a Claude Code transcript.
///
/// Streamed assistant entries sharing a `message.id` are deduplicated, keeping the latest usage per message.
/// Invalid JSON lines are skipped; an I/O error or missing session timestamp rejects the file.
#[must_use]
pub fn parse_transcript(reader: impl BufRead) -> Option<Session> {
    scan(reader, &mut Usage::default())
}

fn scan(reader: impl BufRead, parts: &mut Usage) -> Option<Session> {
    let (mut started, mut project, mut model, mut cost_usd) = (None, None, None, None);
    let mut tokens = Tokens::default();
    let mut by_message_id: BTreeMap<String, (Tokens, Option<String>)> = BTreeMap::new();
    let completed = for_each_matching_json_line(
        reader,
        LineError::Abort,
        &["assistant", "cost-state", "timestamp", "startTime", "cwd"],
        |value| {
            if started.is_none() {
                started = parse_started(value);
            }
            if project.is_none() {
                project = value["cwd"]
                    .as_str()
                    .filter(|cwd| !cwd.is_empty())
                    .map(str::to_owned);
            }
            match value["type"].as_str() {
                Some("assistant") => {
                    record_assistant(
                        &value["message"],
                        &mut model,
                        &mut tokens,
                        &mut by_message_id,
                        parts,
                    );
                }
                Some("cost-state") => {
                    if let Some(cost) = value["totalCostUSD"]
                        .as_f64()
                        .filter(|cost| cost.is_finite() && *cost >= 0.0)
                    {
                        cost_usd = Some(cost);
                    }
                }
                _ => {}
            }
            ControlFlow::Continue(())
        },
    );
    for (usage, name) in by_message_id.values() {
        parts.add(name.as_deref(), *usage, None);
        tokens.add(usage);
    }
    completed.then_some(Session {
        source: Source::Claude,
        started: started?,
        project,
        model,
        tokens,
        cost_usd,
    })
}

fn parse_started(value: &Value) -> Option<Timestamp> {
    value["timestamp"]
        .as_str()
        .and_then(parse_timestamp)
        .or_else(|| {
            value["startTime"]
                .as_i64()
                .and_then(|millis| Timestamp::from_millisecond(millis).ok())
        })
}

fn record_assistant(
    message: &Value,
    model: &mut Option<String>,
    tokens: &mut Tokens,
    by_message_id: &mut BTreeMap<String, (Tokens, Option<String>)>,
    parts: &mut Usage,
) {
    if let Some(name) = message["model"]
        .as_str()
        .filter(|name| !name.is_empty() && *name != "<synthetic>")
    {
        *model = Some(name.to_owned());
    }
    let Some(usage) = parse_usage(&message["usage"]) else {
        return;
    };
    if let Some(id) = message["id"].as_str().filter(|id| !id.is_empty()) {
        let _ = by_message_id.insert(id.to_owned(), (usage, model.clone()));
    } else {
        parts.add(model.as_deref(), usage, None);
        tokens.add(&usage);
    }
}

fn parse_usage(usage: &Value) -> Option<Tokens> {
    let input = usage["input_tokens"].as_u64()?;
    let output = usage["output_tokens"].as_u64()?;
    Some(Tokens {
        input,
        output,
        cache_read: usage["cache_read_input_tokens"].as_u64().unwrap_or(0),
        cache_write: usage["cache_creation_input_tokens"].as_u64().unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;

    use proptest::prelude::proptest;

    use super::*;
    use crate::testing::ScratchDir;

    #[test]
    fn sums_assistant_usage_and_reads_cost_state() {
        let text = concat!(
            r#"{"type":"user","timestamp":"2026-11-15T15:35:49.061Z","cwd":"/work/claude-app"}"#,
            "\n",
            r#"{"type":"assistant","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":2,"cache_creation_input_tokens":1}}}"#,
            "\n",
            r#"{"type":"cost-state","totalCostUSD":1.25}"#,
            "\n",
        );
        let session = parse_transcript(Cursor::new(text)).unwrap();
        assert_eq!(session.source, Source::Claude);
        assert_eq!(
            session.started,
            parse_timestamp("2026-11-15T15:35:49.061Z").unwrap()
        );
        assert_eq!(session.project.as_deref(), Some("/work/claude-app"));
        assert_eq!(session.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(
            session.tokens,
            Tokens {
                input: 10,
                output: 5,
                cache_read: 2,
                cache_write: 1,
            }
        );
        assert_eq!(session.cost_usd, Some(1.25));
    }

    #[test]
    fn skips_synthetic_models_and_sums_later_usage() {
        let text = concat!(
            r#"{"timestamp":"2026-11-15T15:35:49Z","cwd":"/work/app"}"#,
            "\n",
            r#"{"type":"assistant","message":{"model":"claude-opus-4-5","usage":{"input_tokens":3,"output_tokens":4}}}"#,
            "\n",
            r#"{"type":"assistant","message":{"model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0}}}"#,
            "\n",
        );
        let session = parse_transcript(Cursor::new(text)).unwrap();
        assert_eq!(session.model.as_deref(), Some("claude-opus-4-5"));
        assert_eq!(
            session.tokens,
            Tokens {
                input: 3,
                output: 4,
                cache_read: 0,
                cache_write: 0,
            }
        );
        assert_eq!(session.cost_usd, None);

        let synthetic_only = parse_transcript(Cursor::new(concat!(
            r#"{"timestamp":"2026-11-15T15:35:49Z"}"#,
            "\n",
            r#"{"type":"assistant","message":{"model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0}}}"#,
            "\n",
        )))
        .unwrap();
        assert_eq!(synthetic_only.model, None);
    }

    #[test]
    fn cost_state_zero_is_kept_and_start_time_millis_are_used() {
        let text = r#"{"type":"cost-state","startTime":1794756948049,"totalCostUSD":0}"#;
        let session = parse_transcript(Cursor::new(text)).unwrap();
        assert_eq!(
            session.started,
            Timestamp::from_millisecond(1_794_756_948_049).unwrap()
        );
        assert_eq!(session.cost_usd, Some(0.0));
    }

    #[test]
    fn missing_timestamp_is_rejected() {
        assert!(parse_transcript(Cursor::new(r#"{"type":"assistant"}"#)).is_none());
        assert!(parse_transcript(Cursor::new("garbage\n{}")).is_none());
    }

    #[test]
    fn missing_root_returns_empty_read() {
        let root = ScratchDir::new("claude-missing");
        let read = read_sessions(&root).unwrap();
        assert_eq!(read.sessions, []);
        assert_eq!(read.skipped, 0);
    }

    #[test]
    fn non_directory_root_is_an_error() {
        let root = ScratchDir::new("claude-file-root");
        fs::write(&root, "not a directory").unwrap();
        assert!(read_sessions(&root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_workspace_folder_is_counted_as_skipped() {
        use std::os::unix::fs::PermissionsExt;

        let root = ScratchDir::new("claude-locked-dir");
        let locked = root.join("proj-locked");
        fs::create_dir_all(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let read = read_sessions(&root);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        let read = read.unwrap();
        assert_eq!(read.sessions, []);
        assert_eq!(read.skipped, 1);
    }

    #[test]
    fn read_sessions_reads_jsonl_and_counts_unusable_files() {
        let root = ScratchDir::new("claude-read");
        let project = root.join("-work-app");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("sess-1.jsonl"),
            concat!(
                r#"{"timestamp":"2026-11-15T15:35:49Z","cwd":"/work/app"}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":1,"output_tokens":2}}}"#,
                "\n",
            ),
        )
        .unwrap();
        fs::write(project.join("corrupt.jsonl"), "").unwrap();

        let read = read_sessions(&root).unwrap();
        assert_eq!(read.sessions.len(), 1);
        assert_eq!(read.skipped, 1);
        assert_eq!(read.sessions[0].source, Source::Claude);
        assert_eq!(read.sessions[0].model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(read.sessions[0].tokens.output, 2);
    }

    #[test]
    fn deduplicates_streamed_message_ids_and_rejects_negative_cost() {
        let text = concat!(
            r#"{"timestamp":"2026-11-15T15:35:49Z","cwd":"/work/app"}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"msg_1","model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":10,"cache_read_input_tokens":50}}}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"msg_1","model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":45,"cache_read_input_tokens":50}}}"#,
            "\n",
            r#"{"type":"\u0061ssistant","message":{"id":"msg_2","model":"claude-sonnet-4-6","usage":{"input_tokens":20,"output_tokens":5}}}"#,
            "\n",
            r#"{"type":"cost-state","totalCostUSD":-2.5}"#,
            "\n",
        );
        let session = parse_transcript(Cursor::new(text)).unwrap();
        assert_eq!(
            session.tokens,
            Tokens {
                input: 120,
                output: 50,
                cache_read: 50,
                cache_write: 0,
            }
        );
        assert_eq!(session.cost_usd, None);
    }

    #[test]
    fn read_sessions_with_parts_splits_unpriced_and_keeps_recorded_cost_whole() {
        let dir = ScratchDir::new("claude-parts");
        let proj = dir.join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            proj.join("unpriced.jsonl"),
            concat!(
                r#"{"type":"user","timestamp":"2026-01-01T00:00:00Z"}"#,
                "
",
                r#"{"type":"assistant","message":{"id":"1","model":"m1","usage":{"input_tokens":10,"output_tokens":2}}}"#,
                "
",
                r#"{"type":"assistant","message":{"id":"2","model":"m2","usage":{"input_tokens":20,"output_tokens":3}}}"#,
                "
",
            ),
        )
        .unwrap();
        fs::write(
            proj.join("priced.jsonl"),
            concat!(
                r#"{"type":"user","timestamp":"2026-01-02T00:00:00Z"}"#,
                "
",
                r#"{"type":"assistant","message":{"id":"1","model":"m1","usage":{"input_tokens":10,"output_tokens":2}}}"#,
                "
",
                r#"{"type":"assistant","message":{"id":"2","model":"m2","usage":{"input_tokens":20,"output_tokens":3}}}"#,
                "
",
                r#"{"type":"cost-state","totalCostUSD":1.5}"#,
                "
",
            ),
        )
        .unwrap();

        let mut parts = Parts::default();
        let read = read_sessions_with_parts(&dir, &mut parts).unwrap();
        assert_eq!(read.sessions.len(), 2);
        // priced.jsonl sorts before unpriced.jsonl: index 0 has recorded cost (no parts), index 1 has parts.
        assert!(!parts.contains_key(&0));
        assert_eq!(parts.get(&1).map(Vec::len), Some(2));
    }

    proptest! {
        #[test]
        fn arbitrary_transcript_text_never_panics(text in ".*") {
            let _ = parse_transcript(Cursor::new(text));
        }
    }
}
