//! Bundles the browser assets that live beside the coordinator's templates.
//!
//! Every `.js` and `.css` file under `crates/coordinator-templates/src` belongs
//! to the component beside it. This script minifies them (oxc for scripts,
//! lightningcss for styles), concatenates them into `OUT_DIR` and writes
//! `assets.rs` and `weatherstar.rs`, which embed each file with `include_bytes!`
//! under a URL containing a hash of its content. Nothing is written to the
//! source tree; only the separately built WASM package is still served from disk.

use std::{
    env,
    error::Error,
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
};

use lightningcss::stylesheet::{MinifyOptions, ParserOptions, PrinterOptions, StyleSheet};

#[path = "src/pipeline.rs"]
mod pipeline;

use pipeline::{
    collect, combine_and_rewrite_css, private_scope, public_scripts, template_asset_manifest,
    template_watch_paths, url, weatherstar_content_type, FontRef, FONTS,
};

struct BundledAsset {
    /// Rust constant naming the asset in `assets.rs`.
    constant: &'static str,
    /// File stem of the public URL, before the hash.
    stem: &'static str,
    extension: &'static str,
    content_type: &'static str,
    /// Whether the constant is exported directly by the crate (vs. only via `ALL`).
    public: bool,
    bytes: Vec<u8>,
}

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src/pipeline.rs");
    let manifest = env::var_os("CARGO_MANIFEST_DIR").ok_or("CARGO_MANIFEST_DIR is missing")?;
    let output = env::var_os("OUT_DIR").ok_or("OUT_DIR is missing")?;
    let templates = Path::new(&manifest).join("../coordinator-templates/src");
    let output = Path::new(&output);

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    collect(&templates, &mut dirs, &mut files)?;
    dirs.sort();
    files.sort();
    // Cargo scans any directory passed to rerun-if-changed recursively, so only watch
    // asset-only template directories (zero .rs files in subtree) and individual
    // .js/.css/.svg files under .rs-bearing directories. That guarantees editing Rust
    // code under crates/coordinator-templates/src/** never re-runs oxc or lightningcss.
    for path in template_watch_paths(&templates, &dirs, &files) {
        println!("cargo::rerun-if-changed={}", path.display());
    }

    // htmx, vendored once for the workspace as published (see its README).
    let htmx = Path::new(&manifest).join("../../vendor/htmx/4.0.0/htmx.min.js");
    println!("cargo::rerun-if-changed={}", htmx.display());
    // Bulma, vendored the same way; served from this site rather than a CDN.
    let bulma = Path::new(&manifest).join("../../vendor/bulma/1.0.2/bulma.min.css");
    println!("cargo::rerun-if-changed={}", bulma.display());
    // hls.js, vendored the same way, which the Watch party imports to play live cameras.
    let hls = Path::new(&manifest).join("../../vendor/hls.js/1.7.5/hls.light.min.mjs");
    println!("cargo::rerun-if-changed={}", hls.display());
    // The public pages' typefaces; styles.css names each as `url("font:<stem>")`.
    let fonts_dir = Path::new(&manifest).join("../../vendor/fonts");
    println!("cargo::rerun-if-changed={}", fonts_dir.display());
    // Single-file guided recovery page sources.
    let recover_page_dir = Path::new(&manifest).join("../coordinator-recover-wasm/page");
    println!("cargo::rerun-if-changed={}", recover_page_dir.display());
    for name in ["recover.js", "recover.css", "template.html"] {
        println!(
            "cargo::rerun-if-changed={}",
            recover_page_dir.join(name).display()
        );
    }
    let fonts = FONTS
        .iter()
        .map(|&(constant, stem)| {
            let font_path = fonts_dir.join(format!("{stem}.woff2"));
            println!("cargo::rerun-if-changed={}", font_path.display());
            Ok(BundledAsset {
                constant,
                stem,
                extension: "woff2",
                content_type: "font/woff2",
                public: false,
                bytes: fs::read(font_path)?,
            })
        })
        .collect::<io::Result<Vec<_>>>()?;

    let static_dir = templates.join("static");
    let mut assets = vec![
        BundledAsset {
            constant: "ADMIN_THEME_JS",
            stem: "admin-theme",
            extension: "js",
            content_type: "text/javascript; charset=utf-8",
            public: true,
            // The admin pages' one script: the theme, then the game form's helpers.
            bytes: private_scope(bundle_scripts(
                &[
                    templates.join("admin/theme.js"),
                    templates.join("admin/create_form.js"),
                    templates.join("admin/watch_videos.js"),
                ],
                "admin-theme",
            )?),
        },
        BundledAsset {
            constant: "WEATHER_MAP_JS",
            stem: "weather-map",
            extension: "js",
            content_type: "text/javascript; charset=utf-8",
            public: true,
            bytes: private_scope(bundle_scripts(
                &[templates.join("admin/weather_map.js")],
                "weather-map",
            )?),
        },
        BundledAsset {
            constant: "APP_JS",
            stem: "app",
            extension: "js",
            content_type: "text/javascript; charset=utf-8",
            public: true,
            bytes: private_scope(bundle_scripts(&public_scripts(&templates, &files)?, "app")?),
        },
        BundledAsset {
            constant: "BULMA_CSS",
            stem: "bulma",
            extension: "css",
            content_type: "text/css; charset=utf-8",
            public: true,
            bytes: fs::read(&bulma)?,
        },
        BundledAsset {
            constant: "STYLES_CSS",
            stem: "styles",
            extension: "css",
            content_type: "text/css; charset=utf-8",
            public: true,
            bytes: stylesheet(&static_dir.join("styles.css"), &files, &fonts)?,
        },
        // A worker's script must be a file of its own; see shared/wasm.js.
        BundledAsset {
            constant: "LOGIN_WORKER_JS",
            stem: "login-worker",
            extension: "js",
            content_type: "text/javascript; charset=utf-8",
            public: true,
            bytes: bundle_scripts(&[static_dir.join("login-worker.js")], "login-worker")?,
        },
        // Solves the sign-up proof of work; see components/modals/signup_pow.js.
        BundledAsset {
            constant: "POW_WORKER_JS",
            stem: "pow-worker",
            extension: "js",
            content_type: "text/javascript; charset=utf-8",
            public: true,
            bytes: bundle_scripts(
                &[
                    static_dir.join("sha256.js"),
                    static_dir.join("pow-worker.js"),
                ],
                "pow-worker",
            )?,
        },
        // The recovery page's script and stylesheet (also inlined into 5day4cast-recovery.html).
        BundledAsset {
            constant: "RECOVER_JS",
            stem: "recover",
            extension: "js",
            content_type: "text/javascript; charset=utf-8",
            public: true,
            bytes: private_scope(bundle_scripts(
                &[recover_page_dir.join("recover.js")],
                "recover",
            )?),
        },
        BundledAsset {
            constant: "RECOVER_CSS",
            stem: "recover",
            extension: "css",
            content_type: "text/css; charset=utf-8",
            public: true,
            bytes: fs::read(recover_page_dir.join("recover.css"))?,
        },
        BundledAsset {
            constant: "HTMX_JS",
            stem: "htmx",
            extension: "js",
            content_type: "text/javascript; charset=utf-8",
            public: true,
            bytes: fs::read(&htmx)?,
        },
        BundledAsset {
            constant: "HLS_JS",
            stem: "hls",
            extension: "js",
            content_type: "text/javascript; charset=utf-8",
            public: true,
            bytes: fs::read(&hls)?,
        },
        BundledAsset {
            constant: "USA_MAP_SVG",
            stem: "usa-map",
            extension: "svg",
            content_type: "image/svg+xml",
            public: true,
            bytes: fs::read(static_dir.join("usa-map.svg"))?,
        },
        // The site's 54° mark, with a sun for the degree sign. The logo keeps its white and
        // gold for dark backgrounds; the tab icon switches to dark digits on light tab bars.
        BundledAsset {
            constant: "LOGO_SVG",
            stem: "logo",
            extension: "svg",
            content_type: "image/svg+xml",
            public: true,
            bytes: fs::read(static_dir.join("logo.svg"))?,
        },
        BundledAsset {
            constant: "FAVICON_SVG",
            stem: "favicon",
            extension: "svg",
            content_type: "image/svg+xml",
            public: true,
            bytes: fs::read(static_dir.join("favicon.svg"))?,
        },
        // For browsers without SVG tab icons; on a navy disc, since it can't switch colors.
        BundledAsset {
            constant: "FAVICON_ICO",
            stem: "favicon",
            extension: "ico",
            content_type: "image/x-icon",
            public: true,
            bytes: fs::read(static_dir.join("favicon.ico"))?,
        },
        // A full square: iOS rounds the corners itself and fills transparency with black.
        BundledAsset {
            constant: "APPLE_TOUCH_ICON_PNG",
            stem: "apple-touch-icon",
            extension: "png",
            content_type: "image/png",
            public: true,
            bytes: fs::read(static_dir.join("apple-touch-icon.png"))?,
        },
    ];
    assets.extend(fonts);

    let mut generated = String::from(
        "// Generated by crates/coordinator-ui-assets/build.rs; edit the files under crates/coordinator-templates/src instead.\n",
    );
    for asset in &assets {
        let file = format!("{}.{}", asset.stem, asset.extension);
        fs::write(output.join(&file), &asset.bytes)?;
        let url = url(asset.stem, asset.extension, &asset.bytes);
        let vis = if asset.public { "pub " } else { "" };
        writeln!(
            generated,
            "{vis}const {constant}: Asset = Asset {{ url: {url:?}, content_type: {content_type:?}, \
             bytes: include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{file}\")) }};",
            constant = asset.constant,
            content_type = asset.content_type,
        )?;
    }
    weatherstar(&manifest, output)?;

    let mut constants: Vec<_> = assets
        .iter()
        .map(|asset| asset.constant.to_owned())
        .collect();
    constants.extend(avatars(&manifest, output, &mut generated)?);
    writeln!(
        generated,
        "pub const ALL: &[Asset] = &[{}];",
        constants.join(", ")
    )?;
    let manifest_paths = template_asset_manifest(&templates, &files)?;
    writeln!(
        generated,
        "#[cfg(test)]\nconst TEMPLATE_ASSET_MANIFEST: &[&str] = &["
    )?;
    for rel in &manifest_paths {
        writeln!(generated, "    {rel:?},")?;
    }
    writeln!(generated, "];")?;
    fs::write(output.join("assets.rs"), generated)?;
    Ok(())
}

