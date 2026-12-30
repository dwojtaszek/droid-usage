//! Desktop Antigravity transcripts, separate from the CLI.
use crate::files::{LineError, files_at_depth, for_each_matching_json_line, open_buffered};
use crate::model::{Parts, Read, Session, Source, Tokens, Usage, parse_timestamp};
use jiff::Timestamp;
use std::io::{self, BufRead};
use std::ops::ControlFlow;
use std::path::Path;

/// Read desktop transcripts.
///
/// # Errors
/// Returns an error if the brain directory cannot be read.
pub fn read_sessions(root: &Path) -> io::Result<Read> {
    read_sessions_with_parts(root, &mut Parts::default())
}

pub(crate) fn read_sessions_with_parts(root: &Path, details: &mut Parts) -> io::Result<Read> {
    if !root.join("brain").try_exists()? {
        return Ok(Read::default());
    }
    let found = files_at_depth(&root.join("brain"), "transcript.jsonl", 3)?;
    let mut read = Read {
        skipped: found.unreadable,
        ..Read::default()
    };
    for path in found.files {
        if !path.ends_with(".system_generated/logs/transcript.jsonl") {
            continue;
        }
        let mut usage = Usage::default();
        let Some((started, tokens)) = open_buffered(&path)
            .ok()
            .and_then(|reader| scan_antigravity(reader, &mut usage))
        else {
            read.skipped += 1;
            continue;
        };
        read.push_usage(
            details,
            Session {
                source: Source::Antigravity,
                started,
                project: None,
                model: None,
                tokens,
                cost_usd: None,
            },
            usage,
        );
    }
    Ok(read)
}

fn scan_antigravity(reader: impl BufRead, usage: &mut Usage) -> Option<(Timestamp, Tokens)> {
    let mut started: Option<Timestamp> = None;
    let mut tokens = Tokens::default();
    let completed = for_each_matching_json_line(
        reader,
        LineError::Abort,
        &["created_at", "_tokens"],
        |value| {
            if let Some(at) = value["created_at"].as_str().and_then(parse_timestamp) {
                started = Some(started.map_or(at, |first| first.min(at)));
            }
            let turn = Tokens {
                input: value["input_tokens"].as_u64().unwrap_or(0),
                output: value["output_tokens"].as_u64().unwrap_or(0),
                cache_read: value["cache_read_tokens"].as_u64().unwrap_or(0),
                cache_write: 0,
            };
            tokens.add(&turn);
            usage.add(value["model"].as_str(), turn, None);
            ControlFlow::Continue(())
        },
    );
    completed
        .then_some(started)
        .flatten()
        .map(|started| (started, tokens))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::ScratchDir;

    #[test]
    fn reads_transcripts_ignores_unrelated_and_counts_unusable() {
        let dir = ScratchDir::new("antigravity");
        assert_eq!(read_sessions(&dir).unwrap().sessions.len(), 0);

        let valid = dir.join("brain/conv1/.system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(valid.parent().unwrap()).unwrap();
        std::fs::write(
            &valid,
            concat!(
                r#"{"created_at":"2026-01-02T00:00:00Z","model":"m1","input_tokens":10,"output_tokens":5,"cache_read_tokens":2}"#,
                "
",
                r#"{"created_at":"2026-01-01T00:00:00Z","model":"m2","input_tokens":3,"output_tokens":1}"#,
                "
",
            ),
        )
        .unwrap();

        let empty = dir.join("brain/conv2/.system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(empty.parent().unwrap()).unwrap();
        std::fs::write(
            &empty,
            "not json
",
        )
        .unwrap();

        let unrelated = dir.join("brain/conv3/other/logs/transcript.jsonl");
        std::fs::create_dir_all(unrelated.parent().unwrap()).unwrap();
        std::fs::write(&unrelated, r#"{"created_at":"2026-01-01T00:00:00Z"}"#).unwrap();

        #[cfg(unix)]
        let locked = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("brain/locked");
            std::fs::create_dir_all(&p).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
            p
        };
        let read = read_sessions(&dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let read = read.unwrap();
        assert_eq!(read.sessions.len(), 1);
        assert_eq!(read.skipped, if cfg!(unix) { 2 } else { 1 });
        assert_eq!(read.sessions[0].tokens.total(), 21);
        assert_eq!(
            read.sessions[0].started,
            parse_timestamp("2026-01-01T00:00:00Z").unwrap()
        );
    }
}
