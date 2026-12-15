use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::brand::Variant;
use crate::{BuildResult, is_ident};

#[path = "../src/profile/browser/digest.rs"]
mod digest;

const SHARED_DATA: &[&str] = &["headers.toml", "platforms.toml"];

const LEGACY_V030_BRANDS: &[u8] = br#"[Chrome]
default = true
follow_chromium = true

[Edge]
product = "Microsoft Edge"
ua_token = "Edg"
follow_chromium = true
desktop_only = true

[Edge.tls]
request_trust_anchors = false

[Opera]
product = "Opera"
ua_token = "OPR"
desktop_only = true

[Opera.versions]
"157" = ["140.0.0.0"]
"155" = ["139.0.0.0"]
"154" = ["138.0.0.0"]
"153" = ["137.0.0.0"]
"152" = ["136.0.0.0"]
"151" = ["135.0.0.0"]
"150" = ["134.0.0.0"]
"149" = ["133.0.0.0"]
"148" = ["132.0.0.0"]
"147" = ["131.0.0.0"]
"146" = ["130.0.0.0"]
"145" = ["129.0.0.0"]
"#;

#[derive(Deserialize)]
pub(crate) struct Families {
    family: Vec<FamilyRow>,
}

#[derive(Deserialize)]
struct FamilyRow {
    variant: String,
    label: String,
    browsers: Vec<String>,
    #[serde(default)]
    default: bool,
    #[serde(default = "browser_capture")]
    latest_capture: Vec<Capture>,
    #[serde(default)]
    samesite_redirect_chain: bool,
}

fn browser_capture() -> Vec<Capture> {
    vec![Capture::Browser]
}

#[derive(Deserialize)]
struct ProfileFile {
    meta: Meta,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Capture {
    Browser,
    Native,
    HeadlessShell,
    Webview,
    Emulator,
    Inferred,
    SelfReferential,
}

#[derive(Deserialize)]
pub(crate) struct Meta {
    name: String,
    pub(crate) browser: String,
    pub(crate) version: u32,
    capture: Capture,
    pub(crate) variant: String,
    #[serde(default)]
    hello: Option<u32>,
    #[serde(default)]
    platform_browser: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) deprecated: Option<String>,
    #[serde(default)]
    pub(crate) header_style: Option<String>,
}

pub(crate) struct Row {
    pub(crate) meta: Meta,
    pub(crate) path: String,
    pub(crate) id: u32,
    family: usize,
    digest: u64,
    legacy_digest: u64,
}

fn shared_data(root: &Path) -> BuildResult<Vec<String>> {
    println!("cargo:rerun-if-changed=src/profile/browser/digest.rs");
    SHARED_DATA
        .iter()
        .map(|name| Ok(fs::read_to_string(root.join(name))?))
        .collect()
}

fn family_id(family: &FamilyRow) -> String {
    family.label.to_ascii_lowercase().replace(' ', "-")
}

fn is_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub(crate) fn load_rows(root: &Path, families: &Families) -> BuildResult<Vec<Row>> {
    let shared = shared_data(root)?;
    let mut rows = Vec::new();
    for dir in sorted(root)? {
        if !dir.is_dir() {
            continue;
        }
        for file in sorted(&dir)? {
            if file.extension().is_none_or(|ext| ext != "toml") {
                continue;
            }
            let text = fs::read_to_string(&file)?;
            let meta = toml::from_str::<ProfileFile>(&text)
                .map_err(|e| format!("{}: {e}", file.display()))?
                .meta;
            let family = families
                .family
                .iter()
                .position(|f| f.browsers.contains(&meta.browser))
                .ok_or_else(|| {
                    format!(
                        "{}: browser {:?} is in no families.toml entry",
                        file.display(),
                        meta.browser
                    )
                })?;
            let path = file
                .strip_prefix(root)?
                .to_str()
                .ok_or("profile path is not UTF-8")?
                .replace('\\', "/");
            let mut parts: Vec<&[u8]> = shared.iter().map(String::as_bytes).collect();
            parts.push(text.as_bytes());
            let digest = digest::digest(&parts);
            let mut legacy_parts = Vec::with_capacity(parts.len() + 1);
            legacy_parts.push(LEGACY_V030_BRANDS);
            legacy_parts.extend_from_slice(&parts);
            let legacy_digest = digest::digest(&legacy_parts);
            rows.push(Row {
                meta,
                path,
                id: 0,
                family,
                digest,
                legacy_digest,
            });
        }
    }
    rows.sort_by(|a, b| {
        (a.family, &a.meta.browser, a.meta.version).cmp(&(
            b.family,
            &b.meta.browser,
            b.meta.version,
        ))
    });
    Ok(rows)
}

fn sorted(dir: &Path) -> BuildResult<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        paths.push(entry?.path());
    }
    paths.sort();
    Ok(paths)
}

