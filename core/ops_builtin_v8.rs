// Copyright 2018-2025 the Deno authors. MIT license.

use crate::JsBuffer;
use crate::JsRuntime;
use crate::OpState;
use crate::error;
use crate::error::CoreError;
use crate::error::JsError;
use crate::error::is_instance_of_error;
use crate::io::ResourceError;
use crate::modules::script_origin;
use crate::op2;
use crate::ops_builtin::WasmStreamingResource;
use crate::resolve_url;
use crate::runtime::JsRealm;
use crate::runtime::JsRuntimeState;
use crate::runtime::v8_static_strings;
use crate::source_map::SourceMapApplication;
use crate::stats::RuntimeActivityType;
use deno_error::JsErrorBox;
use serde::Serialize;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use v8::ValueDeserializerHelper;
use v8::ValueSerializerHelper;

#[op2]
pub fn op_add_main_module_handler(
  scope: &mut v8::PinScope,
  #[global] f: v8::Global<v8::Function>,
) {
  JsRealm::module_map_from(scope)
    .get_data()
    .borrow_mut()
    .main_module_callbacks
    .push(f);
}

#[op2]
pub fn op_set_handled_promise_rejection_handler(
  scope: &mut v8::PinScope,
  #[global] f: Option<v8::Global<v8::Function>>,
) {
  let exception_state = JsRealm::exception_state_from_scope(scope);
  *exception_state.js_handled_promise_rejection_cb.borrow_mut() = f;
}

#[op2(fast)]
pub fn op_ref_op(scope: &mut v8::PinScope, promise_id: i32) {
  let context_state = JsRealm::state_from_scope(scope);
  context_state.unrefed_ops.borrow_mut().remove(&promise_id);
}

#[op2(fast)]
pub fn op_unref_op(scope: &mut v8::PinScope, promise_id: i32) {
  let context_state = JsRealm::state_from_scope(scope);
  context_state.unrefed_ops.borrow_mut().insert(promise_id);
}

#[op2(fast)]
pub fn op_leak_tracing_enable(scope: &mut v8::PinScope, enabled: bool) {
  let context_state = JsRealm::state_from_scope(scope);
  context_state.activity_traces.set_enabled(enabled);
}

#[op2(fast)]
pub fn op_leak_tracing_submit(
  scope: &mut v8::PinScope,
  #[smi] kind: u8,
  #[smi] id: i32,
  #[string] trace: &str,
) {
  let context_state = JsRealm::state_from_scope(scope);
  context_state.activity_traces.submit(
    RuntimeActivityType::from_u8(kind),
    id as _,
    trace,
  );
}

#[op2]
pub fn op_leak_tracing_get_all<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
) -> v8::Local<'s, v8::Value> {
  let context_state = JsRealm::state_from_scope(scope);
  // This is relatively inefficient, but so is leak tracing
  let out = v8::Array::new(scope, 0);

  let mut idx = 0;
  context_state.activity_traces.get_all(|kind, id, trace| {
    let val =
      serde_v8::to_v8(scope, (kind as u8, id.to_string(), trace.to_owned()))
        .unwrap();
    out.set_index(scope, idx, val);
    idx += 1;
  });
  out.into()
}

#[op2]
pub fn op_leak_tracing_get<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  #[smi] kind: u8,
  #[smi] id: i32,
) -> v8::Local<'s, v8::Value> {
  let context_state = JsRealm::state_from_scope(scope);
  context_state.activity_traces.get(
    RuntimeActivityType::from_u8(kind),
    id as _,
    |maybe_str| {
      if let Some(s) = maybe_str {
        let v8_str = v8::String::new(scope, s).unwrap();
        v8_str.into()
      } else {
        v8::undefined(scope).into()
      }
    },
  )
}

/// Queue a timer. We return a "large integer" timer ID in an f64 which allows for up
/// to `MAX_SAFE_INTEGER` (2^53) timers to exist, versus 2^32 timers if we used
/// `u32`.
#[op2]
pub fn op_timer_queue(
  scope: &mut v8::PinScope,
  depth: u32,
  repeat: bool,
  timeout_ms: f64,
  #[global] task: v8::Global<v8::Function>,
) -> f64 {
  let context_state = JsRealm::state_from_scope(scope);
  if repeat {
    context_state
      .timers
      .queue_timer_repeat(timeout_ms as _, (task, depth)) as _
  } else {
    context_state
      .timers
      .queue_timer(timeout_ms as _, (task, depth)) as _
  }
}

/// Queue a timer. We return a "large integer" timer ID in an f64 which allows for up
/// to `MAX_SAFE_INTEGER` (2^53) timers to exist, versus 2^32 timers if we used
/// `u32`.
#[op2]
pub fn op_timer_queue_system(
  scope: &mut v8::PinScope,
  repeat: bool,
  timeout_ms: f64,
  #[global] task: v8::Global<v8::Function>,
) -> f64 {
  let context_state = JsRealm::state_from_scope(scope);
  context_state
    .timers
    .queue_system_timer(repeat, timeout_ms as _, (task, 0)) as _
}

/// Queue a timer. We return a "large integer" timer ID in an f64 which allows for up
/// to `MAX_SAFE_INTEGER` (2^53) timers to exist, versus 2^32 timers if we used
/// `u32`.
#[op2]
pub fn op_timer_queue_immediate(
  scope: &mut v8::PinScope,
  #[global] task: v8::Global<v8::Function>,
) -> f64 {
  let context_state = JsRealm::state_from_scope(scope);
  context_state.timers.queue_timer(0, (task, 0)) as _
}

#[op2(fast)]
pub fn op_timer_cancel(scope: &mut v8::PinScope, id: f64) {
  let context_state = JsRealm::state_from_scope(scope);
  context_state.timers.cancel_timer(id as _);
  context_state
    .activity_traces
    .complete(RuntimeActivityType::Timer, id as _);
}

#[op2(fast)]
pub fn op_timer_ref(scope: &mut v8::PinScope, id: f64) {
  let context_state = JsRealm::state_from_scope(scope);
  context_state.timers.ref_timer(id as _);
}

#[op2(fast)]
pub fn op_timer_unref(scope: &mut v8::PinScope, id: f64) {
  let context_state = JsRealm::state_from_scope(scope);
  context_state.timers.unref_timer(id as _);
}

#[op2(reentrant)]
#[global]
pub fn op_lazy_load_esm(
  scope: &mut v8::PinScope,
  #[string] module_specifier: String,
) -> Result<v8::Global<v8::Value>, CoreError> {
  let module_map_rc = JsRealm::module_map_from(scope);
  module_map_rc.lazy_load_esm_module(scope, &module_specifier)
}

// We run in a `nofast` op here so we don't get put into a `DisallowJavascriptExecutionScope` and we're
// allowed to touch JS heap.
#[op2(nofast)]
pub fn op_queue_microtask(
  isolate: &mut v8::Isolate,
  cb: v8::Local<v8::Function>,
) {
  isolate.enqueue_microtask(cb);
}

// We run in a `nofast` op here so we don't get put into a `DisallowJavascriptExecutionScope` and we're
// allowed to touch JS heap.
#[op2(nofast, reentrant)]
pub fn op_run_microtasks(isolate: &mut v8::Isolate) {
  isolate.perform_microtask_checkpoint()
}

