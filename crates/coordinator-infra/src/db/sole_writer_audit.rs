//! Static audit ensuring production code never opens manual SQLite transactions
//! (`conn.begin()`, `pool.begin()`, `db.begin()`, `.begin_with(`) outside `sole-writer`.
//!
//! Unlike a naive `.take_while(|line| line.trim() != "#[cfg(test)]")`, this scanner strips
//! comments, string/char literals, and only the individual item annotated with `#[cfg(test)]`
//! so an inline `#[cfg(test)]` helper never hides production code that follows it.

use std::path::{Path, PathBuf};

/// Return 1-based line numbers of any manual `begin()` / `begin_with()` call in non-test
/// production code within `source`.
pub fn find_manual_write_transactions(source: &str) -> Vec<usize> {
    let stripped = strip_comments_strings_and_cfg_test_items(source);
    stripped
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            line.contains("conn.begin()")
                || line.contains("pool.begin()")
                || line.contains("db.begin()")
                || line.contains(".begin_with(")
        })
        .map(|(number, _)| number + 1)
        .collect()
}

/// Assert that no production `.rs` file under `src_dir` opens manual SQLite transactions.
pub fn assert_sole_writer_owns_transactions(src_dir: &Path, crate_name: &str, min_files: usize) {
    fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", dir.display()))
            .map(|entry| entry.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                collect_rs(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    let mut found = Vec::new();
    collect_rs(src_dir, &mut found);
    assert!(
        found.len() >= min_files,
        "expected to audit {crate_name} sources, found only {}",
        found.len()
    );

    let manual_tx: Vec<String> = found
        .iter()
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name != "tests.rs" && !name.ends_with("_tests.rs")
        })
        .flat_map(|path| {
            let source = std::fs::read_to_string(path)
                .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
            find_manual_write_transactions(&source)
                .into_iter()
                .map(|line| format!("{}:{line}", path.display()))
                .collect::<Vec<_>>()
        })
        .collect();

    assert!(
        manual_tx.is_empty(),
        "sole-writer owns BEGIN IMMEDIATE transactions; remove manual begin calls: {manual_tx:?}"
    );
}

fn push_masked(out: &mut String, slice: &[u8]) {
    out.push(' ');
    for &b in slice {
        if b == b'\n' {
            out.push('\n');
        }
    }
}

