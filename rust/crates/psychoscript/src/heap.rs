//! `Limits::max_heap_bytes`: how much a run's heap may hold, as the reference measures it (`src/runtime/heap.ts`).
//! The heap is measured, not the process: everything the run can still reach, in a size model both implementations
//! share, so a measurement is the same on every platform and garbage never counts.
//!
//! - An object made by the run: `OBJECT_BYTES`, plus `PROPERTY_BYTES` per own property, plus `ELEMENT_BYTES` per
//!   array element or argument (holes included), `ENTRY_BYTES` per Map or Set entry, and `ENTRY_BYTES` per reachable
//!   WeakMap or WeakSet entry whose key is reachable (ephemerons). A function's `name` and `length` are part of it,
//!   an accessor's own object part of its property, and the program body's function object, which the reference has
//!   none of, counts nothing.
//! - A typed array's storage: one per byte, once for every view and `ArrayBuffer` that shares it.
//! - What the fresh runtime made (built-ins, host globals, and the lazy groups of built-ins it sets up later) counts
//!   nothing, though the objects the program stored on it do.
//! - A string value or dynamically interned property key: `STRING_BYTES` plus two per UTF-16 code unit, once per
//!   live string allocation (`StrId`). Compile-time/built-in property keys count as part of their property, an error's
//!   `stack` text as part of the error, and a built-in's own texts nothing.
//! - A BigInt wider than 128 bits: `BIGINT_BYTES` plus one per magnitude byte (`bits.div_ceil(8)`), once per
//!   distinct value (BigInts are interned). Smaller BigInts count nothing.
//!
//! Measuring walks the reachable heap (`reach.rs`), so it is paced by allocation: the run counts roughly what it
//! allocated since the last measurement (objects and strings made, what concatenations copy, array contents, elements
//! and properties added at once, and `FUEL_BYTES` per unit of the reference's fuel for the rest), and measures again at
//! its next safe point once that could have taken it past the limit, and always as its body returns (its bindings
//! still live) and when the run ends. Over the limit, the run stops with `MemoryLimitExceeded`. When the
//! measurements between the first and the last fall differs from the reference's; what each one finds is the same.

use rustc_hash::FxHashMap;

use crate::DiagnosticKind;
use std::sync::Arc;

use crate::object::{Kind, Obj};
use crate::reach::Ref;
use crate::strings::{Atom, StrId};
use crate::value::{Id, Value};
use crate::vm::Vm;

pub(crate) const OBJECT_BYTES: u64 = 64;
pub(crate) const PROPERTY_BYTES: u64 = 32;
pub(crate) const ELEMENT_BYTES: u64 = 16;
pub(crate) const ENTRY_BYTES: u64 = 32;
pub(crate) const STRING_BYTES: u64 = 16;
pub(crate) const BIGINT_BYTES: u64 = 16;
/// What a unit of fuel is assumed to allocate, for growth nothing else counts (`push`, a property added).
pub(crate) const FUEL_BYTES: u64 = 2;

/// One run's pacing of measurements against its limit, or at its waits for the host when it has none.
pub(crate) struct HeapMeter {
    pub(crate) limit: Option<u64>,
    /// Measures at the run's waits for the host too ([`Runtime::measure_heap`](crate::Runtime::measure_heap)).
    waits: bool,
    /// Roughly what the run allocated since the last measurement.
    pub(crate) debt: u64,
    /// The last measurement, or `None` before the first one of a restored run.
    live: Option<u64>,
    /// Objects and strings in the arenas as of the last look, whose growth is charged.
    objects: usize,
    strings: usize,
    /// Tracking an upper bound on live bytes during the active GC cycle (`limit.is_some() && !waits`).
    pub(crate) sweep_active: bool,
    /// Running conservative upper bound accumulated by the active GC cycle's sweep.
    pub(crate) sweep_bytes: u64,
    /// Lazily cached upper bound for permanent slots below `snapshot_base` (all base strings plus any
    /// large `BigInt` literals loaded before `snapshot_base.heap`).
    base_bytes: Option<u64>,
    #[cfg(test)]
    measure_count: u64,
    #[cfg(test)]
    last_sweep_upper: Option<u64>,
}

impl HeapMeter {
    fn due(&self) -> bool {
        let Some(limit) = self.limit else {
            return false;
        };
        match self.live {
            None => true,
            Some(live) => self.debt >= limit.saturating_sub(live).max(limit / 16),
        }
    }