pub(crate) fn check_unique(rows: &[Row], families: &Families) -> BuildResult<()> {
    let mut variants = HashSet::new();
    let mut keys = HashSet::new();
    for row in rows {
        if !is_ident(&row.meta.variant) {
            return Err(format!(
                "{}: variant {:?} is not a Rust type name",
                row.path, row.meta.variant
            )
            .into());
        }
        if !variants.insert(row.meta.variant.as_str()) {
            return Err(format!(
                "{}: variant {} is declared twice",
                row.path, row.meta.variant
            )
            .into());
        }
        if !is_id(&row.meta.browser) {
            return Err(format!(
                "{}: browser {:?} is not a lowercase id",
                row.path, row.meta.browser
            )
            .into());
        }
        if !keys.insert((row.meta.browser.as_str(), row.meta.version)) {
            return Err(format!(
                "{}: {} {} is declared twice",
                row.path, row.meta.browser, row.meta.version
            )
            .into());
        }
    }
    let mut family_names = HashSet::new();
    let mut family_ids = HashSet::new();
    for family in &families.family {
        let id = family_id(family);
        if !is_ident(&family.variant)
            || !family_names.insert(family.variant.as_str())
            || !is_id(&id)
            || !family_ids.insert(id)
        {
            return Err(format!(
                "families.toml: bad or repeated variant {:?}",
                family.variant
            )
            .into());
        }
    }
    if families.family.iter().filter(|f| f.default).count() != 1 {
        return Err("families.toml: exactly one family needs default = true".into());
    }
    Ok(())
}

fn find<'a>(rows: &'a [Row], browser: &str, version: u32) -> BuildResult<&'a Row> {
    rows.iter()
        .find(|r| r.meta.browser == browser && r.meta.version == version)
        .ok_or_else(|| format!("no profile for {browser} {version}").into())
}

fn latest(rows: &[Row], keep: impl Fn(&Row) -> bool) -> Option<&Row> {
    rows.iter()
        .filter(|r| r.meta.deprecated.is_none() && keep(r))
        .max_by_key(|r| r.meta.version)
}

fn hello<'a>(rows: &'a [Row], row: &Row) -> BuildResult<&'a Row> {
    find(
        rows,
        &row.meta.browser,
        row.meta.hello.unwrap_or(row.meta.version),
    )
}

