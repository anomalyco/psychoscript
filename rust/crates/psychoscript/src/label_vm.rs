//! The VM's side of value labels (`labels.rs`), built with the `labels` feature only: a build without it makes no
//! labeled value and compiles none of this.
//!
//! A labeled value is a `Value::Lbl` naming a `Kind::Labeled` heap object, which holds the value (never labeled
//! itself) and its label set, interned here by number (0 is no labels). A run with labels off never makes one, so a
//! path that meets one is always past the fast paths: arithmetic on a labeled number is not arithmetic on two
//! numbers. Where an operation can't carry labels, it fails closed: the hook is asked, or the run throws.

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::host_function::Failure;
use crate::labels::{Decision, DecisionKind, LabelHook, Labels};
use crate::object::{Kind, Obj};
use crate::value::{Id, Slot, Value};
use crate::vm::{Res, Vm};

/// The interned label sets of a run: set 0 is the empty one.
#[derive(Default)]
struct Table {
    sets: Vec<Labels>,
    index: FxHashMap<Labels, u32>,
    unions: FxHashMap<(u32, u32), u32>,
}

impl Table {
    fn new() -> Self {
        let mut t = Table::default();
        t.sets.push(Labels::default());
        t.index.insert(Labels::default(), 0);
        t
    }

    fn intern(&mut self, labels: &Labels) -> u32 {
        if let Some(&i) = self.index.get(labels) {
            return i;
        }
        let i = self.sets.len() as u32;
        self.sets.push(labels.clone());
        self.index.insert(labels.clone(), i);
        i
    }

    fn union(&mut self, a: u32, b: u32) -> u32 {
        if a == b || b == 0 {
            return a;
        }
        if a == 0 {
            return b;
        }
        let key = (a.min(b), a.max(b));
        if let Some(&u) = self.unions.get(&key) {
            return u;
        }
        let both = self.get(a).union(self.get(b));
        let u = self.intern(&both);
        self.unions.insert(key, u);
        u
    }

    fn get(&self, set: u32) -> &Labels {
        self.sets.get(set as usize).unwrap_or(&self.sets[0])
    }
}

/// A run's labels, when they are on: the hook, the interned sets, and what built-ins running in label mode met.
pub(crate) struct LabelState {
    pub(crate) hook: Arc<LabelHook>,
    table: RefCell<Table>,
    /// The labels the built-in running in label mode met, for its result (see `Vm::call_labeled`).
    acc: Cell<u32>,
    /// How many built-ins are running in label mode: outside them, a conversion that meets a labeled value fails
    /// closed instead of collecting its labels.
    depth: Cell<u32>,
    /// The labeled value an instruction's conversion met, for `Vm::label_resume` to finish the instruction with.
    signal: Cell<Option<Value>>,
    /// The labels the program's result held as it crossed to the host, for the hook's `DecisionKind::Result`.
    pub(crate) crossed: Cell<u32>,
    /// The frames of built-ins called in label mode, by the sub-op of their `NativeOp::Labeled` frame.
    pub(crate) frames: RefCell<Vec<Option<Wrapped>>>,
    /// The instruction that just met a labeled operand, and the operand it took, for `Vm::label_instruction`.
    pending: Cell<Option<(usize, Value)>>,
    /// Whether the run has held a labeled value: until it does, its built-ins run as they do with labels off
    /// (`Vm::flag_natives`), so turning labels on costs a run that never sees one nothing.
    pub(crate) live: Cell<bool>,
}

/// A built-in's native frame in label mode: the step it runs and the labels its result carries so far.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Wrapped {
    pub op: crate::native::NativeOp,
    pub sub: u16,
    pub set: u32,
}

/// The error a conversion outside a label-mode built-in returns for a labeled value: never a program value, caught
/// in `Vm::handle_throw` before anything else sees it.
pub(crate) const SIGNAL: Value = Value::Lbl(SIGNAL_ID);
pub(crate) const SIGNAL_ID: Id = u32::MAX;

impl LabelState {
    pub(crate) fn new(hook: Arc<LabelHook>) -> Self {
        LabelState {
            hook,
            table: RefCell::new(Table::new()),
            acc: Cell::new(0),
            depth: Cell::new(0),
            signal: Cell::new(None),
            crossed: Cell::new(0),
            frames: RefCell::new(Vec::new()),
            pending: Cell::new(None),
            live: Cell::new(false),
        }
    }

    pub(crate) fn intern(&self, labels: &Labels) -> u32 {
        self.table.borrow_mut().intern(labels)
    }

    pub(crate) fn union(&self, a: u32, b: u32) -> u32 {
        if a == b || b == 0 {
            return a;
        }
        if a == 0 {
            return b;
        }
        self.table.borrow_mut().union(a, b)
    }

    pub(crate) fn labels(&self, set: u32) -> Labels {
        self.table.borrow().get(set).clone()
    }

    /// Every interned set, in order, for a snapshot.
    pub(crate) fn sets(&self) -> Vec<Labels> {
        self.table.borrow().sets.clone()
    }

    /// Restores the interned sets a snapshot saved, in order.
    pub(crate) fn restore_sets(&self, sets: Vec<Labels>) {
        let mut t = Table::new();
        for s in sets.iter().skip(1) {
            let i = t.sets.len() as u32;
            t.sets.push(s.clone());
            t.index.entry(s.clone()).or_insert(i);
        }
        *self.table.borrow_mut() = t;
    }
}

impl Vm {
    /// Whether this run has labels on.
    #[inline]
    pub(crate) fn labels_on(&self) -> bool {
        self.labels.is_some()
    }

    /// The value and label set of the labeled value `id`.
    #[inline]
    pub(crate) fn lbl(&self, id: Id) -> (Value, u32) {
        if (id as usize) < self.heap.len()
            && let Kind::Labeled { value, set } = &self.heap[id as usize].kind
        {
            return (*value, *set);
        }
        (Value::Undef, 0)
    }

    /// `v` without its labels, and its label set (0 when it has none).
    #[inline]
    pub(crate) fn unlabel(&self, v: &Value) -> (Value, u32) {
        match v {
            Value::Lbl(id) => self.lbl(*id),
            v => (*v, 0),
        }
    }

    /// The label set of `v` (0 when it has none).
    #[inline]
    pub(crate) fn set_of(&self, v: &Value) -> u32 {
        match v {
            Value::Lbl(id) => self.lbl(*id).1,
            _ => 0,
        }
    }

    pub(crate) fn union(&self, a: u32, b: u32) -> u32 {
        match &self.labels {
            Some(l) => l.union(a, b),
            None => 0,
        }
    }

    /// The labels of set `set`.
    pub(crate) fn labels_of(&self, set: u32) -> Labels {
        match &self.labels {
            Some(l) => l.labels(set),
            None => Labels::default(),
        }
    }