    /// At a wait for the host: once the run allocated a sixteenth of what it last reached, the pacing of a limit's
    /// last stretch.
    fn due_at_wait(&self) -> bool {
        match self.live {
            None => true,
            Some(live) => self.debt > 0 && self.debt >= live / 16,
        }
    }

    /// Charges any uncharged object growth up to `old_len` and resets the high-water mark after the collector frees
    /// slots at the heap's end.
    pub(crate) fn on_heap_truncate(&mut self, old_len: usize, new_len: usize) {
        self.debt += old_len.saturating_sub(self.objects) as u64 * OBJECT_BYTES;
        self.objects = new_len;
    }
}

impl Vm {
    /// Starts pacing measurements once the run is set up, if it has a heap limit or measures at its waits; a restored
    /// run measures at its first safe point under a limit, else at its first wait.
    pub(crate) fn start_heap_meter(&mut self, restored: bool, waits: bool) {
        let limit = self.limits.max_heap_bytes;
        self.heap_meter = (limit.is_some() || waits).then(|| {
            Box::new(HeapMeter {
                limit,
                waits,
                debt: 0,
                live: if restored { None } else { Some(0) },
                objects: self.heap.len(),
                strings: self.atoms.bufs.len(),
                sweep_active: false,
                sweep_bytes: 0,
                base_bytes: None,
                #[cfg(test)]
                measure_count: 0,
                #[cfg(test)]
                last_sweep_upper: None,
            })
        });
    }

    /// Runs `setup`, a lazy group's, noting the objects and strings it makes as built-ins, meter or not: a state saved
    /// without one may resume with one.
    pub(crate) fn making_builtins(&mut self, setup: fn(&mut Vm)) {
        let len = self.heap.len();
        let outer = self.gc.record_made();
        // Its strings go at the end, as built-in names do, so they are the ones past `str_len`: freed slots wait.
        let str_len = self.atoms.bufs.len();
        let str_free =
            (!self.atoms.gc.free.is_empty()).then(|| std::mem::take(&mut self.atoms.gc.free));
        setup(self);
        if let Some(free) = str_free {
            // Only a collection step frees strings, and steps run only at safe points, never inside setup.
            debug_assert!(self.atoms.gc.free.is_empty());
            self.atoms.gc.free = free;
        }
        let made = self.gc.made(outer);
        self.lazy_builtins.extend(made);
        self.lazy_builtins.extend(len as Id..self.heap.len() as Id);
        for id in str_len..self.atoms.bufs.len() {
            self.atoms.set_builtin(id as StrId);
        }
    }

    /// Charges the heap meter with `bytes` an instruction or built-in adds to an existing array or object, which
    /// allocates no object or string the arenas' growth would count.
    #[inline]
    pub(crate) fn charge_heap(&mut self, bytes: u64) {
        if let Some(m) = self.heap_meter.as_deref_mut() {
            m.debt += bytes;
        }
    }

    /// Charges the heap meter with `n` elements added to an existing array at once.
    #[cold]
    #[inline(never)]
    pub(crate) fn charge_elements(&mut self, n: usize) {
        self.charge_heap(n as u64 * ELEMENT_BYTES);
    }

    /// Charges the heap meter with the own properties `id` gained since it had `before`.
    pub(crate) fn charge_props(&mut self, id: Id, before: usize) {
        let now = self.heap[id as usize].props.len();
        self.charge_heap(now.saturating_sub(before) as u64 * PROPERTY_BYTES);
    }

    /// Charges what the arenas grew by (including reused string slots), and `fuel` units of the reference's fuel.
    fn heap_charge(&mut self, fuel: u64) {
        if self.heap_meter.is_none() {
            return;
        }
        let (objects, strings, reused) = (
            self.heap.len(),
            self.atoms.bufs.len(),
            self.atoms.take_reused(),
        );
        let Some(m) = self.heap_meter.as_deref_mut() else {
            return;
        };
        m.debt += objects.saturating_sub(m.objects) as u64 * OBJECT_BYTES
            + (strings.saturating_sub(m.strings) + reused) as u64 * STRING_BYTES
            + fuel * FUEL_BYTES;
        m.objects = objects;
        m.strings = strings;
    }