pub(crate) fn render(
    rows: &[Row],
    variants: &[Variant],
    families: &Families,
) -> BuildResult<String> {
    let mut out = String::new();
    writeln!(
        out,
        "#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]\npub(crate) enum Family {{"
    )?;
    for family in &families.family {
        writeln!(out, "    {},", family.variant)?;
    }
    writeln!(out, "}}\n")?;
    writeln!(
        out,
        "#[doc = include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/docs/browser.md\"))]\n#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]\n#[non_exhaustive]\npub enum Browser {{"
    )?;
    let mut names: Vec<(u32, &str, String, Option<&String>)> = rows
        .iter()
        .map(|r| {
            (
                r.id,
                r.meta.variant.as_str(),
                r.meta.name.clone(),
                r.meta.deprecated.as_ref(),
            )
        })
        .chain(variants.iter().map(|v| {
            (
                v.id,
                v.name.as_str(),
                format!("{} {}", v.brand, v.version),
                v.deprecated.as_ref(),
            )
        }))
        .collect();
    names.sort_by_key(|(id, _, _, _)| *id);
    for (_, name, label, deprecated) in &names {
        writeln!(out, "    #[doc = \"{label}.\"]")?;
        if let Some(note) = deprecated {
            writeln!(out, "    #[deprecated(note = {note:?})]")?;
        }
        writeln!(out, "    {name},")?;
    }
    writeln!(out, "}}\n")?;

    let labels: Vec<String> = families
        .family
        .iter()
        .map(|f| format!("{:?}", f.label))
        .collect();
    writeln!(
        out,
        "const FAMILY_LABELS: &[&str] = &[{}];",
        labels.join(", ")
    )?;
    let redirect_chain: Vec<String> = families
        .family
        .iter()
        .map(|f| f.samesite_redirect_chain.to_string())
        .collect();
    writeln!(
        out,
        "const FAMILY_SAMESITE_REDIRECT_CHAIN: &[bool] = &[{}];",
        redirect_chain.join(", ")
    )?;
    let mut newest = Vec::new();
    for (index, family) in families.family.iter().enumerate() {
        let row = latest(rows, |r| {
            r.family == index && family.latest_capture.contains(&r.meta.capture)
        })
        .ok_or_else(|| {
            format!(
                "families.toml: family {} has no profile whose capture is in latest_capture",
                family.variant
            )
        })?;
        newest.push((
            family_id(family).replace('-', "_"),
            family.label.clone(),
            row.meta.variant.clone(),
        ));
    }
    let mut brands: Vec<&str> = variants.iter().map(|v| v.brand.as_str()).collect();
    brands.dedup();
    for brand in brands {
        let top = variants
            .iter()
            .filter(|v| v.brand == brand && v.deprecated.is_none())
            .max_by_key(|v| v.version)
            .ok_or_else(|| format!("brands.toml: {brand} has no current Chrome base"))?;
        newest.push((
            brand.to_ascii_lowercase(),
            brand.to_string(),
            top.name.clone(),
        ));
    }
    writeln!(out, "impl Browser {{")?;
    for (function, label, variant) in &newest {
        writeln!(
            out,
            "    #[doc = \"The newest bundled {label} build.\"]\n    #[must_use]\n    pub fn {function}() -> Self {{\n        Browser::{variant}\n    }}\n"
        )?;
    }
    writeln!(out, "}}\n")?;
    let family_latest: Vec<String> = families
        .family
        .iter()
        .zip(&newest)
        .map(|(f, (_, _, variant))| format!("(Family::{}, Browser::{variant})", f.variant))
        .collect();
    writeln!(
        out,
        "const FAMILY_LATEST: &[(Family, Browser)] = &[{}];",
        family_latest.join(", ")
    )?;
    let default = families
        .family
        .iter()
        .find(|f| f.default)
        .ok_or("no default family")?;
    writeln!(
        out,
        "const DEFAULT_FAMILY: Family = Family::{};",
        default.variant
    )?;
    let all: Vec<String> = rows
        .iter()
        .map(|r| format!("Browser::{}", r.meta.variant))
        .chain(variants.iter().map(|v| format!("Browser::{}", v.name)))
        .collect();
    writeln!(
        out,
        "#[allow(deprecated, reason = \"tables list every browser, including deprecated ones\")]\nconst ALL: &[Browser] = &[{}];",
        all.join(", ")
    )?;

    let mut entries: Vec<(u32, String)> = Vec::new();
    for row in rows {
        let rep = hello(rows, row)?;
        let mut platforms = Vec::new();
        for (platform, browser) in &row.meta.platform_browser {
            let target = latest(rows, |r| {
                &r.meta.browser == browser
                    && families.family[r.family]
                        .latest_capture
                        .contains(&r.meta.capture)
            })
            .ok_or_else(|| {
                format!(
                    "{}: platform_browser names {browser:?}, which has no profile whose capture \
                     is in its family's latest_capture",
                    row.path
                )
            })?;
            platforms.push(format!("({platform:?}, Browser::{})", target.meta.variant));
        }
        entries.push((
            row.id,
            format!(
                "    Entry {{ family: Family::{}, key: {:?}, version: {}, id: \"{}-{}\", name: {:?}, \
                 hello: Browser::{}, platforms: &[{}], digest: {:#018x}, legacy_digest: {:#018x}, \
                 json: include_str!(concat!(env!(\"OUT_DIR\"), \"/profiles_json/{}.json\")), \
                 #[cfg(feature = \"profile-toml\")] source: include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/profiles/{}\")), \
                 base: Browser::{}, brand: None }},",
                families.family[row.family].variant,
                row.meta.browser,
                row.meta.version,
                row.meta.browser,
                row.meta.version,
                row.meta.name,
                rep.meta.variant,
                platforms.join(", "),
                row.digest,
                row.legacy_digest,
                row.path,
                row.path,
                row.meta.variant,
            ),
        ));
    }
    for variant in variants {
        let base = rows
            .iter()
            .find(|r| r.meta.variant == variant.base)
            .ok_or_else(|| format!("brand {} has no base {}", variant.name, variant.base))?;
        let rep = hello(rows, base)?;
        entries.push((
            variant.id,
            format!(
                "    Entry {{ family: Family::{}, key: {:?}, version: {}, id: \"{}-{}\", name: \"{} {}\", \
                 hello: Browser::{}, platforms: &[], digest: {:#018x}, legacy_digest: {:#018x}, \
                 json: include_str!(concat!(env!(\"OUT_DIR\"), \"/profiles_json/{}.json\")), \
                 #[cfg(feature = \"profile-toml\")] source: include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/profiles/{}\")), \
                 base: Browser::{}, brand: Some(ChromiumBrand::{}) }},",
                families.family[base.family].variant,
                base.meta.browser,
                variant.version,
                variant.brand.to_ascii_lowercase(),
                variant.version,
                variant.brand,
                variant.version,
                rep.meta.variant,
                base.digest,
                base.legacy_digest,
                base.path,
                base.path,
                base.meta.variant,
                variant.brand,
            ),
        ));
    }
    entries.sort_by_key(|(id, _)| *id);
    writeln!(
        out,
        "#[allow(deprecated, reason = \"tables list every browser, including deprecated ones\")]\nconst ENTRIES: &[Entry] = &["
    )?;
    for (_, entry) in entries {
        writeln!(out, "{entry}")?;
    }
    writeln!(out, "];")?;
    Ok(out)
}
