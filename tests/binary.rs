//! Runs the built binary against a scratch home folder, so the entry point is tested too.

pub mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::ScratchDir;
use snapbox::{Assert, Data};

fn run_binary(args: &[&str], home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_droid-usage"))
        .args(args)
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

#[test]
fn offline_run_prints_the_report_and_warns_about_missing_snapshots() {
    let home = ScratchDir::new("binary-offline");
    let output = run_binary(&["--offline"], &home);

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stdout.contains("By source"), "{stdout}");
    assert!(stderr.contains("no price snapshot saved"), "{stderr}");
}

#[test]
fn missing_home_variable_is_named_in_the_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_droid-usage"))
        .arg("--offline")
        .env_remove("HOME")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("HOME"),
        "the error names the HOME variable: {stderr}"
    );
}

#[test]
fn unknown_argument_fails_and_is_named() {
    let home = ScratchDir::new("binary-bad-arg");
    let output = run_binary(&["--bogus"], &home);

    assert!(
        !output.status.success(),
        "an unknown flag makes the run exit with a failure status"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("--bogus"), "{stderr}");
}

#[test]
fn an_invalid_since_date_fails_and_is_named() {
    let home = ScratchDir::new("binary-bad-since");
    let output = run_binary(&["--offline", "--since", "yesterday"], &home);

    assert!(
        !output.status.success(),
        "an invalid --since date makes the run exit with a failure status"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("yesterday"), "{stderr}");
}

#[test]
fn a_valid_since_date_runs_the_report() {
    let home = ScratchDir::new("binary-since");
    let output = run_binary(&["--offline", "--since", "2026-01-01"], &home);

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("By source"), "{stdout}");
}

// Drift check: the regeneration command in `tests/golden/anonymize.py` (the binary, with HOME set to the fixtures
// and `NO_COLOR=1`) must reproduce the saved golden files byte for byte.
#[test]
fn golden_fixtures_reproduce_the_saved_output_through_the_binary() {
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let output = run_binary(&["--offline"], &golden.join("home"));

    assert!(output.status.success(), "{output:?}");
    let want_report = Data::read_from(&golden.join("report.txt"), None).raw();
    let want_warnings = Data::read_from(&golden.join("warnings.txt"), None).raw();
    Assert::new().eq(String::from_utf8(output.stdout).unwrap(), want_report);
    Assert::new().eq(String::from_utf8(output.stderr).unwrap(), want_warnings);
}

#[test]
fn cli_errors_use_display_messages_not_rust_debug() {
    let home = ScratchDir::new("binary-display-err");
    for (args, expected, forbidden) in [
        (&["--bogus"][..], "unknown argument --bogus", "Unknown("),
        (
            &["--offline", "--since", "bad"][..],
            "invalid --since value bad",
            "InvalidSince(",
        ),
        (
            &["--offline", "--since"][..],
            "--since needs a YYYY-MM-DD date",
            "MissingSince",
        ),
    ] {
        let output = run_binary(args, &home);
        assert!(!output.status.success(), "{args:?} must fail");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains(expected),
            "CLI error for {args:?} missing `{expected}`: {stderr}"
        );
        assert!(
            !stderr.starts_with("Error: "),
            "CLI error for {args:?} used Debug Termination formatting: {stderr}"
        );
        assert!(
            !stderr.contains(forbidden),
            "CLI error for {args:?} leaked Rust Debug `{forbidden}`: {stderr}"
        );
    }
}

#[test]
fn coverage_flag_and_sync_amp_offline_guard_work() {
    let home = ScratchDir::new("bin-coverage-sync");
    let offline_sync = run_binary(&["--offline", "--sync-amp"], &home);
    assert!(!offline_sync.status.success());
    assert!(
        String::from_utf8(offline_sync.stderr)
            .unwrap()
            .contains("--sync-amp requires online mode")
    );

    let bad_since = run_binary(&["--offline", "--since", "--sync-amp", "2026-01-01"], &home);
    assert!(!bad_since.status.success());
    assert!(
        String::from_utf8(bad_since.stderr)
            .unwrap()
            .contains("invalid --since value --sync-amp")
    );

    let cov = run_binary(&["--offline", "--coverage"], &home);
    assert!(cov.status.success());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let bin = home.join("fakebin");
        std::fs::create_dir_all(&bin).unwrap();
        let amp = bin.join("amp");
        std::fs::write(
            &amp,
            "#!/bin/sh
echo '[]'
",
        )
        .unwrap();
        std::fs::set_permissions(&amp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ok = Command::new(env!("CARGO_BIN_EXE_droid-usage"))
            .arg("--sync-amp")
            .env("HOME", &*home)
            .env("PATH", &bin)
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(ok.status.success());
        assert!(home.join(".local/share/droid-usage/amp.json").is_file());

        std::fs::write(
            &amp,
            "#!/bin/sh
echo 'requests per hour' >&2
exit 1
",
        )
        .unwrap();
        let fail = Command::new(env!("CARGO_BIN_EXE_droid-usage"))
            .arg("--sync-amp")
            .env("HOME", &*home)
            .env("PATH", &bin)
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(fail.status.success());
        assert!(
            String::from_utf8(fail.stderr)
                .unwrap()
                .contains("Amp hourly usage limit reached")
        );
    }
}
