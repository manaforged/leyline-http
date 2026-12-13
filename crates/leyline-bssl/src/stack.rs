use crate::ffi;
use foreign_types::{ForeignType, ForeignTypeRef, Opaque};
use libc::size_t;
use std::borrow::Borrow;
use std::convert::AsRef;
use std::fmt;
use std::iter;
use std::marker::PhantomData;
use std::mem;
use std::ops::{Deref, DerefMut, Index, IndexMut, Range};

use crate::error::ErrorStack;
use crate::{cvt_0, cvt_p};

use crate::ffi::{
    sk_free as OPENSSL_sk_free, sk_new_null as OPENSSL_sk_new_null, sk_num as OPENSSL_sk_num,
    sk_pop as OPENSSL_sk_pop, sk_push as OPENSSL_sk_push, sk_value as OPENSSL_sk_value,
    _STACK as OPENSSL_STACK,
};

const INDEX_OUT_OF_BOUNDS: &str = "index out of bounds";

pub trait Stackable: ForeignType {
    type StackType;
}

pub struct Stack<T: Stackable>(*mut T::StackType);

// SAFETY: the stack owns its `T` elements, so sending it sends them, which `T: Send` permits.
unsafe impl<T: Stackable + Send> Send for Stack<T> {}
// SAFETY: shared access only reads the stack and hands out `&T::Ref`, which `T: Sync` permits.
unsafe impl<T: Stackable + Sync> Sync for Stack<T> {}

impl<T> fmt::Debug for Stack<T>
where
    T: Stackable,
    T::Ref: fmt::Debug,
{
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        fmt.debug_list().entries(self).finish()
    }
}
impl<T: Stackable> Drop for Stack<T> {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the live stack this value owns; popping drops every element, then the
        // empty stack is freed exactly once.
        unsafe {
            while self.pop().is_some() {}
            OPENSSL_sk_free(self.0.cast());
        }
    }
}

impl<T: Stackable> Stack<T> {
    pub fn new() -> Result<Stack<T>, ErrorStack> {
        // SAFETY: `sk_new_null` returns a new owned empty stack or null, which `cvt_p` rejects; every
        // typed STACK_OF shares the untyped `_STACK` layout.
        unsafe {
            ffi::init();
            let ptr = cvt_p(OPENSSL_sk_new_null())?;
            Ok(Stack(ptr.cast()))
        }
    }
}

impl<T: Stackable> iter::IntoIterator for Stack<T> {
    type IntoIter = IntoIter<T>;
    type Item = T;

    fn into_iter(self) -> IntoIter<T> {
        let it = IntoIter {
            stack: self.0,
            idxs: 0..self.len(),
        };
        mem::forget(self);
        it
    }
}

impl<T: Stackable> AsRef<StackRef<T>> for Stack<T> {
    fn as_ref(&self) -> &StackRef<T> {
        self
    }
}

impl<T: Stackable> Borrow<StackRef<T>> for Stack<T> {
    fn borrow(&self) -> &StackRef<T> {
        self
    }
}

// SAFETY: `Stack<T>` wraps an owned `T::StackType` pointer, `from_ptr` rejects null, and
// `StackRef<T>` is the matching borrowed type.
unsafe impl<T: Stackable> ForeignType for Stack<T> {
    type CType = T::StackType;
    type Ref = StackRef<T>;

    #[inline]
    unsafe fn from_ptr(ptr: *mut T::StackType) -> Stack<T> {
        assert!(
            !ptr.is_null(),
            "Must not instantiate a Stack from a null-ptr - use Stack::new() in \
             that case"
        );
        Stack(ptr)
    }

    #[inline]
    fn as_ptr(&self) -> *mut T::StackType {
        self.0
    }
}

impl<T: Stackable> Deref for Stack<T> {
    type Target = StackRef<T>;

    fn deref(&self) -> &StackRef<T> {
        // SAFETY: `self.0` is a live stack owned by `self`, and the returned reference borrows `self`.
        unsafe { StackRef::from_ptr(self.0) }
    }
}

impl<T: Stackable> DerefMut for Stack<T> {
    fn deref_mut(&mut self) -> &mut StackRef<T> {
        // SAFETY: `self.0` is a live stack owned by `self`, and `&mut self` makes the returned
        // reference exclusive.
        unsafe { StackRef::from_ptr_mut(self.0) }
    }
}

