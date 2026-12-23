use mongodb::bson::{Document, RawDocumentBuf};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A document exactly as stored.
///
/// `Document` itself reads extended JSON: data of a workflow that contains
/// `{"$oid": ...}` or `{"$date": ...}` would turn into something else or fail
/// to load. Going through the raw bytes avoids that.
pub(super) struct Row(pub Document);

impl From<Row> for Document {
    fn from(row: Row) -> Self {
        row.0
    }
}

impl<'de> Deserialize<'de> for Row {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawDocumentBuf::deserialize(deserializer)?;
        Document::try_from(raw).map(Self).map_err(serde::de::Error::custom)
    }
}

impl Serialize for Row {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}
