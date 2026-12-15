//! Browser assets bundled at build time and embedded in the binary.
//!
//! Owning the `oxc` (JS) and `lightningcss` (CSS) build pipeline in this crate
//! keeps `crates/coordinator-templates` and `crates/coordinator` free of
//! asset-bundling build dependencies so editing Rust code never re-runs JS/CSS
//! minification.

/// One embedded file: its hashed URL, type and bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asset {
    pub url: &'static str,
    pub content_type: &'static str,
    pub bytes: &'static [u8],
}

/// An avatar a player may pick (`vendor/avatars`): the animated icon, and its first frame for
/// players who ask for reduced motion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Avatar {
    /// What the account stores: the icon's file stem, so it never changes.
    pub id: &'static str,
    pub animated: Asset,
    pub still: Asset,
}

include!(concat!(env!("OUT_DIR"), "/assets.rs"));
include!(concat!(env!("OUT_DIR"), "/weatherstar.rs"));

/// The asset served at `/assets/{file}`.
pub fn find(file: &str) -> Option<&'static Asset> {
    ALL.iter()
        .find(|asset| asset.url.strip_prefix("/assets/") == Some(file))
}

/// The avatar an account stores as `id`.
pub fn avatar(id: &str) -> Option<&'static Avatar> {
    AVATARS.iter().find(|avatar| avatar.id == id)
}