    /// The set of `labels`, interned.
    pub(crate) fn intern_labels(&self, labels: &Labels) -> u32 {
        match &self.labels {
            Some(l) if !labels.is_empty() => l.intern(labels),
            _ => 0,
        }
    }

    /// `v` with the labels of `set` added to its own.
    pub(crate) fn relabel(&mut self, v: Value, set: u32) -> Value {
        if set == 0 || self.labels.is_none() {
            return v;
        }
        let (inner, own) = self.unlabel(&v);
        let set = self.union(own, set);
        if set == own {
            return v;
        }
        if own == 0 {
            self.go_live();
        }
        Value::Lbl(self.alloc(Obj::new(None, Kind::Labeled { value: inner, set })))
    }

    /// The run's first labeled value: from now on its built-ins take their label classes (`flag_natives`). One
    /// already running finishes as it began, and fails closed on a labeled value it converts.
    #[inline]
    fn go_live(&mut self) {
        if let Some(l) = &self.labels
            && !l.live.get()
        {
            l.live.set(true);
            self.flag_natives();
        }
    }

    /// A built-in running in label mode met a labeled value of `set` where it reads it: its result carries `set`.
    #[inline]
    pub(crate) fn label_seen(&self, set: u32) {
        if let Some(l) = &self.labels {
            l.acc.set(l.union(l.acc.get(), set));
        }
    }

    /// `v` without its labels as the program's result crosses to the host as data: they are collected for the hook's
    /// `DecisionKind::Result` (`result_crossing`).
    pub(crate) fn crossed(&self, v: Value) -> Value {
        match v {
            Value::Lbl(id) => {
                let (inner, set) = self.lbl(id);
                if let Some(l) = &self.labels {
                    l.crossed.set(l.union(l.crossed.get(), set));
                }
                inner
            }
            v => v,
        }
    }

    /// The program's result crossed as data, without the labels it held (`crossed`): the hook decides whether it
    /// may (`DecisionKind::Result`).
    #[cold]
    #[inline(never)]
    pub(crate) fn result_crossing(&mut self) -> Result<(), Value> {
        let set = match &self.labels {
            Some(l) => l.crossed.replace(0),
            None => 0,
        };
        self.decide(DecisionKind::Result, set, None)
    }

    /// `v` without its labels, which a built-in running in label mode reads: they go to its result (`label_seen`).
    #[inline]
    pub(crate) fn seen(&self, v: Value) -> Value {
        match v {
            Value::Lbl(id) => {
                let (inner, set) = self.lbl(id);
                self.label_seen(set);
                inner
            }
            v => v,
        }
    }

    /// A conversion met the labeled value `v`: in a built-in running in label mode, `Ok` with the value without its
    /// labels, which go to the built-in's result; elsewhere it fails closed (`label_signal`).
    #[inline]
    pub(crate) fn convert_through(&self, v: &Value) -> Result<Value, Value> {
        if self.in_label_mode() {
            return Ok(self.seen(*v));
        }
        Err(self.label_signal(*v))
    }

    /// `truthy` of a labeled value's value, its labels seen (`seen`). Apart, so the functions the dispatch loop
    /// inlines never call themselves.
    #[cold]
    #[inline(never)]
    pub(crate) fn truthy_labeled(&self, v: &Value) -> bool {
        self.truthy(&self.seen(*v))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn type_of_labeled(&self, v: &Value) -> &'static str {
        self.type_of(&self.seen(*v))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn map_key_labeled(&self, v: &Value) -> Option<crate::object::MapKey> {
        self.lookup_map_key(&self.seen(*v))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn primitive_labeled(&mut self, v: &Value, hint: crate::ops::Hint) -> Res {
        let inner = self.convert_through(v)?;
        self.primitive_of(&inner, hint)
    }

    /// `strict_eq` (`how` 0), `same_value` (1) or `same_value_zero` (2) of labeled values' values, their labels seen.
    #[cold]
    #[inline(never)]
    pub(crate) fn compare_labeled(&self, a: &Value, b: &Value, how: u8) -> bool {
        let (a, b) = (self.seen(*a), self.seen(*b));
        match how {
            0 => self.strict_eq(&a, &b),
            1 => self.same_value(&a, &b),
            _ => self.same_value_zero(&a, &b),
        }
    }

    /// A labeled key decides which property an operation reaches: the hook is asked (`DecisionKind::Key`), and in a
    /// built-in running in label mode the result carries the key's labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn key_through(&mut self, k: &Value) -> Result<Value, Value> {
        let (inner, set) = self.unlabel(k);
        self.decide(DecisionKind::Key, set, None)?;
        if self.in_label_mode() {
            self.label_seen(set);
        }
        Ok(inner)
    }

    /// Whether a conversion that meets a labeled value is in a built-in running in label mode, which collects its
    /// labels for its result; elsewhere it fails closed (`label_signal`).
    #[inline]
    pub(crate) fn in_label_mode(&self) -> bool {
        self.labels.as_deref().is_some_and(|l| l.depth.get() > 0)
    }

    /// Enters a built-in running in label mode: the labels it meets are collected from nothing, until `leave_label_mode`
    /// returns them and restores what the outer one had.
    pub(crate) fn enter_label_mode(&self) -> u32 {
        match &self.labels {
            Some(l) => {
                l.depth.set(l.depth.get() + 1);
                l.acc.replace(0)
            }
            None => 0,
        }
    }

    pub(crate) fn leave_label_mode(&self, outer: u32) -> u32 {
        match &self.labels {
            Some(l) => {
                l.depth.set(l.depth.get().saturating_sub(1));
                l.acc.replace(outer)
            }
            None => 0,
        }
    }

    /// A conversion met the labeled value `v` where its labels can't go: `SIGNAL`, for `Vm::handle_throw` to finish the
    /// instruction with `v` (`label_resume`), or to fail it.
    #[cold]
    #[inline(never)]
    pub(crate) fn label_signal(&self, v: Value) -> Value {
        if let Some(l) = &self.labels {
            l.signal.set(Some(v));
        }
        SIGNAL
    }

    /// Takes the labeled value of the last `label_signal`.
    pub(crate) fn take_signal(&self) -> Option<Value> {
        self.labels.as_deref().and_then(|l| l.signal.take())
    }

    /// Asks the hook about a decision of `kind` on a value of label set `set`: `Err` is the failure to throw.
    #[cold]
    #[inline(never)]
    pub(crate) fn decide(
        &mut self,
        kind: DecisionKind,
        set: u32,
        detail: Option<&str>,
    ) -> Result<(), Value> {
        let Some(state) = self.labels.as_deref() else {
            return Ok(());
        };
        if set == 0 {
            return Ok(());
        }
        let labels = state.labels(set);
        let hook = state.hook.clone();
        let site = self.call_location();
        let location = self
            .call_site_code(site)
            .map(|(offset, line_offset, code)| {
                crate::run::line_col_with_offset(&code, offset, line_offset)
            });
        let module = site
            .filter(|s| !s.is_program())
            .and_then(|s| self.module_sources().get(s.source() as usize - 1))
            .map(|m| m.name.clone());
        let decision = Decision {
            kind,
            labels: &labels,
            location,
            module: module.as_deref(),
            detail,
        };
        match hook(&decision) {
            Ok(()) => Ok(()),
            Err(f) => Err(self.label_failure(f, site)),
        }
    }

    /// A failure of the hook as the program receives it: as a host function's (`Host.fail`), located at the decision.
    fn label_failure(&mut self, f: Failure, site: Option<crate::bytecode::CallSite>) -> Value {
        let e = crate::host::failure_value(
            self,
            crate::DiagnosticKind::named(&f.kind),
            f.message,
            f.suggestions,
        );
        if let (Value::Obj(id), Some(s)) = (e, site) {
            self.host_failure_stack(id, s.offset(), s.source(), None);
        }
        e
    }

    /// The error a run with labels throws where an operation has no label semantics and no hook to ask.
    #[cold]
    #[inline(never)]
    pub(crate) fn label_unsupported(&mut self, what: &str) -> Value {
        let msg = format!("{what} doesn't take a labeled value.");
        let p = self.realm.type_error_proto;
        self.failure(p, &msg, crate::DiagnosticKind::InvalidDataValue)
    }
}

// ---------- instructions ----------

impl Vm {
    /// An instruction's slow path (`op_slow`) on labeled operands: the operation on their values, its result carrying
    /// all their labels. A comparison that decides a jump asks the hook first and decides on the values.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn labeled_op(
        &mut self,
        code: u8,
        a: Value,
        b: Value,
        c: Value,
        d: Value,
        extra: u32,
        extra2: u32,
    ) -> Res {
        use crate::conversion::code::{FOR_LOOP_CMP, JUMP_UNLESS};
        let (a, sa) = self.unlabel(&a);
        let (b, sb) = self.unlabel(&b);
        let (c, sc) = self.unlabel(&c);
        let (d, sd) = self.unlabel(&d);
        let set = self.union(self.union(sa, sb), self.union(sc, sd));
        self.no_program_conversion(&[a, b, c, d])?;
        if matches!(code, JUMP_UNLESS | FOR_LOOP_CMP) {
            self.decide(DecisionKind::Branch, set, None)?;
            return self.op_slow(code, a, b, c, d, extra, extra2);
        }
        let r = self.op_slow(code, a, b, c, d, extra, extra2)?;
        Ok(self.relabel(r, set))
    }

