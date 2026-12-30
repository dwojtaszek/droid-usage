//! Reader for Pi sessions under `~/.pi/agent/sessions`.

use std::collections::BTreeMap;
use std::io::{self, BufRead};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::files::{
    LineError, files_with_suffix, for_each_matching_json_line, map_ordered_parallel, open_buffered,
};
use crate::model::{Parts, Read, Session, Source, Tokens, Usage, parse_timestamp};

/// Reads every Pi session under the given sessions directory.
/// A missing session directory is normal when Pi has not been used.
///
/// # Errors
///
/// Returns an error when the session directory cannot be searched, except when it is missing.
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
    let mut covered = BTreeMap::new();
    let parsed = map_ordered_parallel(&found.files, |path| {
        let mut children = BTreeMap::new();
        let mut child = false;
        let mut usage = Usage::default();
        let session = open_buffered(path)
            .ok()
            .and_then(|reader| scan(reader, &mut children, &mut child, &mut usage));
        (session, children, child, usage)
    });
    let mut candidates = Vec::new();
    for (path, (session, children, child, usage)) in found.files.into_iter().zip(parsed) {
        let depth = path
            .strip_prefix(root)
            .ok()
            .map_or(0, |p| p.components().count());
        if depth != 2 && !(depth > 2 && child) {
            continue;
        }
        if let Some(session) = session {
            covered.extend(children);
            candidates.push((path, session, usage, depth > 2));
        } else {
            read.skipped += 1;
        }
    }
    for (path, mut session, mut usage, nested) in candidates {
        // Only subtract a result linked to this file. Never open paths supplied by transcripts.
        if nested && let Some((tokens, cost)) = covered.get(&path) {
            session.tokens = session.tokens.difference(tokens);
            if session.tokens.total() == 0 {
                continue;
            }
            usage = Usage::default();
            session.cost_usd = session.cost_usd.and_then(|full| {
                let remaining = full - cost.unwrap_or_default();
                (remaining > 0.0).then_some(remaining)
            });
        }
        read.push_usage(details, session, usage);
    }
    Ok(read)
}

/// Reads metadata, summed token usage, and recorded cost from a Pi session transcript.
/// Invalid JSON lines are skipped; an I/O error or missing session timestamp rejects the file.
#[must_use]
pub fn parse_transcript(reader: impl BufRead) -> Option<Session> {
    scan(
        reader,
        &mut BTreeMap::new(),
        &mut false,
        &mut Usage::default(),
    )
}

fn scan(
    reader: impl BufRead,
    children: &mut BTreeMap<PathBuf, (Tokens, Option<f64>)>,
    child: &mut bool,
    parts: &mut Usage,
) -> Option<Session> {
    let (mut started, mut project, mut model, mut cost_usd) = (None, None, None, None);
    let mut tokens = Tokens::default();
    let completed = for_each_matching_json_line(
        reader,
        LineError::Abort,
        &["session", "model", "usage"],
        |value| {
            match value["type"].as_str() {
                Some("session") if started.is_none() => {
                    *child = value["parentSession"].is_string();
                    started = value["timestamp"].as_str().and_then(parse_timestamp);
                    project = value["cwd"].as_str().map(str::to_owned);
                }
                Some("model_change") => {
                    if let Some(name) = value["modelId"].as_str() {
                        model = Some(name.to_owned());
                    }
                }
                Some("message") => {
                    let message = &value["message"];
                    if let Some(name) = message["model"].as_str() {
                        model = Some(name.to_owned());
                    }
                    if linked_results(message, children, parts) {
                        add_usage(&message["usage"], &mut tokens, &mut cost_usd);
                        return ControlFlow::Continue(());
                    }
                    add_turn(
                        &message["usage"],
                        model.as_deref(),
                        parts,
                        &mut tokens,
                        &mut cost_usd,
                    );
                }
                Some("usage" | "compaction" | "branch_summary") => {
                    if let Some(name) = value["model"].as_str() {
                        model = Some(name.to_owned());
                    }
                    add_turn(
                        &value["usage"],
                        model.as_deref(),
                        parts,
                        &mut tokens,
                        &mut cost_usd,
                    );
                }
                _ => {}
            }
            ControlFlow::Continue(())
        },
    );
    completed.then_some(Session {
        source: Source::Pi,
        started: started?,
        project,
        model,
        tokens,
        // An unrepresentable recorded total falls back to price-table lookup.
        cost_usd: cost_usd.filter(|cost| cost.is_finite()),
    })
}