#[op2(fast)]
pub fn op_has_tick_scheduled(scope: &mut v8::PinScope) -> bool {
  JsRealm::state_from_scope(scope)
    .has_next_tick_scheduled
    .get()
}

#[op2(fast)]
pub fn op_set_has_tick_scheduled(scope: &mut v8::PinScope, v: bool) {
  JsRealm::state_from_scope(scope)
    .has_next_tick_scheduled
    .set(v);
}

pub struct EvalContextError<'s> {
  thrown: v8::Local<'s, v8::Value>,
  is_native_error: bool,
  is_compile_error: bool,
}

impl<'s> EvalContextError<'s> {
  fn to_v8<'i>(
    &self,
    scope: &mut v8::PinScope<'s, 'i>,
  ) -> v8::Local<'s, v8::Value> {
    let arr = v8::Array::new(scope, 3);
    arr.set_index(scope, 0, self.thrown);
    let v = v8::Boolean::new(scope, self.is_native_error);
    arr.set_index(scope, 1, v.into());
    let v = v8::Boolean::new(scope, self.is_compile_error);
    arr.set_index(scope, 2, v.into());
    arr.into()
  }
}

#[op2(reentrant)]
pub fn op_eval_context<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  source: v8::Local<'s, v8::Value>,
  #[string] specifier: String,
  host_defined_options: Option<v8::Local<'s, v8::Array>>,
) -> Result<v8::Local<'s, v8::Value>, JsErrorBox> {
  let out = v8::Array::new(scope, 2);
  let state = JsRuntime::state_from(scope);
  v8::tc_scope!(let tc_scope, scope);

  let source = v8::Local::<v8::String>::try_from(source)
    .map_err(|_| JsErrorBox::type_error("Invalid source"))?;
  let specifier = resolve_url(&specifier).map_err(JsErrorBox::from_err)?;
  let specifier_v8 = v8::String::new(tc_scope, specifier.as_str()).unwrap();
  let host_defined_options = match host_defined_options {
    Some(array) => {
      let output = v8::PrimitiveArray::new(tc_scope, array.length() as _);
      for i in 0..array.length() {
        let value = array.get_index(tc_scope, i).unwrap();
        let value = value
          .try_cast::<v8::Primitive>()
          .map_err(|e| JsErrorBox::from_err(crate::error::DataError(e)))?;
        output.set(tc_scope, i as _, value);
      }
      Some(output.into())
    }
    None => None,
  };
  let origin =
    script_origin(tc_scope, specifier_v8, false, host_defined_options);

  let (maybe_script, maybe_code_cache_hash) = state
    .eval_context_get_code_cache_cb
    .borrow()
    .as_ref()
    .map(|cb| {
      let code_cache = cb(&specifier, &source).unwrap();
      if let Some(code_cache_data) = &code_cache.data {
        let mut source = v8::script_compiler::Source::new_with_cached_data(
          source,
          Some(&origin),
          v8::CachedData::new(code_cache_data),
        );
        let script = v8::script_compiler::compile(
          tc_scope,
          &mut source,
          v8::script_compiler::CompileOptions::ConsumeCodeCache,
          v8::script_compiler::NoCacheReason::NoReason,
        );
        // Check if the provided code cache is rejected by V8.
        let rejected = match source.get_cached_data() {
          Some(cached_data) => cached_data.rejected(),
          _ => true,
        };
        let maybe_code_cache_hash = if rejected {
          Some(code_cache.hash) // recreate the cache
        } else {
          None
        };
        (Some(script), maybe_code_cache_hash)
      } else {
        (None, Some(code_cache.hash))
      }
    })
    .unwrap_or_else(|| (None, None));
  let script = maybe_script
    .unwrap_or_else(|| v8::Script::compile(tc_scope, source, Some(&origin)));

  let null = v8::null(tc_scope);
  let script = match script {
    Some(s) => s,
    None => {
      assert!(tc_scope.has_caught());
      let exception = tc_scope.exception().unwrap();
      let e = EvalContextError {
        thrown: exception,
        is_native_error: is_instance_of_error(tc_scope, exception),
        is_compile_error: true,
      };
      let eval_context_error = e.to_v8(tc_scope);
      out.set_index(tc_scope, 0, null.into());
      out.set_index(tc_scope, 1, eval_context_error);
      return Ok(out.into());
    }
  };

  if let Some(code_cache_hash) = maybe_code_cache_hash
    && let Some(cb) = state.eval_context_code_cache_ready_cb.borrow().as_ref()
  {
    let unbound_script = script.get_unbound_script(tc_scope);
    let code_cache = unbound_script.create_code_cache().ok_or_else(|| {
      JsErrorBox::type_error(
        "Unable to get code cache from unbound module script",
      )
    })?;
    cb(specifier, code_cache_hash, &code_cache);
  }

  match script.run(tc_scope) {
    Some(result) => {
      out.set_index(tc_scope, 0, result);
      out.set_index(tc_scope, 1, null.into());
      Ok(out.into())
    }
    None => {
      assert!(tc_scope.has_caught());
      let exception = tc_scope.exception().unwrap();
      let e = EvalContextError {
        thrown: exception,
        is_native_error: is_instance_of_error(tc_scope, exception),
        is_compile_error: false,
      };
      let eval_context_error = e.to_v8(tc_scope);
      out.set_index(tc_scope, 0, null.into());
      out.set_index(tc_scope, 1, eval_context_error);
      Ok(out.into())
    }
  }
}

#[op2]
pub fn op_encode<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  text: v8::Local<'s, v8::Value>,
) -> Result<v8::Local<'s, v8::Uint8Array>, JsErrorBox> {
  let text = v8::Local::<v8::String>::try_from(text)
    .map_err(|_| JsErrorBox::type_error("Invalid argument"))?;
  // The text is written straight into the counted buffer, so no copy of it
  // outside the embedder's limit is made first.
  let len = text.utf8_length(scope);
  let backing_store =
    serde_v8::backing_store_for_js(scope, len, |isolate, bytes| {
      text.write_utf8_v2(
        isolate,
        bytes,
        v8::WriteFlags::kReplaceInvalidUtf8,
        None,
      );
    })
    .map_err(JsErrorBox::from_err)?;
  let buffer = v8::ArrayBuffer::with_backing_store(scope, &backing_store);
  let u8array = v8::Uint8Array::new(scope, buffer, 0, len).unwrap();
  Ok(u8array)
}

#[op2]
pub fn op_decode<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  #[buffer] zero_copy: &[u8],
) -> Result<v8::Local<'s, v8::String>, JsErrorBox> {
  let buf = &zero_copy;

  // Strip BOM
  let buf =
    if buf.len() >= 3 && buf[0] == 0xef && buf[1] == 0xbb && buf[2] == 0xbf {
      &buf[3..]
    } else {
      buf
    };

  // If `String::new_from_utf8()` returns `None`, this means that the
  // length of the decoded string would be longer than what V8 can
  // handle. In this case we return `RangeError`.
  //
  // For more details see:
  // - https://encoding.spec.whatwg.org/#dom-textdecoder-decode
  // - https://github.com/denoland/deno/issues/6649
  // - https://github.com/v8/v8/blob/d68fb4733e39525f9ff0a9222107c02c28096e2a/include/v8.h#L3277-L3278
  match v8::String::new_from_utf8(scope, buf, v8::NewStringType::Normal) {
    Some(text) => Ok(text),
    None => Err(JsErrorBox::range_error("string too long")),
  }
}

