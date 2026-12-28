//! Pictures a run shows its agents. A run's state holds only a reference: the
//! picture itself is kept apart and is gone after [`KEPT`] at the latest.

use std::time::Duration;

use carrier_core::ports::KeyValueStore;
use carrier_core::{Error, Result, Value};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const FILES: &str = "run_images";
pub const KEPT: Duration = Duration::from_secs(24 * 3600);
/// Of the base64 text. A stored value may have 16 MB.
pub const MAX_SIZE: usize = 12 << 20;
pub const TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/webp", "image/gif"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    pub file: String,
    pub mime: String,
}

/// Keep a picture given as base64.
pub async fn store(values: &dyn KeyValueStore, mime: &str, data: String) -> Result<ImageRef> {
    if !TYPES.contains(&mime) {
        return Err(Error::BadRequest(format!("'{mime}' is no supported image type ({})", TYPES.join(", "))));
    }
    if data.is_empty() || data.len() > MAX_SIZE {
        return Err(Error::BadRequest(format!("an image needs 1 to {MAX_SIZE} base64 characters")));
    }
    let is_base64 = |b: u8| b.is_ascii_alphanumeric() || b"+/=".contains(&b);
    if !data.bytes().all(is_base64) {
        return Err(Error::BadRequest("an image must be base64".into()));
    }
    let image = ImageRef { file: Uuid::new_v4().simple().to_string(), mime: mime.to_owned() };
    values.set(FILES, &image.file, Value::String(data), Some(KEPT)).await?;
    Ok(image)
}

pub async fn load(values: &dyn KeyValueStore, image: &ImageRef) -> Result<String> {
    match values.get(FILES, &image.file).await? {
        Some(Value::String(data)) => Ok(data),
        _ => Err(Error::NotFound("the picture of this run is no longer stored".into())),
    }
}

pub async fn remove(values: &dyn KeyValueStore, image: &ImageRef) -> Result<()> {
    values.delete(FILES, &image.file).await.map(drop)
}

#[cfg(test)]
mod tests {
    use carrier_store::memory::MemoryStore;

    use super::*;

    #[tokio::test]
    async fn a_picture_is_kept_until_it_is_removed() {
        let values = MemoryStore::new().key_values();
        for (mime, data) in [("text/html", "aGk="), ("image/png", ""), ("image/png", "<svg>")] {
            assert!(matches!(store(&values, mime, data.into()).await, Err(Error::BadRequest(_))), "{mime} {data}");
        }
        let image = store(&values, "image/png", "aGk=".into()).await.unwrap();
        assert_eq!(load(&values, &image).await.unwrap(), "aGk=");
        remove(&values, &image).await.unwrap();
        assert!(matches!(load(&values, &image).await, Err(Error::NotFound(_))));
    }
}
