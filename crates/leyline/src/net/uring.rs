#![cfg(target_os = "linux")]

use std::io;
use std::os::fd::RawFd;
use std::ptr;
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};

const IORING_SETUP_SINGLE_ISSUER: u32 = 1 << 12;
const IORING_SETUP_DEFER_TASKRUN: u32 = 1 << 13;
const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
const IORING_REGISTER_PBUF_RING: libc::c_uint = 22;
const IORING_UNREGISTER_PBUF_RING: libc::c_uint = 23;
const IORING_REGISTER_SYNC_CANCEL: libc::c_uint = 24;
const IORING_ASYNC_CANCEL_ALL: u32 = 1 << 0;
const IORING_ASYNC_CANCEL_ANY: u32 = 1 << 2;

const IORING_OFF_SQ_RING: libc::off_t = 0;
const IORING_OFF_CQ_RING: libc::off_t = 0x0800_0000;
const IORING_OFF_SQES: libc::off_t = 0x1000_0000;

const IORING_OP_SEND: u8 = 26;
const IORING_OP_RECV: u8 = 27;
const IOSQE_BUFFER_SELECT: u8 = 1 << 5;
const IORING_RECV_MULTISHOT: u16 = 1 << 1;

/// CQE flag indicating that a buffer ID is stored in the upper 16 bits of `flags`.
pub const IORING_CQE_F_BUFFER: u32 = 1 << 0;
/// CQE flag indicating that a multishot operation will emit further completions.
pub const IORING_CQE_F_MORE: u32 = 1 << 1;
const IORING_CQE_BUFFER_SHIFT: u32 = 16;

#[repr(C)]
#[derive(Default)]
struct IoSqringOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    flags: u32,
    dropped: u32,
    array: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Default)]
struct IoCqringOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    overflow: u32,
    cqes: u32,
    flags: u32,
    resv1: u32,
    user_addr: u64,
}

#[repr(C)]
#[derive(Default)]
struct IoUringParams {
    sq_entries: u32,
    cq_entries: u32,
    flags: u32,
    sq_thread_cpu: u32,
    sq_thread_idle: u32,
    features: u32,
    wq_fd: u32,
    resv: [u32; 3],
    sq_off: IoSqringOffsets,
    cq_off: IoCqringOffsets,
}

#[repr(C)]
#[derive(Default)]
struct IoUringSqe {
    opcode: u8,
    flags: u8,
    ioprio: u16,
    fd: i32,
    off: u64,
    addr: u64,
    len: u32,
    msg_flags: u32,
    user_data: u64,
    buf_group: u16,
    personality: u16,
    splice_fd_in: i32,
    pad: [u64; 2],
}

/// Completion queue entry returned by `Ring::pop_cqe`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Cqe {
    /// Caller-supplied request tag from the matching submission entry.
    pub user_data: u64,
    /// Kernel return value (bytes transferred or negative errno).
    pub res: i32,
    /// Completion flags (`IORING_CQE_F_*`).
    pub flags: u32,
}

impl Cqe {
    /// Returns the kernel-selected buffer ID when `IORING_CQE_F_BUFFER` is set.
    #[inline]
    pub fn buffer_id(&self) -> Option<u16> {
        ((self.flags & IORING_CQE_F_BUFFER) != 0)
            .then_some((self.flags >> IORING_CQE_BUFFER_SHIFT) as u16)
    }

    /// Returns whether a multishot operation remains armed for further completions.
    #[inline]
    pub fn has_more(&self) -> bool {
        (self.flags & IORING_CQE_F_MORE) != 0
    }
}

#[repr(C)]
#[derive(Default)]
struct IoUringBufReg {
    ring_addr: u64,
    ring_entries: u32,
    bgid: u16,
    flags: u16,
    resv: [u64; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoUringBuf {
    addr: u64,
    len: u32,
    bid: u16,
    resv: u16,
}

const _: () = {
    assert!(std::mem::size_of::<IoSqringOffsets>() == 40);
    assert!(std::mem::size_of::<IoCqringOffsets>() == 40);
    assert!(std::mem::size_of::<IoUringParams>() == 120);
    assert!(std::mem::size_of::<IoUringSqe>() == 64);
    assert!(std::mem::size_of::<Cqe>() == 16);
    assert!(std::mem::size_of::<IoUringBufReg>() == 40);
    assert!(std::mem::size_of::<IoUringBuf>() == 16);
};

fn mmap_ring(fd: RawFd, len: usize, offset: libc::off_t) -> io::Result<*mut u8> {
    // SAFETY: `fd` is a valid `io_uring` fd and `offset`/`len` come from `io_uring_setup` parameters.
    let ptr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_POPULATE,
            fd,
            offset,
        )
    };
    if ptr == libc::MAP_FAILED {
        Err(io::Error::last_os_error())
    } else {
        Ok(ptr.cast::<u8>())
    }
}