    /// `+` with a labeled operand: the sum or concatenation of the values, with their labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn labeled_add(&mut self, a: Value, b: Value) -> Res {
        let (a, sa) = self.unlabel(&a);
        let (b, sb) = self.unlabel(&b);
        self.no_program_conversion(&[a, b])?;
        let r = self.add(a, b)?;
        let set = self.union(sa, sb);
        Ok(self.relabel(r, set))
    }

    /// A labeled value's conversion to a primitive that would call the program (its own `valueOf` or `toString`)
    /// fails closed: that call would see the value without its labels.
    fn no_program_conversion(&mut self, values: &[Value]) -> Result<(), Value> {
        for v in values {
            if self.operand_calls(v) {
                return Err(self.label_unsupported("A conversion that calls the program"));
            }
        }
        Ok(())
    }

    /// A branch on a labeled value: the hook decides whether it goes on, then the value's truthiness does.
    #[cold]
    #[inline(never)]
    pub(crate) fn branch_labeled(&mut self, v: Value, kind: DecisionKind) -> Result<bool, Value> {
        let (inner, set) = self.unlabel(&v);
        self.decide(kind, set, None)?;
        Ok(self.truthy(&inner))
    }

    /// Whether a labeled value is nullish, for `??`, `?.` and default values, once the hook allows the decision.
    #[cold]
    #[inline(never)]
    pub(crate) fn nullish_labeled(&mut self, v: Value) -> Result<bool, Value> {
        let (inner, set) = self.unlabel(&v);
        self.decide(DecisionKind::Nullish, set, None)?;
        Ok(inner.is_nullish())
    }

    /// Whether the default value applies to the labeled value on top (`JumpIfNotUndef`): once the hook allows the
    /// decision, when its value is undefined, which then replaces it.
    #[cold]
    #[inline(never)]
    pub(crate) fn default_labeled(&mut self) -> Result<bool, Value> {
        let (inner, set) = self.unlabel(&self.top());
        self.decide(DecisionKind::Nullish, set, None)?;
        if let Value::Undef = inner {
            self.stack.pop();
            self.stack.push(Slot::UNDEF);
            return Ok(true);
        }
        Ok(false)
    }

    /// `!` of a labeled value: a labeled boolean, pushed.
    #[cold]
    #[inline(never)]
    pub(crate) fn not_labeled(&mut self, v: Value) {
        let (inner, set) = self.unlabel(&v);
        let r = Value::Bool(!self.truthy(&inner));
        let r = self.relabel(r, set);
        self.push(r);
    }

    /// `typeof` of a labeled value: a labeled string.
    #[cold]
    #[inline(never)]
    pub(crate) fn typeof_labeled(&mut self, v: Value) -> Value {
        let (inner, set) = self.unlabel(&v);
        let t = self.type_of(&inner);
        let t = self.static_str(t);
        self.relabel(t, set)
    }

    /// The result of `in` or `instanceof` on operands of which one is labeled: labeled with theirs.
    #[cold]
    #[inline(never)]
    pub(crate) fn relabel_test(&mut self, r: bool, a: &Value, b: &Value) -> Value {
        let set = self.union(self.set_of(a), self.set_of(b));
        self.relabel(Value::Bool(r), set)
    }

    /// Throwing a labeled value: the hook decides, then the value is thrown with its labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn throw_labeled(&mut self, v: Value) -> Result<(), Value> {
        let set = self.set_of(&v);
        self.decide(DecisionKind::Throw, set, None)
    }

    /// A template literal or `String.raw`-free concatenation (`Concat`) whose parts include labeled strings: the text
    /// of all of them, with all their labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn concat_labeled(&mut self, start: usize) -> Result<(), Value> {
        let v = self.concat_labeled_value(start)?;
        self.push(v);
        Ok(())
    }

    fn concat_labeled_value(&mut self, start: usize) -> Res {
        let parts: Vec<Value> = self.stack[start..].iter().map(|s| s.get()).collect();
        self.stack.truncate(start);
        let mut set = 0;
        let mut ids = Vec::with_capacity(parts.len());
        for p in parts {
            let (inner, s) = self.unlabel(&p);
            set = self.union(set, s);
            match inner {
                Value::Str(id) => ids.push(id),
                other => ids.push(self.string_of(&other)?),
            }
        }
        let len: usize = ids.iter().map(|p| self.atoms.get(*p).len()).sum();
        if len > crate::ops::MAX_STRING_LEN {
            return Err(self.range_error("Invalid string length"));
        }
        let v = self.concat_strs(&ids);
        Ok(self.relabel(v, set))
    }

    /// An element read with a labeled base or key: the element of the values. A labeled key decides which element
    /// (`DecisionKind::Key`); the element carries the labels of both.
    #[cold]
    #[inline(never)]
    pub(crate) fn get_elem_labeled(&mut self, v: &Value, k: &Value) -> Res {
        let (o, so) = self.unlabel(v);
        let (key, sk) = self.unlabel(k);
        self.decide(DecisionKind::Key, sk, None)?;
        let r = self.get_elem(&o, &key)?;
        if self.getter_hit.is_some() {
            return Ok(r);
        }
        let set = self.union(so, sk);
        Ok(self.relabel(r, set))
    }

    /// An object spread (`{...v}`) or rest pattern of a labeled value: its value's properties, each carrying its
    /// labels. Program getters would read them without labels, so they fail closed.
    #[cold]
    #[inline(never)]
    pub(crate) fn copy_props_labeled(
        &mut self,
        target: Id,
        v: &Value,
        excluded: &[crate::object::Atom],
    ) -> Result<(), Value> {
        let (inner, set) = self.unlabel(v);
        let Value::Obj(src) = inner else {
            return if excluded.is_empty() {
                self.spread_props(target, &inner)
            } else {
                self.rest_props(target, &inner, excluded)
            };
        };
        if self.heap[src as usize].flags & crate::object::ACCESSORS != 0 {
            return Err(self.label_unsupported("A spread of an object with getters"));
        }
        if excluded.is_empty() {
            self.spread_props(target, &inner)?;
        } else {
            self.rest_props(target, &inner, excluded)?;
        }
        for (k, _) in self.own_entries(src) {
            if let Some(i) = self.heap[target as usize].props.find(k) {
                let v = self.heap[target as usize].props.items[i].value();
                let v = self.relabel(v, set);
                self.heap[target as usize].props.items[i].set_value(v);
            }
        }
        Ok(())
    }

    /// Calling a labeled function: the hook decides (`DecisionKind::Callee`), then its value is called.
    #[cold]
    #[inline(never)]
    pub(crate) fn callee_labeled(&mut self, fpos: usize) -> Result<bool, Value> {
        let (inner, set) = self.unlabel(&self.stack[fpos].get());
        self.decide(DecisionKind::Callee, set, None)?;
        self.stack[fpos] = Slot::pack(inner);
        Ok(inner.as_obj().is_some())
    }

    /// The iterator of a labeled value: iterating it is a decision (`DecisionKind::Iterate`), how many times a loop
    /// runs or how long a spread is, but for destructuring, which takes elements by position (a rest element asks in
    /// `Op::IterRest`). Each element it gives carries its labels: the iterator is labeled, and `iter_step_with` labels
    /// what it gives.
    #[cold]
    #[inline(never)]
    pub(crate) fn open_labeled(&mut self, v: &Value, ctx: u8) -> Result<(Value, Value), Value> {
        let (inner, set) = self.unlabel(v);
        if ctx != crate::bytecode::ITER_DESTRUCTURE {
            self.decide(DecisionKind::Iterate, set, None)?;
        }
        let (it, next) = self.open_record(&inner, ctx)?;
        Ok((self.relabel(it, set), next))
    }

    /// A step of a labeled iterator: its iterator's step, with its labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn iter_step_labeled(
        &mut self,
        it: &Value,
        next: Value,
    ) -> Result<Option<Value>, Value> {
        let (inner, set) = self.unlabel(it);
        let next = self.unlabel(&next).0;
        Ok(self
            .iter_step_with(&inner, next)?
            .map(|v| self.relabel(v, set)))
    }

    /// The elements of a labeled iterable spread into the array literal on top, each with its labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn spread_labeled(&mut self, src: &Value) -> Result<(), Value> {
        let (inner, set) = self.unlabel(src);
        // How many elements it adds is the labeled value's length.
        self.decide(DecisionKind::Iterate, set, None)?;
        let items = self.iterate_to_vec(&inner)?;
        let items: Vec<Value> = items.into_iter().map(|v| self.relabel(v, set)).collect();
        self.charge_heap(items.len() as u64 * crate::heap::ELEMENT_BYTES);
        if let Value::Obj(id) = self.top() {
            self.heap.mark_contained_slice(&items);
            if let Kind::Array(arr) = &mut self.heap[id as usize].kind {
                arr.extend(items);
            }
        }
        Ok(())
    }

    /// The arguments of a spread call whose argument list a labeled iterable made: their number is the labeled
    /// value's, so the call is a decision (`DecisionKind::Iterate`).
    #[cold]
    #[inline(never)]
    pub(crate) fn spread_args_labeled(&mut self, arr: &Value) -> Result<Vec<Value>, Value> {
        let (inner, set) = self.unlabel(arr);
        self.decide(DecisionKind::Iterate, set, None)?;
        Ok(match &inner {
            Value::Obj(id) => match &self.heap[*id as usize].kind {
                Kind::Array(items) => crate::ops::without_holes(items)
                    .into_iter()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .map(|v| self.relabel(v, set))
                    .collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        })
    }

    /// Locates an error made after its instruction's `throw!` located nothing: at the top frame's instruction.
    #[cold]
    #[inline(never)]
    pub(crate) fn locate_top(&mut self, e: &Value) {
        let Some(f) = self.frames.last() else { return };
        if matches!(f.kind, crate::vm::FrameKind::Native(..)) {
            let fi = self.frames.len() - 1;
            self.locate_native(e, fi);
            return;
        }
        let (func, pc) = (f.func.clone(), f.pc);
        self.locate(e, &func, pc);
    }

    /// The instruction at `at` met a labeled operand (`v`, when it took it off the stack): the dispatch loop goes on
    /// in `label_instruction`, so that each instruction's labeled path is a call there rather than its own throw.
    #[inline]
    pub(crate) fn label_pending(&self, at: usize, v: Value) {
        if let Some(l) = &self.labels {
            l.pending.set(Some((at, v)));
        }
    }

    /// What `label_pending` left, taken. Asked at every turn of the dispatch loop's outer loop, where it is almost
    /// always empty: read before it is cleared.
    #[inline]
    pub(crate) fn take_label_pending(&self) -> Option<(usize, Value)> {
        let l = self.labels.as_deref()?;
        let pending = l.pending.get();
        if pending.is_some() {
            l.pending.set(None);
        }
        pending
    }

    /// Finishes the instruction at `at` of frame `fi`, which met a labeled operand (`label_pending`): the decision
    /// it makes asks the hook, then it goes on with the values, its result labeled. Sets where the frame goes on;
    /// `Err` is what it throws.
    #[cold]
    #[inline(never)]
    pub(crate) fn label_instruction(
        &mut self,
        fi: usize,
        at: usize,
        v: Value,
    ) -> Result<(), Value> {
        use crate::bytecode::Op;
        let func = self.frames[fi].func.clone();
        let base = self.frames[fi].base;
        let Some(&op) = func.code.get(at) else {
            return Err(self.label_unsupported("This operation"));
        };
        self.frames[fi].pc = at + 1;
        let jump = |vm: &mut Vm, t: u32| vm.frames[fi].pc = t as usize;
        match op {
            Op::GetMethod(a, _) => {
                let (inner, set) = self.unlabel(&v);
                match self.op_read(&inner, a)? {
                    crate::accessors::Read::Value(f) => {
                        // A built-in or class method found through the prototype is not the labeled value's own.
                        let own = matches!(inner, Value::Obj(id) if self.has_own(id, a));
                        let f = if own { self.relabel(f, set) } else { f };
                        self.push(f);
                        self.push(v);
                    }
                    crate::accessors::Read::Getter(g) => {
                        self.enter_getter_method(g, v)?;
                    }
                }
            }
            Op::ArraySpread => self.spread_labeled(&v)?,
            Op::TypeofGlobal(_) | Op::Typeof => {
                let t = self.typeof_labeled(v);
                self.push(t);
            }
            Op::Not => self.not_labeled(v),
            // `in`, `instanceof`, `===` and `!==` with a labeled operand: a labeled boolean of their values.
            Op::In | Op::InstanceOf | Op::StrictEq | Op::StrictNe => {
                let b = self.pop();
                let a = self.pop();
                let r = match op {
                    // `k in o`: the key under the object.
                    Op::In => self.has_property(&b, &a)?,
                    Op::InstanceOf => self.instance_of(&a, &b)?,
                    Op::StrictEq => self.strict_eq(&a, &b),
                    _ => !self.strict_eq(&a, &b),
                };
                let r = self.relabel_test(r, &a, &b);
                self.push(r);
            }
            Op::Concat(n) => {
                let start = self.stack.len().saturating_sub(n as usize);
                self.concat_labeled(start)?;
            }
            Op::JumpIfFalse(t) => {
                if !self.branch_labeled(v, DecisionKind::Branch)? {
                    jump(self, t);
                }
            }
            Op::JumpIfTrue(t) => {
                if self.branch_labeled(v, DecisionKind::Branch)? {
                    jump(self, t);
                }
            }
            Op::JumpIfFalseKeep(t) => {
                if self.branch_labeled(self.top(), DecisionKind::Logical)? {
                    self.stack.pop();
                } else {
                    jump(self, t);
                }
            }
            Op::JumpIfTrueKeep(t) => {
                if self.branch_labeled(self.top(), DecisionKind::Logical)? {
                    jump(self, t);
                } else {
                    self.stack.pop();
                }
            }
            Op::JumpIfNotNullishKeep(t) => {
                if self.nullish_labeled(self.top())? {
                    self.stack.pop();
                } else {
                    jump(self, t);
                }
            }
            Op::JumpIfNotUndef(t) => {
                if !self.default_labeled()? {
                    jump(self, t);
                }
            }
            Op::OptChain(t) => {
                if self.nullish_labeled(self.top())? {
                    self.stack.pop();
                    self.push(Value::Undef);
                    jump(self, t);
                }
            }
            Op::OptCall(t) => {
                let n = self.stack.len();
                if self.nullish_labeled(self.stack[n - 2].get())? {
                    self.stack.truncate(n - 2);
                    self.push(Value::Undef);
                    jump(self, t);
                }
            }
            // A spread call's argument list a labeled iterable made: once the hook allows its length, the call again
            // with its elements, each labeled.
            Op::CallSpread | Op::NewSpread => {
                let args = self.spread_args_labeled(&v)?;
                let arr = self.new_array(args);
                self.push(arr);
                self.frames[fi].pc = at;
            }
            Op::Throw => {
                self.throw_labeled(v)?;
                self.thrown = None;
                return Err(v);
            }
            // A rest element (`[a, ...rest] = v`) of a labeled iterator: how long it is is the labeled value's.
            Op::IterRest(slot) => {
                let at_slot = base + slot as usize;
                let it = self.stack[at_slot].get();
                self.decide(DecisionKind::Iterate, self.set_of(&it), None)?;
                let mut items = Vec::new();
                loop {
                    let next = self.stack[at_slot + 1].get();
                    match self.iter_step_with(&it, next) {
                        Ok(Some(v)) => items.push(v),
                        Ok(None) => break,
                        Err(e) => {
                            self.stack[at_slot] = Slot::UNDEF;
                            return Err(e);
                        }
                    }
                }
                self.stack[at_slot] = Slot::UNDEF;
                let a = self.new_array(items);
                self.push(a);
            }
            _ => return Err(self.label_unsupported("This operation")),
        }
        Ok(())
    }

    /// Finishes the instruction whose conversion met a labeled value and signaled (`label_signal`): a unary operation
    /// on it, done on its value and labeled. Any other instruction fails closed, with an error located there.
    #[cold]
    #[inline(never)]
    pub(crate) fn label_resume(&mut self) -> Result<(), Value> {
        use crate::bytecode::Op;
        use crate::conversion::code;
        let v = self.take_signal().unwrap_or_default();
        let at = self
            .frames
            .last()
            .filter(|f| !matches!(f.kind, crate::vm::FrameKind::Native(..)))
            .and_then(|f| f.func.code.get(f.pc.wrapping_sub(1)).copied());
        let unary = match at {
            Some(Op::ToStr) => Some(code::TO_STR),
            Some(Op::Neg) => Some(code::NEG),
            Some(Op::BitNot) => Some(code::BIT_NOT),
            Some(Op::Inc) => Some(code::INC),
            Some(Op::Dec) => Some(code::DEC),
            Some(Op::ToNumber | Op::ToNumeric) => Some(code::TO_NUMBER),
            _ => None,
        };
        let (Some(c), Value::Lbl(_)) = (unary, v) else {
            return Err(self.label_unsupported("This operation"));
        };
        let extra = match at {
            Some(Op::ToNumber) => 2,
            _ => 0,
        };
        let r = self.labeled_op(c, v, Value::Undef, Value::Undef, Value::Undef, extra, 0)?;
        self.push(r);
        Ok(())
    }
}

