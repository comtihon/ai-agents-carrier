//! What both key-value stores have in common.

use carrier_core::{Error, Result, Value};
use carrier_net::mask::masker;

use crate::indexes::collections;

/// Refusing well below MongoDB's own 16 MB turns "it mysteriously failed to
/// save" into a clear error.
const MAX_VALUE_BYTES: usize = 512 * 1024;

/// One kind of small values. The two never see each other's entries, so a
/// workflow named like a namespace of carrier cannot read that namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Space {
    /// Entries of workflows, the workflow id being the namespace. Workflow
    /// authors read these back, so secret values carrier holds are masked.
    WorkflowStorage,
    /// Carrier's own.
    Internal,
}

impl Space {
    pub(crate) const fn collection(self) -> &'static str {
        match self {
            Self::WorkflowStorage => collections::WORKFLOW_STORAGE,
            Self::Internal => collections::KEY_VALUES,
        }
    }

    pub(crate) const fn namespace_field(self) -> &'static str {
        match self {
            Self::WorkflowStorage => "workflow_id",
            Self::Internal => "namespace",
        }
    }

    /// Mask and check a value about to be stored.
    pub(crate) fn admit(self, namespace: &str, key: &str, value: Value) -> Result<Value> {
        let value = match self {
            Self::WorkflowStorage => masker().mask_known(value),
            Self::Internal => value,
        };
        let size = value.to_string().len();
        if size > MAX_VALUE_BYTES {
            return Err(Error::Invalid(format!(
                "storage value '{key}' of '{namespace}' is {size} bytes, over the {MAX_VALUE_BYTES}-byte limit for one \
                 key. Storage is for bookkeeping (a few KB), not for parking a dataset."
            )));
        }
        Ok(value)
    }
}

/// The document id of an entry.
pub(crate) fn entry_id(namespace: &str, key: &str) -> String {
    format!("{namespace}::{key}")
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    #[test]
    fn only_workflow_storage_masks() {
        masker().add("kv-test-secret-value");
        let value = json!({"a": "kv-test-secret-value"});
        assert_eq!(Space::WorkflowStorage.admit("w", "k", value.clone()).unwrap(), json!({"a": "****"}));
        assert_eq!(Space::Internal.admit("n", "k", value.clone()).unwrap(), value);
    }

    #[test]
    fn a_large_value_is_refused_with_its_size() {
        let error = Space::Internal.admit("n", "k", "x".repeat(MAX_VALUE_BYTES).into()).unwrap_err();
        assert!(error.to_string().contains("524290 bytes, over the 524288-byte limit"), "{error}");
    }
}
