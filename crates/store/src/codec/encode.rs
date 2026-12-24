use std::fmt::Display;

use mongodb::bson::{Bson, Document};
use serde::ser::{self, Impossible, Serialize};

use super::{parse_date, Unrepresentable};

/// Serializes into [`Bson`], turning `DateTime` values into dates.
///
/// `chrono` hands a `DateTime` over with `collect_str`, while every kind of
/// string arrives through `serialize_str`; that is what tells them apart. The
/// tests of this module fail should `chrono` ever change it.
#[derive(Clone, Copy)]
pub(super) struct Encoder(pub Unrepresentable);

#[derive(Debug)]
pub(super) struct EncodeError(String);

impl Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EncodeError {}

impl ser::Error for EncodeError {
    fn custom<T: Display>(message: T) -> Self {
        Self(message.to_string())
    }
}

type Encoded = Result<Bson, EncodeError>;

impl Encoder {
    fn key(self, key: &str) -> Result<String, EncodeError> {
        match self.0 {
            _ if !key.contains('\0') => Ok(key.to_owned()),
            Unrepresentable::Approximate => Ok(key.replace('\0', "")),
            Unrepresentable::Reject => Err(EncodeError(format!("the key {key:?} contains a NUL character"))),
        }
    }

    fn list(self, len: Option<usize>, variant: Option<&'static str>) -> ListEncoder {
        ListEncoder { encoder: self, items: Vec::with_capacity(len.unwrap_or_default()), variant }
    }

    fn map(self, variant: Option<&'static str>) -> MapEncoder {
        MapEncoder { encoder: self, fields: Document::new(), key: String::new(), variant }
    }
}

/// Externally tagged enum variants are wrapped as `{variant: value}`.
fn wrap(variant: Option<&'static str>, value: Bson) -> Bson {
    match variant {
        Some(name) => Bson::Document(Document::from_iter([(name.to_owned(), value)])),
        None => value,
    }
}

impl ser::Serializer for Encoder {
    type Ok = Bson;
    type Error = EncodeError;
    type SerializeSeq = ListEncoder;
    type SerializeTuple = ListEncoder;
    type SerializeTupleStruct = ListEncoder;
    type SerializeTupleVariant = ListEncoder;
    type SerializeMap = MapEncoder;
    type SerializeStruct = MapEncoder;
    type SerializeStructVariant = MapEncoder;

    fn collect_str<T: Display + ?Sized>(self, value: &T) -> Encoded {
        let text = value.to_string();
        Ok(parse_date(&text).unwrap_or(Bson::String(text)))
    }

