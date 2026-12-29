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
    ("gemini", &["files", "model"]),
    ("hermes", &["model"]),
    ("kiro", &["files", "model"]),
    ("roo", &["files", "model"]),
    ("antigravity", &["files", "model"]),
    ("amp", &["model"]),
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
            "amp",
            "antigravity",
            "claude",
            "cli",
            "codex",
            "cursor",
            "download",
            "droid",
            "gemini",
            "grok",
            "hermes",
            "kiro",
            "model",
            "multipliers",
            "opencode",
            "pi",
            "prices",
            "pricing",
            "refresh",
            "report",
            "roo",
            "snapshots",
        ],
    ),
];

/// Canonical layer assignment for every `.rs` file directly under `src/`.
const LAYER_TABLE: &[(&str, &str)] = &[
    ("model", "L0"),
    ("cli", "L0"),
    ("download", "L0"),
    ("files", "L1"),
    ("snapshots", "L1"),
    ("droid", "L2a"),
    ("opencode", "L2a"),
    ("agy", "L2a"),
    ("codex", "L2a"),
    ("pi", "L2a"),
    ("cursor", "L2a"),
    ("grok", "L2a"),
    ("claude", "L2a"),
    ("gemini", "L2a"),
    ("hermes", "L2a"),
    ("kiro", "L2a"),
    ("roo", "L2a"),
    ("antigravity", "L2a"),
    ("amp", "L2a"),
    ("prices", "L2b"),
    ("multipliers", "L2b"),
    ("summary", "L2c"),
    ("pricing", "L3"),
    ("refresh", "L3"),
    ("report", "L3"),
    ("app", "L4"),
    ("main", "L5"),
    ("lib", "Support"),
    ("testing", "Support"),
];

/// Pure core modules that must never touch the filesystem directly via `std::fs`.
const NO_FS_MODULES: &[&str] = &["model", "cli", "pricing", "summary", "report", "download"];

/// Pure leaves and HTTP wrapper that must never import or call `std::io`.
const NO_IO_MODULES: &[&str] = &["model", "cli", "pricing", "summary", "download"];

/// Effect-owner registry for every runtime dependency in `Cargo.toml` (`[dependencies]`).
/// `None` means any module may use the crate.
const EFFECT_CRATE_OWNERS: &[(&str, Option<&[&str]>)] = &[
    ("jiff", None),
    ("serde_json", None),
    ("ureq", Some(&["download"])),
    ("rusqlite", Some(&["opencode", "agy", "cursor", "hermes"])),
    ("comfy_table", Some(&["report"])),
    ("unicode_width", Some(&["report"])),
    ("console", Some(&["report", "main"])),
];

fn layer_rank(layer: &str) -> Option<u8> {
    match layer {
        "L0" => Some(0),
        "L1" => Some(1),
        "L2a" | "L2b" | "L2c" => Some(2),
        "L3" => Some(3),
        "L4" => Some(4),
        "L5" => Some(5),
        _ => None,
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Returns every `.rs` file directly under `src/`, sorted by module stem.
fn src_modules() -> BTreeMap<String, String> {
    let src_dir = repo_root().join("src");
    let mut modules = BTreeMap::new();
    for entry in
        fs::read_dir(&src_dir).unwrap_or_else(|e| panic!("src directory must be readable: {e}"))
    {
        let path = entry
            .unwrap_or_else(|e| panic!("src entry must be readable: {e}"))
            .path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_else(|| panic!("src file stem must be UTF-8"))
                .to_owned();
            let text = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("src file must be readable: {e}"));
            let _ = modules.insert(stem, text);
        }
    }
    modules
}

/// Returns the production code of a source file: strips comments and string/char literal
/// contents, then omits only items annotated with `#[cfg(test)]` so mid-file test helpers
/// never hide subsequent production code.
fn production_code(source: &str) -> String {
    let stripped = strip_comments_and_strings(source);
    skip_cfg_test_items(&stripped)
}

