//! Persistent VM sessions and zero-copy synchronous host callbacks for low-latency embedders.
//!
//! A [`Session`] keeps a live VM across repeated calls into guest functions ([`Session::call_fn`]),
//! and [`HostFunction::direct`](crate::HostFunction::direct) lets synchronous host functions read
//! and build VM values directly through [`HostCtx`] without deep-copying through [`HostValue`](crate::HostValue).

use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustc_hash::FxHashMap;

use crate::object::{
    ACCESSOR, DEFAULT_FLAGS, ENUMERABLE, FIXED, FROZEN, Kind, NON_EXTENSIBLE, PENDING_STACK,
    SPARSE, WRITABLE,
};
use crate::ops::MAX_ARRAY_LEN;
use crate::run;
use crate::runtime::ProgramOptions;
use crate::strings::{Atom, SYM_LAST};
use crate::value::Value;
use crate::vm::Vm;
use crate::{Code, Diagnostic, DiagnosticKind, HostFunction, Limits, Outcome, Runtime};

/// Largest integer exactly representable in IEEE 754 f64 (2^53 - 1).
const MAX_SAFE_INT: f64 = 9_007_199_254_740_991.0;

/// Default per-call microtask budget for [`Session::drain_jobs`].
const DEFAULT_DRAIN_JOBS_BUDGET: usize = 4096;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

type LocalDirectFn = dyn Fn(&mut HostCtx<'_>, DirectArgs<'_>) -> Result<Val, Val>;

struct LocalFnSlot {
    func: Option<Rc<LocalDirectFn>>,
    generation: u32,
}

#[derive(Default)]
struct SessionStore {
    local_fns: Vec<LocalFnSlot>,
    local_fns_free: Vec<usize>,
    user_data: FxHashMap<TypeId, Rc<RefCell<Box<dyn Any>>>>,
}

thread_local! {
    static SESSION_STORES: RefCell<FxHashMap<u64, SessionStore>> = RefCell::new(FxHashMap::default());
}

#[inline(always)]
fn next_generation(generation: u32) -> u32 {
    let next = generation.wrapping_add(1);
    if next == 0 { 1 } else { next }
}

/// Allocates a unique non-zero id for every `Vm` instance so typed `ValHandle`/`FnHandle` values
/// can never collide across standalone `Runtime::execute` runs or `Session` instances.
pub(crate) fn next_session_id() -> u64 {
    let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    if id == 0 {
        NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
    } else {
        id
    }
}

fn alloc_session_store(id: u64) {
    let _ = SESSION_STORES.try_with(|m| {
        m.borrow_mut().insert(id, SessionStore::default());
    });
}

fn drop_session_store(id: u64) {
    if id != 0 {
        let removed = SESSION_STORES
            .try_with(|m| m.borrow_mut().remove(&id))
            .ok()
            .flatten();
        // Drop outside the RefCell borrow guard so nested Session drops cannot panic.
        drop(removed);
    }
}

/// RAII guard ensuring a newly allocated session store is released if `Session::start` unwinds
/// or returns an error before constructing `Session`.
struct SessionInitGuard {
    session_id: u64,
    active: bool,
}

impl SessionInitGuard {
    fn new(session_id: u64) -> Self {
        Self {
            session_id,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for SessionInitGuard {
    fn drop(&mut self) {
        if self.active {
            drop_session_store(self.session_id);
        }
    }
}

fn store_local_fn(session_id: u64, f: Rc<LocalDirectFn>) -> Option<(usize, u32)> {
    if session_id == 0 {
        return None;
    }
    SESSION_STORES
        .try_with(|m| {
            let mut map = m.borrow_mut();
            let store = map.get_mut(&session_id)?;
            if let Some(idx) = store.local_fns_free.pop() {
                let slot = &mut store.local_fns[idx];
                slot.func = Some(f);
                Some((idx, slot.generation))
            } else {
                let idx = store.local_fns.len();
                store.local_fns.push(LocalFnSlot {
                    func: Some(f),
                    generation: 1,
                });
                Some((idx, 1))
            }
        })
        .ok()
        .flatten()
}

fn get_local_fn(session_id: u64, idx: usize, generation: u32) -> Option<Rc<LocalDirectFn>> {
    if session_id == 0 || generation == 0 {
        return None;
    }
    SESSION_STORES
        .try_with(|m| {
            m.borrow()
                .get(&session_id)
                .and_then(|s| s.local_fns.get(idx))
                .filter(|slot| slot.generation == generation)
                .and_then(|slot| slot.func.as_ref())
                .cloned()
        })
        .ok()
        .flatten()
}

/// Releases a session-local closure slot when its JS wrapper object is swept by GC.
pub(crate) fn release_local_fn(session_id: u64, idx: usize, generation: u32) {
    if session_id == 0 || generation == 0 {
        return;
    }
    let dropped = SESSION_STORES
        .try_with(|m| {
            let mut map = m.borrow_mut();
            let store = map.get_mut(&session_id)?;
            let slot = store.local_fns.get_mut(idx)?;
            if slot.generation != generation {
                return None;
            }
            let old = slot.func.take()?;
            slot.generation = next_generation(slot.generation);
            store.local_fns_free.push(idx);
            Some(old)
        })
        .ok()
        .flatten();
    // Drop outside the RefCell borrow guard in case captured state drops a Session.
    drop(dropped);
}

fn store_set_user_data<T: 'static>(session_id: u64, val: T) {
    if session_id == 0 {
        return;
    }
    let previous = SESSION_STORES
        .try_with(|m| {
            m.borrow_mut().get_mut(&session_id).and_then(|store| {
                store
                    .user_data
                    .insert(TypeId::of::<T>(), Rc::new(RefCell::new(Box::new(val))))
            })
        })
        .ok()
        .flatten();
    // Drop replaced user data outside the RefCell borrow guard.
    drop(previous);
}

fn store_get_cell<T: 'static>(session_id: u64) -> Option<Rc<RefCell<Box<dyn Any>>>> {
    if session_id == 0 {
        return None;
    }
    SESSION_STORES
        .try_with(|m| {
            m.borrow()
                .get(&session_id)
                .and_then(|s| s.user_data.get(&TypeId::of::<T>()))
                .cloned()
        })
        .ok()
        .flatten()
}

#[inline(always)]
fn normalize_hole(v: Value) -> Val {
    if matches!(v, Value::Uninit) {
        Val::UNDEFINED
    } else {
        Val(v)
    }
}

#[inline]
fn lookup_atom(vm: &Vm, name: &str) -> Option<Atom> {
    if !crate::strings::has_mark(name) {
        vm.atoms.lookup(name)
    } else {
        let carrier = crate::strings::external_text(name.to_owned());
        vm.atoms.lookup(&carrier)
    }
}

#[inline]
fn lookup_global_by_key(vm: &Vm, key: Key) -> Option<Val> {
    if let Some(v) = vm.global_map.get(&key.0).copied() {
        return (!matches!(v, Value::Uninit)).then_some(Val(v));
    }
    vm.global_names
        .iter()
        .position(|&a| a == key.0)
        .and_then(|i| vm.globals.get(i).copied())
        .filter(|v| !matches!(v, Value::Uninit))
        .map(Val)
}

#[inline]
fn lookup_global(vm: &Vm, name: &str) -> Option<Val> {
    let atom = lookup_atom(vm, name)?;
    lookup_global_by_key(vm, Key(atom))
}

/// A lightweight, `Copy` handle to a JS value inside a live VM.
///
/// **GC lifetime:** An unpinned `Val` is only valid until the next JS call or GC step
/// ([`Session::call_fn`], [`Session::call_val`], [`HostCtx::call_fn_val`], [`Session::drain_jobs`],
/// [`Session::gc_step`], or [`Session::collect_garbage`]). To keep a value alive across calls or
/// collection cycles, pin it with [`Session::pin_val`] / [`HostCtx::pin_val`] ([`ValHandle`]) or
/// [`Session::pin_fn`] / [`HostCtx::pin_fn`] ([`FnHandle`]).
#[derive(Clone, Copy, Debug)]
pub struct Val(pub(crate) Value);

impl Val {
    pub const UNDEFINED: Val = Val(Value::Undef);
    pub const NULL: Val = Val(Value::Null);

