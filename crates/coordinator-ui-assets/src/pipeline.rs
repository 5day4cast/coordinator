//! Pure asset-bundling helpers shared between `build.rs` and crate unit tests.

use std::{
    error::Error,
    fs, io,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

/// Directories whose scripts make up the public site's bundle, in load order.
pub const PUBLIC_DIRS: &[&str] = &["shared", "components", "fragments", "pages", "layouts"];
/// The public bundle's entry point; it runs after every other script.
pub const PUBLIC_ENTRY: &str = "base.js";
/// Fonts under `vendor/fonts`: the constant naming each and its file stem.
pub const FONTS: &[(&str, &str)] = &[
    ("BARLOW_CONDENSED_600", "barlow-condensed-600"),
    ("BARLOW_CONDENSED_700", "barlow-condensed-700"),
    ("BARLOW_CONDENSED_700_ITALIC", "barlow-condensed-700-italic"),
    ("PUBLIC_SANS", "public-sans"),
    ("VT323", "vt323"),
];

/// Minimal font reference needed to rewrite `"font:<stem>"` placeholders in CSS.
pub struct FontRef<'a> {
    pub stem: &'a str,
    pub extension: &'a str,
    pub bytes: &'a [u8],
}

/// `/assets/<stem>.<first 16 hex digits of its SHA-256>.<extension>`.
pub fn url(stem: &str, extension: &str, bytes: &[u8]) -> String {
    let digest = hex::encode(Sha256::digest(bytes));
    format!("/assets/{stem}.{}.{extension}", &digest[..16])
}

/// Recursively collects every subdirectory and file under `directory`.
pub fn collect(
    directory: &Path,
    dirs: &mut Vec<PathBuf>,
    files: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            dirs.push(path.clone());
            collect(&path, dirs, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

pub fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|found| found == extension)
}

/// Template files consumed by the browser asset bundle.
///
/// Excluding `.rs` files here ensures editing Rust templates in `crates/coordinator`
/// never re-runs the `oxc`/`lightningcss` build script.
pub fn is_template_asset(path: &Path) -> bool {
    has_extension(path, "js") || has_extension(path, "css") || has_extension(path, "svg")
}

/// Sorted paths (relative to `templates`, forward-slash separated) of every
/// `.js`, `.css`, and `.svg` asset under `templates`.
pub fn template_asset_manifest(templates: &Path, files: &[PathBuf]) -> Result<Vec<String>, String> {
    let mut manifest = Vec::new();
    for file in files {
        if !is_template_asset(file) {
            continue;
        }
        let rel = file
            .strip_prefix(templates)
            .map_err(|e| format!("template asset outside templates root: {e}"))?
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 template asset path: {}", file.display()))?
            .replace('\\', "/");
        manifest.push(rel);
    }
    manifest.sort();
    Ok(manifest)
}

/// Computes the template paths to pass to `cargo::rerun-if-changed`.
///
/// Cargo walks any directory passed to `rerun-if-changed` recursively, so watching a
/// directory that contains `.rs` files (directly or in any subdirectory) would force
/// `oxc` and `lightningcss` to re-run whenever Rust template code changes. Instead:
/// - Watch the top-most asset-only template directories (containing at least one asset
///   file and zero `.rs` files anywhere in their subtree, e.g. `templates/shared` and
///   `templates/static`) so new asset files there are discovered automatically.
/// - Watch every individual `.js`, `.css`, and `.svg` file outside those asset-only
///   directories (co-located inside `.rs`-bearing directories), and never watch any
///   `.rs`-bearing directory itself.
pub fn template_watch_paths(templates: &Path, dirs: &[PathBuf], files: &[PathBuf]) -> Vec<PathBuf> {
    let mut candidate_dirs = Vec::with_capacity(dirs.len() + 1);
    candidate_dirs.push(templates.to_path_buf());
    candidate_dirs.extend(dirs.iter().cloned());
    candidate_dirs.sort();

    let mut asset_only_dirs: Vec<PathBuf> = Vec::new();
    for dir in candidate_dirs {
        let has_rust = files
            .iter()
            .any(|file| file.starts_with(&dir) && has_extension(file, "rs"));
        let has_asset = files
            .iter()
            .any(|file| file.starts_with(&dir) && is_template_asset(file));
        if has_rust || !has_asset {
            continue;
        }
        if asset_only_dirs
            .iter()
            .any(|watched| dir.starts_with(watched))
        {
            continue;
        }
        asset_only_dirs.push(dir);
    }

    let mut watch_paths = asset_only_dirs.clone();
    for file in files {
        if !is_template_asset(file) {
            continue;
        }
        if asset_only_dirs
            .iter()
            .any(|watched| file.starts_with(watched))
        {
            continue;
        }
        watch_paths.push(file.clone());
    }
    watch_paths
}

