//! Architecture tests: enforce module layering, effect isolation, determinism guards,
//! cross-artifact sync, and public API trait bounds.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::PathBuf;

/// Production module dependency contract: each module under `src/` (excluding `lib.rs`,
/// `main.rs`, and `testing.rs`) must appear here with its exact allowed `crate::` dependencies.
const ALLOWED_DEPS: &[(&str, &[&str])] = &[
    // Layer 0: domain core and pure leaves (zero internal dependencies).
    ("model", &[]),
    ("cli", &[]),
    ("download", &[]),
    // Layer 1: shared local infrastructure.
    ("files", &[]),
    ("snapshots", &["model"]),
    // Layer 2a: independent session readers (never depend on each other, pricing, or app).
    ("droid", &["files", "model"]),
    ("opencode", &["model"]),
    ("agy", &["files", "model"]),
    ("codex", &["files", "model"]),
    ("pi", &["files", "model"]),
    ("cursor", &["files", "model"]),
    ("grok", &["files", "model"]),
    ("claude", &["files", "model"]),
    // Layer 2b: snapshot-backed books.
    ("prices", &["model", "snapshots"]),
    ("multipliers", &["model", "snapshots"]),
    // Layer 2c: pure aggregation.
    ("summary", &["model"]),
    // Layer 3: cross-domain coordinators and presentation.
    ("pricing", &["model", "multipliers", "prices"]),
    (
        "refresh",
        &["download", "multipliers", "prices", "snapshots"],
    ),
    ("report", &["model", "summary"]),
    // Layer 4: application orchestrator.
    (
        "app",
        &[
            "agy",
            "claude",
            "cli",
            "codex",
            "cursor",
            "download",
            "droid",
            "grok",
            "model",
            "multipliers",
            "opencode",
            "pi",
            "prices",
            "pricing",
            "refresh",
            "report",
            "snapshots",
        ],
    ),
];

/// Pure core modules that must never touch the filesystem directly via `std::fs`.
const NO_FS_MODULES: &[&str] = &["model", "cli", "pricing", "summary", "report", "download"];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Returns every `.rs` file directly under `src/`, sorted by module stem.
fn src_modules() -> BTreeMap<String, String> {
    let src_dir = repo_root().join("src");
    let mut modules = BTreeMap::new();
    for entry in fs::read_dir(&src_dir).expect("src directory must be readable") {
        let path = entry.expect("src entry must be readable").path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .expect("src file stem must be UTF-8")
                .to_owned();
            let text = fs::read_to_string(&path).expect("src file must be readable");
            let _ = modules.insert(stem, text);
        }
    }
    modules
}

/// Returns the production code of a source file (lines before `#[cfg(test)]`),
/// with `//` line comments stripped so doc/comment mentions do not trigger false positives.
fn production_code(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    for line in source.lines() {
        let code = line.split("//").next().unwrap_or(line);
        if code.trim_start().starts_with("#[cfg(test)]") {
            break;
        }
        out.push_str(code);
        out.push('\n');
    }
    out
}

/// Scans a `{...}` import group starting right after `{`, collecting only depth-1 leading
/// identifiers and returning the byte offset immediately after the matching `}`.
fn scan_brace_group(text: &str, deps: &mut BTreeSet<String>) -> usize {
    let mut depth = 1usize;
    let mut item_start = 0usize;
    for (idx, byte) in text.bytes().enumerate() {
        match byte {
            b'{' => {
                if depth == 1 {
                    record_group_item(text.get(item_start..idx).unwrap_or(""), deps);
                }
                depth += 1;
            }
            b'}' => {
                if depth == 1 {
                    record_group_item(text.get(item_start..idx).unwrap_or(""), deps);
                    return idx + 1;
                }
                depth -= 1;
            }
            b',' if depth == 1 => {
                record_group_item(text.get(item_start..idx).unwrap_or(""), deps);
                item_start = idx + 1;
            }
            _ => {}
        }
    }
    text.len()
}

fn record_group_item(raw: &str, deps: &mut BTreeSet<String>) {
    let ident = leading_ident(raw.trim());
    if !ident.is_empty() && ident != "self" {
        let _ = deps.insert(ident.to_owned());
    }
}

/// Extracts every top-level module identifier referenced after `prefix` (e.g. `crate::`, `super::`,
/// or `std::`), including nested grouped imports such as `use crate::{a::{X, Y}, b};`.
fn prefixed_modules(code: &str, prefix: &str) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    let bytes = code.as_bytes();
    let mut i = 0;
    while let Some(rel) = code.get(i..).and_then(|tail| tail.find(prefix)) {
        let after = i + rel + prefix.len();
        if bytes.get(after) == Some(&b'{') {
            let consumed = scan_brace_group(code.get(after + 1..).unwrap_or(""), &mut deps);
            i = after + 1 + consumed;
            continue;
        }
        let ident = leading_ident(code.get(after..).unwrap_or(""));
        if !ident.is_empty() {
            let _ = deps.insert(ident.to_owned());
        }
        i = after;
    }
    deps
}