struct SerializeDeserialize<'a> {
  host_objects: Option<v8::Local<'a, v8::Array>>,
  /// Called with a host object that is not in `host_objects`, and answers the
  /// index the deserialization finds its clone at, or `undefined` when the
  /// object has no clone, which refuses it.
  host_object_cloner: Option<v8::Local<'a, v8::Function>>,
  error_callback: Option<v8::Local<'a, v8::Function>>,
  for_storage: bool,
  host_object_brand: Option<v8::Global<v8::Symbol>>,
  transfers: Option<Rc<TransferEntries>>,
}

/// The entries of one message in the isolate's transfer store. They leave the
/// store when the last reference to this is dropped, unless `keep` left them
/// for the deserialization that takes them. A serialization that fails then
/// leaves none behind, and a deserialization removes the entries of its
/// message that it did not take, whether it succeeds or fails.
struct TransferEntries {
  store: crate::SharedArrayBufferStore,
  ids: RefCell<Vec<u32>>,
  kept: std::cell::Cell<bool>,
}

impl TransferEntries {
  fn new(scope: &v8::Isolate) -> Option<Rc<Self>> {
    let state = JsRuntime::state_from(scope);
    let store = state.shared_array_buffer_store.clone()?;
    Some(Rc::new(Self {
      store,
      ids: RefCell::new(Vec::new()),
      kept: std::cell::Cell::new(false),
    }))
  }

  fn insert(&self, backing_store: v8::SharedRef<v8::BackingStore>) -> u32 {
    let id = self.store.insert(backing_store);
    self.own(id);
    id
  }

  /// Takes the ownership of an entry already in the store.
  fn own(&self, id: u32) {
    self.ids.borrow_mut().push(id);
  }

  fn keep(&self) {
    self.kept.set(true);
  }
}

impl Drop for TransferEntries {
  fn drop(&mut self) {
    if self.kept.get() {
      return;
    }
    for id in self.ids.get_mut().drain(..) {
      self.store.take(id);
    }
  }
}

/// Throws the error of a value or a transfer list that cannot be cloned: the one
/// `error_callback` throws for `message`, or a `TypeError` without a callback.
fn throw_data_clone_error<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  error_callback: Option<v8::Local<'_, v8::Function>>,
  message: v8::Local<'s, v8::String>,
) {
  if let Some(cb) = error_callback {
    v8::tc_scope!(let scope, scope);

    let undefined = v8::undefined(scope).into();
    cb.call(scope, undefined, &[message.into()]);
    if scope.has_caught() || scope.has_terminated() {
      scope.rethrow();
      return;
    };
  }
  let error = v8::Exception::type_error(scope, message);
  scope.throw_exception(error);
}

/// `throw_data_clone_error` for a message of the runtime's.
fn refuse_transfer<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  error_callback: Option<v8::Local<'s, v8::Function>>,
  message: &str,
) {
  match v8::String::new(scope, message) {
    Some(message) => throw_data_clone_error(scope, error_callback, message),
    None => {
      // Only a message past the longest V8 string fails, and these are short.
      let error = v8::Exception::type_error(scope, v8::String::empty(scope));
      scope.throw_exception(error);
    }
  }
}

/// A buffer of a transfer list, checked and registered before the serialization
/// and transferred after it.
struct ListedBuffer<'s> {
  index: u32,
  buffer: v8::Local<'s, v8::ArrayBuffer>,
}

/// Refuses the clone when a getter or the transfer callback detached a listed
/// buffer since the serialization registered it, and says whether it did. The
/// store holds the backing store each buffer had when it was listed, so such a
/// buffer must not be transferred again.
fn refuse_buffer_detached_since_listed<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  error_callback: Option<v8::Local<'s, v8::Function>>,
  listed: &[ListedBuffer<'s>],
) -> bool {
  let Some(detached) = listed.iter().find(|listed| {
    listed.buffer.was_detached() || !listed.buffer.is_detachable()
  }) else {
    return false;
  };
  let index = detached.index;
  refuse_transfer(
    scope,
    error_callback,
    &format!(
      "ArrayBuffer at index {index} was detached during the serialization"
    ),
  );
  true
}

/// Reads the store ids a message lists into the entries `owner` removes when it
/// drops, and returns them with whether an item was refused. Every item that
/// can be read is owned, so a refused list leaves none of its entries. An item
/// that is not a store id, an integer from 0 to `u32::MAX`, is refused and not
/// converted, since a conversion would name another entry. An item whose read
/// throws is skipped and the first such exception goes to `thrown`, for the
/// caller to throw once every list is read. `None` when a termination stopped
/// the reading, which leaves it pending and the later items unowned.
fn own_listed_ids<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  owner: &TransferEntries,
  ids: v8::Local<'s, v8::Array>,
  thrown: &mut Option<v8::Local<'s, v8::Value>>,
) -> Option<(Vec<u32>, bool)> {
  let mut owned = Vec::with_capacity(ids.length() as usize);
  let mut refused = false;
  for i in 0..ids.length() {
    v8::tc_scope!(let scope, scope);
    let Some(item) = ids.get_index(scope, i) else {
      match scope.exception() {
        Some(exception) if !scope.has_terminated() => {
          thrown.get_or_insert(exception);
          continue;
        }
        _ => {
          scope.rethrow();
          return None;
        }
      }
    };
    let id = v8::Local::<v8::Number>::try_from(item)
      .ok()
      .map(|number| number.value())
      .filter(|id| id.fract() == 0.0 && (0.0..=u32::MAX as f64).contains(id));
    match id {
      Some(id) => {
        owner.own(id as u32);
        owned.push(id as u32);
      }
      None => refused = true,
    }
  }
  Some((owned, refused))
}

/// `value` as one of the id lists of a message, or the error that refuses it.
fn listed_ids_array<'s>(
  value: Option<v8::Local<'s, v8::Value>>,
  list: &str,
) -> Result<Option<v8::Local<'s, v8::Array>>, JsErrorBox> {
  value
    .map(|value| {
      v8::Local::<v8::Array>::try_from(value)
        .map_err(|_| JsErrorBox::type_error(format!("{list} not an array")))
    })
    .transpose()
}

