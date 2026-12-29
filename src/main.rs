//! Command-line entry point. It supplies the real home folder, clock, terminal, and network to the library.

use std::env;
use std::error::Error;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Duration;

use droid_usage::{app, cli, download, multipliers, prices};
use jiff::Timestamp;

/// How long each download may take before it is abandoned.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

fn main() -> ExitCode {
    match run_cli() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(io::stderr().lock(), "{err}");
            ExitCode::FAILURE
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI entry point reads the host environment and wall clock"
)]
fn run_cli() -> Result<(), Box<dyn Error>> {
    let mut coverage = false;
    let mut sync = false;
    let mut forwarded = Vec::new();
    let mut expect_since_value = false;
    for arg in env::args().skip(1) {
        if expect_since_value {
            expect_since_value = false;
            forwarded.push(arg);
        } else if arg == "--since" {
            expect_since_value = true;
            forwarded.push(arg);
        } else if arg == "--coverage" {
            coverage = true;
        } else if arg == "--sync-amp" {
            sync = true;
        } else {
            forwarded.push(arg);
        }
    }
    let args = cli::parse_args(forwarded)?;
    let mode = args.mode;
    let home = PathBuf::from(env::var_os("HOME").ok_or("HOME is not set")?);
    if sync {
        if mode == cli::Mode::Offline {
            return Err("--sync-amp requires online mode".into());
        }
        if let Err(e) =
            droid_usage::amp::sync(&home.join(".local/share/droid-usage/amp.json"), command)
        {
            writeln!(
                io::stderr().lock(),
                "Amp sync incomplete, using saved summaries: {e}"
            )?;
        }
    }
    let stdout = if console::colors_enabled() {
        app::Stdout::Terminal
    } else {
        app::Stdout::Redirected
    };
    let no_color = if env::var_os("NO_COLOR").is_some() {
        app::NoColor::Set
    } else {
        app::NoColor::Unset
    };
    let refresh = mode.with_download(|| {
        download::fetch_both(
            prices::SOURCE_URL,
            multipliers::SOURCE_URL,
            DOWNLOAD_TIMEOUT,
        )
        .map_err(Into::into)
    });
    app::run_report(
        &home,
        refresh,
        args.since,
        Timestamp::now(),
        app::ReportOptions {
            colors: app::use_color(stdout, no_color),
            show_coverage: coverage,
        },
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    )
}

fn command(args: &[&str]) -> io::Result<String> {
    let result = Command::new("amp").args(args).output()?;
    if !result.status.success() {
        return Err(io::Error::other(
            if String::from_utf8_lossy(&result.stderr).contains("requests per hour") {
                "Amp hourly usage limit reached"
            } else {
                "Amp CLI failed; check authentication"
            },
        ));
    }
    String::from_utf8(result.stdout).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
