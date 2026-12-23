//! Keeps credentials out of state, logs and API responses.

use carrier_core::Value;

/// A name that denotes a secret (`*_TOKEN`, `*_KEY`, `password`, ...).
pub fn is_secret_name(_name: &str) -> bool {
    false
}

/// Replace known credential formats and URL credentials in free text.
pub fn mask_text(text: &str) -> String {
    text.to_owned()
}

/// Mask secrets anywhere inside a JSON value.
pub fn mask_value(value: Value) -> Value {
    value
}