/// Blanks out `//` comments, nested `/* */` comments, string/raw-string literals, and char
/// literals while preserving newlines and Rust lifetimes (`'a`, `'scope`).
fn strip_comments_and_strings(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < bytes.len() {
        let cur = bytes[i];
        let next = bytes.get(i + 1).copied();
        if cur == b'/' && next == Some(b'/') {
            i = skip_line_comment(bytes, i + 2, &mut out);
        } else if cur == b'/' && next == Some(b'*') {
            i = skip_block_comment(bytes, i + 2, &mut out);
        } else if cur == b'r'
            && let Some(end) = raw_string_end(bytes, i)
        {
            push_newlines(bytes.get(i..end).unwrap_or(&[]), &mut out);
            out.push(' ');
            i = end;
        } else if cur == b'"' {
            i = skip_quoted_literal(bytes, i + 1, b'"', &mut out);
        } else if cur == b'\''
            && let Some(end) = char_literal_end(bytes, i)
        {
            push_newlines(bytes.get(i..end).unwrap_or(&[]), &mut out);
            out.push(' ');
            i = end;
        } else {
            let ch = source
                .get(i..)
                .and_then(|tail| tail.chars().next())
                .unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn push_newlines(slice: &[u8], out: &mut String) {
    for &b in slice {
        if b == b'\n' {
            out.push('\n');
        }
    }
}

fn skip_line_comment(bytes: &[u8], mut i: usize, out: &mut String) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    out.push(' ');
    i
}

fn skip_block_comment(bytes: &[u8], mut i: usize, out: &mut String) -> usize {
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        let pair = (bytes[i], bytes.get(i + 1).copied());
        if pair == (b'/', Some(b'*')) {
            depth += 1;
            i += 2;
        } else if pair == (b'*', Some(b'/')) {
            depth -= 1;
            i += 2;
        } else {
            if bytes[i] == b'\n' {
                out.push('\n');
            }
            i += 1;
        }
    }
    out.push(' ');
    i
}

fn skip_quoted_literal(bytes: &[u8], mut i: usize, quote: u8, out: &mut String) -> usize {
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            if bytes.get(i + 1) == Some(&b'\n') {
                out.push('\n');
            }
            i += 2;
            continue;
        }
        if b == b'\n' {
            out.push('\n');
        }
        i += 1;
        if b == quote {
            break;
        }
    }
    out.push(' ');
    i
}

fn raw_string_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'"'
            && bytes
                .get(i + 1..i + 1 + hashes)
                .is_some_and(|s| s.iter().all(|&b| b == b'#'))
        {
            return Some(i + 1 + hashes);
        }
        i += 1;
    }
    Some(bytes.len())
}