    #[inline(always)]
    pub const fn bool(b: bool) -> Self {
        Val(Value::Bool(b))
    }

    #[inline(always)]
    pub const fn num(n: f64) -> Self {
        Val(Value::Num(n))
    }

    #[inline(always)]
    pub const fn is_undefined(self) -> bool {
        matches!(self.0, Value::Undef | Value::Uninit)
    }

    #[inline(always)]
    pub const fn is_null(self) -> bool {
        matches!(self.0, Value::Null)
    }

    #[inline(always)]
    pub const fn is_nullish(self) -> bool {
        matches!(self.0, Value::Undef | Value::Uninit | Value::Null)
    }

    #[inline(always)]
    pub const fn is_bool(self) -> bool {
        matches!(self.0, Value::Bool(_))
    }

    #[inline(always)]
    pub const fn is_num(self) -> bool {
        matches!(self.0, Value::Num(_))
    }

    #[inline(always)]
    pub const fn is_str(self) -> bool {
        matches!(self.0, Value::Str(_))
    }

    #[inline(always)]
    pub const fn is_obj_ref(self) -> bool {
        matches!(self.0, Value::Obj(_))
    }

    #[inline(always)]
    pub const fn as_bool(self) -> Option<bool> {
        match self.0 {
            Value::Bool(b) => Some(b),
            _ => None,
        }
    }

    #[inline(always)]
    pub const fn as_f64(self) -> Option<f64> {
        match self.0 {
            Value::Num(n) => Some(n),
            _ => None,
        }
    }

    /// Returns the integer value when this is a finite whole number within `0..=u32::MAX`.
    #[inline(always)]
    pub fn as_u32(self) -> Option<u32> {
        match self.0 {
            Value::Num(n)
                if n.is_finite() && n.fract() == 0.0 && (0.0..=u32::MAX as f64).contains(&n) =>
            {
                Some(n as u32)
            }
            _ => None,
        }
    }

    /// Returns the integer value when this is a finite whole number within `i32::MIN..=i32::MAX`.
    #[inline(always)]
    pub fn as_i32(self) -> Option<i32> {
        match self.0 {
            Value::Num(n)
                if n.is_finite()
                    && n.fract() == 0.0
                    && (i32::MIN as f64..=i32::MAX as f64).contains(&n) =>
            {
                Some(n as i32)
            }
            _ => None,
        }
    }

    /// Returns the integer value when this is a finite whole number within IEEE 754 safe integer range.
    #[inline(always)]
    pub fn as_i64(self) -> Option<i64> {
        match self.0 {
            Value::Num(n) if n.is_finite() && n.fract() == 0.0 && n.abs() <= MAX_SAFE_INT => {
                Some(n as i64)
            }
            _ => None,
        }
    }
}

impl From<bool> for Val {
    #[inline(always)]
    fn from(b: bool) -> Self {
        Val::bool(b)
    }
}

impl From<f64> for Val {
    #[inline(always)]
    fn from(n: f64) -> Self {
        Val::num(n)
    }
}

impl From<u32> for Val {
    #[inline(always)]
    fn from(n: u32) -> Self {
        Val::num(n as f64)
    }
}

impl From<i32> for Val {
    #[inline(always)]
    fn from(n: i32) -> Self {
        Val::num(n as f64)
    }
}

impl From<i64> for Val {
    #[inline(always)]
    fn from(n: i64) -> Self {
        Val::num(n as f64)
    }
}

impl From<usize> for Val {
    #[inline(always)]
    fn from(n: usize) -> Self {
        Val::num(n as f64)
    }
}

/// A pre-interned, permanently GC-rooted property key for zero-allocation object reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Key(pub(crate) Atom);

impl Key {
    #[inline(always)]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// A GC-rooted, session-scoped, generation-tagged handle to a callable guest function inside a [`Session`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FnHandle {
    session_id: u64,
    idx: u32,
    generation: u32,
}

impl FnHandle {
    #[inline(always)]
    pub const fn raw(self) -> u64 {
        ((self.generation as u64) << 32) | (self.idx as u64)
    }
}

/// A GC-rooted, session-scoped, generation-tagged handle to an arbitrary JS value inside a [`Session`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ValHandle {
    session_id: u64,
    idx: u32,
    generation: u32,
}

impl ValHandle {
    #[inline(always)]
    pub const fn raw(self) -> u64 {
        ((self.generation as u64) << 32) | (self.idx as u64)
    }
}

/// Borrowed arguments passed to a [`HostFunction::direct`](crate::HostFunction::direct) callback.
#[derive(Clone, Copy)]
pub struct DirectArgs<'a> {
    this: Value,
    args: &'a [Value],
}

impl<'a> DirectArgs<'a> {
    #[inline(always)]
    pub(crate) fn with_this(this: Value, args: &'a [Value]) -> Self {
        Self { this, args }
    }

    /// The `this` receiver of the call (with `Value::Uninit` normalized to [`Val::UNDEFINED`]).
    #[inline(always)]
    pub fn this(&self) -> Val {
        normalize_hole(self.this)
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.args.len()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.args.is_empty()
    }

    /// The argument at `index`, or [`Val::UNDEFINED`] if out of range.
    #[inline(always)]
    pub fn get(&self, index: usize) -> Val {
        normalize_hole(self.args.get(index).copied().unwrap_or(Value::Undef))
    }
}

/// Borrowed view into a live VM for zero-copy value inspection and construction.
pub struct HostCtx<'a> {
    vm: &'a mut Vm,
}

impl<'a> HostCtx<'a> {
    #[inline(always)]
    pub(crate) fn new(vm: &'a mut Vm) -> Self {
        Self { vm }
    }

    /// Interns a property name WITHOUT permanently rooting it in `Vm::host_atoms`.
    #[inline]
    pub(crate) fn intern_key(&mut self, name: &str) -> Key {
        let atom = if !crate::strings::has_mark(name) {
            self.vm.atoms.intern(name)
        } else {
            let carrier = crate::strings::external_text(name.to_owned());
            self.vm.atoms.intern(&carrier)
        };
        Key(atom)
    }

    /// Interns a property name once and permanently roots it for the lifetime of the VM so GC never
    /// reclaims it. Ideal for fixed property/event keys cached by the embedder.
    #[inline]
    pub fn key(&mut self, name: &str) -> Key {
        let key = self.intern_key(name);
        let roots = self.vm.host_roots_mut();
        if roots.host_atom_set.insert(key.0) {
            roots.host_atoms.push(key.0);
        }
        key
    }