pub struct IntoIter<T: Stackable> {
    stack: *mut T::StackType,
    idxs: Range<size_t>,
}

impl<T: Stackable> Drop for IntoIter<T> {
    fn drop(&mut self) {
        // SAFETY: `into_iter` forgot the owning `Stack`, so this iterator owns the stack; draining it
        // takes every remaining element, so `sk_free` frees only the array.
        unsafe {
            for _ in &mut *self {}
            OPENSSL_sk_free(self.stack.cast());
        }
    }
}

impl<T: Stackable> Iterator for IntoIter<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        // SAFETY: `idxs` yields each index below the original length once, so each element is a live
        // `T::CType` taken into ownership exactly once.
        unsafe {
            self.idxs
                .next()
                .map(|i| T::from_ptr(OPENSSL_sk_value(self.stack.cast(), i).cast()))
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.idxs.size_hint()
    }
}

impl<T: Stackable> DoubleEndedIterator for IntoIter<T> {
    fn next_back(&mut self) -> Option<T> {
        // SAFETY: `idxs` yields each index below the original length once, so each element is a live
        // `T::CType` taken into ownership exactly once.
        unsafe {
            self.idxs
                .next_back()
                .map(|i| T::from_ptr(OPENSSL_sk_value(self.stack.cast(), i).cast()))
        }
    }
}

impl<T: Stackable> ExactSizeIterator for IntoIter<T> {}

pub struct StackRef<T: Stackable>(Opaque, PhantomData<T>);

// SAFETY: the stack owns its `T` elements, so sending access to it sends them, which `T: Send` permits.
unsafe impl<T: Stackable + Send> Send for StackRef<T> {}
// SAFETY: shared access only reads the stack and hands out `&T::Ref`, which `T: Sync` permits.
unsafe impl<T: Stackable + Sync> Sync for StackRef<T> {}

// SAFETY: `StackRef<T>` is a zero-sized opaque type used only behind references to a live
// `T::StackType`.
unsafe impl<T: Stackable> ForeignTypeRef for StackRef<T> {
    type CType = T::StackType;
}

impl<T: Stackable> StackRef<T> {
    fn as_stack(&self) -> *mut OPENSSL_STACK {
        self.as_ptr().cast()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        // SAFETY: `self.as_stack()` is a live stack for the borrow of `self`.
        unsafe { OPENSSL_sk_num(self.as_stack()) }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn iter(&self) -> Iter<'_, T> {
        Iter {
            stack: self,
            idxs: 0..self.len(),
        }
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, T> {
        IterMut {
            idxs: 0..self.len(),
            stack: self,
        }
    }

    #[must_use]
    pub fn get(&self, idx: usize) -> Option<&T::Ref> {
        // SAFETY: `idx` is checked against the length, so `_get` returns a live `T::CType` element
        // borrowed for the lifetime of `&self`.
        unsafe {
            if idx >= self.len() {
                return None;
            }

            Some(T::Ref::from_ptr(self._get(idx)))
        }
    }

    pub fn get_mut(&mut self, idx: usize) -> Option<&mut T::Ref> {
        // SAFETY: `idx` is checked against the length, so `_get` returns a live `T::CType` element,
        // exclusively borrowed through `&mut self`.
        unsafe {
            if idx >= self.len() {
                return None;
            }

            Some(T::Ref::from_ptr_mut(self._get(idx)))
        }
    }

    pub fn push(&mut self, data: T) -> Result<(), ErrorStack> {
        // SAFETY: `data` is a live owned element of the stack's type; on success the stack owns it and
        // `mem::forget` prevents a double free.
        unsafe {
            cvt_0(OPENSSL_sk_push(self.as_stack(), data.as_ptr().cast()))?;
            mem::forget(data);
            Ok(())
        }
    }

    pub fn pop(&mut self) -> Option<T> {
        // SAFETY: `sk_pop` removes the last element and hands its ownership to the caller; null means
        // the stack is empty.
        unsafe {
            let ptr = OPENSSL_sk_pop(self.as_stack());
            if ptr.is_null() {
                None
            } else {
                Some(T::from_ptr(ptr.cast()))
            }
        }
    }

    unsafe fn _get(&self, idx: usize) -> *mut T::CType {
        // SAFETY: the caller guarantees `idx < self.len()`, and a `T::StackType` stack holds only
        // `T::CType` elements.
        unsafe { OPENSSL_sk_value(self.as_stack(), idx).cast() }
    }
}

/// # Panics
/// Panics if `index` is out of bounds, like slice indexing.
impl<T: Stackable> Index<usize> for StackRef<T> {
    type Output = T::Ref;

