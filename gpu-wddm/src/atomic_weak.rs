use core::{
    ptr::{
        null,
        null_mut,
    },
    mem::ManuallyDrop,
    sync::atomic::{
        AtomicPtr,
        Ordering,
    },
    ops::Deref,
};

use alloc::sync::Weak;

pub struct AtomicWeak<T> {
    ptr: AtomicPtr<T>,
}

impl<T> AtomicWeak<T> {
    pub const fn none() -> Self {
        Self {
            ptr: AtomicPtr::new(null_mut()),
        }
    }

    pub fn new(weak: Option<Weak<T>>) -> Self {
        let raw = weak.map(Weak::into_raw).unwrap_or(null()) as *mut _;

        Self {
            ptr: AtomicPtr::new(raw),
        }
    }

    pub fn load(&self, order: Ordering) -> Option<Weak<T>> {
        let raw = self.ptr.load(order);
        if raw.is_null() {
            return None;
        }

        let weak = ManuallyDrop::new(unsafe { Weak::from_raw(raw as *const _) });
        Some(weak.deref().clone())
    }

    pub fn store(&self, new: Option<Weak<T>>, order: Ordering) {
        drop(self.swap(new, order));
    }

    pub fn swap(&self, new: Option<Weak<T>>, order: Ordering) -> Option<Weak<T>> {
        let new_raw = new.map(Weak::into_raw).unwrap_or(null()) as *mut _;

        let old_raw = self.ptr.swap(new_raw, order);
        if old_raw.is_null() {
            None
        } else {
            Some(unsafe { Weak::from_raw(old_raw as *const _) })
        }
    }
}

impl<T> Drop for AtomicWeak<T> {
    fn drop(&mut self) {
        let raw = *self.ptr.get_mut();
        if !raw.is_null() {
            unsafe { drop(Weak::from_raw(raw as *const _)) };
        }
    }
}