    /// Returns the decoded UTF-8 text of an interned [`Key`], or `""` if the key is invalid.
    #[inline]
    pub fn key_name(&self, key: Key) -> Cow<'_, str> {
        self.vm
            .atoms
            .text_opt(key.0)
            .map(crate::strings::host_text)
            .unwrap_or(Cow::Borrowed(""))
    }

    /// Whether `v` is a live JS Array.
    #[inline(always)]
    pub fn is_array(&self, v: Val) -> bool {
        let Value::Obj(id) = v.0 else {
            return false;
        };
        self.vm
            .live_obj(id)
            .is_some_and(|o| matches!(o.kind, Kind::Array(_)))
    }

    /// Whether `v` is a live non-null, non-array, non-callable, non-bytes JS object.
    #[inline(always)]
    pub fn is_object(&self, v: Val) -> bool {
        let Value::Obj(id) = v.0 else {
            return false;
        };
        let Some(obj) = self.vm.live_obj(id) else {
            return false;
        };
        !obj.is_callable() && !matches!(obj.kind, Kind::Array(_) | Kind::Bytes(_))
    }

    /// Whether `v` is a live plain ordinary JS object (`{}`).
    #[inline(always)]
    pub fn is_plain_object(&self, v: Val) -> bool {
        let Value::Obj(id) = v.0 else {
            return false;
        };
        self.vm
            .live_obj(id)
            .is_some_and(|o| matches!(o.kind, Kind::Ordinary))
    }

    /// Whether `v` is a live callable JS function.
    #[inline(always)]
    pub fn is_fn(&self, v: Val) -> bool {
        let Value::Obj(id) = v.0 else {
            return false;
        };
        self.vm.live_obj(id).is_some_and(|o| o.is_callable())
    }

    /// Whether `v` is a live `Uint8Array`, `Buffer`, `ArrayBuffer`, or other typed array.
    #[inline(always)]
    pub fn is_bytes(&self, v: Val) -> bool {
        let Value::Obj(id) = v.0 else {
            return false;
        };
        self.vm
            .live_obj(id)
            .is_some_and(|o| matches!(o.kind, Kind::Bytes(_)))
    }

    /// Human-readable JS type name of `v` for diagnostics.
    pub fn type_name(&self, v: Val) -> &'static str {
        match v.0 {
            Value::Undef | Value::Uninit => "undefined",
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Num(_) => "number",
            Value::Str(_) => "string",
            Value::Sym(_) => "symbol",
            Value::Big(_) => "bigint",
            Value::Obj(id) => {
                let Some(obj) = self.vm.live_obj(id) else {
                    return "undefined";
                };
                if obj.is_callable() {
                    "function"
                } else {
                    match &obj.kind {
                        Kind::Array(_) => "array",
                        Kind::Bytes(b) => b.elem.name(),
                        _ => "object",
                    }
                }
            }
        }
    }

    /// Returns the heap object id of `v`, if it is a live heap object.
    #[inline(always)]
    pub fn obj_id(&self, v: Val) -> Option<u32> {
        let Value::Obj(id) = v.0 else {
            return None;
        };
        self.vm.live_obj(id).map(|_| id)
    }

    /// Whether `v` is a live frozen JS object (`Object.freeze(...)`).
    #[inline(always)]
    pub fn obj_is_frozen(&self, v: Val) -> bool {
        let Value::Obj(id) = v.0 else {
            return false;
        };
        self.vm.live_obj(id).is_some_and(|o| o.flags & FROZEN != 0)
    }

    /// Borrows a JS string value directly as `&str` when it is live, well-formed UTF-8 without carrier marks.
    #[inline(always)]
    pub fn as_str(&self, v: Val) -> Option<&str> {
        let Value::Str(s) = v.0 else {
            return None;
        };
        let text = self.vm.atoms.get_opt(s)?;
        if crate::strings::has_mark(text) {
            None
        } else {
            Some(text)
        }
    }

    /// Converts a JS string value to an owned UTF-8 `String` (decoding any carrier marks lossily).
    pub fn to_string_lossy(&self, v: Val) -> Option<String> {
        let Value::Str(s) = v.0 else {
            return None;
        };
        let text = self.vm.atoms.get_opt(s)?;
        Some(crate::strings::host_text(text).into_owned())
    }

    /// Formats a JS value purely from heap inspection without ever invoking user JS
    /// (`toString`, `valueOf`, `[Symbol.toPrimitive]`, or property getters).
    fn format_val_safe(&self, v: Value) -> String {
        match v {
            Value::Undef | Value::Uninit => "undefined".to_owned(),
            Value::Null => "null".to_owned(),
            Value::Bool(b) => if b { "true" } else { "false" }.to_owned(),
            Value::Num(n) => crate::value::num_to_string(n),
            Value::Str(s) => self
                .vm
                .atoms
                .get_opt(s)
                .map(|t| crate::strings::host_text(t).into_owned())
                .unwrap_or_default(),
            Value::Sym(s) => crate::ops::symbol_text(s).to_owned(),
            Value::Big(id) => format!("{}n", self.vm.big_text(id)),
            Value::Obj(id) => {
                let Some(obj) = self.vm.live_obj(id) else {
                    return "undefined".to_owned();
                };
                let name = self.read_data_str_prop(id, self.vm.names.name);
                let message = self.read_data_str_prop(id, self.vm.names.message);
                let is_err = matches!(obj.kind, Kind::Error(_));
                if is_err || message.is_some() {
                    let name = name.unwrap_or_else(|| "Error".to_owned());
                    let msg = message.unwrap_or_default();
                    return match (name.is_empty(), msg.is_empty()) {
                        (false, false) => format!("{name}: {msg}"),
                        (false, true) => name,
                        (true, false) => msg,
                        (true, true) => "Error".to_owned(),
                    };
                }
                format!("[{}]", self.type_name(Val(v)))
            }
        }
    }

    /// Reads a primitive data property along the prototype chain (bounded depth) without invoking getters.
    fn read_data_str_prop(&self, mut id: u32, key: Atom) -> Option<String> {
        for _ in 0..16 {
            let obj = self.vm.live_obj(id)?;
            if let Some(p) = obj.props.prop(key) {
                if p.flags & ACCESSOR != 0 {
                    return None;
                }
                return match p.value() {
                    Value::Str(s) => self
                        .vm
                        .atoms
                        .get_opt(s)
                        .map(|t| crate::strings::host_text(t).into_owned()),
                    Value::Num(n) => Some(crate::value::num_to_string(n)),
                    Value::Bool(b) => Some(if b { "true" } else { "false" }.to_owned()),
                    _ => None,
                };
            }
            let Some(proto) = obj.proto else {
                break;
            };
            id = proto;
        }
        None
    }

    /// Allocates a JS string directly in the VM's string arena.
    #[inline]
    pub fn new_str(&mut self, s: &str) -> Val {
        if !crate::strings::has_mark(s) {
            Val(self.vm.string_of_str(s))
        } else {
            Val(self
                .vm
                .string_val(crate::strings::external_text(s.to_owned())))
        }
    }

    /// Builds an object with its initial fields in one allocation, deduplicating repeated keys
    /// (last value wins) so `Object.keys` never observes duplicate entries.
    #[inline]
    pub fn new_object_with(&mut self, fields: &[(Key, Val)]) -> Val {
        let proto = self.vm.realm.object_proto;
        let mut props = crate::object::Props::default();
        if !fields.is_empty() {
            props.reserve_exact(fields.len());
        }
        for &(k, v) in fields {
            if self.vm.atoms.text_opt(k.0).is_none() {
                continue;
            }
            let v = self.vm.sanitize_val(v.0);
            self.vm.gc_shade_atom(k.0);
            self.vm.gc_shade(v);
            props.insert(k.0, v, DEFAULT_FLAGS);
        }
        let prop_count = props.items.len() as u64;
        if prop_count > 0 {
            self.vm
                .charge_heap(crate::heap::PROPERTY_BYTES * prop_count);
        }
        let mut obj = crate::object::Obj::new(Some(proto), Kind::Ordinary);
        obj.props = props;
        let id = self.vm.alloc(obj);
        Val(Value::Obj(id))
    }

    /// Creates a plain JS object with property storage pre-reserved for `capacity` fields.
    #[inline]
    pub fn new_object(&mut self, capacity: usize) -> Val {
        let id = self.vm.new_object();
        if capacity > 0
            && let Some(obj) = self.vm.live_obj_mut(id)
        {
            obj.props.reserve_exact(capacity);
        }
        Val(Value::Obj(id))
    }

    /// Appends or updates a property on a JS object while preserving object invariants (no duplicate
    /// keys, respects frozen/non-writable/non-extensible flags, and charges the heap meter).
    #[inline]
    pub fn obj_push_new(&mut self, obj: Val, key: Key, val: Val) {
        self.obj_set(obj, key, val);
    }

    /// Sets a property on an object by pre-interned [`Key`], respecting JS object invariants
    /// (frozen/non-extensible/non-writable guards, resetting stale `ACCESSOR`/`PENDING_STACK` flags,
    /// and array index synchronization).
    #[inline]
    pub fn obj_set(&mut self, obj: Val, key: Key, val: Val) {
        let Value::Obj(id) = obj.0 else {
            return;
        };
        if self.vm.atoms.text_opt(key.0).is_none() {
            return;
        }
        let Some(target) = self.vm.live_obj(id) else {
            return;
        };
        let obj_flags = target.flags;
        if obj_flags & FROZEN != 0 {
            return;
        }
        let is_array = matches!(target.kind, Kind::Array(_));
        let val = self.vm.sanitize_val(val.0);
        self.vm.gc_shade_atom(key.0);
        self.vm.gc_shade(val);

        if is_array {
            if key.0 == self.vm.names.length {
                return;
            }
            if let Some(index) = self.vm.atoms.index(key.0) {
                let i = index as usize;
                let lk = self.vm.names.length;
                if obj_flags & SPARSE == 0 {
                    let cur_len = match &self.vm.heap[id as usize].kind {
                        Kind::Array(items) => items.len(),
                        _ => 0,
                    };
                    if i < cur_len {
                        if let Some(o) = self.vm.live_obj_mut(id)
                            && let Kind::Array(items) = &mut o.kind
                        {
                            items[i] = val;
                        }
                        return;
                    }
                    if obj_flags & NON_EXTENSIBLE != 0 {
                        return;
                    }
                    if i < MAX_ARRAY_LEN {
                        let grown = i + 1 - cur_len;
                        if let Some(o) = self.vm.live_obj_mut(id)
                            && let Kind::Array(items) = &mut o.kind
                        {
                            items.resize(i, Value::Uninit);
                            items.push(val);
                        }
                        self.vm
                            .charge_heap(crate::heap::ELEMENT_BYTES * grown as u64);
                        return;
                    }
                    let len = cur_len.max(i + 1);
                    if let Some(o) = self.vm.live_obj_mut(id) {
                        o.flags |= SPARSE;
                        o.props.insert(key.0, val, DEFAULT_FLAGS);
                        o.props.insert(lk, Value::Num(len as f64), 0);
                    }
                    self.vm.charge_heap(crate::heap::PROPERTY_BYTES);
                    return;
                }
                let cur_len = self.vm.array_len(id);
                if let Some(o) = self.vm.live_obj_mut(id) {
                    if let Kind::Array(items) = &mut o.kind
                        && i < items.len()
                    {
                        items[i] = val;
                        return;
                    }
                    if let Some(pos) = o.props.find(key.0) {
                        let pf = o.props.items[pos].flags;
                        if pf & ACCESSOR != 0 {
                            if pf & FIXED != 0 {
                                return;
                            }
                            o.props.items[pos].set_value(val);
                            o.props.items[pos].flags = DEFAULT_FLAGS;
                        } else {
                            if pf & WRITABLE == 0 {
                                return;
                            }
                            o.props.items[pos].set_value(val);
                            o.props.items[pos].flags = pf & !PENDING_STACK;
                        }
                        return;
                    }
                    if obj_flags & NON_EXTENSIBLE != 0 {
                        return;
                    }
                    o.props.push_new(key.0, val, DEFAULT_FLAGS);
                    if i >= cur_len {
                        o.props.insert(lk, Value::Num((i + 1) as f64), 0);
                    }
                }
                self.vm.charge_heap(crate::heap::PROPERTY_BYTES);
                return;
            }
        }

        let mut added = false;
        if let Some(o) = self.vm.live_obj_mut(id) {
            if let Some(pos) = o.props.find(key.0) {
                let pf = o.props.items[pos].flags;
                if pf & ACCESSOR != 0 {
                    if pf & FIXED != 0 {
                        return;
                    }
                    o.props.items[pos].set_value(val);
                    o.props.items[pos].flags = DEFAULT_FLAGS;
                } else {
                    if pf & WRITABLE == 0 {
                        return;
                    }
                    o.props.items[pos].set_value(val);
                    o.props.items[pos].flags = pf & !PENDING_STACK;
                }
            } else {
                if o.flags & NON_EXTENSIBLE != 0 {
                    return;
                }
                o.props.push_new(key.0, val, DEFAULT_FLAGS);
                added = true;
            }
        }
        if added {
            self.vm.charge_heap(crate::heap::PROPERTY_BYTES);
        }
    }

    /// Sets a property on an object by string name without permanently rooting the key atom in
    /// `Vm::host_atoms`.
    #[inline]
    pub fn obj_set_str(&mut self, obj: Val, name: &str, val: Val) {
        let key = self.intern_key(name);
        self.obj_set(obj, key, val);
    }

    /// Reads an own data property on an object by pre-interned [`Key`].
    #[inline(always)]
    pub fn obj_get(&self, obj: Val, key: Key) -> Option<Val> {
        let Value::Obj(id) = obj.0 else {
            return None;
        };
        let o = self.vm.live_obj(id)?;
        let prop = o.props.prop(key.0)?;
        if prop.flags & ACCESSOR != 0 {
            return None;
        }
        Some(Val(prop.value()))
    }

    /// Reads an own numeric property on an object by pre-interned [`Key`].
    #[inline(always)]
    pub fn obj_get_f64(&self, obj: Val, key: Key) -> Option<f64> {
        self.obj_get(obj, key).and_then(Val::as_f64)
    }

    /// Reads an own string property on an object by pre-interned [`Key`].
    #[inline(always)]
    pub fn obj_get_str(&self, obj: Val, key: Key) -> Option<&str> {
        let v = self.obj_get(obj, key)?;
        self.as_str(v)
    }

    /// Visits every own enumerable string-keyed data property of `obj` in insertion order
    /// (skipping symbol keys and accessor properties).
    #[inline]
    pub fn obj_for_each(&self, obj: Val, mut f: impl FnMut(&str, Val)) -> bool {
        let Value::Obj(id) = obj.0 else {
            return false;
        };
        let Some(o) = self.vm.live_obj(id) else {
            return false;
        };
        for prop in o.props.items.iter() {
            if prop.key <= SYM_LAST || prop.flags & ENUMERABLE == 0 || prop.flags & ACCESSOR != 0 {
                continue;
            }
            let Some(raw) = self.vm.atoms.text_opt(prop.key) else {
                continue;
            };
            if !crate::strings::has_mark(raw) {
                f(raw, Val(prop.value()));
            } else {
                let decoded = crate::strings::host_text(raw);
                f(&decoded, Val(prop.value()));
            }
        }
        true
    }

    /// Visits every own enumerable string-keyed data property of `obj` in insertion order,
    /// passing `Some(Key)` when the property key is permanently rooted via [`HostCtx::key`] and
    /// `None` for unrooted dynamic keys (so an unrooted `Key` can never escape).
    #[inline]
    pub fn obj_for_each_key(&self, obj: Val, mut f: impl FnMut(Option<Key>, &str, Val)) -> bool {
        let Value::Obj(id) = obj.0 else {
            return false;
        };
        let Some(o) = self.vm.live_obj(id) else {
            return false;
        };
        for prop in o.props.items.iter() {
            if prop.key <= SYM_LAST || prop.flags & ENUMERABLE == 0 || prop.flags & ACCESSOR != 0 {
                continue;
            }
            let Some(raw) = self.vm.atoms.text_opt(prop.key) else {
                continue;
            };
            let rooted_key = self
                .vm
                .host_roots
                .as_deref()
                .is_some_and(|r| r.host_atom_set.contains(&prop.key))
                .then_some(Key(prop.key));
            if !crate::strings::has_mark(raw) {
                f(rooted_key, raw, Val(prop.value()));
            } else {
                let decoded = crate::strings::host_text(raw);
                f(rooted_key, &decoded, Val(prop.value()));
            }
        }
        true
    }

    /// Creates a dense JS array pre-allocated for `capacity` elements.
    #[inline]
    pub fn new_array(&mut self, capacity: usize) -> Val {
        Val(self.vm.new_array(Vec::with_capacity(capacity)))
    }

    /// Appends an element to a JS array (handles both dense and sparse arrays, guards frozen /
    /// non-extensible / max JS array length, and charges the heap meter).
    #[inline]
    pub fn array_push(&mut self, arr: Val, val: Val) {
        let Value::Obj(id) = arr.0 else {
            return;
        };
        let Some(obj) = self.vm.live_obj(id) else {
            return;
        };
        if !matches!(obj.kind, Kind::Array(_)) || obj.flags & (FROZEN | NON_EXTENSIBLE) != 0 {
            return;
        }
        let len = self.vm.array_len(id);
        if len >= u32::MAX as usize {
            return;
        }
        let is_sparse = obj.flags & SPARSE != 0;
        let val = self.vm.sanitize_val(val.0);
        self.vm.gc_shade(val);
        if !is_sparse {
            if len < MAX_ARRAY_LEN {
                if let Some(o) = self.vm.live_obj_mut(id)
                    && let Kind::Array(items) = &mut o.kind
                {
                    items.push(val);
                }
                self.vm.charge_heap(crate::heap::ELEMENT_BYTES);
                return;
            }
            let key = self.intern_key(&len.to_string()).0;
            let lk = self.vm.names.length;
            if let Some(o) = self.vm.live_obj_mut(id) {
                o.flags |= SPARSE;
                o.props.insert(key, val, DEFAULT_FLAGS);
                o.props.insert(lk, Value::Num((len + 1) as f64), 0);
            }
            self.vm.charge_heap(crate::heap::PROPERTY_BYTES);
            return;
        }
        let key = self.intern_key(&len.to_string()).0;
        let lk = self.vm.names.length;
        if let Some(o) = self.vm.live_obj_mut(id) {
            o.props.insert(key, val, DEFAULT_FLAGS);
            o.props.insert(lk, Value::Num((len + 1) as f64), 0);
        }
        self.vm.charge_heap(crate::heap::PROPERTY_BYTES);
    }

    /// Returns the logical length of a JS array (handles both dense and sparse arrays).
    #[inline(always)]
    pub fn array_len(&self, arr: Val) -> Option<usize> {
        let Value::Obj(id) = arr.0 else {
            return None;
        };
        let obj = self.vm.live_obj(id)?;
        if !matches!(obj.kind, Kind::Array(_)) {
            return None;
        }
        Some(self.vm.array_len(id))
    }

    /// Reads an element from a JS array without copying the array (handles both dense and sparse arrays).
    /// Holes within `0..len` read as [`Val::UNDEFINED`]; out-of-range indices return `None`.
    #[inline]
    pub fn array_get(&self, arr: Val, index: usize) -> Option<Val> {
        let Value::Obj(id) = arr.0 else {
            return None;
        };
        let obj = self.vm.live_obj(id)?;
        let Kind::Array(items) = &obj.kind else {
            return None;
        };
        if obj.flags & SPARSE == 0 {
            return items.get(index).copied().map(normalize_hole);
        }
        let len = self.vm.array_len(id);
        if index >= len {
            return None;
        }
        if let Some(&v) = items.get(index)
            && !matches!(v, Value::Uninit)
        {
            return Some(Val(v));
        }
        let key_str = index.to_string();
        if let Some(atom) = self.vm.atoms.lookup(&key_str)
            && let Some(prop) = obj.props.prop(atom)
            && prop.flags & ACCESSOR == 0
        {
            return Some(normalize_hole(prop.value()));
        }
        Some(Val::UNDEFINED)
    }

    /// Calls `f` with each element of a JS array.
    ///
    /// For dense arrays, visits every slot `0..len` without allocating (holes yield
    /// [`Val::UNDEFINED`]). For sparse arrays, visits every populated data element in ascending
    /// index order (dense prefix + sparse tail, skipping accessor properties) in O(populated) time.
    #[inline]
    pub fn array_for_each(&self, arr: Val, mut f: impl FnMut(Val)) -> bool {
        let Value::Obj(id) = arr.0 else {
            return false;
        };
        let Some(obj) = self.vm.live_obj(id) else {
            return false;
        };
        let Kind::Array(items) = &obj.kind else {
            return false;
        };
        if obj.flags & SPARSE == 0 {
            for &item in items {
                f(normalize_hole(item));
            }
            return true;
        }
        for &item in items {
            if !matches!(item, Value::Uninit) {
                f(Val(item));
            }
        }
        let mut tail: Vec<(usize, Value)> = obj
            .props
            .items
            .iter()
            .filter(|p| p.flags & ACCESSOR == 0)
            .filter_map(|p| Some((self.vm.atoms.index(p.key)? as usize, p.value())))
            .collect();
        tail.sort_unstable_by_key(|(i, _)| *i);
        for (_, item) in tail {
            if !matches!(item, Value::Uninit) {
                f(Val(item));
            }
        }
        true
    }

    /// Borrows the raw bytes of a `Uint8Array`, `Buffer`, `ArrayBuffer`, or other typed array.
    #[inline]
    pub fn as_bytes(&self, v: Val) -> Option<&[u8]> {
        let Value::Obj(id) = v.0 else {
            return None;
        };
        let obj = self.vm.live_obj(id)?;
        match &obj.kind {
            Kind::Bytes(b) => Some(b.data(self.vm)),
            _ => None,
        }
    }

    /// Creates a new `Uint8Array` holding a copy of `bytes`.
    #[inline]
    pub fn new_bytes(&mut self, bytes: &[u8]) -> Val {
        Val(crate::builtins::bytes::new_bytes(
            self.vm,
            bytes.to_vec(),
            false,
        ))
    }

    /// Wraps a synchronous direct [`HostFunction`] into a callable JS function value inside this VM.
    #[inline]
    pub fn new_direct_fn(&mut self, f: HostFunction) -> Val {
        Val(crate::host::wrap_direct(self.vm, f))
    }

    /// Wraps a thread-local (`!Send`) direct callback into a callable JS function owned by this [`Session`].
    /// Reclaimed automatically when the returned JS function becomes unreachable and is swept by GC.
    pub fn new_local_fn<F>(&mut self, name: &str, f: F) -> Val
    where
        F: Fn(&mut HostCtx<'_>, DirectArgs<'_>) -> Result<Val, Val> + 'static,
    {
        let session_id = self.vm.session_id;
        let slot_info = store_local_fn(session_id, Rc::new(f));
        let local_slot = slot_info.map(|(i, g)| (session_id, i, g));
        let hf = HostFunction::direct(move |ctx, args| {
            let Some((i, generation)) = slot_info else {
                return Err(ctx.error("local host function requires an active Session"));
            };
            if ctx.vm.session_id != session_id {
                return Err(ctx.error("session local host function called from wrong Session"));
            }
            let Some(func) = get_local_fn(session_id, i, generation) else {
                return Err(ctx.error("session local host function is no longer alive"));
            };
            func(ctx, args)
        })
        .named(name);
        Val(crate::host::wrap_direct_with_local(self.vm, hf, local_slot))
    }

    /// Calls a JS function value synchronously from inside a direct host function (re-entrant).
    #[inline]
    pub fn call_fn_val(&mut self, f: Val, this: Val, args: &[Val]) -> Result<Val, Val> {
        let mut cached = self.vm.native_proto.clone();
        self.vm
            .call_direct(&f.0, this.0, args, &mut cached)
            .map(|s| Val(s.get()))
            .map_err(|e| Val(e.get()))
    }

    fn alloc_pin(&mut self, v: Value) -> (u32, u32) {
        let v = self.vm.sanitize_val(v);
        // Write barrier: incremental GC has no atomic remark pass, so a white value newly stored
        // into `HostRoots::pinned` while marking is in progress must be shaded immediately.
        self.vm.gc_shade(v);
        let roots = self.vm.host_roots_mut();
        if let Some(idx) = roots.pinned_free.pop() {
            let slot = &mut roots.pinned[idx as usize];
            slot.value = Some(v);
            (idx, slot.generation)
        } else {
            let idx = roots.pinned.len() as u32;
            roots.pinned.push(crate::vm::PinSlot {
                value: Some(v),
                generation: 1,
            });
            (idx, 1)
        }
    }

    fn free_pin(&mut self, idx: u32, generation: u32) {
        if generation == 0 {
            return;
        }
        let Some(roots) = self.vm.host_roots.as_deref_mut() else {
            return;
        };
        if let Some(slot) = roots.pinned.get_mut(idx as usize)
            && slot.value.is_some()
            && slot.generation == generation
        {
            slot.value = None;
            slot.generation = next_generation(slot.generation);
            roots.pinned_free.push(idx);
        }
    }

    /// Pins a callable guest value so it stays rooted across GC cycles and can be invoked via [`Session::call_fn`].
    pub fn pin_fn(&mut self, v: Val) -> Option<FnHandle> {
        let Value::Obj(id) = v.0 else {
            return None;
        };
        if !self.vm.live_obj(id).is_some_and(|o| o.is_callable()) {
            return None;
        }
        let (idx, generation) = self.alloc_pin(v.0);
        Some(FnHandle {
            session_id: self.vm.session_id,
            idx,
            generation,
        })
    }

    /// Reads the value of a pinned function handle, or `Val::UNDEFINED` if freed, stale, or from another session.
    #[inline(always)]
    pub fn get_fn(&self, handle: FnHandle) -> Val {
        if handle.session_id != self.vm.session_id {
            return Val::UNDEFINED;
        }
        Val(self.vm.get_pinned(handle.idx, handle.generation))
    }

    /// Releases a previously pinned function handle so the GC can reclaim it.
    pub fn unpin_fn(&mut self, handle: FnHandle) {
        if handle.session_id != self.vm.session_id {
            return;
        }
        self.free_pin(handle.idx, handle.generation);
    }

    /// Pins an arbitrary JS value so it stays rooted across GC cycles.
    pub fn pin_val(&mut self, v: Val) -> ValHandle {
        let (idx, generation) = self.alloc_pin(v.0);
        ValHandle {
            session_id: self.vm.session_id,
            idx,
            generation,
        }
    }

    /// Reads a previously pinned JS value, or `Val::UNDEFINED` if freed, stale, or from another session.
    #[inline(always)]
    pub fn get_val(&self, handle: ValHandle) -> Val {
        if handle.session_id != self.vm.session_id {
            return Val::UNDEFINED;
        }
        Val(self.vm.get_pinned(handle.idx, handle.generation))
    }

    /// Releases a previously pinned value handle so the GC can reclaim it.
    pub fn unpin_val(&mut self, handle: ValHandle) {
        if handle.session_id != self.vm.session_id {
            return;
        }
        self.free_pin(handle.idx, handle.generation);
    }

    /// Sets or updates a global variable in this live VM.
    pub fn set_global(&mut self, name: &str, v: Val) {
        let v = self.vm.sanitize_val(v.0);
        // Write barrier: shade `v` if GC is mid-mark since globals were already scanned at cycle start.
        self.vm.gc_shade(v);
        let atom = self.intern_key(name).0;
        self.vm.global_map.insert(atom, v);
        for (i, &a) in self.vm.global_names.iter().enumerate() {
            if a == atom {
                self.vm.globals[i] = v;
            }
        }
    }

    /// Looks up a global variable by name without interning or permanently rooting the key.
    pub fn get_global(&self, name: &str) -> Option<Val> {
        lookup_global(self.vm, name)
    }

    /// Looks up a global variable by pre-interned [`Key`].
    #[inline]
    pub fn get_global_by_key(&self, key: Key) -> Option<Val> {
        lookup_global_by_key(self.vm, key)
    }

    /// Creates a JS `TypeError` value suitable for returning as `Err(ctx.type_error(...))`.
    #[cold]
    pub fn type_error(&mut self, msg: &str) -> Val {
        Val(self.vm.type_error(msg))
    }

    /// Creates a JS `Error` value suitable for returning as `Err(ctx.error(...))`.
    #[cold]
    pub fn error(&mut self, msg: &str) -> Val {
        let proto = self.vm.realm.error_proto;
        Val(self.vm.make_error(proto, msg))
    }

    /// Attaches typed per-session user data (accessible from both [`Session`] and [`HostCtx`]).
    pub fn set_user_data<T: 'static>(&mut self, val: T) {
        store_set_user_data(self.vm.session_id, val);
    }

    /// Reads typed per-session user data.
    pub fn with_user_data<T: 'static, R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        let cell = store_get_cell::<T>(self.vm.session_id)?;
        let borrow = cell.borrow();
        borrow.downcast_ref::<T>().map(f)
    }

    /// Mutates typed per-session user data.
    pub fn with_user_data_mut<T: 'static, R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        let cell = store_get_cell::<T>(self.vm.session_id)?;
        let mut borrow = cell.borrow_mut();
        borrow.downcast_mut::<T>().map(f)
    }

    /// Clones typed per-session user data (ideal for `Rc<T>` state handles).
    pub fn get_user_data<T: Clone + 'static>(&self) -> Option<T> {
        self.with_user_data(Clone::clone)
    }
}

