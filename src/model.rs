//! Types shared by the readers, the prices, and the report.

use std::collections::BTreeMap;
use std::fmt;

use jiff::Timestamp;
use jiff::civil::Date;

/// Where a session was recorded. Update [`Source::ALL`] when adding a variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    /// Droid CLI sessions under `~/.factory/sessions`.
    Droid,
    /// `OpenCode` sessions in its `SQLite` database.
    OpenCode,
    /// agy (Antigravity CLI) conversations.
    Agy,
    /// Codex CLI rollout logs under `~/.codex`.
    Codex,
    /// Pi sessions under `~/.pi/agent/sessions`.
    Pi,
    /// Cursor Agent CLI sessions under `~/.cursor/chats`.
    Cursor,
    /// Grok Build sessions under `~/.grok/sessions`.
    Grok,
    /// Claude Code sessions under `~/.claude/projects`.
    Claude,
    /// Gemini sessions.
    Gemini,
    /// Hermes sessions.
    Hermes,
    /// Kiro sessions.
    Kiro,
    /// Roo sessions.
    Roo,
    /// Antigravity sessions.
    Antigravity,
    /// Amp sessions.
    Amp,
}

impl Source {
    /// Every supported source, in canonical read order.
    pub const ALL: [Self; 14] = [
        Self::Droid,
        Self::OpenCode,
        Self::Agy,
        Self::Codex,
        Self::Pi,
        Self::Cursor,
        Self::Grok,
        Self::Claude,
        Self::Gemini,
        Self::Hermes,
        Self::Kiro,
        Self::Roo,
        Self::Antigravity,
        Self::Amp,
    ];

    /// Canonical lowercase name of this source, used in warnings and reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Droid => "droid",
            Self::OpenCode => "opencode",
            Self::Agy => "agy",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::Cursor => "cursor",
            Self::Grok => "grok",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Hermes => "hermes",
            Self::Kiro => "kiro",
            Self::Roo => "roo",
            Self::Antigravity => "antigravity",
            Self::Amp => "amp",
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Token counts for one session. Reasoning tokens are not tracked; each source reports them differently.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tokens {
    /// Prompt tokens that were not served from cache.
    pub input: u64,
    /// Completion tokens.
    pub output: u64,
    /// Prompt tokens served from cache.
    pub cache_read: u64,
    /// Prompt tokens written to cache.
    pub cache_write: u64,
}

impl Tokens {
    pub(crate) const fn difference(self, prior: &Self) -> Self {
        Self {
            input: self.input.saturating_sub(prior.input),
            output: self.output.saturating_sub(prior.output),
            cache_read: self.cache_read.saturating_sub(prior.cache_read),
            cache_write: self.cache_write.saturating_sub(prior.cache_write),
        }
    }

    /// All four counts added together, stopping at `u64::MAX`.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// Adds `other` to these counts, stopping each count at `u64::MAX`.
    pub const fn add(&mut self, other: &Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
    }
}

/// A count as `f64`, rounded the way `as` rounds. Each 32-bit half converts exactly with `f64::from`, so this needs no `as` cast.
pub(crate) fn count_f64(count: u64) -> f64 {
    // Both halves fit in 32 bits, so the fallbacks never run.
    let high = u32::try_from(count >> 32).unwrap_or(u32::MAX);
    let low = u32::try_from(count & u64::from(u32::MAX)).unwrap_or(u32::MAX);
    f64::from(high) * 4_294_967_296.0 + f64::from(low)
}

/// One coding session, as read from its source.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    /// Where the session was recorded.
    pub source: Source,
    /// When the session started (UTC).
    pub started: Timestamp,
    /// Project directory, when the source records one.
    pub project: Option<String>,
    /// Model name, when the source records one.
    pub model: Option<String>,
    /// Token counts.
    pub tokens: Tokens,
    /// Cost in USD: the source's recorded cost if it has one, else an estimate from the price table. `None` when neither exists.
    pub cost_usd: Option<f64>,
}

