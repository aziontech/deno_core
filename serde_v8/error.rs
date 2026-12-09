// Copyright 2018-2025 the Deno authors. MIT license.

use std::borrow::Cow;
use std::fmt::Display;

use serde::de::Expected;
use serde::de::Unexpected;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error, deno_error::JsError)]
#[class(type)]
#[non_exhaustive]
pub enum Error {
  #[error("{0}")]
  Message(String),

  #[error("serde_v8 error: invalid type; expected: boolean, got: {0}")]
  ExpectedBoolean(&'static str),

  #[error("serde_v8 error: invalid type; expected: integer, got: {0}")]
  ExpectedInteger(&'static str),

  #[error("serde_v8 error: invalid type; expected: number, got: {0}")]
  ExpectedNumber(&'static str),

  #[error("serde_v8 error: invalid type; expected: string, got: {0}")]
  ExpectedString(&'static str),

  #[error("serde_v8 error: invalid type; expected: array, got: {0}")]
  ExpectedArray(&'static str),

  #[error("serde_v8 error: invalid type; expected: map, got: {0}")]
  ExpectedMap(&'static str),

  #[error("serde_v8 error: invalid type; expected: enum, got: {0}")]
  ExpectedEnum(&'static str),

  #[error("serde_v8 error: invalid type; expected: object, got: {0}")]
  ExpectedObject(&'static str),

  #[error("serde_v8 error: invalid type; expected: buffer, got: {0}")]
  ExpectedBuffer(&'static str),

  #[error("serde_v8 error: invalid type; expected: detachable, got: {0}")]
  ExpectedDetachable(&'static str),

  #[error("serde_v8 error: invalid type; expected: external, got: {0}")]
  ExpectedExternal(&'static str),

  #[error("serde_v8 error: invalid type; expected: bigint, got: {0}")]
  ExpectedBigInt(&'static str),

  #[error("serde_v8 error: invalid type, expected: utf8")]
  ExpectedUtf8,
  #[error("serde_v8 error: invalid type, expected: latin1")]
  ExpectedLatin1,

  #[error("serde_v8 error: unsupported type")]
  UnsupportedType,

  #[error("serde_v8 error: length mismatch, got: {0}, expected: {1}")]
  LengthMismatch(usize, usize),

  #[error("serde_v8 error: the value nests deeper than {0} levels")]
  TooDeep(u32),

  #[error("serde_v8 error: can't create slice from resizable ArrayBuffer")]
  ResizableBackingStoreNotSupported,

  /// The isolate's `ArrayBuffer` allocator refused the bytes, with V8's text
  /// for an `ArrayBuffer` it could not allocate.
  #[class(range)]
  #[error("Array buffer allocation failed")]
  ArrayBufferAllocationFailed,

  #[error("{0}")]
  Custom(Box<dyn std::error::Error + Send + Sync + 'static>),
}

impl serde::ser::Error for Error {
  fn custom<T: Display>(msg: T) -> Self {
    Error::Message(msg.to_string())
  }
}

/// The texts serde builds with a value of the caller in them carry that value
/// through `quoted`.
impl serde::de::Error for Error {
  fn custom<T: Display>(msg: T) -> Self {
    Error::Message(msg.to_string())
  }

  fn invalid_type(unexp: Unexpected, exp: &dyn Expected) -> Self {
    with_quoted(unexp, |unexp| Text::invalid_type(unexp, exp))
  }

  fn invalid_value(unexp: Unexpected, exp: &dyn Expected) -> Self {
    with_quoted(unexp, |unexp| Text::invalid_value(unexp, exp))
  }

  fn unknown_variant(variant: &str, expected: &'static [&'static str]) -> Self {
    Error::Message(Text::unknown_variant(&quoted(variant), expected).0)
  }

  fn unknown_field(field: &str, expected: &'static [&'static str]) -> Self {
    Error::Message(Text::unknown_field(&quoted(field), expected).0)
  }
}

/// How many bytes of a value of the caller the text of an error carries.
const QUOTED_BYTES: usize = 64;

/// `value` whole when it has `QUOTED_BYTES` bytes or less. A longer one is cut
/// after its last character that ends within `QUOTED_BYTES` bytes and marked
/// with its length, so the text of an error never grows with a value of the
/// caller.
fn quoted(value: &str) -> Cow<'_, str> {
  if value.len() <= QUOTED_BYTES {
    return Cow::Borrowed(value);
  }
  let mut end = QUOTED_BYTES;
  while !value.is_char_boundary(end) {
    end -= 1;
  }
  Cow::Owned(format!("{}... ({} bytes)", &value[..end], value.len()))
}

/// The error `build` makes of `unexp`, its string quoted.
fn with_quoted(
  unexp: Unexpected,
  build: impl FnOnce(Unexpected) -> Text,
) -> Error {
  let text = match unexp {
    Unexpected::Str(value) => build(Unexpected::Str(&quoted(value))),
    Unexpected::Other(value) => build(Unexpected::Other(&quoted(value))),
    unexp => build(unexp),
  };
  Error::Message(text.0)
}

/// The text of an error in serde's own words.
#[derive(Debug)]
struct Text(String);

impl Display for Text {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.0)
  }
}

impl std::error::Error for Text {}

impl serde::de::Error for Text {
  fn custom<T: Display>(msg: T) -> Self {
    Text(msg.to_string())
  }
}