/// Thread-local Linux `io_uring` ring configured with `SINGLE_ISSUER | DEFER_TASKRUN`.
pub struct Ring {
    fd: RawFd,
    sq_ptr: *mut u8,
    sq_len: usize,
    cq_ptr: *mut u8,
    cq_len: usize,
    sqes_ptr: *mut IoUringSqe,
    sqes_len: usize,
    sq_head: *const AtomicU32,
    sq_tail: *const AtomicU32,
    sq_mask: u32,
    sq_array: *mut u32,
    cq_head: *const AtomicU32,
    cq_tail: *const AtomicU32,
    cq_mask: u32,
    cqes: *const Cqe,
    sq_pending: u32,
    deferred_taskrun: bool,
    pbuf: Option<PbufRing>,
}

impl Ring {
    /// Creates a new `io_uring` instance with `entries` submission slots.
    pub fn new(entries: u32) -> io::Result<Self> {
        let mut params = IoUringParams {
            flags: IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN,
            ..IoUringParams::default()
        };
        let mut deferred_taskrun = true;
        // SAFETY: `params` is a valid `IoUringParams` passed to `io_uring_setup`.
        let mut fd = unsafe {
            libc::syscall(
                libc::SYS_io_uring_setup,
                entries as libc::c_uint,
                &mut params as *mut IoUringParams,
            )
        };
        if fd < 0
            && matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::EINVAL)
            )
        {
            params = IoUringParams::default();
            deferred_taskrun = false;
            // SAFETY: fallback `io_uring_setup` with default flags on older kernels.
            fd = unsafe {
                libc::syscall(
                    libc::SYS_io_uring_setup,
                    entries as libc::c_uint,
                    &mut params as *mut IoUringParams,
                )
            };
        }
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = fd as RawFd;
        let sq_len =
            params.sq_off.array as usize + params.sq_entries as usize * std::mem::size_of::<u32>();
        let cq_len =
            params.cq_off.cqes as usize + params.cq_entries as usize * std::mem::size_of::<Cqe>();
        let sqes_len = params.sq_entries as usize * std::mem::size_of::<IoUringSqe>();

        let sq_ptr = match mmap_ring(fd, sq_len, IORING_OFF_SQ_RING) {
            Ok(p) => p,
            Err(e) => {
                // SAFETY: `fd` was just opened by `io_uring_setup` and has not been closed.
                unsafe { libc::close(fd) };
                return Err(e);
            }
        };
        let cq_ptr = match mmap_ring(fd, cq_len, IORING_OFF_CQ_RING) {
            Ok(p) => p,
            Err(e) => {
                // SAFETY: `sq_ptr` was mapped with `sq_len` and `fd` is owned here.
                unsafe {
                    libc::munmap(sq_ptr.cast(), sq_len);
                    libc::close(fd);
                }
                return Err(e);
            }
        };
        let sqes_ptr = match mmap_ring(fd, sqes_len, IORING_OFF_SQES) {
            Ok(p) => p.cast::<IoUringSqe>(),
            Err(e) => {
                // SAFETY: `sq_ptr`/`cq_ptr` were mapped above and `fd` is owned here.
                unsafe {
                    libc::munmap(cq_ptr.cast(), cq_len);
                    libc::munmap(sq_ptr.cast(), sq_len);
                    libc::close(fd);
                }
                return Err(e);
            }
        };

        // SAFETY: offsets returned by `io_uring_setup` lie within `sq_len` and `cq_len`.
        let (sq_head, sq_tail, sq_mask, sq_array, cq_head, cq_tail, cq_mask, cqes) = unsafe {
            (
                sq_ptr.add(params.sq_off.head as usize).cast::<AtomicU32>(),
                sq_ptr.add(params.sq_off.tail as usize).cast::<AtomicU32>(),
                *sq_ptr.add(params.sq_off.ring_mask as usize).cast::<u32>(),
                sq_ptr.add(params.sq_off.array as usize).cast::<u32>(),
                cq_ptr.add(params.cq_off.head as usize).cast::<AtomicU32>(),
                cq_ptr.add(params.cq_off.tail as usize).cast::<AtomicU32>(),
                *cq_ptr.add(params.cq_off.ring_mask as usize).cast::<u32>(),
                cq_ptr.add(params.cq_off.cqes as usize).cast::<Cqe>(),
            )
        };

        Ok(Self {
            fd,
            sq_ptr,
            sq_len,
            cq_ptr,
            cq_len,
            sqes_ptr,
            sqes_len,
            sq_head,
            sq_tail,
            sq_mask,
            sq_array,
            cq_head,
            cq_tail,
            cq_mask,
            cqes,
            sq_pending: 0,
            deferred_taskrun,
            pbuf: None,
        })
    }

    /// Returns whether the kernel accepted `SINGLE_ISSUER | DEFER_TASKRUN`.
    pub fn deferred_taskrun(&self) -> bool {
        self.deferred_taskrun
    }

    /// Registers a kernel-provided buffer ring (`PBUF_RING`) for zero-copy multishot receives.
    pub fn register_pbuf_ring(
        &mut self,
        bgid: u16,
        entries: u16,
        buf_size: usize,
    ) -> io::Result<()> {
        if self.pbuf.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "pbuf ring is already registered on this ring",
            ));
        }
        self.pbuf = Some(PbufRing::new(self.fd, bgid, entries, buf_size)?);
        Ok(())
    }

    /// Returns the received byte slice for buffer `bid` of length `len`, or `None` if `bid` is out of range.
    #[inline]
    pub fn pbuf_slice(&self, bid: u16, len: usize) -> Option<&[u8]> {
        self.pbuf.as_ref().and_then(|p| p.slice(bid, len))
    }

    /// Returns buffer `bid` back to the kernel-provided buffer ring; returns `false` if `bid` is out of range or no ring is registered.
    #[inline]
    pub fn recycle_pbuf(&mut self, bid: u16) -> bool {
        self.pbuf.as_mut().is_some_and(|p| p.recycle(bid))
    }

    fn next_sqe(&mut self) -> Option<&mut IoUringSqe> {
        // SAFETY: `sq_head` and `sq_tail` point into the mapped SQ ring owned by `self`.
        let (head, tail) = unsafe {
            (
                (*self.sq_head).load(Ordering::Acquire),
                (*self.sq_tail).load(Ordering::Relaxed),
            )
        };
        let next = tail.wrapping_add(self.sq_pending);
        if next.wrapping_sub(head) > self.sq_mask {
            return None;
        }
        let idx = next & self.sq_mask;
        // SAFETY: `idx <= self.sq_mask`, so `sq_array[idx]` and `sqes_ptr[idx]` are in bounds.
        unsafe {
            *self.sq_array.add(idx as usize) = idx;
            let sqe = &mut *self.sqes_ptr.add(idx as usize);
            *sqe = IoUringSqe::default();
            self.sq_pending += 1;
            Some(sqe)
        }
    }

    /// Queues an `IORING_OP_SEND` submission entry for `buf` on `fd`.
    ///
    /// # Safety
    /// The caller must keep `fd` open and `buf` live and unmodified until the matching CQE completes.
    pub unsafe fn prep_send(
        &mut self,
        fd: RawFd,
        buf: &[u8],
        user_data: u64,
    ) -> Result<(), io::Error> {
        let sqe = self
            .next_sqe()
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "io_uring SQ full"))?;
        sqe.opcode = IORING_OP_SEND;
        sqe.fd = fd;
        sqe.addr = buf.as_ptr() as u64;
        sqe.len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        sqe.msg_flags = libc::MSG_NOSIGNAL as u32;
        sqe.user_data = user_data;
        Ok(())
    }

    /// Arms a single `IORING_OP_RECV` multishot submission backed by buffer group `bgid`.
    ///
    /// # Safety
    /// The caller must keep `fd` open until the multishot operation terminates (a CQE without `IORING_CQE_F_MORE` or ring drop).
    pub unsafe fn arm_recv_multishot(
        &mut self,
        fd: RawFd,
        bgid: u16,
        user_data: u64,
    ) -> Result<(), io::Error> {
        let sqe = self
            .next_sqe()
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "io_uring SQ full"))?;
        sqe.opcode = IORING_OP_RECV;
        sqe.flags = IOSQE_BUFFER_SELECT;
        sqe.ioprio = IORING_RECV_MULTISHOT;
        sqe.fd = fd;
        sqe.buf_group = bgid;
        sqe.user_data = user_data;
        Ok(())
    }

    /// Submits all queued and previously unconsumed SQEs and waits for at least `min_complete` completions.
    pub fn submit_and_wait(&mut self, min_complete: u32) -> io::Result<usize> {
        // SAFETY: `sq_head` and `sq_tail` point into the mapped SQ ring owned by `self`.
        let to_submit = unsafe {
            let head = (*self.sq_head).load(Ordering::Acquire);
            let tail = (*self.sq_tail).load(Ordering::Relaxed);
            let new_tail = tail.wrapping_add(self.sq_pending);
            if self.sq_pending > 0 {
                (*self.sq_tail).store(new_tail, Ordering::Release);
                self.sq_pending = 0;
            }
            new_tail.wrapping_sub(head)
        };
        let flags = if min_complete > 0 || self.deferred_taskrun {
            IORING_ENTER_GETEVENTS
        } else {
            0
        };
        // SAFETY: `self.fd` is a valid `io_uring` fd and all queued SQEs were published with Release.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_io_uring_enter,
                self.fd,
                to_submit,
                min_complete,
                flags,
                ptr::null::<libc::sigset_t>(),
                0usize,
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(rc as usize)
        }
    }

    /// Pops the next completed entry from the CQ ring, transferring any completed `PBUF_RING` buffer to user ownership.
    pub fn pop_cqe(&mut self) -> Option<Cqe> {
        // SAFETY: `cq_head`, `cq_tail`, and `cqes` point into the mapped CQ ring owned by `self`.
        let cqe = unsafe {
            let head = (*self.cq_head).load(Ordering::Relaxed);
            let tail = (*self.cq_tail).load(Ordering::Acquire);
            if head == tail {
                return None;
            }
            let cqe = *self.cqes.add((head & self.cq_mask) as usize);
            (*self.cq_head).store(head.wrapping_add(1), Ordering::Release);
            cqe
        };
        if let Some(bid) = cqe.buffer_id()
            && let Some(pbuf) = self.pbuf.as_mut()
        {
            pbuf.mark_user_owned(bid);
        }
        Some(cqe)
    }
}

