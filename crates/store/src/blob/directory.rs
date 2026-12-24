use std::ffi::OsStr;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{BlobStore, ByteStream, SignedMethod};
use carrier_core::{Error, Result};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use tokio::fs::{self, File};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio_util::io::ReaderStream;

use super::pin::{self, Pin};
use super::{check_delete_prefix, check_key, check_prefix, gone};

const READ_BYTES: usize = 256 * 1024;
const PARTIAL: &str = "partial";

/// Marks an object as pinned. Carrier versions that sweep the same directory
/// look for `ds_1.pin` beside `ds_1.jsonl`.
const PIN: &str = "pin";

/// Objects as files below one directory. They are as durable as that directory
/// is: on a container's own disk they are gone after a restart. Keys ending in
/// `.pin` or `.partial` are refused: files of that name have a meaning here.
#[derive(Debug, Clone)]
pub struct DirectoryBlobStore {
    root: PathBuf,
    open_pins: Option<Duration>,
}

/// An unfinished file, removed unless it was renamed into place.
struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        // Already renamed, or left to `delete_older`.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The file that marks `object` as pinned. The name of any but a stream starts
/// with a dot, which no key does.
fn marker(object: &Path) -> PathBuf {
    if object.extension() == Some(OsStr::new("jsonl")) {
        return object.with_extension(PIN);
    }
    let name = object.file_name().unwrap_or_default().to_string_lossy();
    object.with_file_name(format!(".{name}.{PIN}"))
}

fn read_pin(object: &Path) -> io::Result<Option<Pin>> {
    match std::fs::read_to_string(marker(object)) {
        Ok(mark) => Ok(Some(Pin::parse(&mark))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

struct Entry {
    path: PathBuf,
    /// `None` for an unfinished file.
    key: Option<String>,
    size: u64,
    modified: DateTime<Utc>,
}

fn failed(what: &str, key: &str) -> impl Fn(io::Error) -> Error {
    let what = format!("{what} stored object '{key}'");
    move |e| Error::Unavailable(format!("cannot {what}: {e}"))
}

/// Files below `directory`, whose keys start with `base`. Files that vanish
/// meanwhile are left out.
fn walk(directory: &Path, base: &str, found: &mut Vec<Entry>) -> io::Result<()> {
    let entries = match std::fs::read_dir(directory) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let Ok(metadata) = entry.metadata() else { continue };
        let Ok(name) = entry.file_name().into_string() else { continue };
        let key = format!("{base}{name}");
        if metadata.is_dir() {
            walk(&entry.path(), &format!("{key}/"), found)?;
        } else if metadata.is_file() {
            let path = entry.path();
            if path.extension() == Some(OsStr::new(PIN)) {
                continue;
            }
            let partial = path.extension() == Some(OsStr::new(PARTIAL));
            let key = (!partial && check_key(&key).is_ok()).then_some(key);
            if partial || key.is_some() {
                found.push(Entry { path, key, size: metadata.len(), modified: metadata.modified()?.into() });
            }
        }
    }
    Ok(())
}

/// Delete a file; whether it was there.
fn remove(path: &Path) -> io::Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Delete an object and its mark; whether it was there.
fn remove_object(path: &Path) -> io::Result<bool> {
    let removed = remove(path)?;
    remove(&marker(path))?;
    Ok(removed)
}

impl DirectoryBlobStore {
    /// `root` is created with the first write.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into(), open_pins: None }
    }

    /// How long after it was written an object is kept that another carrier
    /// version pinned, which records no end (`DATA_ARTIFACT_TTL_SECONDS`). For
    /// ever by default.
    pub fn with_open_pins_kept_for(self, window: Duration) -> Self {
        Self { open_pins: Some(window), ..self }
    }

    fn path(&self, key: &str) -> Result<PathBuf> {
        check_key(key)?;
        let path = self.root.join(key);
        if path.extension().is_some_and(|e| e == PIN || e == PARTIAL) {
            return Err(Error::Invalid(format!("invalid object key {key:?}: '.{PIN}' and '.{PARTIAL}' are reserved")));
        }
        Ok(path)
    }

    /// Run `work` on the files whose folder is that of `prefix`, off the
    /// async threads.
    async fn scan<T: Send + 'static>(
        &self,
        prefix: &str,
        work: impl FnOnce(&Path, Vec<Entry>) -> io::Result<T> + Send + 'static,
    ) -> Result<T> {
        check_prefix(prefix)?;
        let base = prefix.rfind('/').map_or("", |end| &prefix[..=end]).to_owned();
        let folder = self.root.join(&base);
        let done = tokio::task::spawn_blocking(move || {
            let mut found = Vec::new();
            walk(&folder, &base, &mut found)?;
            work(&folder, found)
        });
        done.await.map_err(Error::internal)?.map_err(failed("scan", prefix))
    }

    async fn write_partial(&self, partial: &Path, mut content: ByteStream, key: &str) -> Result<u64> {
        let failed = failed("write", key);
        let mut file = BufWriter::new(File::create(partial).await.map_err(&failed)?);
        let mut size = 0;
        while let Some(chunk) = content.next().await {
            let chunk = chunk?;
            file.write_all(&chunk).await.map_err(&failed)?;
            size += chunk.len() as u64;
        }
        file.flush().await.map_err(&failed)?;
        file.into_inner().sync_all().await.map_err(&failed)?;
        Ok(size)
    }
}

