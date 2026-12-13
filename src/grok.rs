//! Reader for Grok Build sessions under `~/.grok/sessions`.
//!
//! Each session lives at `<root>/<url-encoded-cwd>/<session-id>/summary.json`.
//! Grok Build does not record local token counts or USD costs, so sessions report zero usage.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;

use serde_json::Value;

use crate::files::files_at_depth;
use crate::model::{Read, Session, Source, Tokens, parse_timestamp};

/// Reads every Grok Build session under `root` (`~/.grok/sessions`).
/// A missing sessions directory is normal when Grok Build has not been used.
///
/// # Errors
///
/// Returns an error when `root` exists but cannot be searched.
pub fn read_sessions(root: &Path) -> io::Result<Read> {
    let found = match files_at_depth(root, "summary.json", 2) {
        Ok(found) => found,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Read::default()),
        Err(error) => return Err(error),
    };
    let mut read = Read {
        skipped: found.unreadable,
        ..Read::default()
    };
    for path in found.files {
        if path.file_name() != Some(OsStr::new("summary.json")) {
            continue;
        }
        match fs::read_to_string(&path)
            .ok()
            .as_deref()
            .and_then(parse_summary)
        {
            Some(session) => read.sessions.push(session),
            None => read.skipped += 1,
        }
    }
    Ok(read)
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
        // shortcut: Grok Build summary.json does not record token counts or costs locally; upgrade if Grok starts persisting exact token usage.
        tokens: Tokens::default(),
        cost_usd: None,
    })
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

    proptest! {
        #[test]
        fn arbitrary_summary_text_never_panics(text in ".*") {
            let _ = parse_summary(&text);
        }
    }
}
