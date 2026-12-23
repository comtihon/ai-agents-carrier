//! Reading data source results back: stored JSON lines, one record at a time.

use carrier_core::model::{DataRef, DataShape};
use carrier_core::ports::{ByteStream, DataStreams, RecordStream};
use carrier_core::{Error, Result, Value};
use futures::{stream, StreamExt, TryStreamExt};

/// Parse JSON lines; blank lines are skipped. Holds one line and one block.
pub fn decode(bytes: ByteStream) -> RecordStream {
    struct Lines {
        bytes: Option<ByteStream>,
        buffer: Vec<u8>,
        /// Start of the unread part of `buffer`.
        at: usize,
    }
    let start = Lines { bytes: Some(bytes), buffer: Vec::new(), at: 0 };
    stream::try_unfold(start, |mut lines| async move {
        loop {
            let rest = &lines.buffer[lines.at..];
            let line = match rest.iter().position(|b| *b == b'\n') {
                Some(end) => {
                    let line = &rest[..end];
                    lines.at += end + 1;
                    line
                }
                None => match &mut lines.bytes {
                    Some(bytes) => {
                        match bytes.try_next().await? {
                            Some(block) => {
                                lines.buffer.drain(..lines.at);
                                lines.at = 0;
                                lines.buffer.extend_from_slice(&block);
                            }
                            None => lines.bytes = None,
                        }
                        continue;
                    }
                    None if rest.is_empty() => return Ok(None),
                    None => {
                        lines.at = lines.buffer.len();
                        rest
                    }
                },
            };
            if line.trim_ascii().is_empty() {
                continue;
            }
            let record =
                serde_json::from_slice(line).map_err(|e| Error::Internal(format!("stored record is not JSON: {e}")))?;
            return Ok(Some((record, lines)));
        }
    })
    .boxed()
}

/// The records of `reference`, one at a time; a single document is one record.
pub async fn read(streams: &dyn DataStreams, reference: &DataRef) -> Result<RecordStream> {
    Ok(decode(streams.read(reference).await?))
}

/// [`read`] for a list. A single document has none to iterate.
pub async fn iterate(streams: &dyn DataStreams, reference: &DataRef) -> Result<RecordStream> {
    if reference.shape == DataShape::Value {
        return Err(Error::Invalid(format!(
            "data stream '{}' is a single document, not a list of records, so it cannot be iterated. Give the \
             operation a `mapping` that extracts its record array.",
            reference.id
        )));
    }
    read(streams, reference).await
}

/// The whole result in memory: a list, or the one document. Refused past
/// `max_bytes`, since a silent partial read would look complete.
pub async fn load(streams: &dyn DataStreams, reference: &DataRef, max_bytes: Option<u64>) -> Result<Value> {
    if let Some(max) = max_bytes.filter(|max| reference.bytes > *max) {
        return Err(Error::Invalid(format!(
            "data stream '{}' is {} bytes, over the {max}-byte limit for loading one whole. Read it with `stream:` in a \
             python step instead",
            reference.id, reference.bytes
        )));
    }
    let records: Vec<Value> = read(streams, reference).await?.try_collect().await?;
    Ok(match reference.shape {
        DataShape::List => Value::Array(records),
        DataShape::Value => records.into_iter().next().unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use carrier_core::json;

    #[tokio::test]
    async fn records_survive_any_block_boundary() {
        let text = "{\"a\":1}\n\n{\"b\":\"ä\"}\n[2]";
        for size in 1..=text.len() {
            let blocks: Vec<Result<Vec<u8>>> = text.as_bytes().chunks(size).map(|c| Ok(c.to_vec())).collect();
            let records: Vec<Value> = decode(stream::iter(blocks).boxed()).try_collect().await.unwrap();
            assert_eq!(records, [json!({"a": 1}), json!({"b": "ä"}), json!([2])], "block size {size}");
        }
    }
}