/// A persistent live VM instance initialized from a program, ready for repeated low-latency calls.
/// Thread-affine (`!Send + !Sync`) so per-session local host callbacks and user data are cleanly owned.
pub struct Session {
    vm: Vm,
    code: Arc<str>,
    cached_func: Arc<crate::bytecode::FuncProto>,
    _local: PhantomData<*const ()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        drop_session_store(self.vm.session_id);
    }
}

impl Session {
    pub(crate) fn start(
        rt: &Runtime,
        code: Code<'_>,
        options: &ProgramOptions,
    ) -> Result<Self, Box<Outcome>> {
        let mut running = run::start(rt, code, options)?;
        let session_id = running.vm.session_id;
        alloc_session_store(session_id);
        let mut guard = SessionInitGuard::new(session_id);
        let probe = 0u8;
        running.vm.stack_base = &probe as *const u8 as usize;
        running.vm.stack_budget = run::RUN_STACK_BUDGET;
        running.vm.start = crate::time::Instant::now();
        if let Some(c) = running.vm.cpu.as_deref_mut() {
            c.enter();
        }
        running.vm.slice_restart();
        run::call_main(&mut running.vm);
        let _ = running.vm.drive();
        if let Some(c) = running.vm.cpu.as_deref_mut() {
            c.leave(false);
        }
        // Clear any init-time slice stretch so a Runtime `slice_ms` does not immediately trip on
        // the first post-init `call_fn` outside `arm_slice`.
        running.vm.slice = None;
        if running.vm.fatal.is_some()
            || matches!(running.vm.outcome, Some(Err(_)))
            || running.vm.outcome.is_none()
        {
            return Err(Box::new(run::finish(*running)));
        }
        let exports = match running.vm.outcome.take() {
            Some(Ok(v)) => v,
            _ => unreachable!("checked above"),
        };
        // Root exports on the VM outside `HostRoots::pinned` so user unpin calls can never unroot it.
        running.vm.gc_shade(exports);
        running.vm.host_roots_mut().session_exports = exports;
        let cached_func = running.vm.native_proto.clone();
        guard.disarm();
        Ok(Session {
            vm: running.vm,
            code: running.code,
            cached_func,
            _local: PhantomData,
        })
    }

