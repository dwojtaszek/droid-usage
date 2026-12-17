//! Reader for Cursor Agent CLI sessions under `~/.cursor/chats`.
//!
//! Each top-level chat lives at `<root>/<workspace-hash>/<session-id>/store.db` with an optional
//! sibling `meta.json` holding `cwd`. Subagent stores live beside top-level stores and carry
//! `subagentInfo` in `meta['0']`; they are skipped so child runs are not double-counted.
//! Cursor Agent CLI does not record local token counts or USD costs, so sessions report zero usage.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;

use jiff::Timestamp;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::files::{files_at_depth, map_ordered_parallel};
use crate::model::{Read, Session, Source, Tokens};

/// Outcome of decoding a `store.db` `meta['0']` hex-encoded JSON payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreMeta {
    /// A top-level Cursor Agent session.
    Session {
        /// When the session started (UTC).
        started: Timestamp,
        /// Last model recorded for the session, when present.
        model: Option<String>,
    },
    /// A child subagent store, skipped so parent sessions are not double-counted.
    Subagent,
}

/// Reads every top-level Cursor Agent CLI session under `root` (`~/.cursor/chats`).
/// A missing chats directory is normal when Cursor Agent has not been used.
///
/// # Errors
///
/// Returns an error when `root` exists but cannot be searched.
pub fn read_sessions(root: &Path) -> io::Result<Read> {
    let found = match files_at_depth(root, "store.db", 2) {
        Ok(found) => found,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Read::default()),
        Err(error) => return Err(error),
    };
    let mut read = Read {
        skipped: found.unreadable,
        ..Read::default()
    };
    let store_paths: Vec<_> = found
        .files
        .into_iter()
        .filter(|path| path.file_name() == Some(OsStr::new("store.db")))
        .collect();
    let parsed = map_ordered_parallel(&store_paths, |path| match read_store(path) {
        Some(StoreMeta::Session { started, model }) => {
            let project = fs::read_to_string(path.with_file_name("meta.json"))
                .ok()
                .and_then(|text| parse_project(&text));
            Some(Some(Session {
                source: Source::Cursor,
                started,
                project,
                model,
                // shortcut: Cursor Agent CLI store.db does not record token counts or costs locally; upgrade if Cursor starts persisting exact token usage.
                tokens: Tokens::default(),
                cost_usd: None,
            }))
        }
        Some(StoreMeta::Subagent) => Some(None),
        None => None,
    });
    for outcome in parsed {
        match outcome {
            Some(Some(session)) => read.sessions.push(session),
            Some(None) => {}
            None => read.skipped += 1,
        }
    }
    Ok(read)
}

fn read_store(path: &Path) -> Option<StoreMeta> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let hex: String = conn
        .query_row("SELECT value FROM meta WHERE key = '0'", [], |row| {
            row.get(0)
        })
        .ok()?;
    decode_meta(&hex)
}

/// Decodes a hex-encoded UTF-8 JSON blob from `store.db`'s `meta['0']` row.
#[must_use]
pub fn decode_meta(hex: &str) -> Option<StoreMeta> {
    let bytes = decode_hex(hex.trim())?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    if !value["subagentInfo"].is_null() {
        return Some(StoreMeta::Subagent);
    }
    let millis = value["createdAt"].as_i64()?;
    let started = Timestamp::from_millisecond(millis).ok()?;
    let model = value["lastUsedModel"]
        .as_str()
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    Some(StoreMeta::Session { started, model })
}

