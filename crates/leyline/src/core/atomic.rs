use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::{Error, Kind, Result};

struct CallerWaits(Arc<AtomicBool>);

impl Drop for CallerWaits {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(crate) struct Waiting(Arc<AtomicBool>);

impl Waiting {
    pub(crate) fn from_flag(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }

    pub(crate) fn check(&self) -> Result<()> {
        match self.0.load(Ordering::Acquire) {
            true => Ok(()),
            false => Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into()),
        }
    }
}

pub(crate) async fn blocking<T: Send + 'static>(
    run: impl FnOnce(&Waiting) -> Result<T> + Send + 'static,
) -> Result<T> {
    let caller = CallerWaits(Arc::new(AtomicBool::new(true)));
    let waiting = Waiting(Arc::clone(&caller.0));
    let done = tokio::task::spawn_blocking(move || run(&waiting))
        .await
        .map_err(|error| Error::from(std::io::Error::other(error)));
    drop(caller);
    done?
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8], mode: FileMode) -> Result<()> {
    let temp = temp_path(path)?;
    let written = write_synced(&temp, path, bytes, mode);
    if let Err(err) = written {
        drop(std::fs::remove_file(&temp));
        return Err(err);
    }
    commit(&temp, path)
}

pub(crate) fn commit(temp: &Path, path: &Path) -> Result<()> {
    if let Err(err) = std::fs::rename(temp, path) {
        drop(std::fs::remove_file(temp));
        return Err(err.into());
    }
    sync_parent(path).map_err(|err| err.with_message(SYNC_AFTER_REPLACE))
}

const SYNC_AFTER_REPLACE: &str =
    "target file was replaced, but syncing its parent directory failed";

fn write_synced(temp: &Path, target: &Path, bytes: &[u8], mode: FileMode) -> Result<()> {
    let mut file = create_temp(temp, target, mode)?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

pub(crate) fn temp_path(path: &Path) -> Result<PathBuf> {
    let Some(name) = path.file_name() else {
        return Err(Error::new(Kind::Request).with_message("file path has no file name"));
    };
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(name);
    temp_name.push(format!(".{:016x}.part", crate::util::crypto::random_u64()));
    Ok(path.with_file_name(temp_name))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileMode {
    Private,
    KeepExisting,
}

#[cfg(unix)]
pub(crate) fn create_temp(temp: &Path, target: &Path, mode: FileMode) -> Result<std::fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let perms = match mode {
        FileMode::Private => Some(std::fs::Permissions::from_mode(0o600)),
        FileMode::KeepExisting => std::fs::metadata(target)
            .ok()
            .map(|meta| std::fs::Permissions::from_mode(meta.permissions().mode() & 0o777)),
    };
    if let Some(perms) = &perms {
        options.mode(perms.mode());
    }
    let file = options.open(temp)?;
    if let Some(perms) = perms {
        file.set_permissions(perms)?;
    }
    Ok(file)
}

#[cfg(not(unix))]
pub(crate) fn create_temp(temp: &Path, _target: &Path, _mode: FileMode) -> Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    Ok(options.open(temp)?)
}

#[cfg(unix)]
fn sync_parent(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_parent(_path: &Path) -> Result<()> {
    Ok(())
}