/// Sessions found by one reader, plus what could not be read.
#[derive(Debug, Default)]
pub struct Read {
    /// Sessions that were read.
    pub sessions: Vec<Session>,
    /// Entries that looked like sessions but could not be read.
    pub skipped: usize,
    /// Sessions read without a model name because their model lookup failed. They still count, with no model.
    pub models_unreadable: usize,
}

/// Aggregate turns by model and whether they already have a recorded cost.
#[derive(Default)]
pub(crate) struct Usage(BTreeMap<(Option<String>, bool), (Tokens, f64)>);

impl Usage {
    pub(crate) fn merge(&mut self, other: Self) {
        for ((model, recorded), (tokens, cost)) in other.0 {
            self.add(model.as_deref(), tokens, recorded.then_some(cost));
        }
    }
    pub(crate) fn add(&mut self, model: Option<&str>, tokens: Tokens, cost: Option<f64>) {
        if tokens.total() == 0 && cost.is_none() {
            return;
        }
        let entry = self
            .0
            .entry((model.map(str::to_owned), cost.is_some()))
            .or_default();
        entry.0.add(&tokens);
        entry.1 += cost.unwrap_or_default();
    }
}

pub(crate) type Parts = BTreeMap<usize, Vec<Session>>;

impl Read {
    pub(crate) fn push_usage(&mut self, details: &mut Parts, mut session: Session, usage: Usage) {
        let mut parts = Vec::new();
        for ((model, recorded), (tokens, cost)) in usage.0 {
            parts.push(Session {
                model: model.or_else(|| session.model.clone()),
                tokens,
                cost_usd: recorded.then_some(cost),
                ..session.clone()
            });
        }
        if let Some(first) = parts.first() {
            session.model.clone_from(&first.model);
            if parts.len() > 1 {
                let _ = details.insert(self.sessions.len(), parts);
            }
        }
        self.sessions.push(session);
    }
}

/// Adds one source's sessions to `sessions`. Returns a warning when the source could not be read or skipped entries.
pub fn add_source<E: fmt::Display>(
    name: &str,
    result: Result<Read, E>,
    sessions: &mut Vec<Session>,
) -> Option<String> {
    match result {
        Ok(read) => {
            let mut notes = Vec::new();
            if read.skipped > 0 {
                notes.push(format!("skipped {} unreadable entries", read.skipped));
            }
            if read.models_unreadable > 0 {
                notes.push(format!(
                    "could not read the model of {} sessions",
                    read.models_unreadable
                ));
            }
            sessions.extend(read.sessions);
            (!notes.is_empty()).then(|| format!("{name}: {}", notes.join("; ")))
        }
        Err(err) => Some(format!("{name}: {err}")),
    }
}

/// Keeps only the sessions that started on or after `since`, compared as UTC dates. A session at exactly UTC midnight of `since` is kept.
pub fn retain_since(sessions: &mut Vec<Session>, since: Date) {
    sessions.retain(|session| session.started.to_zoned(jiff::tz::TimeZone::UTC).date() >= since);
}

