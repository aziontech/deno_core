// Copyright 2018-2025 the Deno authors. MIT license.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

/// Says that the embedder terminated the isolate for a reason of its own, such
/// as a CPU or memory limit. Code that cancels a termination of its own, or
/// runs JS that V8 lets drop a termination, requests it again while this is
/// set. The embedder keeps it in an isolate slot, sets it before it terminates
/// the isolate and is the only one that clears it.
#[derive(Clone, Debug, Default)]
pub struct EmbedderTermination(Arc<AtomicBool>);

impl EmbedderTermination {
  /// Marks the isolate, then terminates it.
  pub fn request(&self, isolate: &v8::IsolateHandle) {
    self.0.store(true, Ordering::SeqCst);
    isolate.terminate_execution();
  }

  pub fn is_requested(&self) -> bool {
    self.0.load(Ordering::SeqCst)
  }

  pub fn clear(&self) {
    self.0.store(false, Ordering::SeqCst);
  }

  /// Tells whether the embedder marked `isolate`.
  pub fn is_requested_on(isolate: &v8::Isolate) -> bool {
    isolate
      .get_slot::<EmbedderTermination>()
      .is_some_and(EmbedderTermination::is_requested)
  }
}
