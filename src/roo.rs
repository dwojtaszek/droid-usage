//! Roo Code task summaries.
use crate::files::files_at_depth;
use crate::model::{Read, Session, Source, Tokens};
use jiff::Timestamp;
use serde_json::Value;
use std::{io, path::Path};

/// Read the task summary once, without also adding its API request events.
///
/// # Errors
/// Returns an error when the tasks folder cannot be opened.
pub fn read_sessions(root: &Path) -> io::Result<Read> {
    if !root.try_exists()? {
        return Ok(Read::default());
    }
    let found = files_at_depth(root, "history_item.json", 1)?;
    let mut read = Read {
        skipped: found.unreadable,
        ..Read::default()
    };
    for file in found.files {
        match std::fs::read(file).ok().and_then(|b| parse(&b)) {
            Some(s) => read.sessions.push(s),
            None => read.skipped += 1,
        }
    }
    Ok(read)
}

fn parse(bytes: &[u8]) -> Option<Session> {
    let d: Value = serde_json::from_slice(bytes).ok()?;
    let tokens = Tokens {
        input: d["tokensIn"].as_u64()?,
        output: d["tokensOut"].as_u64()?,
        cache_read: d["cacheReads"].as_u64().unwrap_or_default(),
        cache_write: d["cacheWrites"].as_u64().unwrap_or_default(),
    };
    Some(Session {
        source: Source::Roo,
        started: Timestamp::from_millisecond(d["ts"].as_i64()?).ok()?,
        project: d["workspace"].as_str().map(str::to_owned),
        model: None,
        tokens,
        cost_usd: d["totalCost"]
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_task_totals() {
        let s=super::parse(br#"{"ts":1700000000000,"tokensIn":1,"tokensOut":2,"cacheReads":3,"cacheWrites":4,"totalCost":0.5}"#).unwrap();
        assert_eq!(s.tokens.total(), 10);
        assert_eq!(s.cost_usd, Some(0.5));
    }
}