/// WeatherStar 4000+ as vendored: `weatherstar.rs` lists every file with its path under
/// `/weatherstar/` and its type, embedded as it is. Its pages name each other by these paths, so
/// they keep them, unhashed.
fn weatherstar(manifest: &std::ffi::OsStr, output: &Path) -> Result<(), Box<dyn Error>> {
    let root = Path::new(manifest).join("../../vendor/ws4kp/8.2.3");
    println!("cargo::rerun-if-changed={}", root.display());
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    collect(&root, &mut dirs, &mut files)?;
    dirs.sort();
    files.sort();
    for dir in &dirs {
        println!("cargo::rerun-if-changed={}", dir.display());
    }
    let mut generated = String::from(
        "// Generated by crates/coordinator-ui-assets/build.rs from vendor/ws4kp.\npub const WEATHERSTAR: &[(&str, &str, &[u8])] = &[\n",
    );
    for file in &files {
        println!("cargo::rerun-if-changed={}", file.display());
        let path = file
            .strip_prefix(&root)?
            .to_str()
            .ok_or("a WeatherStar path is not UTF-8")?
            .replace('\\', "/");
        if path == "README.md" {
            continue;
        }
        let content_type = weatherstar_content_type(file)?;
        writeln!(
            generated,
            "    ({path:?}, {content_type:?}, include_bytes!({:?})),",
            fs::canonicalize(file)?.display()
        )?;
    }
    generated.push_str("];\n");
    fs::write(output.join("weatherstar.rs"), generated)?;
    Ok(())
}