fn strip_comments_strings_and_cfg_test_items(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if let Some(end) = skip_comment_or_literal(bytes, i) {
            push_masked(&mut out, &bytes[i..end]);
            i = end;
            continue;
        }
        if let Some(after_attr) = match_cfg_test_attr(bytes, i) {
            let end = skip_annotated_item(bytes, after_attr);
            push_masked(&mut out, &bytes[i..end]);
            i = end;
            continue;
        }
        let ch = source[i..].chars().next().expect("valid UTF-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn skip_comment(bytes: &[u8], i: usize) -> Option<usize> {
    let len = bytes.len();
    if i + 1 >= len || bytes[i] != b'/' {
        return None;
    }
    if bytes[i + 1] == b'/' {
        let mut j = i + 2;
        while j < len && bytes[j] != b'\n' {
            j += 1;
        }
        return Some(j);
    }
    if bytes[i + 1] == b'*' {
        let mut j = i + 2;
        let mut depth = 1usize;
        while j < len && depth > 0 {
            if bytes[j] == b'/' && j + 1 < len && bytes[j + 1] == b'*' {
                depth += 1;
                j += 2;
            } else if bytes[j] == b'*' && j + 1 < len && bytes[j + 1] == b'/' {
                depth -= 1;
                j += 2;
            } else {
                j += 1;
            }
        }
        return Some(j);
    }
    None
}

fn skip_quoted(bytes: &[u8], mut i: usize, quote: u8) -> usize {
    let len = bytes.len();
    while i < len {
        let b = bytes[i];
        if b == b'\\' {
            i = (i + 2).min(len);
            continue;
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
        let mut j = i + 2;
        while j < len && j <= start + 14 && bytes[j] != b'\n' {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            j += 1;
        }
        return None;
    }
    let rest = std::str::from_utf8(&bytes[i..]).ok()?;
    let ch = rest.chars().next()?;
    let after = i + ch.len_utf8();
    if after < len && bytes[after] == b'\'' {
        Some(after + 1)
    } else {
        None
    }
}

fn skip_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start > 0 && is_ident_continue(bytes[start - 1]) {
        return None;
    }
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

fn skip_comment_or_literal(bytes: &[u8], i: usize) -> Option<usize> {
    let len = bytes.len();
    let b = bytes[i];
    if let Some(end) = skip_comment(bytes, i) {
        return Some(end);
    }
    if let Some(end) = skip_raw_string(bytes, i) {
        return Some(end);
    }
    let prev_ident = i > 0 && is_ident_continue(bytes[i - 1]);
    if !prev_ident && (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
        return Some(skip_quoted(bytes, i + 2, b'"'));
    }
    if b == b'"' {
        return Some(skip_quoted(bytes, i + 1, b'"'));
    }
    if !prev_ident && b == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
        return Some(skip_quoted(bytes, i + 2, b'\''));
    }
    if b == b'\'' {
        return try_skip_char_literal(bytes, i);
    }
    None
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    while i < len {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if let Some(end) = skip_comment(bytes, i) {
            i = end;
        } else {
            break;
        }
    }
    i
}

fn match_exact_ident(bytes: &[u8], i: usize, expected: &[u8]) -> Option<usize> {
    let end = i + expected.len();
    if end > bytes.len() || &bytes[i..end] != expected {
        return None;
    }
    if end < bytes.len() && is_ident_continue(bytes[end]) {
        return None;
    }
    Some(end)
}

/// Match an outer `#[cfg(test)]` attribute (allowing whitespace/comments between tokens).
fn match_cfg_test_attr(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) != Some(&b'#') {
        return None;
    }
    let mut j = skip_ws_and_comments(bytes, i + 1);
    if bytes.get(j) != Some(&b'[') {
        return None;
    }
    j = skip_ws_and_comments(bytes, j + 1);
    j = match_exact_ident(bytes, j, b"cfg")?;
    j = skip_ws_and_comments(bytes, j);
    if bytes.get(j) != Some(&b'(') {
        return None;
    }
    j = skip_ws_and_comments(bytes, j + 1);
    j = match_exact_ident(bytes, j, b"test")?;
    j = skip_ws_and_comments(bytes, j);
    if bytes.get(j) != Some(&b')') {
        return None;
    }
    j = skip_ws_and_comments(bytes, j + 1);
    if bytes.get(j) != Some(&b']') {
        return None;
    }
    Some(j + 1)
}

/// Skip any stacked outer attribute `#[...]` following `#[cfg(test)]`.
fn skip_outer_attr(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) != Some(&b'#') {
        return None;
    }
    let mut j = skip_ws_and_comments(bytes, i + 1);
    if bytes.get(j) != Some(&b'[') {
        return None;
    }
    j += 1;
    let mut depth = 1usize;
    let len = bytes.len();
    while j < len && depth > 0 {
        if let Some(end) = skip_comment_or_literal(bytes, j) {
            j = end;
            continue;
        }
        match bytes[j] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        j += 1;
    }
    Some(j)
}

/// Skip the single Rust item annotated by `#[cfg(test)]`, ending at its matching `}` or
/// top-level `;` (ignoring any delimiters inside comments, literals, `(...)`, or `[...]`).
fn skip_annotated_item(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    loop {
        i = skip_ws_and_comments(bytes, i);
        if let Some(next) = skip_outer_attr(bytes, i) {
            i = next;
        } else {
            break;
        }
    }

    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;

    while i < len {
        if let Some(end) = skip_comment_or_literal(bytes, i) {
            i = end;
            continue;
        }
        match bytes[i] {
            b'(' if brace_depth == 0 => paren_depth += 1,
            b')' if brace_depth == 0 => paren_depth = paren_depth.saturating_sub(1),
            b'[' if brace_depth == 0 => bracket_depth += 1,
            b']' if brace_depth == 0 => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' if paren_depth == 0 && bracket_depth == 0 => brace_depth += 1,
            b'}' if brace_depth > 0 => {
                brace_depth -= 1;
                if brace_depth == 0 {
                    return i + 1;
                }
            }
            b';' if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 => {
                return i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    len
}
