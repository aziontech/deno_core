// Copyright 2018-2025 the Deno authors. MIT license.

/// Bytes that Rust gathers to hand to JS, such as a body read whole or the
/// output of a decoder, counted against the embedder's limit before they are
/// allocated, through the `v8::ArrayBufferAllocatorHandle` the embedder stored
/// in the isolate. The count covers the capacity and moves with the bytes into
/// the `ArrayBuffer` JS gets, without a copy. An isolate without the handle,
/// and the default buffer, count nothing.
#[derive(Default)]
pub struct CountedBuf {
  bytes: Vec<u8>,
  counted: Option<(v8::ArrayBufferAllocatorHandle, v8::AllocatorReservation)>,
  /// Growth past the limit fails without the embedder applying its limit.
  refuse_at_limit: bool,
}

/// The most that growing adds to the capacity at once, past what is needed.
/// The spare bytes count too, so growth is a quarter of the capacity, which
/// keeps a buffer that fits under the limit from being refused for its spare
/// room, and copies the bytes about five times over as it grows.
const MAX_SPARE_GROWTH: usize = 16 * 1024 * 1024;

impl CountedBuf {
  pub fn new(isolate: &mut v8::Isolate) -> Self {
    isolate
      .get_slot::<v8::ArrayBufferAllocatorHandle>()
      .map(Self::with_allocator)
      .unwrap_or_default()
  }

  /// A buffer whose growth past the limit fails as a refused allocation does,
  /// without the embedder applying its limit to the isolate, for a caller
  /// that turns the refusal into an error the code can catch.
  pub fn refusing_at_limit(isolate: &mut v8::Isolate) -> Self {
    Self {
      refuse_at_limit: true,
      ..Self::new(isolate)
    }
  }

  /// A buffer that counts against `allocator`, for code that holds the
  /// handle instead of the isolate.
  pub fn with_allocator(allocator: &v8::ArrayBufferAllocatorHandle) -> Self {
    Self {
      bytes: Vec::new(),
      counted: allocator
        .reserve(0)
        .map(|reservation| (allocator.clone(), reservation)),
      refuse_at_limit: false,
    }
  }

  /// Whether `more` bytes past what the buffer counts would fit under the
  /// limit now. Nothing stays counted and the limit is not applied.
  pub fn fits(&mut self, more: usize) -> bool {
    let Some((_, reservation)) = &mut self.counted else {
      return true;
    };
    let held = reservation.len();
    let Some(total) = held.checked_add(more) else {
      return false;
    };
    let fits = reservation.try_grow_to(total);
    reservation.shrink_to(held);
    fits
  }

  /// Counts the capacity up to `len` in all, as the buffer's mode says.
  fn count_to(&mut self, len: usize) -> bool {
    match &mut self.counted {
      Some((_, reservation)) if self.refuse_at_limit => {
        reservation.try_grow_to(len)
      }
      Some((_, reservation)) => reservation.grow_to(len),
      None => true,
    }
  }

  pub fn len(&self) -> usize {
    self.bytes.len()
  }

  pub fn is_empty(&self) -> bool {
    self.bytes.is_empty()
  }

  pub fn capacity(&self) -> usize {
    self.bytes.capacity()
  }

  pub fn as_slice(&self) -> &[u8] {
    &self.bytes
  }

  pub fn as_mut_slice(&mut self) -> &mut [u8] {
    &mut self.bytes
  }

  /// Takes the bytes and their count, and leaves an empty buffer that counts
  /// against the same limit.
  pub fn take(&mut self) -> Self {
    let counted = self.counted.as_ref().and_then(|(allocator, _)| {
      Some((allocator.clone(), allocator.reserve(0)?))
    });
    std::mem::replace(
      self,
      Self {
        bytes: Vec::new(),
        counted,
        refuse_at_limit: self.refuse_at_limit,
      },
    )
  }