impl v8::ValueSerializerImpl for SerializeDeserialize<'_> {
  fn throw_data_clone_error<'s, 'i>(
    &self,
    scope: &mut v8::PinScope<'s, 'i>,
    message: v8::Local<'s, v8::String>,
  ) {
    throw_data_clone_error(scope, self.error_callback, message);
  }

  fn get_shared_array_buffer_id<'s, 'i>(
    &self,
    _scope: &mut v8::PinScope<'s, 'i>,
    shared_array_buffer: v8::Local<'s, v8::SharedArrayBuffer>,
  ) -> Option<u32> {
    if self.for_storage {
      return None;
    }
    let transfers = self.transfers.as_ref()?;
    Some(transfers.insert(shared_array_buffer.get_backing_store()))
  }

  fn get_wasm_module_transfer_id<'s, 'i>(
    &self,
    scope: &mut v8::PinScope<'s, 'i>,
    module: v8::Local<v8::WasmModuleObject>,
  ) -> Option<u32> {
    if self.for_storage {
      let message = v8::String::new(scope, "Wasm modules cannot be stored")?;
      self.throw_data_clone_error(scope, message);
      return None;
    }
    let state = JsRuntime::state_from(scope);
    match &state.compiled_wasm_module_store {
      Some(compiled_wasm_module_store) => {
        let compiled_wasm_module = module.get_compiled_module();
        let id = compiled_wasm_module_store.insert(compiled_wasm_module);
        Some(id)
      }
      _ => None,
    }
  }

  fn has_custom_host_object(&self, _isolate: &v8::Isolate) -> bool {
    true
  }

  fn is_host_object<'s, 'i>(
    &self,
    scope: &mut v8::PinScope<'s, 'i>,
    object: v8::Local<'s, v8::Object>,
  ) -> Option<bool> {
    match &self.host_object_brand {
      Some(symbol) => {
        let key = v8::Local::new(scope, symbol);
        if holds_brand(scope, object, key)? {
          return Some(true);
        }
        let cloneable = cloneable_host_object_key(scope);
        object.has_private(scope, cloneable)
      }
      _ => Some(false),
    }
  }

  fn write_host_object<'s, 'i>(
    &self,
    scope: &mut v8::PinScope<'s, 'i>,
    object: v8::Local<'s, v8::Object>,
    value_serializer: &dyn v8::ValueSerializerHelper,
  ) -> Option<bool> {
    if let Some(host_objects) = self.host_objects {
      for i in 0..host_objects.length() {
        // The array is the caller's, and a read can run its code. One that
        // threw or that a termination stopped leaves that pending.
        let value = host_objects.get_index(scope, i)?;
        if value == object {
          value_serializer.write_uint32(i);
          return Some(true);
        }
      }
    }
    if let Some(cloner) = self.host_object_cloner {
      let undefined = v8::undefined(scope).into();
      let index = cloner.call(scope, undefined, &[object.into()])?;
      if !index.is_undefined() {
        let index = index.uint32_value(scope)?;
        value_serializer.write_uint32(index);
        return Some(true);
      }
    }
    let message = v8::String::new(scope, "Unsupported object type").unwrap();
    self.throw_data_clone_error(scope, message);
    None
  }
}

impl v8::ValueDeserializerImpl for SerializeDeserialize<'_> {
  fn get_shared_array_buffer_from_id<'s, 'i>(
    &self,
    scope: &mut v8::PinScope<'s, 'i>,
    transfer_id: u32,
  ) -> Option<v8::Local<'s, v8::SharedArrayBuffer>> {
    if self.for_storage {
      return None;
    }
    let state = JsRuntime::state_from(scope);
    match &state.shared_array_buffer_store {
      Some(shared_array_buffer_store) => {
        let backing_store = shared_array_buffer_store.take(transfer_id)?;
        // V8 ends the process for a SharedArrayBuffer over a backing store
        // that is not shared.
        if !backing_store.is_shared() {
          let message =
            v8::String::new(scope, "shared array buffer is an ArrayBuffer")?;
          let error = v8::Exception::type_error(scope, message);
          scope.throw_exception(error);
          return None;
        }
        let shared_array_buffer =
          v8::SharedArrayBuffer::with_backing_store(scope, &backing_store);
        Some(shared_array_buffer)
      }
      _ => None,
    }
  }

  fn get_wasm_module_from_id<'s, 'i>(
    &self,
    scope: &mut v8::PinScope<'s, 'i>,
    clone_id: u32,
  ) -> Option<v8::Local<'s, v8::WasmModuleObject>> {
    if self.for_storage {
      return None;
    }
    let state = JsRuntime::state_from(scope);
    match &state.compiled_wasm_module_store {
      Some(compiled_wasm_module_store) => {
        let compiled_module = compiled_wasm_module_store.take(clone_id)?;
        v8::WasmModuleObject::from_compiled_module(scope, &compiled_module)
      }
      _ => None,
    }
  }

  fn read_host_object<'s, 'i>(
    &self,
    scope: &mut v8::PinScope<'s, 'i>,
    value_deserializer: &dyn v8::ValueDeserializerHelper,
  ) -> Option<v8::Local<'s, v8::Object>> {
    if let Some(host_objects) = self.host_objects {
      let mut i = 0;
      if !value_deserializer.read_uint32(&mut i) {
        return None;
      }
      let maybe_value = host_objects.get_index(scope, i);
      if let Some(value) = maybe_value {
        return value.to_object(scope);
      }
    }

    let message: v8::Local<v8::String> =
      v8::String::new(scope, "Failed to deserialize host object").unwrap();
    let error = v8::Exception::error(scope, message);
    scope.throw_exception(error);
    None
  }
}

/// Whether `object` holds the host object brand, or inherits it from a
/// prototype that holds it as a data property: a class marks its prototype,
/// and its instances and those of its subclasses are host objects. The first
/// brand found on the chain decides. An own brand counts whatever its kind, as
/// before: code can turn a port's fields into accessors, and the port stays a
/// port. An inherited accessor is not a brand: code can define one on
/// `Object.prototype`, and every plain object would then be refused. The walk
/// reads descriptors and prototypes and runs no code of the caller, so a proxy
/// ends it.
fn holds_brand<'s>(
  scope: &mut v8::PinScope<'s, '_>,
  object: v8::Local<'s, v8::Object>,
  brand: v8::Local<'s, v8::Symbol>,
) -> Option<bool> {
  let value_key = v8::String::new(scope, "value")?;
  let mut holder = object;
  loop {
    if holder.is_proxy() {
      return Some(false);
    }
    let descriptor = holder.get_own_property_descriptor(scope, brand.into())?;
    if let Ok(descriptor) = v8::Local::<v8::Object>::try_from(descriptor) {
      if holder == object {
        return Some(true);
      }
      // A data descriptor has an own `value`, an accessor has `get` and `set`.
      return descriptor.has_own_property(scope, value_key.into());
    }
    match v8::Local::<v8::Object>::try_from(holder.get_prototype(scope)?) {
      Ok(prototype) => holder = prototype,
      Err(_) => return Some(false),
    }
  }
}

/// The private key that marks an object the serializers clone through the
/// caller's cloner. Code cannot read or set a private key.
fn cloneable_host_object_key<'s>(
  scope: &mut v8::PinScope<'s, '_>,
) -> v8::Local<'s, v8::Private> {
  let name = v8::String::new(scope, "Deno.core.cloneableHostObject").unwrap();
  v8::Private::for_api(scope, Some(name))
}