fn linked_results(
    message: &Value,
    children: &mut BTreeMap<PathBuf, (Tokens, Option<f64>)>,
    parts: &mut Usage,
) -> bool {
    if message["role"] != "toolResult" {
        return false;
    }
    let Some(results) = message["details"]["results"].as_array() else {
        return false;
    };
    let mut parent = Tokens::default();
    let mut parent_cost = None;
    add_usage(&message["usage"], &mut parent, &mut parent_cost);
    let mut sum = Tokens::default();
    let mut cost = None;
    for result in results {
        add_usage(&result["usage"], &mut sum, &mut cost);
    }
    if parent.total() == 0
        || sum != parent
        || (parent_cost.unwrap_or_default() - cost.unwrap_or_default()).abs() > 1e-8
    {
        return false;
    }
    for result in results {
        let mut used = Tokens::default();
        let mut charge = None;
        add_usage(&result["usage"], &mut used, &mut charge);
        let model = result["model"]
            .as_str()
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.split(':').next());
        parts.add(model, used, charge);
        if let Some(file) = result["sessionFile"].as_str() {
            let (tokens, recorded) = children.entry(PathBuf::from(file)).or_default();
            add_usage(&result["usage"], tokens, recorded);
        }
    }
    true
}
fn add_turn(
    value: &Value,
    model: Option<&str>,
    parts: &mut Usage,
    tokens: &mut Tokens,
    cost: &mut Option<f64>,
) {
    let mut turn = Tokens::default();
    let mut recorded = None;
    add_usage(value, &mut turn, &mut recorded);
    parts.add(model, turn, recorded);
    tokens.add(&turn);
    if let Some(usd) = recorded {
        *cost = Some(cost.unwrap_or_default() + usd);
    }
}

