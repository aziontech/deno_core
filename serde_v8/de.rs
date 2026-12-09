// Copyright 2018-2025 the Deno authors. MIT license.

use serde::Deserialize;
use serde::de::SeqAccess as _;
use serde::de::Visitor;
use serde::de::{self};

use crate::AnyValue;
use crate::BigInt;
use crate::ByteString;
use crate::DetachedBuffer;
use crate::JsBuffer;
use crate::StringOrBuffer;
use crate::U16String;
use crate::error::Error;
use crate::error::Result;
use crate::keys::KeyCache;
use crate::keys::v8_struct_key;
use crate::magic;
use crate::magic::transl8::FromV8;
use crate::magic::transl8::MagicType;
use crate::magic::transl8::visit_magic;
use crate::payload::ValueType;

/// How many arrays, objects and enum payloads a value can nest, as in
/// serde_json. A cyclic value would otherwise recurse until the native stack
/// ends, which ends the process.
const MAX_DEPTH: u32 = 128;

pub struct Deserializer<'b, 's, 'i> {
  input: v8::Local<'s, v8::Value>,
  scope: &'b mut v8::PinScope<'s, 'i>,
  _key_cache: Option<&'b mut KeyCache>,
  /// Containers entered above `input`.
  depth: u32,
  charge: Option<&'b Charge>,
}

/// What one conversion allocates, counted against the isolate's `ArrayBuffer`
/// allocator through the `v8::ArrayBufferAllocatorHandle` the embedder stored
/// in the isolate, before each allocation and until the conversion ends: the
/// strings and byte buffers it copies, and the capacity the collections it
/// builds reach, from `SEQUENCE_GROWTH`, `SEQUENCE_FIRST`, `MAP_GROWTH` and
/// `MAP_ENTRY_OVERHEAD`. An isolate without the handle counts nothing.
struct Charge(Option<std::cell::RefCell<v8::AllocatorReservation>>);

impl Charge {
  fn new(isolate: &mut v8::Isolate) -> Self {
    let handle = isolate.get_slot::<v8::ArrayBufferAllocatorHandle>();
    Self(handle.and_then(|handle| handle.reserve(0)).map(Into::into))
  }

  /// Counts `len` more bytes, or refuses them as the allocator refuses an
  /// `ArrayBuffer`.
  fn add(&self, len: usize) -> Result<()> {
    let Some(reservation) = &self.0 else {
      return Ok(());
    };
    let mut reservation = reservation.borrow_mut();
    let counted = reservation
      .len()
      .checked_add(len)
      .is_some_and(|total| reservation.grow_to(total));
    if counted {
      Ok(())
    } else {
      Err(Error::ArrayBufferAllocationFailed)
    }
  }
}

/// How many times its size each element of a sequence counts. A vector that
/// grows by doubling holds its old block and the new one, twice as large,
/// while it moves its elements: three times the elements it held.
const SEQUENCE_GROWTH: usize = 3;

/// How many elements the first one of a sequence counts for: a vector first
/// reserves room for 8 elements of one byte, or 4 larger ones.
const SEQUENCE_FIRST: usize = 8;

/// How many times its key, its value and `MAP_ENTRY_OVERHEAD` bytes each entry
/// of a map counts. A hash table that grows by doubling holds its old table and
/// the new one while it moves its entries, with up to 8/7 of a slot per entry
/// and a control byte per slot. An `IndexMap` adds a hash per entry and an
/// index per slot, and keeps the vector of its entries as large as its table.
const MAP_GROWTH: usize = 4;
const MAP_ENTRY_OVERHEAD: usize = 24;

/// Counts `len` bytes when the conversion is counted.
fn charge(charge: Option<&Charge>, len: usize) -> Result<()> {
  charge.map_or(Ok(()), |charge| charge.add(len))
}

impl<'b, 's, 'i> Deserializer<'b, 's, 'i> {
  pub fn new(
    scope: &'b mut v8::PinScope<'s, 'i>,
    input: v8::Local<'s, v8::Value>,
    key_cache: Option<&'b mut KeyCache>,
  ) -> Self {
    Deserializer {
      input,
      scope,
      _key_cache: key_cache,
      depth: 0,
      charge: None,
    }
  }