#[cfg(test)]
mod pipeline;

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        fs,
        path::{Path, PathBuf},
    };

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::pipeline::{
        collect, combine_and_rewrite_css, has_extension, is_template_asset, private_scope,
        public_scripts, scripts_in, template_asset_manifest, template_watch_paths, url,
        weatherstar_content_type, FontRef, FONTS, PUBLIC_DIRS, PUBLIC_ENTRY,
    };

    #[test]
    fn all_assets_have_unique_urls_matching_sha256_of_embedded_bytes() {
        assert!(!ALL.is_empty());
        let mut seen = HashSet::new();
        for asset in ALL {
            assert!(!asset.bytes.is_empty(), "{} is empty", asset.url);
            assert!(seen.insert(asset.url), "duplicate URL: {}", asset.url);

            let file = asset
                .url
                .strip_prefix("/assets/")
                .expect("asset URL must start with /assets/");
            let parts: Vec<_> = file.split('.').collect();
            assert_eq!(
                parts.len(),
                3,
                "expected <stem>.<hash>.<ext>, got {}",
                asset.url
            );
            let expected_hash = &hex::encode(Sha256::digest(asset.bytes))[..16];
            assert_eq!(
                parts[1], expected_hash,
                "content hash mismatch for {}",
                asset.url
            );
            assert_eq!(find(file), Some(asset));
        }

        assert_eq!(find("app.js"), None);
        assert_eq!(find("app.0000000000000000.js"), None);
    }

    #[test]
    fn script_bundles_preserve_scope_and_minification_invariants() {
        for (name, asset) in [
            ("app", &APP_JS),
            ("admin-theme", &ADMIN_THEME_JS),
            ("weather-map", &WEATHER_MAP_JS),
            ("recover", &RECOVER_JS),
        ] {
            assert_eq!(asset.content_type, "text/javascript; charset=utf-8");
            let code = std::str::from_utf8(asset.bytes)
                .unwrap_or_else(|e| panic!("{name} is not UTF-8: {e}"));
            assert!(
                code.starts_with("(()=>{\n"),
                "{name} must start with private scope IIFE"
            );
            assert!(
                code.ends_with("})();\n"),
                "{name} must end with private scope IIFE"
            );
        }

        // Workers run in their own global scope and must not be wrapped in an IIFE.
        for (name, asset) in [
            ("login-worker", &LOGIN_WORKER_JS),
            ("pow-worker", &POW_WORKER_JS),
        ] {
            assert_eq!(asset.content_type, "text/javascript; charset=utf-8");
            let code = std::str::from_utf8(asset.bytes)
                .unwrap_or_else(|e| panic!("{name} is not UTF-8: {e}"));
            assert!(
                !code.starts_with("(()=>{\n"),
                "{name} worker must not be wrapped in private scope IIFE"
            );
            assert!(code.ends_with(";\n"));
        }

        // Minified app bundle must be strictly smaller than raw concatenated public JS.
        let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../coordinator-templates/src");
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        collect(&templates, &mut dirs, &mut files).unwrap();
        files.sort();
        let raw_len: usize = public_scripts(&templates, &files)
            .unwrap()
            .iter()
            .map(|p| fs::read(p).unwrap().len())
            .sum();
        assert!(
            APP_JS.bytes.len() < raw_len,
            "minified APP_JS ({}) should be smaller than raw JS ({raw_len})",
            APP_JS.bytes.len()
        );
    }

    #[test]
    fn stylesheet_rewrites_every_font_url_and_minifies_css() {
        assert_eq!(STYLES_CSS.content_type, "text/css; charset=utf-8");
        let css = std::str::from_utf8(STYLES_CSS.bytes).expect("styles.css is UTF-8");
        assert!(
            !css.contains("\"font:"),
            "styles.css still contains an unresolved font placeholder"
        );
        assert!(
            !css.contains("/*"),
            "minified styles.css should strip CSS comments"
        );

        for font in [
            &BARLOW_CONDENSED_600,
            &BARLOW_CONDENSED_700,
            &BARLOW_CONDENSED_700_ITALIC,
            &PUBLIC_SANS,
            &VT323,
        ] {
            assert_eq!(font.content_type, "font/woff2");
            assert!(
                css.contains(font.url),
                "styles.css must reference bundled font {}",
                font.url
            );
            let file = font.url.strip_prefix("/assets/").unwrap();
            assert_eq!(find(file), Some(font));
        }

        let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../coordinator-templates/src");
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        collect(&templates, &mut dirs, &mut files).unwrap();
        let raw_css_len: usize = files
            .iter()
            .filter(|f| has_extension(f, "css"))
            .map(|f| fs::read(f).unwrap().len())
            .sum();
        assert!(
            STYLES_CSS.bytes.len() < raw_css_len,
            "minified STYLES_CSS ({}) should be smaller than raw CSS ({raw_css_len})",
            STYLES_CSS.bytes.len()
        );
    }

    #[test]
    fn avatars_match_order_txt_and_are_registered_in_all() {
        let order_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/avatars/order.txt");
        let expected_ids: Vec<String> = fs::read_to_string(order_path)
            .unwrap()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        let actual_ids: Vec<&str> = AVATARS.iter().map(|entry| entry.id).collect();
        assert_eq!(actual_ids, expected_ids);

        for entry in AVATARS {
            assert_eq!(avatar(entry.id), Some(entry));
            assert_eq!(entry.animated.content_type, "image/gif");
            assert_eq!(entry.still.content_type, "image/png");
            assert_eq!(
                find(entry.animated.url.strip_prefix("/assets/").unwrap()),
                Some(&entry.animated)
            );
            assert_eq!(
                find(entry.still.url.strip_prefix("/assets/").unwrap()),
                Some(&entry.still)
            );
        }
        assert_eq!(avatar("nonexistent-avatar-id"), None);
    }

    #[test]
    fn weatherstar_excludes_readme_and_embeds_hashed_assets() {
        assert!(!WEATHERSTAR.is_empty());
        let mut paths = HashSet::new();
        for &(path, content_type, bytes) in WEATHERSTAR {
            assert_ne!(path, "README.md");
            assert!(paths.insert(path), "duplicate WeatherStar path: {path}");
            assert!(!content_type.is_empty());
            assert!(!bytes.is_empty(), "empty WeatherStar file: {path}");
        }

        let file = |target: &str| {
            WEATHERSTAR
                .iter()
                .find(|(path, ..)| *path == target)
                .unwrap_or_else(|| panic!("missing WeatherStar file {target}"))
                .2
        };
        let html = std::str::from_utf8(file("index.html")).unwrap();
        for path in ["resources/ws.min.js", "resources/ws.min.css"] {
            let hash = &hex::encode(Sha256::digest(file(path)))[..12];
            assert!(
                html.contains(&format!("\"{path}?_={hash}\"")),
                "index.html should load {path}?_={hash}"
            );
        }
    }

    #[test]
    fn pipeline_url_and_private_scope_are_deterministic() {
        let first = url("app", "js", b"console.log(1);");
        let second = url("app", "js", b"console.log(1);");
        let changed = url("app", "js", b"console.log(2);");
        assert_eq!(first, second);
        assert_ne!(first, changed);
        assert!(first.starts_with("/assets/app."));
        assert!(first.ends_with(".js"));
        let hash = first
            .strip_prefix("/assets/app.")
            .unwrap()
            .strip_suffix(".js")
            .unwrap();
        assert_eq!(hash.len(), 16);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));

        assert_eq!(
            private_scope(b"const x=1;\n".to_vec()),
            b"(()=>{\nconst x=1;\n})();\n"
        );
    }

    #[test]
    fn pipeline_template_asset_filter_excludes_rust_files() {
        assert!(is_template_asset(Path::new("pages/watch/watch.js")));
        assert!(is_template_asset(Path::new("static/styles.css")));
        assert!(is_template_asset(Path::new("static/usa-map.svg")));
        assert!(!is_template_asset(Path::new("pages/watch/mod.rs")));
        assert!(!is_template_asset(Path::new("README.md")));
        assert!(!is_template_asset(Path::new("admin/map-land.path")));
        assert!(!is_template_asset(Path::new("no_extension")));
    }

    #[test]
    fn pipeline_scripts_in_and_public_scripts_order_and_validate_entry() {
        let root = Path::new("/templates");
        let mut files = vec![
            root.join("layouts/base/base.js"),
            root.join("layouts/base/mod.rs"),
            root.join("pages/zeta.js"),
            root.join("pages/alpha.js"),
            root.join("shared/wasm.js"),
            root.join("components/modal.js"),
            root.join("admin/theme.js"),
        ];
        files.sort();

        let ordered = scripts_in(root, PUBLIC_DIRS, &files);
        assert_eq!(
            ordered,
            vec![
                root.join("shared/wasm.js"),
                root.join("components/modal.js"),
                root.join("pages/alpha.js"),
                root.join("pages/zeta.js"),
                root.join("layouts/base/base.js"),
            ]
        );

        // Even when base.js appears before another layout script, public_scripts moves it last.
        let mut with_extra_layout = files.clone();
        with_extra_layout.push(root.join("layouts/zebra.js"));
        with_extra_layout.sort();
        let public = public_scripts(root, &with_extra_layout).unwrap();
        assert_eq!(
            public.last().and_then(|p| p.file_name()).unwrap(),
            PUBLIC_ENTRY
        );
        assert_eq!(public.len(), 6);

        let without_entry: Vec<PathBuf> = files
            .into_iter()
            .filter(|p| p.file_name().is_none_or(|n| n != PUBLIC_ENTRY))
            .collect();
        let err = public_scripts(root, &without_entry).unwrap_err();
        assert!(err.contains(PUBLIC_ENTRY));
    }

    #[test]
    fn pipeline_combine_css_rewrites_fonts_and_rejects_unknown_font() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("styles.css");
        let extra = dir.path().join("component.css");
        let ignored = dir.path().join("mod.rs");
        fs::write(&base, "@font-face { src: url(\"font:vt323\"); }").unwrap();
        fs::write(&extra, ".card { color: red; }").unwrap();
        fs::write(&ignored, "fn ignored() {}").unwrap();

        let font = FontRef {
            stem: FONTS[4].1,
            extension: "woff2",
            bytes: b"woff2-bytes",
        };
        let expected_font_url = url("vt323", "woff2", b"woff2-bytes");

        let mut dirs = Vec::new();
        let mut files = Vec::new();
        collect(dir.path(), &mut dirs, &mut files).unwrap();
        files.sort();

        let combined = combine_and_rewrite_css(&base, &files, &[font]).unwrap();
        assert!(combined.starts_with("@font-face"));
        assert!(combined.contains(&format!("\"{expected_font_url}\"")));
        assert!(combined.ends_with("\n.card { color: red; }"));
        assert!(!combined.contains("fn ignored"));

        fs::write(&base, "@font-face { src: url(\"font:missing\"); }").unwrap();
        let err = combine_and_rewrite_css(&base, &files, &[]).unwrap_err();
        assert!(err.to_string().contains("font:missing"));
    }

    #[test]
    fn pipeline_weatherstar_content_types_map_known_and_reject_unknown() {
        for (file, expected) in [
            ("index.html", "text/html; charset=utf-8"),
            ("app.js", "text/javascript; charset=utf-8"),
            ("mod.mjs", "text/javascript; charset=utf-8"),
            ("style.css", "text/css; charset=utf-8"),
            ("data.json", "application/json"),
            ("notes.txt", "text/plain; charset=utf-8"),
            ("LICENSE", "text/plain; charset=utf-8"),
            ("font.woff", "font/woff"),
            ("pic.png", "image/png"),
            ("anim.gif", "image/gif"),
            ("img.webp", "image/webp"),
            ("icon.svg", "image/svg+xml"),
            ("favicon.ico", "image/x-icon"),
        ] {
            assert_eq!(
                weatherstar_content_type(Path::new(file)).unwrap(),
                expected,
                "{file}"
            );
        }

        let err = weatherstar_content_type(Path::new("archive.tar")).unwrap_err();
        assert!(err.contains("tar"));
    }

    #[test]
    fn template_asset_manifest_matches_disk_and_watch_paths_exclude_rust_dirs() {
        let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../coordinator-templates/src");
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        collect(&templates, &mut dirs, &mut files).unwrap();
        dirs.sort();
        files.sort();

        // Every .js/.css/.svg on disk must match the manifest captured at build time
        // so newly added co-located template assets can never be silently missed.
        let disk_manifest = template_asset_manifest(&templates, &files).unwrap();
        assert_eq!(
            disk_manifest, TEMPLATE_ASSET_MANIFEST,
            "template assets on disk drifted from build manifest"
        );

        let watch_paths = template_watch_paths(&templates, &dirs, &files);
        assert!(
            !watch_paths.contains(&templates),
            "templates root contains .rs files and must never be watched"
        );

        // Asset-only template directories must be watched as directories.
        let shared_dir = templates.join("shared");
        let static_dir = templates.join("static");
        assert!(watch_paths.contains(&shared_dir));
        assert!(watch_paths.contains(&static_dir));

        let mut watched_dirs = Vec::new();
        for watched in &watch_paths {
            assert!(
                !has_extension(watched, "rs"),
                "Rust file must never be watched: {}",
                watched.display()
            );
            if watched.is_dir() {
                let contains_rust = files
                    .iter()
                    .any(|file| file.starts_with(watched) && has_extension(file, "rs"));
                assert!(
                    !contains_rust,
                    "watched directory {} contains .rs files (Cargo scans dirs recursively)",
                    watched.display()
                );
                watched_dirs.push(watched.clone());
            } else {
                assert!(
                    is_template_asset(watched),
                    "non-asset file watched: {}",
                    watched.display()
                );
            }
        }

        // Every asset on disk must be covered either directly or via a watched asset-only dir.
        for file in &files {
            if !is_template_asset(file) {
                continue;
            }
            let covered =
                watch_paths.contains(file) || watched_dirs.iter().any(|dir| file.starts_with(dir));
            assert!(
                covered,
                "template asset is not covered by rerun-if-changed: {}",
                file.display()
            );
        }
    }

    #[test]
    fn pipeline_watch_paths_handles_nested_asset_only_subdirs_and_mixed_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("shared/sub")).unwrap();
        fs::create_dir_all(root.join("pages/watch")).unwrap();
        fs::create_dir_all(root.join("pages/watch/icons")).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();

        let shared_js = root.join("shared/sub/a.js");
        let page_rs = root.join("pages/watch/mod.rs");
        let page_css = root.join("pages/watch/watch.css");
        let icon_svg = root.join("pages/watch/icons/sun.svg");
        fs::write(&shared_js, "console.log(1);").unwrap();
        fs::write(&page_rs, "pub fn render() {}").unwrap();
        fs::write(&page_css, ".a { color: red; }").unwrap();
        fs::write(&icon_svg, "<svg/>").unwrap();

        let mut dirs = Vec::new();
        let mut files = Vec::new();
        collect(root, &mut dirs, &mut files).unwrap();
        dirs.sort();
        files.sort();

        let watched = template_watch_paths(root, &dirs, &files);
        // Top-most asset-only dirs are watched; their nested subdirs and files are not duplicated.
        assert!(watched.contains(&root.join("shared")));
        assert!(!watched.contains(&root.join("shared/sub")));
        assert!(!watched.contains(&shared_js));
        assert!(watched.contains(&root.join("pages/watch/icons")));
        assert!(!watched.contains(&icon_svg));
        // Mixed (.rs-bearing) dirs and empty dirs are never watched; co-located assets are watched individually.
        assert!(!watched.contains(&root.to_path_buf()));
        assert!(!watched.contains(&root.join("pages")));
        assert!(!watched.contains(&root.join("pages/watch")));
        assert!(!watched.contains(&root.join("empty")));
        assert!(!watched.contains(&page_rs));
        assert!(watched.contains(&page_css));
    }
}