/// The avatars players pick from (`vendor/avatars`), in the order `order.txt` offers them: each
/// an animated GIF and its first frame as a PNG, under hashed URLs like every other asset.
/// Writes `AVATARS` and returns the constants of its files, so `ALL` serves them.
fn avatars(
    manifest: &std::ffi::OsStr,
    output: &Path,
    generated: &mut String,
) -> Result<Vec<String>, Box<dyn Error>> {
    let root = Path::new(manifest).join("../../vendor/avatars");
    let order = root.join("order.txt");
    println!("cargo::rerun-if-changed={}", root.display());
    println!("cargo::rerun-if-changed={}", order.display());
    let mut constants = Vec::new();
    let mut list = String::from("pub const AVATARS: &[Avatar] = &[\n");
    for (index, id) in fs::read_to_string(&order)?
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .enumerate()
    {
        let stem = format!("avatar-{id}");
        let mut files = Vec::new();
        for (extension, content_type) in [("gif", "image/gif"), ("png", "image/png")] {
            let path = root.join(format!("{id}.{extension}"));
            println!("cargo::rerun-if-changed={}", path.display());
            let bytes = fs::read(&path)
                .map_err(|error| format!("avatar {id}: {}: {error}", path.display()))?;
            let file = format!("{stem}.{extension}");
            fs::write(output.join(&file), &bytes)?;
            let constant = format!("AVATAR_{index}_{}", extension.to_ascii_uppercase());
            writeln!(
                generated,
                "const {constant}: Asset = Asset {{ url: {url:?}, content_type: {content_type:?}, \
                 bytes: include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{file}\")) }};",
                url = url(&stem, extension, &bytes),
            )?;
            files.push(constant);
        }
        writeln!(
            list,
            "    Avatar {{ id: {id:?}, animated: {}, still: {} }},",
            files[0], files[1]
        )?;
        constants.extend(files);
    }
    list.push_str("];\n");
    generated.push_str(&list);
    Ok(constants)
}

