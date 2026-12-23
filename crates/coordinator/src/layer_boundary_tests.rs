//! Architectural boundary guards enforcing:
//! - zero reverse imports from `domain`, `coordinator-infra`, `coordinator-social`, or
//!   `coordinator-competitions` back into `api` or `templates`
//! - zero reverse imports or dependencies from `coordinator-infra`, `coordinator-social`, or
//!   `coordinator-competitions` into `coordinator`, `coordinator-templates`,
//!   `coordinator-ui-assets`, or `maud` (both production and test code)
//! - zero manual SQLite `begin()` / `begin_with()` transactions outside `sole-writer`.

use std::path::{Path, PathBuf};

const PRESENTATION_ROOTS: &[&str] = &["api", "templates"];
const PRESENTATION_CRATES: &[&str] = &["coordinator_templates"];
const INFRA_FORBIDDEN_ROOTS: &[&str] = &[
    "api",
    "templates",
    "domain",
    "config",
    "metrics",
    "startup",
    "satellite_sync",
];
const DOMAIN_CRATE_FORBIDDEN_ROOTS: &[&str] = &[
    "api",
    "templates",
    "domain",
    "infra",
    "config",
    "metrics",
    "startup",
    "satellite_sync",
];
const EXTRACTED_CRATE_FORBIDDEN_CRATES: &[&str] = &[
    "coordinator",
    "coordinator_templates",
    "coordinator_ui_assets",
    "maud",
];
const EXTRACTED_CRATE_FORBIDDEN_DEPS: &[&str] = &[
    "coordinator",
    "coordinator-templates",
    "coordinator-ui-assets",
    "maud",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Ident(String, usize),
    ColonColon,
    LBrace,
    RBrace,
    Comma,
    Other,
}

/// Tokenize Rust source code while skipping line/nested-block comments, char literals, and
/// regular/byte/raw string literals so docs and URL fixtures never cause false positives.
fn tokenize_rust(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut line = 1usize;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];

        // Whitespace / newlines.
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Line comment.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Nested block comment.
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // Raw string literal: r"...", r#"..."#, br"...", br#"..."#, cr"...", cr#"..."#.
        if let Some(after_raw) = skip_raw_string(bytes, i, &mut line) {
            tokens.push(Token::Other);
            i = after_raw;
            continue;
        }

        // Byte/C string literal: b"...", c"...".
        if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
            i = skip_quoted(bytes, i + 2, b'"', &mut line);
            tokens.push(Token::Other);
            continue;
        }

        // Standard string literal.
        if b == b'"' {
            i = skip_quoted(bytes, i + 1, b'"', &mut line);
            tokens.push(Token::Other);
            continue;
        }

        // Byte char literal: b'a', b'\''.
        if b == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
            i = skip_quoted(bytes, i + 2, b'\'', &mut line);
            tokens.push(Token::Other);
            continue;
        }

        // Char literal vs lifetime: `'a` has no closing quote after the ident unless it's a char.
        if b == b'\'' {
            if let Some(next_i) = try_skip_char_literal(bytes, i) {
                i = next_i;
                tokens.push(Token::Other);
                continue;
            }
            i += 1;
            tokens.push(Token::Other);
            continue;
        }

        // `::`
        if b == b':' && i + 1 < len && bytes[i + 1] == b':' {
            tokens.push(Token::ColonColon);
            i += 2;
            continue;
        }

        if b == b'{' {
            tokens.push(Token::LBrace);
            i += 1;
            continue;
        }
        if b == b'}' {
            tokens.push(Token::RBrace);
            i += 1;
            continue;
        }
        if b == b',' {
            tokens.push(Token::Comma);
            i += 1;
            continue;
        }

        // Identifier (including raw identifier `r#ident`).
        if b == b'r'
            && i + 2 < len
            && bytes[i + 1] == b'#'
            && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'_')
        {
            let start_line = line;
            i += 2;
            let ident_start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = String::from_utf8_lossy(&bytes[ident_start..i]).into_owned();
            tokens.push(Token::Ident(ident, start_line));
            continue;
        }

        if b.is_ascii_alphabetic() || b == b'_' {
            let start_line = line;
            let ident_start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = String::from_utf8_lossy(&bytes[ident_start..i]).into_owned();
            tokens.push(Token::Ident(ident, start_line));
            continue;
        }

        tokens.push(Token::Other);
        i += 1;
    }

    tokens
}

