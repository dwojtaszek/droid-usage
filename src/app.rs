//! The whole run: read the sources, refresh prices, price the sessions, and write the report.
//!
//! `main` supplies the real home folder, clock, terminal, and download. This module takes them as arguments, so tests can run the whole flow.

use std::error::Error;
use std::fmt::Display;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use jiff::civil::Date;

pub use crate::cli::Mode;
use crate::download::Downloads;
use crate::model::{self, Session, Source};
use crate::snapshots::Loaded;
use crate::{
    agy, amp, antigravity, claude, codex, cursor, droid, gemini, grok, hermes, kiro, multipliers,
    opencode, pi, prices, pricing, refresh, report, roo,
};

impl Mode {
    /// Pairs this CLI mode with a download callback for online runs.
    #[must_use]
    pub fn with_download<F>(self, download: F) -> SourceRefresh<F> {
        match self {
            Self::Offline => SourceRefresh::Offline,
            Self::Online => SourceRefresh::Online(download),
        }
    }
}

/// Whether and how saved price snapshots are refreshed for one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceRefresh<F> {
    /// Use the saved snapshots only.
    Offline,
    /// Download fresh snapshots with `F` when older than a day.
    Online(F),
}

impl SourceRefresh<fn() -> Result<Downloads, Box<dyn Error>>> {
    /// Offline mode without needing a dummy download callback.
    #[must_use]
    pub const fn offline() -> Self {
        Self::Offline
    }
}

struct SnapshotDirs {
    prices: PathBuf,
    multipliers: PathBuf,
}

impl SnapshotDirs {
    fn under(home: &Path) -> Self {
        let data = home.join(".local/share/droid-usage");
        Self {
            prices: data.join("prices"),
            multipliers: data.join("multipliers"),
        }
    }
}

/// Whether standard output is a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stdout {
    /// A terminal, where colors show.
    Terminal,
    /// A file or a pipe.
    Redirected,
}

/// Whether the `NO_COLOR` variable is set. See <https://no-color.org>.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoColor {
    /// `NO_COLOR` is set.
    Set,
    /// `NO_COLOR` is not set.
    Unset,
}

/// Colors only for a terminal, and never when `NO_COLOR` is set.
#[must_use]
pub const fn use_color(stdout: Stdout, no_color: NoColor) -> report::Colors {
    match (stdout, no_color) {
        (Stdout::Terminal, NoColor::Unset) => report::Colors::On,
        (Stdout::Terminal, NoColor::Set) | (Stdout::Redirected, _) => report::Colors::Off,
    }
}

type SourceRead = Result<(model::Read, model::Parts, Vec<Option<f64>>), String>;
fn read_source(source: Source, home: &Path) -> SourceRead {
    let mut credits = Vec::new();
    let mut parts = model::Parts::default();
    let result = match source {
        Source::Amp => amp::read_sessions_with_credits(
            &home.join(".local/share/droid-usage/amp.json"),
            &mut credits,
        )
        .map_err(|e| e.to_string()),
        Source::Hermes => {
            hermes::read_sessions(&home.join(".hermes/state.db")).map_err(|e| e.to_string())
        }
        Source::Kiro => {
            kiro::read_sessions_with_credits(&home.join(".kiro/sessions"), &mut credits)
                .map_err(|e| e.to_string())
        }
        Source::Roo => roo::read_sessions(
            &home.join(".config/Code/User/globalStorage/rooveterinaryinc.roo-cline/tasks"),
        )
        .map_err(|e| e.to_string()),
        Source::Antigravity => {
            antigravity::read_sessions_with_parts(&home.join(".gemini/antigravity"), &mut parts)
                .map_err(|e| e.to_string())
        }
        Source::Gemini => gemini::read_sessions_with_parts(&home.join(".gemini/tmp"), &mut parts)
            .map_err(|e| e.to_string()),
        Source::Droid => {
            droid::read_sessions(&home.join(".factory/sessions")).map_err(|error| error.to_string())
        }
        Source::OpenCode => {
            opencode::read_sessions(&home.join(".local/share/opencode/opencode.db"))
                .map_err(|error| error.to_string())
        }
        Source::Agy => {
            agy::read_sessions_with_parts(&home.join(".gemini/antigravity-cli"), &mut parts)
                .map_err(|error| error.to_string())
        }
        Source::Codex => codex::read_sessions_with_parts(&home.join(".codex"), &mut parts)
            .map_err(|error| error.to_string()),
        Source::Pi => pi::read_sessions_with_parts(&home.join(".pi/agent/sessions"), &mut parts)
            .map_err(|error| error.to_string()),
        Source::Cursor => {
            cursor::read_sessions(&home.join(".cursor/chats")).map_err(|error| error.to_string())
        }
        Source::Grok => grok::read_sessions_with_parts(&home.join(".grok/sessions"), &mut parts)
            .map_err(|error| error.to_string()),
        Source::Claude => {
            claude::read_sessions_with_parts(&home.join(".claude/projects"), &mut parts)
                .map_err(|error| error.to_string())
        }
    };
    result.map(|read| (read, parts, credits))
}