  fn nested(
    scope: &'b mut v8::PinScope<'s, 'i>,
    input: v8::Local<'s, v8::Value>,
    depth: u32,
    charge: Option<&'b Charge>,
  ) -> Self {
    Deserializer {
      input,
      scope,
      _key_cache: None,
      depth,
      charge,
    }
  }

  fn charge(&self, len: usize) -> Result<()> {
    charge(self.charge, len)
  }

  /// Counts the copy a magic type makes of `input` when it is a string, with
  /// its length in bytes from `len`.
  fn charge_string(
    &mut self,
    len: impl FnOnce(v8::Local<v8::String>, &mut v8::PinScope) -> usize,
  ) -> Result<()> {
    if self.charge.is_none() {
      return Ok(());
    }
    match v8::Local::<v8::String>::try_from(self.input) {
      Ok(string) => {
        let len = len(string, self.scope);
        self.charge(len)
      }
      Err(_) => Ok(()),
    }
  }

  /// The depth of the values inside the container `input`.
  fn enter(&self) -> Result<u32> {
    if self.depth >= MAX_DEPTH {
      return Err(Error::TooDeep(MAX_DEPTH));
    }
    Ok(self.depth + 1)
  }
}

// from_v8 deserializes a v8::Value into a Deserializable / rust struct
pub fn from_v8<'de, 'b, 's, 'i, T>(
  scope: &'b mut v8::PinScope<'s, 'i>,
  input: v8::Local<'s, v8::Value>,
) -> Result<T>
where
  T: Deserialize<'de>,
{
  let charge = Charge::new(scope);
  let mut deserializer = Deserializer::new(scope, input, None);
  deserializer.charge = Some(&charge);
  let t = T::deserialize(&mut deserializer)?;
  Ok(t)
}

// like from_v8 except accepts a KeyCache to optimize struct key decoding
pub fn from_v8_cached<'de, 'b, 's, 'i, T>(
  scope: &'b mut v8::PinScope<'s, 'i>,
  input: v8::Local<'s, v8::Value>,
  key_cache: &mut KeyCache,
) -> Result<T>
where
  T: Deserialize<'de>,
{
  let charge = Charge::new(scope);
  let mut deserializer = Deserializer::new(scope, input, Some(key_cache));
  deserializer.charge = Some(&charge);
  let t = T::deserialize(&mut deserializer)?;
  Ok(t)
}

macro_rules! deserialize_signed {
  ($dmethod:ident, $vmethod:ident, $t:tt) => {
    fn $dmethod<V>(self, visitor: V) -> Result<V::Value>
    where
      V: Visitor<'de>,
    {
      visitor.$vmethod(
        if let Ok(x) = v8::Local::<v8::Number>::try_from(self.input) {
          x.value() as $t
        } else if let Ok(x) = v8::Local::<v8::BigInt>::try_from(self.input) {
          x.i64_value().0 as $t
        } else {
          return Err(Error::ExpectedInteger(self.input.type_repr()));
        },
      )
    }
  };
}

macro_rules! deserialize_unsigned {
  ($dmethod:ident, $vmethod:ident, $t:tt) => {
    fn $dmethod<V>(self, visitor: V) -> Result<V::Value>
    where
      V: Visitor<'de>,
    {
      visitor.$vmethod(
        if let Ok(x) = v8::Local::<v8::Number>::try_from(self.input) {
          x.value() as $t
        } else if let Ok(x) = v8::Local::<v8::BigInt>::try_from(self.input) {
          x.u64_value().0 as $t
        } else {
          return Err(Error::ExpectedInteger(self.input.type_repr()));
        },
      )
    }
  };
}

impl<'de> de::Deserializer<'de> for &'_ mut Deserializer<'_, '_, '_> {
  type Error = Error;