fn skip_quoted(bytes: &[u8], mut i: usize, quote: u8, line: &mut usize) -> usize {
    let len = bytes.len();
    while i < len {
        let b = bytes[i];
        if b == b'\\' {
            i = (i + 2).min(len);
            continue;
        }
        if b == b'\n' {
            *line += 1;
        }
        i += 1;
        if b == quote {
            break;
        }
    }
    i
}

fn try_skip_char_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    let i = start + 1;
    if i >= len {
        return None;
    }
    if bytes[i] == b'\\' {
        // Escaped char literal like `'\n'`, `'\''`, `'\x7f'`, `'\u{1f600}'`.
        let mut j = i + 2;
        while j < len && j <= start + 14 && bytes[j] != b'\n' {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            j += 1;
        }
        return None;
    }
    // Plain single UTF-8 scalar char literal: `'x'`.
    let rest = std::str::from_utf8(&bytes[i..]).ok()?;
    let ch = rest.chars().next()?;
    let after = i + ch.len_utf8();
    if after < len && bytes[after] == b'\'' {
        Some(after + 1)
    } else {
        None
    }
}

fn skip_raw_string(bytes: &[u8], start: usize, line: &mut usize) -> Option<usize> {
    let len = bytes.len();
    let mut i = start;
    if i < len && (bytes[i] == b'b' || bytes[i] == b'c') {
        i += 1;
    }
    if i >= len || bytes[i] != b'r' {
        return None;
    }
    i += 1;
    let mut hashes = 0usize;
    while i < len && bytes[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if i >= len || bytes[i] != b'"' {
        return None;
    }
    i += 1;
    while i < len {
        if bytes[i] == b'\n' {
            *line += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && i + 1 + matched < len && bytes[i + 1 + matched] == b'#' {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(len)
}

/// Find every reference to `crate::<root>`, `crate::{ ..., <root>::... }`,
/// `super::...::<root>`, or direct `<crate>::` imports in `source`.
/// Returns `(line, forbidden_name)` pairs.
fn find_forbidden_back_imports(
    source: &str,
    forbidden_roots: &[&str],
    forbidden_crates: &[&str],
) -> Vec<(usize, String)> {
    let tokens = tokenize_rust(source);
    let mut violations = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        if let Token::Ident(name, line) = &tokens[i] {
            if forbidden_crates.contains(&name.as_str()) {
                let preceded_by_colon = i > 0 && matches!(tokens[i - 1], Token::ColonColon);
                let is_root_path = if preceded_by_colon {
                    // Leading `::coordinator_templates::...` is root-anchored when not preceded by
                    // a path-segment identifier (keywords like `use` or non-ident tokens still anchor at root).
                    i < 2
                        || !matches!(
                            &tokens[i - 2],
                            Token::Ident(prev, _)
                                if !matches!(
                                    prev.as_str(),
                                    "use"
                                        | "pub"
                                        | "in"
                                        | "return"
                                        | "as"
                                        | "let"
                                        | "match"
                                        | "if"
                                        | "else"
                                        | "where"
                                        | "impl"
                                        | "for"
                                        | "const"
                                        | "static"
                                        | "type"
                                        | "ref"
                                        | "mut"
                                        | "move"
                                )
                        )
                } else {
                    true
                };
                let is_direct_import = if preceded_by_colon {
                    i >= 2 && matches!(&tokens[i - 2], Token::Ident(prev, _) if prev == "use")
                } else {
                    i > 0
                        && matches!(
                            &tokens[i - 1],
                            Token::Ident(prev, _) if prev == "use" || prev == "crate"
                        )
                };
                if is_root_path
                    && (matches!(tokens.get(i + 1), Some(Token::ColonColon)) || is_direct_import)
                {
                    violations.push((*line, name.clone()));
                    i += 1;
                    continue;
                }
            }
        }

        let is_root_anchor = match &tokens[i] {
            Token::Ident(name, _) if name == "crate" || name == "super" => {
                matches!(tokens.get(i + 1), Some(Token::ColonColon))
            }
            _ => false,
        };

        if !is_root_anchor {
            i += 1;
            continue;
        }

        // Advance past `crate::` or `super::super::...`.
        let mut j = i + 2;
        if matches!(&tokens[i], Token::Ident(name, _) if name == "super") {
            while matches!(tokens.get(j), Some(Token::Ident(n, _)) if n == "super")
                && matches!(tokens.get(j + 1), Some(Token::ColonColon))
            {
                j += 2;
            }
        }

        match tokens.get(j) {
            Some(Token::Ident(name, line)) if forbidden_roots.contains(&name.as_str()) => {
                violations.push((*line, name.clone()));
            }
            Some(Token::LBrace) => {
                // Scan top-level entries inside `crate::{ ... }` (or `super::...::{ ... }`).
                let mut depth = 1usize;
                let mut k = j + 1;
                let mut at_item_start = true;
                while k < tokens.len() && depth > 0 {
                    match &tokens[k] {
                        Token::LBrace => {
                            depth += 1;
                            at_item_start = false;
                        }
                        Token::RBrace => {
                            depth -= 1;
                            at_item_start = false;
                        }
                        Token::Comma if depth == 1 => {
                            at_item_start = true;
                        }
                        Token::Ident(name, line)
                            if depth == 1
                                && at_item_start
                                && forbidden_roots.contains(&name.as_str()) =>
                        {
                            violations.push((*line, name.clone()));
                            at_item_start = false;
                        }
                        _ if depth == 1 => {
                            at_item_start = false;
                        }
                        _ => {}
                    }
                    k += 1;
                }
            }
            _ => {}
        }

        i = j;
    }

    violations
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn domain_and_infra_have_no_reverse_imports_into_api_or_templates() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates_dir = manifest_dir
        .parent()
        .expect("coordinator manifest lives under crates/");
    let mut files = Vec::new();
    collect_rs_files(&manifest_dir.join("src/domain"), &mut files);
    collect_rs_files(&crates_dir.join("coordinator-infra/src"), &mut files);
    collect_rs_files(&crates_dir.join("coordinator-social/src"), &mut files);
    collect_rs_files(&crates_dir.join("coordinator-competitions/src"), &mut files);
    assert!(
        files.len() >= 100,
        "expected to audit domain, coordinator-infra, coordinator-social, and coordinator-competitions Rust sources, found only {} files",
        files.len()
    );

    let mut violations = Vec::new();
    for file in files {
        let source = std::fs::read_to_string(&file)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", file.display()));
        for (line, root) in
            find_forbidden_back_imports(&source, PRESENTATION_ROOTS, PRESENTATION_CRATES)
        {
            let rel = file.strip_prefix(crates_dir).unwrap_or(&file);
            violations.push(format!(
                "{}:{line}: forbidden import of `{root}`",
                rel.display()
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "domain/, coordinator-infra/, coordinator-social/, and coordinator-competitions/ must not import from crate::api, crate::templates, or coordinator_templates:\n{}",
        violations.join("\n")
    );
}

fn assert_no_forbidden_manifest_deps(
    crate_name: &str,
    section_label: &str,
    table: &toml::map::Map<String, toml::Value>,
    forbidden: &[&str],
) {
    for (dep_key, entry) in table {
        assert!(
            !forbidden.contains(&dep_key.as_str()),
            "{crate_name} [{section_label}] must not depend on `{dep_key}`"
        );
        if let Some(pkg) = entry.get("package").and_then(toml::Value::as_str) {
            assert!(
                !forbidden.contains(&pkg),
                "{crate_name} [{section_label}] must not depend on renamed package `{pkg}` (as `{dep_key}`)"
            );
        }
    }
}

fn assert_extracted_crate_boundary(crate_name: &str, min_files: usize, forbidden_roots: &[&str]) {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates_dir = manifest_dir
        .parent()
        .expect("coordinator manifest lives under crates/");
    let crate_dir = crates_dir.join(crate_name);

    let manifest_path = crate_dir.join("Cargo.toml");
    let manifest = std::fs::read_to_string(&manifest_path)
        .unwrap_or_else(|err| panic!("read {}: {err}", manifest_path.display()));
    let parsed: toml::Value = toml::from_str(&manifest)
        .unwrap_or_else(|err| panic!("parse {}: {err}", manifest_path.display()));
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(table) = parsed.get(section).and_then(toml::Value::as_table) {
            assert_no_forbidden_manifest_deps(
                crate_name,
                section,
                table,
                EXTRACTED_CRATE_FORBIDDEN_DEPS,
            );
        }
    }
    if let Some(targets) = parsed.get("target").and_then(toml::Value::as_table) {
        for (cfg, target_val) in targets {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(table) = target_val.get(section).and_then(toml::Value::as_table) {
                    assert_no_forbidden_manifest_deps(
                        crate_name,
                        &format!("target.{cfg}.{section}"),
                        table,
                        EXTRACTED_CRATE_FORBIDDEN_DEPS,
                    );
                }
            }
        }
    }

    let mut files = Vec::new();
    collect_rs_files(&crate_dir.join("src"), &mut files);
    assert!(
        files.len() >= min_files,
        "expected to audit {crate_name} Rust sources, found only {} files",
        files.len()
    );

    let mut violations = Vec::new();
    for file in files {
        let source = std::fs::read_to_string(&file)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", file.display()));
        for (line, root) in
            find_forbidden_back_imports(&source, forbidden_roots, EXTRACTED_CRATE_FORBIDDEN_CRATES)
        {
            let rel = file.strip_prefix(crates_dir).unwrap_or(&file);
            violations.push(format!(
                "{}:{line}: forbidden import of `{root}` in {crate_name}/",
                rel.display()
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "{crate_name}/ must not import from coordinator, coordinator_templates, coordinator_ui_assets, maud, or coordinator-local modules:\n{}",
        violations.join("\n")
    );
}

#[test]
fn infra_crate_has_no_reverse_imports_into_coordinator_templates_or_maud() {
    assert_extracted_crate_boundary("coordinator-infra", 15, INFRA_FORBIDDEN_ROOTS);
}

#[test]
fn weather_crate_has_no_reverse_imports_into_coordinator_templates_or_maud() {
    assert_extracted_crate_boundary("coordinator-weather", 4, DOMAIN_CRATE_FORBIDDEN_ROOTS);
}

#[test]
fn social_crate_has_no_reverse_imports_into_coordinator_templates_or_maud() {
    assert_extracted_crate_boundary("coordinator-social", 8, DOMAIN_CRATE_FORBIDDEN_ROOTS);
}

#[test]
fn competitions_crate_has_no_reverse_imports_into_coordinator_templates_or_maud() {
    assert_extracted_crate_boundary("coordinator-competitions", 80, DOMAIN_CRATE_FORBIDDEN_ROOTS);
}

/// Every write transaction is opened with `BEGIN IMMEDIATE` inside `sole-writer`,
/// so production stores in `coordinator` must never open manual `BEGIN` / `begin_with`
/// transactions. (`coordinator-infra`, `coordinator-social`, and `coordinator-competitions`
/// carry their own sibling guards over their own `src/`.)
#[test]
fn write_transactions_take_the_write_lock_when_they_begin() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    coordinator_infra::db::sole_writer_audit::assert_sole_writer_owns_transactions(
        &manifest_dir.join("src"),
        "coordinator",
        20,
    );
}

#[test]
fn write_lock_audit_catches_begin_after_inline_cfg_test_helper() {
    let source = "\
        #[cfg(test)]\n\
        fn helper() { let _ = conn.begin(); }\n\
        pub fn prod() { let _ = conn.begin(); }\n";
    assert_eq!(
        coordinator_infra::db::sole_writer_audit::find_manual_write_transactions(source),
        vec![3]
    );
}

#[test]
fn back_import_scanner_catches_direct_grouped_inline_and_super_imports_only() {
    let scan_presentation =
        |src: &str| find_forbidden_back_imports(src, PRESENTATION_ROOTS, PRESENTATION_CRATES);
    let scan_infra = |src: &str| {
        find_forbidden_back_imports(src, INFRA_FORBIDDEN_ROOTS, EXTRACTED_CRATE_FORBIDDEN_CRATES)
    };

    assert_eq!(
        scan_presentation("use crate::api::request_context::ParentRequestId;"),
        vec![(1, "api".to_owned())]
    );
    assert_eq!(
        scan_presentation("use crate::templates::pages::competitions::Tab;"),
        vec![(1, "templates".to_owned())]
    );
    assert_eq!(
        scan_presentation(
            "use crate::{\n    domain::Error,\n    api::routes::RegisterPayload,\n    templates::format,\n};"
        ),
        vec![(3, "api".to_owned()), (4, "templates".to_owned())]
    );
    assert_eq!(
        scan_presentation("fn f() { let _ = crate::api::routes::Foo::new(); }"),
        vec![(1, "api".to_owned())]
    );
    assert_eq!(
        scan_presentation("use super::super::api::extractors::create_auth_event;"),
        vec![(1, "api".to_owned())]
    );
    assert_eq!(
        scan_presentation("use coordinator_templates::pages::competitions::Tab;"),
        vec![(1, "coordinator_templates".to_owned())]
    );
    assert_eq!(
        scan_presentation("fn f() { let _ = ::coordinator_templates::foo; }"),
        vec![(1, "coordinator_templates".to_owned())]
    );
    assert_eq!(
        scan_presentation("use ::coordinator_templates::pages::competitions::Tab;"),
        vec![(1, "coordinator_templates".to_owned())]
    );
    assert_eq!(
        scan_presentation("use coordinator_templates as t;"),
        vec![(1, "coordinator_templates".to_owned())]
    );
    assert_eq!(
        scan_presentation("extern crate coordinator_templates;"),
        vec![(1, "coordinator_templates".to_owned())]
    );
    assert_eq!(
        scan_infra("use crate::{\n    domain::Coordinator,\n    config::DBSettings,\n    metrics::CPFP_BUMPS,\n    startup::AppState,\n    satellite_sync::run,\n};\nuse maud::html;\nuse coordinator::domain::Coordinator;\nuse coordinator_ui_assets::ASSETS;"),
        vec![
            (2, "domain".to_owned()),
            (3, "config".to_owned()),
            (4, "metrics".to_owned()),
            (5, "startup".to_owned()),
            (6, "satellite_sync".to_owned()),
            (8, "maud".to_owned()),
            (9, "coordinator".to_owned()),
            (10, "coordinator_ui_assets".to_owned()),
        ]
    );

    // Comments, strings, raw strings, external crates, and non-root submodules are allowed.
    let allowed = r###"
        /// checks it is one of `templates::assets::AVATARS` or `crate::api::routes`.
        /* crate::api::foo /* nested crate::templates::bar */ */
        use crate::domain::api_client::Client;
        use keymeld_gateway::api::Session;
        const URL: &str = "/api/v1/competitions";
        const RAW: &str = r#"use crate::api::foo; use crate::templates::bar;"#;
        const CHAR: char = '\'';
        fn lifetime<'a>(x: &'a str) -> &'a str { x }
    "###;
    assert_eq!(scan_presentation(allowed), Vec::new());

    let allowed_infra = r###"
        /// `crate::domain::Coordinator` in docs is ignored.
        use coordinator_config::DBSettings;
        use coordinator_metrics::allocator_trimmed;
        use coordinator_core::PaymentStatus;
        use crate::infra::secrets::get_key;
    "###;
    assert_eq!(scan_infra(allowed_infra), Vec::new());
}