/// Runs the report. The report goes to `out`. Warnings go to `err`. `since`, when present, keeps only the sessions that started on or after that UTC date.
///
/// # Errors
///
/// Returns an error when a saved snapshot cannot be read or the report cannot be written. An unreadable source is only a warning.
pub fn run<F>(
    home: &Path,
    refresh_mode: SourceRefresh<F>,
    since: Option<Date>,
    now: Timestamp,
    colors: report::Colors,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), Box<dyn Error>>
where
    F: FnOnce() -> Result<Downloads, Box<dyn Error>>,
{
    run_report(
        home,
        refresh_mode,
        since,
        now,
        ReportOptions {
            colors,
            show_coverage: false,
        },
        out,
        err,
    )
}

/// Output settings for a report.
#[derive(Clone, Copy, Debug)]
pub struct ReportOptions {
    /// Terminal styling.
    pub colors: report::Colors,
    /// Show which costs have known rates.
    pub show_coverage: bool,
}

/// Run the report with optional per-source pricing coverage.
///
/// # Errors
/// Returns an error when snapshots or output cannot be accessed.
pub fn run_report<F>(
    home: &Path,
    refresh_mode: SourceRefresh<F>,
    since: Option<Date>,
    now: Timestamp,
    options: ReportOptions,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), Box<dyn Error>>