/// Marks `object` as a host object that `structuredClone` and `postMessage`
/// clone through a cloner instead of refusing it.
#[op2(fast)]
pub fn op_mark_cloneable_host_object(
  scope: &mut v8::PinScope<'_, '_>,
  object: v8::Local<v8::Object>,
) {
  let cloneable = cloneable_host_object_key(scope);
  let marked = v8::Boolean::new(scope, true);
  object.set_private(scope, cloneable, marked.into());
}

// May be reentrant in the case of errors.
#[op2(reentrant)]
pub fn op_serialize<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  value: v8::Local<'s, v8::Value>,
  host_objects: Option<v8::Local<'s, v8::Value>>,
  transferred_array_buffers: Option<v8::Local<'s, v8::Value>>,
  for_storage: bool,
  error_callback: Option<v8::Local<'s, v8::Value>>,
  before_transfer: Option<v8::Local<'s, v8::Value>>,
  shared_array_buffers: Option<v8::Local<'s, v8::Value>>,
  host_object_cloner: Option<v8::Local<'s, v8::Value>>,
) -> Result<v8::Local<'s, v8::Value>, JsErrorBox> {
  let host_object_cloner = cloner_of(host_object_cloner)?;
  let error_callback = match error_callback {
    Some(cb) => Some(
      v8::Local::<v8::Function>::try_from(cb)
        .map_err(|_| JsErrorBox::type_error("Invalid error callback"))?,
    ),
    None => None,
  };
  let before_transfer = match before_transfer {
    Some(cb) => Some(
      v8::Local::<v8::Function>::try_from(cb)
        .map_err(|_| JsErrorBox::type_error("Invalid transfer callback"))?,
    ),
    None => None,
  };
  let host_objects = match host_objects {
    Some(value) => Some(
      v8::Local::<v8::Array>::try_from(value)
        .map_err(|_| JsErrorBox::type_error("hostObjects not an array"))?,
    ),
    None => None,
  };
  let transferred_array_buffers = match transferred_array_buffers {
    Some(value) => {
      Some(v8::Local::<v8::Array>::try_from(value).map_err(|_| {
        JsErrorBox::type_error("transferredArrayBuffers not an array")
      })?)
    }
    None => None,
  };
  let shared_array_buffers = match shared_array_buffers {
    Some(value) => {
      Some(v8::Local::<v8::Array>::try_from(value).map_err(|_| {
        JsErrorBox::type_error("sharedArrayBuffers not an array")
      })?)
    }
    None => None,
  };

  let key = v8_static_strings::HOST_OBJECT.v8_string(scope).unwrap();
  let symbol = v8::Symbol::for_key(scope, key);
  let host_object_brand = Some(v8::Global::new(scope, symbol));

  let transfers = TransferEntries::new(scope);
  let serialize_deserialize = Box::new(SerializeDeserialize {
    host_objects,
    host_object_cloner,
    error_callback,
    for_storage,
    host_object_brand,
    transfers: transfers.clone(),
  });
  let value_serializer = v8::ValueSerializer::new(scope, serialize_deserialize);
  value_serializer.write_header();

  // The whole list is checked and registered before the serialization, and
  // the buffers are detached only after it, as the HTML
  // structured-serialize-with-transfer steps do. A getter of the value then
  // reads the buffers as they are, and a refused clone leaves them attached.
  let mut listed: Vec<ListedBuffer> = Vec::new();
  let mut identities: HashMap<i32, Vec<usize>> = HashMap::new();
  if let Some(transferred_array_buffers) = transferred_array_buffers {
    for index in 0..transferred_array_buffers.length() {
      let i = v8::Number::new(scope, index as f64).into();
      // The array is the caller's, and a read or a write can run its code.
      // One that threw or that a termination stopped leaves that pending,
      // and an error of the op would replace it.
      let Some(buf) = transferred_array_buffers.get(scope, i) else {
        return Ok(v8::undefined(scope).into());
      };
      let buf = v8::Local::<v8::ArrayBuffer>::try_from(buf).map_err(|_| {
        JsErrorBox::type_error(
          "item in transferredArrayBuffers not an ArrayBuffer",
        )
      })?;
      if let Some(transfers) = &transfers {
        if !buf.is_detachable() {
          refuse_transfer(
            scope,
            error_callback,
            "Cannot transfer object of unsupported type.",
          );
          return Ok(v8::undefined(scope).into());
        }

        if buf.was_detached() {
          refuse_transfer(
            scope,
            error_callback,
            &format!("ArrayBuffer at index {index} is already detached"),
          );
          return Ok(v8::undefined(scope).into());
        }

        let same_hash =
          identities.entry(buf.get_identity_hash().get()).or_default();
        if same_hash.iter().any(|&seen| listed[seen].buffer == buf) {
          refuse_transfer(
            scope,
            error_callback,
            "Transfer list contains duplicate ArrayBuffer",
          );
          return Ok(v8::undefined(scope).into());
        }
        same_hash.push(listed.len());

        let id = transfers.insert(buf.get_backing_store());
        value_serializer.transfer_array_buffer(id, buf);
        listed.push(ListedBuffer { index, buffer: buf });
        let id = v8::Number::new(scope, id as f64).into();
        if transferred_array_buffers.set(scope, i, id).is_none() {
          return Ok(v8::undefined(scope).into());
        }
      }
    }
  }

  v8::tc_scope!(let scope, scope);

  let ret = value_serializer.write_value(scope.get_current_context(), value);
  if scope.has_caught() || scope.has_terminated() {
    scope.rethrow();
    // Dummy value, this result will be discarded because an error was thrown.
    return Ok(v8::undefined(scope).into());
  }
  if let Some(true) = ret {
    // The buffers are checked before the callback, which can give up the ids
    // of the transferred ports, and again after it, since it can run code of
    // the caller.
    if refuse_buffer_detached_since_listed(scope, error_callback, &listed) {
      scope.rethrow();
      return Ok(v8::undefined(scope).into());
    }
    if let Some(cb) = before_transfer {
      // An error of the callback refuses the clone.
      let undefined = v8::undefined(scope).into();
      cb.call(scope, undefined, &[]);
      if scope.has_caught() || scope.has_terminated() {
        scope.rethrow();
        return Ok(v8::undefined(scope).into());
      }
      if refuse_buffer_detached_since_listed(scope, error_callback, &listed) {
        scope.rethrow();
        return Ok(v8::undefined(scope).into());
      }
    }
    // No code of the caller runs from here on. The shared buffers of the
    // value go with the message, so that its deserialization, or the code
    // that drops it, removes the entries it does not take.
    if let (Some(shared_array_buffers), Some(transfers)) =
      (shared_array_buffers, &transfers)
    {
      let shared_ids = transfers.ids.borrow()[listed.len()..].to_vec();
      for (i, id) in shared_ids.into_iter().enumerate() {
        let id = v8::Number::new(scope, id as f64).into();
        if shared_array_buffers
          .set_index(scope, i as u32, id)
          .is_none()
        {
          return Ok(v8::undefined(scope).into());
        }
      }
    }
    // The serializer's buffer goes to JS without a copy and stays in the
    // isolate's external memory count.
    let buffer = value_serializer.release();
    let len = buffer.len();
    let store = buffer.into_backing_store().make_shared();
    let array_buffer = v8::ArrayBuffer::with_backing_store(scope, &store);
    v8::ArrayBufferAllocatorHandle::report_to_v8(scope);
    let data =
      v8::Uint8Array::new(scope, array_buffer, 0, len).ok_or_else(|| {
        JsErrorBox::range_error(format!("Invalid typed array length: {len}"))
      })?;
    for listed in &listed {
      listed.buffer.detach(None);
    }
    if let Some(transfers) = &transfers {
      transfers.keep();
    }
    Ok(data.into())
  } else {
    Err(JsErrorBox::type_error("Failed to serialize response"))
  }
}