    /// Starts conservative live-byte tracking for the GC cycle beginning now, when a heap limit is active without
    /// wait-point reporting (`Runtime::measure_heap`), no typed-array buffers are lent out, a baseline reading
    /// exists, and the permanent `snapshot_base` upper bound itself fits below `limit`. Returns whether active.
    pub(crate) fn heap_sweep_start(&mut self) -> bool {
        let (limit, live, waits) = match self.heap_meter.as_deref() {
            Some(m) => match (m.limit, m.live) {
                (Some(limit), Some(live)) => (limit, live, m.waits),
                _ => return false,
            },
            None => return false,
        };
        if waits || !self.lends.is_empty() {
            if let Some(m) = self.heap_meter.as_deref_mut() {
                m.sweep_active = false;
            }
            return false;
        }
        // Only pay sweep-byte inspection once debt reaches two-thirds of the measurement threshold; cycles well
        // below the threshold skip reading live `Obj`/`StrBuf` headers and enabling the sweep write barrier.
        self.heap_charge(0);
        let threshold = limit.saturating_sub(live).max(limit / 16);
        let Some(m) = self.heap_meter.as_deref() else {
            return false;
        };
        if m.debt < threshold.saturating_mul(2) / 3 {
            if let Some(m) = self.heap_meter.as_deref_mut() {
                m.sweep_active = false;
            }
            return false;
        }
        let base = match m.base_bytes {
            Some(b) => b,
            None => {
                let b = base_bytes(self);
                if let Some(m) = self.heap_meter.as_deref_mut() {
                    m.base_bytes = Some(b);
                }
                b
            }
        };
        let Some(m) = self.heap_meter.as_deref_mut() else {
            return false;
        };
        if base >= limit {
            m.sweep_active = false;
            return false;
        }
        m.sweep_active = true;
        m.sweep_bytes = base;
        true
    }

    /// Cancels in-progress sweep upper-bound tracking and disables sweep-phase write barriers.
    pub(crate) fn heap_sweep_abort(&mut self) {
        if let Some(m) = self.heap_meter.as_deref_mut()
            && m.sweep_active
        {
            m.sweep_active = false;
            self.heap.barrier_on = self.heap.marking;
            self.atoms.stop_sweep_tracking();
        }
    }

    /// Finishes sweep upper-bound tracking at the end of a GC cycle. Because every live object and string at this
    /// instant was either accounted for during the sweep, tracked as dirty/reused/tail-allocated during the cycle,
    /// or bounded by `base_bytes`, `upper >= measure(self)`. Commits `live = Some(upper)` and `debt = 0` only when
    /// strictly below `limit`; never updates `Run::heap_bytes`, which reports exact `measure` readings only.
    pub(crate) fn heap_sweep_finish(&mut self, extra_str_bytes: u64) {
        let upper = {
            let Some(m) = self.heap_meter.as_deref_mut() else {
                return;
            };
            if !m.sweep_active {
                return;
            }
            m.sweep_active = false;
            let upper = m.sweep_bytes.saturating_add(extra_str_bytes);
            #[cfg(test)]
            {
                m.last_sweep_upper = Some(upper);
            }
            upper
        };
        // Sync arena high-water marks and drain reused string slots so pre-cycle allocations are not billed twice.
        self.heap_charge(0);
        if let Some(m) = self.heap_meter.as_deref_mut()
            && m.live.is_some()
            && m.limit.is_some_and(|limit| upper < limit)
        {
            m.live = Some(upper);
            m.debt = 0;
        }
    }

    #[cfg(test)]
    pub(crate) fn heap_measure_count(&self) -> u64 {
        self.heap_meter.as_deref().map_or(0, |m| m.measure_count)
    }

    #[cfg(test)]
    pub(crate) fn heap_last_sweep_upper(&self) -> Option<u64> {
        self.heap_meter.as_deref().and_then(|m| m.last_sweep_upper)
    }

    /// A safe point after `fuel` units of the reference's fuel: measures the heap when that is due.
    #[cold]
    pub(crate) fn heap_point(&mut self, fuel: u64) {
        self.heap_charge(fuel);
        if self.heap_meter.as_deref().is_some_and(HeapMeter::due) {
            self.heap_measure();
        }
    }