fn crate_deps(code: &str) -> BTreeSet<String> {
    let mut deps = prefixed_modules(code, "crate::");
    deps.extend(prefixed_modules(code, "super::"));
    deps
}

fn leading_ident(text: &str) -> &str {
    let end = text
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    text.get(..end).unwrap_or("")
}

#[test]
fn every_src_module_is_registered_and_respects_layer_dependencies() {
    let modules = src_modules();
    let allowed: BTreeMap<&str, BTreeSet<&str>> = ALLOWED_DEPS
        .iter()
        .map(|(name, deps)| (*name, deps.iter().copied().collect()))
        .collect();

    for name in modules.keys() {
        if matches!(name.as_str(), "lib" | "main" | "testing") {
            continue;
        }
        assert!(
            allowed.contains_key(name.as_str()),
            "src/{name}.rs is not registered in ALLOWED_DEPS; place it in a layer in tests/architecture.rs"
        );
    }

    let mut graph: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for (name, allowed_set) in &allowed {
        let source = modules
            .get(*name)
            .unwrap_or_else(|| panic!("registered module src/{name}.rs is missing"));
        let deps = crate_deps(&production_code(source));
        for dep in &deps {
            assert!(
                allowed_set.contains(dep.as_str()),
                "layering violation: src/{name}.rs depends on crate::{dep} (allowed: {allowed_set:?})"
            );
        }
        let _ = graph.insert(name, deps);
    }

    assert_acyclic(&graph);
}

fn assert_acyclic(graph: &BTreeMap<&str, BTreeSet<String>>) {
    let mut in_degree: BTreeMap<&str, usize> = graph.keys().map(|&k| (k, 0)).collect();
    for dep in graph.values().flat_map(BTreeSet::iter) {
        if let Some(count) = in_degree.get_mut(dep.as_str()) {
            *count += 1;
        }
    }
    let mut queue: Vec<&str> = in_degree
        .iter()
        .filter_map(|(&node, &deg)| (deg == 0).then_some(node))
        .collect();
    let mut visited = 0usize;
    while let Some(node) = queue.pop() {
        visited += 1;
        let Some(deps) = graph.get(node) else {
            continue;
        };
        for dep in deps {
            let Some(count) = in_degree.get_mut(dep.as_str()) else {
                continue;
            };
            *count -= 1;
            if *count == 0 {
                queue.push(dep.as_str());
            }
        }
    }
    assert_eq!(
        visited,
        graph.len(),
        "module dependency graph contains a cycle"
    );
}

#[test]
fn external_effects_and_adapter_crates_stay_in_designated_modules() {
    let modules = src_modules();
    let crate_rules: &[(&str, &[&str])] = &[
        ("ureq", &["download"]),
        ("rusqlite", &["opencode", "agy", "cursor"]),
        ("comfy_table", &["report"]),
        ("unicode_width", &["report"]),
        ("console", &["report", "main"]),
    ];
    let std_rules: &[(&str, &[&str])] = &[("env", &["main"]), ("net", &[]), ("process", &[])];

    for (name, source) in &modules {
        if name == "testing" {
            continue;
        }
        let code = production_code(source);
        for (token, allowed_modules) in crate_rules {
            if code.contains(token) {
                assert!(
                    allowed_modules.contains(&name.as_str()),
                    "effect boundary violation: `{token}` used in src/{name}.rs (allowed only in {allowed_modules:?})"
                );
            }
        }
        let std_mods = prefixed_modules(&code, "std::");
        for (std_mod, allowed_modules) in std_rules {
            if std_mods.contains(*std_mod) {
                assert!(
                    allowed_modules.contains(&name.as_str()),
                    "effect boundary violation: `std::{std_mod}` used in src/{name}.rs (allowed only in {allowed_modules:?})"
                );
            }
        }
        if NO_FS_MODULES.contains(&name.as_str()) {
            assert!(
                !std_mods.contains("fs"),
                "pure module src/{name}.rs must not import or call std::fs"
            );
        }
    }
}

#[test]
fn lint_suppressions_and_determinism_guards_are_not_bypassed() {
    let modules = src_modules();
    for (name, source) in &modules {
        assert!(
            !source.contains("#[allow(") && !source.contains("#![allow("),
            "src/{name}.rs uses #[allow(...)]; use #[expect(..., reason = \"...\")] only where justified"
        );
        let prod = production_code(source);
        if name != "main" {
            assert!(
                !prod.contains("disallowed_methods"),
                "src/{name}.rs must not suppress clippy::disallowed_methods; read env/clock only in src/main.rs"
            );
            assert!(
                !prod.contains("disallowed_types"),
                "src/{name}.rs must not suppress clippy::disallowed_types; keep deterministic BTree collections"
            );
        }
        assert!(
            !prod
                .lines()
                .any(|line| line.contains("pub use ") && line.contains("::*")),
            "src/{name}.rs must not use glob pub re-exports"
        );
        assert!(
            !prod.contains("thread::spawn"),
            "src/{name}.rs must use std::thread::scope instead of unscoped thread::spawn"
        );
    }
}