// ---------- built-ins ----------

use crate::native::{NativeOp, Step};
use crate::object::FastMath;

/// Where a built-in is, which with its name says what it does with labeled values.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Holder {
    Global,
    StringProto,
    StringCtor,
    NumberProto,
    NumberCtor,
    BooleanProto,
    ArrayProto,
    ArrayCtor,
    ObjectProto,
    ObjectCtor,
    FunctionProto,
    PromiseProto,
    PromiseCtor,
    MapProto,
    SetProto,
    GeneratorProto,
    Math,
    Json,
    Console,
    DateProto,
    DateCtor,
    RegExpProto,
}

/// The label class of the built-in `name` of `holder` (see `FastMath::LabelPure` and the next ones, and
/// `rust/LABELS.md`): what it does with a labeled receiver or argument. One not listed asks the hook.
fn class_of(holder: Holder, name: &str) -> FastMath {
    use FastMath::*;
    use Holder::*;
    match (holder, name) {
        (Math, _) | (DateProto, _) | (DateCtor, _) | (RegExpProto, _) => LabelPure,
        (
            StringProto,
            "at" | "charAt" | "charCodeAt" | "codePointAt" | "concat" | "endsWith" | "includes"
            | "indexOf" | "lastIndexOf" | "localeCompare" | "match" | "matchAll" | "normalize"
            | "padEnd" | "padStart" | "repeat" | "search" | "slice" | "split" | "startsWith"
            | "substring" | "substr" | "toLowerCase" | "toUpperCase" | "toLocaleLowerCase"
            | "toLocaleUpperCase" | "toString" | "trim" | "trimStart" | "trimEnd" | "trimLeft"
            | "trimRight" | "valueOf" | "isWellFormed" | "toWellFormed",
        ) => LabelPure,
        (StringProto, "replace" | "replaceAll") => LabelPureNoCallback,
        (StringCtor, "fromCharCode" | "fromCodePoint" | "raw") => LabelPure,
        (NumberProto, _) | (BooleanProto, _) => LabelPure,
        (
            NumberCtor,
            "isInteger" | "isFinite" | "isNaN" | "isSafeInteger" | "parseFloat" | "parseInt",
        ) => LabelPure,
        (
            Global,
            "parseInt" | "parseFloat" | "isNaN" | "isFinite" | "encodeURI" | "encodeURIComponent"
            | "decodeURI" | "decodeURIComponent" | "escape" | "unescape" | "atob" | "btoa"
            | "String" | "Number" | "Boolean" | "Array" | "Object",
        ) => LabelPure,
        (Json, _) => LabelPureNoCallback,
        (
            ObjectCtor,
            "keys"
            | "values"
            | "entries"
            | "getOwnPropertyNames"
            | "getPrototypeOf"
            | "is"
            | "hasOwn"
            | "freeze"
            | "seal"
            | "preventExtensions"
            | "isFrozen"
            | "isSealed"
            | "isExtensible",
        ) => LabelPure,
        (
            ObjectProto,
            "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "toString"
            | "toLocaleString"
            | "valueOf",
        ) => LabelPure,
        (ArrayCtor, "isArray") => LabelPure,
        (ArrayCtor, "of") => LabelStore,
        (
            ArrayProto,
            "join" | "indexOf" | "lastIndexOf" | "includes" | "at" | "slice" | "concat"
            | "toString" | "flat" | "keys" | "values" | "entries" | "toReversed" | "toSpliced"
            | "with" | "pop" | "shift" | "reverse" | "copyWithin",
        ) => LabelPure,
        (ArrayProto, "push" | "unshift" | "fill" | "splice") => LabelStore,
        (
            ArrayProto,
            "forEach" | "map" | "filter" | "reduce" | "reduceRight" | "some" | "every" | "find"
            | "findIndex" | "findLast" | "findLastIndex" | "flatMap",
        ) => LabelIterate,
        (ArrayProto, "sort" | "toSorted") => LabelSort,
        (MapProto | SetProto, "get" | "set" | "has" | "delete" | "add") => LabelMapKey,
        (MapProto | SetProto, "clear" | "keys" | "values" | "entries" | "size") => LabelPure,
        (MapProto | SetProto, "forEach") => LabelIterate,
        (PromiseCtor, _) | (PromiseProto, _) | (GeneratorProto, _) => LabelStore,
        (FunctionProto, "call" | "apply" | "bind") => LabelInvoke,
        (FunctionProto, "toString") => LabelPure,
        (Console, _) => LabelLog,
        _ => LabelHook,
    }
}

