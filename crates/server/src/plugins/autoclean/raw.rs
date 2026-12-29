//! Documents of others, as they are stored: whatever they become, an id in one
//! is found, and no field that is new or odd hides it.

use carrier_core::model::Document;
use carrier_core::Object;
use serde::{Deserialize, Serialize};

macro_rules! raw {
    ($($name:ident: $collection:literal),*) => {$(
        #[derive(Debug, Clone, Serialize, Deserialize)]
        pub(super) struct $name {
            #[serde(alias = "_id")]
            id: String,
            #[serde(flatten)]
            pub fields: Object,
        }

        impl Document for $name {
            const COLLECTION: &'static str = $collection;
            const KIND: &'static str = "document";
            fn id(&self) -> &str {
                &self.id
            }
        }

        impl From<$name> for Object {
            fn from(document: $name) -> Self {
                document.fields
            }
        }
    )*};
}

raw!(
    // They run scripts of the library.
    RawDataSource: "data_source_definitions",
    // What administrators set, such as the agent of the chat.
    RawSettings: "admin_settings",
    RawIntegration: "integrations",
    // Workflows nobody has published yet.
    RawDraft: "workflow_drafts"
);
