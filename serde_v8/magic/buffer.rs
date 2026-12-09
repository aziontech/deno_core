// Copyright 2018-2025 the Deno authors. MIT license.

use std::cell::RefCell;
use std::fmt::Debug;
use std::ops::Deref;
use std::ops::DerefMut;

use super::transl8::FromV8;
use super::transl8::ToV8;
use super::v8slice::V8Slice;
use crate::magic::transl8::impl_magic;

pub struct JsBuffer(V8Slice<u8>);

impl_magic!(JsBuffer);

impl JsBuffer {
  pub fn from_parts(slice: V8Slice<u8>) -> Self {
    Self(slice)
  }

  /// Returns the buffer to its parts.
  pub fn into_parts(self) -> V8Slice<u8> {
    self.0
  }
}

impl Debug for JsBuffer {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_list().entries(self.0.as_ref().iter()).finish()
  }
}

impl Clone for JsBuffer {
  fn clone(&self) -> Self {
    Self(self.0.clone())
  }
}

impl AsRef<[u8]> for JsBuffer {
  fn as_ref(&self) -> &[u8] {
    &self.0
  }
}

impl AsMut<[u8]> for JsBuffer {
  fn as_mut(&mut self) -> &mut [u8] {
    &mut self.0
  }
}

impl Deref for JsBuffer {
  type Target = [u8];
  fn deref(&self) -> &[u8] {
    &self.0
  }
}

impl DerefMut for JsBuffer {
  fn deref_mut(&mut self) -> &mut [u8] {
    &mut self.0
  }
}

impl FromV8 for JsBuffer {
  fn from_v8<'scope, 'i>(
    scope: &mut v8::PinScope<'scope, 'i>,
    value: v8::Local<'scope, v8::Value>,
  ) -> Result<Self, crate::Error> {
    Ok(Self(V8Slice::from_v8(scope, value)?))
  }
}

impl From<V8Slice<u8>> for JsBuffer {
  fn from(value: V8Slice<u8>) -> Self {
    JsBuffer(value)
  }
}

// NOTE(bartlomieju): we use Option here, because `to_v8()` uses `&mut self`
// instead of `self` which is dictated by the `serde` API.
#[derive(Debug)]
pub struct ToJsBuffer(RefCell<Option<Box<[u8]>>>);

impl_magic!(ToJsBuffer);

impl ToJsBuffer {
  pub fn empty() -> Self {
    ToJsBuffer(Some(vec![0_u8; 0].into_boxed_slice()).into())
  }
}

impl From<Box<[u8]>> for ToJsBuffer {
  fn from(buf: Box<[u8]>) -> Self {
    ToJsBuffer(Some(buf).into())
  }
}

impl From<Vec<u8>> for ToJsBuffer {
  fn from(vec: Vec<u8>) -> Self {
    vec.into_boxed_slice().into()
  }
}

impl ToV8 for ToJsBuffer {
  fn to_v8<'scope, 'i>(
    &self,
    scope: &mut v8::PinScope<'scope, 'i>,
  ) -> Result<v8::Local<'scope, v8::Value>, crate::Error> {
    let mut buf: Box<[u8]> =
      self.0.borrow_mut().take().expect("RustToV8Buf was empty");

    let buf_len: usize = buf.len();
    let ab = if buf.is_empty() {
      v8::ArrayBuffer::new(scope, 0)
    } else {
      let reservation = reserve_for_js(scope, buf_len)?;
      let data = buf.as_mut_ptr() as *mut std::ffi::c_void;
      // SAFETY: `data` points to the `buf_len` bytes of `buf`, which stay in
      // place on the heap while the store owns `buf`.
      let backing_store =
        unsafe { backing_store_from_owner(buf, data, buf_len, reservation) };
      v8::ArrayBuffer::with_backing_store(scope, &backing_store.make_shared())
    };
    Ok(
      v8::Uint8Array::new(scope, ab, 0, buf_len)
        .expect("Failed to create Uint8Array")
        .into(),
    )
  }
}