    fn index(&self, index: usize) -> &T::Ref {
        self.get(index).expect(INDEX_OUT_OF_BOUNDS)
    }
}

/// # Panics
/// Panics if `index` is out of bounds, like slice indexing.
impl<T: Stackable> IndexMut<usize> for StackRef<T> {
    fn index_mut(&mut self, index: usize) -> &mut T::Ref {
        self.get_mut(index).expect(INDEX_OUT_OF_BOUNDS)
    }
}

impl<'a, T: Stackable> iter::IntoIterator for &'a StackRef<T> {
    type Item = &'a T::Ref;
    type IntoIter = Iter<'a, T>;

    fn into_iter(self) -> Iter<'a, T> {
        self.iter()
    }
}

impl<'a, T: Stackable> iter::IntoIterator for &'a mut StackRef<T> {
    type Item = &'a mut T::Ref;
    type IntoIter = IterMut<'a, T>;

    fn into_iter(self) -> IterMut<'a, T> {
        self.iter_mut()
    }
}

impl<'a, T: Stackable> iter::IntoIterator for &'a Stack<T> {
    type Item = &'a T::Ref;
    type IntoIter = Iter<'a, T>;

    fn into_iter(self) -> Iter<'a, T> {
        self.iter()
    }
}

impl<'a, T: Stackable> iter::IntoIterator for &'a mut Stack<T> {
    type Item = &'a mut T::Ref;
    type IntoIter = IterMut<'a, T>;

    fn into_iter(self) -> IterMut<'a, T> {
        self.iter_mut()
    }
}

pub struct Iter<'a, T: Stackable>
where
    T: 'a,
{
    stack: &'a StackRef<T>,
    idxs: Range<size_t>,
}

impl<'a, T: Stackable> Iterator for Iter<'a, T> {
    type Item = &'a T::Ref;

    fn next(&mut self) -> Option<&'a T::Ref> {
        // SAFETY: `idxs` stays below the length read at creation and `self.stack` is shared-borrowed
        // for `'a`, so each element is a live `T::CType` for `'a`.
        unsafe {
            self.idxs
                .next()
                .map(|i| T::Ref::from_ptr(OPENSSL_sk_value(self.stack.as_stack(), i).cast()))
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.idxs.size_hint()
    }
}

impl<'a, T: Stackable> DoubleEndedIterator for Iter<'a, T> {
    fn next_back(&mut self) -> Option<&'a T::Ref> {
        // SAFETY: `idxs` stays below the length read at creation and `self.stack` is shared-borrowed
        // for `'a`, so each element is a live `T::CType` for `'a`.
        unsafe {
            self.idxs
                .next_back()
                .map(|i| T::Ref::from_ptr(OPENSSL_sk_value(self.stack.as_stack(), i).cast()))
        }
    }
}

impl<T: Stackable> ExactSizeIterator for Iter<'_, T> {}

pub struct IterMut<'a, T: Stackable + 'a> {
    stack: &'a mut StackRef<T>,
    idxs: Range<size_t>,
}

impl<'a, T: Stackable> Iterator for IterMut<'a, T> {
    type Item = &'a mut T::Ref;

    fn next(&mut self) -> Option<&'a mut T::Ref> {
        // SAFETY: `idxs` yields each in-bounds index once and `self.stack` is exclusively borrowed for
        // `'a`, so the mutable element references never alias.
        unsafe {
            self.idxs
                .next()
                .map(|i| T::Ref::from_ptr_mut(OPENSSL_sk_value(self.stack.as_stack(), i).cast()))
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.idxs.size_hint()
    }
}

impl<'a, T: Stackable> DoubleEndedIterator for IterMut<'a, T> {
    fn next_back(&mut self) -> Option<&'a mut T::Ref> {
        // SAFETY: `idxs` yields each in-bounds index once and `self.stack` is exclusively borrowed for
        // `'a`, so the mutable element references never alias.
        unsafe {
            self.idxs
                .next_back()
                .map(|i| T::Ref::from_ptr_mut(OPENSSL_sk_value(self.stack.as_stack(), i).cast()))
        }
    }
}

impl<T: Stackable> ExactSizeIterator for IterMut<'_, T> {}
