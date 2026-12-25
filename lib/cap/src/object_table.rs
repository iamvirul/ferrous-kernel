//! [`ObjectTable`]: kernel objects that capabilities can name
//! (ADR-0005 §1, ADR-0006 §5).

use crate::{CapError, ObjectId};

/// Generation of a slot retired after its generation wrapped.
const RETIRED_GENERATION: u32 = 0;
/// Generation every slot starts at.
const FIRST_GENERATION: u32 = 1;

/// Every slot of an [`ObjectTable`] is in use (or retired).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectTableFull;

#[derive(Debug)]
struct ObjectSlot<T> {
    generation: u32,
    object: Option<T>,
}

/// A fixed table of up to `N` kernel objects of one kind.
///
/// # Invariants
///
/// - Removing an object bumps its slot's generation, so an [`ObjectId`]
///   held by a capability never reaches a later object in the same slot: it
///   is [`CapError::ObjectGone`].
/// - A slot whose generation would wrap is retired and never used again.
#[derive(Debug)]
pub struct ObjectTable<T, const N: usize> {
    slots: [ObjectSlot<T>; N],
}

impl<T> ObjectSlot<T> {
    fn is_free(&self) -> bool {
        self.object.is_none() && self.generation != RETIRED_GENERATION
    }
}

impl<T, const N: usize> ObjectTable<T, N> {
    /// An empty table. `const` so it can initialise a `static`.
    pub const fn new() -> Self {
        const { assert!(N > 0 && N <= u32::MAX as usize) };
        Self {
            slots: [const {
                ObjectSlot {
                    generation: FIRST_GENERATION,
                    object: None,
                }
            }; N],
        }
    }

    /// Store `object` in the lowest free slot. O(N).
    ///
    /// # Errors
    ///
    /// [`ObjectTableFull`] if no slot is free; `object` is dropped.
    pub fn insert(&mut self, object: T) -> Result<ObjectId, ObjectTableFull> {
        let (index, slot) = self
            .slots
            .iter_mut()
            .enumerate()
            .find(|(_, s)| s.is_free())
            .ok_or(ObjectTableFull)?;
        slot.object = Some(object);
        // `index < N <= u32::MAX` (asserted in `new`).
        Ok(ObjectId::new(index as u32, slot.generation))
    }

    /// The object `id` names.
    ///
    /// # Errors
    ///
    /// [`CapError::ObjectGone`] if it was removed.
    pub fn get(&self, id: ObjectId) -> Result<&T, CapError> {
        self.slots
            .get(id.index() as usize)
            .filter(|s| s.generation == id.generation())
            .and_then(|s| s.object.as_ref())
            .ok_or(CapError::ObjectGone)
    }

    /// The object `id` names, mutably.
    ///
    /// # Errors
    ///
    /// [`CapError::ObjectGone`] if it was removed.
    pub fn get_mut(&mut self, id: ObjectId) -> Result<&mut T, CapError> {
        self.slots
            .get_mut(id.index() as usize)
            .filter(|s| s.generation == id.generation())
            .and_then(|s| s.object.as_mut())
            .ok_or(CapError::ObjectGone)
    }

    /// Remove and return the object `id` names. Every copy of `id` is stale
    /// from here on.
    ///
    /// # Errors
    ///
    /// [`CapError::ObjectGone`] if it was already removed.
    pub fn remove(&mut self, id: ObjectId) -> Result<T, CapError> {
        let slot = self
            .slots
            .get_mut(id.index() as usize)
            .filter(|s| s.generation == id.generation())
            .ok_or(CapError::ObjectGone)?;
        let object = slot.object.take().ok_or(CapError::ObjectGone)?;
        // Wrapping to 0 retires the slot.
        slot.generation = slot.generation.wrapping_add(1);
        Ok(object)
    }

    /// Every object with its id, in slot order.
    pub fn iter(&self) -> impl Iterator<Item = (ObjectId, &T)> + '_ {
        self.slots.iter().enumerate().filter_map(|(index, s)| {
            let object = s.object.as_ref()?;
            Some((ObjectId::new(index as u32, s.generation), object))
        })
    }

    /// Whether [`insert`](Self::insert) would fail. Not the same as `len()`
    /// being `N`: a retired slot holds nothing and is not free either.
    pub fn is_full(&self) -> bool {
        !self.slots.iter().any(ObjectSlot::is_free)
    }

    /// Number of objects in the table. O(N).
    pub fn len(&self) -> usize {
        self.iter().count()
    }

    /// `true` if the table holds no object.
    pub fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }
}