/// Counts `len` bytes that Rust already holds and hands to JS against the
/// embedder's limit, through the `v8::ArrayBufferAllocatorHandle` the embedder
/// stored in the isolate, as the isolate's `ArrayBuffer` allocator counts an
/// `ArrayBuffer` the code makes. Fails when the allocator refuses them. An
/// isolate without the handle counts nothing and returns `None`.
pub fn reserve_for_js(
  isolate: &mut v8::Isolate,
  len: usize,
) -> Result<Option<v8::AllocatorReservation>, crate::Error> {
  match isolate.get_slot::<v8::ArrayBufferAllocatorHandle>() {
    Some(allocator) => allocator
      .reserve(len)
      .map(Some)
      .ok_or(crate::Error::ArrayBufferAllocationFailed),
    None => Ok(None),
  }
}

/// Returns a backing store over `len` bytes at `data`, which `owner` holds,
/// without a copy. The store keeps `owner` and `reservation`, from
/// `reserve_for_js`, and drops both when V8 frees it, on any thread.
///
/// # Safety
///
/// `data` points to `len` initialized bytes that `owner` owns, which stay
/// valid and in place until `owner` is dropped and which nothing but the store
/// reads or writes meanwhile.
pub unsafe fn backing_store_from_owner<O: Send + 'static>(
  owner: O,
  data: *mut std::ffi::c_void,
  len: usize,
  reservation: Option<v8::AllocatorReservation>,
) -> v8::UniqueRef<v8::BackingStore> {
  if let Some(reservation) = reservation {
    // SAFETY: the caller guarantees `data` and `len`.
    return unsafe { reservation.into_backing_store(owner, data, len) };
  }

  unsafe extern "C" fn drop_owner<O>(
    _data: *mut std::ffi::c_void,
    _len: usize,
    owner: *mut std::ffi::c_void,
  ) {
    // SAFETY: `owner` is the box `backing_store_from_owner` gave the store.
    drop(unsafe { Box::from_raw(owner as *mut O) });
  }

  let owner = Box::into_raw(Box::new(owner));
  // SAFETY: the caller guarantees `data` and `len`, and `drop_owner` drops
  // `owner` once, when V8 frees the store.
  unsafe {
    v8::ArrayBuffer::new_backing_store_from_ptr(
      data,
      len,
      drop_owner::<O>,
      owner as *mut std::ffi::c_void,
    )
  }
}

/// Returns the backing store of an `ArrayBuffer` that Rust hands to JS, with
/// `len` bytes that `fill` writes, for bytes Rust does not hold yet. The bytes come from the isolate's
/// `ArrayBuffer` allocator, through the `v8::ArrayBufferAllocatorHandle` the
/// embedder stored in the isolate, so that they count against the embedder's
/// limit as an `ArrayBuffer` the code makes does. Fails when the allocator
/// refuses them. An isolate without the handle allocates through V8.
pub fn backing_store_for_js(
  isolate: &mut v8::Isolate,
  len: usize,
  fill: impl FnOnce(&v8::Isolate, &mut [u8]),
) -> Result<v8::SharedRef<v8::BackingStore>, crate::Error> {
  let backing_store = match isolate.get_slot::<v8::ArrayBufferAllocatorHandle>()
  {
    Some(allocator) => allocator
      .new_backing_store(len, |bytes| fill(isolate, bytes))
      .ok_or(crate::Error::ArrayBufferAllocationFailed)?,
    None => {
      let backing_store = v8::ArrayBuffer::new_backing_store(isolate, len);
      if let Some(data) = backing_store.data() {
        // SAFETY: the store holds `len` bytes that nothing else references.
        fill(isolate, unsafe {
          std::slice::from_raw_parts_mut(data.as_ptr() as *mut u8, len)
        });
      }
      backing_store
    }
  };
  Ok(backing_store.make_shared())
}