impl Vm {
    /// Gives every built-in of the run its label class (`class_of`), so its calls go through `call_labeled`: when
    /// the run is set up, after a lazy group is made, and when it is restored. A host function crosses its labeled
    /// arguments itself (`FastMath::LabelHost`).
    pub(crate) fn flag_natives(&mut self) {
        if !self.labels.as_deref().is_some_and(|l| l.live.get()) {
            return;
        }
        let mut classes: FxHashMap<Id, FastMath> = FxHashMap::default();
        let r = &self.realm;
        let mut holders = vec![
            (r.string_proto, Holder::StringProto),
            (r.number_proto, Holder::NumberProto),
            (r.boolean_proto, Holder::BooleanProto),
            (r.array_proto, Holder::ArrayProto),
            (r.object_proto, Holder::ObjectProto),
            (r.function_proto, Holder::FunctionProto),
            (r.promise_proto, Holder::PromiseProto),
            (r.map_proto, Holder::MapProto),
            (r.set_proto, Holder::SetProto),
            (r.generator_proto, Holder::GeneratorProto),
            (r.std.weak_map, Holder::MapProto),
            (r.std.weak_set, Holder::SetProto),
            (r.std.date, Holder::DateProto),
            (r.std.regexp, Holder::RegExpProto),
        ];
        for (name, holder) in [
            ("String", Holder::StringCtor),
            ("Number", Holder::NumberCtor),
            ("Array", Holder::ArrayCtor),
            ("Object", Holder::ObjectCtor),
            ("Promise", Holder::PromiseCtor),
            ("Math", Holder::Math),
            ("JSON", Holder::Json),
            ("console", Holder::Console),
            ("Date", Holder::DateCtor),
        ] {
            if let Some(a) = self.atoms.lookup(name)
                && let Some(Value::Obj(id)) = self.global_map.get(&a)
            {
                holders.push((*id, holder));
            }
        }
        // A global's own name first: `String` is also `String.prototype.constructor`.
        for (k, v) in &self.global_map {
            if let Value::Obj(f) = v
                && matches!(self.heap[*f as usize].kind, Kind::Native { .. })
            {
                classes
                    .entry(*f)
                    .or_insert_with(|| class_of(Holder::Global, self.atoms.text(*k)));
            }
        }
        for (holder, kind) in holders {
            if holder == 0 && kind != Holder::ObjectProto {
                continue;
            }
            for p in self.heap[holder as usize].props.items.iter() {
                if let Value::Obj(f) = p.value()
                    && matches!(self.heap[f as usize].kind, Kind::Native { .. })
                {
                    classes
                        .entry(f)
                        .or_insert_with(|| class_of(kind, self.atoms.text(p.key)));
                }
            }
        }
        for i in 0..self.heap.len() {
            let class = match &self.heap[i].kind {
                Kind::Native { f, fast, .. } if !fast.is_label() => {
                    if std::ptr::fn_addr_eq(*f, crate::host::host_native as crate::vm::NativeFn) {
                        FastMath::LabelHost
                    } else {
                        classes
                            .get(&(i as Id))
                            .copied()
                            .unwrap_or(FastMath::LabelHook)
                    }
                }
                _ => continue,
            };
            if let Kind::Native { fast, .. } = &mut self.heap[i].kind {
                *fast = class;
            }
        }
    }