#[repr(C)]
struct KernelTimespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[repr(C)]
struct IoUringSyncCancelReg {
    addr: u64,
    fd: i32,
    flags: u32,
    timeout: KernelTimespec,
    opcode: u8,
    pad: [u8; 7],
    pad2: [u64; 3],
}

const _: () = assert!(std::mem::size_of::<IoUringSyncCancelReg>() == 64);

impl Drop for Ring {
    fn drop(&mut self) {
        let cancel = IoUringSyncCancelReg {
            addr: 0,
            fd: 0,
            flags: IORING_ASYNC_CANCEL_ANY | IORING_ASYNC_CANCEL_ALL,
            timeout: KernelTimespec {
                tv_sec: -1,
                tv_nsec: -1,
            },
            opcode: 0,
            pad: [0; 7],
            pad2: [0; 3],
        };
        // SAFETY: synchronously cancel and drain all in-flight ops on `self.fd` (Linux 6.0+, required by `DEFER_TASKRUN` 6.1+) before unregistering/freeing `self.pbuf`.
        unsafe {
            let _ = libc::syscall(
                libc::SYS_io_uring_register,
                self.fd,
                IORING_REGISTER_SYNC_CANCEL,
                &cancel as *const IoUringSyncCancelReg,
                1u32,
            );
        }
        self.pbuf = None;
        // SAFETY: all in-flight ops were cancelled and `pbuf` was unregistered above; release the three ring mappings and `self.fd` once here.
        unsafe {
            libc::munmap(self.sqes_ptr.cast(), self.sqes_len);
            libc::munmap(self.cq_ptr.cast(), self.cq_len);
            libc::munmap(self.sq_ptr.cast(), self.sq_len);
            libc::close(self.fd);
        }
    }
}