fn add_usage(usage: &Value, tokens: &mut Tokens, cost_usd: &mut Option<f64>) {
    let (Some(input), Some(output)) = (usage["input"].as_u64(), usage["output"].as_u64()) else {
        return;
    };
    // Pi reports uncached input in `input` and includes reasoning in `output`.
    tokens.add(&Tokens {
        input,
        output,
        cache_read: usage["cacheRead"].as_u64().unwrap_or(0),
        cache_write: usage["cacheWrite"].as_u64().unwrap_or(0),
    });
    // Custom providers without configured rates record 0; leave those None for price-table lookup.
    if let Some(cost) = usage["cost"]["total"]
        .as_f64()
        .or_else(|| usage["cost"].as_f64())
        .filter(|cost| *cost > 0.0)
    {
        *cost_usd = Some(cost_usd.unwrap_or(0.0) + cost);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;

    use proptest::prelude::proptest;

    use super::*;
    use crate::testing::ScratchDir;

    const HEADER: &str = concat!(
        r#"{"type":"session","version":3,"timestamp":"2026-10-05T15:04:35Z","cwd":"/work/app"}"#,
        "\n",
        r#"{"type":"model_change","modelId":"gemini-3.6-flash"}"#,
        "\n",
    );

    #[test]
    fn sums_usage_and_positive_costs_across_entry_kinds() {
        let text = concat!(
            r#"{"type":"session","version":3,"timestamp":"2026-10-05T15:04:35Z","cwd":"/work/app"}"#,
            "\n",
            r#"{"type":"model_change","modelId":"gemini-3.1-pro"}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","model":"gemini-3.6-flash","usage":{"input":10,"output":4,"cacheRead":2,"cacheWrite":1,"reasoning":3,"cost":{"total":0.25}}}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"toolResult","usage":{"input":3,"output":2,"cacheRead":1,"cacheWrite":0,"cost":{"total":0.5}}}}"#,
            "\n",
            r#"{"type":"usage","kind":"cache_warm","model":"claude-sonnet-4-5","usage":{"input":0,"output":0,"cacheRead":5,"cacheWrite":2,"cost":{"total":0.125}}}"#,
            "\n",
            r#"{"type":"compaction","usage":{"input":4,"output":1,"cost":{"total":0.0}}}"#,
            "\n",
            r#"{"type":"branch_summary","usage":{"input":2,"output":3}}"#,
        );
        let session = parse_transcript(Cursor::new(text)).unwrap();
        assert_eq!(session.source.to_string(), "pi");
        assert_eq!(
            session.started,
            parse_timestamp("2026-10-05T15:04:35Z").unwrap()
        );
        assert_eq!(session.project.as_deref(), Some("/work/app"));
        assert_eq!(session.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(
            session.tokens,
            Tokens {
                input: 19,
                output: 10,
                cache_read: 8,
                cache_write: 3,
            }
        );
        assert_eq!(session.cost_usd, Some(0.875));
    }

    #[test]
    fn zero_or_negative_costs_leave_session_unpriced_for_table_lookup() {
        let text = format!(
            "{HEADER}{}\n{}",
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":10,"output":4,"cost":{"total":0.0}}}}"#,
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":5,"output":2,"cost":{"total":-1.0}}}}"#,
        );
        let session = parse_transcript(Cursor::new(text)).unwrap();
        assert_eq!(session.tokens.total(), 21);
        assert_eq!(session.cost_usd, None);
    }

    #[test]
    fn overflowing_recorded_cost_leaves_tokens_available_for_price_lookup() {
        let usage = r#"{"type":"usage","usage":{"input":1,"output":2,"cost":{"total":1e308}}}"#;
        let session = parse_transcript(Cursor::new(format!("{HEADER}{usage}\n{usage}"))).unwrap();
        assert_eq!(session.tokens.total(), 6);
        assert_eq!(session.cost_usd, None);
    }

    #[test]
    fn malformed_and_incomplete_entries_do_not_erase_metadata_or_usage() {
        let text = format!(
            "{HEADER}{}\ngarbage\n{}\n{}\n{}\n{}\n{}",
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":10,"output":4}}}"#,
            r#"{"type":"session","timestamp":"2026-11-01T00:00:00Z","cwd":"/other"}"#,
            r#"{"type":"model_change"}"#,
            r#"{"type":"message","message":{"role":"user","content":"hi"}}"#,
            r#"{"type":"usage","usage":{"input":5}}"#,
            r#"{"type":"custom","customType":"note"}"#,
        );
        let session = parse_transcript(Cursor::new(text)).unwrap();
        assert_eq!(
            session.started,
            parse_timestamp("2026-10-05T15:04:35Z").unwrap()
        );
        assert_eq!(session.project.as_deref(), Some("/work/app"));
        assert_eq!(session.model.as_deref(), Some("gemini-3.6-flash"));
        assert_eq!(session.tokens.total(), 14);
    }

    #[test]
    fn metadata_only_and_missing_optional_fields_are_supported() {
        let session = parse_transcript(Cursor::new(
            r#"{"type":"session","timestamp":"2026-10-05T15:04:35Z"}"#,
        ))
        .unwrap();
        assert_eq!(session.tokens, Tokens::default());
        assert_eq!(session.model, None);
        assert_eq!(session.project, None);
        assert_eq!(session.cost_usd, None);
        assert!(parse_transcript(Cursor::new("garbage\n{}")).is_none());
    }

    #[test]
    fn read_errors_reject_partial_sessions() {
        let mut text = HEADER.as_bytes().to_vec();
        text.extend_from_slice(&[0xff, b'\n']);
        assert!(parse_transcript(Cursor::new(text)).is_none());
    }

    #[test]
    fn only_deducts_linked_child_usage() {
        let root = ScratchDir::new("pi-children");
        let project = root.join("project");
        let runs = project.join("runs");
        fs::create_dir_all(&runs).unwrap();
        let path = runs.join("a.jsonl");
        let child = concat!(
            r#"{"type":"session","parentSession":"main","timestamp":"2026-01-01T00:00:00Z"}"#,
            "\n",
            r#"{"type":"message","message":{"usage":{"input":5,"output":2}}}"#
        );
        fs::write(&path, child).unwrap();
        fs::write(runs.join("b.jsonl"), child).unwrap();
        let result = serde_json::json!({"type":"message","message":{"role":"toolResult","usage":{"input":5,"output":2},"details":{"results":[{"sessionFile":path,"usage":{"input":5,"output":2}}]}}});
        fs::write(project.join("main.jsonl"), format!("{HEADER}{result}")).unwrap();
        let read = read_sessions(&root).unwrap();
        assert_eq!(read.sessions.len(), 2);
        assert_eq!(
            read.sessions.iter().map(|s| s.tokens.total()).sum::<u64>(),
            14
        );
    }

    #[test]
    fn reads_nested_logs_and_counts_unreadable_files() {
        let root = ScratchDir::new("pi-reader");
        let project = root.join("--work-app--");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("a.jsonl"),
            format!(
                "{HEADER}{}",
                r#"{"type":"message","message":{"role":"assistant","usage":{"input":10,"output":4,"cacheRead":2}}}"#
            ),
        )
        .unwrap();
        fs::write(project.join("b.jsonl"), HEADER).unwrap();
        fs::write(project.join("bad.jsonl"), "garbage").unwrap();
        fs::write(project.join("ignore.txt"), "garbage").unwrap();
        fs::write(root.join("stray.jsonl"), HEADER).unwrap();
        let artifacts = project.join("subagent-artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        fs::write(artifacts.join("child_transcript.jsonl"), "garbage").unwrap();
        let read = read_sessions(&root).unwrap();
        assert_eq!(read.sessions.len(), 2);
        assert_eq!(read.sessions[0].tokens.total(), 16);
        assert_eq!(read.sessions[1].tokens.total(), 0);
        assert_eq!(read.skipped, 1);
        assert_eq!(read.models_unreadable, 0);
        assert_eq!(
            read_sessions(&root.join("missing")).unwrap().sessions,
            Vec::new(),
            "missing Pi logs are an empty source"
        );
    }

    #[test]
    fn a_session_directory_that_is_a_file_is_an_error() {
        let root = ScratchDir::new("pi-not-directory");
        fs::create_dir_all(&root).unwrap();
        let file = root.join("sessions");
        fs::write(&file, "").unwrap();
        assert!(read_sessions(&file).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_folders_and_files_are_counted_without_losing_sessions() {
        use std::os::unix::fs::PermissionsExt;

        let root = ScratchDir::new("pi-unreadable");
        let project = root.join("--work-app--");
        let locked = project.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(project.join("good.jsonl"), HEADER).unwrap();
        let looping = project.join("loop.jsonl");
        std::os::unix::fs::symlink(&looping, &looping).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let read = read_sessions(&root);

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let read = read.unwrap();
        assert_eq!(read.sessions.len(), 1, "the readable session is kept");
        assert_eq!(read.skipped, 2, "both unreadable entries are counted");
    }

    #[test]
    fn unicode_escaped_records_pass_prefilter() {
        let text = concat!(
            r#"{"type":"\u0073ession","timestamp":"2026-10-05T15:04:35Z","cwd":"/work/esc"}"#,
            "\n",
            r#"{"type":"message","message":{"\u006dodel":"gpt-5.6","\u0075sage":{"input":7,"output":3}}}"#,
            "\n",
        );
        let session = parse_transcript(Cursor::new(text)).unwrap();
        assert_eq!(session.project.as_deref(), Some("/work/esc"));
        assert_eq!(session.model.as_deref(), Some("gpt-5.6"));
        assert_eq!(session.tokens.input, 7);
        assert_eq!(session.tokens.output, 3);
    }

    #[test]
    fn linked_results_and_residual_child_cost_handle_boundaries() {
        // 1. linked_results rejects zero parent, mismatched token sum, and mismatched cost; accepts exact match.
        let mut children = BTreeMap::new();
        let mut parts = Usage::default();
        let zero_parent: Value = serde_json::from_str(
            r#"{"role":"toolResult","usage":{"input":0,"output":0},"details":{"results":[{"usage":{"input":0,"output":0}}]}}"#,
        )
        .unwrap();
        assert!(!linked_results(&zero_parent, &mut children, &mut parts));

        let mismatch_tokens: Value = serde_json::from_str(
            r#"{"role":"toolResult","usage":{"input":10,"output":0,"cost":{"total":1.0}},"details":{"results":[{"usage":{"input":9,"output":0,"cost":{"total":1.0}}}]}}"#,
        )
        .unwrap();
        assert!(!linked_results(&mismatch_tokens, &mut children, &mut parts));

        let mismatch_cost: Value = serde_json::from_str(
            r#"{"role":"toolResult","usage":{"input":10,"output":0,"cost":{"total":2.0}},"details":{"results":[{"usage":{"input":10,"output":0,"cost":{"total":1.0}}}]}}"#,
        )
        .unwrap();
        assert!(!linked_results(&mismatch_cost, &mut children, &mut parts));

        let exact: Value = serde_json::from_str(
            r#"{"role":"toolResult","usage":{"input":10,"output":0,"cost":{"total":2.0}},"details":{"results":[{"model":"p/m:x","sessionFile":"/tmp/c.jsonl","usage":{"input":10,"output":0,"cost":{"total":2.0}}}]}}"#,
        )
        .unwrap();
        assert!(linked_results(&exact, &mut children, &mut parts));
        assert_eq!(children.len(), 1);

        // 2. Nested child with partial recorded cost keeps (full - covered); full covered cost becomes None.
        let root = ScratchDir::new("pi-residual");
        let proj = root.join("proj");
        let nested_dir = proj.join("sub");
        fs::create_dir_all(&nested_dir).unwrap();
        let c1 = nested_dir.join("c1.jsonl");
        let c2 = nested_dir.join("c2.jsonl");
        fs::write(
            &c1,
            format!(
                "{}
{}
",
                r#"{"type":"session","timestamp":"2026-10-05T15:00:00Z","parentSession":"p"}"#,
                r#"{"type":"message","message":{"model":"m","usage":{"input":20,"output":0,"cost":{"total":3.0}}}}"#
            ),
        )
        .unwrap();
        fs::write(
            &c2,
            format!(
                "{}
{}
",
                r#"{"type":"session","timestamp":"2026-10-05T15:00:00Z","parentSession":"p"}"#,
                r#"{"type":"message","message":{"model":"m","usage":{"input":20,"output":0,"cost":{"total":2.0}}}}"#
            ),
        )
        .unwrap();
        fs::write(
            proj.join("parent.jsonl"),
            format!(
                "{HEADER}
{}
{}
",
                serde_json::json!({"type":"message","message":{"role":"toolResult","usage":{"input":10,"output":0,"cost":{"total":2.0}},"details":{"results":[{"model":"m","sessionFile":c1.to_str().unwrap(),"usage":{"input":10,"output":0,"cost":{"total":2.0}}}]}}}),
                serde_json::json!({"type":"message","message":{"role":"toolResult","usage":{"input":10,"output":0,"cost":{"total":2.0}},"details":{"results":[{"model":"m","sessionFile":c2.to_str().unwrap(),"usage":{"input":10,"output":0,"cost":{"total":2.0}}}]}}}),
            ),
        )
        .unwrap();
        let read = read_sessions(&root).unwrap();
        let costs: Vec<Option<f64>> = read.sessions.iter().map(|s| s.cost_usd).collect();
        assert!(
            costs.contains(&Some(1.0)),
            "partial residual cost is full - covered: {costs:?}"
        );
        assert!(
            costs.contains(&None),
            "zero residual cost becomes None: {costs:?}"
        );
    }

    proptest! {
        #[test]
        fn parser_never_panics(text in ".*") {
            let _ = parse_transcript(Cursor::new(text));
        }
    }
}
