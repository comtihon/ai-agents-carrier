use std::collections::HashSet;

use carrier_core::model::DataShape;
use carrier_core::ports::{ByteStream, DataStreams, RecordStream};
use carrier_core::{Error, Object, Result, Value};
use carrier_datasources::records;
use futures::{stream, StreamExt, TryStreamExt};

use super::model::{ArtifactFormat, DataArtifact};

/// Records read to find the columns of a CSV file. A column that appears only
/// later is left out: the header is sent before the rest is read.
const HEADER_RECORDS: usize = 500;
const CSV_BLOCK: usize = 64 * 1024;

/// A file on its way to a client.
pub struct Download {
    pub filename: String,
    pub content_type: &'static str,
    /// `None` for a converted file, whose size is known only at its end.
    pub content_length: Option<u64>,
    /// The data is a prefix of the whole answer.
    pub truncated: bool,
    pub body: ByteStream,
}

/// Open an artifact in its format. Errors that decide the status code come
/// from here, before the first byte: [`Error::NotFound`] when the bytes are
/// gone, [`Error::Conflict`] when the data does not fit the format.
pub async fn open(streams: &dyn DataStreams, artifact: &DataArtifact) -> Result<Download> {
    let reference = artifact.reference();
    let stored = match artifact.format {
        ArtifactFormat::Jsonl => true,
        // One document on one line is JSON already.
        ArtifactFormat::Json => artifact.shape == DataShape::Value,
        ArtifactFormat::Csv => false,
    };
    let body = if stored {
        started(streams.read(&reference).await?).await?
    } else if artifact.format == ArtifactFormat::Json {
        started(json_array(records::read(streams, &reference).await?)).await?
    } else {
        if artifact.shape != DataShape::List {
            return Err(Error::Conflict(format!(
                "artifact '{}' is a single document, not a list of records, so it cannot be served as csv.",
                artifact.id
            )));
        }
        let head: Vec<Value> = records::read(streams, &reference).await?.take(HEADER_RECORDS).try_collect().await?;
        let columns = columns(&head)?;
        csv_file(columns, records::read(streams, &reference).await?)
    };
    Ok(Download {
        filename: artifact.filename(),
        content_type: artifact.format.content_type(),
        content_length: stored.then_some(artifact.bytes),
        truncated: artifact.truncated,
        body,
    })
}

/// Read the first block now, so that a stream that is gone is an error here
/// and not a response that breaks off.
async fn started(mut body: ByteStream) -> Result<ByteStream> {
    let first = body.try_next().await?;
    Ok(stream::iter(first.map(Ok)).chain(body).boxed())
}

fn json_array(records: RecordStream) -> ByteStream {
    let items = records.enumerate().map(|(index, record)| {
        record.map(|record| format!("{}{record}", if index == 0 { "[" } else { "," }).into_bytes())
    });
    // The closing bracket depends on whether anything came before it.
    stream::unfold((items.boxed(), false, false), |(mut items, any, done)| async move {
        if done {
            return None;
        }
        Some(match items.next().await {
            Some(item) => {
                let failed = item.is_err();
                (item, (items, true, failed))
            }
            None => (Ok(if any { b"]".to_vec() } else { b"[]".to_vec() }), (items, any, true)),
        })
    })
    .boxed()
}

/// The union of the keys, in order of appearance: sparse records leave out
/// empty fields.
fn columns(head: &[Value]) -> Result<Vec<String>> {
    let (mut columns, mut seen) = (Vec::new(), HashSet::new());
    for (index, record) in head.iter().enumerate() {
        for key in flat(record, index + 1)?.keys() {
            if seen.insert(key) {
                columns.push(key.clone());
            }
        }
    }
    if columns.is_empty() {
        return Err(Error::Conflict(format!(
            "csv needs at least one column, and the first {HEADER_RECORDS} record(s) of this stream have no fields."
        )));
    }
    Ok(columns)
}

fn flat(record: &Value, position: usize) -> Result<&Object> {
    let kind = |value: &Value| match value {
        Value::Array(_) => "list",
        Value::Object(_) => "object",
        _ => "single value",
    };
    let Value::Object(fields) = record else {
        return Err(Error::Conflict(format!(
            "csv needs a list of flat records, but record {position} is a {}. Use format: jsonl or json for this data, \
             or give the operation a `mapping` that flattens it.",
            kind(record)
        )));
    };
    match fields.iter().find(|(_, value)| value.is_array() || value.is_object()) {
        None => Ok(fields),
        Some((key, value)) => Err(Error::Conflict(format!(
            "csv needs flat records, but record {position} has a nested {} under '{key}'. Use format: jsonl or json \
             for this data, or flatten it upstream.",
            kind(value)
        ))),
    }
}

fn csv_file(columns: Vec<String>, records: RecordStream) -> ByteStream {
    struct File {
        columns: Vec<String>,
        records: RecordStream,
        writer: csv::Writer<Vec<u8>>,
        position: usize,
        done: bool,
    }
    let writer = csv::WriterBuilder::new().terminator(csv::Terminator::CRLF).from_writer(Vec::new());
    let file = File { columns, records, writer, position: 0, done: false };
    stream::try_unfold(file, |mut file| async move {
        if file.done {
            return Ok(None);
        }
        if file.position == 0 {
            file.writer.write_record(&file.columns).map_err(Error::internal)?;
        }
        while file.writer.get_ref().len() < CSV_BLOCK {
            let Some(record) = file.records.try_next().await? else {
                file.done = true;
                break;
            };
            file.position += 1;
            let fields = flat(&record, file.position)?;
            let cells = file.columns.iter().map(|column| match fields.get(column) {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(text)) => text.clone(),
                Some(other) => carrier_expr::python_str(other),
            });
            file.writer.write_record(cells).map_err(Error::internal)?;
            file.writer.flush().map_err(Error::internal)?;
        }
        file.writer.flush().map_err(Error::internal)?;
        let fresh = csv::WriterBuilder::new().terminator(csv::Terminator::CRLF).from_writer(Vec::new());
        let block = std::mem::replace(&mut file.writer, fresh).into_inner().map_err(Error::internal)?;
        file.position = file.position.max(1);
        Ok(Some((block, file)))
    })
    .boxed()
}