    /// The value returned by the top-level program (e.g. an object of exported functions).
    #[inline(always)]
    pub fn exports(&self) -> Val {
        Val(self
            .vm
            .host_roots
            .as_deref()
            .map_or(Value::Undef, |r| r.session_exports))
    }

    /// Looks up a named function on [`Session::exports`] (or global scope) and pins it for [`Session::call_fn`].
    pub fn export_fn(&mut self, name: &str) -> Option<FnHandle> {
        let exports = self.exports();
        if let Some(atom) = lookup_atom(&self.vm, name)
            && let Some(v) = self.ctx().obj_get(exports, Key(atom))
            && let Some(h) = self.ctx().pin_fn(v)
        {
            return Some(h);
        }
        self.global_fn(name)
    }

    /// Borrows the VM context for building/reading values and interning keys.
    #[inline(always)]
    pub fn ctx(&mut self) -> HostCtx<'_> {
        HostCtx { vm: &mut self.vm }
    }

    /// Pre-interns and permanently roots a property name for zero-allocation reads and writes.
    #[inline]
    pub fn key(&mut self, name: &str) -> Key {
        self.ctx().key(name)
    }

    /// Looks up a global variable by name without interning or permanently rooting the key.
    pub fn global(&self, name: &str) -> Option<Val> {
        lookup_global(&self.vm, name)
    }

    /// Looks up a global variable by pre-interned [`Key`].
    #[inline]
    pub fn global_by_key(&self, key: Key) -> Option<Val> {
        lookup_global_by_key(&self.vm, key)
    }

    /// Sets or updates a global variable in this live VM.
    pub fn set_global(&mut self, name: &str, v: Val) {
        self.ctx().set_global(name, v);
    }

    /// Looks up a global function by name and pins it for repeated invocation via [`Session::call_fn`].
    pub fn global_fn(&mut self, name: &str) -> Option<FnHandle> {
        let v = self.global(name)?;
        self.ctx().pin_fn(v)
    }

    /// Arms a recoverable per-entry slice budget of `ms` milliseconds (on `Limits::clock`, e.g. `ThreadCpu`).
    /// Call [`Session::disarm_slice`] when the entry finishes so idle time is not charged.
    ///
    /// Clears a prior recoverable [`DiagnosticKind::SliceExceeded`] fatal state, while preserving
    /// non-recoverable fatals such as memory limits.
    pub fn arm_slice(&mut self, ms: u64) {
        if matches!(self.vm.fatal, Some((DiagnosticKind::SliceExceeded, _))) {
            self.vm.fatal = None;
        }
        self.vm.limits.slice_ms = Some(ms);
        if self.vm.cpu.is_none() && self.vm.limits.clock == crate::Clock::ThreadCpu {
            self.vm.start_cpu_meter();
        }
        if let Some(c) = self.vm.cpu.as_deref_mut() {
            c.enter();
        }
        self.vm.slice_restart();
        self.vm.rebudget();
    }

    /// Ends the current entry's CPU-time stretch and clears the active slice limit so calls outside
    /// a timed entry do not measure against a stale slice.
    pub fn disarm_slice(&mut self) {
        self.vm.limits.slice_ms = None;
        self.vm.slice = None;
        if let Some(c) = self.vm.cpu.as_deref_mut() {
            c.leave(false);
        }
        self.vm.rebudget();
    }

    /// Invokes a pinned guest function synchronously with zero heap allocations on the hot path.
    #[inline]
    pub fn call_fn(&mut self, f: FnHandle, args: &[Val]) -> Result<Val, Diagnostic> {
        self.call_fn_with_this(f, Val::UNDEFINED, args)
    }

    /// Invokes a pinned guest function synchronously with an explicit `this` receiver.
    #[inline]
    pub fn call_fn_with_this(
        &mut self,
        f: FnHandle,
        this: Val,
        args: &[Val],
    ) -> Result<Val, Diagnostic> {
        if f.session_id != self.vm.session_id {
            return self.call_val(Val::UNDEFINED, this, args);
        }
        let func = self.vm.get_pinned(f.idx, f.generation);
        self.call_val(Val(func), this, args)
    }

    /// Invokes a callable JS value directly with an explicit `this` receiver.
    #[inline]
    pub fn call_val(&mut self, f: Val, this: Val, args: &[Val]) -> Result<Val, Diagnostic> {
        match self
            .vm
            .call_direct(&f.0, this.0, args, &mut self.cached_func)
        {
            Ok(slot) => {
                if self.vm.fatal.is_some() {
                    Err(self.format_error(Value::Undef))
                } else {
                    Ok(Val(slot.get()))
                }
            }
            Err(err) => Err(self.format_error(err.get())),
        }
    }

    /// Runs up to `max_jobs` queued Promise / microtask jobs without clearing remaining jobs when
    /// the budget is reached. Returns `Ok(true)` if more jobs remain, or `Ok(false)` when drained.
    /// Remaining jobs are cleared only on a fatal VM limit (such as slice timeout or OOM).
    pub fn drain_jobs_budget(&mut self, max_jobs: usize) -> Result<bool, Diagnostic> {
        if self.vm.fatal.is_some() {
            self.vm.jobs.clear();
            return Err(self.format_error(Value::Undef));
        }
        let probe = 0u8;
        if self.vm.native_depth == 0 {
            self.vm.stack_base = &probe as *const u8 as usize;
            self.vm.stack_budget = run::RUN_STACK_BUDGET;
        }
        let mut ran = 0usize;
        while ran < max_jobs {
            let Some(job) = self.vm.jobs.pop_front() else {
                break;
            };
            ran += 1;
            if let Err(err) = self.vm.tick() {
                if self.vm.fatal.is_some() {
                    self.vm.jobs.clear();
                }
                return Err(self.format_error(err));
            }
            if let Err(err) = self.vm.run_job(job) {
                if self.vm.fatal.is_some() {
                    self.vm.jobs.clear();
                }
                return Err(self.format_error(err));
            }
            if self.vm.fatal.is_some() {
                self.vm.jobs.clear();
                return Err(self.format_error(Value::Undef));
            }
            if self.vm.suspended {
                break;
            }
        }
        Ok(!self.vm.jobs.is_empty())
    }

    /// Runs queued Promise / microtask jobs in this session without failing on externally pending Promises.
    /// Runs up to 4096 jobs per call (returning `SliceExceeded` if jobs still remain without
    /// destructively clearing the queue; only fatal errors clear remaining jobs).
    pub fn drain_jobs(&mut self) -> Result<(), Diagnostic> {
        let more = self.drain_jobs_budget(DEFAULT_DRAIN_JOBS_BUDGET)?;
        if more && !self.vm.suspended {
            return Err(Diagnostic {
                kind: DiagnosticKind::SliceExceeded,
                message: format!(
                    "Microtask queue exceeded {DEFAULT_DRAIN_JOBS_BUDGET} jobs in a single drain."
                )
                .into(),
                location: None,
                suggestions: Vec::new(),
            });
        }
        Ok(())
    }

    /// Drains any unhandled Promise rejections recorded in this session, formatting each rejection
    /// reason directly from heap state (never invoking arbitrary user JS `toString()` or
    /// `[Symbol.toPrimitive]`) and clearing the VM's root list so rejected Promises do not accumulate.
    pub fn take_unhandled_rejections(&mut self) -> Vec<String> {
        let drained = std::mem::take(&mut self.vm.host.unhandled);
        if drained.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(drained.len());
        let ctx = self.ctx();
        for (_, reason) in drained {
            out.push(ctx.format_val_safe(reason));
        }
        out
    }

    /// Whether any Promise / microtask jobs are waiting to run.
    #[inline(always)]
    pub fn has_pending_jobs(&self) -> bool {
        !self.vm.jobs.is_empty()
    }

    /// Reachable heap bytes held by this session's VM.
    pub fn memory_bytes(&self) -> usize {
        crate::heap::measure(&self.vm) as usize
    }

    /// Runs one bounded incremental GC step between UI frames.
    pub fn gc_step(&mut self) {
        self.vm.gc_step_once();
    }

    /// Runs a full garbage collection cycle and releases empty trailing heap chunks back to the OS.
    pub fn collect_garbage(&mut self) {
        self.vm.gc_collect_full();
    }

    /// The limits configured on this session.
    pub fn limits(&self) -> &Limits {
        &self.vm.limits
    }

    /// Pins a callable value.
    pub fn pin_fn(&mut self, v: Val) -> Option<FnHandle> {
        self.ctx().pin_fn(v)
    }

    /// Reads a pinned function value, or `Val::UNDEFINED` if freed, stale, or from another session.
    #[inline(always)]
    pub fn get_fn(&self, handle: FnHandle) -> Val {
        if handle.session_id != self.vm.session_id {
            return Val::UNDEFINED;
        }
        Val(self.vm.get_pinned(handle.idx, handle.generation))
    }

    /// Releases a pinned function handle.
    pub fn unpin_fn(&mut self, handle: FnHandle) {
        self.ctx().unpin_fn(handle);
    }

    /// Pins an arbitrary JS value.
    pub fn pin_val(&mut self, v: Val) -> ValHandle {
        self.ctx().pin_val(v)
    }

    /// Reads a pinned JS value, or `Val::UNDEFINED` if freed, stale, or from another session.
    #[inline(always)]
    pub fn get_val(&self, handle: ValHandle) -> Val {
        if handle.session_id != self.vm.session_id {
            return Val::UNDEFINED;
        }
        Val(self.vm.get_pinned(handle.idx, handle.generation))
    }

    /// Releases a pinned value handle.
    pub fn unpin_val(&mut self, handle: ValHandle) {
        self.ctx().unpin_val(handle);
    }

    /// Attaches typed per-session user data.
    pub fn set_user_data<T: 'static>(&mut self, val: T) {
        store_set_user_data(self.vm.session_id, val);
    }

    /// Reads typed per-session user data.
    pub fn with_user_data<T: 'static, R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        let cell = store_get_cell::<T>(self.vm.session_id)?;
        let borrow = cell.borrow();
        borrow.downcast_ref::<T>().map(f)
    }

    /// Mutates typed per-session user data.
    pub fn with_user_data_mut<T: 'static, R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        let cell = store_get_cell::<T>(self.vm.session_id)?;
        let mut borrow = cell.borrow_mut();
        borrow.downcast_mut::<T>().map(f)
    }

    /// Clones typed per-session user data.
    pub fn get_user_data<T: Clone + 'static>(&self) -> Option<T> {
        self.with_user_data(Clone::clone)
    }

    #[cold]
    #[inline(never)]
    fn format_error(&mut self, err: Value) -> Diagnostic {
        if let Some((kind, msg)) = self.vm.fatal.take() {
            return Diagnostic {
                kind,
                message: msg.into(),
                location: None,
                suggestions: Vec::new(),
            };
        }
        let message = self.ctx().format_val_safe(err);
        let (kind, location, suggestions) = if let Value::Obj(id) = err
            && let Some(obj) = self.vm.live_obj(id)
            && let Kind::Error(Some(f)) = &obj.kind
        {
            (
                f.kind.clone(),
                f.offset.map(|o| run::line_col(&self.code, o)),
                self.vm
                    .host
                    .suggestions
                    .get(&id)
                    .cloned()
                    .unwrap_or_default(),
            )
        } else {
            (DiagnosticKind::ExecutionFailure, None, Vec::new())
        };
        Diagnostic {
            kind,
            message: message.into(),
            location,
            suggestions,
        }
    }
}