/// Formats a UTC timestamp at whole-second RFC 3339 precision (`YYYY-MM-DDTHH:MM:SSZ`).
#[must_use]
pub(crate) fn format_utc_timestamp(timestamp: Timestamp) -> String {
    timestamp.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Parses an RFC 3339 timestamp into UTC. Leap seconds use Jiff's mapping to second 59.
#[must_use]
pub fn parse_timestamp(text: &str) -> Option<Timestamp> {
    // Jiff also parses ISO 8601 forms outside the session readers' RFC 3339 format.
    let [
        _,
        _,
        _,
        _,
        b'-',
        _,
        _,
        b'-',
        _,
        _,
        b'T' | b't' | b' ',
        _,
        _,
        b':',
        _,
        _,
        b':',
        _,
        _,
        rest @ ..,
    ] = text.as_bytes()
    else {
        return None;
    };
    let (zone, fraction_digits) = if let Some(fraction) = rest.strip_prefix(b".") {
        let end = fraction.iter().position(|byte| !byte.is_ascii_digit())?;
        if end == 0 {
            return None;
        }
        (fraction.get(end..)?, end)
    } else {
        (rest, 0)
    };
    if !matches!(
        zone,
        [b'Z' | b'z']
            | [b'+' | b'-', b'0'..=b'1', b'0'..=b'9', b':', _, _]
            | [b'+' | b'-', b'2', b'0'..=b'3', b':', _, _]
    ) {
        return None;
    }
    if let 0..=9 = fraction_digits {
        text.parse().ok()
    } else {
        // Keep the first nine fractional digits, as the old reader did.
        let nanos = text.get(..29)?;
        let offset = text.get(20 + fraction_digits..)?;
        format!("{nanos}{offset}").parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    #[test]
    fn counts_convert_to_f64_with_correct_rounding() {
        // Exact values, and the rounding `as` would give: 2^53 + 1 is a tie that rounds to even, and u64::MAX rounds up to 2^64.
        assert_eq!(count_f64(0).to_bits(), 0.0_f64.to_bits());
        assert_eq!(
            count_f64(12_345_678_901).to_bits(),
            12_345_678_901.0_f64.to_bits()
        );
        assert_eq!(count_f64(1 << 32).to_bits(), 4_294_967_296.0_f64.to_bits());
        assert_eq!(
            count_f64(1 << 53).to_bits(),
            9_007_199_254_740_992.0_f64.to_bits()
        );
        assert_eq!(
            count_f64((1 << 53) + 1).to_bits(),
            9_007_199_254_740_992.0_f64.to_bits()
        );
        assert_eq!(
            count_f64(u64::MAX).to_bits(),
            18_446_744_073_709_551_616.0_f64.to_bits()
        );
    }

    #[test]
    fn usage_merge_and_push_usage_preserve_models() {
        let mut a = Usage::default();
        a.add(
            Some("m1"),
            Tokens {
                input: 10,
                ..Tokens::default()
            },
            None,
        );
        let mut b = Usage::default();
        b.add(
            Some("m2"),
            Tokens {
                input: 20,
                ..Tokens::default()
            },
            Some(1.0),
        );
        a.merge(b);
        let mut read = Read::default();
        let mut parts = Parts::default();
        read.push_usage(
            &mut parts,
            Session {
                source: Source::Gemini,
                started: parse_timestamp("2026-01-01T00:00:00Z").unwrap(),
                project: None,
                model: Some("fallback".to_owned()),
                tokens: Tokens {
                    input: 30,
                    ..Tokens::default()
                },
                cost_usd: None,
            },
            a,
        );
        assert_eq!(parts.get(&0).map(Vec::len), Some(2));
        assert_eq!(parts[&0][0].model.as_deref(), Some("m1"));
        assert_eq!(parts[&0][1].model.as_deref(), Some("m2"));
    }

    #[test]
    fn tokens_total_and_add() {
        let mut tokens = Tokens {
            input: 1,
            output: 2,
            cache_read: 3,
            cache_write: 4,
        };
        assert_eq!(
            tokens.total(),
            10,
            "the token total sums all four token kinds"
        );
        tokens.add(&Tokens {
            input: 10,
            output: 20,
            cache_read: 30,
            cache_write: 40,
        });
        assert_eq!(
            tokens,
            Tokens {
                input: 11,
                output: 22,
                cache_read: 33,
                cache_write: 44
            },
            "adding token counts sums each kind separately"
        );
    }

    #[test]
    fn token_sums_stop_at_the_maximum_instead_of_overflowing() {
        let full = Tokens {
            input: u64::MAX,
            output: u64::MAX,
            cache_read: u64::MAX,
            cache_write: u64::MAX,
        };
        assert_eq!(
            full.total(),
            u64::MAX,
            "a total larger than u64::MAX stops at u64::MAX"
        );
        let mut tokens = Tokens {
            input: u64::MAX,
            ..Tokens::default()
        };
        tokens.add(&Tokens {
            input: 1,
            ..Tokens::default()
        });
        assert_eq!(
            tokens.input,
            u64::MAX,
            "adding past u64::MAX stops at u64::MAX"
        );
    }

    fn one_session() -> Session {
        Session {
            source: Source::Agy,
            started: parse_timestamp("2026-10-25T00:00:00Z").unwrap(),
            project: None,
            model: None,
            tokens: Tokens::default(),
            cost_usd: None,
        }
    }

    #[test]
    fn a_readable_source_adds_its_sessions_and_warns_only_about_skips() {
        let mut sessions = Vec::new();
        let clean = Read {
            sessions: vec![one_session()],
            ..Read::default()
        };
        assert_eq!(
            add_source::<io::Error>("agy", Ok(clean), &mut sessions),
            None,
            "a readable source with no skips adds no warning"
        );
        assert_eq!(
            sessions.len(),
            1,
            "the readable source session is added to the list"
        );

        let skipped = Read {
            sessions: vec![one_session()],
            skipped: 2,
            ..Read::default()
        };
        assert_eq!(
            add_source::<io::Error>("agy", Ok(skipped), &mut sessions),
            Some("agy: skipped 2 unreadable entries".to_owned()),
            "skipped entries produce a warning naming the source and count"
        );
        assert_eq!(
            sessions.len(),
            2,
            "sessions from both reads accumulate in the list"
        );
    }

    #[test]
    fn unreadable_models_are_warned_about_alongside_skips() {
        let mut sessions = Vec::new();
        let read = Read {
            sessions: vec![one_session()],
            skipped: 1,
            models_unreadable: 3,
        };
        assert_eq!(
            add_source::<io::Error>("agy", Ok(read), &mut sessions),
            Some(
                "agy: skipped 1 unreadable entries; could not read the model of 3 sessions"
                    .to_owned()
            ),
            "both kinds of trouble appear in one warning naming the source"
        );
        assert_eq!(
            sessions.len(),
            1,
            "sessions with an unreadable model are still added"
        );
    }

    #[test]
    fn an_unreadable_source_adds_nothing_and_names_itself() {
        let mut sessions = Vec::new();
        let err = io::Error::other("no such folder");
        assert_eq!(
            add_source("droid", Err(err), &mut sessions),
            Some("droid: no such folder".to_owned()),
            "an unreadable source reports its error under its own name"
        );
        assert_eq!(
            sessions,
            Vec::<Session>::new(),
            "an unreadable source adds no sessions"
        );
    }

    #[test]
    fn retain_since_keeps_sessions_from_the_date_on() {
        let mut session = one_session();
        session.started = parse_timestamp("2026-10-24T23:59:59Z").unwrap();
        let mut at_midnight = one_session();
        at_midnight.started = parse_timestamp("2026-10-25T00:00:00Z").unwrap();
        let mut after = one_session();
        after.started = parse_timestamp("2026-10-25T12:00:00+02:00").unwrap();
        let mut sessions = vec![session, at_midnight, after];

        retain_since(&mut sessions, Date::new(2026, 10, 25).unwrap());

        assert_eq!(
            sessions,
            vec![
                Session {
                    started: parse_timestamp("2026-10-25T00:00:00Z").unwrap(),
                    ..one_session()
                },
                Session {
                    started: parse_timestamp("2026-10-25T10:00:00Z").unwrap(),
                    ..one_session()
                },
            ],
            "the day before is dropped; UTC midnight of the date and later are kept"
        );
    }

    #[test]
    fn timestamps_accept_offsets_and_reject_text() {
        assert_eq!(
            parse_timestamp("2026-10-05T17:04:35+02:00"),
            parse_timestamp("2026-10-05T15:04:35Z"),
            "the same instant with different offsets parses to equal values"
        );
        assert!(
            parse_timestamp("yesterday").is_none(),
            "text that is not a timestamp does not parse"
        );
    }

    use proptest::prelude::{prop, prop_assert_eq, proptest};

    #[test]
    fn timestamps_keep_the_rfc3339_reader_boundary() {
        for text in [
            "2026-10-02T12:30Z",
            "20261002T123004Z",
            "2026-10-02T12:30:04+02",
            "2026-10-02T12:30:04+0230",
            "2026-10-02T12:30:04+02:30:10",
            "2026-10-02T12:30:04+24:00",
            "2026-10-02T12:30:04,123Z",
            "2026-10-02T12:30:04Z[UTC]",
        ] {
            assert_eq!(parse_timestamp(text), None, "{text}");
        }
        let utc = parse_timestamp("2026-10-02T12:30:04.123Z");
        assert!(utc.is_some());
        assert_eq!(parse_timestamp("2026-10-02t12:30:04.123z"), utc);
        assert_eq!(parse_timestamp("2026-10-02 14:30:04.123+02:00"), utc);
        assert_eq!(parse_timestamp("2026-10-02T12:30:04.1230000001Z"), utc);
    }

    #[test]
    fn format_utc_timestamp_round_trips_whole_seconds() {
        let time = parse_timestamp("2026-10-02T12:30:04Z").unwrap();
        let formatted = format_utc_timestamp(time);
        assert_eq!(formatted, "2026-10-02T12:30:04Z");
        assert_eq!(parse_timestamp(&formatted), Some(time));
    }

    #[test]
    fn source_all_lists_every_distinct_source_with_matching_display() {
        let names: Vec<&str> = Source::ALL.iter().map(|source| source.as_str()).collect();
        let unique: std::collections::BTreeSet<&str> = names.iter().copied().collect();
        assert_eq!(unique.len(), Source::ALL.len());
        for source in Source::ALL {
            assert_eq!(source.to_string(), source.as_str());
        }
    }

    proptest! {
        #[test]
        fn any_printed_timestamp_round_trips_through_parse_timestamp(
            // From year 0 to 2100, with independent seconds and nanoseconds, so
            // fractional-second handling is covered; representable range ends are not needed.
            secs in -62_167_219i64..4_102_444_800i64,
            nanos in 0i32..1_000_000_000,
        ) {
            let time: Timestamp = Timestamp::new(secs, nanos).unwrap();
            prop_assert_eq!(parse_timestamp(&time.strftime("%Y-%m-%dT%H:%M:%S%.f%:z").to_string()), Some(time));
        }

        #[test]
        fn retain_since_keeps_exactly_the_sessions_from_the_date_on(
            starts in prop::collection::vec(-62_167_219_200_000i64..4_102_444_800_000, 0..40),
            since_millis in -62_167_219_200_000i64..4_102_444_800_000,
        ) {
            let since = Timestamp::from_millisecond(since_millis)
                .unwrap()
                .to_zoned(jiff::tz::TimeZone::UTC).date();
            // The oracle compares instants against UTC midnight, not the expression retain_since uses.
            let since_start = since.at(0, 0, 0, 0).to_zoned(jiff::tz::TimeZone::UTC).unwrap().timestamp();
            let mut sessions: Vec<Session> = starts
                .iter()
                .map(|millis| Session {
                    started: Timestamp::from_millisecond(*millis).unwrap(),
                    ..one_session()
                })
                .collect();
            let kept: Vec<Session> = sessions
                .iter()
                .filter(|session| session.started >= since_start)
                .cloned()
                .collect();
            retain_since(&mut sessions, since);
            prop_assert_eq!(sessions, kept);
        }
    }
}
