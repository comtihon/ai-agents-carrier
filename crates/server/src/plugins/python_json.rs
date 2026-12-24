//! JSON spelled the way Python's `json.dumps` spells it: `", "` and `": "`
//! between the parts. Clients of the chat stream and texts of tools were
//! written against that.

use std::io::{self, Write};

use carrier_core::Value;
use serde::Serialize;
use serde_json::ser::{Formatter, Serializer};

struct Spelling {
    /// Escape everything that is not ASCII.
    ascii: bool,
}

impl Formatter for Spelling {
    fn begin_array_value<W: ?Sized + Write>(&mut self, writer: &mut W, first: bool) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + Write>(&mut self, writer: &mut W, first: bool) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }

    fn write_string_fragment<W: ?Sized + Write>(&mut self, writer: &mut W, fragment: &str) -> io::Result<()> {
        if !self.ascii || fragment.is_ascii() {
            return writer.write_all(fragment.as_bytes());
        }
        for c in fragment.chars() {
            if c.is_ascii() {
                writer.write_all(&[c as u8])?;
                continue;
            }
            for unit in c.encode_utf16(&mut [0; 2]) {
                write!(writer, "\\u{unit:04x}")?;
            }
        }
        Ok(())
    }
}

fn spelled(value: &Value, ascii: bool) -> String {
    let mut bytes = Vec::new();
    // Writing a value into memory cannot fail.
    let _ = value.serialize(&mut Serializer::with_formatter(&mut bytes, Spelling { ascii }));
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `json.dumps(value)`.
pub fn dumps(value: &Value) -> String {
    spelled(value, true)
}

/// `json.dumps(value, ensure_ascii=False)`.
pub fn dumps_unicode(value: &Value) -> String {
    spelled(value, false)
}

/// `json.dumps(value, indent=2)`, with non-ASCII text left readable.
pub fn pretty(value: &Value) -> String {
    format!("{value:#}")
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    #[test]
    fn json_is_spelled_like_python_does() {
        let value = json!({ "a": [1, "é😀\"\n"], "b": {}, "c": [] });
        assert_eq!(dumps(&value), r#"{"a": [1, "\u00e9\ud83d\ude00\"\n"], "b": {}, "c": []}"#);
        assert_eq!(dumps_unicode(&value), r#"{"a": [1, "é😀\"\n"], "b": {}, "c": []}"#);
    }
}
