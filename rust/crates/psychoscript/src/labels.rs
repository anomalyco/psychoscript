//! Value labels (Rust only, opt-in with [`Runtime::labels`](crate::Runtime::labels)): host-defined labels on program
//! values, carried by what the program computes from them, and a hook the host answers when a labeled value decides
//! the program's control flow. `rust/LABELS.md` describes the model and what each operation does with a labeled value.
//!
//! A labeled value is a `Value::Lbl` naming a `Kind::Labeled` heap object, which holds the value (never labeled
//! itself) and its label set, interned here by number (0 is no labels). A run with labels off never makes one, so a
//! path that meets one is always past the fast paths: arithmetic on a labeled number is not arithmetic on two
//! numbers. Where an operation can't carry labels, it fails closed: the hook is asked, or the run throws.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::host_function::Failure;
use crate::object::{Kind, Obj};
use crate::value::{Id, Value};
use crate::vm::Vm;

/// A host-defined label: an opaque name, such as `pending:bucket.arn` or `secret:stripe`, or a small payload or id
/// the host encodes as text. The VM only compares labels and keeps them in sets.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Label(Arc<str>);

impl Label {
    pub fn new(name: impl Into<Arc<str>>) -> Self {
        Label(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Label {
    fn from(s: &str) -> Self {
        Label::new(s)
    }
}

impl From<String> for Label {
    fn from(s: String) -> Self {
        Label::new(s)
    }
}

/// A set of labels, sorted and without duplicates. Cheap to clone.
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub struct Labels(Arc<[Label]>);

impl Labels {
    pub fn new<L: Into<Label>>(labels: impl IntoIterator<Item = L>) -> Self {
        let mut v: Vec<Label> = labels.into_iter().map(Into::into).collect();
        v.sort();
        v.dedup();
        Labels(v.into())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Label> {
        self.0.iter()
    }

    pub fn contains(&self, label: &Label) -> bool {
        self.0.binary_search(label).is_ok()
    }

    /// Whether any label's name starts with `prefix`.
    pub fn any_prefixed(&self, prefix: &str) -> bool {
        self.0.iter().any(|l| l.as_str().starts_with(prefix))
    }

    /// The labels of both sets.
    pub fn union(&self, other: &Labels) -> Labels {
        if other.is_empty() || Arc::ptr_eq(&self.0, &other.0) {
            return self.clone();
        }
        if self.is_empty() {
            return other.clone();
        }
        let (mut a, mut b) = (self.0.iter().peekable(), other.0.iter().peekable());
        let mut out = Vec::with_capacity(self.len() + other.len());
        loop {
            match (a.peek(), b.peek()) {
                (Some(x), Some(y)) => match x.cmp(y) {
                    std::cmp::Ordering::Less => out.push(a.next().cloned()),
                    std::cmp::Ordering::Greater => out.push(b.next().cloned()),
                    std::cmp::Ordering::Equal => {
                        out.push(a.next().cloned());
                        b.next();
                    }
                },
                (Some(_), None) => out.push(a.next().cloned()),
                (None, Some(_)) => out.push(b.next().cloned()),
                (None, None) => break,
            }
        }
        Labels(out.into_iter().flatten().collect())
    }

    /// The labels `keep` keeps.
    pub fn retain(&self, keep: impl Fn(&Label) -> bool) -> Labels {
        Labels(self.0.iter().filter(|l| keep(l)).cloned().collect())
    }
}

impl<L: Into<Label>> FromIterator<L> for Labels {
    fn from_iter<I: IntoIterator<Item = L>>(iter: I) -> Self {
        Labels::new(iter)
    }
}

impl fmt::Debug for Labels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.iter()).finish()
    }
}

/// What a labeled value decided, for [`Decision::kind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DecisionKind {
    /// A branch: `if`, `?:`, a loop's test, a `switch` case, `!` of a condition.
    Branch,
    /// `&&` or `||`.
    Logical,
    /// `??`, `?.`, or whether a default value applies (`x = 1` in parameters and destructuring).
    Nullish,
    /// Iterating a labeled value: `for-of`, `for-in`, `yield*`, a spread into a call, or a built-in that visits a
    /// labeled array or calls back for each of its elements.
    Iterate,
    /// A computed property key: `o[k]`, `k in o`, `delete o[k]`, a computed key in a literal or class.
    Key,
    /// A `Map`, `Set`, `WeakMap` or `WeakSet` key.
    MapKey,
    /// Calling a labeled function, or `new` with one.
    Callee,
    /// Throwing a labeled value.
    Throw,
    /// Sorting labeled values, with a comparator or without.
    Sort,
    /// A built-in with no label semantics given a labeled value ([`Decision::detail`] names it). If the hook allows
    /// it, the built-in runs on the values without their labels and its result carries them all.
    Builtin,
}

/// A labeled value about to decide the program's control flow, for the hook of
/// [`Runtime::labels`](crate::Runtime::labels).
#[derive(Debug)]
#[non_exhaustive]
pub struct Decision<'a> {
    pub kind: DecisionKind,
    /// The labels of the value, or values, deciding.
    pub labels: &'a Labels,
    /// The 1-based line and column in the program, as [`Call::location`](crate::Call::location) gives them.
    pub location: Option<(u32, u32)>,
    /// What decides, where the kind alone doesn't say: the built-in's name for [`DecisionKind::Builtin`].
    pub detail: Option<&'a str>,
}

/// The host's answer to a [`Decision`]: allow it, or a failure the program throws there, which it can catch.
pub type LabelHook = dyn Fn(&Decision<'_>) -> Result<(), Failure> + Send + Sync;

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
    /// The labels the program's result held as it crossed to the host, for `Outcome::labels`.
    pub(crate) crossed: Cell<u32>,
}

/// The error a conversion outside a label-mode built-in returns for a labeled value: never a program value, caught
/// in `Vm::handle_throw` before anything else sees it.
pub(crate) const SIGNAL: Value = Value::Lbl(u32::MAX);

impl LabelState {
    pub(crate) fn new(hook: Arc<LabelHook>) -> Self {
        LabelState {
            hook,
            table: RefCell::new(Table::new()),
            acc: Cell::new(0),
            depth: Cell::new(0),
            signal: Cell::new(None),
            crossed: Cell::new(0),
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

    pub(crate) fn acc(&self) -> u32 {
        self.acc.get()
    }

    pub(crate) fn set_acc(&self, set: u32) {
        self.acc.set(set);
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
        Value::Lbl(self.alloc(Obj::new(None, Kind::Labeled { value: inner, set })))
    }

    /// A built-in running in label mode met a labeled value of `set` where it reads it: its result carries `set`.
    #[inline]
    pub(crate) fn label_seen(&self, set: u32) {
        if let Some(l) = &self.labels {
            l.acc.set(l.union(l.acc.get(), set));
        }
    }

    /// `v` without its labels as the program's result crosses to the host as data: they go to `Outcome::labels`.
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

    /// The labels the program's result held as it crossed (`crossed`).
    pub(crate) fn crossed_labels(&self) -> crate::Labels {
        match &self.labels {
            Some(l) => l.labels(l.crossed.get()),
            None => crate::Labels::default(),
        }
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
        let decision = Decision {
            kind,
            labels: &labels,
            location,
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
