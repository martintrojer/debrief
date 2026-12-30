//! Derived values that cannot go stale. [`Tracked`] restamps its value on
//! every mutable borrow; a cache keeps what it derived for as long as the
//! stamps it was derived from stand. A mutation site has nothing to
//! remember: there is no change without `&mut`, and `&mut` restamps.
//! (The tracked types have no interior mutability.)

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

/// One counter for every [`Tracked`]: a stamp names one content, even
/// across a value replaced whole.
fn next_stamp() -> u64 {
    static STAMP: AtomicU64 = AtomicU64::new(0);
    STAMP.fetch_add(1, Ordering::Relaxed)
}

/// A value and the stamp of its content.
#[derive(Debug)]
pub(super) struct Tracked<T> {
    value: T,
    stamp: u64,
}

impl<T> Tracked<T> {
    pub(super) fn new(value: T) -> Self {
        Tracked {
            value,
            stamp: next_stamp(),
        }
    }

    /// Unchanged while the value is.
    pub(super) fn stamp(this: &Self) -> u64 {
        this.stamp
    }
}

impl<T: Default> Default for Tracked<T> {
    fn default() -> Self {
        Tracked::new(T::default())
    }
}

impl<T> Deref for Tracked<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Tracked<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.stamp = next_stamp();
        &mut self.value
    }
}

/// The value derived from the content `K` names. A `Mutex`, not a
/// `RefCell`: its owners stay `Sync`.
#[derive(Debug)]
pub(super) struct Cached<K, V>(Mutex<Option<(K, V)>>);

impl<K, V> Default for Cached<K, V> {
    fn default() -> Self {
        Cached(Mutex::new(None))
    }
}

impl<K: PartialEq, V: Clone> Cached<K, V> {
    /// The value kept for `key`, else `make`'s.
    pub(super) fn get(&self, key: K, make: impl FnOnce() -> V) -> V {
        // A value is stored whole, so a poisoned lock still holds a good one.
        let slot = || self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((k, v)) = &*slot()
            && *k == key
        {
            return v.clone();
        }
        let v = make();
        *slot() = Some((key, v.clone()));
        v
    }
}

/// A [`Cached`] per ID; all are dropped when `K` changes.
#[derive(Debug)]
pub(super) struct CachedMap<K, V>(RefCell<(Option<K>, HashMap<String, V>)>);

impl<K, V> Default for CachedMap<K, V> {
    fn default() -> Self {
        CachedMap(RefCell::new((None, HashMap::new())))
    }
}

impl<K: PartialEq, V: Copy> CachedMap<K, V> {
    /// The value kept for `id` under `key`, else `make`'s.
    pub(super) fn get(&self, key: K, id: &str, make: impl FnOnce() -> V) -> V {
        {
            let (k, map) = &mut *self.0.borrow_mut();
            if k.as_ref() != Some(&key) {
                *k = Some(key);
                map.clear();
            } else if let Some(v) = map.get(id) {
                return *v;
            }
        }
        let v = make();
        self.0.borrow_mut().1.insert(id.to_string(), v);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mutable_borrow_restamps_and_a_read_does_not() {
        let mut t = Tracked::new(vec![1]);
        let first = Tracked::stamp(&t);
        assert_eq!((t.len(), Tracked::stamp(&t)), (1, first));
        t.push(2);
        let second = Tracked::stamp(&t);
        assert_ne!(second, first);
        t = Tracked::new(vec![1]);
        assert!(![first, second].contains(&Tracked::stamp(&t)), "replaced");
    }

    #[test]
    fn caches_recompute_only_when_the_key_changes() {
        let one = Cached::default();
        assert_eq!(one.get(1, || "a"), "a");
        assert_eq!(one.get(1, || "b"), "a");
        assert_eq!(one.get(2, || "b"), "b");
        let map = CachedMap::default();
        assert_eq!(map.get(1, "x", || 1), 1);
        assert_eq!(map.get(1, "y", || 2), 2);
        assert_eq!(map.get(1, "x", || 3), 1);
        assert_eq!(map.get(2, "x", || 3), 3);
        assert_eq!(map.get(2, "y", || 4), 4, "dropped with the key");
    }
}