where
    F: FnOnce() -> Result<Downloads, Box<dyn Error>>,
{
    let dirs = SnapshotDirs::under(home);

    let (source_reads, refresh_warning, prices_loaded, multipliers_loaded) =
        load_inputs(home, &dirs, refresh_mode, now);

    if let Some(warning) = refresh_warning {
        warn(err, warning);
    }

    let book = read_book(
        err,
        "price",
        "no price snapshot saved; sessions without a recorded cost are left blank",
        prices_loaded,
        prices::PriceBook::is_empty,
    )?;
    let multiplier_book = read_book(
        err,
        "multiplier",
        "no multiplier snapshot saved; Droid sessions are left blank",
        multipliers_loaded,
        multipliers::MultiplierBook::is_empty,
    )?;
    let mut sessions: Vec<Session> = Vec::new();
    let mut models = Vec::new();
    let mut amp_credits = Vec::new();
    let mut kiro_credits = 0.0;
    let mut coverage = Vec::new();
    for (source, result) in Source::ALL.into_iter().zip(source_reads) {
        let Ok((mut read, mut parts, credits)) = result else {
            if let Err(e) = result {
                warn(err, format!("{source}: {e}"));
            }
            continue;
        };
        let mut row = pricing::Coverage::default();
        for (index, session) in read.sessions.iter_mut().enumerate() {
            if since
                .is_some_and(|date| session.started.to_zoned(jiff::tz::TimeZone::UTC).date() < date)
            {
                continue;
            }
            let credit = credits.get(index).copied().flatten();
            if source == Source::Amp {
                amp_credits.push(credit);
            } else {
                kiro_credits += credit.unwrap_or_default();
            }
            row.apply(
                session,
                parts.remove(&index),
                &book,
                &multiplier_book,
                &mut models,
            );
        }
        if let Some(date) = since {
            model::retain_since(&mut read.sessions, date);
        }
        if !read.sessions.is_empty() {
            coverage.push((source, row));
        }
        if let Some(warning) = model::add_source::<String>(source.as_str(), Ok(read), &mut sessions)
        {
            warn(err, warning);
        }
    }
    let result = (|| -> io::Result<()> {
        report::write_detailed(out, &sessions, &models, options.colors)?;
        if kiro_credits > 0.0 {
            writeln!(
                out,
                "Kiro metered credits (excluded from USD): {kiro_credits:.4}"
            )?;
        }
        if !amp_credits.is_empty() {
            let available = amp_credits.iter().flatten().count();
            let amount = if available == 0 {
                "unavailable".to_owned()
            } else {
                format!("${:.2}", amp_credits.iter().flatten().sum::<f64>())
            };
            writeln!(
                out,
                "Amp display credits {amount} ({available}/{} threads, excluded from USD). Direct billing may be additional. Dates use last update. Only total tokens are available.",
                amp_credits.len()
            )?;
        }
        if options.show_coverage {
            write_coverage(out, coverage)?;
        }
        Ok(())
    })();
    match result {
        Err(error) if error.kind() != ErrorKind::BrokenPipe => Err(error.into()),
        _ => Ok(()),
    }
}

fn write_coverage(
    out: &mut impl Write,
    coverage: Vec<(Source, pricing::Coverage)>,
) -> io::Result<()> {
    if !coverage.is_empty() {
        writeln!(
            out,
            "\nCost coverage (USD; zero means recorded zero, unknown tokens excluded)"
        )?;
        for (source, row) in coverage {
            writeln!(
                out,
                "{source}  recorded ${:.2}  estimated ${:.2}  free {} tokens  zero {} tokens  unknown {} tokens",
                row.recorded, row.estimated, row.free, row.zero, row.unknown
            )?;
        }
    }
    Ok(())
}

type LoadedInputs = (
    Vec<SourceRead>,
    Option<String>,
    io::Result<Loaded<prices::PriceBook>>,
    io::Result<Loaded<multipliers::MultiplierBook>>,
);

fn join_or_resume<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
    match handle.join() {
        Ok(value) => value,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn spawn_source<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    source: Source,
    home: &'scope Path,
) -> (
    Source,
    Option<std::thread::ScopedJoinHandle<'scope, SourceRead>>,
) {
    let handle = std::thread::Builder::new()
        .spawn_scoped(scope, move || read_source(source, home))
        .ok();
    (source, handle)
}

fn finish_source(
    (source, handle): (
        Source,
        Option<std::thread::ScopedJoinHandle<'_, SourceRead>>,
    ),
    home: &Path,
) -> SourceRead {
    handle.map_or_else(|| read_source(source, home), join_or_resume)
}

fn load_books(
    dirs: &SnapshotDirs,
) -> (
    io::Result<Loaded<prices::PriceBook>>,
    io::Result<Loaded<multipliers::MultiplierBook>>,
) {
    std::thread::scope(|scope| {
        let prices_handle = std::thread::Builder::new()
            .spawn_scoped(scope, || prices::read(&dirs.prices))
            .ok();
        let multipliers_loaded = multipliers::read(&dirs.multipliers);
        let prices_loaded =
            prices_handle.map_or_else(|| prices::read(&dirs.prices), join_or_resume);
        (prices_loaded, multipliers_loaded)
    })
}