    /// The body is returning `v`: the heap is measured once more, with the body's own bindings still on the stack, and
    /// `v` among them, as they are as it ends.
    #[cold]
    pub(crate) fn heap_body_end(&mut self, v: Value) {
        if self.fatal.is_some() || !self.heap_limited() {
            return;
        }
        self.heap_charge(0);
        self.push(v);
        self.heap_measure();
        self.pop();
    }

    /// The run stopped to wait for the host: with [`Runtime::measure_heap`](crate::Runtime::measure_heap), measures
    /// when it allocated enough since the last measurement, so [`Run::heap_bytes`](crate::Run::heap_bytes) stays
    /// current for an idle run.
    #[cold]
    pub(crate) fn heap_wait(&mut self) {
        if self.fatal.is_some()
            || self.outcome.is_some()
            || self.replay_meter.is_some()
            || !self.heap_meter.as_deref().is_some_and(|m| m.waits)
        {
            return;
        }
        self.heap_charge(0);
        if self
            .heap_meter
            .as_deref()
            .is_some_and(HeapMeter::due_at_wait)
        {
            self.heap_measure();
        }
    }

    /// The run ended: what it leaves reachable, its value among it, is measured once more against the limit.
    pub(crate) fn heap_final(&mut self) {
        if self.fatal.is_none() && self.heap_limited() {
            self.heap_measure();
        }
    }

    /// End of a `LiveSession::enter` call: charges arena growth, measures whenever the limit
    /// could have been exceeded (including Rust-side `HostCtx::set` mutations), and updates
    /// `measure_heap` waits when enabled.
    pub(crate) fn heap_enter_end(&mut self) {
        if self.fatal.is_some() || self.heap_meter.is_none() {
            return;
        }
        self.heap_charge(0);
        let over_estimate = self.heap_meter.as_deref().is_some_and(|m| {
            m.due()
                || m.limit.is_some_and(|limit| {
                    m.live
                        .is_none_or(|live| live.saturating_add(m.debt) > limit)
                })
        });
        if over_estimate {
            self.heap_measure();
        } else {
            self.heap_wait();
        }
    }

    fn heap_limited(&self) -> bool {
        self.heap_meter
            .as_deref()
            .is_some_and(|m| m.limit.is_some())
    }

    /// Measures the heap; over the limit, the run stops at its next check, which no handler sees.
    fn heap_measure(&mut self) {
        let bytes = measure(self);
        self.host.run.set_heap_bytes(bytes);
        // Cancel any in-flight sweep upper bound so it cannot overwrite this fresher exact measurement.
        self.heap_sweep_abort();
        let Some(m) = self.heap_meter.as_deref_mut() else {
            return;
        };
        #[cfg(test)]
        {
            m.measure_count += 1;
        }
        m.live = Some(bytes);
        m.debt = 0;
        let Some(limit) = m.limit else {
            return;
        };
        if bytes <= limit || self.fatal.is_some() {
            return;
        }
        let message = format!("Execution exceeded its memory limit of {limit} bytes.");
        self.fatal = Some((DiagnosticKind::MemoryLimitExceeded, message));
        self.stop_soon();
    }
}

/// Upper bound on what `measure` can ever charge for permanent slots below `snapshot_base`: all strings in
/// `0..snapshot_base.bufs` plus any large `BigInt` literals loaded before `snapshot_base.heap`.
fn base_bytes(vm: &Vm) -> u64 {
    let mut bytes = 0u64;
    let str_base = vm.snapshot_base.bufs.min(vm.atoms.bufs.len());
    for i in 0..str_base {
        bytes = bytes.saturating_add(STRING_BYTES + 2 * vm.atoms.sref(i as StrId).len16() as u64);
    }
    let obj_base = vm.snapshot_base.heap.min(vm.heap.len());
    for i in 0..obj_base {
        if let Kind::BigInt(n) = &vm.heap[i].kind {
            bytes = bytes.saturating_add(bigint_bytes(n));
        }
    }
    bytes
}