/// Kernel-provided buffer ring (`IORING_REGISTER_PBUF_RING`) for zero-copy `RECV_MULTISHOT`.
struct PbufRing {
    ring_fd: RawFd,
    bgid: u16,
    entries: u16,
    ring_ptr: *mut IoUringBuf,
    ring_len: usize,
    mask: u16,
    tail: u16,
    buf_size: usize,
    storage: ptr::NonNull<u8>,
    storage_len: usize,
    user_owned: Vec<bool>,
}

#[inline]
fn validate_pbuf_layout(entries: u16, buf_size: usize) -> Option<usize> {
    if !entries.is_power_of_two() || buf_size == 0 || u32::try_from(buf_size).is_err() {
        return None;
    }
    usize::from(entries)
        .checked_mul(buf_size)
        .filter(|&n| n <= isize::MAX as usize)
}

#[inline]
fn pbuf_slice_bounds(
    entries: u16,
    buf_size: usize,
    bid: u16,
    len: usize,
) -> Option<(usize, usize)> {
    if bid >= entries || len > buf_size {
        return None;
    }
    let start = usize::from(bid) * buf_size;
    Some((start, start + len))
}

impl PbufRing {
    fn new(ring_fd: RawFd, bgid: u16, entries: u16, buf_size: usize) -> io::Result<Self> {
        let total_bytes = validate_pbuf_layout(entries, buf_size).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "pbuf ring entries must be a power of two and 0 < buf_size <= u32::MAX without overflow",
            )
        })?;
        let layout = std::alloc::Layout::from_size_align(total_bytes, 1)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        // SAFETY: `total_bytes > 0` and `<= isize::MAX`, so `layout` has non-zero valid size.
        let raw_storage = unsafe { std::alloc::alloc_zeroed(layout) };
        let storage = ptr::NonNull::new(raw_storage).ok_or_else(|| {
            io::Error::new(io::ErrorKind::OutOfMemory, "pbuf storage allocation failed")
        })?;
        let ring_len = (usize::from(entries) * std::mem::size_of::<IoUringBuf>()).max(4096);
        // SAFETY: anonymous page-aligned mapping owned by `PbufRing` for the kernel pbuf ring.
        let raw = unsafe {
            libc::mmap(
                ptr::null_mut(),
                ring_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANONYMOUS | libc::MAP_PRIVATE,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            // SAFETY: `storage` was allocated with `layout` above and has not been shared with the kernel.
            unsafe { std::alloc::dealloc(storage.as_ptr(), layout) };
            return Err(err);
        }
        let ring_ptr = raw.cast::<IoUringBuf>();
        let reg = IoUringBufReg {
            ring_addr: ring_ptr as u64,
            ring_entries: u32::from(entries),
            bgid,
            flags: 0,
            resv: [0; 3],
        };
        // SAFETY: `ring_ptr` is page-aligned and valid for `ring_len` bytes while registered.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_io_uring_register,
                ring_fd,
                IORING_REGISTER_PBUF_RING,
                &reg as *const IoUringBufReg,
                1u32,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            // SAFETY: registration failed, so release the mapping and storage immediately.
            unsafe {
                libc::munmap(raw, ring_len);
                std::alloc::dealloc(storage.as_ptr(), layout);
            }
            return Err(err);
        }

        let mut pbuf = Self {
            ring_fd,
            bgid,
            entries,
            ring_ptr,
            ring_len,
            mask: entries - 1,
            tail: 0,
            buf_size,
            storage,
            storage_len: total_bytes,
            user_owned: vec![true; usize::from(entries)],
        };
        for bid in 0..entries {
            pbuf.recycle(bid);
        }
        Ok(pbuf)
    }

    #[inline]
    fn mark_user_owned(&mut self, bid: u16) {
        if let Some(slot) = self.user_owned.get_mut(usize::from(bid)) {
            *slot = true;
        }
    }

    #[inline]
    pub(crate) fn slice(&self, bid: u16, len: usize) -> Option<&[u8]> {
        if self.user_owned.get(usize::from(bid)) != Some(&true) {
            return None;
        }
        let (start, end) = pbuf_slice_bounds(self.entries, self.buf_size, bid, len)?;
        // SAFETY: `bid` is user-owned (not in the kernel pbuf ring), `start..end` is within `0..self.storage_len`,
        // and the backing storage was zero-initialized at allocation and written by the kernel before completion.
        Some(unsafe { std::slice::from_raw_parts(self.storage.as_ptr().add(start), end - start) })
    }

    #[inline]
    pub(crate) fn recycle(&mut self, bid: u16) -> bool {
        let Some(owned) = self.user_owned.get_mut(usize::from(bid)) else {
            return false;
        };
        if !*owned {
            return false;
        }
        *owned = false;
        let slot = usize::from(self.tail & self.mask);
        let addr = self.storage.as_ptr() as u64 + (usize::from(bid) * self.buf_size) as u64;
        // SAFETY: `bid < self.entries` was user-owned and is now handed exclusively back to the kernel; `slot <= self.mask` is within `ring_ptr`; tail lives at offset 14 of entry 0 per kernel ABI (`io_uring_buf_ring`).
        unsafe {
            let entry = self.ring_ptr.add(slot);
            (*entry).addr = addr;
            (*entry).len = self.buf_size as u32;
            (*entry).bid = bid;
            self.tail = self.tail.wrapping_add(1);
            let tail_ptr = (self.ring_ptr.cast::<u8>()).add(14).cast::<AtomicU16>();
            (*tail_ptr).store(self.tail, Ordering::Release);
        }
        true
    }
}

