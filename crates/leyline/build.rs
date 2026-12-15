use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

#[path = "build/brand.rs"]
mod brand;
#[path = "build/browser.rs"]
mod browser;
#[path = "build/entities.rs"]
mod entities;
#[path = "build/header_style.rs"]
mod header_style;
#[path = "build/ids.rs"]
mod ids;
#[path = "src/profile/preset/kind.rs"]
mod preset_kind;

type BuildResult<T> = Result<T, Box<dyn Error>>;

fn is_ident(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
        && name.chars().all(|c| c.is_ascii_alphanumeric())
}

fn rust_option(value: Option<String>) -> String {
    value.map_or_else(|| "None".to_owned(), |value| format!("Some({value})"))
}

type Shapes = BTreeMap<String, header_style::Shape>;

fn main() -> BuildResult<()> {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let root = manifest.join("profiles");
    println!("cargo:rerun-if-changed={}", root.display());
    println!("cargo:rerun-if-changed=build");
    println!("cargo:rerun-if-changed=src/profile/preset/kind.rs");
    let entity_data = manifest.join("build").join("entities.tsv");
    println!("cargo:rerun-if-changed={}", entity_data.display());
    let out = PathBuf::from(std::env::var("OUT_DIR")?);
    let brands: BTreeMap<String, brand::Brand> =
        toml::from_str(&fs::read_to_string(root.join("brands.toml"))?)?;
    let rows = write_browsers(&root, &out, &brands)?;
    let shapes = write_header_styles(&root, &out, &rows)?;
    write_brands(&brands, &out, &shapes)?;
    write_bundled_json(&root, &out, &rows)?;
    codec_cfgs();
    write_entities(&entity_data, &out)
}

const CODEC_FEATURES: [&str; 4] = ["GZIP", "BROTLI", "DEFLATE", "ZSTD"];

fn codec_cfgs() {
    println!("cargo::rustc-check-cfg=cfg(leyline_any_codec)");
    println!("cargo::rustc-check-cfg=cfg(leyline_all_codecs)");
    let on = CODEC_FEATURES
        .iter()
        .filter(|codec| std::env::var_os(format!("CARGO_FEATURE_COMPRESSION_{codec}")).is_some())
        .count();
    if on > 0 {
        println!("cargo::rustc-cfg=leyline_any_codec");
    }
    if on == CODEC_FEATURES.len() {
        println!("cargo::rustc-cfg=leyline_all_codecs");
    }
}

fn write_browsers(
    root: &Path,
    out: &Path,
    brands: &BTreeMap<String, brand::Brand>,
) -> BuildResult<Vec<browser::Row>> {
    let families: browser::Families =
        toml::from_str(&fs::read_to_string(root.join("families.toml"))?)?;
    let mut rows = browser::load_rows(root, &families)?;
    browser::check_unique(&rows, &families)?;
    let browser_ids: BTreeMap<String, u32> =
        toml::from_str(&fs::read_to_string(root.join("browser_ids.toml"))?)?;
    let mut variants = brand::variants(brands, &rows)?;
    ids::assign(&mut rows, &mut variants, &browser_ids)?;
    fs::write(
        out.join("browser.rs"),
        browser::render(&rows, &variants, &families)?,
    )?;
    Ok(rows)
}

fn write_header_styles(root: &Path, out: &Path, rows: &[browser::Row]) -> BuildResult<Shapes> {
    let shapes: Shapes = toml::from_str(&fs::read_to_string(root.join("headers.toml"))?)?;
    header_style::check_shapes(&shapes)?;
    check_row_styles(rows, &shapes)?;
    fs::write(
        out.join("header_style.rs"),
        header_style::render_shapes(&shapes)?,
    )?;
    Ok(shapes)
}

fn check_row_styles(rows: &[browser::Row], shapes: &Shapes) -> BuildResult<()> {
    let missing = rows.iter().find_map(|row| {
        row.meta
            .header_style
            .as_deref()
            .filter(|s| !shapes.contains_key(*s))
            .map(|style| (row, style))
    });
    match missing {
        Some((row, style)) => Err(format!(
            "{}: header_style {style:?} is not in headers.toml",
            row.path
        )
        .into()),
        None => Ok(()),
    }
}

fn write_brands(
    brands: &BTreeMap<String, brand::Brand>,
    out: &Path,
    shapes: &Shapes,
) -> BuildResult<()> {
    brand::check_brands(brands, shapes)?;
    fs::write(
        out.join("chromium_brand.rs"),
        brand::render_brands(brands, shapes)?,
    )?;
    Ok(())
}

fn write_toml_as_json(src: &Path, dst: &Path) -> BuildResult<()> {
    let raw = fs::read_to_string(src)?;
    let value: toml::Value = toml::from_str(&raw)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(dst, serde_json::to_string(&value)?)?;
    Ok(())
}

fn write_bundled_json(root: &Path, out: &Path, rows: &[browser::Row]) -> BuildResult<()> {
    for (src, dst) in [
        ("bare.toml", "bare.json"),
        ("platforms.toml", "platforms.json"),
    ] {
        write_toml_as_json(&root.join(src), &out.join(dst))?;
    }
    if std::env::var_os("CARGO_FEATURE_SCRAPE").is_some() {
        write_toml_as_json(&root.join("blocks.toml"), &out.join("blocks.json"))?;
    }
    let profiles_out = out.join("profiles_json");
    for row in rows {
        write_toml_as_json(
            &root.join(&row.path),
            &profiles_out.join(format!("{}.json", row.path)),
        )?;
    }
    Ok(())
}

fn write_entities(data: &Path, out: &Path) -> BuildResult<()> {
    fs::write(
        out.join("entities.rs"),
        entities::render(&fs::read_to_string(data)?)?,
    )?;
    Ok(())
}
