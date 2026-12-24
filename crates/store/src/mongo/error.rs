use carrier_core::Error;
use mongodb::error::{Error as MongoError, ErrorKind, WriteFailure};

const DUPLICATE_KEY: i32 = 11000;
/// `BSONObjectTooLarge` and the codes older paths of the server use for it.
const TOO_LARGE: [i32; 4] = [10334, 17280, 17419, 17420];

fn code_and_message(error: &MongoError) -> Option<(i32, &str)> {
    match error.kind.as_ref() {
        ErrorKind::Command(e) => Some((e.code, &e.message)),
        ErrorKind::Write(WriteFailure::WriteError(e)) => Some((e.code, &e.message)),
        _ => None,
    }
}

/// The server's text when a unique index refused a write. It contains the name
/// of the index; `_id_` is the one on the id.
pub(super) fn duplicate_key(error: &MongoError) -> Option<&str> {
    code_and_message(error).filter(|(code, _)| *code == DUPLICATE_KEY).map(|(_, message)| message)
}

/// Whether all an insert of several documents failed with is that some exist.
pub(super) fn only_duplicate_keys(error: &MongoError) -> bool {
    match error.kind.as_ref() {
        ErrorKind::InsertMany(e) if e.write_concern_error.is_none() => {
            e.write_errors.as_ref().is_some_and(|errors| errors.iter().all(|e| e.code == DUPLICATE_KEY))
        }
        _ => false,
    }
}

/// Whether the server, or the driver before sending, found a document too large.
fn is_too_large(error: &MongoError) -> bool {
    match error.kind.as_ref() {
        ErrorKind::InvalidArgument { message, .. } => {
            message.contains("must be within") || message.contains("over maximum")
        }
        _ => code_and_message(error).is_some_and(|(code, _)| TOO_LARGE.contains(&code)),
    }
}

/// Turn a driver error into the application's, naming `what` was accessed.
/// Losing the server is worth a retry, everything else is not.
pub(super) fn fault(what: &str) -> impl Fn(MongoError) -> Error + '_ {
    move |error| {
        if is_too_large(&error) {
            return too_large(what, None);
        }
        let retryable = ["RetryableWriteError", "TransientTransactionError"].iter().any(|l| error.contains_label(l));
        let text = format!("database: {what}: {}", error.kind);
        match error.kind.as_ref() {
            ErrorKind::Io(_)
            | ErrorKind::ConnectionPoolCleared { .. }
            | ErrorKind::ServerSelection { .. }
            | ErrorKind::DnsResolve { .. } => Error::Unavailable(text),
            _ if retryable => Error::Unavailable(text),
            _ => Error::Internal(text),
        }
    }
}

pub(super) fn too_large(what: &str, bytes: Option<usize>) -> Error {
    let size = bytes.map(|b| format!(" ({b} bytes)")).unwrap_or_default();
    Error::Invalid(format!(
        "{what} is too large to store{size}: MongoDB holds at most 16 MB per document. Keep large step outputs in \
         object storage or return less data."
    ))
}
