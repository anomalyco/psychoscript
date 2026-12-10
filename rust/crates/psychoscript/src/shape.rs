//! Hidden-class (`Shape`) table for compact, O(1)-indexed JS object properties.
//!
//! Each `Shape` describes an immutable insertion-ordered sequence of `(Atom, flags)` slots for plain
//! data properties (`flags & (ACCESSOR | PENDING_STACK) == 0`). Objects sharing the same shape
//! store only `8 B` [`Slot`](crate::value::Slot) values in `Props::Shaped*` while sharing key/flag
//! metadata and any hash index once in `Vm::shapes`.
//!
//! Transitions and total shape count are strictly bounded so polymorphic or dynamic-key dictionary
//! workloads fall back cleanly to `Props::Dict` with bounded `ShapeTable` memory.

use rustc_hash::FxHashMap;

use crate::object::{ACCESSOR, Atom, DEFAULT_FLAGS, PENDING_STACK};

/// Maximum number of properties stored in a single hidden class before falling back to `Dict`.
/// Fits in 8 bits for packed `(ShapeId, slot_idx)` inline-cache entries.
pub const MAX_SHAPE_LEN: usize = 64;

/// Maximum number of non-empty shapes allocated per VM before falling back to `Dict`.
/// Fits comfortably in the 23-bit shape field of packed `AtomicU32` inline-cache entries.
pub const MAX_SHAPES: usize = 4096;

/// Maximum outgoing transition edges on a non-root shape before falling back to `Dict`.
pub const MAX_TRANSITIONS: usize = 32;

/// Maximum outgoing transition edges from the empty root shape (`ShapeId::EMPTY`) before falling
/// back to `Dict`. Higher than `MAX_TRANSITIONS` so programs with many distinct object-literal
/// shapes all get shapes, while dynamic first-key loops remain strictly bounded.
pub const MAX_ROOT_TRANSITIONS: usize = 512;

/// Slot count above which a shape builds an `FxHashMap<Atom, u16>` shared by all instances.
const SHAPE_INDEX_THRESHOLD: usize = 12;

/// Opaque identifier of a hidden class in a VM's [`ShapeTable`].
/// `ShapeId(0)` is always the empty root shape (`len == 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ShapeId(pub u32);

impl ShapeId {
    pub const EMPTY: ShapeId = ShapeId(0);

    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// One immutable hidden-class descriptor inside a [`ShapeTable`].
pub struct Shape {
    /// Ordered `(key, flags)` metadata for every slot `0..slots.len()`.
    pub slots: Box<[(Atom, u8)]>,
    /// Hash lookup index built once `slots.len() > SHAPE_INDEX_THRESHOLD`, shared across all
    /// instances of this shape.
    pub index: Option<Box<FxHashMap<Atom, u16>>>,
    /// Outgoing transition edges `(added_key, added_flags, child_shape)` (capped at
    /// [`MAX_TRANSITIONS`]).
    pub transitions: Vec<(Atom, u8, ShapeId)>,
}

impl Shape {
    #[inline]
    pub fn find(&self, key: Atom) -> Option<usize> {
        if let Some(idx) = &self.index {
            return idx.get(&key).map(|&i| i as usize);
        }
        self.slots.iter().position(|&(k, _)| k == key)
    }
}

/// Per-VM hidden-class table.
///
/// `ShapeId::EMPTY` (`0`) is implicit so a fresh VM allocates zero shape heap bytes until a
/// shaped object is created. Non-empty shape `ShapeId(k)` (`k >= 1`) lives at `shapes[k - 1]`.
#[derive(Default)]
pub struct ShapeTable {
    shapes: Vec<Shape>,
    root_transitions: FxHashMap<(Atom, u8), ShapeId>,
    /// Cached `ShapeId` for `{ value, done }` iterator results (`Vm::iter_result`).
    iter_result: Option<ShapeId>,
}

impl ShapeTable {
    /// Number of non-empty shapes currently allocated.
    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.shapes.len()
    }

    /// Descriptor for a non-empty `ShapeId` (`id.0 != 0`).
    #[inline(always)]
    pub fn get(&self, id: ShapeId) -> &Shape {
        &self.shapes[id.0 as usize - 1]
    }

    /// Number of property slots described by `id` (`0` for `ShapeId::EMPTY`).
    #[inline(always)]
    pub fn len_of(&self, id: ShapeId) -> usize {
        if id.0 == 0 {
            0
        } else {
            self.shapes[id.0 as usize - 1].slots.len()
        }
    }

