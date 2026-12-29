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
