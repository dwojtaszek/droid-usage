//! Reader for Grok Build sessions under `~/.grok/sessions`.
//!
//! Each session lives at `<root>/<url-encoded-cwd>/<session-id>/summary.json`,
//! with optional per-turn token usage and `costUsdTicks` in a sibling `updates.jsonl`.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead};
use std::ops::ControlFlow;
use std::path::Path;

use serde_json::Value;

use crate::files::{
    LineError, files_at_depth, for_each_matching_json_line, map_ordered_parallel, open_buffered,
};
use crate::model::{Parts, Read, Session, Source, Tokens, Usage, count_f64, parse_timestamp};

/// xAI reports recorded costs in ticks of `1e-10` USD (`10_000_000_000` ticks = `$1`).
const USD_PER_TICK: f64 = 1e-10;

/// Reads every Grok Build session under `root` (`~/.grok/sessions`).
/// A missing sessions directory is normal when Grok Build has not been used.
///
/// # Errors
///
/// Returns an error when `root` exists but cannot be searched.
pub fn read_sessions(root: &Path) -> io::Result<Read> {
    read_sessions_with_parts(root, &mut Parts::default())
}

pub(crate) fn read_sessions_with_parts(root: &Path, details: &mut Parts) -> io::Result<Read> {
    let found = match files_at_depth(root, "summary.json", 2) {
        Ok(found) => found,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Read::default()),
        Err(error) => return Err(error),
    };
    let mut read = Read {
        skipped: found.unreadable,
        ..Read::default()
    };
    let summary_paths: Vec<_> = found
        .files
        .into_iter()
        .filter(|path| path.file_name() == Some(OsStr::new("summary.json")))
        .collect();
    let parsed = map_ordered_parallel(&summary_paths, |path| read_session_dir(path));
    for item in parsed {
        match item {
            Some((session, usage)) => read.push_usage(details, session, usage),
            None => read.skipped += 1,
        }
    }
    Ok(read)
}