/// O(1) upper bound on what `measure` charges for a single live object `o` at `id >= snapshot_base.heap`.
#[inline]
pub(crate) fn live_obj_upper_bytes(vm: &Vm, o: &Obj) -> u64 {
    match &o.kind {
        Kind::BigInt(n) => bigint_bytes(n),
        Kind::Storage(data) => data.len() as u64,
        Kind::Accessor(_) => 0,
        Kind::Closure(c) if vm.protos.first().is_some_and(|p| Arc::ptr_eq(p, &c.proto)) => 0,
        Kind::Array(items) | Kind::Arguments(items) => {
            OBJECT_BYTES
                + PROPERTY_BYTES * o.props.len() as u64
                + ELEMENT_BYTES * items.len() as u64
        }
        Kind::Map(m) | Kind::Set(m) | Kind::WeakMap(m) | Kind::WeakSet(m) => {
            OBJECT_BYTES + PROPERTY_BYTES * o.props.len() as u64 + ENTRY_BYTES * m.live as u64
        }
        _ => OBJECT_BYTES + PROPERTY_BYTES * o.props.len() as u64,
    }
}

/// Size of a heap BigInt in the shared model, independent of internal storage: `BIGINT_BYTES` plus its
/// magnitude in bytes once wider than 128 bits, else `0`.
pub(crate) fn bigint_bytes(n: &crate::builtins::bigint::BigNum) -> u64 {
    match n {
        crate::builtins::bigint::BigNum::Large(b) if b.bits() > 128 => {
            BIGINT_BYTES + b.bits().div_ceil(8)
        }
        _ => 0,
    }
}

/// What the run can still reach, in the size model above.
pub(crate) fn measure(vm: &Vm) -> u64 {
    let mut w = Walk {
        vm,
        objects: BitSet::new(vm.heap.len()),
        cells: BitSet::new(vm.cells.len()),
        strings: BitSet::new(vm.atoms.bufs.len()),
        atoms: BitSet::new(vm.atoms.atom_str.len()),
        work: Vec::new(),
        weak: Vec::new(),
        bytes: 0,
    };
    crate::reach::roots_but(vm, true, &mut |r| w.see(r));
    let stack = vm.atoms.map.get("stack");
    let named = [Some(&vm.names.name), Some(&vm.names.length)];
    let base = vm.snapshot_base.heap;
    let own = lazy_builtin_bitset(vm, base);
    // O(N + E) ephemeron fixpoint: each reachable `WeakMap` is scanned once, parking values whose keys are not yet
    // visited in `waiting` and releasing them as soon as their key is popped.
    let mut scanned_weak = 0;
    let mut waiting: FxHashMap<Id, Vec<Value>> = FxHashMap::default();
    loop {
        while let Some(id) = w.work.pop() {
            if !waiting.is_empty()
                && let Some(vals) = waiting.remove(&id)
            {
                for v in vals {
                    w.value(v);
                }
            }
            let o = &vm.heap[id as usize];
            if let Kind::BigInt(n) = &o.kind {
                w.bytes += bigint_bytes(n);
                continue;
            }
            if (id as usize) < base || own.get(id as usize - base) {
                // A built-in: what the program stored on it counts, its own names and texts do not.
                crate::reach::children(o, &mut |r| {
                    if !matches!(r, Ref::Str(_)) {
                        w.see(r)
                    }
                });
                continue;
            }
            if matches!(o.kind, Kind::WeakMap(_) | Kind::WeakSet(_)) {
                w.weak.push(id);
            }
            w.bytes += object_bytes(vm, o);
            // A typed array's storage counts once, whole, however many views and `ArrayBuffer`s share it.
            if let Kind::Storage(data) = &o.kind {
                w.bytes += data.len() as u64;
            }
            // An error's `stack` text counts as part of the error, a function's `name` and `length` as part of it.
            let skip: &[Option<&Atom>] = match &o.kind {
                Kind::Error(_) => &[stack, stack],
                Kind::Closure(_) | Kind::Native { .. } | Kind::Bound(_) => &named,
                _ => &[],
            };
            if skip.is_empty() {
                crate::reach::children(o, &mut |r| w.see(r));
                continue;
            }
            crate::reach::head(o, &mut |r| w.see(r));
            for p in &o.props.items {
                if !skip.contains(&Some(&p.key)) {
                    w.see(Ref::Atom(p.key));
                    w.value(p.value());
                }
            }
        }
        if scanned_weak >= w.weak.len() {
            break;
        }
        while scanned_weak < w.weak.len() {
            let id = w.weak[scanned_weak];
            scanned_weak += 1;
            if let Kind::WeakMap(m) = &vm.heap[id as usize].kind {
                for &(k, v) in m.iter() {
                    let Value::Obj(kid) = k else {
                        w.value(k);
                        w.value(v);
                        continue;
                    };
                    if w.objects.get(kid as usize) {
                        w.value(v);
                    } else {
                        waiting.entry(kid).or_default().push(v);
                    }
                }
            }
        }
        if w.work.is_empty() {
            break;
        }
    }
    for &id in &w.weak {
        if let Kind::WeakMap(m) | Kind::WeakSet(m) = &vm.heap[id as usize].kind {
            let live = m
                .iter()
                .filter(|(k, _)| match *k {
                    Value::Obj(kid) => w.objects.get(kid as usize),
                    _ => true,
                })
                .count();
            w.bytes += ENTRY_BYTES * live as u64;
        }
    }
    w.bytes
}

