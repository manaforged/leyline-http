use fslock::LockFile;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::compile::SOURCES_JSON;
use crate::config::Config;
use crate::patch;
use crate::process::{git, run_command};

const PATCHES_DIR: &str = "patches";
const PATCH_EXTENSION: &str = "patch";
const GIT_DIR: &str = ".git";

pub(crate) fn get_boringssl_source_path(config: &Config) -> &Path {
    static SOURCE_PATH: OnceLock<PathBuf> = OnceLock::new();

    SOURCE_PATH.get_or_init(|| {
        if let Some(src_path) = &config.env.source_path {
            if !src_path.exists() {
                println!(
                    "cargo:warning=boringssl source path doesn't exist: {}",
                    src_path.display()
                );
            }
            return src_path.into();
        }

        let submodule_dir = "boringssl";

        let src_path = config.out_dir.join(submodule_dir);

        let submodule_path = config.manifest_dir.join("deps").join(submodule_dir);

        if !submodule_path.join(SOURCES_JSON).exists() {
            println!("cargo:warning=fetching boringssl git submodule");

            run_command(
                git(&config.manifest_dir)
                    .args(["submodule", "update", "--init", "--recursive"])
                    .arg(&submodule_path),
            )
            .expect("git submodule update");
        }

        let _ = fs::remove_dir_all(&src_path);
        patched_paths(config)
            .and_then(|patched| link_tree(&submodule_path, &src_path, Path::new(""), &patched))
            .inspect_err(|_| {
                let _ = fs::remove_dir_all(&config.out_dir);
            })
            .expect("copying failed. Try running `cargo clean`");

        src_path
    })
}

pub(crate) fn ensure_patches_applied(config: &Config) -> io::Result<()> {
    if config.env.assume_patched || config.env.path.is_some() {
        println!(
            "cargo:warning=skipping patch application, provided \
            native BoringSSL is expected to have the patches included"
        );
        return Ok(());
    }

    let mut lock_file = LockFile::open(&config.out_dir.join(".patch_lock"))?;
    let src_path = get_boringssl_source_path(config);

    lock_file.lock()?;

    println!("cargo:rerun-if-changed={PATCHES_DIR}");
    let strip = patch_strip(config);
    let patches = patch_names(config)?;
    let mut patch_paths = Vec::with_capacity(patches.len());
    for patch_name in patches {
        println!(
            "cargo:rerun-if-changed={PATCHES_DIR}/{}",
            patch_name.to_string_lossy()
        );
        patch_paths.push(config.manifest_dir.join(PATCHES_DIR).join(&patch_name));
    }
    patch::apply_files(src_path, &patch_paths, strip)?;

    Ok(())
}

fn patch_strip(config: &Config) -> usize {
    if config.is_bazel {
        2
    } else {
        1
    }
}

fn patch_names(config: &Config) -> io::Result<Vec<OsString>> {
    let mut patches = fs::read_dir(config.manifest_dir.join(PATCHES_DIR))?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    patches.retain(|name| {
        Path::new(name)
            .extension()
            .is_some_and(|ext| ext == PATCH_EXTENSION)
    });
    patches.sort();
    Ok(patches)
}

fn patched_paths(config: &Config) -> io::Result<HashSet<PathBuf>> {
    let mut paths = HashSet::new();
    let dir = config.manifest_dir.join(PATCHES_DIR);
    let strip = patch_strip(config);
    for patch_name in patch_names(config)? {
        paths.extend(patch::patched_files(&dir.join(patch_name), strip)?);
    }
    Ok(paths)
}

fn link_tree(from: &Path, to: &Path, rel: &Path, copied: &HashSet<PathBuf>) -> io::Result<()> {
    fs::create_dir_all(to.join(rel))?;
    for entry in fs::read_dir(from.join(rel))? {
        let entry = entry?;
        let name = entry.file_name();
        if rel.as_os_str().is_empty() && name == GIT_DIR {
            continue;
        }
        let child = rel.join(&name);
        if entry.file_type()?.is_dir() {
            link_tree(from, to, &child, copied)?;
        } else {
            place_file(&entry.path(), &to.join(&child), copied.contains(&child))?;
        }
    }
    Ok(())
}

fn place_file(from: &Path, to: &Path, copy: bool) -> io::Result<()> {
    if !copy && fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to).map(drop)
}