#[async_trait]
impl BlobStore for DirectoryBlobStore {
    /// Readers see the old content or the complete new one, never a part.
    async fn write(&self, key: &str, content: ByteStream) -> Result<(String, u64)> {
        let path = self.path(key)?;
        let folder = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(folder).await.map_err(failed("write", key))?;
        let partial = Partial(folder.join(format!(".{}.{PARTIAL}", uuid::Uuid::new_v4().simple())));
        let size = self.write_partial(&partial.0, content, key).await?;
        fs::rename(&partial.0, &path).await.map_err(failed("write", key))?;
        remove(&marker(&path)).map_err(failed("unpin", key))?;
        let absolute = std::path::absolute(&path).map_err(failed("locate", key))?;
        let uri = url::Url::from_file_path(absolute).map_err(|()| Error::Internal(format!("no URI for '{key}'")))?;
        Ok((uri.into(), size))
    }

    async fn read(&self, key: &str) -> Result<ByteStream> {
        let file = match File::open(self.path(key)?).await {
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(gone(key)),
            file => file.map_err(failed("read", key))?,
        };
        let failed = failed("read", key);
        let chunks = ReaderStream::with_capacity(file, READ_BYTES);
        Ok(chunks.map(move |chunk| chunk.map(|bytes| bytes.to_vec()).map_err(&failed)).boxed())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        let files = self.scan(prefix, |_, files| Ok(files)).await?;
        let files = files.into_iter().filter_map(|file| Some((file.key?, file.size)));
        let mut files: Vec<_> = files.filter(|(key, _)| key.starts_with(prefix)).collect();
        files.sort();
        Ok(files)
    }

    async fn delete_prefix(&self, prefix: &str) -> Result<()> {
        check_delete_prefix(prefix)?;
        let wanted = prefix.to_owned();
        self.scan(prefix, move |folder, files| {
            if wanted.ends_with('/') {
                return match std::fs::remove_dir_all(folder) {
                    Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                };
            }
            for file in files.iter().filter(|f| f.key.as_ref().is_some_and(|key| key.starts_with(&wanted))) {
                remove_object(&file.path)?;
            }
            Ok(())
        })
        .await
    }

    async fn delete_older(&self, prefix: &str, before: DateTime<Utc>) -> Result<u64> {
        let wanted = prefix.to_owned();
        let open_pins = self.open_pins;
        self.scan(prefix, move |_, files| {
            let mut deleted = 0;
            for file in files.iter().filter(|f| f.modified < before) {
                match &file.key {
                    Some(key) if key.starts_with(&wanted) => {
                        if !pin::holds(read_pin(&file.path)?, file.modified, open_pins) {
                            deleted += u64::from(remove_object(&file.path)?);
                        }
                    }
                    Some(_) => {}
                    // Left behind by a process that was killed while writing.
                    None => drop(remove(&file.path)?),
                }
            }
            Ok(deleted)
        })
        .await
    }

    async fn pin(&self, key: &str, until: DateTime<Utc>) -> Result<()> {
        let path = self.path(key)?;
        let exists = || async { fs::try_exists(&path).await.map_err(failed("pin", key)) };
        if !exists().await? {
            return Err(gone(key));
        }
        let marker = marker(&path);
        let Some(mark) = Pin::mark(until) else {
            return remove(&marker).map(drop).map_err(failed("unpin", key));
        };
        fs::write(&marker, mark).await.map_err(failed("pin", key))?;
        // Deleted meanwhile: leave no mark for a later object of that name.
        if !exists().await? {
            remove(&marker).map_err(failed("unpin", key))?;
            return Err(gone(key));
        }
        Ok(())
    }

    async fn signed_url(&self, key: &str, _: SignedMethod, _: Duration, _: Option<&str>) -> Result<Option<String>> {
        self.path(key).map(|_| None)
    }
}