  fn deserialize_any<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    match ValueType::from_v8(self.input) {
      ValueType::Null => self.deserialize_unit(visitor),
      ValueType::Bool => self.deserialize_bool(visitor),
      // Handle floats & ints separately to work with loosely-typed serde_json
      ValueType::Number => {
        if self.input.is_uint32() {
          self.deserialize_u32(visitor)
        } else if self.input.is_int32() {
          self.deserialize_i32(visitor)
        } else {
          self.deserialize_f64(visitor)
        }
      }
      ValueType::BigInt | ValueType::Unsupported => Err(Error::UnsupportedType),
      ValueType::String => self.deserialize_string(visitor),
      ValueType::Array => self.deserialize_seq(visitor),
      ValueType::Object => self.deserialize_map(visitor),
      // Map to Vec<u8> when deserialized via deserialize_any
      // e.g: for untagged enums or StringOrBuffer
      ValueType::ArrayBufferView | ValueType::ArrayBuffer => {
        let zb =
          magic::v8slice::V8Slice::from_v8(&mut *self.scope, self.input)?;
        self.charge(zb.len())?;
        visitor.visit_byte_buf(Vec::from(&*zb))
      }
    }
  }

  fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    // Relaxed typechecking, will map all non-true vals to false
    visitor.visit_bool(self.input.is_true())
  }

  // signed
  deserialize_signed!(deserialize_i8, visit_i8, i8);
  deserialize_signed!(deserialize_i16, visit_i16, i16);
  deserialize_signed!(deserialize_i32, visit_i32, i32);
  deserialize_signed!(deserialize_i64, visit_i64, i64);
  // unsigned
  deserialize_unsigned!(deserialize_u8, visit_u8, u8);
  deserialize_unsigned!(deserialize_u16, visit_u16, u16);
  deserialize_unsigned!(deserialize_u32, visit_u32, u32);
  deserialize_unsigned!(deserialize_u64, visit_u64, u64);

  fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    self.deserialize_f64(visitor)
  }
  fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    visitor.visit_f64(
      if let Ok(x) = v8::Local::<v8::Number>::try_from(self.input) {
        x.value()
      } else if let Ok(x) = v8::Local::<v8::BigInt>::try_from(self.input) {
        bigint_to_f64(x)
      } else {
        return Err(Error::ExpectedNumber(self.input.type_repr()));
      },
    )
  }

  fn deserialize_char<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    self.deserialize_str(visitor)
  }

  fn deserialize_str<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    self.deserialize_string(visitor)
  }

  fn deserialize_string<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    if self.input.is_string() || self.input.is_string_object() {
      // A String object's stringifier is user code and can throw.
      let Some(v8_string) = self.input.to_string(self.scope) else {
        return Err(threw("string conversion"));
      };
      let string = to_utf8_counted(v8_string, self.scope, self.charge)?;
      visitor.visit_string(string)
    } else {
      Err(Error::ExpectedString(self.input.type_repr()))
    }
  }

  fn deserialize_option<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    if self.input.is_null_or_undefined() {
      visitor.visit_none()
    } else {
      visitor.visit_some(self)
    }
  }

  fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    visitor.visit_unit()
  }

  fn deserialize_unit_struct<V>(
    self,
    _name: &'static str,
    visitor: V,
  ) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    self.deserialize_unit(visitor)
  }

  // As is done here, serializers are encouraged to treat newtype structs as
  // insignificant wrappers around the data they contain. That means not
  // parsing anything other than the contained value.
  fn deserialize_newtype_struct<V>(
    self,
    _name: &'static str,
    visitor: V,
  ) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    visitor.visit_newtype_struct(self)
  }

  fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    let arr = v8::Local::<v8::Array>::try_from(self.input)
      .map_err(|_| Error::ExpectedArray(self.input.type_repr()))?;
    let depth = self.enter()?;
    visitor.visit_seq(SeqAccess::new(
      arr.into(),
      self.scope,
      0..arr.length(),
      Elements::Own,
      Holder::Growing,
      depth,
      self.charge,
    ))
  }

  // Like deserialize_seq except it prefers tuple's length over input array's length
  fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    let obj = v8::Local::<v8::Object>::try_from(self.input)
      .map_err(|_| Error::ExpectedObject(self.input.type_repr()))?;
    let elements = if let Ok(array) = v8::Local::<v8::Array>::try_from(obj) {
      // If the obj is an array fail if it's length differs from the tuple length
      let array_len = array.length() as usize;
      if array_len != len {
        return Err(Error::LengthMismatch(array_len, len));
      }
      Elements::Own
    } else {
      Elements::Any
    };
    let depth = self.enter()?;
    visitor.visit_seq(SeqAccess::new(
      obj,
      self.scope,
      0..len as u32,
      elements,
      Holder::Inline,
      depth,
      self.charge,
    ))
  }

  // Tuple structs look just like sequences in JSON.
  fn deserialize_tuple_struct<V>(
    self,
    _name: &'static str,
    len: usize,
    visitor: V,
  ) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    self.deserialize_tuple(len, visitor)
  }

  fn deserialize_map<V>(self, visitor: V) -> Result<V::Value>
  where
    V: de::Visitor<'de>,
  {
    // Assume object, then get_own_property_names
    let obj = v8::Local::<v8::Object>::try_from(self.input)
      .map_err(|_| Error::ExpectedObject(self.input.type_repr()))?;
    let depth = self.enter()?;

    if let Ok(map) = v8::Local::<v8::Map>::try_from(self.input) {
      let pairs_array = map.as_array(self.scope);
      let map = MapPairsAccess {
        pos: 0,
        len: pairs_array.length(),
        obj: pairs_array,
        scope: self.scope,
        depth,
        charge: self.charge,
      };
      visitor.visit_map(map)
    } else {
      visitor.visit_map(MapObjectAccess::new(
        obj,
        self.scope,
        depth,
        self.charge,
      )?)
    }
  }

  fn deserialize_struct<V>(
    self,
    name: &'static str,
    fields: &'static [&'static str],
    visitor: V,
  ) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    match name {
      JsBuffer::MAGIC_NAME => {
        visit_magic(visitor, JsBuffer::from_v8(self.scope, self.input)?)
      }
      DetachedBuffer::MAGIC_NAME => {
        visit_magic(visitor, DetachedBuffer::from_v8(self.scope, self.input)?)
      }
      ByteString::MAGIC_NAME => {
        self.charge_string(|string, _| string.length())?;
        visit_magic(visitor, ByteString::from_v8(self.scope, self.input)?)
      }
      U16String::MAGIC_NAME => {
        self.charge_string(|string, _| string.length() * 2)?;
        visit_magic(visitor, U16String::from_v8(self.scope, self.input)?)
      }
      StringOrBuffer::MAGIC_NAME => {
        self.charge_string(|string, scope| string.utf8_length(scope))?;
        visit_magic(visitor, StringOrBuffer::from_v8(self.scope, self.input)?)
      }
      BigInt::MAGIC_NAME => {
        visit_magic(visitor, BigInt::from_v8(self.scope, self.input)?)
      }
      magic::GlobalValue::MAGIC_NAME => visit_magic(
        visitor,
        magic::GlobalValue::from_v8(self.scope, self.input)?,
      ),
      magic::Value::MAGIC_NAME => {
        visit_magic(visitor, magic::Value::from_v8(self.scope, self.input)?)
      }
      AnyValue::MAGIC_NAME => {
        self.charge_string(|string, scope| string.utf8_length(scope))?;
        visit_magic(visitor, AnyValue::from_v8(self.scope, self.input)?)
      }
      _ => {
        // Regular struct
        let obj = v8::Local::<v8::Object>::try_from(self.input)
          .map_err(|_| Error::ExpectedObject(self.input.type_repr()))?;
        let depth = self.enter()?;

        // Fields names are a hint and must be inferred when not provided
        if fields.is_empty() {
          visitor.visit_map(MapObjectAccess::new(
            obj,
            self.scope,
            depth,
            self.charge,
          )?)
        } else {
          visitor.visit_map(StructAccess {
            obj,
            scope: self.scope,
            keys: fields.iter(),
            next_value: None,
            depth,
            charge: self.charge,
          })
        }
      }
    }
  }

  /// To be compatible with `serde-json`, we expect enums to be:
  /// - `"Variant"`: strings for unit variants, i.e: Enum::Variant
  /// - `{ Variant: payload }`: single K/V pairs, converted to `Enum::Variant { payload }`
  fn deserialize_enum<V>(
    self,
    _name: &str,
    _variants: &'static [&'static str],
    visitor: V,
  ) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    let depth = self.enter()?;
    // Unit variant
    if self.input.is_string() || self.input.is_string_object() {
      let payload = v8::undefined(self.scope).into();
      visitor.visit_enum(EnumAccess {
        scope: self.scope,
        tag: self.input,
        payload,
        depth,
        charge: self.charge,
      })
    }
    // Struct or tuple variant
    else if let Ok(obj) = v8::Local::<v8::Object>::try_from(self.input) {
      // Unpack single-key
      let tag = {
        let prop_names =
          obj.get_own_property_names(self.scope, Default::default());
        let prop_names = prop_names
          .ok_or_else(|| Error::ExpectedEnum(self.input.type_repr()))?;
        let prop_names_len = prop_names.length();
        if prop_names_len != 1 {
          return Err(Error::LengthMismatch(prop_names_len as usize, 1));
        }
        get_index(self.scope, prop_names.into(), 0)?
      };

      let payload = obj
        .get(self.scope, tag)
        .ok_or_else(|| threw("reading the enum payload"))?;
      visitor.visit_enum(EnumAccess {
        scope: self.scope,
        tag,
        payload,
        depth,
        charge: self.charge,
      })
    } else {
      Err(Error::ExpectedEnum(self.input.type_repr()))
    }
  }

  // An identifier in Serde is the type that identifies a field of a struct or
  // the variant of an enum. In JSON, struct fields and enum variants are
  // represented as strings. In other formats they may be represented as
  // numeric indices.
  fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    self.deserialize_str(visitor)
  }

  fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    visitor.visit_none()
  }

  fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    let zb = magic::buffer::JsBuffer::from_v8(self.scope, self.input)?;
    self.charge(zb.len())?;
    visitor.visit_bytes(&zb)
  }

  fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value>
  where
    V: Visitor<'de>,
  {
    let zb = magic::buffer::JsBuffer::from_v8(self.scope, self.input)?;
    self.charge(zb.len())?;
    visitor.visit_byte_buf(Vec::from(&*zb))
  }
}

