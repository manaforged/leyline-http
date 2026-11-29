#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::ops::{Deref, DerefMut};
use std::thread::LocalKey;

const SLAB_CAP: usize = 16;

pub(crate) struct SlabPool<T> {
    slots: [Option<Box<Option<T>>>; SLAB_CAP],
    len: usize,
}

impl<T> SlabPool<T> {
    pub(crate) const fn new() -> Self {
        Self {
            slots: [const { None }; SLAB_CAP],
            len: 0,
        }
    }

    fn pop(&mut self) -> Option<Box<Option<T>>> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        self.slots[self.len].take()
    }

    fn push(&mut self, slot: Box<Option<T>>) {
        if self.len < SLAB_CAP {
            self.slots[self.len] = Some(slot);
            self.len += 1;
        }
    }
}

pub(crate) trait SlabItem: Sized + 'static {
    fn slab() -> &'static LocalKey<RefCell<SlabPool<Self>>>;
}

pub(crate) struct SlabBox<T: SlabItem>(Option<Box<Option<T>>>);

impl<T: SlabItem> SlabBox<T> {
    pub(crate) fn new(value: T) -> Self {
        let slot = T::slab()
            .try_with(|pool| pool.borrow_mut().pop())
            .ok()
            .flatten();
        match slot {
            Some(mut b) => {
                *b = Some(value);
                Self(Some(b))
            }
            None => Self(Some(Box::new(Some(value)))),
        }
    }

    pub(crate) fn into_inner(mut self) -> T {
        let mut b = self
            .0
            .take()
            .expect("invariant: SlabBox holds a slot until dropped");
        let value = b
            .take()
            .expect("invariant: SlabBox slot is occupied until dropped");
        recycle(b);
        value
    }
}

fn recycle<T: SlabItem>(b: Box<Option<T>>) {
    if T::slab()
        .try_with(|pool| {
            if let Ok(mut pool) = pool.try_borrow_mut() {
                pool.push(b);
            }
        })
        .is_err()
    {}
}

impl<T: SlabItem> Deref for SlabBox<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0
            .as_deref()
            .and_then(Option::as_ref)
            .expect("invariant: SlabBox slot is occupied")
    }
}

impl<T: SlabItem> DerefMut for SlabBox<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0
            .as_deref_mut()
            .and_then(Option::as_mut)
            .expect("invariant: SlabBox slot is occupied")
    }
}

impl<T: SlabItem + Clone> Clone for SlabBox<T> {
    fn clone(&self) -> Self {
        Self::new((**self).clone())
    }
}

impl<T: SlabItem> Drop for SlabBox<T> {
    fn drop(&mut self) {
        if let Some(mut b) = self.0.take() {
            *b = None;
            recycle(b);
        }
    }
}
