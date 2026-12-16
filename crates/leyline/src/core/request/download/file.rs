use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::util::crypto::Sha256;
use serde::{Deserialize, Serialize};

use crate::core::atomic::{self, Waiting};
use crate::error::{Error, Kind, Result};
use crate::util::lock;
use crate::util::version::{self, Versioned};

const CHECKPOINT_BYTES: u64 = 1024 * 1024;
const CHECKPOINT_EVERY: Duration = Duration::from_secs(1);
const MAX_METADATA_BYTES: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum MetadataVersion {
    #[default]
    V1,
}

impl Versioned for MetadataVersion {
    fn number(self) -> u32 {
        match self {
            MetadataVersion::V1 => 1,
        }
    }

    fn from_number(number: u32) -> Option<Self> {
        match number {
            1 => Some(MetadataVersion::V1),
            _ => None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Metadata {
    #[serde(with = "version")]
    pub(super) version: MetadataVersion,
    pub(super) request: [u8; 32],
    pub(super) url: String,
    pub(super) etag: Option<String>,
    pub(super) total: Option<u64>,
    pub(super) offset: u64,
}

pub(super) struct Partial {
    pub(super) target: PathBuf,
    data_path: PathBuf,
    metadata_path: PathBuf,
    lock_path: PathBuf,
    data: Mutex<Data>,
}

struct Data {
    file: File,
    lock: Option<File>,
    metadata: Option<Metadata>,
    written: u64,
    checkpointed: Instant,
}

impl Partial {
    pub(super) fn open(
        target: PathBuf,
        request: [u8; 32],
        legacy_request: Option<[u8; 32]>,
        resume: bool,
    ) -> Result<Self> {
        let data_path = sidecar(&target, ".leyline.part")?;
        let metadata_path = sidecar(&target, ".leyline.part.json")?;
        let lock_path = sidecar(&target, ".leyline.lock")?;
        let locked = acquire_lock(&lock_path)?;
        let mut file = open(&data_path)?;
        let metadata = if resume {
            read_metadata(&metadata_path)?
        } else {
            None
        };
        let actual_length = file.metadata()?.len();
        let metadata = metadata.filter(|meta| {
            (meta.request == request || legacy_request.is_some_and(|legacy| meta.request == legacy))
                && meta.etag.as_deref().is_some_and(super::strong_etag)
                && meta.total.is_none_or(|total| meta.offset <= total)
                && meta.offset <= actual_length
        });
        let written = metadata.as_ref().map_or(0, |meta| meta.offset);
        file.set_len(written)?;
        file.seek(SeekFrom::Start(written))?;
        Ok(Self {
            target,
            data_path,
            metadata_path,
            lock_path,
            data: Mutex::new(Data {
                file,
                lock: Some(locked),
                metadata,
                written,
                checkpointed: Instant::now(),
            }),
        })
    }

    pub(super) fn metadata(&self) -> Option<Metadata> {
        lock(&self.data).metadata.clone()
    }

    pub(super) fn prefix(&self, waiting: &atomic::Waiting) -> Result<Sha256> {
        let mut data = lock(&self.data);
        let mut digest = Sha256::new();
        data.file.rewind()?;
        let mut bytes = [0u8; 64 * 1024];
        loop {
            waiting.check()?;
            let n = data.file.read(&mut bytes)?;
            if n == 0 {
                break;
            }
            digest.update(&bytes[..n]);
        }
        let written = data.written;
        data.file.seek(SeekFrom::Start(written))?;
        Ok(digest)
    }

    pub(super) fn begin(&self, mut metadata: Metadata, append: bool) -> Result<()> {
        let mut data = lock(&self.data);
        if !append {
            data.file.set_len(0)?;
            data.file.rewind()?;
            data.written = 0;
        }
        metadata.offset = data.written;
        data.metadata = Some(metadata);
        self.checkpoint_locked(&mut data)
    }

    pub(super) fn write(&self, bytes: &[u8]) -> Result<()> {
        let mut data = lock(&self.data);
        data.file.write_all(bytes)?;
        data.written += bytes.len() as u64;
        let saved = data.metadata.as_ref().map_or(0, |metadata| metadata.offset);
        if data.written - saved >= CHECKPOINT_BYTES
            && data.checkpointed.elapsed() >= CHECKPOINT_EVERY
        {
            self.checkpoint_locked(&mut data)?;
        }
        Ok(())
    }

    pub(super) fn checkpoint(&self) -> Result<()> {
        self.checkpoint_locked(&mut lock(&self.data))
    }

    fn checkpoint_locked(&self, data: &mut Data) -> Result<()> {
        data.file.sync_all()?;
        data.checkpointed = Instant::now();
        if let Some(metadata) = &mut data.metadata {
            metadata.offset = data.written;
            let bytes = serde_json::to_vec(metadata).map_err(Error::from_json)?;
            atomic::write_atomic(&self.metadata_path, &bytes, atomic::FileMode::Private)?;
        }
        Ok(())
    }

    pub(super) fn discard(&self) -> Result<()> {
        let mut data = lock(&self.data);
        data.file.set_len(0)?;
        data.file.rewind()?;
        data.written = 0;
        self.checkpoint_locked(&mut data)
    }

    pub(super) fn commit(&self, waiting: &Waiting) -> Result<()> {
        let mut data = lock(&self.data);
        self.checkpoint_locked(&mut data)?;
        waiting.check()?;
        atomic::commit(&self.data_path, &self.target)?;
        let result = remove_if_present(&self.metadata_path, "removing its metadata failed");
        #[cfg(unix)]
        let unlink = remove_if_present(&self.lock_path, "removing its lock failed");
        drop(data.lock.take());
        #[cfg(not(unix))]
        let unlink = remove_if_present(&self.lock_path, "removing its lock failed");
        result.and(unlink)
    }
}

fn remove_if_present(path: &Path, detail: &str) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(Error::from(error).with_message(format!("download committed but {detail}")))
        }
    }
}

fn acquire_lock(lock_path: &Path) -> Result<File> {
    loop {
        let locked = open(lock_path)?;
        locked.try_lock().map_err(|error| {
            Error::new(Kind::Io)
                .with_message("download target is locked")
                .with_source(error)
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let fd_meta = locked.metadata()?;
            match std::fs::metadata(lock_path) {
                Ok(path_meta)
                    if path_meta.dev() == fd_meta.dev() && path_meta.ino() == fd_meta.ino() =>
                {
                    return Ok(locked);
                }
                Ok(_) | Err(_) => continue,
            }
        }
        #[cfg(not(unix))]
        return Ok(locked);
    }
}

fn sidecar(path: &Path, suffix: &str) -> Result<PathBuf> {
    let mut name = path
        .file_name()
        .ok_or_else(|| Error::config("download path has no file name"))?
        .to_os_string();
    name.push(suffix);
    Ok(path.with_file_name(name))
}

fn open(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    Ok(options.open(path)?)
}

fn read_metadata(path: &Path) -> Result<Option<Metadata>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_METADATA_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_METADATA_BYTES {
        return Err(
            Error::new(Kind::BodyLimit).with_message("download metadata exceeds size limit")
        );
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(Error::from_json)
}
