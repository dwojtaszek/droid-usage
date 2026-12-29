//! Kiro session metadata. Credits are a separate unit from USD.
use crate::files::files_at_depth;
use crate::model::{Read, Session, Source, Tokens, parse_timestamp};
use serde_json::Value;
use std::{io, path::Path};

/// Read one summary per session, ignoring paired message streams.
///
/// # Errors
/// Returns an error for an inaccessible session directory.
pub fn read_sessions(root: &Path) -> io::Result<Read> {
    read_sessions_with_credits(root, &mut Vec::new())
}

pub(crate) fn read_sessions_with_credits(
    root: &Path,
    credits: &mut Vec<Option<f64>>,
) -> io::Result<Read> {
    if !root.try_exists()? {
        return Ok(Read::default());
    }
    let found = files_at_depth(root, ".json", 1)?;
    let mut read = Read {
        skipped: found.unreadable,
        ..Read::default()
    };
    for file in found.files {
        match std::fs::read(file).ok().and_then(|b| parse(&b)) {
            Some((s, credit)) => {
                read.sessions.push(s);
                credits.push(Some(credit));
            }
            None => read.skipped += 1,
        }
    }
    Ok(read)
}

fn parse(bytes: &[u8]) -> Option<(Session, f64)> {
    let d: Value = serde_json::from_slice(bytes).ok()?;
    let mut credits = 0.0;
    let mut tokens = Tokens::default();
    for turn in d["session_state"]["conversation_metadata"]["user_turn_metadatas"].as_array()? {
        if let Some(meters) = turn["metering_usage"].as_array() {
            credits += meters
                .iter()
                .filter(|v| v["unit"] == "credit")
                .filter_map(|v| v["value"].as_f64())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .sum::<f64>();
        }
        tokens.add(&Tokens {
            input: turn["input_token_count"].as_u64().unwrap_or_default(),
            output: turn["output_token_count"].as_u64().unwrap_or_default(),
            ..Tokens::default()
        });
    }
    Some((
        Session {
            source: Source::Kiro,
            started: parse_timestamp(d["created_at"].as_str()?)?,
            project: d["cwd"].as_str().map(str::to_owned),
            model: None,
            tokens,
            cost_usd: None,
        },
        credits,
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn credits_are_not_dollars() {
        let (s,credits)=super::parse(br#"{"created_at":"2026-01-01T00:00:00Z","session_state":{"conversation_metadata":{"user_turn_metadatas":[{"input_token_count":0,"metering_usage":[{"unit":"credit","value":2.5}]}]}}}"#).unwrap();
        assert_eq!(s.cost_usd, None);
        assert!((credits - 2.5).abs() < f64::EPSILON);
    }
}
