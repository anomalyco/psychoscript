//! Persistent VM sessions and zero-copy synchronous host callbacks for low-latency embedders.
//!
//! A [`Session`] keeps a live VM across repeated calls into guest functions ([`Session::call_fn`]),
//! and [`HostFunction::direct`](crate::HostFunction::direct) lets synchronous host functions read
//! and build VM values directly through [`HostCtx`] without deep-copying through [`HostValue`](crate::HostValue).

use std::sync::Arc;

use crate::object::{DEFAULT_FLAGS, Kind, SPARSE};
use crate::run;
use crate::runtime::ProgramOptions;
use crate::strings::Atom;
use crate::value::Value;
use crate::vm::Vm;
use crate::{Code, Diagnostic, DiagnosticKind, Limits, Outcome, Runtime};

/// A lightweight, `Copy` handle to a JS value inside a live VM.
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

    #[inline(always)]
    pub fn as_u32(self) -> Option<u32> {
        self.as_f64().map(|n| n as u32)
    }

    #[inline(always)]
    pub fn as_i32(self) -> Option<i32> {
        self.as_f64().map(|n| n as i32)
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

/// A pre-interned property key for zero-allocation object reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Key(pub(crate) Atom);

/// A GC-rooted handle to a callable guest function inside a [`Session`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FnHandle(u32);

/// Borrowed arguments passed to a [`HostFunction::direct`](crate::HostFunction::direct) callback.
#[derive(Clone, Copy)]
pub struct DirectArgs<'a>(&'a [Value]);