    fn serialize_bool(self, v: bool) -> Encoded {
        Ok(v.into())
    }
    fn serialize_i8(self, v: i8) -> Encoded {
        self.serialize_i64(v.into())
    }
    fn serialize_i16(self, v: i16) -> Encoded {
        self.serialize_i64(v.into())
    }
    fn serialize_i32(self, v: i32) -> Encoded {
        self.serialize_i64(v.into())
    }
    /// The smallest width that fits, as every other driver writes integers.
    fn serialize_i64(self, v: i64) -> Encoded {
        Ok(i32::try_from(v).map_or(Bson::Int64(v), Bson::Int32))
    }
    fn serialize_u8(self, v: u8) -> Encoded {
        self.serialize_i64(v.into())
    }
    fn serialize_u16(self, v: u16) -> Encoded {
        self.serialize_i64(v.into())
    }
    fn serialize_u32(self, v: u32) -> Encoded {
        self.serialize_i64(v.into())
    }
    fn serialize_u64(self, v: u64) -> Encoded {
        match (i64::try_from(v), self.0) {
            (Ok(v), _) => self.serialize_i64(v),
            (Err(_), Unrepresentable::Approximate) => Ok(Bson::Double(v as f64)),
            (Err(_), Unrepresentable::Reject) => {
                Err(EncodeError(format!("the integer {v} is too large for the database; store it as text")))
            }
        }
    }
    fn serialize_f32(self, v: f32) -> Encoded {
        self.serialize_f64(v.into())
    }
    fn serialize_f64(self, v: f64) -> Encoded {
        Ok(Bson::Double(v))
    }
    fn serialize_char(self, v: char) -> Encoded {
        Ok(Bson::String(v.into()))
    }
    fn serialize_str(self, v: &str) -> Encoded {
        Ok(Bson::String(v.into()))
    }
    fn serialize_bytes(self, v: &[u8]) -> Encoded {
        Ok(v.iter().map(|b| Bson::Int32(i32::from(*b))).collect::<Vec<_>>().into())
    }
    fn serialize_none(self) -> Encoded {
        Ok(Bson::Null)
    }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Encoded {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Encoded {
        Ok(Bson::Null)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Encoded {
        Ok(Bson::Null)
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, variant: &'static str) -> Encoded {
        self.serialize_str(variant)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, value: &T) -> Encoded {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Encoded {
        Ok(wrap(Some(variant), value.serialize(self)?))
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<ListEncoder, EncodeError> {
        Ok(self.list(len, None))
    }
    fn serialize_tuple(self, len: usize) -> Result<ListEncoder, EncodeError> {
        Ok(self.list(Some(len), None))
    }
    fn serialize_tuple_struct(self, _: &'static str, len: usize) -> Result<ListEncoder, EncodeError> {
        Ok(self.list(Some(len), None))
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<ListEncoder, EncodeError> {
        Ok(self.list(Some(len), Some(variant)))
    }
    fn serialize_map(self, _: Option<usize>) -> Result<MapEncoder, EncodeError> {
        Ok(self.map(None))
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<MapEncoder, EncodeError> {
        Ok(self.map(None))
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<MapEncoder, EncodeError> {
        Ok(self.map(Some(variant)))
    }
}

pub(super) struct ListEncoder {
    encoder: Encoder,
    items: Vec<Bson>,
    variant: Option<&'static str>,
}

macro_rules! list_encoder {
    ($($name:ident :: $method:ident),*) => {$(
        impl ser::$name for ListEncoder {
            type Ok = Bson;
            type Error = EncodeError;
            fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), EncodeError> {
                self.items.push(value.serialize(self.encoder)?);
                Ok(())
            }
            fn end(self) -> Encoded {
                Ok(wrap(self.variant, self.items.into()))
            }
        }
    )*};
}

list_encoder!(
    SerializeSeq::serialize_element,
    SerializeTuple::serialize_element,
    SerializeTupleStruct::serialize_field,
    SerializeTupleVariant::serialize_field
);

pub(super) struct MapEncoder {
    encoder: Encoder,
    fields: Document,
    /// Set by `serialize_key` for the value that follows.
    key: String,
    variant: Option<&'static str>,
}

impl MapEncoder {
    fn field<T: Serialize + ?Sized>(&mut self, key: &str, value: &T) -> Result<(), EncodeError> {
        let key = self.encoder.key(key)?;
        self.fields.insert(key, value.serialize(self.encoder)?);
        Ok(())
    }

    fn finish(self) -> Encoded {
        Ok(wrap(self.variant, self.fields.into()))
    }
}

impl ser::SerializeMap for MapEncoder {
    type Ok = Bson;
    type Error = EncodeError;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), EncodeError> {
        self.key = key.serialize(KeyEncoder)?;
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), EncodeError> {
        let key = std::mem::take(&mut self.key);
        self.field(&key, value)
    }
    fn end(self) -> Encoded {
        self.finish()
    }
}

impl ser::SerializeStruct for MapEncoder {
    type Ok = Bson;
    type Error = EncodeError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), EncodeError> {
        self.field(key, value)
    }
    fn end(self) -> Encoded {
        self.finish()
    }
}

impl ser::SerializeStructVariant for MapEncoder {
    type Ok = Bson;
    type Error = EncodeError;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), EncodeError> {
        self.field(key, value)
    }
    fn end(self) -> Encoded {
        self.finish()
    }
}

/// Map keys: strings, and whatever has one obvious text form.
struct KeyEncoder;

type Key = Result<String, EncodeError>;

fn bad_key() -> EncodeError {
    EncodeError("map keys must be text or numbers".into())
}

macro_rules! display_keys {
    ($($method:ident: $type:ty),*) => {$(
        fn $method(self, v: $type) -> Key {
            Ok(v.to_string())
        }
    )*};
}

macro_rules! no_compound_keys {
    ($($method:ident($($type:ty),*) -> $out:ident),*) => {$(
        fn $method(self, $(_: $type),*) -> Result<Self::$out, EncodeError> {
            Err(bad_key())
        }
    )*};
}

impl ser::Serializer for KeyEncoder {
    type Ok = String;
    type Error = EncodeError;
    type SerializeSeq = Impossible<String, EncodeError>;
    type SerializeTuple = Impossible<String, EncodeError>;
    type SerializeTupleStruct = Impossible<String, EncodeError>;
    type SerializeTupleVariant = Impossible<String, EncodeError>;
    type SerializeMap = Impossible<String, EncodeError>;
    type SerializeStruct = Impossible<String, EncodeError>;
    type SerializeStructVariant = Impossible<String, EncodeError>;

    display_keys!(
        serialize_bool: bool, serialize_char: char, serialize_str: &str,
        serialize_i8: i8, serialize_i16: i16, serialize_i32: i32, serialize_i64: i64,
        serialize_u8: u8, serialize_u16: u16, serialize_u32: u32, serialize_u64: u64
    );
    no_compound_keys!(
        serialize_seq(Option<usize>) -> SerializeSeq,
        serialize_tuple(usize) -> SerializeTuple,
        serialize_tuple_struct(&'static str, usize) -> SerializeTupleStruct,
        serialize_tuple_variant(&'static str, u32, &'static str, usize) -> SerializeTupleVariant,
        serialize_map(Option<usize>) -> SerializeMap,
        serialize_struct(&'static str, usize) -> SerializeStruct,
        serialize_struct_variant(&'static str, u32, &'static str, usize) -> SerializeStructVariant
    );

    fn serialize_unit_variant(self, _: &'static str, _: u32, variant: &'static str) -> Key {
        Ok(variant.to_owned())
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, value: &T) -> Key {
        value.serialize(self)
    }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Key {
        value.serialize(self)
    }
    fn serialize_f32(self, _: f32) -> Key {
        Err(bad_key())
    }
    fn serialize_f64(self, _: f64) -> Key {
        Err(bad_key())
    }
    fn serialize_bytes(self, _: &[u8]) -> Key {
        Err(bad_key())
    }
    fn serialize_none(self) -> Key {
        Err(bad_key())
    }
    fn serialize_unit(self) -> Key {
        Err(bad_key())
    }
    fn serialize_unit_struct(self, _: &'static str) -> Key {
        Err(bad_key())
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(self, _: &'static str, _: u32, _: &'static str, _: &T) -> Key {
        Err(bad_key())
    }
}