struct MapObjectAccess<'a, 's, 'i> {
  obj: v8::Local<'a, v8::Object>,
  keys: SeqAccess<'a, 's, 'i>,
  next_value: Option<v8::Local<'s, v8::Value>>,
  charge: Option<&'a Charge>,
}

impl<'a, 's, 'i> MapObjectAccess<'a, 's, 'i> {
  /// A proxy's `ownKeys` trap is code that can throw.
  pub fn new(
    obj: v8::Local<'a, v8::Object>,
    scope: &'a mut v8::PinScope<'s, 'i>,
    depth: u32,
    charge: Option<&'a Charge>,
  ) -> Result<Self> {
    let keys = obj
      .get_own_property_names(
        scope,
        v8::GetPropertyNamesArgsBuilder::new()
          .key_conversion(v8::KeyConversionMode::ConvertToString)
          .build(),
      )
      .ok_or_else(|| threw("listing the keys of an object"))?;
    Ok(Self {
      obj,
      // V8 builds the key list, with no holes and no code of the caller. Its
      // reads allocate nothing, so they count nothing.
      keys: SeqAccess::new(
        keys.into(),
        scope,
        0..keys.length(),
        Elements::Any,
        Holder::Inline,
        depth,
        None,
      ),
      next_value: None,
      charge,
    })
  }
}