impl<T, const N: usize> Default for ObjectTable<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{ObjectTable, ObjectTableFull, RETIRED_GENERATION};
    use crate::{CapError, ObjectId};

    #[test]
    fn insert_then_get_and_remove() {
        let mut t = ObjectTable::<&str, 4>::new();
        assert!(t.is_empty());
        let id = t.insert("a").unwrap();
        assert_eq!((id.index(), id.generation()), (0, 1));
        assert_eq!(t.get(id), Ok(&"a"));
        *t.get_mut(id).unwrap() = "b";
        assert_eq!(t.len(), 1);
        assert_eq!(t.remove(id), Ok("b"));
        assert!(t.is_empty());
    }

    #[test]
    fn removed_id_is_gone_even_after_its_slot_is_reused() {
        let mut t = ObjectTable::<u8, 4>::new();
        let old = t.insert(1).unwrap();
        t.remove(old).unwrap();
        assert_eq!(t.get(old), Err(CapError::ObjectGone), "slot is empty");
        let new = t.insert(2).unwrap();
        assert_eq!(new.index(), old.index(), "lowest free slot is reused");
        assert_eq!(t.get(old), Err(CapError::ObjectGone));
        assert_eq!(t.get_mut(old), Err(CapError::ObjectGone));
        assert_eq!(t.remove(old), Err(CapError::ObjectGone));
        assert_eq!(t.get(new), Ok(&2), "the new object is untouched");
    }

    #[test]
    fn a_full_table_refuses_and_keeps_its_objects() {
        let mut t = ObjectTable::<u8, 2>::new();
        let a = t.insert(1).unwrap();
        let b = t.insert(2).unwrap();
        assert_eq!(t.insert(3), Err(ObjectTableFull));
        assert_eq!((t.get(a), t.get(b)), (Ok(&1), Ok(&2)));
        t.remove(a).unwrap();
        assert!(t.insert(3).is_ok());
    }

    #[test]
    fn is_full_when_insert_would_fail() {
        let mut t = ObjectTable::<u8, 2>::new();
        assert!(!t.is_full());
        t.slots[0].generation = RETIRED_GENERATION;
        assert!(!t.is_full());
        let id = t.insert(1).unwrap();
        assert!(t.is_full(), "one slot in use, one retired: len() is 1");
        assert_eq!(t.insert(2), Err(ObjectTableFull));
        t.remove(id).unwrap();
        assert!(!t.is_full());
    }

    #[test]
    fn generation_wrap_retires_the_slot() {
        let mut t = ObjectTable::<u8, 1>::new();
        t.slots[0].generation = u32::MAX;
        let last = t.insert(1).unwrap();
        t.remove(last).unwrap();
        assert_eq!(
            t.insert(2),
            Err(ObjectTableFull),
            "the only slot is retired"
        );
        assert_eq!(t.get(ObjectId::new(0, 0)), Err(CapError::ObjectGone));
    }

    #[test]
    fn unknown_ids_are_gone() {
        let mut t = ObjectTable::<u8, 2>::new();
        for id in [
            ObjectId::new(0, 1),
            ObjectId::new(2, 1),
            ObjectId::new(u32::MAX, 1),
        ] {
            assert_eq!(t.get(id), Err(CapError::ObjectGone));
            assert_eq!(t.remove(id), Err(CapError::ObjectGone));
        }
        assert!(t.insert(1).is_ok(), "a failed remove must not burn a slot");
    }

    #[test]
    fn iter_yields_usable_ids() {
        let mut t = ObjectTable::<u8, 4>::new();
        let a = t.insert(1).unwrap();
        let b = t.insert(2).unwrap();
        let c = t.insert(3).unwrap();
        t.remove(b).unwrap();
        let seen: std::vec::Vec<_> = t.iter().map(|(id, v)| (id, *v)).collect();
        assert_eq!(seen, [(a, 1), (c, 3)]);
    }
}