#[op2]
pub fn op_deserialize<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  #[buffer] zero_copy: JsBuffer,
  host_objects: Option<v8::Local<'s, v8::Value>>,
  transferred_array_buffers: Option<v8::Local<'s, v8::Value>>,
  for_storage: bool,
  shared_array_buffers: Option<v8::Local<'s, v8::Value>>,
) -> Result<v8::Local<'s, v8::Value>, JsErrorBox> {
  // The entries the message lists, all owned before an id, a list or the
  // bytes can be refused: dropping this removes those the deserialization did
  // not take, when it fails or stops early. A list that is not an array names
  // no entry that can be read.
  let owner = TransferEntries::new(scope);
  let transferred_array_buffers =
    listed_ids_array(transferred_array_buffers, "transferredArrayBuffers");
  let shared_array_buffers =
    listed_ids_array(shared_array_buffers, "sharedArrayBuffers");
  let mut transferred_ids = Vec::new();
  let mut refused_list = None;
  if let Some(owner) = &owner {
    let mut thrown = None;
    let lists = [
      (&shared_array_buffers, "sharedArrayBuffers"),
      (&transferred_array_buffers, "transferredArrayBuffers"),
    ];
    for (ids, list) in lists {
      let Ok(Some(ids)) = ids else { continue };
      let Some((owned, refused)) =
        own_listed_ids(scope, owner, *ids, &mut thrown)
      else {
        return Ok(v8::undefined(scope).into());
      };
      if refused && refused_list.is_none() {
        refused_list = Some(list);
      }
      if list == "transferredArrayBuffers" {
        transferred_ids = owned;
      }
    }
    // The getter's own error, rather than an error of the op.
    if let Some(exception) = thrown {
      scope.throw_exception(exception);
      return Ok(v8::undefined(scope).into());
    }
  }
  let transferred_array_buffers = transferred_array_buffers?;
  shared_array_buffers?;
  if let Some(list) = refused_list {
    return Err(JsErrorBox::type_error(format!(
      "item in {list} not a store id"
    )));
  }

  let host_objects = match host_objects {
    Some(value) => Some(
      v8::Local::<v8::Array>::try_from(value)
        .map_err(|_| JsErrorBox::type_error("hostObjects not an array"))?,
    ),
    None => None,
  };

  let serialize_deserialize = Box::new(SerializeDeserialize {
    host_objects,
    host_object_cloner: None,
    error_callback: None,
    for_storage,
    host_object_brand: None,
    transfers: None,
  });
  let value_deserializer =
    v8::ValueDeserializer::new(scope, serialize_deserialize, &zero_copy);
  let parsed_header = value_deserializer
    .read_header(scope.get_current_context())
    .unwrap_or_default();
  if !parsed_header {
    return Err(JsErrorBox::range_error("could not deserialize value"));
  }

  if let (Some(owner), Some(transferred_array_buffers)) =
    (&owner, transferred_array_buffers)
  {
    for (i, id) in transferred_ids.into_iter().enumerate() {
      match owner.store.take(id) {
        // V8 ends the process for an ArrayBuffer over a shared backing store.
        Some(backing_store) if backing_store.is_shared() => {
          return Err(JsErrorBox::type_error(
            "transferred array buffer is a SharedArrayBuffer",
          ));
        }
        Some(backing_store) => {
          let array_buffer =
            v8::ArrayBuffer::with_backing_store(scope, &backing_store);
          value_deserializer.transfer_array_buffer(id, array_buffer);
          // The array is the caller's, and a write can run its code. One
          // that threw or that a termination stopped leaves that pending,
          // and an error of the op would replace it.
          if transferred_array_buffers
            .set_index(scope, i as u32, array_buffer.into())
            .is_none()
          {
            return Ok(v8::undefined(scope).into());
          }
        }
        None => {
          return Err(JsErrorBox::type_error(
            "transferred array buffer not present in shared_array_buffer_store",
          ));
        }
      }
    }
  }

  v8::tc_scope!(let scope, scope);

  let value = value_deserializer.read_value(scope.get_current_context());
  match value {
    Some(deserialized) => Ok(deserialized),
    // V8's own error, such as a view past the end of its transferred buffer.
    None if scope.has_caught() || scope.has_terminated() => {
      scope.rethrow();
      Ok(v8::undefined(scope).into())
    }
    None => Err(JsErrorBox::range_error("could not deserialize value")),
  }
}

/// Removes the transfer entries of a serialized message that will not be
/// deserialized, such as one a send refused or dropped. An entry already
/// taken is gone, so removing it again does nothing.
#[op2]
pub fn op_discard_transfers<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  #[serde] ids: Vec<u32>,
) {
  let state = JsRuntime::state_from(scope);
  if let Some(store) = &state.shared_array_buffer_store {
    for id in ids {
      store.take(id);
    }
  }
}

/// The cloner a caller gave, refused unless it is a function.
fn cloner_of<'s>(
  cloner: Option<v8::Local<'s, v8::Value>>,
) -> Result<Option<v8::Local<'s, v8::Function>>, JsErrorBox> {
  cloner
    .map(|cloner| {
      v8::Local::<v8::Function>::try_from(cloner)
        .map_err(|_| JsErrorBox::type_error("Invalid host object cloner"))
    })
    .transpose()
}