fn char_literal_end(bytes: &[u8], start: usize) -> Option<usize> {
    let first = bytes.get(start + 1).copied()?;
    if first == b'\\' {
        let mut i = start + 2;
        if bytes.get(i) == Some(&b'\'') {
            return (bytes.get(i + 1) == Some(&b'\'')).then_some(i + 2);
        }
        while i < bytes.len() && i <= start + 11 {
            if bytes[i] == b'\'' {
                return Some(i + 1);
            }
            i += 1;
        }
        return None;
    }
    // Single UTF-8 scalar followed immediately by `'`, distinguishing char literals from lifetimes.
    let end = (start + 1 + 4).min(bytes.len());
    let mut head = bytes.get(start + 1..end)?;
    let ch = loop {
        if let Ok(text) = std::str::from_utf8(head) {
            break text.chars().next()?;
        }
        if head.is_empty() {
            return None;
        }
        head = &head[..head.len() - 1];
    };
    let after = start + 1 + ch.len_utf8();
    (bytes.get(after) == Some(&b'\'')).then_some(after + 1)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SkipState {
    Keep,
    AwaitItemBody { parens: usize, brackets: usize },
    InBraces(usize),
}

fn skip_cfg_test_items(stripped: &str) -> String {
    let mut out = String::with_capacity(stripped.len());
    let mut state = SkipState::Keep;
    for line in stripped.lines() {
        let trimmed = line.trim_start();
        if state == SkipState::Keep
            && let Some(after) = strip_cfg_test_attr(trimmed)
        {
            state = advance_skip_state(
                SkipState::AwaitItemBody {
                    parens: 0,
                    brackets: 0,
                },
                after.trim_start(),
            );
            continue;
        }
        if state == SkipState::Keep {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        state = advance_skip_state(state, trimmed);
    }
    out
}

fn strip_cfg_test_attr(trimmed: &str) -> Option<&str> {
    let rest = trimmed.strip_prefix("#[cfg(")?;
    let (inner, after) = rest.split_once(")]")?;
    (inner.split_whitespace().collect::<String>() == "test").then_some(after)
}

fn advance_skip_state(mut state: SkipState, trimmed: &str) -> SkipState {
    for byte in trimmed.bytes() {
        state = match (state, byte) {
            (SkipState::Keep, _)
            | (
                SkipState::AwaitItemBody {
                    parens: 0,
                    brackets: 0,
                },
                b';',
            )
            | (SkipState::InBraces(1), b'}') => return SkipState::Keep,
            (
                SkipState::AwaitItemBody {
                    parens: 0,
                    brackets: 0,
                },
                b'{',
            ) => SkipState::InBraces(1),
            (SkipState::AwaitItemBody { parens, brackets }, b'(') => SkipState::AwaitItemBody {
                parens: parens + 1,
                brackets,
            },
            (SkipState::AwaitItemBody { parens, brackets }, b')') => SkipState::AwaitItemBody {
                parens: parens.saturating_sub(1),
                brackets,
            },
            (SkipState::AwaitItemBody { parens, brackets }, b'[') => SkipState::AwaitItemBody {
                parens,
                brackets: brackets + 1,
            },
            (SkipState::AwaitItemBody { parens, brackets }, b']') => SkipState::AwaitItemBody {
                parens,
                brackets: brackets.saturating_sub(1),
            },
            (SkipState::InBraces(depth), b'{') => SkipState::InBraces(depth + 1),
            (SkipState::InBraces(depth), b'}') => SkipState::InBraces(depth - 1),
            (current, _) => current,
        };
    }
    state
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
        let start = i + rel;
        let after = start + prefix.len();
        if start > 0 && is_ident_byte(bytes[start - 1]) {
            i = after;
            continue;
        }
        let tail = code.get(after..).unwrap_or("");
        let ws = tail.len() - tail.trim_start().len();
        let after_ws = after + ws;
        if bytes.get(after_ws) == Some(&b'{') {
            let consumed = scan_brace_group(code.get(after_ws + 1..).unwrap_or(""), &mut deps);
            i = after_ws + 1 + consumed;
            continue;
        }
        let ident = leading_ident(code.get(after_ws..).unwrap_or(""));
        if !ident.is_empty() {
            let _ = deps.insert(ident.to_owned());
        }
        i = after_ws;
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

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_ident(code: &str, ident: &str) -> bool {
    let bytes = code.as_bytes();
    let mut offset = 0;
    while let Some(rel) = code.get(offset..).and_then(|tail| tail.find(ident)) {
        let start = offset + rel;
        let end = start + ident.len();
        let before_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

#[test]
fn external_effects_and_adapter_crates_stay_in_designated_modules() {
    let modules = src_modules();
    let std_rules: &[(&str, &[&str])] = &[
        ("env", &["main"]),
        ("net", &[]),
        ("process", &["main"]),
        ("thread", &["app", "download", "files", "snapshots"]),
        ("time", &["download", "main"]),
    ];

    for (name, source) in &modules {
        if name == "testing" {
            continue;
        }
        let code = production_code(source);
        for (token, allowed_modules) in EFFECT_CRATE_OWNERS {
            let Some(allowed_modules) = allowed_modules else {
                continue;
            };
            if contains_ident(&code, token) {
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
        if NO_IO_MODULES.contains(&name.as_str()) {
            assert!(
                !std_mods.contains("io"),
                "pure module src/{name}.rs must not import or call std::io"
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
            !prod.contains("too_many_arguments"),
            "src/{name}.rs must not suppress clippy::too_many_arguments; group related parameters into a struct"
        );
        assert!(
            !prod.contains("thread::spawn"),
            "src/{name}.rs must use std::thread::scope instead of unscoped thread::spawn"
        );
    }
}

#[test]
fn agy_model_prefixes_match_golden_anonymizer() {
    let agy_rs = fs::read_to_string(repo_root().join("src/agy.rs"))
        .unwrap_or_else(|e| panic!("read src/agy.rs: {e}"));
    let anon_py = fs::read_to_string(repo_root().join("tests/golden/anonymize.py"))
        .unwrap_or_else(|e| panic!("read tests/golden/anonymize.py: {e}"));

    let rs_line = agy_rs
        .lines()
        .find(|line| line.contains("const MODEL_PREFIXES"))
        .unwrap_or_else(|| panic!("MODEL_PREFIXES constant must exist in src/agy.rs"));
    let py_line = anon_py
        .lines()
        .find(|line| line.starts_with("AGY_MODEL_PREFIXES"))
        .unwrap_or_else(|| {
            panic!("AGY_MODEL_PREFIXES constant must exist in tests/golden/anonymize.py")
        });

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
    let text =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("read src/droid-list-keys.tsv: {e}"));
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

#[test]
fn production_code_keeps_code_after_mid_file_cfg_test_and_handles_strings_and_comments() {
    let synthetic = r#"
const URL: &str = "https://example.com"; use crate::after_url;
const ESC_Q: char = '\''; use crate::after_escaped_quote;
const CONT: &str = "line1 \
line2"; use crate::after_continuation;
/* use crate::in_block_comment; */
fn lifetime_fn<'scope>(x: &'scope str) -> &'scope str { use crate::after_lifetime; x }
fn my_std::ignored() {}
use my_crate::ignored_prefix;
#[cfg(test)] fn one_line_helper() { use crate::one_line_test; }
pub fn after_one_line() { use crate::after_one_line_dep; }
#[cfg(test)]
fn array_ret() -> [u8; 4] {
    use crate::array_test_only;
    [0; 4]
}
#[cfg(test)]
fn helper() {
    let _ = "{";
    use crate::test_only;
}
pub fn real_prod() { use crate::after_cfg_test; }
"#;
    let deps = crate_deps(&production_code(synthetic));
    assert!(deps.contains("after_url"), "URL must not truncate line");
    assert!(
        deps.contains("after_escaped_quote"),
        "escaped quote char literal must not desync parser"
    );
    assert!(
        deps.contains("after_continuation"),
        "backslash-newline continuation must preserve line breaks"
    );
    assert!(
        deps.contains("after_lifetime"),
        "lifetime must not be parsed as char literal"
    );
    assert!(
        deps.contains("after_one_line_dep"),
        "single-line #[cfg(test)] item must not swallow next production item"
    );
    assert!(
        deps.contains("after_cfg_test"),
        "production code after mid-file #[cfg(test)] must be scanned"
    );
    for forbidden in [
        "in_block_comment",
        "ignored_prefix",
        "one_line_test",
        "array_test_only",
        "test_only",
    ] {
        assert!(
            !deps.contains(forbidden),
            "unexpected dependency `{forbidden}` leaked into production_code"
        );
    }

    assert_eq!(
        parse_cargo_dependencies(
            "[dependencies] # runtime\njiff = \"0.2\"\n[dependencies.ureq]\nversion = \"3\"\n[target.'cfg(unix)'.dependencies]\nfoo-bar = \"1\"\n[dev-dependencies]\nproptest = \"1\"\n"
        ),
        BTreeSet::from(["foo_bar".to_owned(), "jiff".to_owned(), "ureq".to_owned(),]),
        "parse_cargo_dependencies must handle comments, subtables, and target dependencies"
    );

    let snapshots = fs::read_to_string(repo_root().join("src/snapshots.rs"))
        .unwrap_or_else(|e| panic!("read snapshots: {e}"));
    let prod = production_code(&snapshots);
    assert!(
        prod.contains("fn write_snapshot"),
        "production code after mid-file #[cfg(test)] fn in src/snapshots.rs must be scanned"
    );
    assert!(
        prod.contains("fn record_check"),
        "record_check at end of src/snapshots.rs production section must be scanned"
    );
    assert!(
        !prod.contains("fn snapshot_in_effect"),
        "#[cfg(test)] fn snapshot_in_effect must be skipped"
    );
    assert!(!prod.contains("mod tests"), "mod tests must be skipped");
}

#[test]
fn layer_dependencies_only_point_strictly_downward() {
    let layers: BTreeMap<&str, &str> = LAYER_TABLE.iter().copied().collect();
    for (name, deps) in ALLOWED_DEPS {
        let layer = layers
            .get(name)
            .unwrap_or_else(|| panic!("module `{name}` missing from LAYER_TABLE"));
        let rank = layer_rank(layer).unwrap_or_else(|| {
            panic!("production module `{name}` must have numeric layer, got {layer}")
        });
        for dep in *deps {
            let dep_layer = layers
                .get(dep)
                .unwrap_or_else(|| panic!("dependency `{dep}` missing from LAYER_TABLE"));
            let dep_rank = layer_rank(dep_layer).unwrap_or_else(|| {
                panic!("src/{name}.rs must not depend on {dep_layer} module `{dep}`")
            });
            assert!(
                dep_rank < rank,
                "layer direction violation: src/{name}.rs ({layer}) depends on {dep} ({dep_layer}); dependencies must point strictly downward"
            );
            if *layer == "L2a" {
                assert!(
                    !matches!(*dep_layer, "L2a" | "L2b" | "L2c" | "L3" | "L4"),
                    "session reader src/{name}.rs must not depend on {dep} ({dep_layer})"
                );
            }
        }
    }
}

#[test]
fn layer_table_covers_every_src_module() {
    let modules = src_modules();
    let layer_map: BTreeMap<&str, &str> = LAYER_TABLE.iter().copied().collect();
    let allowed_names: BTreeSet<String> = ALLOWED_DEPS
        .iter()
        .map(|(name, _)| (*name).to_owned())
        .collect();

    let src_names: BTreeSet<String> = modules.keys().cloned().collect();
    let layer_names: BTreeSet<String> = layer_map.keys().map(|&k| k.to_owned()).collect();
    assert_eq!(
        layer_names, src_names,
        "LAYER_TABLE in tests/architecture.rs and src/*.rs drifted out of sync"
    );
    let expected_lib: BTreeSet<String> = src_names
        .iter()
        .filter(|name| !matches!(name.as_str(), "lib" | "main" | "testing"))
        .cloned()
        .collect();
    assert_eq!(
        allowed_names, expected_lib,
        "ALLOWED_DEPS in tests/architecture.rs and src/*.rs drifted out of sync"
    );
}

fn source_names_from_model(model_rs: &str) -> Vec<String> {
    let mut in_impl_source = false;
    let mut in_as_str = false;
    let mut names = Vec::new();
    for line in model_rs.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        if trimmed.starts_with("impl Source ") || trimmed == "impl Source {" {
            in_impl_source = true;
            continue;
        }
        if !in_impl_source {
            continue;
        }
        if trimmed.contains("pub const fn as_str") {
            in_as_str = true;
            continue;
        }
        if !in_as_str {
            if trimmed == "}" {
                in_impl_source = false;
            }
            continue;
        }
        if trimmed == "}" {
            break;
        }
        let code = trimmed.split("//").next().unwrap_or(trimmed);
        if code.contains("Self::")
            && let Some(name) = extract_quoted_strings(code).into_iter().next()
        {
            names.push(name);
        }
    }
    names
}

fn lib_declared_modules(lib_rs: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let stripped = strip_comments_and_strings(lib_rs);
    let mut all = BTreeSet::new();
    let mut cfg_test = BTreeSet::new();
    let mut next_is_test = false;
    for line in stripped.lines() {
        let mut trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(after) = strip_cfg_test_attr(trimmed) {
            next_is_test = true;
            trimmed = after.trim();
            if trimmed.is_empty() {
                continue;
            }
        }
        if let Some(rest) = trimmed.strip_prefix("pub mod ")
            && let Some(name) = rest.strip_suffix(';')
        {
            let name = name.trim().to_owned();
            if next_is_test {
                let _ = cfg_test.insert(name.clone());
            }
            let _ = all.insert(name);
            next_is_test = false;
        } else if !trimmed.starts_with("#[") {
            next_is_test = false;
        }
    }
    (all, cfg_test)
}

#[test]
fn source_enum_matches_readers_app_lib_and_readme() {
    let root = repo_root();
    let model_rs = fs::read_to_string(root.join("src/model.rs")).expect("read src/model.rs");
    let lib_rs = fs::read_to_string(root.join("src/lib.rs")).expect("read src/lib.rs");
    let app_rs = fs::read_to_string(root.join("src/app.rs")).expect("read src/app.rs");
    let readme = fs::read_to_string(root.join("README.md")).expect("read README.md");
    let modules = src_modules();
    let layers: BTreeMap<&str, &str> = LAYER_TABLE.iter().copied().collect();

    let source_names = source_names_from_model(&model_rs);
    assert!(
        !source_names.is_empty(),
        "Source::as_str must define canonical source names"
    );

    let (lib_mods, cfg_test_mods) = lib_declared_modules(&lib_rs);
    let expected_lib_mods: BTreeSet<String> = modules
        .keys()
        .filter(|name| !matches!(name.as_str(), "lib" | "main"))
        .cloned()
        .collect();
    assert_eq!(
        lib_mods, expected_lib_mods,
        "src/lib.rs pub mod declarations must match src/*.rs (excluding lib.rs and main.rs)"
    );
    assert!(
        cfg_test_mods.contains("testing"),
        "src/lib.rs must gate `pub mod testing;` behind #[cfg(test)]"
    );

    let app_prod = production_code(&app_rs);
    let readme_lower = readme.to_lowercase();
    for source in &source_names {
        let reader_src = modules
            .get(source)
            .unwrap_or_else(|| panic!("Source `{source}` has no src/{source}.rs reader module"));
        assert_eq!(
            layers.get(source.as_str()).copied(),
            Some("L2a"),
            "Source reader `{source}` must be classified as L2a"
        );
        assert!(
            production_code(reader_src).contains("pub fn read_sessions"),
            "src/{source}.rs must expose `pub fn read_sessions`"
        );
        assert!(
            lib_mods.contains(source),
            "src/lib.rs must declare `pub mod {source};`"
        );
        assert!(
            app_prod.contains(&format!("{source}::read_sessions")),
            "src/app.rs must wire `{source}::read_sessions`"
        );
        assert!(
            contains_ident(&readme_lower, source),
            "README.md must mention source `{source}` as a standalone word"
        );
    }
}

fn parse_cargo_section_header(trimmed: &str) -> (bool, Option<String>) {
    let header = trimmed
        .split('#')
        .next()
        .unwrap_or(trimmed)
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim();
    if header == "dependencies" || header.ends_with(".dependencies") {
        return (true, None);
    }
    let subtable_dep = header
        .strip_prefix("dependencies.")
        .or_else(|| header.split_once(".dependencies.").map(|(_, r)| r))
        .and_then(|rest| rest.split('.').next())
        .map(str::trim)
        .filter(|dep| !dep.is_empty())
        .map(|dep| dep.replace('-', "_"));
    (false, subtable_dep)
}

fn parse_cargo_dependencies(cargo_toml: &str) -> BTreeSet<String> {
    let mut in_deps = false;
    let mut deps = BTreeSet::new();
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            let (entering, subtable_dep) = parse_cargo_section_header(trimmed);
            in_deps = entering;
            if let Some(dep) = subtable_dep {
                let _ = deps.insert(dep);
            }
            continue;
        }
        if !in_deps {
            continue;
        }
        if let Some((name, _)) = trimmed.split_once('=') {
            let _ = deps.insert(name.trim().replace('-', "_"));
        }
    }
    deps
}

#[test]
fn cargo_dependencies_match_effect_owner_registry() {
    let cargo_toml = fs::read_to_string(repo_root().join("Cargo.toml")).expect("read Cargo.toml");
    let manifest_deps = parse_cargo_dependencies(&cargo_toml);
    let registered_deps: BTreeSet<String> = EFFECT_CRATE_OWNERS
        .iter()
        .map(|(name, _)| (*name).to_owned())
        .collect();
    assert_eq!(
        manifest_deps, registered_deps,
        "Cargo.toml [dependencies] and EFFECT_CRATE_OWNERS in tests/architecture.rs drifted out of sync"
    );
}

fn skip_generic_params(code: &str, mut offset: usize) -> usize {
    let bytes = code.as_bytes();
    while offset < bytes.len() && bytes[offset].is_ascii_whitespace() {
        offset += 1;
    }
    if bytes.get(offset) != Some(&b'<') {
        return offset;
    }
    let mut depth = 1usize;
    offset += 1;
    while offset < bytes.len() && depth > 0 {
        match bytes[offset] {
            b'<' => depth += 1,
            b'>' => depth -= 1,
            _ => {}
        }
        offset += 1;
    }
    offset
}

fn iter_pub_fn_signatures(code: &str) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    let bytes = code.as_bytes();
    let mut offset = 0;
    while let Some(rel) = code.get(offset..).and_then(|tail| tail.find("fn ")) {
        let start = offset + rel;
        let line_start = code
            .get(..start)
            .and_then(|head| head.rfind('\n'))
            .map_or(0, |pos| pos + 1);
        let prefix = code.get(line_start..start).unwrap_or("").trim();
        let after_kw = start + "fn ".len();
        let valid_start = matches!(prefix, "pub" | "pub const" | "pub async" | "pub unsafe");
        if !valid_start {
            offset = after_kw;
            continue;
        }
        let name = leading_ident(code.get(after_kw..).unwrap_or("")).to_owned();
        let after_generics = skip_generic_params(code, after_kw + name.len());
        let Some(open_rel) = code.get(after_generics..).and_then(|tail| tail.find('(')) else {
            break;
        };
        let open = after_generics + open_rel;
        let mut depth = 1usize;
        let mut i = open + 1;
        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        let params = code.get(open + 1..i.saturating_sub(1)).unwrap_or("").trim();
        let rest = code.get(i..).unwrap_or("");
        let end_rel = rest
            .find('{')
            .into_iter()
            .chain(rest.find(';'))
            .min()
            .unwrap_or(0);
        let sig = format!("({params}) {}", rest.get(..end_rel).unwrap_or("").trim());
        found.push((name, params.to_owned(), sig));
        offset = i;
    }
    found
}

fn has_bad_param_type(params: &str, bad: &str) -> bool {
    params.split(',').any(|part| {
        let Some((_, raw_ty)) = part.split_once(':') else {
            return false;
        };
        let ty = raw_ty.trim();
        match bad {
            "bool" => ty == "bool",
            "tuple" => ty.starts_with('('),
            _ => ty.contains(bad),
        }
    })
}

#[test]
fn public_signatures_follow_rust_api_hygiene() {
    let modules = src_modules();
    let bad_param_types = ["bool", "tuple", "&String", "&mut String", "&Vec<"];
    let bad_sig_tokens = ["Rc<", "Arc<", "RefCell<"];

    for (name, source) in &modules {
        if name == "testing" {
            continue;
        }
        for (fn_name, params, sig) in iter_pub_fn_signatures(&production_code(source)) {
            assert!(
                !fn_name.starts_with("get_"),
                "src/{name}.rs: `pub fn {fn_name}` uses a `get_` prefix; omit `get_` on getters"
            );
            for bad in bad_param_types {
                assert!(
                    !has_bad_param_type(&params, bad),
                    "src/{name}.rs: `pub fn {fn_name}` has discouraged parameter `{bad}` in `{sig}`"
                );
            }
            for bad in bad_sig_tokens {
                assert!(
                    !sig.contains(bad),
                    "src/{name}.rs: `pub fn {fn_name}` exposes `{bad}` in public signature `{sig}`"
                );
            }
        }
    }
    assert!(
        has_bad_param_type("x: bool", "bool"),
        "single bool param must be caught"
    );
    assert!(
        has_bad_param_type("a: u32, x: bool", "bool"),
        "trailing bool param must be caught"
    );
}

fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("read dir entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_ignored_tests_in_src_or_integration_tests() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("src"), &mut files);
    collect_rs_files(&root.join("tests"), &mut files);
    for path in files {
        let text = fs::read_to_string(&path).expect("read rust file");
        let stripped = strip_comments_and_strings(&text);
        assert!(
            !stripped.contains("#[ignore"),
            "{} contains #[ignore]; fix the test or code instead of skipping it",
            path.display()
        );
    }
}

fn raw_production_lines(source: &str) -> String {
    let stripped = strip_comments_and_strings(source);
    let mut out = String::new();
    let mut state = SkipState::Keep;
    for (raw_line, clean_line) in source.lines().zip(stripped.lines()) {
        let trimmed = clean_line.trim_start();
        if state == SkipState::Keep
            && let Some(after) = strip_cfg_test_attr(trimmed)
        {
            state = advance_skip_state(
                SkipState::AwaitItemBody {
                    parens: 0,
                    brackets: 0,
                },
                after.trim_start(),
            );
            continue;
        }
        if state == SkipState::Keep {
            out.push_str(raw_line);
            out.push('\n');
            continue;
        }
        state = advance_skip_state(state, trimmed);
    }
    out
}

#[test]
fn no_parallel_source_name_lists_outside_model() {
    let root = repo_root();
    let model_rs = fs::read_to_string(root.join("src/model.rs")).expect("read src/model.rs");
    let source_names = source_names_from_model(&model_rs);
    let modules = src_modules();

    for (name, source) in &modules {
        if matches!(name.as_str(), "model" | "testing") {
            continue;
        }
        // Track #[cfg(test)] using stripped lines so test JSON braces never break skipping.
        let prod = raw_production_lines(source);
        let matches: Vec<&str> = source_names
            .iter()
            .filter(|src_name| prod.contains(&format!("\"{src_name}\"")))
            .map(String::as_str)
            .collect();
        assert!(
            matches.len() < 4,
            "src/{name}.rs duplicates canonical source names {matches:?}; reuse model::Source::ALL instead"
        );
    }
}