    /// What a built-in's class does with its labeled receiver and arguments (`vals`, the receiver first) before it
    /// runs: the labels its result carries. It may ask the hook, and replaces what it takes without labels.
    fn prepare_labeled(
        &mut self,
        class: FastMath,
        id: Id,
        vals: &mut [Value],
    ) -> Result<u32, Value> {
        let any = |vm: &Vm, vals: &[Value]| vals.iter().any(|v| vm.set_of(v) != 0);
        let unwrap_all = |vm: &mut Vm, vals: &mut [Value]| {
            let mut set = 0;
            for v in vals.iter_mut() {
                let (inner, s) = vm.unlabel(v);
                set = vm.union(set, s);
                *v = inner;
            }
            set
        };
        Ok(match class {
            FastMath::LabelPure => unwrap_all(self, vals),
            FastMath::LabelPureNoCallback => {
                let callback = vals[1..].iter().any(|v| self.is_callable(v));
                if callback && any(self, vals) {
                    let name = self.native_name(id);
                    let set = vals.iter().fold(0, |s, v| self.union(s, self.set_of(v)));
                    self.decide(DecisionKind::Builtin, set, Some(&name))?;
                }
                unwrap_all(self, vals)
            }
            FastMath::LabelStore => unwrap_all(self, &mut vals[..1]),
            FastMath::LabelInvoke => {
                let (inner, set) = self.unlabel(&vals[0]);
                self.decide(DecisionKind::Callee, set, None)?;
                vals[0] = inner;
                0
            }
            FastMath::LabelMapKey => {
                let set = unwrap_all(self, &mut vals[..1]);
                match vals.get(1).copied() {
                    Some(k) if k.is_lbl() => {
                        let (inner, sk) = self.unlabel(&k);
                        self.decide(DecisionKind::MapKey, sk, None)?;
                        vals[1] = inner;
                        // Which entry is reached depends on the key; what is stored under it doesn't.
                        let name = self.native_name(id);
                        if matches!(name.as_str(), "set" | "add") {
                            set
                        } else {
                            self.union(set, sk)
                        }
                    }
                    _ => set,
                }
            }
            FastMath::LabelIterate => {
                let (inner, set) = self.unlabel(&vals[0]);
                if set != 0 {
                    self.decide(DecisionKind::Iterate, set, None)?;
                    vals[0] = self.relabeled_copy(inner, set);
                }
                set
            }
            FastMath::LabelSort => {
                let (inner, set) = self.unlabel(&vals[0]);
                let mut all = set;
                if let Value::Obj(a) = inner
                    && let Kind::Array(items) = &self.heap[a as usize].kind
                {
                    let items: Vec<Value> = items.clone();
                    for v in &items {
                        all = self.union(all, self.set_of(v));
                    }
                }
                self.decide(DecisionKind::Sort, all, None)?;
                vals[0] = inner;
                set
            }
            FastMath::LabelLog => {
                let set = self.deep_set(vals);
                if set != 0 {
                    let name = self.native_name(id);
                    self.decide(DecisionKind::Builtin, set, Some(&format!("console.{name}")))?;
                }
                0
            }
            _ => {
                if any(self, vals) {
                    let name = self.native_name(id);
                    let set = vals.iter().fold(0, |s, v| self.union(s, self.set_of(v)));
                    self.decide(DecisionKind::Builtin, set, Some(&name))?;
                }
                unwrap_all(self, vals)
            }
        })
    }