impl<'de> de::MapAccess<'de> for MapObjectAccess<'_, '_, '_> {
  type Error = Error;

  fn next_key_seed<K: de::DeserializeSeed<'de>>(
    &mut self,
    seed: K,
  ) -> Result<Option<K::Value>> {
    while let Some(key) = self.keys.next_element::<magic::Value>()? {
      let v8_val = self
        .obj
        .get(self.keys.scope, key.v8_value)
        .ok_or_else(|| threw("reading a property"))?;
      if v8_val.is_undefined() {
        // Historically keys/value pairs with undefined values are not added to the output
        continue;
      }
      self.next_value = Some(v8_val);
      charge(self.charge, map_key_len::<K::Value>())?;
      let mut deserializer = Deserializer::nested(
        self.keys.scope,
        key.v8_value,
        self.keys.depth,
        self.charge,
      );
      return seed.deserialize(&mut deserializer).map(Some);
    }
    Ok(None)
  }

  fn next_value_seed<V: de::DeserializeSeed<'de>>(
    &mut self,
    seed: V,
  ) -> Result<V::Value> {
    let v8_val = self
      .next_value
      .take()
      .expect("Call next_key_seed before next_value_seed");
    charge(self.charge, map_value_len::<V::Value>())?;
    let mut deserializer = Deserializer::nested(
      self.keys.scope,
      v8_val,
      self.keys.depth,
      self.charge,
    );
    seed.deserialize(&mut deserializer)
  }

  fn size_hint(&self) -> Option<usize> {
    // A visitor that preallocates from a hint would allocate before any entry
    // is counted.
    None
  }
}