    /// Ordered `(key, flags)` metadata slice for `id` (empty for `ShapeId::EMPTY`).
    #[inline(always)]
    pub fn slots(&self, id: ShapeId) -> &[(Atom, u8)] {
        if id.0 == 0 {
            &[]
        } else {
            &self.shapes[id.0 as usize - 1].slots
        }
    }

    /// Slot index of `key` in `id`, if present.
    #[inline]
    pub fn find(&self, id: ShapeId, key: Atom) -> Option<usize> {
        if id.0 == 0 {
            None
        } else {
            self.shapes[id.0 as usize - 1].find(key)
        }
    }

    /// `(key, flags)` metadata for slot `idx` of `id`, if in bounds.
    #[inline(always)]
    pub fn slot(&self, id: ShapeId, idx: usize) -> Option<(Atom, u8)> {
        if id.0 == 0 {
            None
        } else {
            self.shapes[id.0 as usize - 1].slots.get(idx).copied()
        }
    }

    /// Transitions from `from` by appending a new plain data property `(key, flags)`.
    /// Returns `None` if `flags` has `ACCESSOR`/`PENDING_STACK` or if any shape-table cap is hit.
    pub fn transition(&mut self, from: ShapeId, key: Atom, flags: u8) -> Option<ShapeId> {
        if flags & (ACCESSOR | PENDING_STACK) != 0 {
            return None;
        }
        if from.0 == 0 {
            if let Some(&child) = self.root_transitions.get(&(key, flags)) {
                return Some(child);
            }
            if self.shapes.len() >= MAX_SHAPES
                || self.root_transitions.len() >= MAX_ROOT_TRANSITIONS
            {
                return None;
            }
            let new_id = ShapeId((self.shapes.len() + 1) as u32);
            self.shapes.push(Shape {
                slots: Box::new([(key, flags)]),
                index: None,
                transitions: Vec::new(),
            });
            self.root_transitions.insert((key, flags), new_id);
            return Some(new_id);
        }

        let parent_idx = from.0 as usize - 1;
        {
            let parent = &self.shapes[parent_idx];
            for &(tk, tf, child) in &parent.transitions {
                if tk == key && tf == flags {
                    return Some(child);
                }
            }
            if parent.slots.len() >= MAX_SHAPE_LEN
                || parent.transitions.len() >= MAX_TRANSITIONS
                || self.shapes.len() >= MAX_SHAPES
            {
                return None;
            }
        }

        let mut slots = Vec::with_capacity(self.shapes[parent_idx].slots.len() + 1);
        slots.extend_from_slice(&self.shapes[parent_idx].slots);
        slots.push((key, flags));
        let index = if slots.len() > SHAPE_INDEX_THRESHOLD {
            let map: FxHashMap<Atom, u16> = slots
                .iter()
                .enumerate()
                .map(|(i, &(k, _))| (k, i as u16))
                .collect();
            Some(Box::new(map))
        } else {
            None
        };
        let new_id = ShapeId((self.shapes.len() + 1) as u32);
        self.shapes.push(Shape {
            slots: slots.into_boxed_slice(),
            index,
            transitions: Vec::new(),
        });
        self.shapes[parent_idx]
            .transitions
            .push((key, flags, new_id));
        Some(new_id)
    }

    /// Cached 2-slot shape for `{ value, done }` iterator result objects.
    #[inline]
    pub fn iter_result_shape(&mut self, value_key: Atom, done_key: Atom) -> Option<ShapeId> {
        if let Some(id) = self.iter_result {
            return Some(id);
        }
        let s1 = self.transition(ShapeId::EMPTY, value_key, DEFAULT_FLAGS)?;
        let s2 = self.transition(s1, done_key, DEFAULT_FLAGS)?;
        self.iter_result = Some(s2);
        Some(s2)
    }

    /// Approximate heap bytes backing this shape table (for `mem_stats`).
    pub(crate) fn heap_bytes(&self) -> usize {
        let mut bytes = crate::mem_stats::vec_bytes(&self.shapes).saturating_add(
            crate::mem_stats::hash_table_bytes::<((Atom, u8), ShapeId)>(
                self.root_transitions.capacity(),
            ),
        );
        for s in &self.shapes {
            bytes = bytes
                .saturating_add(
                    s.slots
                        .len()
                        .saturating_mul(std::mem::size_of::<(Atom, u8)>()),
                )
                .saturating_add(crate::mem_stats::vec_bytes(&s.transitions));
            if let Some(idx) = &s.index {
                bytes = bytes
                    .saturating_add(std::mem::size_of::<FxHashMap<Atom, u16>>())
                    .saturating_add(crate::mem_stats::hash_table_bytes::<(Atom, u16)>(
                        idx.capacity(),
                    ));
            }
        }
        bytes
    }
}