fn load_inputs<F>(
    home: &Path,
    dirs: &SnapshotDirs,
    refresh_mode: SourceRefresh<F>,
    now: Timestamp,
) -> LoadedInputs
where
    F: FnOnce() -> Result<Downloads, Box<dyn Error>>,
{
    match refresh_mode {
        SourceRefresh::Offline => std::thread::scope(|scope| {
            let source_handles = Source::ALL.map(|source| spawn_source(scope, source, home));
            let prices_handle = std::thread::Builder::new()
                .spawn_scoped(scope, || prices::read(&dirs.prices))
                .ok();
            let multipliers_loaded = multipliers::read(&dirs.multipliers);
            let source_reads = source_handles
                .into_iter()
                .map(|item| finish_source(item, home))
                .collect();
            let prices_loaded =
                prices_handle.map_or_else(|| prices::read(&dirs.prices), join_or_resume);
            (source_reads, None, prices_loaded, multipliers_loaded)
        }),
        SourceRefresh::Online(download) => {
            // Run `download` on the calling thread so `F` does not need a `Send` bound.
            let (source_reads, refresh_warning) = std::thread::scope(|scope| {
                let source_handles = Source::ALL.map(|source| spawn_source(scope, source, home));
                let warning =
                    refresh::refresh_prices(&dirs.prices, &dirs.multipliers, now, download);
                let reads = source_handles
                    .into_iter()
                    .map(|item| finish_source(item, home))
                    .collect();
                (reads, warning)
            });
            let (prices_loaded, multipliers_loaded) = load_books(dirs);
            (
                source_reads,
                refresh_warning,
                prices_loaded,
                multipliers_loaded,
            )
        }
    }
}

fn read_book<B>(
    err: &mut impl Write,
    kind: &str,
    empty_note: &str,
    read: io::Result<Loaded<B>>,
    is_empty: impl FnOnce(&B) -> bool,
) -> io::Result<B> {
    let loaded = read?;
    for name in &loaded.skipped {
        warn(err, format!("skipped unreadable {kind} snapshot {name}"));
    }
    if is_empty(&loaded.book) {
        warn(err, empty_note);
    }
    Ok(loaded.book)
}