  /// Makes the capacity at least `capacity`. The new bytes count before they
  /// are allocated. Fails with nothing allocated when the limit refuses them
  /// or the system cannot allocate them.
  pub fn reserve_capacity(&mut self, capacity: usize) -> crate::Result<()> {
    let held = self.bytes.capacity();
    if capacity <= held {
      return Ok(());
    }
    if !self.count_to(capacity) {
      return Err(crate::Error::ArrayBufferAllocationFailed);
    }
    if self
      .bytes
      .try_reserve_exact(capacity - self.bytes.len())
      .is_err()
    {
      if let Some((_, reservation)) = &mut self.counted {
        reservation.shrink_to(held);
      }
      return Err(crate::Error::ArrayBufferAllocationFailed);
    }
    Ok(())
  }

  /// Makes the capacity at least `len`, with room to grow past it, so that a
  /// buffer that grows in small steps is not copied at each one.
  pub fn grow_for(&mut self, len: usize) -> crate::Result<()> {
    let held = self.bytes.capacity();
    if len <= held {
      return Ok(());
    }
    let grown = held.saturating_add((held / 4).min(MAX_SPARE_GROWTH));
    // A buffer that refuses at the limit takes what it needs when the spare
    // room is what would pass the limit.
    if self.refuse_at_limit && grown > len {
      return self
        .reserve_capacity(grown)
        .or_else(|_| self.reserve_capacity(len));
    }
    self.reserve_capacity(len.max(grown))
  }

  /// Makes the length `len`, with zeros past the current length, for a reader
  /// that writes into initialized bytes.
  pub fn zero_fill_to(&mut self, len: usize) -> crate::Result<()> {
    self.grow_for(len)?;
    if len > self.bytes.len() {
      self.bytes.resize(len, 0);
    }
    Ok(())
  }

  /// Appends `bytes`.
  pub fn try_extend_from_slice(&mut self, bytes: &[u8]) -> crate::Result<()> {
    let needed = self
      .bytes
      .len()
      .checked_add(bytes.len())
      .ok_or(crate::Error::ArrayBufferAllocationFailed)?;
    self.grow_for(needed)?;
    self.bytes.extend_from_slice(bytes);
    Ok(())
  }

  /// Takes the bytes out, for a reader that needs to own them, such as a
  /// `BufMutView`. Hand them back with `put_back` before the buffer grows
  /// again: their count stays here meanwhile.
  pub fn take_bytes(&mut self) -> Vec<u8> {
    std::mem::take(&mut self.bytes)
  }

  /// Hands back the bytes `take_bytes` took, counting any capacity the reader
  /// added. Fails, dropping them, when the limit refuses that capacity.
  pub fn put_back(&mut self, bytes: Vec<u8>) -> crate::Result<()> {
    if !self.count_to(bytes.capacity()) {
      return Err(crate::Error::ArrayBufferAllocationFailed);
    }
    self.bytes = bytes;
    Ok(())
  }

  /// Keeps the first `len` bytes, and gives back the memory and the count of
  /// the rest.
  pub fn truncate_and_shrink(&mut self, len: usize) {
    self.bytes.truncate(len);
    self.bytes.shrink_to_fit();
    if let Some((_, reservation)) = &mut self.counted {
      reservation.shrink_to(self.bytes.capacity());
    }
  }

  /// Returns a backing store over the bytes, without a copy, which keeps
  /// their count until V8 frees it.
  pub fn into_backing_store(self) -> v8::UniqueRef<v8::BackingStore> {
    let mut bytes = self.bytes;
    let (data, len) =
      (bytes.as_mut_ptr() as *mut std::ffi::c_void, bytes.len());
    // SAFETY: `data` points to the `len` bytes of `bytes`, which stay in place
    // on the heap while the store owns `bytes`.
    unsafe {
      crate::backing_store_from_owner(
        bytes,
        data,
        len,
        self.counted.map(|(_, reservation)| reservation),
      )
    }
  }
}

impl std::io::Write for CountedBuf {
  /// A refused growth is an error of kind `OutOfMemory`.
  fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
    self
      .try_extend_from_slice(bytes)
      .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
    Ok(bytes.len())
  }

  fn flush(&mut self) -> std::io::Result<()> {
    Ok(())
  }
}

impl std::fmt::Debug for CountedBuf {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("CountedBuf")
      .field("len", &self.bytes.len())
      .field("capacity", &self.bytes.capacity())
      .finish()
  }
}
