use std::sync::Arc;

use carrier_core::ports::BlobStore;
use carrier_core::{Error, Result};
use futures::{stream, StreamExt, TryStreamExt};
use uuid::Uuid;

use crate::entry::{Blob, Entry, EntryKind};

/// Text above this size, in bytes, does not stay in the entry…
const LONG: usize = 64 * 1024;
/// …except for this much of its beginning.
const BEGINNING: usize = 4 * 1024;

/// Keeps long texts out of the pages.
pub(crate) struct LongTexts {
    pub blobs: Arc<dyn BlobStore>,
}

impl LongTexts {
    /// Move the text of `entry` to a blob when it is long. Every version gets
    /// a key of its own: of two writers one loses, and must not have
    /// overwritten the text of the other.
    pub async fn shorten(&self, session: &str, entry: &mut Entry) -> Result<()> {
        entry.blob = None;
        if let EntryKind::Tool(call) = &mut entry.kind {
            // There is one blob, and it is for the output.
            if call.input.len() > LONG {
                cut(&mut call.input);
                call.input.push('…');
            }
        }
        let Some(text) = entry.kind.text_mut().filter(|text| text.len() > LONG) else { return Ok(()) };
        let key = format!("chat/{session}/{}", Uuid::new_v4().simple());
        let content = stream::iter([Ok(text.clone().into_bytes())]).boxed();
        let (_, size) = self.blobs.write(&key, content).await?;
        cut(text);
        entry.blob = Some(Blob { key, size });
        Ok(())
    }

    /// The whole text of `entry`.
    pub async fn whole(&self, entry: &Entry) -> Result<String> {
        let Some(blob) = &entry.blob else { return Ok(entry.kind.text().cloned().unwrap_or_default()) };
        let content = self.blobs.read(&blob.key).await?.try_concat().await?;
        String::from_utf8(content).map_err(|_| Error::Internal(format!("stored text '{}' is damaged", blob.key)))
    }

    /// Delete a blob no entry refers to. One that stays does no harm.
    pub async fn discard(&self, blob: Option<Blob>) {
        let Some(Blob { key, .. }) = blob else { return };
        if let Err(error) = self.blobs.delete_prefix(&key).await {
            tracing::warn!(key, %error, "could not delete a replaced chat text");
        }
    }
}

fn cut(text: &mut String) {
    let end = (0..=BEGINNING).rev().find(|end| text.is_char_boundary(*end)).unwrap_or_default();
    text.truncate(end);
}