// Specialized op for `structuredClone` API called with no `options` argument.
// Reentrant: the serialization runs the getters of the value.
// `error_callback` throws the error of a value that cannot be cloned, so the
// caller can tell it from an error a getter of the value threw.
// `host_object_cloner` answers, for each cloneable host object, its index in
// `clones`, the array the deserialization reads the clones from.
#[op2(reentrant)]
pub fn op_structured_clone<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  value: v8::Local<'s, v8::Value>,
  error_callback: Option<v8::Local<'s, v8::Value>>,
  host_object_cloner: Option<v8::Local<'s, v8::Value>>,
  clones: Option<v8::Local<'s, v8::Value>>,
) -> Result<v8::Local<'s, v8::Value>, JsErrorBox> {
  let host_object_cloner = cloner_of(host_object_cloner)?;
  let clones = clones
    .map(|clones| {
      v8::Local::<v8::Array>::try_from(clones)
        .map_err(|_| JsErrorBox::type_error("clones not an array"))
    })
    .transpose()?;
  let error_callback = match error_callback {
    Some(cb) => Some(
      v8::Local::<v8::Function>::try_from(cb)
        .map_err(|_| JsErrorBox::type_error("Invalid error callback"))?,
    ),
    None => None,
  };
  let key = v8_static_strings::HOST_OBJECT.v8_string(scope).unwrap();
  let symbol = v8::Symbol::for_key(scope, key);
  let host_object_brand = Some(v8::Global::new(scope, symbol));

  // The deserialization below takes the shared buffers the serialization
  // registers, and dropping this removes those a failure left.
  let transfers = TransferEntries::new(scope);
  let serialize_deserialize = Box::new(SerializeDeserialize {
    host_objects: None,
    host_object_cloner,
    error_callback,
    for_storage: false,
    host_object_brand: host_object_brand.clone(),
    transfers,
  });
  let value_serializer = v8::ValueSerializer::new(scope, serialize_deserialize);
  value_serializer.write_header();

  v8::tc_scope!(let scope, scope);

  let ret = value_serializer.write_value(scope.get_current_context(), value);
  if scope.has_caught() || scope.has_terminated() {
    scope.rethrow();
    // Dummy value, this result will be discarded because an error was thrown.
    let v = v8::undefined(scope);
    return Ok(v.into());
  }

  if !matches!(ret, Some(true)) {
    return Err(JsErrorBox::type_error("Failed to serialize response"));
  }

  let vector = value_serializer.release();

  let serialize_deserialize = Box::new(SerializeDeserialize {
    host_objects: clones,
    host_object_cloner: None,
    error_callback: None,
    for_storage: false,
    host_object_brand: host_object_brand.clone(),
    transfers: None,
  });
  let value_deserializer =
    v8::ValueDeserializer::new(scope, serialize_deserialize, &vector);
  let parsed_header = value_deserializer
    .read_header(scope.get_current_context())
    .unwrap_or_default();
  if !parsed_header {
    return Err(JsErrorBox::range_error("could not deserialize value"));
  }

  let value = value_deserializer.read_value(scope.get_current_context());
  match value {
    Some(deserialized) => Ok(deserialized),
    None => Err(JsErrorBox::range_error("could not deserialize value")),
  }
}

#[op2]
pub fn op_get_promise_details<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  promise: v8::Local<'s, v8::Promise>,
) -> v8::Local<'s, v8::Value> {
  let out = v8::Array::new(scope, 2);

  let (i, val) = match promise.state() {
    v8::PromiseState::Pending => {
      (v8::Integer::new(scope, 0), v8::null(scope).into())
    }
    v8::PromiseState::Fulfilled => {
      (v8::Integer::new(scope, 1), promise.result(scope))
    }
    v8::PromiseState::Rejected => {
      (v8::Integer::new(scope, 2), promise.result(scope))
    }
  };

  out.set_index(scope, 0, i.into());
  out.set_index(scope, 1, val);

  out.into()
}

#[op2(fast)]
pub fn op_set_promise_hooks<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  init_hook: v8::Local<'s, v8::Value>,
  before_hook: v8::Local<'s, v8::Value>,
  after_hook: v8::Local<'s, v8::Value>,
  resolve_hook: v8::Local<'s, v8::Value>,
) -> Result<(), crate::error::DataError> {
  let v8_fns = [init_hook, before_hook, after_hook, resolve_hook]
    .into_iter()
    .enumerate()
    .filter(|(_, hook)| !hook.is_undefined())
    .try_fold([None; 4], |mut v8_fns, (i, hook)| {
      let v8_fn = v8::Local::<v8::Function>::try_from(hook)?;
      v8_fns[i] = Some(v8_fn);
      Ok::<_, crate::error::DataError>(v8_fns)
    })?;

  scope.set_promise_hooks(
    v8_fns[0], // init
    v8_fns[1], // before
    v8_fns[2], // after
    v8_fns[3], // resolve
  );

  Ok(())
}

// Based on https://github.com/nodejs/node/blob/1e470510ff74391d7d4ec382909ea8960d2d2fbc/src/node_util.cc
// Copyright Joyent, Inc. and other Node contributors.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit
// persons to whom the Software is furnished to do so, subject to the
// following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
// USE OR OTHER DEALINGS IN THE SOFTWARE.

#[op2]
pub fn op_get_proxy_details<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  proxy: v8::Local<'s, v8::Value>,
) -> v8::Local<'s, v8::Value> {
  let Ok(proxy) = v8::Local::<v8::Proxy>::try_from(proxy) else {
    return v8::null(scope).into();
  };
  let out_array = v8::Array::new(scope, 2);
  let target = proxy.get_target(scope);
  out_array.set_index(scope, 0, target);
  let handler = proxy.get_handler(scope);
  out_array.set_index(scope, 1, handler);
  out_array.into()
}

#[op2]
pub fn op_get_non_index_property_names<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  obj: v8::Local<'s, v8::Value>,
  filter: u32,
) -> Option<v8::Local<'s, v8::Value>> {
  let obj = match v8::Local::<v8::Object>::try_from(obj) {
    Ok(proxy) => proxy,
    Err(_) => return None,
  };

  let mut property_filter = v8::PropertyFilter::ALL_PROPERTIES;
  if filter & 1 == 1 {
    property_filter = property_filter | v8::PropertyFilter::ONLY_WRITABLE
  }
  if filter & 2 == 2 {
    property_filter = property_filter | v8::PropertyFilter::ONLY_ENUMERABLE
  }
  if filter & 4 == 4 {
    property_filter = property_filter | v8::PropertyFilter::ONLY_CONFIGURABLE
  }
  if filter & 8 == 8 {
    property_filter = property_filter | v8::PropertyFilter::SKIP_STRINGS
  }
  if filter & 16 == 16 {
    property_filter = property_filter | v8::PropertyFilter::SKIP_SYMBOLS
  }

  let maybe_names = obj.get_property_names(
    scope,
    v8::GetPropertyNamesArgs {
      mode: v8::KeyCollectionMode::OwnOnly,
      property_filter,
      index_filter: v8::IndexFilter::SkipIndices,
      ..Default::default()
    },
  );

  maybe_names.map(|names| names.into())
}

#[op2]
#[string]
pub fn op_get_constructor_name<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  obj: v8::Local<'s, v8::Value>,
) -> Option<String> {
  let obj = match v8::Local::<v8::Object>::try_from(obj) {
    Ok(proxy) => proxy,
    Err(_) => return None,
  };

  let name = obj.get_constructor_name().to_rust_string_lossy(scope);
  Some(name)
}

// HeapStats stores values from a isolate.get_heap_statistics() call
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryUsage {
  physical_total: usize,
  heap_total: usize,
  heap_used: usize,
  external: usize,
  // TODO: track ArrayBuffers, would require using a custom allocator to track
  // but it's otherwise a subset of external so can be indirectly tracked
  // array_buffers: usize,
}

#[op2]
#[serde]
pub fn op_memory_usage(scope: &mut v8::PinScope<'_, '_>) -> MemoryUsage {
  let s = scope.get_heap_statistics();
  MemoryUsage {
    physical_total: s.total_physical_size(),
    heap_total: s.total_heap_size(),
    heap_used: s.used_heap_size(),
    external: s.external_memory(),
  }
}

#[op2]
pub fn op_get_ext_import_meta_proto<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
) -> v8::Local<'s, v8::Value> {
  let context_state_rc = JsRealm::state_from_scope(scope);
  if let Some(proto) = context_state_rc.ext_import_meta_proto.borrow().clone() {
    v8::Local::new(scope, proto).into()
  } else {
    v8::null(scope).into()
  }
}

