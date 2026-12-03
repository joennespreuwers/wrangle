//! Page-aligned buffers and a recycling pool.
//!
//! Uncached I/O (`O_DIRECT`, `FILE_FLAG_NO_BUFFERING`) needs buffers aligned to
//! the device sector size. 4 KiB covers every device we care about.

use crossbeam_channel::{Receiver, Sender};
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;

pub const ALIGN: usize = 4096;

/// A heap buffer aligned to [`ALIGN`], with a fill length.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    cap: usize,
    len: usize,
}

// SAFETY: AlignedBuf owns its allocation exclusively, like Vec<u8>.
unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    /// `cap` is rounded up to a multiple of [`ALIGN`].
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(ALIGN).div_ceil(ALIGN) * ALIGN;
        let layout = Layout::from_size_align(cap, ALIGN).expect("valid layout");
        // SAFETY: layout has non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(ptr).unwrap_or_else(|| std::alloc::handle_alloc_error(layout));
        AlignedBuf { ptr, cap, len: 0 }
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn set_len(&mut self, len: usize) {
        assert!(len <= self.cap);
        self.len = len;
    }

    /// The whole capacity, for filling.
    pub fn spare_mut(&mut self) -> &mut [u8] {
        // SAFETY: ptr is valid for cap bytes and initialised (alloc_zeroed).
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.cap) }
    }
}

impl Deref for AlignedBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: len <= cap, memory initialised.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: len <= cap, memory initialised.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.cap, ALIGN).expect("valid layout");
        // SAFETY: allocated with this layout in `new`.
        unsafe { dealloc(self.ptr.as_ptr(), layout) }
    }
}

/// A fixed set of buffers. Taking a buffer blocks until one is free, which is
/// what bounds memory use across the whole pipeline.
#[derive(Clone)]
pub struct BufPool {
    tx: Sender<AlignedBuf>,
    rx: Receiver<AlignedBuf>,
}

impl BufPool {
    pub fn new(count: usize, size: usize) -> Self {
        let (tx, rx) = crossbeam_channel::bounded(count);
        for _ in 0..count {
            tx.send(AlignedBuf::new(size)).expect("pool has room");
        }
        BufPool { tx, rx }
    }

    pub fn take(&self) -> PooledBuf {
        let mut buf = self.rx.recv().expect("pool sender lives in self");
        buf.set_len(0);
        PooledBuf {
            buf: Some(buf),
            home: self.tx.clone(),
        }
    }
}

/// A buffer that returns itself to its pool on drop.
pub struct PooledBuf {
    buf: Option<AlignedBuf>,
    home: Sender<AlignedBuf>,
}

impl Deref for PooledBuf {
    type Target = AlignedBuf;
    fn deref(&self) -> &AlignedBuf {
        self.buf.as_ref().expect("present until drop")
    }
}

impl AsRef<[u8]> for PooledBuf {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl DerefMut for PooledBuf {
    fn deref_mut(&mut self) -> &mut AlignedBuf {
        self.buf.as_mut().expect("present until drop")
    }
}

impl Drop for PooledBuf {
    fn drop(&mut self) {
        if let Some(buf) = self.buf.take() {
            // If the pool is gone the buffer is simply freed.
            let _ = self.home.try_send(buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned() {
        let b = AlignedBuf::new(10_000);
        assert_eq!(b.capacity(), 12_288);
        assert_eq!(b.ptr.as_ptr() as usize % ALIGN, 0);
    }

    #[test]
    fn pool_recycles() {
        let pool = BufPool::new(1, ALIGN);
        let a = pool.take();
        drop(a);
        let _b = pool.take(); // would deadlock if not returned
    }
}