fn object_bytes(vm: &Vm, o: &Obj) -> u64 {
    let props = match &o.kind {
        // A function's own `name` and `length` count as part of it.
        Kind::Closure(_) | Kind::Native { .. } | Kind::Bound(_) => o
            .props
            .items
            .iter()
            .filter(|p| p.key != vm.names.name && p.key != vm.names.length)
            .count(),
        _ => o.props.len(),
    };
    let own = OBJECT_BYTES + PROPERTY_BYTES * props as u64;
    match &o.kind {
        // An accessor's own object is part of its property; a buffer's storage counts as its bytes.
        // A BigInt is counted in `measure` before the built-in skip.
        Kind::Accessor(_) | Kind::Storage(_) | Kind::BigInt(_) => 0,
        // The program's body, which the reference runs with no function object.
        Kind::Closure(c) if vm.protos.first().is_some_and(|p| Arc::ptr_eq(p, &c.proto)) => 0,
        Kind::Array(items) | Kind::Arguments(items) => own + ELEMENT_BYTES * items.len() as u64,
        Kind::Map(m) | Kind::Set(m) => own + ENTRY_BYTES * m.live as u64,
        Kind::WeakMap(_) | Kind::WeakSet(_) => own,

        _ => own,
    }
}

/// Compact, bounds-checked bit set replacing `Vec<bool>` mark arrays in [`measure`].
struct BitSet {
    words: Vec<u64>,
    len: usize,
}

impl BitSet {
    fn new(len: usize) -> Self {
        let mut words = vec![0u64; len.div_ceil(64)];
        let rem = len & 63;
        if rem != 0
            && let Some(last) = words.last_mut()
        {
            // Pre-set padding bits `len..words.len() * 64` so `insert` needs only one bounds check.
            *last = !0u64 << rem;
        }
        Self { words, len }
    }

    #[inline]
    fn get(&self, i: usize) -> bool {
        i < self.len
            && self
                .words
                .get(i >> 6)
                .is_some_and(|&w| (w & (1u64 << (i & 63))) != 0)
    }

    /// Sets bit `i`, returning `true` when `i < self.len` and the bit was previously unset.
    #[inline]
    fn insert(&mut self, i: usize) -> bool {
        let Some(word) = self.words.get_mut(i >> 6) else {
            return false;
        };
        let mask = 1u64 << (i & 63);
        let old = *word;
        if (old & mask) != 0 {
            return false;
        }
        *word = old | mask;
        true
    }
}

/// Builds the lazy-built-in mask above `base`, sized only through the highest in-range lazy ID
/// (and allocating 0 bytes when `vm.lazy_builtins` has no in-range entries).
fn lazy_builtin_bitset(vm: &Vm, base: usize) -> BitSet {
    if vm.lazy_builtins.is_empty() {
        return BitSet::new(0);
    }
    let heap_above_base = vm.heap.len().saturating_sub(base);
    let own_len = vm
        .lazy_builtins
        .iter()
        .filter_map(|&id| (id as usize).checked_sub(base))
        .filter(|&i| i < heap_above_base)
        .max()
        .map_or(0, |max_i| max_i + 1);
    let mut own = BitSet::new(own_len);
    if own_len > 0 {
        for &id in &vm.lazy_builtins {
            if let Some(i) = (id as usize).checked_sub(base) {
                own.insert(i);
            }
        }
    }
    own
}

struct Walk<'v> {
    vm: &'v Vm,
    objects: BitSet,
    cells: BitSet,
    strings: BitSet,
    atoms: BitSet,
    work: Vec<Id>,
    weak: Vec<Id>,
    bytes: u64,
}