struct MapPairsAccess<'a, 's, 'i> {
  obj: v8::Local<'a, v8::Array>,
  pos: u32,
  len: u32,
  scope: &'a mut v8::PinScope<'s, 'i>,
  depth: u32,
  charge: Option<&'a Charge>,
}

impl<'de> de::MapAccess<'de> for MapPairsAccess<'_, '_, '_> {
  type Error = Error;

  fn next_key_seed<K: de::DeserializeSeed<'de>>(
    &mut self,
    seed: K,
  ) -> Result<Option<K::Value>> {
    if self.pos < self.len {
      let v8_key = get_index(self.scope, self.obj.into(), self.pos)?;
      self.pos += 1;
      charge(self.charge, map_key_len::<K::Value>())?;
      let mut deserializer =
        Deserializer::nested(self.scope, v8_key, self.depth, self.charge);
      let k = seed.deserialize(&mut deserializer)?;
      Ok(Some(k))
    } else {
      Ok(None)
    }
  }

  fn next_value_seed<V: de::DeserializeSeed<'de>>(
    &mut self,
    seed: V,
  ) -> Result<V::Value> {
    debug_assert!(self.pos < self.len);
    let v8_val = get_index(self.scope, self.obj.into(), self.pos)?;
    self.pos += 1;
    charge(self.charge, map_value_len::<V::Value>())?;
    let mut deserializer =
      Deserializer::nested(self.scope, v8_val, self.depth, self.charge);
    seed.deserialize(&mut deserializer)
  }

  fn size_hint(&self) -> Option<usize> {
    // A visitor that preallocates from a hint would allocate before any entry
    // is counted.
    None
  }
}

/// What the key of a map entry counts: its part of `MAP_GROWTH` times the
/// entry and its overhead.
fn map_key_len<K>() -> usize {
  (std::mem::size_of::<K>() + MAP_ENTRY_OVERHEAD).saturating_mul(MAP_GROWTH)
}

/// What the value of a map entry counts: its part of `MAP_GROWTH` times the
/// entry.
fn map_value_len<V>() -> usize {
  std::mem::size_of::<V>().saturating_mul(MAP_GROWTH)
}

struct StructAccess<'a, 's, 'i> {
  obj: v8::Local<'a, v8::Object>,
  scope: &'a mut v8::PinScope<'s, 'i>,
  keys: std::slice::Iter<'static, &'static str>,
  next_value: Option<v8::Local<'s, v8::Value>>,
  depth: u32,
  charge: Option<&'a Charge>,
}

impl<'de> de::MapAccess<'de> for StructAccess<'_, '_, '_> {
  type Error = Error;

  fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>>
  where
    K: de::DeserializeSeed<'de>,
  {
    for field in self.keys.by_ref() {
      let key = v8_struct_key(self.scope, field).into();
      let Some(val) = self.obj.get(self.scope, key) else {
        return Err(threw(&format!("reading property '{field}'")));
      };
      if val.is_undefined() {
        // Historically keys/value pairs with undefined values are not added to the output
        continue;
      }
      self.next_value = Some(val);
      let mut deserializer =
        Deserializer::nested(self.scope, key, self.depth, self.charge);
      return seed.deserialize(&mut deserializer).map(Some);
    }
    Ok(None)
  }

  fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value>
  where
    V: de::DeserializeSeed<'de>,
  {
    let val = self
      .next_value
      .take()
      .expect("Call next_key_seed before next_value_seed");
    let mut deserializer =
      Deserializer::nested(self.scope, val, self.depth, self.charge);
    seed.deserialize(&mut deserializer)
  }
}

/// Which indexes of a sequence are read.
#[derive(Clone, Copy)]
enum Elements {
  /// Every index, through the prototype chain, for an object read as a tuple.
  Any,
  /// Only the array's own elements. A hole reads as `undefined`, as it does
  /// with an untouched prototype, so a prototype that answers every index
  /// cannot make a sparse array of 2^32 - 1 holes a sequence of values.
  Own,
}

/// Where the visitor of a sequence holds its elements.
#[derive(Clone, Copy)]
enum Holder {
  /// A collection that grows as elements arrive: a vector of a sequence.
  Growing,
  /// The value itself, sized by the length the visitor asked for: a tuple.
  Inline,
}

struct SeqAccess<'a, 's, 'i> {
  obj: v8::Local<'a, v8::Object>,
  scope: &'a mut v8::PinScope<'s, 'i>,
  range: std::ops::Range<u32>,
  elements: Elements,
  holder: Holder,
  depth: u32,
  charge: Option<&'a Charge>,
}