/// Writes a warning line. Failing to write one is not worth stopping for.
fn warn(err: &mut impl Write, message: impl Display) {
    let _ = writeln!(err, "{message}");
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::refresh::apply;
    use crate::report::Colors;
    use crate::snapshots::last_checked;
    use crate::testing::{SAMPLE_PAGE, SAMPLE_TABLE, ScratchDir};

    fn at() -> Timestamp {
        Date::new(2026, 10, 25)
            .unwrap()
            .at(12, 0, 0, 0)
            .to_zoned(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    /// A writer that fails every write with the given kind.
    struct Failing(ErrorKind);

    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(self.0))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn color_needs_a_terminal_and_no_no_color() {
        assert_eq!(
            use_color(Stdout::Terminal, NoColor::Unset),
            Colors::On,
            "colors are on only for a terminal when NO_COLOR is not set"
        );
        assert_eq!(
            use_color(Stdout::Terminal, NoColor::Set),
            Colors::Off,
            "setting NO_COLOR turns colors off even on a terminal"
        );
        assert_eq!(
            use_color(Stdout::Redirected, NoColor::Unset),
            Colors::Off,
            "colors stay off when stdout is redirected rather than a terminal"
        );
    }

    #[test]
    fn mode_pairs_with_download_only_when_online() {
        let download = || -> Result<Downloads, Box<dyn Error>> { Err("unused".into()) };
        assert!(matches!(
            Mode::Offline.with_download(download),
            SourceRefresh::Offline
        ));
        assert!(matches!(
            Mode::Online.with_download(download),
            SourceRefresh::Online(_)
        ));
    }

    #[test]
    fn offline_run_with_nothing_saved_warns_and_still_reports() {
        let home = ScratchDir::new("app-empty");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(
            &home,
            SourceRefresh::offline(),
            None,
            at(),
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();

        let out = String::from_utf8(out).unwrap();
        let err = String::from_utf8(err).unwrap();
        assert!(out.contains("By source"), "{out}");
        assert!(err.contains("no price snapshot saved"), "{err}");
        assert!(err.contains("no multiplier snapshot saved"), "{err}");
    }

    #[test]
    fn codex_sessions_appear_in_the_priced_report() {
        let home = ScratchDir::new("app-codex");
        let logs = home.join(".codex/sessions/2026/10/05");
        fs::create_dir_all(&logs).unwrap();
        fs::write(logs.join("rollout.jsonl"), concat!(
            r#"{"type":"session_meta","payload":{"timestamp":"2026-10-05T15:04:35Z","cwd":"/work/codex-app"}}"#,
            "\n",
            r#"{"type":"turn_context","payload":{"model":"gpt-5.6-sol"}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":1000000}}}}"#,
        )).unwrap();
        let dirs = SnapshotDirs::under(&home);
        apply(
            &dirs.prices,
            &dirs.multipliers,
            at(),
            SAMPLE_TABLE,
            SAMPLE_PAGE,
        )
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(
            &home,
            SourceRefresh::offline(),
            None,
            at(),
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();
        let report = String::from_utf8(out).unwrap();
        assert!(report.contains("codex"), "{report}");
        assert!(report.contains("codex-app"), "{report}");
        assert!(report.contains("2000000"), "{report}");
        assert!(report.contains("10.00"), "{report}");
        assert!(!String::from_utf8(err).unwrap().contains("codex:"));
    }

    #[test]
    fn pi_sessions_appear_in_the_priced_report() {
        let home = ScratchDir::new("app-pi");
        let logs = home.join(".pi/agent/sessions/--work-pi-app--");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join("session.jsonl"),
            concat!(
                r#"{"type":"session","version":3,"timestamp":"2026-10-05T15:04:35Z","cwd":"/work/pi-app"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","model":"gpt-5.6-sol","usage":{"input":1000000,"output":1000000,"cost":{"total":0.0}}}}"#,
            ),
        )
        .unwrap();
        let dirs = SnapshotDirs::under(&home);
        apply(
            &dirs.prices,
            &dirs.multipliers,
            at(),
            SAMPLE_TABLE,
            SAMPLE_PAGE,
        )
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(
            &home,
            SourceRefresh::offline(),
            None,
            at(),
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();
        let report = String::from_utf8(out).unwrap();
        assert!(report.contains("pi"), "{report}");
        assert!(report.contains("pi-app"), "{report}");
        assert!(report.contains("2000000"), "{report}");
        assert!(report.contains("10.00"), "{report}");
        assert!(!String::from_utf8(err).unwrap().contains("pi:"));
    }

    #[test]
    fn a_corrupt_snapshot_is_named_in_a_warning() {
        let home = ScratchDir::new("app-corrupt");
        let dirs = SnapshotDirs::under(&home);
        fs::create_dir_all(&dirs.prices).unwrap();
        fs::write(dirs.prices.join("20261001T000000Z.json"), "{truncated").unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(
            &home,
            SourceRefresh::offline(),
            None,
            at(),
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();

        let err = String::from_utf8(err).unwrap();
        assert!(
            err.contains("skipped unreadable price snapshot 20261001T000000Z.json"),
            "{err}"
        );
    }

    #[test]
    fn a_failed_download_warns_and_the_report_still_runs() {
        let home = ScratchDir::new("app-failed");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let download = || Err("connection refused".into());
        run(
            &home,
            SourceRefresh::Online(download),
            None,
            at(),
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();

        let err = String::from_utf8(err).unwrap();
        assert!(
            err.contains("price download failed, using saved snapshots: connection refused"),
            "{err}"
        );
        let report = String::from_utf8(out).unwrap();
        assert!(report.contains("By source"), "{report}");
    }

    #[test]
    fn a_successful_download_is_saved_before_the_prices_are_read() {
        let home = ScratchDir::new("app-downloaded");
        let download = || {
            Ok(Downloads {
                table: SAMPLE_TABLE.to_owned(),
                page: SAMPLE_PAGE.to_owned(),
            })
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(
            &home,
            SourceRefresh::Online(download),
            None,
            at(),
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();

        let err = String::from_utf8(err).unwrap();
        assert!(!err.contains("no price snapshot saved"), "{err}");
        assert!(!err.contains("no multiplier snapshot saved"), "{err}");
        assert!(
            SnapshotDirs::under(&home).prices.is_dir(),
            "a successful download creates the prices directory before prices are read"
        );
    }

    #[test]
    fn color_reaches_the_report() {
        let home = ScratchDir::new("app-color");
        let (mut colored, mut plain, mut err) = (Vec::new(), Vec::new(), Vec::new());
        run(
            &home,
            SourceRefresh::offline(),
            None,
            at(),
            Colors::On,
            &mut colored,
            &mut err,
        )
        .unwrap();
        run(
            &home,
            SourceRefresh::offline(),
            None,
            at(),
            Colors::Off,
            &mut plain,
            &mut err,
        )
        .unwrap();

        assert!(
            colored.contains(&0x1b),
            "colored report has no escape codes"
        );
        assert!(!plain.contains(&0x1b), "plain report has escape codes");
    }

    #[test]
    fn a_closed_pipe_is_not_an_error() {
        let home = ScratchDir::new("app-pipe");
        let mut out = Failing(ErrorKind::BrokenPipe);
        let mut err = Vec::new();
        assert!(
            run(
                &home,
                SourceRefresh::offline(),
                None,
                at(),
                Colors::Off,
                &mut out,
                &mut err
            )
            .is_ok(),
            "a broken pipe on stdout is ignored and the run succeeds"
        );
    }

    #[test]
    fn other_write_failures_are_errors() {
        let home = ScratchDir::new("app-write-fail");
        let mut out = Failing(ErrorKind::PermissionDenied);
        let mut err = Vec::new();
        assert!(
            run(
                &home,
                SourceRefresh::offline(),
                None,
                at(),
                Colors::Off,
                &mut out,
                &mut err
            )
            .is_err(),
            "a write failure other than a broken pipe is returned as an error"
        );
    }

    #[test]
    fn the_saved_check_time_is_not_touched_by_an_offline_run() {
        let home = ScratchDir::new("app-offline-keeps");
        let dirs = SnapshotDirs::under(&home);
        apply(
            &dirs.prices,
            &dirs.multipliers,
            at(),
            SAMPLE_TABLE,
            SAMPLE_PAGE,
        )
        .unwrap();

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let later = at() + jiff::SignedDuration::from_hours(72);
        run(
            &home,
            SourceRefresh::offline(),
            None,
            later,
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();

        assert_eq!(
            last_checked(&dirs.prices),
            Some(at()),
            "an offline run does not change the recorded price check time"
        );
    }

    #[test]
    fn a_since_date_filters_out_older_sessions() {
        let home = ScratchDir::new("app-since");
        let logs = home.join(".pi/agent/sessions/--work-pi-since--");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join("session.jsonl"),
            concat!(
                r#"{"type":"session","version":3,"timestamp":"2026-10-05T15:04:35Z","cwd":"/work/pi-since"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","model":"gpt-5.6-sol","usage":{"input":1000000,"output":1000000,"cost":{"total":0.0}}}}"#,
            ),
        )
        .unwrap();
        let dirs = SnapshotDirs::under(&home);
        apply(
            &dirs.prices,
            &dirs.multipliers,
            at(),
            SAMPLE_TABLE,
            SAMPLE_PAGE,
        )
        .unwrap();
        let on_the_day = Date::new(2026, 10, 5).unwrap();
        let after = Date::new(2026, 10, 6).unwrap();

        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(
            &home,
            SourceRefresh::offline(),
            Some(on_the_day),
            at(),
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert!(
            String::from_utf8(out).unwrap().contains("pi-since"),
            "a session on the since date is kept"
        );

        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(
            &home,
            SourceRefresh::offline(),
            Some(after),
            at(),
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert!(
            !String::from_utf8(out).unwrap().contains("pi-since"),
            "a session before the since date is dropped"
        );
    }

    #[test]
    fn cursor_sessions_appear_in_the_report() {
        let home = ScratchDir::new("app-cursor");
        let dirs = SnapshotDirs::under(&home);
        apply(
            &dirs.prices,
            &dirs.multipliers,
            at(),
            SAMPLE_TABLE,
            SAMPLE_PAGE,
        )
        .unwrap();

        let chat_dir = home.join(".cursor/chats/ws-1/sess-1");
        fs::create_dir_all(&chat_dir).unwrap();
        let conn = rusqlite::Connection::open(chat_dir.join("store.db")).unwrap();
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);")
            .unwrap();
        let meta_json = r#"{"createdAt":1795807484396,"lastUsedModel":"gpt-5.6-sol"}"#;
        let mut hex = String::with_capacity(meta_json.len() * 2);
        for byte in meta_json.bytes() {
            use std::fmt::Write;
            let _ = write!(hex, "{byte:02x}");
        }
        let _ = conn
            .execute("INSERT INTO meta (key, value) VALUES ('0', ?1)", [hex])
            .unwrap();
        drop(conn);
        fs::write(chat_dir.join("meta.json"), r#"{"cwd":"/work/cursor-app"}"#).unwrap();

        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(
            &home,
            SourceRefresh::offline(),
            None,
            at(),
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();
        let report = String::from_utf8(out).unwrap();
        let cursor_row = report
            .lines()
            .find(|line| line.contains("cursor") && !line.contains("/work/cursor-app"))
            .expect("report includes cursor source row");
        assert_eq!(
            cursor_row.split(['│', '┆']).nth(5).map(str::trim),
            Some("-"),
            "cursor row must show `-` cost instead of 0.00: {cursor_row}"
        );
        assert!(
            report.contains("gpt-5.6-sol"),
            "report includes cursor model: {report}"
        );
        assert!(
            report.contains("/work/cursor-app"),
            "report includes cursor project: {report}"
        );
    }

    #[test]
    fn grok_sessions_appear_in_the_report() {
        let home = ScratchDir::new("app-grok");
        let dirs = SnapshotDirs::under(&home);
        apply(
            &dirs.prices,
            &dirs.multipliers,
            at(),
            SAMPLE_TABLE,
            SAMPLE_PAGE,
        )
        .unwrap();

        let session_dir = home.join(".grok/sessions/%2Fwork%2Fgrok-app/sess-1");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(
            session_dir.join("summary.json"),
            r#"{"created_at":"2026-12-13T11:29:19Z","current_model_id":"gpt-5.6-sol","git_root_dir":"/work/grok-app"}"#,
        )
        .unwrap();

        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(
            &home,
            SourceRefresh::offline(),
            None,
            at(),
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();
        let report = String::from_utf8(out).unwrap();
        let grok_row = report
            .lines()
            .find(|line| line.contains("grok") && !line.contains("/work/grok-app"))
            .expect("report includes grok source row");
        assert_eq!(
            grok_row.split(['│', '┆']).nth(5).map(str::trim),
            Some("-"),
            "grok row must show `-` cost instead of 0.00: {grok_row}"
        );
        assert!(
            report.contains("gpt-5.6-sol"),
            "report includes grok model: {report}"
        );
        assert!(
            report.contains("/work/grok-app"),
            "report includes grok project: {report}"
        );
    }

    #[test]
    fn claude_sessions_appear_in_the_priced_report() {
        let home = ScratchDir::new("app-claude");
        let dirs = SnapshotDirs::under(&home);
        apply(
            &dirs.prices,
            &dirs.multipliers,
            at(),
            SAMPLE_TABLE,
            SAMPLE_PAGE,
        )
        .unwrap();

        let project = home.join(".claude/projects/-work-claude-app");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("sess-1.jsonl"),
            concat!(
                r#"{"type":"user","timestamp":"2026-11-15T15:35:49Z","cwd":"/work/claude-app"}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":10,"output_tokens":5}}}"#,
                "\n",
                r#"{"type":"cost-state","totalCostUSD":1.25}"#,
                "\n",
            ),
        )
        .unwrap();

        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(
            &home,
            SourceRefresh::offline(),
            None,
            at(),
            Colors::Off,
            &mut out,
            &mut err,
        )
        .unwrap();
        let report = String::from_utf8(out).unwrap();
        let claude_row = report
            .lines()
            .find(|line| {
                line.contains("claude")
                    && !line.contains("/work/claude-app")
                    && !line.contains("claude-sonnet-4-5")
            })
            .expect("report includes claude source row");
        assert_eq!(
            claude_row.split(['│', '┆']).nth(5).map(str::trim),
            Some("1.25"),
            "claude row must show recorded cost: {claude_row}"
        );
        assert!(
            report.contains("claude-sonnet-4-5"),
            "report includes claude model: {report}"
        );
        assert!(
            report.contains("/work/claude-app"),
            "report includes claude project: {report}"
        );
        assert!(
            report.contains("1.25"),
            "report includes recorded claude cost: {report}"
        );
    }

    #[test]
    fn run_report_prints_coverage_and_credits() {
        let home = ScratchDir::new("app-coverage-credits");
        let dirs = SnapshotDirs::under(&home);
        apply(
            &dirs.prices,
            &dirs.multipliers,
            at(),
            SAMPLE_TABLE,
            SAMPLE_PAGE,
        )
        .unwrap();

        let kiro_dir = home.join(".kiro/sessions/s1");
        fs::create_dir_all(&kiro_dir).unwrap();
        fs::write(
            kiro_dir.join("a.json"),
            r#"{"created_at":"2026-11-15T15:00:00Z","session_state":{"conversation_metadata":{"user_turn_metadatas":[{"input_token_count":5,"metering_usage":[{"unit":"credit","value":2.5}]}]}}}"#,
        )
        .unwrap();
        fs::write(
            kiro_dir.join("old.json"),
            r#"{"created_at":"2026-11-10T15:00:00Z","session_state":{"conversation_metadata":{"user_turn_metadatas":[{"input_token_count":5,"metering_usage":[{"unit":"credit","value":99.0}]}]}}}"#,
        )
        .unwrap();

        let amp_path = home.join(".local/share/droid-usage/amp.json");
        fs::create_dir_all(amp_path.parent().unwrap()).unwrap();
        fs::write(
            &amp_path,
            r#"{"T-1":{"updated":"2026-11-15T15:00:00Z","tokens":10,"credits":3.25}}"#,
        )
        .unwrap();

        let (mut out, mut err) = (Vec::new(), Vec::new());
        run_report(
            &home,
            SourceRefresh::offline(),
            Some(jiff::civil::date(2026, 11, 15)),
            at(),
            ReportOptions {
                colors: Colors::Off,
                show_coverage: true,
            },
            &mut out,
            &mut err,
        )
        .unwrap();
        let report = String::from_utf8(out).unwrap();
        assert!(report.contains("Kiro metered credits (excluded from USD): 2.5000"));
        assert!(report.contains("Amp display credits $3.25 (1/1 threads, excluded from USD)."));
        assert!(
            report
                .contains("Cost coverage (USD; zero means recorded zero, unknown tokens excluded)")
        );
        assert!(report.contains("kiro  recorded $0.00"));
        assert!(report.contains("amp  recorded $0.00"));
    }
}
