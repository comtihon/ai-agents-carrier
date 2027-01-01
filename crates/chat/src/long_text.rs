use std::sync::Arc;

use carrier_core::ports::BlobStore;
use carrier_core::{Error, Result};
use futures::{stream, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::entry::{Blob, Entry, EntryKind};

/// Text above this size, in bytes, does not stay in the entry…
const LONG: usize = 64 * 1024;
/// …except for this much of its beginning.
const BEGINNING: usize = 4 * 1024;
/// What is added to a long text stays in the page until it is this long. So few
/// appends write a blob, and none has to read or repeat what is stored.
const PART: usize = 32 * 1024;

/// A long text, whole: its entry has a blob and only the beginning.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LongText {
    /// The names of its parts below the key of the blob, in their order.
    parts: Vec<String>,
    /// What follows them.
    pub tail: String,
}

/// Keeps long texts out of the pages.
pub(crate) struct LongTexts {
    pub blobs: Arc<dyn BlobStore>,
}

impl LongTexts {
    /// Move the text of `entry` out of it when it is long, and the tail of a
    /// long one to a blob when there is enough of it. Returns the key of the
    /// blob written, if any: it is garbage when the entry is not stored. Every
    /// blob gets a key of its own, because of two writers one loses, and must
    /// not have overwritten the text of the other.
    pub async fn shorten(&self, session: &str, entry: &mut Entry, long: &mut LongText) -> Result<Option<String>> {
        let unique = || Uuid::new_v4().simple().to_string();
        if let EntryKind::Tool(call) = &mut entry.kind {
            // There is one blob, and it is for the output.
            let size = call.input.len();
            if size > LONG {
                cut(&mut call.input);
                call.input.push_str(&format!("…\n[cut here, the whole input had {size} bytes]"));
            }
        }
        if entry.blob.is_none() {
            let Some(text) = entry.kind.text_mut().filter(|text| text.len() > LONG) else { return Ok(None) };
            *long = LongText { parts: Vec::new(), tail: text.clone() };
            cut(text);
            entry.blob = Some(Blob { key: format!("chat/{session}/{}", unique()), size: long.tail.len() as u64 });
        }
        let Some(blob) = entry.blob.as_ref().filter(|_| long.tail.len() >= PART) else { return Ok(None) };
        let part = unique();
        let key = format!("{}/{part}", blob.key);
        let content = std::mem::take(&mut long.tail).into_bytes();
        self.blobs.write(&key, stream::iter([Ok(content)]).boxed()).await?;
        long.parts.push(part);
        Ok(Some(key))
    }

    /// The whole text of `entry`.
    pub async fn whole(&self, entry: &Entry, long: &LongText) -> Result<String> {
        let Some(Blob { key, .. }) = &entry.blob else { return Ok(entry.kind.text().cloned().unwrap_or_default()) };
        let mut content = Vec::new();
        for part in &long.parts {
            content.extend(self.blobs.read(&format!("{key}/{part}")).await?.try_concat().await?);
        }
        content.extend(long.tail.as_bytes());
        String::from_utf8(content).map_err(|_| Error::Internal(format!("stored text '{key}' is damaged")))
    }

    /// Delete the blobs below `key`, which no entry refers to. One that stays
    /// does no harm.
    pub async fn discard(&self, key: Option<String>) {
        let Some(key) = key else { return };
        if let Err(error) = self.blobs.delete_prefix(&key).await {
            tracing::warn!(key, %error, "could not delete a replaced chat text");
        }
    }
}

fn cut(text: &mut String) {
    let end = (0..=BEGINNING).rev().find(|end| text.is_char_boundary(*end)).unwrap_or_default();
    text.truncate(end);
}