impl<'a, 's, 'i> SeqAccess<'a, 's, 'i> {
  pub fn new(
    obj: v8::Local<'a, v8::Object>,
    scope: &'a mut v8::PinScope<'s, 'i>,
    range: std::ops::Range<u32>,
    elements: Elements,
    holder: Holder,
    depth: u32,
    charge: Option<&'a Charge>,
  ) -> Self {
    Self {
      obj,
      scope,
      range,
      elements,
      holder,
      depth,
      charge,
    }
  }
}

impl<'de> de::SeqAccess<'de> for SeqAccess<'_, '_, '_> {
  type Error = Error;

  fn next_element_seed<T: de::DeserializeSeed<'de>>(
    &mut self,
    seed: T,
  ) -> Result<Option<T::Value>> {
    if let Some(pos) = self.range.next() {
      let counted_elements = match self.holder {
        Holder::Growing if pos == 0 => SEQUENCE_FIRST,
        Holder::Growing => SEQUENCE_GROWTH,
        Holder::Inline => 1,
      };
      charge(
        self.charge,
        std::mem::size_of::<T::Value>().saturating_mul(counted_elements),
      )?;
      let val = match self.elements {
        Elements::Own if !has_own_index(self.scope, self.obj, pos)? => {
          v8::undefined(self.scope).into()
        }
        _ => get_index(self.scope, self.obj, pos)?,
      };
      let mut deserializer =
        Deserializer::nested(self.scope, val, self.depth, self.charge);
      seed.deserialize(&mut deserializer).map(Some)
    } else {
      Ok(None)
    }
  }

  fn size_hint(&self) -> Option<usize> {
    // A visitor that preallocates from a hint would allocate before any
    // element is counted.
    None
  }
}

struct EnumAccess<'b, 's, 'i> {
  tag: v8::Local<'s, v8::Value>,
  payload: v8::Local<'s, v8::Value>,
  scope: &'b mut v8::PinScope<'s, 'i>,
  depth: u32,
  charge: Option<&'b Charge>,
}

impl<'de, 'b, 's, 'i> de::EnumAccess<'de> for EnumAccess<'b, 's, 'i> {
  type Error = Error;
  type Variant = VariantDeserializer<'b, 's, 'i>;

  fn variant_seed<V: de::DeserializeSeed<'de>>(
    self,
    seed: V,
  ) -> Result<(V::Value, Self::Variant)> {
    let seed = {
      let mut dtag =
        Deserializer::nested(self.scope, self.tag, self.depth, self.charge);
      seed.deserialize(&mut dtag)
    };
    let dpayload = VariantDeserializer::<'b, 's, 'i> {
      scope: self.scope,
      value: self.payload,
      depth: self.depth,
      charge: self.charge,
    };

    Ok((seed?, dpayload))
  }
}

struct VariantDeserializer<'b, 's, 'i> {
  value: v8::Local<'s, v8::Value>,
  scope: &'b mut v8::PinScope<'s, 'i>,
  depth: u32,
  charge: Option<&'b Charge>,
}

impl<'de> de::VariantAccess<'de> for VariantDeserializer<'_, '_, '_> {
  type Error = Error;

  fn unit_variant(self) -> Result<()> {
    let mut d =
      Deserializer::nested(self.scope, self.value, self.depth, self.charge);
    de::Deserialize::deserialize(&mut d)
  }

  fn newtype_variant_seed<T: de::DeserializeSeed<'de>>(
    self,
    seed: T,
  ) -> Result<T::Value> {
    let mut d =
      Deserializer::nested(self.scope, self.value, self.depth, self.charge);
    seed.deserialize(&mut d)
  }

  fn tuple_variant<V: de::Visitor<'de>>(
    self,
    len: usize,
    visitor: V,
  ) -> Result<V::Value> {
    let mut d =
      Deserializer::nested(self.scope, self.value, self.depth, self.charge);
    de::Deserializer::deserialize_tuple(&mut d, len, visitor)
  }

  fn struct_variant<V: de::Visitor<'de>>(
    self,
    fields: &'static [&'static str],
    visitor: V,
  ) -> Result<V::Value> {
    let mut d =
      Deserializer::nested(self.scope, self.value, self.depth, self.charge);
    de::Deserializer::deserialize_struct(&mut d, "", fields, visitor)
  }
}