impl Drop for PbufRing {
    fn drop(&mut self) {
        let reg = IoUringBufReg {
            bgid: self.bgid,
            ..IoUringBufReg::default()
        };
        // SAFETY: `Ring::drop` cancelled in-flight ops before dropping `self`; unregister `self.bgid` while `self.ring_fd` is live, then unmap `ring_ptr` and free `storage`.
        unsafe {
            let _ = libc::syscall(
                libc::SYS_io_uring_register,
                self.ring_fd,
                IORING_UNREGISTER_PBUF_RING,
                &reg as *const IoUringBufReg,
                1u32,
            );
            libc::munmap(self.ring_ptr.cast(), self.ring_len);
            if let Ok(layout) = std::alloc::Layout::from_size_align(self.storage_len, 1) {
                std::alloc::dealloc(self.storage.as_ptr(), layout);
            }
        }
    }
}

#[cfg(kani)]
#[path = "uring_proofs.rs"]
mod proofs;

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;

    use super::*;

    #[test]
    fn ring_setup_single_issuer_defer_taskrun() {
        let ring = Ring::new(64).expect("io_uring_setup succeeds on Linux");
        assert!(
            ring.deferred_taskrun(),
            "expected SINGLE_ISSUER | DEFER_TASKRUN on Linux 6.1+"
        );
    }

    #[test]
    fn pbuf_ring_recv_multishot_and_send_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let rounds = 200usize;
        let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 256];
            for _ in 0..rounds {
                let n = sock.read(&mut buf).expect("server read");
                assert!(n > 0);
                sock.write_all(reply).expect("server write");
            }
        });

        let client = TcpStream::connect(addr).expect("connect");
        client.set_nodelay(true).expect("nodelay");
        let fd = client.as_raw_fd();

        const RECV_TAG: u64 = u64::MAX;
        let mut ring = Ring::new(64).expect("ring");
        ring.register_pbuf_ring(1, 16, 4096).expect("pbuf ring");
        // SAFETY: `fd` stays open until `client` is dropped after `ring` is dropped.
        unsafe {
            ring.arm_recv_multishot(fd, 1, RECV_TAG)
                .expect("arm recv multishot");
        }

        let req = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let mut received = Vec::new();
        for i in 0..rounds {
            // SAFETY: `req` is `'static` and `fd` stays open across completion.
            unsafe {
                ring.prep_send(fd, req, i as u64 + 1).expect("prep send");
            }
            ring.submit_and_wait(2).expect("submit and wait");
            let mut send_done = false;
            received.clear();
            while !send_done || received.len() < reply.len() {
                while let Some(cqe) = ring.pop_cqe() {
                    if cqe.user_data == RECV_TAG {
                        assert!(cqe.res > 0, "recv failed: {}", cqe.res);
                        let bid = cqe.buffer_id().expect("buffer id");
                        let slice = ring.pbuf_slice(bid, cqe.res as usize).expect("pbuf slice");
                        received.extend_from_slice(slice);
                        assert!(ring.recycle_pbuf(bid), "valid buffer id recycled");
                        if !cqe.has_more() {
                            // SAFETY: `fd` stays open until `client` is dropped after `ring`.
                            unsafe {
                                ring.arm_recv_multishot(fd, 1, RECV_TAG).expect("rearm");
                            }
                        }
                    } else {
                        assert_eq!(cqe.res as usize, req.len());
                        send_done = true;
                    }
                }
                if !send_done || received.len() < reply.len() {
                    ring.submit_and_wait(1).expect("wait remaining");
                }
            }
            assert_eq!(received.as_slice(), reply);
        }
        assert!(
            !ring.recycle_pbuf(0),
            "kernel-owned bid must not be double-recycled"
        );
        assert!(
            ring.pbuf_slice(0, 1).is_none(),
            "kernel-owned bid must not be readable"
        );
        assert!(!ring.recycle_pbuf(16), "out-of-range bid must be rejected");
        assert!(ring.pbuf_slice(16, 1).is_none());

        drop(ring);
        drop(client);
        server.join().expect("server thread");
    }
}