impl Walk<'_> {
    fn see(&mut self, r: Ref) {
        match r {
            Ref::Obj(id) => {
                if self.objects.insert(id as usize) {
                    self.work.push(id);
                }
            }
            Ref::Str(s) => self.string(s),
            Ref::Cell(c) => {
                if self.cells.insert(c as usize) {
                    self.value(self.vm.cells[c as usize].get());
                }
            }
            Ref::Atom(a) => self.atom(a),
        }
    }

    fn atom(&mut self, a: Atom) {
        if (a as usize) < self.vm.snapshot_base.atoms || !self.atoms.insert(a as usize) {
            return;
        }
        let Some(&s) = self.vm.atoms.atom_str.get(a as usize) else {
            return;
        };
        if s == crate::strings::NO_ATOM {
            return;
        }
        if s as usize >= self.vm.atoms.bufs.len() || self.vm.atoms.is_builtin(s) {
            return;
        }
        self.string(s);
    }

    fn value(&mut self, v: Value) {
        match v {
            Value::Obj(id) => self.see(Ref::Obj(id)),
            Value::Big(id) if crate::builtins::bigint::on_heap(id) => self.see(Ref::Obj(id)),
            Value::Str(s) => self.string(s),
            _ => {}
        }
    }

    fn string(&mut self, s: u32) {
        if !self.strings.insert(s as usize) {
            return;
        }
        let r = self.vm.atoms.sref(s);
        self.bytes += STRING_BYTES + 2 * r.len16() as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProgramOptions, Runtime};

    #[test]
    fn bitset_empty_and_out_of_range() {
        let mut bs = BitSet::new(0);
        assert_eq!(bs.words.capacity(), 0);
        for i in [0, 1, 63, 64, 65, usize::MAX] {
            assert!(!bs.get(i), "empty get({i})");
            assert!(!bs.insert(i), "empty insert({i})");
        }
    }

    #[test]
    fn bitset_word_boundaries_and_padding_bits() {
        for len in [1, 63, 64, 65, 127, 128, 129, 200] {
            let mut bs = BitSet::new(len);
            assert_eq!(bs.words.len(), len.div_ceil(64));

            // Out-of-range indices, including padding bits inside the final u64 word, must stay false.
            let word_end = bs.words.len() * 64;
            for i in [
                len,
                len + 1,
                word_end.saturating_sub(1),
                word_end,
                usize::MAX,
            ] {
                if i >= len {
                    assert!(!bs.get(i), "len={len} get({i})");
                    assert!(!bs.insert(i), "len={len} insert({i})");
                    assert!(!bs.get(i), "len={len} get after insert({i})");
                }
            }

            // Boundary indices inside `0..len` toggle from unset -> set once without disturbing neighbors.
            let mut probes = vec![0, 1, 62, 63, 64, 65, 126, 127, 128, len - 1];
            probes.retain(|&i| i < len);
            probes.sort_unstable();
            probes.dedup();
            for &i in &probes {
                assert!(!bs.get(i), "len={len} initial get({i})");
                assert!(bs.insert(i), "len={len} first insert({i})");
                assert!(bs.get(i), "len={len} post-insert get({i})");
                assert!(!bs.insert(i), "len={len} second insert({i})");
            }
            for i in 0..len {
                assert_eq!(bs.get(i), probes.contains(&i), "len={len} check({i})");
            }
        }
    }

    #[test]
    fn measure_empty_lazy_builtins_allocates_zero_own_bytes() {
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .unwrap();
        session
            .enter(|ctx| {
                let v = ctx
                    .eval_module(
                        r#"
                        const kept = [];
                        const dup = "shared_text";
                        for (let i = 0; i < 140; i++) {
                            let count = i;
                            kept.push({ i, s: (i & 1) === 0 ? dup : "u" + i, inc: () => ++count });
                        }
                        return kept;
                        "#,
                        "init.js",
                    )
                    .unwrap();
                ctx.set_global("__kept", v).unwrap();
                let vm = ctx.vm();
                assert!(vm.lazy_builtins.is_empty());
                let own = lazy_builtin_bitset(vm, vm.snapshot_base.heap);
                assert_eq!(own.len, 0);
                assert_eq!(own.words.capacity(), 0);
                let baseline = measure(vm);
                assert!(baseline > 140 * OBJECT_BYTES);

                // Out-of-range lazy built-in IDs (below base or >= heap.len()) stay ignored and allocate nothing.
                let base = vm.snapshot_base.heap;
                let vm_mut = ctx.vm_mut();
                vm_mut.lazy_builtins.push(0);
                if base > 0 {
                    vm_mut.lazy_builtins.push((base - 1) as Id);
                }
                vm_mut.lazy_builtins.push(vm_mut.heap.len() as Id);
                vm_mut.lazy_builtins.push(Id::MAX);
                let own_oob = lazy_builtin_bitset(vm_mut, base);
                assert_eq!(own_oob.len, 0);
                assert_eq!(own_oob.words.capacity(), 0);
                assert_eq!(measure(vm_mut), baseline);
            })
            .unwrap();
    }

    #[test]
    fn measure_populated_lazy_builtins_and_weak_ephemerons() {
        let rt = Runtime::make();
        // Early lazy built-ins stay compact even when many user objects follow them.
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .unwrap();
        session
            .enter(|ctx| {
                let api = ctx
                    .eval_module(
                        r#"
                        const wm = new WeakMap();
                        const ws = new WeakSet();
                        const k1 = { tag: 1 };
                        const k2 = { tag: 2 };
                        const payload = { s: "ephemeron_value" };
                        const big = BigInt("0x100000000000000000000000000000000"); // 129 bits -> counted
                        const small = BigInt(42);
                        // Chained ephemeron (k1 -> k2 -> payload) plus unreachable dead entries.
                        wm.set(k2, payload);
                        wm.set(k1, k2);
                        wm.set({ dead: 1 }, { drop: "dead_payload_text" });
                        ws.add(k1);
                        ws.add({ dead: 2 });
                        const filler = [];
                        for (let i = 0; i < 400; i++) filler.push({ i });
                        let alive = k1;
                        return {
                            keep() { return [wm, ws, alive, big, small, filler.length]; },
                            dropKey() { alive = null; },
                        };
                        "#,
                        "weak.js",
                    )
                    .unwrap();
                ctx.set_global("__api", api).unwrap();
                let vm = ctx.vm();
                let base = vm.snapshot_base.heap;
                assert!(!vm.lazy_builtins.is_empty());
                let own = lazy_builtin_bitset(vm, base);
                let heap_above_base = vm.heap.len().saturating_sub(base);
                assert!(
                    own.len < heap_above_base,
                    "expected compact own bitset ({} < {})",
                    own.len,
                    heap_above_base
                );
            })
            .unwrap();

        let with_key = session.heap_bytes() as u64;
        // Dropping `k1` makes `k1`, `k2`, `payload`, `"ephemeron_value"`, two WeakMap entries, and one WeakSet entry unreachable.
        session
            .enter(|ctx| {
                let api = ctx.get_global("__api").unwrap();
                let drop_key = ctx.get(api, "dropKey").unwrap();
                ctx.call(drop_key, api, &[]).unwrap();
            })
            .unwrap();
        let without_key = session.heap_bytes() as u64;
        // eval_module keys above snapshot_base.atoms count once while live ("tag" shared by k1/k2, "s" on payload).
        let expected_delta = 3 * (OBJECT_BYTES + PROPERTY_BYTES)
            + (STRING_BYTES + 2 * "ephemeron_value".len() as u64)
            + (STRING_BYTES + 2 * "tag".len() as u64)
            + (STRING_BYTES + 2 * "s".len() as u64)
            + 3 * ENTRY_BYTES;
        assert_eq!(with_key - without_key, expected_delta);

        // Late lazy built-in loaded after user objects counts 0 itself and preserves user accounting.
        let mut live = rt
            .live_session("undefined;", &ProgramOptions::new())
            .unwrap();
        live.enter(|ctx| {
            let v = ctx
                .eval_module(
                    "const a = []; for (let i = 0; i < 150; i++) a.push({ i }); return a;",
                    "init.js",
                )
                .unwrap();
            ctx.set_global("__a", v).unwrap();
        })
        .unwrap();
        let before_date = live.heap_bytes();
        live.enter(|ctx| {
            let _ = ctx
                .eval_module("return new Date(0).getTime();", "date.js")
                .unwrap();
            assert!(!ctx.vm().lazy_builtins.is_empty());
        })
        .unwrap();
        let after_date = live.heap_bytes();
        assert_eq!(after_date, before_date);
    }
}