#[op2]
pub fn op_set_wasm_streaming_callback(
  scope: &mut v8::PinScope,
  #[global] cb: v8::Global<v8::Function>,
) -> Result<(), JsErrorBox> {
  let context_state_rc = JsRealm::state_from_scope(scope);
  // The callback to pass to the v8 API has to be a unit type, so it can't
  // borrow or move any local variables. Therefore, we're storing the JS
  // callback in a JsRuntimeState slot.
  if context_state_rc.js_wasm_streaming_cb.borrow().is_some() {
    return Err(JsErrorBox::type_error(
      "op_set_wasm_streaming_callback already called",
    ));
  }
  *context_state_rc.js_wasm_streaming_cb.borrow_mut() = Some(cb);

  scope.set_wasm_streaming_callback(|scope, arg, wasm_streaming| {
    let (cb_handle, streaming_rid) = {
      let context_state_rc = JsRealm::state_from_scope(scope);
      let cb_handle = context_state_rc
        .js_wasm_streaming_cb
        .borrow()
        .as_ref()
        .unwrap()
        .clone();
      let state = JsRuntime::state_from(scope);
      let streaming_rid = state
        .op_state
        .borrow_mut()
        .resource_table
        .add(WasmStreamingResource(RefCell::new(wasm_streaming)));
      (cb_handle, streaming_rid)
    };

    let undefined = v8::undefined(scope);
    let rid = serde_v8::to_v8(scope, streaming_rid).unwrap();
    cb_handle
      .open(scope)
      .call(scope, undefined.into(), &[arg, rid]);
  });
  Ok(())
}

// This op is re-entrant as it makes a v8 call. It also cannot be fast because
// we require a JS execution scope.
#[allow(clippy::let_and_return)]
#[op2(nofast, reentrant)]
pub fn op_abort_wasm_streaming(
  state: Rc<RefCell<OpState>>,
  rid: u32,
  error: v8::Local<v8::Value>,
) -> Result<(), ResourceError> {
  // NOTE: v8::WasmStreaming::abort can't be called while `state` is borrowed;
  let wasm_streaming = state
    .borrow_mut()
    .resource_table
    .take::<WasmStreamingResource>(rid)?;

  // At this point there are no clones of Rc<WasmStreamingResource> on the
  // resource table, and no one should own a reference because we're never
  // cloning them. So we can be sure `wasm_streaming` is the only reference.
  match std::rc::Rc::try_unwrap(wasm_streaming) {
    Ok(wsr) => {
      wsr.0.into_inner().abort(Some(error));
    }
    _ => {
      panic!("Couldn't consume WasmStreamingResource.");
    }
  }
  Ok(())
}

// This op calls `op_apply_source_map` re-entrantly.
#[op2(reentrant)]
#[serde]
pub fn op_destructure_error<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  error: v8::Local<'s, v8::Value>,
) -> JsError {
  *JsError::from_v8_exception(scope, error)
}

/// Effectively throw an uncatchable error. This will terminate runtime
/// execution before any more JS code can run, except in the REPL where it
/// should just output the error to the console.
#[op2(fast, reentrant)]
pub fn op_dispatch_exception<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  exception: v8::Local<'s, v8::Value>,
  promise: bool,
) {
  error::dispatch_exception(scope, exception, promise);
}

#[op2]
#[serde]
pub fn op_op_names(scope: &mut v8::PinScope<'_, '_>) -> Vec<String> {
  let state = JsRealm::state_from_scope(scope);
  state
    .op_ctxs
    .iter()
    .map(|o| o.decl.name.to_string())
    .collect()
}

fn write_line_and_col_to_ret_buf(
  ret_buf: &mut [u8],
  line_number: u32,
  column_number: u32,
) {
  ret_buf[0..4].copy_from_slice(&line_number.to_le_bytes());
  ret_buf[4..8].copy_from_slice(&column_number.to_le_bytes());
}

#[op2]
#[string]
pub fn op_current_user_call_site(
  scope: &mut v8::PinScope,
  js_runtime_state: &JsRuntimeState,
  #[buffer] ret_buf: &mut [u8],
) -> String {
  let stack_trace = v8::StackTrace::current_stack_trace(scope, 10).unwrap();
  let frame_count = stack_trace.get_frame_count();
  for i in 0..frame_count {
    let frame = stack_trace.get_frame(scope, i).unwrap();
    if !frame.is_user_javascript() {
      continue;
    }
    let line_number = frame.get_line_number() as u32;
    let column_number = frame.get_column() as u32;
    let (file_name, application) = match frame.get_script_name(scope) {
      Some(name) => {
        let file_name = name.to_rust_string_lossy(scope);
        // TODO: this condition should be configurable. It's a CLI assumption.
        if (!file_name.starts_with("file:")
          || file_name.contains("/node_modules/"))
          && i != frame_count - 1
        {
          continue;
        }
        let application = js_runtime_state
          .source_mapper
          .borrow_mut()
          .apply_source_map(&file_name, line_number, column_number);
        (file_name, application)
      }
      None => {
        if frame.is_eval() {
          ("[eval]".to_string(), SourceMapApplication::Unchanged)
        } else {
          ("[unknown]".to_string(), SourceMapApplication::Unchanged)
        }
      }
    };
    match application {
      SourceMapApplication::Unchanged => {
        write_line_and_col_to_ret_buf(ret_buf, line_number, column_number);
        return file_name;
      }
      SourceMapApplication::LineAndColumn {
        line_number,
        column_number,
      } => {
        write_line_and_col_to_ret_buf(ret_buf, line_number, column_number);
        return file_name;
      }
      SourceMapApplication::LineAndColumnAndFileName {
        line_number,
        column_number,
        file_name,
      } => {
        write_line_and_col_to_ret_buf(ret_buf, line_number, column_number);
        return file_name;
      }
    }
  }

  unreachable!("No stack frames found on stack at all");
}

/// Set a callback which formats exception messages as stored in
/// `JsError::exception_message`. The callback is passed the error value and
/// should return a string or `null`. If no callback is set or the callback
/// returns `null`, the built-in default formatting will be used.
#[op2]
pub fn op_set_format_exception_callback<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
  #[global] cb: v8::Global<v8::Function>,
) -> Option<v8::Local<'s, v8::Value>> {
  let context_state_rc = JsRealm::state_from_scope(scope);
  let old = context_state_rc
    .exception_state
    .js_format_exception_cb
    .borrow_mut()
    .replace(cb);
  let old = old.map(|v| v8::Local::new(scope, &v));
  old.map(|func| func.into())
}

#[op2(fast)]
pub fn op_event_loop_has_more_work(scope: &mut v8::PinScope<'_, '_>) -> bool {
  JsRuntime::has_more_work(scope)
}

#[op2]
pub fn op_get_extras_binding_object<'s, 'i>(
  scope: &mut v8::PinScope<'s, 'i>,
) -> v8::Local<'s, v8::Value> {
  let context = scope.get_current_context();
  context.get_extras_binding_object(scope).into()
}