/// Reads the project directory (`cwd`) from a sibling `meta.json` document.
#[must_use]
pub fn parse_project(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    value["cwd"]
        .as_str()
        .filter(|cwd| !cwd.is_empty())
        .map(str::to_owned)
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    let (pairs, remainder) = hex.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(pairs.len());
    for &[hi, lo] in pairs {
        out.push(hex_nibble(hi)? * 16 + hex_nibble(lo)?);
    }
    Some(out)
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::proptest;

    use super::*;
    use crate::testing::ScratchDir;

    fn encode_hex(text: &str) -> String {
        let mut out = String::with_capacity(text.len() * 2);
        for byte in text.as_bytes() {
            use std::fmt::Write;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    fn write_store_db(path: &Path, meta_json: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        let _ = conn
            .execute(
                "INSERT INTO meta (key, value) VALUES ('0', ?1)",
                [encode_hex(meta_json)],
            )
            .unwrap();
    }

    #[test]
    fn decode_meta_parses_top_level_session_and_detects_subagents() {
        let top =
            encode_hex(r#"{"agentId":"a1","createdAt":1795807484396,"lastUsedModel":"grok-4.6"}"#);
        assert_eq!(
            decode_meta(&top),
            Some(StoreMeta::Session {
                started: Timestamp::from_millisecond(1_795_807_484_396).unwrap(),
                model: Some("grok-4.6".to_owned()),
            })
        );

        let sub = encode_hex(
            r#"{"agentId":"s1","createdAt":1795807484396,"subagentInfo":{"parent":"a1"}}"#,
        );
        assert_eq!(decode_meta(&sub), Some(StoreMeta::Subagent));
    }

    #[test]
    fn decode_meta_handles_uppercase_hex_and_rejects_invalid_inputs() {
        let upper = encode_hex(r#"{"createdAt":1795807484396,"lastUsedModel":""}"#).to_uppercase();
        assert_eq!(
            decode_meta(&upper),
            Some(StoreMeta::Session {
                started: Timestamp::from_millisecond(1_795_807_484_396).unwrap(),
                model: None,
            })
        );
        assert_eq!(decode_meta("abc"), None, "odd-length hex is rejected");
        assert_eq!(decode_meta("zz"), None, "non-hex bytes are rejected");
        assert_eq!(
            decode_meta(&encode_hex(r#"{"lastUsedModel":"x"}"#)),
            None,
            "missing createdAt is rejected"
        );
    }

    #[test]
    fn parse_project_reads_non_empty_cwd() {
        assert_eq!(
            parse_project(r#"{"cwd":"/work/app","hasConversation":true}"#).as_deref(),
            Some("/work/app")
        );
        assert_eq!(parse_project(r#"{"cwd":""}"#), None);
        assert_eq!(parse_project("{bad"), None);
    }

    #[test]
    fn missing_root_returns_empty_read() {
        let root = ScratchDir::new("cursor-missing");
        let read = read_sessions(&root).unwrap();
        assert_eq!(read.sessions, []);
        assert_eq!(read.skipped, 0);
    }

    #[test]
    fn non_directory_root_is_an_error() {
        let root = ScratchDir::new("cursor-file-root");
        fs::write(&root, "not a directory").unwrap();
        assert!(read_sessions(&root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_workspace_folder_is_counted_as_skipped() {
        use std::os::unix::fs::PermissionsExt;

        let root = ScratchDir::new("cursor-locked-dir");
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
    fn read_sessions_reads_top_level_skips_subagents_and_counts_corrupt_stores() {
        let root = ScratchDir::new("cursor-read");
        let session_dir = root.join("ws-1/sess-1");
        write_store_db(
            &session_dir.join("store.db"),
            r#"{"createdAt":1795807484396,"lastUsedModel":"grok-4.6"}"#,
        );
        fs::write(
            session_dir.join("meta.json"),
            r#"{"cwd":"/work/zipper","hasConversation":true}"#,
        )
        .unwrap();

        let subagent_dir = root.join("ws-1/sub-1");
        write_store_db(
            &subagent_dir.join("store.db"),
            r#"{"createdAt":1795807484999,"subagentInfo":{"parent":"sess-1"}}"#,
        );

        let corrupt_dir = root.join("ws-1/corrupt");
        fs::create_dir_all(&corrupt_dir).unwrap();
        fs::write(corrupt_dir.join("store.db"), "not a sqlite database").unwrap();

        // A file that merely ends with `store.db` is not a real store.db and must be ignored.
        fs::write(root.join("ws-1/sess-1/other-store.db"), "ignored").unwrap();

        let read = read_sessions(&root).unwrap();
        assert_eq!(read.sessions.len(), 1);
        assert_eq!(read.skipped, 1);
        let session = &read.sessions[0];
        assert_eq!(session.source, Source::Cursor);
        assert_eq!(session.started.as_millisecond(), 1_795_807_484_396);
        assert_eq!(session.project.as_deref(), Some("/work/zipper"));
        assert_eq!(session.model.as_deref(), Some("grok-4.6"));
        assert_eq!(session.tokens, Tokens::default());
        assert_eq!(session.cost_usd, None);
    }

    proptest! {
        #[test]
        fn arbitrary_meta_and_project_text_never_panics(text in ".*") {
            let _ = decode_meta(&text);
            let _ = parse_project(&text);
        }
    }
}