/// The error of a read or conversion that returned nothing: code it ran threw,
/// or the execution is terminating. An op that converts its arguments throws
/// this error in place of the exception code threw. When the execution is
/// terminating it throws nothing, and the termination stays pending.
fn threw(what: &str) -> Error {
  Error::Message(format!("serde_v8 error: {what} threw an exception"))
}

/// `obj[index]`. A getter or a proxy trap is code that can throw.
fn get_index<'s>(
  scope: &mut v8::PinScope<'s, '_>,
  obj: v8::Local<'_, v8::Object>,
  index: u32,
) -> Result<v8::Local<'s, v8::Value>> {
  obj
    .get_index(scope, index)
    .ok_or_else(|| threw(&format!("reading index {index}")))
}

/// Whether `index` is an own element of the array `obj`. For an array this runs
/// no code of the caller.
fn has_own_index(
  scope: &mut v8::PinScope<'_, '_>,
  obj: v8::Local<'_, v8::Object>,
  index: u32,
) -> Result<bool> {
  v8::Integer::new_from_unsigned(scope, index)
    .to_string(scope)
    .and_then(|key| obj.has_own_property(scope, key.into()))
    .ok_or_else(|| threw(&format!("checking index {index}")))
}

fn bigint_to_f64(b: v8::Local<v8::BigInt>) -> f64 {
  // log2(f64::MAX) == log2(1.7976931348623157e+308) == 1024
  let mut words: [u64; 16] = [0; 16]; // 1024/64 => 16 64bit words
  let (neg, words) = b.to_words_array(&mut words);
  if b.word_count() > 16 {
    return match neg {
      true => f64::NEG_INFINITY,
      false => f64::INFINITY,
    };
  }
  let sign = if neg { -1.0 } else { 1.0 };
  let x: f64 = words
    .iter()
    .enumerate()
    .map(|(i, w)| (*w as f64) * 2.0f64.powi(64 * i as i32))
    .sum();
  sign * x
}

pub fn to_utf8(s: v8::Local<v8::String>, scope: &mut v8::PinScope) -> String {
  to_utf8_fast(s, scope).unwrap_or_else(|| to_utf8_slow(s, scope))
}

/// `to_utf8`, counting each buffer before it is allocated.
fn to_utf8_counted(
  s: v8::Local<v8::String>,
  scope: &mut v8::PinScope,
  counted: Option<&Charge>,
) -> Result<String> {
  charge(counted, fast_capacity(s))?;
  if let Some(string) = to_utf8_fast(s, scope) {
    return Ok(string);
  }
  charge(counted, s.utf8_length(scope))?;
  Ok(to_utf8_slow(s, scope))
}

/// What `to_utf8_fast` allocates: 20% over the length, to avoid reading the
/// string twice.
fn fast_capacity(s: v8::Local<v8::String>) -> usize {
  (s.length() as f64 * 1.2) as usize
}

fn to_utf8_fast(
  s: v8::Local<v8::String>,
  scope: &mut v8::PinScope,
) -> Option<String> {
  let str_chars = s.length();
  let mut buf = Vec::with_capacity(fast_capacity(s));

  let mut nchars = 0;
  let bytes_len = s.write_utf8_uninit_v2(
    scope,
    buf.spare_capacity_mut(),
    v8::WriteFlags::kReplaceInvalidUtf8,
    Some(&mut nchars),
  );

  if nchars < str_chars {
    return None;
  }

  // SAFETY: write_utf8_uninit guarantees `bytes_len` bytes are initialized & valid utf8
  unsafe {
    buf.set_len(bytes_len);
    Some(String::from_utf8_unchecked(buf))
  }
}

fn to_utf8_slow(s: v8::Local<v8::String>, scope: &mut v8::PinScope) -> String {
  let capacity = s.utf8_length(scope);
  let mut buf = Vec::with_capacity(capacity);

  s.write_utf8_uninit_v2(
    scope,
    buf.spare_capacity_mut(),
    v8::WriteFlags::kReplaceInvalidUtf8,
    None,
  );

  // SAFETY: write_utf8_uninit guarantees `bytes_len` bytes are initialized & valid utf8
  unsafe {
    buf.set_len(capacity);
    String::from_utf8_unchecked(buf)
  }
}
