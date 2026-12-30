//! Gemini CLI chat exports.
use crate::files::files_at_depth;
use crate::model::{Parts, Read, Session, Source, Tokens, Usage, parse_timestamp};
use serde_json::Value;
use std::{io, path::Path};

/// Read chat JSON, excluding unrelated project metadata.
///
/// # Errors
/// Returns an error if the temporary projects directory is unreadable.
pub fn read_sessions(root: &Path) -> io::Result<Read> {
    read_sessions_with_parts(root, &mut Parts::default())
}

pub(crate) fn read_sessions_with_parts(root: &Path, details: &mut Parts) -> io::Result<Read> {
    if !root.try_exists()? {
        return Ok(Read::default());
    }
    let found = files_at_depth(root, ".json", 2)?;
    let mut read = Read {
        skipped: found.unreadable,
        ..Read::default()
    };
    let mut ids = std::collections::BTreeSet::new();
    let mut sessions = std::collections::BTreeMap::new();
    for file in found.files {
        if !file.parent().is_some_and(|p| p.ends_with("chats")) {
            continue;
        }
        let Some((id, session, usage)) = std::fs::read(file).ok().and_then(|b| parse(&b, &mut ids))
        else {
            read.skipped += 1;
            continue;
        };
        let (current, parts) = sessions.entry(id).or_insert_with(|| {
            (
                Session {
                    tokens: Tokens::default(),
                    ..session.clone()
                },
                Usage::default(),
            )
        });
        current.started = current.started.min(session.started);
        current.tokens.add(&session.tokens);
        parts.merge(usage);
    }
    for (session, usage) in sessions.into_values() {
        read.push_usage(details, session, usage);
    }
    Ok(read)
}

fn parse(
    bytes: &[u8],
    ids: &mut std::collections::BTreeSet<String>,
) -> Option<(String, Session, Usage)> {
    let d: Value = serde_json::from_slice(bytes).ok()?;
    let mut fresh = std::collections::BTreeSet::new();
    let mut tokens = Tokens::default();
    let mut usage = Usage::default();
    for msg in d["messages"].as_array()? {
        let u = &msg["tokens"];
        if u.is_null() {
            continue;
        }
        if let Some(id) = msg["id"].as_str()
            && (ids.contains(id) || !fresh.insert(id.to_owned()))
        {
            continue;
        }
        let cache_read = u["cached"].as_u64().unwrap_or_default();
        let Some(input) = u["input"].as_u64().and_then(|n| n.checked_sub(cache_read)) else {
            continue;
        };
        let Some(output) = u["output"]
            .as_u64()
            .and_then(|n| n.checked_add(u["thoughts"].as_u64().unwrap_or(0)))
            .and_then(|n| n.checked_add(u["tool"].as_u64().unwrap_or(0)))
        else {
            continue;
        };
        let turn = Tokens {
            input,
            cache_read,
            cache_write: 0,
            output,
        };
        tokens.add(&turn);
        usage.add(msg["model"].as_str(), turn, None);
    }
    let id = d["sessionId"].as_str()?.to_owned();
    let started = parse_timestamp(d["startTime"].as_str()?)?;
    ids.append(&mut fresh);
    Some((
        id,
        Session {
            source: Source::Gemini,
            started,
            project: None,
            model: None,
            tokens,
            cost_usd: None,
        },
        usage,
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn cached_input_and_thoughts_count_once() {
        let (_,s,_)=super::parse(br#"{"sessionId":"a","startTime":"2026-01-01T00:00:00Z","messages":[{"tokens":{"input":10,"cached":6,"thoughts":3,"output":2}}]}"#,&mut std::collections::BTreeSet::new()).unwrap();
        assert_eq!((s.tokens.input, s.tokens.total()), (4, 15));
    }

    #[test]
    fn malformed_turn_is_skipped_without_dropping_segment() {
        let (_, s, _) = super::parse(
            br#"{"sessionId":"a","startTime":"2026-01-01T00:00:00Z","messages":[{"tokens":{"input":2,"cached":9,"output":1}},{"tokens":{"input":10,"cached":6,"output":2}}]}"#,
            &mut std::collections::BTreeSet::new(),
        )
        .unwrap();
        assert_eq!((s.tokens.input, s.tokens.total()), (4, 12));
    }

    #[test]
    fn reads_and_merges_chat_segments_skipping_unrelated_and_corrupt() {
        let dir = crate::testing::ScratchDir::new("gemini");
        assert_eq!(super::read_sessions(&dir).unwrap().sessions.len(), 0);

        let chats = dir.join("proj/chats");
        std::fs::create_dir_all(&chats).unwrap();
        std::fs::write(
            chats.join("a.json"),
            r#"{"sessionId":"s1","startTime":"2026-01-02T00:00:00Z","messages":[{"id":"m1","model":"g","tokens":{"input":10,"cached":2,"output":3}},{"id":"m1","model":"g","tokens":{"input":10,"cached":2,"output":3}}]}"#,
        )
        .unwrap();
        std::fs::write(
            chats.join("b.json"),
            r#"{"sessionId":"s1","startTime":"2026-01-01T00:00:00Z","messages":[{"id":"m1","model":"g","tokens":{"input":10,"cached":2,"output":3}},{"id":"m2","model":"g","tokens":{"input":5,"cached":0,"output":1}}]}"#,
        )
        .unwrap();
        std::fs::write(chats.join("bad.json"), "{").unwrap();

        let other = dir.join("proj/meta");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("x.json"), "{").unwrap();

        #[cfg(unix)]
        let locked = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("locked");
            std::fs::create_dir_all(&p).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
            p
        };
        let read = super::read_sessions(&dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let read = read.unwrap();
        assert_eq!(read.sessions.len(), 1);
        assert_eq!(read.skipped, if cfg!(unix) { 2 } else { 1 });
        assert_eq!(read.sessions[0].tokens.total(), 19);
        assert_eq!(
            read.sessions[0].started,
            crate::model::parse_timestamp("2026-01-01T00:00:00Z").unwrap()
        );
    }
}