/// Minify each script on its own and join them. Each is parsed as a classic
/// script, so its top-level names are not renamed and the scripts can use
/// each other's. A file the parser rejects fails the build.
fn bundle_scripts(files: &[PathBuf], name: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut bundle = String::new();
    for file in files {
        let source = fs::read_to_string(file)?;
        let code = minify_script(&source)
            .map_err(|error| format!("{name}.js: {}: {error}", file.display()))?;
        bundle.push_str(&code);
        // Semicolons keep one script's last statement apart from the next.
        bundle.push_str(";\n");
    }
    Ok(bundle.into_bytes())
}

/// The one place this script calls oxc, whose 0.x API changes between
/// releases (the version is pinned in Cargo.toml).
fn minify_script(source: &str) -> Result<String, String> {
    use oxc::{
        allocator::Allocator,
        codegen::{Codegen, CodegenOptions},
        minifier::{Minifier, MinifierOptions},
        parser::Parser,
        span::SourceType,
    };

    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::script()).parse();
    if let Some(error) = parsed.diagnostics.errors().next() {
        return Err(error.to_string());
    }
    if parsed.fatal_error {
        return Err("the parser gave up".into());
    }
    let mut program = parsed.program;
    let minified = Minifier::new(MinifierOptions::default()).minify(&allocator, &mut program);
    Ok(Codegen::new()
        .with_options(CodegenOptions::minify())
        .with_scoping(minified.scoping)
        .build(&program)
        .code)
}

/// Global styles first, then every component's styles, minified as one sheet. Each
/// `"font:<stem>"` becomes that font's hashed URL.
fn stylesheet(
    base: &Path,
    files: &[PathBuf],
    fonts: &[BundledAsset],
) -> Result<Vec<u8>, Box<dyn Error>> {
    let font_refs: Vec<FontRef<'_>> = fonts
        .iter()
        .map(|font| FontRef {
            stem: font.stem,
            extension: font.extension,
            bytes: &font.bytes,
        })
        .collect();
    let css = combine_and_rewrite_css(base, files, &font_refs)?;
    let mut sheet = StyleSheet::parse(
        &css,
        ParserOptions {
            filename: "coordinator-templates/src (combined CSS)".into(),
            ..ParserOptions::default()
        },
    )
    .map_err(|error| io::Error::other(format!("parse CSS: {error}")))?;
    sheet
        .minify(MinifyOptions::default())
        .map_err(|error| io::Error::other(format!("minify CSS: {error}")))?;
    let printed = sheet
        .to_css(PrinterOptions {
            minify: true,
            ..PrinterOptions::default()
        })
        .map_err(|error| io::Error::other(format!("print CSS: {error}")))?;
    Ok(printed.code.into_bytes())
}