fn read_session_dir(summary_path: &Path) -> Option<(Session, Usage)> {
    let mut usage = Usage::default();
    let mut session = fs::read_to_string(summary_path)
        .ok()
        .as_deref()
        .and_then(parse_summary)?;
    let updates_path = summary_path.with_file_name("updates.jsonl");
    match open_buffered(&updates_path) {
        Ok(reader) => {
            let (tokens, cost_usd) = scan(reader, &mut usage)?;
            session.tokens = tokens;
            session.cost_usd = cost_usd;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    Some((session, usage))
}

/// Parses a Grok Build `summary.json` document into a session.
#[must_use]
pub fn parse_summary(text: &str) -> Option<Session> {
    let value: Value = serde_json::from_str(text).ok()?;
    let started = value["created_at"].as_str().and_then(parse_timestamp)?;
    let model = value["current_model_id"]
        .as_str()
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let project = value["git_root_dir"]
        .as_str()
        .filter(|path| !path.is_empty())
        .or_else(|| {
            value["info"]["cwd"]
                .as_str()
                .filter(|path| !path.is_empty())
        })
        .map(str::to_owned);
    Some(Session {
        source: Source::Grok,
        started,
        project,
        model,
        tokens: Tokens::default(),
        cost_usd: None,
    })
}

/// Sums per-turn token usage and recorded USD cost from a Grok Build `updates.jsonl` stream.
///
/// Only emits a recorded cost when every turn with tokens carries a valid `costUsdTicks` value;
/// otherwise returns `None` for cost so the price table prices the whole session consistently.
#[must_use]
pub fn parse_updates(reader: impl BufRead) -> Option<(Tokens, Option<f64>)> {
    scan(reader, &mut Usage::default())
}

fn scan(reader: impl BufRead, parts: &mut Usage) -> Option<(Tokens, Option<f64>)> {
    let mut tokens = Tokens::default();
    let mut cost_sum = 0.0;
    let mut recorded_turns = 0usize;
    let mut missing_cost = false;
    let completed =
        for_each_matching_json_line(reader, LineError::Abort, &["turn_completed"], |value| {
            let update = &value["params"]["update"];
            if update["sessionUpdate"].as_str() != Some("turn_completed") {
                return ControlFlow::Continue(());
            }
            let usage = &update["usage"];
            let (Some(input), Some(output)) = (
                usage["inputTokens"].as_u64(),
                usage["outputTokens"].as_u64(),
            ) else {
                return ControlFlow::Continue(());
            };
            let cache_read = usage["cachedReadTokens"].as_u64().unwrap_or(0);
            let cache_write = usage["cacheCreationTokens"].as_u64().unwrap_or(0);
            // Grok Build includes cached input in inputTokens and reasoning in outputTokens.
            let turn_tokens = Tokens {
                input: input.saturating_sub(cache_read).saturating_sub(cache_write),
                output,
                cache_read,
                cache_write,
            };
            tokens.add(&turn_tokens);
            parts.add(
                update["modelId"].as_str(),
                turn_tokens,
                usage["costUsdTicks"]
                    .as_u64()
                    .map(|ticks| count_f64(ticks) * USD_PER_TICK),
            );
            if let Some(ticks) = usage["costUsdTicks"].as_u64() {
                cost_sum += count_f64(ticks) * USD_PER_TICK;
                recorded_turns += 1;
            } else if turn_tokens.total() > 0 {
                missing_cost = true;
            }
            ControlFlow::Continue(())
        });
    let cost_usd = (!missing_cost && recorded_turns > 0)
        .then_some(cost_sum)
        .filter(|cost| cost.is_finite());
    completed.then_some((tokens, cost_usd))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::proptest;

    use super::*;
    use crate::testing::ScratchDir;

    #[test]
    fn parse_summary_reads_started_model_and_git_root() {
        let session = parse_summary(
            r#"{
              "info": {"id": "s1", "cwd": "/work/from-info"},
              "created_at": "2026-12-13T11:29:19.873970094Z",
              "current_model_id": "grok-4.6",
              "git_root_dir": "/work/app/"
            }"#,
        )
        .unwrap();
        assert_eq!(session.source, Source::Grok);
        assert_eq!(
            session.started,
            parse_timestamp("2026-12-13T11:29:19.873970094Z").unwrap()
        );
        assert_eq!(session.project.as_deref(), Some("/work/app/"));
        assert_eq!(session.model.as_deref(), Some("grok-4.6"));
        assert_eq!(session.tokens, Tokens::default());
        assert_eq!(session.cost_usd, None);
    }

    #[test]
    fn parse_summary_falls_back_to_info_cwd_and_rejects_bad_input() {
        let session = parse_summary(
            r#"{"info":{"cwd":"/work/from-info"},"created_at":"2026-12-13T11:29:19Z","current_model_id":""}"#,
        )
        .unwrap();
        assert_eq!(session.project.as_deref(), Some("/work/from-info"));
        assert_eq!(session.model, None);
        assert_eq!(parse_summary(r#"{"current_model_id":"grok-4.6"}"#), None);
        assert_eq!(parse_summary("{bad"), None);
        assert_eq!(parse_summary(r#"{"created_at":"not-a-time"}"#), None);
    }

    #[test]
    fn missing_root_returns_empty_read() {
        let root = ScratchDir::new("grok-missing");
        let read = read_sessions(&root).unwrap();
        assert_eq!(read.sessions, []);
        assert_eq!(read.skipped, 0);
    }

    #[test]
    fn non_directory_root_is_an_error() {
        let root = ScratchDir::new("grok-file-root");
        fs::write(&root, "not a directory").unwrap();
        assert!(read_sessions(&root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_workspace_folder_is_counted_as_skipped() {
        use std::os::unix::fs::PermissionsExt;

        let root = ScratchDir::new("grok-locked-dir");
        let locked = root.join("ws-locked");
        fs::create_dir_all(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let read = read_sessions(&root);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        let read = read.unwrap();
        assert_eq!(read.sessions, []);
        assert_eq!(read.skipped, 1);
    }

    #[test]
    fn read_sessions_reads_summary_and_counts_corrupt_files() {
        let root = ScratchDir::new("grok-read");
        let session_dir = root.join("%2Fwork%2Fapp/sess-1");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(
            session_dir.join("summary.json"),
            r#"{"created_at":"2026-12-13T11:29:19Z","current_model_id":"grok-4.6","git_root_dir":"/work/app"}"#,
        )
        .unwrap();

        let corrupt_dir = root.join("%2Fwork%2Fapp/corrupt");
        fs::create_dir_all(&corrupt_dir).unwrap();
        fs::write(corrupt_dir.join("summary.json"), "not json").unwrap();

        // A file that merely ends with summary.json is not a real summary and must be ignored.
        fs::write(root.join("%2Fwork%2Fapp/sess-1/other-summary.json"), "{}").unwrap();

        let read = read_sessions(&root).unwrap();
        assert_eq!(read.sessions.len(), 1);
        assert_eq!(read.skipped, 1);
        let session = &read.sessions[0];
        assert_eq!(session.source, Source::Grok);
        assert_eq!(session.project.as_deref(), Some("/work/app"));
        assert_eq!(session.model.as_deref(), Some("grok-4.6"));
        assert_eq!(session.tokens, Tokens::default());
        assert_eq!(session.cost_usd, None);
    }

    #[test]
    fn parse_updates_sums_turns_converts_ticks_and_drops_partial_cost() {
        let updates = concat!(
            r#"{"method":"session/update","params":{"update":{"sessionUpdate":"tool_call","usage":{"inputTokens":999,"outputTokens":999}}}}"#,
            "\n",
            r#"{"method":"session/update","params":{"update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":68696,"outputTokens":480,"cachedReadTokens":68608,"cacheCreationTokens":0,"costUsdTicks":373600000}}}}"#,
            "\n",
            r#"{"method":"session/update","params":{"update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":20,"cachedReadTokens":40,"cacheCreationTokens":10,"costUsdTicks":200000000}}}}"#,
            "\n",
        );
        let (tokens, cost) = parse_updates(io::Cursor::new(updates)).unwrap();
        assert_eq!(
            tokens,
            Tokens {
                input: 88 + 50,
                output: 500,
                cache_read: 68_648,
                cache_write: 10,
            }
        );
        assert!((cost.unwrap() - 0.057_36).abs() < 1e-12);

        // A missing costUsdTicks on any token-bearing turn drops the recorded total so the table prices the whole session.
        let partial = concat!(
            r#"{"params":{"update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":10}}}}"#,
            "\n",
            r#"{"params":{"update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":50,"outputTokens":5,"costUsdTicks":100000000}}}}"#,
            "\n",
        );
        let (partial_tokens, partial_cost) = parse_updates(io::Cursor::new(partial)).unwrap();
        assert_eq!(partial_tokens.total(), 165);
        assert_eq!(partial_cost, None);

        // Unicode-escaped sessionUpdate still passes the pre-filter.
        let escaped = r#"{"params":{"update":{"sessionUpdate":"\u0074urn_completed","usage":{"inputTokens":10,"outputTokens":5,"costUsdTicks":50000000}}}}"#;
        let (esc_tokens, esc_cost) = parse_updates(io::Cursor::new(escaped)).unwrap();
        assert_eq!(esc_tokens.total(), 15);
        assert!((esc_cost.unwrap() - 0.005).abs() < 1e-12);

        // A zero-token turn with a recorded charge keeps that charge, and a zero-token turn
        // without ticks does not invalidate recorded costs on token-bearing turns.
        let zero_token_turns = concat!(
            r#"{"params":{"update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":0,"outputTokens":0,"costUsdTicks":50000000}}}}"#,
            "\n",
            r#"{"params":{"update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":0,"outputTokens":0}}}}"#,
            "\n",
        );
        let (zt_tokens, zt_cost) = parse_updates(io::Cursor::new(zero_token_turns)).unwrap();
        assert_eq!(zt_tokens.total(), 0);
        assert!((zt_cost.unwrap() - 0.005).abs() < 1e-12);

        // An empty updates stream reports zero tokens and no recorded cost.
        let (empty_tokens, empty_cost) = parse_updates(io::Cursor::new("")).unwrap();
        assert_eq!(empty_tokens.total(), 0);
        assert_eq!(empty_cost, None);

        // Invalid UTF-8 after a valid turn rejects the updates stream instead of keeping partial usage.
        let mut damaged = br#"{"params":{"update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":10,"outputTokens":5,"costUsdTicks":50000000}}}}"#.to_vec();
        damaged.extend_from_slice(b"\n\xff\xfe\n");
        assert_eq!(parse_updates(io::Cursor::new(damaged)), None);
    }

    #[test]
    fn read_sessions_skips_session_with_damaged_updates_stream() {
        let root = ScratchDir::new("grok-damaged-updates");
        let session_dir = root.join("%2Fwork%2Fapp/sess-bad");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(
            session_dir.join("summary.json"),
            r#"{"created_at":"2026-12-13T11:29:19Z","current_model_id":"grok-4.6","git_root_dir":"/work/app"}"#,
        )
        .unwrap();
        fs::write(session_dir.join("updates.jsonl"), b"\xff\xfe\n").unwrap();

        let read = read_sessions(&root).unwrap();
        assert_eq!(read.sessions.len(), 0);
        assert_eq!(read.skipped, 1);
    }

    #[cfg(unix)]
    #[test]
    fn read_sessions_skips_session_with_unreadable_updates_file() {
        use std::os::unix::fs::PermissionsExt;

        let root = ScratchDir::new("grok-unreadable-updates");
        let session_dir = root.join("%2Fwork%2Fapp/sess-locked");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(
            session_dir.join("summary.json"),
            r#"{"created_at":"2026-12-13T11:29:19Z","current_model_id":"grok-4.6","git_root_dir":"/work/app"}"#,
        )
        .unwrap();
        let updates = session_dir.join("updates.jsonl");
        fs::write(&updates, "{}\n").unwrap();
        fs::set_permissions(&updates, fs::Permissions::from_mode(0o000)).unwrap();

        let read = read_sessions(&root);
        fs::set_permissions(&updates, fs::Permissions::from_mode(0o644)).unwrap();

        let read = read.unwrap();
        assert_eq!(read.sessions.len(), 0);
        assert_eq!(read.skipped, 1);
    }

    #[test]
    fn read_sessions_attaches_sibling_updates_usage_and_cost() {
        let root = ScratchDir::new("grok-updates");
        let session_dir = root.join("%2Fwork%2Fapp/sess-1");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(
            session_dir.join("summary.json"),
            r#"{"created_at":"2026-12-13T11:29:19Z","current_model_id":"grok-4.6","git_root_dir":"/work/app"}"#,
        )
        .unwrap();
        fs::write(
            session_dir.join("updates.jsonl"),
            r#"{"params":{"update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":200,"outputTokens":50,"cachedReadTokens":120,"costUsdTicks":1000000000}}}}"#,
        )
        .unwrap();

        let read = read_sessions(&root).unwrap();
        assert_eq!(read.sessions.len(), 1);
        assert_eq!(read.sessions[0].tokens.input, 80);
        assert_eq!(read.sessions[0].tokens.output, 50);
        assert_eq!(read.sessions[0].tokens.cache_read, 120);
        assert!((read.sessions[0].cost_usd.unwrap() - 0.1).abs() < 1e-12);
    }

    proptest! {
        #[test]
        fn arbitrary_summary_text_never_panics(text in ".*") {
            let _ = parse_summary(&text);
        }

        #[test]
        fn arbitrary_updates_text_never_panics(text in ".*") {
            let _ = parse_updates(io::Cursor::new(text));
        }
    }
}
