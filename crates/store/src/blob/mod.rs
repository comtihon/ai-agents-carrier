//! [`carrier_core::ports::BlobStore`] on a local directory and on Google Cloud
//! Storage.
//!
//! Prefixes are plain string prefixes, as object storage has them: end one
//! with `/` to mean a folder, or `runs/a` also covers `runs/ab`.

mod directory;
mod gcs;
mod pin;

use carrier_core::{Error, Result};

pub use directory::DirectoryBlobStore;
pub use gcs::{GcsBlobStore, GcsConfig, GcsUrlSigner, GcsWorkspaces, SignRequest};

fn is_plain(segment: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    !segment.is_empty() && !segment.starts_with('.') && segment.chars().all(allowed)
}

/// A key becomes a file path or an object name and may come from a stored
/// reference, so nothing that could name something else gets through: `..`,
/// a leading dot or slash, a backslash.
pub(crate) fn check_key(key: &str) -> Result<()> {
    if key.split('/').all(is_plain) {
        return Ok(());
    }
    Err(Error::Invalid(format!("invalid object key {key:?}")))
}

/// Like [`check_key`], but the last segment may be missing or cut short.
pub(crate) fn check_prefix(prefix: &str) -> Result<()> {
    let (folders, last) = prefix.rsplit_once('/').map_or((None, prefix), |(folders, last)| (Some(folders), last));
    if folders.is_none_or(|f| check_key(f).is_ok()) && (last.is_empty() || is_plain(last)) {
        return Ok(());
    }
    Err(Error::Invalid(format!("invalid object prefix {prefix:?}")))
}

/// Deleting "everything" is never meant.
pub(crate) fn check_delete_prefix(prefix: &str) -> Result<()> {
    if prefix.is_empty() {
        return Err(Error::Invalid("refusing to delete every stored object: the prefix is empty".into()));
    }
    check_prefix(prefix)
}

pub(crate) fn gone(key: &str) -> Error {
    Error::NotFound(format!(
        "stored object '{key}' is gone: it was deleted, expired, or written on a disk that did not survive a \
         restart. Re-run the step that produced it."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_cannot_leave_the_store() {
        for key in ["runs/r1/plan.md", "ds_1.jsonl", "a/b-c/d_e.1"] {
            assert!(check_key(key).is_ok(), "{key}");
        }
        for key in ["", "/a", "a/", "a//b", "../a", "a/../b", "a/.b", ".a", "a\\b", "C:/a", "a b", "a%2e"] {
            assert!(check_key(key).is_err(), "{key}");
        }
    }

    #[test]
    fn prefixes_may_end_anywhere() {
        for prefix in ["", "runs/", "runs/r1/", "ds_", "runs/r"] {
            assert!(check_prefix(prefix).is_ok(), "{prefix}");
        }
        for prefix in ["/", "../", "a//", "runs/../", "runs/.", "a\\"] {
            assert!(check_prefix(prefix).is_err(), "{prefix}");
        }
        assert!(check_delete_prefix("").is_err() && check_delete_prefix("runs/r1/").is_ok());
    }
}