#[test]
fn agy_model_prefixes_match_golden_anonymizer() {
    let agy_rs = fs::read_to_string(repo_root().join("src/agy.rs")).expect("read src/agy.rs");
    let anon_py = fs::read_to_string(repo_root().join("tests/golden/anonymize.py"))
        .expect("read tests/golden/anonymize.py");

    let rs_line = agy_rs
        .lines()
        .find(|line| line.contains("const MODEL_PREFIXES"))
        .expect("MODEL_PREFIXES constant must exist in src/agy.rs");
    let py_line = anon_py
        .lines()
        .find(|line| line.starts_with("AGY_MODEL_PREFIXES"))
        .expect("AGY_MODEL_PREFIXES constant must exist in tests/golden/anonymize.py");

    let rs_prefixes = extract_quoted_strings(rs_line);
    let py_prefixes = extract_quoted_strings(py_line);
    assert!(
        !rs_prefixes.is_empty(),
        "MODEL_PREFIXES in src/agy.rs must not be empty"
    );
    assert_eq!(
        rs_prefixes, py_prefixes,
        "MODEL_PREFIXES in src/agy.rs and AGY_MODEL_PREFIXES in tests/golden/anonymize.py drifted out of sync"
    );
}

fn extract_quoted_strings(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut parts = line.split('"');
    let _ = parts.next();
    while let Some(quoted) = parts.next() {
        out.push(quoted.to_owned());
        let _ = parts.next();
    }
    out
}

#[test]
fn droid_list_keys_tsv_is_well_formed_and_unique() {
    let path = repo_root().join("src/droid-list-keys.tsv");
    let text = fs::read_to_string(&path).expect("read src/droid-list-keys.tsv");
    let mut seen = BTreeSet::new();
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if line.is_empty() {
            continue;
        }
        let columns: Vec<&str> = line.split('\t').collect();
        assert_eq!(
            columns.len(),
            2,
            "src/droid-list-keys.tsv:{line_no}: expected 2 tab-separated columns"
        );
        let (droid_id, litellm_key) = (columns[0], columns[1]);
        assert!(
            !droid_id.is_empty() && droid_id.trim() == droid_id,
            "src/droid-list-keys.tsv:{line_no}: invalid droid model id {droid_id:?}"
        );
        assert!(
            !litellm_key.is_empty() && litellm_key.trim() == litellm_key,
            "src/droid-list-keys.tsv:{line_no}: invalid LiteLLM key {litellm_key:?}"
        );
        assert!(
            seen.insert(droid_id.to_owned()),
            "src/droid-list-keys.tsv:{line_no}: duplicate droid model id {droid_id:?}"
        );
    }
    assert!(
        !seen.is_empty(),
        "src/droid-list-keys.tsv must contain at least one mapping"
    );
}

#[test]
fn public_domain_and_error_types_satisfy_thread_safety_and_error_traits() {
    const fn assert_send_sync_static<T: Send + Sync + 'static>() {}
    const fn assert_std_error<T: Error + Send + Sync + 'static>() {}

    assert_send_sync_static::<droid_usage::model::Source>();
    assert_send_sync_static::<droid_usage::model::Tokens>();
    assert_send_sync_static::<droid_usage::model::Session>();
    assert_send_sync_static::<droid_usage::model::Read>();
    assert_send_sync_static::<droid_usage::cli::Mode>();
    assert_send_sync_static::<droid_usage::cli::Args>();
    assert_send_sync_static::<droid_usage::prices::Rate>();
    assert_send_sync_static::<droid_usage::prices::Snapshot>();
    assert_send_sync_static::<droid_usage::prices::PriceBook>();
    assert_send_sync_static::<droid_usage::multipliers::Promo>();
    assert_send_sync_static::<droid_usage::multipliers::Multiplier>();
    assert_send_sync_static::<droid_usage::multipliers::Snapshot>();
    assert_send_sync_static::<droid_usage::multipliers::MultiplierBook>();
    assert_send_sync_static::<droid_usage::summary::Totals>();
    assert_send_sync_static::<droid_usage::report::Colors>();
    assert_send_sync_static::<droid_usage::download::Downloads>();
    assert_send_sync_static::<droid_usage::snapshots::Refresh>();
    assert_send_sync_static::<droid_usage::files::Found>();
    assert_send_sync_static::<droid_usage::files::LineError>();
    assert_send_sync_static::<droid_usage::cursor::StoreMeta>();

    assert_std_error::<droid_usage::cli::ArgError>();
    assert_std_error::<droid_usage::cli::UnknownArgument>();
    assert_std_error::<droid_usage::cli::InvalidSince>();
    assert_std_error::<droid_usage::cli::MissingSince>();
    assert_std_error::<droid_usage::prices::PriceError>();
    assert_std_error::<droid_usage::multipliers::PageError>();
}