    /// A built-in's name, for `Decision::detail`.
    fn native_name(&self, id: Id) -> String {
        match &self.heap[id as usize].kind {
            Kind::Native { name, .. } => self.atoms.text(*name).to_owned(),
            _ => String::new(),
        }
    }

    /// An array's copy whose elements carry `set`, for a built-in that calls back with the elements of a labeled
    /// array; anything else as it is.
    fn relabeled_copy(&mut self, v: Value, set: u32) -> Value {
        let Value::Obj(a) = v else { return v };
        let Kind::Array(items) = &self.heap[a as usize].kind else {
            return v;
        };
        let items: Vec<Value> = items.clone();
        let items: Vec<Value> = items
            .into_iter()
            .map(|x| match x {
                Value::Uninit => x,
                x => self.relabel(x, set),
            })
            .collect();
        self.new_array(items)
    }

    /// The labels anywhere in `vals`: theirs and those of what they hold, a few levels deep.
    fn deep_set(&self, vals: &[Value]) -> u32 {
        let mut set = 0;
        let mut stack: Vec<(Value, u32)> = vals.iter().map(|v| (*v, 0)).collect();
        let mut seen = 0usize;
        while let Some((v, depth)) = stack.pop() {
            seen += 1;
            if seen > 100_000 || depth > 64 {
                break;
            }
            match v {
                Value::Lbl(id) => {
                    let (inner, s) = self.lbl(id);
                    set = self.union(set, s);
                    stack.push((inner, depth + 1));
                }
                Value::Obj(id) => match &self.heap[id as usize].kind {
                    Kind::Array(items) => stack.extend(items.iter().map(|x| (*x, depth + 1))),
                    Kind::Ordinary => stack.extend(
                        self.heap[id as usize]
                            .props
                            .items
                            .iter()
                            .map(|p| (p.value(), depth + 1)),
                    ),
                    Kind::Map(m) | Kind::Set(m) => {
                        for (k, x) in m.iter() {
                            stack.push((*k, depth + 1));
                            stack.push((*x, depth + 1));
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        set
    }

    /// A built-in's call in a run with labels on, its callee, receiver and arguments on the stack from `fpos` (see
    /// `flag_natives`): its class's work on labeled ones, then the call, in label mode: its result, or the frame it
    /// pushed, carries the labels it took and those it met.
    #[cold]
    #[inline(never)]
    pub(crate) fn call_labeled(
        &mut self,
        class: FastMath,
        id: Id,
        fpos: usize,
        argc: usize,
    ) -> Result<bool, Value> {
        let Kind::Native { f, .. } = self.heap[id as usize].kind else {
            return Err(self.label_unsupported("This call"));
        };
        if class == FastMath::LabelHost {
            return self.call_native_dispatch(f, id, fpos, argc);
        }
        let mut vals: Vec<Value> = self.stack[fpos + 1..].iter().map(|s| s.get()).collect();
        let set = match self.prepare_labeled(class, id, &mut vals) {
            Ok(set) => set,
            Err(e) => {
                self.stack.truncate(fpos);
                return Err(e);
            }
        };
        for (i, v) in vals.iter().enumerate() {
            self.stack[fpos + 1 + i] = Slot::pack(*v);
        }
        let outer = self.enter_label_mode();
        let r = self.call_native_dispatch(f, id, fpos, argc);
        let met = self.leave_label_mode(outer);
        let set = self.union(set, met);
        match r {
            Ok(false) => {
                if set != 0 {
                    let v = self.pop();
                    let v = self.relabel(v, set);
                    self.push(v);
                }
                Ok(false)
            }
            Ok(true) => {
                self.wrap_frame(set)?;
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    /// `call_labeled` for a built-in called from native code (`Vm::call`): the result.
    #[cold]
    #[inline(never)]
    pub(crate) fn call_labeled_slice(
        &mut self,
        class: FastMath,
        f: crate::vm::NativeFn,
        id: Id,
        this: Value,
        args: &[Value],
    ) -> Res {
        let mut vals = Vec::with_capacity(args.len() + 1);
        vals.push(this);
        vals.extend_from_slice(args);
        let set = if class == FastMath::LabelHost {
            0
        } else {
            self.prepare_labeled(class, id, &mut vals)?
        };
        if self.native_depth >= crate::vm::MAX_NATIVE_DEPTH {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        self.native_depth += 1;
        self.host.meter.counted = false;
        self.reads.fault = None;
        let outer = self.enter_label_mode();
        let r = f(self, vals[0], &vals[1..], id);
        let r = self.checked_native(r);
        let met = self.leave_label_mode(outer);
        let set = self.union(set, met);
        // The frame it pushed runs in label mode step by step, never while the program runs.
        if self.entered {
            let r = match self.wrap_frame(set) {
                Ok(()) => self.drive_entered(false),
                Err(e) => Err(e),
            };
            self.native_depth -= 1;
            return r;
        }
        self.native_depth -= 1;
        self.host.meter.bytecode = false;
        Ok(self.relabel(r?, set))
    }

    /// `new` of a built-in in a run with labels on: as `call_labeled`, its arguments taken by its class.
    #[cold]
    #[inline(never)]
    pub(crate) fn construct_labeled(
        &mut self,
        class: FastMath,
        f: crate::vm::NativeFn,
        id: Id,
        args: Vec<Value>,
    ) -> Result<bool, Value> {
        let mut vals = Vec::with_capacity(args.len() + 1);
        vals.push(Value::Undef);
        vals.extend(args);
        let set = self.prepare_labeled(class, id, &mut vals)?;
        let args = &vals[1..];
        self.host.meter.counted = false;
        self.convert_ok = true;
        self.reads.fault = None;
        let outer = self.enter_label_mode();
        let r = f(self, Value::Uninit, args, id);
        let r = self.checked_native(r);
        let met = self.leave_label_mode(outer);
        let set = self.union(set, met);
        self.convert_ok = false;
        if self.convert_req.is_some() {
            self.convert_native(id, Value::Uninit, args, false, true)?;
            self.wrap_frame(set)?;
            return Ok(true);
        }
        if std::mem::take(&mut self.entered) {
            self.wrap_frame(set)?;
            return Ok(true);
        }
        self.host.meter.bytecode = false;
        let v = self.relabel(r?, set);
        self.push(v);
        Ok(false)
    }

    /// Makes the native frame a built-in just pushed run in label mode (`NativeOp::Labeled`), its result to carry
    /// `set` and the labels its steps meet. A frame of another kind can't carry labels: with some to carry, it fails.
    pub(crate) fn wrap_frame(&mut self, set: u32) -> Result<(), Value> {
        let Some(state) = self.labels.as_deref() else {
            return Ok(());
        };
        let kind = self.frames.last().map(|f| f.kind);
        match kind {
            Some(crate::vm::FrameKind::Native(NativeOp::Labeled, sub)) => {
                if let Some(Some(w)) = state.frames.borrow_mut().get_mut(sub as usize) {
                    w.set = state.union(w.set, set);
                }
                Ok(())
            }
            Some(crate::vm::FrameKind::Native(op, sub)) => {
                let w = Wrapped { op, sub, set };
                let mut frames = state.frames.borrow_mut();
                let at = match frames.iter().position(Option::is_none) {
                    Some(at) => {
                        frames[at] = Some(w);
                        at
                    }
                    None => {
                        frames.push(Some(w));
                        frames.len() - 1
                    }
                };
                drop(frames);
                let Ok(at) = u16::try_from(at) else {
                    return Err(self.label_unsupported("A built-in this deep in label mode"));
                };
                if let Some(f) = self.frames.last_mut() {
                    f.kind = crate::vm::FrameKind::Native(NativeOp::Labeled, at);
                }
                Ok(())
            }
            _ if set == 0 => Ok(()),
            _ => Err(self.label_unsupported("A built-in that runs the program directly")),
        }
    }

    fn wrapped(&self, sub: u16) -> Option<Wrapped> {
        self.labels
            .as_deref()
            .and_then(|l| l.frames.borrow().get(sub as usize).copied().flatten())
    }

    fn set_wrapped(&self, sub: u16, w: Option<Wrapped>) {
        if let Some(l) = self.labels.as_deref()
            && let Some(slot) = l.frames.borrow_mut().get_mut(sub as usize)
        {
            *slot = w;
        }
    }
}

impl Vm {
    /// A `NativeOp::Labeled` frame's step is the step of the op it wraps, in label mode: the op, its sub-op and what
    /// `labeled_leave` needs. `Vm::native_op` runs it in its place, so the dispatch keeps one call of each step.
    #[cold]
    #[inline(never)]
    pub(crate) fn labeled_enter(&mut self, sub: u16) -> Result<(Wrapped, u32), Value> {
        let Some(w) = self.wrapped(sub) else {
            return Err(self.label_unsupported("A built-in's frame"));
        };
        Ok((w, self.enter_label_mode()))
    }

    /// After a labeled frame's step (`labeled_enter`): its result with the labels its built-in met so far.
    #[cold]
    #[inline(never)]
    pub(crate) fn labeled_leave(
        &mut self,
        sub: u16,
        (w, outer): (Wrapped, u32),
        r: Result<Step, Value>,
    ) -> Result<Step, Value> {
        let met = self.leave_label_mode(outer);
        let set = self.union(w.set, met);
        match r {
            Ok(Step::Done(v)) => {
                self.set_wrapped(sub, None);
                Ok(Step::Done(self.relabel(v, set)))
            }
            Ok(Step::DoneEmpty) => {
                self.set_wrapped(sub, None);
                Ok(Step::DoneEmpty)
            }
            r => {
                self.set_wrapped(sub, Some(Wrapped { set, ..w }));
                r
            }
        }
    }
}