impl<'a> DirectArgs<'a> {
    #[inline(always)]
    pub(crate) fn new(args: &'a [Value]) -> Self {
        Self(args)
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The argument at `index`, or [`Val::UNDEFINED`] if out of range.
    #[inline(always)]
    pub fn get(&self, index: usize) -> Val {
        Val(self.0.get(index).copied().unwrap_or(Value::Undef))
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

    /// Interns a property name once so repeated reads/writes avoid hashing strings.
    #[inline]
    pub fn key(&mut self, name: &str) -> Key {
        if !crate::strings::has_mark(name) {
            Key(self.vm.atoms.intern(name))
        } else {
            let carrier = crate::strings::external_text(name.to_owned());
            Key(self.vm.atoms.intern(&carrier))
        }
    }

    /// Borrows a JS string value directly as `&str` when it is well-formed UTF-8 without carrier marks.
    #[inline(always)]
    pub fn as_str(&self, v: Val) -> Option<&str> {
        let Value::Str(s) = v.0 else {
            return None;
        };
        let text = self.vm.text(s);
        if crate::strings::has_mark(text) {
            None
        } else {
            Some(text)
        }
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

    /// Builds an object with its initial unique fields in one allocation (no repeated heap lookups).
    #[inline]
    pub fn new_object_with(&mut self, fields: &[(Key, Val)]) -> Val {
        let proto = self.vm.realm.object_proto;
        let mut items = Vec::with_capacity(fields.len());
        for &(k, v) in fields {
            items.push(crate::object::Prop::new(k.0, v.0, DEFAULT_FLAGS));
        }
        let mut obj = crate::object::Obj::new(Some(proto), Kind::Ordinary);
        obj.props = crate::object::Props::from_unique_items(items);
        let id = self.vm.alloc(obj);
        Val(Value::Obj(id))
    }

    /// Creates a plain JS object with property storage pre-reserved for `capacity` fields.
    #[inline]
    pub fn new_object(&mut self, capacity: usize) -> Val {
        let id = self.vm.new_object();
        if capacity > 0 {
            self.vm.heap[id as usize].props.reserve_exact(capacity);
        }
        Val(Value::Obj(id))
    }

    /// Appends a new unique property to a freshly created object (skips duplicate lookup).
    #[inline(always)]
    pub fn obj_push_new(&mut self, obj: Val, key: Key, val: Val) {
        if let Value::Obj(id) = obj.0 {
            self.vm.heap[id as usize]
                .props
                .push_new(key.0, val.0, DEFAULT_FLAGS);
        }
    }

    /// Sets a property on an object by pre-interned [`Key`].
    #[inline(always)]
    pub fn obj_set(&mut self, obj: Val, key: Key, val: Val) {
        if let Value::Obj(id) = obj.0 {
            self.vm.heap[id as usize]
                .props
                .insert(key.0, val.0, DEFAULT_FLAGS);
        }
    }

    /// Reads an own data property on an object by pre-interned [`Key`].
    #[inline(always)]
    pub fn obj_get(&self, obj: Val, key: Key) -> Option<Val> {
        let Value::Obj(id) = obj.0 else {
            return None;
        };
        self.vm.heap[id as usize].props.get(key.0).map(Val)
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

    /// Creates a dense JS array pre-allocated for `capacity` elements.
    #[inline]
    pub fn new_array(&mut self, capacity: usize) -> Val {
        Val(self.vm.new_array(Vec::with_capacity(capacity)))
    }

    /// Appends an element to a dense JS array.
    #[inline(always)]
    pub fn array_push(&mut self, arr: Val, val: Val) {
        if let Value::Obj(id) = arr.0
            && let Kind::Array(items) = &mut self.vm.heap[id as usize].kind
        {
            items.push(val.0);
        }
    }

    /// Returns the length of a dense JS array.
    #[inline(always)]
    pub fn array_len(&self, arr: Val) -> Option<usize> {
        let Value::Obj(id) = arr.0 else {
            return None;
        };
        let obj = &self.vm.heap[id as usize];
        if obj.flags & SPARSE != 0 {
            return None;
        }
        match &obj.kind {
            Kind::Array(items) => Some(items.len()),
            _ => None,
        }
    }

    /// Reads an element from a dense JS array without copying the array.
    #[inline(always)]
    pub fn array_get(&self, arr: Val, index: usize) -> Option<Val> {
        let Value::Obj(id) = arr.0 else {
            return None;
        };
        let obj = &self.vm.heap[id as usize];
        if obj.flags & SPARSE != 0 {
            return None;
        }
        match &obj.kind {
            Kind::Array(items) => items.get(index).copied().map(Val),
            _ => None,
        }
    }

    /// Calls `f` with each element of a dense JS array without allocating.
    #[inline]
    pub fn array_for_each(&self, arr: Val, mut f: impl FnMut(Val)) -> bool {
        let Value::Obj(id) = arr.0 else {
            return false;
        };
        let obj = &self.vm.heap[id as usize];
        if obj.flags & SPARSE != 0 {
            return false;
        }
        let Kind::Array(items) = &obj.kind else {
            return false;
        };
        for &item in items {
            f(Val(item));
        }
        true
    }

    /// Pins a callable guest value so it stays rooted across GC cycles and can be invoked via [`Session::call_fn`].
    pub fn pin_fn(&mut self, v: Val) -> Option<FnHandle> {
        let Value::Obj(id) = v.0 else {
            return None;
        };
        if !self.vm.heap[id as usize].is_callable() {
            return None;
        }
        let idx = self.vm.pinned.len() as u32;
        self.vm.pinned.push(v.0);
        Some(FnHandle(idx))
    }

    /// Releases a previously pinned function handle so the GC can reclaim it.
    pub fn unpin_fn(&mut self, handle: FnHandle) {
        if let Some(slot) = self.vm.pinned.get_mut(handle.0 as usize) {
            *slot = Value::Undef;
        }
    }

    /// Creates a JS `TypeError` value suitable for returning as `Err(ctx.type_error(...))`.
    #[cold]
    pub fn type_error(&mut self, msg: &str) -> Val {
        Val(self.vm.type_error(msg))
    }
}

/// A persistent live VM instance initialized from a program, ready for repeated low-latency calls.
pub struct Session {
    vm: Vm,
    code: Arc<str>,
    exports: Value,
    cached_func: Arc<crate::bytecode::FuncProto>,
}

impl Session {
    pub(crate) fn start(
        rt: &Runtime,
        code: Code<'_>,
        options: &ProgramOptions,
    ) -> Result<Self, Box<Outcome>> {
        let mut running = run::start(rt, code, options)?;
        let probe = 0u8;
        running.vm.stack_base = &probe as *const u8 as usize;
        running.vm.stack_budget = run::RUN_STACK_BUDGET;
        running.vm.start = crate::time::Instant::now();
        running.vm.slice_restart();
        run::call_main(&mut running.vm);
        let _ = running.vm.drive();
        if running.vm.fatal.is_some() || matches!(running.vm.outcome, Some(Err(_))) {
            return Err(Box::new(run::finish(*running)));
        }
        let exports = match running.vm.outcome.take() {
            Some(Ok(v)) => v,
            _ => Value::Undef,
        };
        // Pin exports so GC keeps the returned module object and its closures alive.
        running.vm.pinned.push(exports);
        let cached_func = running.vm.native_proto.clone();
        Ok(Session {
            vm: running.vm,
            code: running.code,
            exports,
            cached_func,
        })
    }

    /// The value returned by the top-level program (e.g. an object of exported functions).
    #[inline(always)]
    pub fn exports(&self) -> Val {
        Val(self.exports)
    }

    /// Looks up a named function on [`Session::exports`] (or global scope) and pins it for [`Session::call_fn`].
    pub fn export_fn(&mut self, name: &str) -> Option<FnHandle> {
        let key = self.key(name);
        let exports = Val(self.exports);
        if let Some(v) = self.ctx().obj_get(exports, key)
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

    /// Pre-interns a property name for zero-allocation reads and writes.
    #[inline]
    pub fn key(&mut self, name: &str) -> Key {
        self.ctx().key(name)
    }

    /// Looks up a global variable by name.
    pub fn global(&mut self, name: &str) -> Option<Val> {
        let key = self.key(name);
        self.global_by_key(key)
    }

    /// Looks up a global variable by pre-interned [`Key`].
    #[inline]
    pub fn global_by_key(&self, key: Key) -> Option<Val> {
        if let Some(v) = self.vm.global_map.get(&key.0).copied() {
            return Some(Val(v));
        }
        self.vm
            .global_names
            .iter()
            .position(|&a| a == key.0)
            .and_then(|i| self.vm.globals.get(i).copied())
            .map(Val)
    }

    /// Looks up a global function by name and pins it for repeated invocation via [`Session::call_fn`].
    pub fn global_fn(&mut self, name: &str) -> Option<FnHandle> {
        let v = self.global(name)?;
        self.ctx().pin_fn(v)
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
        let func = self
            .vm
            .pinned
            .get(f.0 as usize)
            .copied()
            .unwrap_or(Value::Undef);
        match self
            .vm
            .call_direct(&func, this.0, args, &mut self.cached_func)
        {
            Ok(slot) => Ok(Val(slot.get())),
            Err(err) => Err(self.format_error(err.get())),
        }
    }

    /// Runs a full garbage collection cycle and releases empty trailing heap chunks back to the OS.
    pub fn collect_garbage(&mut self) {
        self.vm.gc_collect_full();
    }

    /// The limits configured on this session.
    pub fn limits(&self) -> &Limits {
        &self.vm.limits
    }

    /// Releases a pinned function handle.
    pub fn unpin_fn(&mut self, handle: FnHandle) {
        self.ctx().unpin_fn(handle);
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
        let message = self
            .vm
            .string_of(&err)
            .map(|s| crate::strings::host_text(self.vm.text(s)).into_owned())
            .unwrap_or_else(|_| "Uncaught exception".to_owned());
        let location = if let Value::Obj(id) = err
            && let Kind::Error(Some(f)) = &self.vm.heap[id as usize].kind
        {
            f.offset.map(|o| run::line_col(&self.code, o))
        } else {
            None
        };
        Diagnostic {
            kind: DiagnosticKind::ExecutionFailure,
            message: message.into(),
            location,
            suggestions: Vec::new(),
        }
    }
}