/// Scripts under `dirs`, one directory after another, each sorted by path.
pub fn scripts_in(templates: &Path, dirs: &[&str], files: &[PathBuf]) -> Vec<PathBuf> {
    dirs.iter()
        .flat_map(|dir| {
            let root = templates.join(dir);
            files
                .iter()
                .filter(move |file| file.starts_with(&root) && has_extension(file, "js"))
                .cloned()
        })
        .collect()
}

pub fn public_scripts(templates: &Path, files: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut scripts = scripts_in(templates, PUBLIC_DIRS, files);
    let entry = scripts
        .iter()
        .position(|file| file.file_name().is_some_and(|name| name == PUBLIC_ENTRY))
        .ok_or_else(|| format!("the public bundle needs its entry point {PUBLIC_ENTRY}"))?;
    let entry = scripts.remove(entry);
    scripts.push(entry);
    Ok(scripts)
}

/// Runs a bundle inside one function, so that its scripts share their
/// top-level names (the wallet session in shared/wasm.js above all) without
/// putting them on `window`. Only what a script assigns to `window` is global.
pub fn private_scope(bundle: Vec<u8>) -> Vec<u8> {
    let mut wrapped = b"(()=>{\n".to_vec();
    wrapped.extend(bundle);
    wrapped.extend(b"})();\n");
    wrapped
}

/// Global styles first, then every component's styles, with each `"font:<stem>"`
/// rewritten to that font's hashed URL.
pub fn combine_and_rewrite_css(
    base: &Path,
    files: &[PathBuf],
    fonts: &[FontRef<'_>],
) -> Result<String, Box<dyn Error>> {
    let mut css = fs::read_to_string(base)?;
    for file in files {
        if has_extension(file, "css") && file != base {
            css.push('\n');
            css.push_str(&fs::read_to_string(file)?);
        }
    }
    for font in fonts {
        css = css.replace(
            &format!("\"font:{}\"", font.stem),
            &format!("\"{}\"", url(font.stem, font.extension, font.bytes)),
        );
    }
    if let Some(at) = css.find("\"font:") {
        let name: String = css[at..].chars().take(40).collect();
        return Err(format!("styles.css names a font that isn't bundled: {name}").into());
    }
    Ok(css)
}

pub fn weatherstar_content_type(file: &Path) -> Result<&'static str, String> {
    match file.extension().and_then(|extension| extension.to_str()) {
        Some("html") => Ok("text/html; charset=utf-8"),
        Some("js" | "mjs") => Ok("text/javascript; charset=utf-8"),
        Some("css") => Ok("text/css; charset=utf-8"),
        Some("json") => Ok("application/json"),
        Some("txt") | None => Ok("text/plain; charset=utf-8"),
        Some("woff") => Ok("font/woff"),
        Some("png") => Ok("image/png"),
        Some("gif") => Ok("image/gif"),
        Some("webp") => Ok("image/webp"),
        Some("svg") => Ok("image/svg+xml"),
        Some("ico") => Ok("image/x-icon"),
        Some(other) => Err(format!("WeatherStar file of unknown type: {other}")),
    }
}
