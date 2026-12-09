// Copyright 2026 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Dirty-page tracking bitmap and synchronization primitives for incremental snapshots and
//! `vhost-user` live migration.

use std::io;
use std::sync::atomic::compiler_fence;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
use std::sync::RwLock;

use base::Event;
use base::MappedRegion;
use base::MemoryMapping;
use base::MemoryMappingBuilder;
use base::MmapError;
use base::Protection;
use base::SharedMemory;
use remain::sorted;
use thiserror::Error;

mod sys;

pub use sys::PagemapDirtyTracker;

/// Fixed 4 KiB dirty-log page granularity (`VHOST_LOG_PAGE = 0x1000`), independent of host
/// `pagesize()`.
pub const DIRTY_LOG_PAGE_SIZE: u64 = 4096;

/// Errors returned by [`DirtyBitmap`] operations.
#[sorted]
#[derive(Error, Debug)]
pub enum DirtyLogError {
    #[error("dirty bitmap file too small: len {file_len} < required {required}")]
    BitmapFileTooSmall { file_len: u64, required: u64 },
    #[error("invalid dirty bitmap file: {0}")]
    InvalidBitmapFile(#[source] io::Error),
    #[error("invalid dirty bitmap size: {0}")]
    InvalidBitmapSize(u64),
    #[error("failed to map dirty bitmap: {0}")]
    MappingFailed(#[source] MmapError),
    #[error("dirty bitmap offset {offset} + size {size} overflows")]
    OffsetOverflow { offset: u64, size: u64 },
    #[error("failed to create dirty bitmap shared memory: {0}")]
    ShmCreationFailed(#[source] base::Error),
}

/// Errors returned by [`PagemapDirtyTracker::new`].
#[sorted]
#[derive(Error, Debug)]
pub enum PagemapError {
    #[error("PAGEMAP_SCAN / userfaultfd I/O error: {0}")]
    Io(#[source] io::Error),
    #[error("PAGEMAP_SCAN / UFFD_FEATURE_WP_ASYNC is unsupported on this host")]
    Unsupported,
}

/// Shared memory bitmap tracking dirty 4 KiB guest physical pages.
///
/// Guest physical address `gpa` maps to page `p = gpa / 4096`, byte `p / 8`, bit `p % 8`.
#[derive(Debug)]
pub struct DirtyBitmap {
    mapping: MemoryMapping,
    logged_oob: AtomicBool,
}

impl DirtyBitmap {
    /// Creates a new shared-memory-backed `DirtyBitmap` of `size_bytes` bytes.
    pub fn new_shm(size_bytes: usize) -> Result<(Self, SharedMemory), DirtyLogError> {
        if size_bytes == 0 {
            return Err(DirtyLogError::InvalidBitmapSize(0));
        }
        let shm = SharedMemory::new("crosvm_dirty_log", size_bytes as u64)
            .map_err(DirtyLogError::ShmCreationFailed)?;
        let mapping = MemoryMappingBuilder::new(size_bytes)
            .from_shared_memory(&shm)
            .protection(Protection::read_write())
            .build()
            .map_err(DirtyLogError::MappingFailed)?;
        Ok((
            Self {
                mapping,
                logged_oob: AtomicBool::new(false),
            },
            shm,
        ))
    }

    /// Maps an existing dirty-log backing file (typically a `vhost-user` `SET_LOG_BASE` memfd) at
    /// `offset` for `size` bytes.
    ///
    /// Uses `Seek` (`lseek`) rather than `fstat`/`statx` for seccomp compatibility with jailed
    /// device processes, and checks `F_GET_SEALS` after mapping to reject write-sealed files that
    /// `base` would silently downgrade to `MAP_PRIVATE`.
    #[cfg(any(target_os = "android", target_os = "linux"))]
    pub fn from_file(file: &std::fs::File, offset: u64, size: u64) -> Result<Self, DirtyLogError> {
        use std::io::Seek;
        use std::io::SeekFrom;
        use std::os::unix::io::AsRawFd;

        if size == 0 {
            return Err(DirtyLogError::InvalidBitmapSize(size));
        }
        let map_size = usize::try_from(size).map_err(|_| DirtyLogError::InvalidBitmapSize(size))?;
        let end = offset
            .checked_add(size)
            .ok_or(DirtyLogError::OffsetOverflow { offset, size })?;

        let mut reader = file;
        let orig_pos = reader
            .stream_position()
            .map_err(DirtyLogError::InvalidBitmapFile)?;
        let file_len = reader
            .seek(SeekFrom::End(0))
            .map_err(DirtyLogError::InvalidBitmapFile)?;
        let _ = reader.seek(SeekFrom::Start(orig_pos));
        if file_len < end {
            return Err(DirtyLogError::BitmapFileTooSmall {
                file_len,
                required: end,
            });
        }

        let mapping = MemoryMappingBuilder::new(map_size)
            .from_file(file)
            .offset(offset)
            .protection(Protection::read_write())
            .build()
            .map_err(DirtyLogError::MappingFailed)?;

        // SAFETY: `F_GET_SEALS` takes no extra args; returns `-1` (`EINVAL`) on regular files.
        let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        if seals >= 0 && (seals & (libc::F_SEAL_WRITE | libc::F_SEAL_FUTURE_WRITE)) != 0 {
            return Err(DirtyLogError::InvalidBitmapFile(
                io::Error::from_raw_os_error(libc::EPERM),
            ));
        }

        Ok(Self {
            mapping,
            logged_oob: AtomicBool::new(false),
        })
    }

    fn warn_oob_once(&self, gpa: u64, len: usize, map_len: usize) {
        if !self.logged_oob.swap(true, Ordering::Relaxed) {
            base::warn!(
                "dirty log write [{:#x}, +{:#x}) exceeds dirty bitmap capacity ({} bytes)",
                gpa,
                len,
                map_len
            );
        }
    }

    /// Marks every 4 KiB page overlapping `[gpa, gpa + len)` as dirty using byte-coalesced
    /// `SeqCst` atomic ORs. Returns `true` if at least one in-bounds page bit was marked.
    pub fn mark_dirty(&self, gpa: u64, len: usize) -> bool {
        if len == 0 {
            return false;
        }
        let last_addr = gpa.saturating_add((len - 1) as u64);
        let first_page = gpa / DIRTY_LOG_PAGE_SIZE;
        let last_page = last_addr / DIRTY_LOG_PAGE_SIZE;

        let map_len = self.mapping.size();
        let first_byte_u64 = first_page / 8;
        if first_byte_u64 >= map_len as u64 {
            self.warn_oob_once(gpa, len, map_len);
            return false;
        }
        let last_byte_u64 = last_page / 8;
        let clamped_last_byte = if last_byte_u64 >= map_len as u64 {
            self.warn_oob_once(gpa, len, map_len);
            map_len - 1
        } else {
            last_byte_u64 as usize
        };
        let first_byte = first_byte_u64 as usize;
        let first_bit = (first_page % 8) as u32;
        let last_bit = if last_byte_u64 >= map_len as u64 {
            7
        } else {
            (last_page % 8) as u32
        };

        let base_ptr = self.mapping.as_ptr();
        if first_byte == clamped_last_byte {
            let mask = (((1u16 << (last_bit - first_bit + 1)) - 1) as u8) << first_bit;
            // SAFETY: `first_byte < map_len` checked above; `AtomicU8` has alignment 1.
            unsafe { AtomicU8::from_ptr(base_ptr.add(first_byte)) }
                .fetch_or(mask, Ordering::SeqCst);
        } else {
            let head_mask = !0u8 << first_bit;
            // SAFETY: `first_byte < clamped_last_byte < map_len` checked above.
            unsafe { AtomicU8::from_ptr(base_ptr.add(first_byte)) }
                .fetch_or(head_mask, Ordering::SeqCst);
            for byte_idx in (first_byte + 1)..clamped_last_byte {
                // SAFETY: `byte_idx < map_len`.
                unsafe { AtomicU8::from_ptr(base_ptr.add(byte_idx)) }
                    .fetch_or(0xff, Ordering::SeqCst);
            }
            let tail_mask = ((1u16 << (last_bit + 1)) - 1) as u8;
            // SAFETY: `clamped_last_byte < map_len`.
            unsafe { AtomicU8::from_ptr(base_ptr.add(clamped_last_byte)) }
                .fetch_or(tail_mask, Ordering::SeqCst);
        }
        true
    }

    /// Returns the size of the mapped dirty bitmap in bytes.
    pub fn size(&self) -> usize {
        self.mapping.size()
    }

    /// Returns whether 4 KiB page index `page` is marked dirty in the bitmap.
    pub fn is_page_dirty(&self, page: u64) -> bool {
        let byte_idx = page / 8;
        if byte_idx >= self.mapping.size() as u64 {
            return false;
        }
        let bit = (page % 8) as u32;
        // SAFETY: `byte_idx < self.mapping.size()` checked above; `AtomicU8` has alignment 1.
        let byte = unsafe { AtomicU8::from_ptr(self.mapping.as_ptr().add(byte_idx as usize)) }
            .load(Ordering::Acquire);
        (byte & (1u8 << bit)) != 0
    }

    /// Atomically reads `dst.len()` bytes starting at `offset` from the dirty bitmap.
    pub fn read_bytes(&self, offset: usize, dst: &mut [u8]) -> Result<(), DirtyLogError> {
        let end = offset
            .checked_add(dst.len())
            .ok_or(DirtyLogError::OffsetOverflow {
                offset: offset as u64,
                size: dst.len() as u64,
            })?;
        if end > self.mapping.size() {
            return Err(DirtyLogError::BitmapFileTooSmall {
                file_len: self.mapping.size() as u64,
                required: end as u64,
            });
        }
        let base_ptr = self.mapping.as_ptr();
        for (i, slot) in dst.iter_mut().enumerate() {
            // SAFETY: `offset + i < end <= self.mapping.size()`; `AtomicU8` has alignment 1.
            *slot = unsafe { AtomicU8::from_ptr(base_ptr.add(offset + i)) }.load(Ordering::Acquire);
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
struct DirtyLogInner {
    bitmap: Option<DirtyBitmap>,
    log_all_enabled: bool,
    log_event: Option<Event>,
}

/// Shared dirty-page logging state attached to [`crate::GuestMemory`].
#[derive(Debug, Default)]
pub struct DirtyLog {
    /// Fast-path gate for general guest-RAM / descriptor writes:
    /// `true` iff `inner.log_all_enabled && inner.bitmap.is_some()`.
    enabled: AtomicBool,
    /// Fast-path gate for explicit `VHOST_VRING_F_LOG` used-ring writes:
    /// `true` iff `inner.bitmap.is_some()`.
    has_bitmap: AtomicBool,
    /// Synchronizes worker `mark_dirty` reads against control-plane `SET_LOG_BASE` swaps.
    inner: RwLock<DirtyLogInner>,
}

impl DirtyLog {
    /// Creates a new disabled `DirtyLog`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fast-path check for general guest-RAM dirty logging (`VHOST_F_LOG_ALL` + bitmap installed).
    #[inline]
    pub fn is_enabled(&self) -> bool {
        compiler_fence(Ordering::SeqCst);
        self.enabled.load(Ordering::Acquire)
    }

    /// Fast-path check for whether a dirty bitmap is installed (used for `VHOST_VRING_F_LOG`).
    #[inline]
    pub fn has_bitmap(&self) -> bool {
        compiler_fence(Ordering::SeqCst);
        self.has_bitmap.load(Ordering::Acquire)
    }

    /// Slow path for general guest-RAM writes: acquires the read lock, verifies `log_all_enabled`,
    /// marks `[gpa, gpa + len)` in the bitmap, and signals `log_event` if present.
    pub fn mark_dirty_slow(&self, gpa: u64, len: usize) {
        if len == 0 {
            return;
        }
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if !inner.log_all_enabled {
            return;
        }
        if let Some(bitmap) = &inner.bitmap {
            if bitmap.mark_dirty(gpa, len) {
                if let Some(event) = &inner.log_event {
                    let _ = event.signal();
                }
            }
        }
    }

    /// Marks vring-logged writes (`VHOST_VRING_F_LOG`): checks `has_bitmap()`, acquires the read
    /// lock, marks `[gpa, gpa + len)` regardless of `log_all_enabled`, and signals `log_event` if
    /// present.
    pub fn mark_vring_dirty(&self, gpa: u64, len: usize) {
        if len == 0 || !self.has_bitmap() {
            return;
        }
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if let Some(bitmap) = &inner.bitmap {
            if bitmap.mark_dirty(gpa, len) {
                if let Some(event) = &inner.log_event {
                    let _ = event.signal();
                }
            }
        }
    }

    /// Installs or swaps the active [`DirtyBitmap`].
    ///
    /// When transitioning from no bitmap to an installed bitmap, executes
    /// [`DirtyLog::synchronize_workers`] while holding the write lock and rolls back on error.
    pub fn set_bitmap(&self, bitmap: DirtyBitmap) -> io::Result<()> {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let old_bitmap = inner.bitmap.replace(bitmap);
        let prev_has_bitmap = old_bitmap.is_some();
        let prev_enabled = prev_has_bitmap && inner.log_all_enabled;
        let new_enabled = inner.log_all_enabled;
        self.has_bitmap.store(true, Ordering::Release);
        self.enabled.store(new_enabled, Ordering::Release);
        if old_bitmap.is_none() {
            if let Err(e) = Self::synchronize_workers() {
                inner.bitmap = old_bitmap;
                self.has_bitmap.store(prev_has_bitmap, Ordering::Release);
                self.enabled.store(prev_enabled, Ordering::Release);
                return Err(e);
            }
        }
        Ok(())
    }

    /// Enables or disables `VHOST_F_LOG_ALL` general guest-RAM logging.
    ///
    /// When enabling while a bitmap is already installed, executes
    /// [`DirtyLog::synchronize_workers`] while holding the write lock and rolls back on error.
    pub fn set_log_all_enabled(&self, enabled: bool) -> io::Result<()> {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let prev = inner.log_all_enabled;
        let prev_enabled = prev && inner.bitmap.is_some();
        let new_enabled = enabled && inner.bitmap.is_some();
        inner.log_all_enabled = enabled;
        self.enabled.store(new_enabled, Ordering::Release);
        if !prev && enabled && inner.bitmap.is_some() {
            if let Err(e) = Self::synchronize_workers() {
                inner.log_all_enabled = prev;
                self.enabled.store(prev_enabled, Ordering::Release);
                return Err(e);
            }
        }
        Ok(())
    }

    /// Sets or clears the optional `SET_LOG_FD` notification [`Event`].
    pub fn set_log_event(&self, event: Option<Event>) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner.log_event = event;
    }

    /// Resets dirty logging state, dropping any installed bitmap and notification event.
    pub fn clear(&self) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner.bitmap = None;
        inner.log_all_enabled = false;
        inner.log_event = None;
        self.enabled.store(false, Ordering::Release);
        self.has_bitmap.store(false, Ordering::Release);
    }

    /// Executes a process-wide memory barrier (`MEMBARRIER_CMD_PRIVATE_EXPEDITED` on
    /// Linux/Android) to order worker fast-path `compiler_fence(SeqCst)` + `Acquire` loads
    /// against initial dirty-log enablement.
    pub fn synchronize_workers() -> io::Result<()> {
        sys::synchronize_workers()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Barrier;
    use std::thread;
    use std::time::Duration;

    use base::EventWaitResult;

    use super::*;
    #[cfg(any(target_os = "android", target_os = "linux"))]
    use crate::GuestAddress;
    #[cfg(any(target_os = "android", target_os = "linux"))]
    use crate::GuestMemory;

    fn read_shm_bytes(shm: &SharedMemory, len: usize) -> Vec<u8> {
        let mapping = MemoryMappingBuilder::new(len)
            .from_shared_memory(shm)
            .protection(Protection::read_write())
            .build()
            .unwrap();
        let mut out = vec![0u8; len];
        let base_ptr = mapping.as_ptr();
        for (i, slot) in out.iter_mut().enumerate() {
            // SAFETY: `i < len == mapping.size()`.
            *slot = unsafe { AtomicU8::from_ptr(base_ptr.add(i)) }.load(Ordering::Acquire);
        }
        out
    }

    #[test]
    fn dirty_bitmap_mark_patterns_and_coalescing() {
        let (bm, _shm) = DirtyBitmap::new_shm(16).unwrap();
        assert_eq!(bm.size(), 16);

        // Zero-length write is a no-op.
        assert!(!bm.mark_dirty(0, 0));
        assert!(!bm.is_page_dirty(0));

        // Single byte at page 0.
        assert!(bm.mark_dirty(123, 1));
        assert!(bm.is_page_dirty(0));
        assert!(!bm.is_page_dirty(1));

        // Cross-4K-page write touching pages 2 and 3.
        assert!(bm.mark_dirty(2 * DIRTY_LOG_PAGE_SIZE + 4095, 2));
        assert!(bm.is_page_dirty(2));
        assert!(bm.is_page_dirty(3));
        assert!(!bm.is_page_dirty(1));
        assert!(!bm.is_page_dirty(4));

        // Cross-bitmap-byte write spanning page 7 (byte 0 bit 7) through page 9 (byte 1 bit 1).
        assert!(bm.mark_dirty(7 * DIRTY_LOG_PAGE_SIZE + 100, 2 * 4096));
        assert!(bm.is_page_dirty(7));
        assert!(bm.is_page_dirty(8));
        assert!(bm.is_page_dirty(9));
        assert!(!bm.is_page_dirty(6));
        assert!(!bm.is_page_dirty(10));

        // 64 KiB (16-page) coalesced write across bytes 4 and 5 (pages 32..48).
        assert!(bm.mark_dirty(32 * DIRTY_LOG_PAGE_SIZE, 64 * 1024));
        let mut bytes = [0u8; 16];
        bm.read_bytes(0, &mut bytes).unwrap();
        assert_eq!(bytes[0], (1 << 0) | (1 << 2) | (1 << 3) | (1 << 7));
        assert_eq!(bytes[1], (1 << 0) | (1 << 1));
        assert_eq!(bytes[2], 0);
        assert_eq!(bytes[3], 0);
        assert_eq!(bytes[4], 0xff);
        assert_eq!(bytes[5], 0xff);
        assert_eq!(bytes[6], 0);

        // Partial head + full middle + partial tail across bytes 8, 9, 10 (pages 67..83).
        assert!(bm.mark_dirty(67 * DIRTY_LOG_PAGE_SIZE, 16 * 4096));
        bm.read_bytes(8, &mut bytes[..3]).unwrap();
        assert_eq!(bytes[0], 0b1111_1000); // pages 67..71
        assert_eq!(bytes[1], 0xff); // pages 72..79
        assert_eq!(bytes[2], 0b0000_0111); // pages 80..82
    }

    #[test]
    fn dirty_bitmap_oob_and_overflow_clamping() {
        let (bm, _shm) = DirtyBitmap::new_shm(2).unwrap(); // 16 pages: pages 0..16

        // Completely out-of-bounds including u64::MAX / usize::MAX.
        assert!(!bm.mark_dirty(16 * DIRTY_LOG_PAGE_SIZE, 1));
        assert!(!bm.mark_dirty(u64::MAX, usize::MAX));
        assert!(!bm.mark_dirty(u64::MAX - 10, 4096));
        assert!(!bm.is_page_dirty(16));
        assert!(!bm.is_page_dirty(u64::MAX));

        // Partially overlapping end of bitmap clamps to last byte/bit without panicking.
        assert!(bm.mark_dirty(14 * DIRTY_LOG_PAGE_SIZE, usize::MAX));
        let mut bytes = [0u8; 2];
        bm.read_bytes(0, &mut bytes).unwrap();
        assert_eq!(bytes[0], 0);
        assert_eq!(bytes[1], 0b1100_0000); // pages 14 and 15

        // Spanning from byte 0 past end of bitmap clamps cleanly.
        assert!(bm.mark_dirty(0, usize::MAX));
        bm.read_bytes(0, &mut bytes).unwrap();
        assert_eq!(bytes, [0xff, 0xff]);

        // read_bytes bounds checks.
        assert!(bm.read_bytes(1, &mut [0u8; 2]).is_err());
        assert!(bm.read_bytes(usize::MAX, &mut [0u8; 1]).is_err());
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    #[test]
    fn dirty_bitmap_from_file_validation() {
        use std::io::Seek;
        use std::io::SeekFrom;
        use std::io::Write;

        use base::linux::MemfdSeals;
        use base::linux::SharedMemoryLinux;
        use base::SafeDescriptor;

        // Reject 0-byte size.
        let mut tmp = tempfile::tempfile().unwrap();
        tmp.write_all(&[0u8; 8192]).unwrap();
        assert!(matches!(
            DirtyBitmap::from_file(&tmp, 0, 0),
            Err(DirtyLogError::InvalidBitmapSize(0))
        ));

        // Reject offset + size overflow.
        assert!(matches!(
            DirtyBitmap::from_file(&tmp, u64::MAX, 1),
            Err(DirtyLogError::OffsetOverflow { .. })
        ));

        // Reject truncated file (0-byte file and short file).
        let empty = tempfile::tempfile().unwrap();
        assert!(matches!(
            DirtyBitmap::from_file(&empty, 0, 4096),
            Err(DirtyLogError::BitmapFileTooSmall {
                file_len: 0,
                required: 4096
            })
        ));
        assert!(matches!(
            DirtyBitmap::from_file(&tmp, 4096, 4097),
            Err(DirtyLogError::BitmapFileTooSmall {
                file_len: 8192,
                required: 8193
            })
        ));

        // Valid mapping with non-zero offset preserves file stream position.
        tmp.seek(SeekFrom::Start(123)).unwrap();
        let bm = DirtyBitmap::from_file(&tmp, 4096, 4096).unwrap();
        assert_eq!(tmp.stream_position().unwrap(), 123);
        assert!(bm.mark_dirty(0, 4096));
        assert!(bm.is_page_dirty(0));

        // Reject F_SEAL_WRITE memfd.
        let mut shm = SharedMemory::new("sealed_write", 4096).unwrap();
        let mut seals = MemfdSeals::new();
        seals.set_write_seal();
        shm.add_seals(seals).unwrap();
        let sealed_file: std::fs::File = SafeDescriptor::from(shm).into();
        assert!(matches!(
            DirtyBitmap::from_file(&sealed_file, 0, 4096),
            Err(DirtyLogError::InvalidBitmapFile(_))
        ));

        // Reject F_SEAL_FUTURE_WRITE memfd (kernel rejects MAP_SHARED|PROT_WRITE during mmap,
        // or post-map F_GET_SEALS catches a concurrent seal).
        let mut shm2 = SharedMemory::new("sealed_future_write", 4096).unwrap();
        let mut seals2 = MemfdSeals::new();
        seals2.set_future_write_seal();
        shm2.add_seals(seals2).unwrap();
        let sealed_file2: std::fs::File = SafeDescriptor::from(shm2).into();
        assert!(matches!(
            DirtyBitmap::from_file(&sealed_file2, 0, 4096),
            Err(DirtyLogError::MappingFailed(_) | DirtyLogError::InvalidBitmapFile(_))
        ));
    }

    #[test]
    fn dirty_log_vring_and_event_signaling() {
        let log = DirtyLog::new();
        assert!(!log.is_enabled());
        assert!(!log.has_bitmap());

        let (bm, shm) = DirtyBitmap::new_shm(16).unwrap();
        let evt = Event::new().unwrap();
        let evt_wait = evt.try_clone().unwrap();
        log.set_log_event(Some(evt));
        log.set_bitmap(bm).unwrap();

        // With log_all_enabled == false, has_bitmap is true and is_enabled is false.
        assert!(log.has_bitmap());
        assert!(!log.is_enabled());

        // General mark_dirty_slow does nothing while log_all_enabled == false.
        log.mark_dirty_slow(0, 4096);
        assert_eq!(read_shm_bytes(&shm, 16)[0], 0);
        assert_eq!(
            evt_wait.wait_timeout(Duration::from_millis(0)).unwrap(),
            EventWaitResult::TimedOut
        );

        // mark_vring_dirty marks the bitmap and signals the log event even with LOG_ALL clear.
        log.mark_vring_dirty(3 * DIRTY_LOG_PAGE_SIZE, 64);
        assert_eq!(read_shm_bytes(&shm, 16)[0], 1 << 3);
        assert_eq!(
            evt_wait.wait_timeout(Duration::from_millis(100)).unwrap(),
            EventWaitResult::Signaled
        );

        // Enable log_all and verify general writes mark and signal.
        log.set_log_all_enabled(true).unwrap();
        assert!(log.is_enabled());
        log.mark_dirty_slow(5 * DIRTY_LOG_PAGE_SIZE, 16);
        assert_eq!(read_shm_bytes(&shm, 16)[0], (1 << 3) | (1 << 5));
        assert_eq!(
            evt_wait.wait_timeout(Duration::from_millis(100)).unwrap(),
            EventWaitResult::Signaled
        );

        // clear() disables both gates and drops bitmap/event.
        log.clear();
        assert!(!log.is_enabled());
        assert!(!log.has_bitmap());
        log.mark_vring_dirty(0, 4096);
        assert_eq!(read_shm_bytes(&shm, 16)[0], (1 << 3) | (1 << 5));
    }

    #[test]
    fn dirty_log_concurrent_swap_stress() {
        const NUM_THREADS: usize = 4;
        const PAGES_PER_THREAD: usize = 256;
        const TOTAL_PAGES: usize = NUM_THREADS * PAGES_PER_THREAD;
        const BITMAP_BYTES: usize = TOTAL_PAGES / 8;
        const NUM_SWAPS: usize = 200;

        let log = Arc::new(DirtyLog::new());
        let (init_bm, mut current_shm) = DirtyBitmap::new_shm(BITMAP_BYTES).unwrap();
        log.set_bitmap(init_bm).unwrap();
        log.set_log_all_enabled(true).unwrap();

        let start_barrier = Arc::new(Barrier::new(NUM_THREADS + 1));
        let done = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::with_capacity(NUM_THREADS);

        for tid in 0..NUM_THREADS {
            let log = Arc::clone(&log);
            let barrier = Arc::clone(&start_barrier);
            let done = Arc::clone(&done);
            handles.push(thread::spawn(move || {
                barrier.wait();
                // Guarantee every page in this thread's stripe is written at least once,
                // and keep writing until all swaps complete.
                let mut iter = 0usize;
                while iter < PAGES_PER_THREAD || !done.load(Ordering::Acquire) {
                    let page = tid * PAGES_PER_THREAD + (iter % PAGES_PER_THREAD);
                    let gpa = (page as u64) * DIRTY_LOG_PAGE_SIZE;
                    if log.is_enabled() {
                        log.mark_dirty_slow(gpa, 8);
                    }
                    iter += 1;
                }
            }));
        }

        start_barrier.wait();

        let mut retired: Vec<(SharedMemory, Vec<u8>)> = Vec::with_capacity(NUM_SWAPS);
        for _ in 0..NUM_SWAPS {
            let (next_bm, next_shm) = DirtyBitmap::new_shm(BITMAP_BYTES).unwrap();
            log.set_bitmap(next_bm).unwrap();
            // Snapshot the retired bitmap immediately after `set_bitmap` returns.
            let snapshot = read_shm_bytes(&current_shm, BITMAP_BYTES);
            retired.push((current_shm, snapshot));
            current_shm = next_shm;
            thread::yield_now();
        }

        done.store(true, Ordering::Release);
        for handle in handles {
            handle.join().unwrap();
        }

        // Verify zero post-swap writes into any retired bitmap, and OR all snapshots together.
        let mut union = vec![0u8; BITMAP_BYTES];
        for (old_shm, before) in &retired {
            let after = read_shm_bytes(old_shm, BITMAP_BYTES);
            assert_eq!(
                &after, before,
                "post-swap write observed in retired DirtyBitmap"
            );
            for (u, &b) in union.iter_mut().zip(before.iter()) {
                *u |= b;
            }
        }
        let final_bytes = read_shm_bytes(&current_shm, BITMAP_BYTES);
        for (u, &b) in union.iter_mut().zip(final_bytes.iter()) {
            *u |= b;
        }

        // Every page across all 4 stripes must be covered in the union of all bitmaps.
        assert_eq!(
            union,
            vec![0xffu8; BITMAP_BYTES],
            "missing dirty bits across concurrent SET_LOG_BASE swaps"
        );
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    #[test]
    fn pagemap_dirty_tracker_shadow_oracle() {
        use std::collections::BTreeSet;
        use std::io::Write;
        use std::os::unix::io::AsRawFd;

        use cros_async::BackingMemory;
        use cros_async::MemRegion;

        // 640 pages (2.5 MiB) so scattered writes on every even page exceed the 256-entry
        // `PAGEMAP_SCAN` output buffer and exercise the `walk_end` continuation loop.
        const NUM_PAGES: usize = 640;
        const MEM_SIZE: u64 = (NUM_PAGES as u64) * DIRTY_LOG_PAGE_SIZE;
        const BITMAP_BYTES: usize = NUM_PAGES / 8;

        let dirty_log = Arc::new(DirtyLog::new());
        let (bm, shm) = DirtyBitmap::new_shm(BITMAP_BYTES).unwrap();
        dirty_log.set_bitmap(bm).unwrap();
        dirty_log.set_log_all_enabled(true).unwrap();

        let gm = GuestMemory::new(&[(GuestAddress(0), MEM_SIZE)])
            .unwrap()
            .with_dirty_log(Arc::clone(&dirty_log));

        let tracker = match PagemapDirtyTracker::new(&gm) {
            Ok(t) => t,
            Err(PagemapError::Unsupported) => return,
            Err(e) => panic!("unexpected PagemapDirtyTracker error: {e}"),
        };

        // 1. Read-only faults on unpopulated pages must stay clean.
        for page in (0..NUM_PAGES).step_by(7) {
            let val: u64 = gm
                .read_obj_from_addr(GuestAddress((page as u64) * DIRTY_LOG_PAGE_SIZE))
                .unwrap();
            assert_eq!(val, 0);
        }
        let hw_after_reads = tracker.harvest_and_rearm().unwrap();
        assert!(
            hw_after_reads.is_empty(),
            "read-only faults unexpectedly marked pages dirty: {hw_after_reads:?}"
        );

        // 2. Scattered writes exceeding 256 disjoint regions (300 disjoint even pages) via CPU
        // writes + `preadv` + `BackingMemory::mark_dirty`.
        let mut expected_pages = BTreeSet::new();
        for i in 0..300usize {
            let page = i * 2;
            let gpa = GuestAddress((page as u64) * DIRTY_LOG_PAGE_SIZE + 16);
            gm.write_obj_at_addr(0xdead_beef_u64, gpa).unwrap();
            expected_pages.insert(page as u64);
        }

        // Also perform a kernel `preadv` into an odd page (page 601) and mark via BackingMemory.
        let mut tmp = tempfile::tempfile().unwrap();
        tmp.write_all(&[0xab_u8; 128]).unwrap();
        let preadv_page = 601u64;
        let preadv_region = MemRegion {
            offset: preadv_page * DIRTY_LOG_PAGE_SIZE,
            len: 128,
        };
        let vslice = gm.get_volatile_slice(preadv_region).unwrap();
        let iov = libc::iovec {
            iov_base: vslice.as_mut_ptr() as *mut libc::c_void,
            iov_len: vslice.size(),
        };
        // SAFETY: `tmp` is a valid FD and `iov` points to a valid writable guest-memory slice.
        let n = unsafe { libc::preadv(tmp.as_raw_fd(), &iov, 1, 0) };
        assert_eq!(n, 128);
        gm.mark_dirty(GuestAddress(preadv_region.offset), preadv_region.len);
        expected_pages.insert(preadv_page);

        let hw_ranges = tracker.harvest_and_rearm().unwrap();
        let mut hw_pages = BTreeSet::new();
        for range in hw_ranges {
            let mut addr = range.start;
            while addr < range.end {
                hw_pages.insert(addr / DIRTY_LOG_PAGE_SIZE);
                addr += DIRTY_LOG_PAGE_SIZE;
            }
        }

        // Every expected page must be observed by the hardware tracker (including >256
        // continuation).
        assert_eq!(hw_pages, expected_pages);

        // Every hardware-written page must be set in the software DirtyBitmap.
        let sw_bytes = read_shm_bytes(&shm, BITMAP_BYTES);
        let mut sw_pages = BTreeSet::new();
        for (byte_idx, &byte) in sw_bytes.iter().enumerate() {
            for bit in 0..8 {
                if (byte & (1 << bit)) != 0 {
                    sw_pages.insert((byte_idx * 8 + bit) as u64);
                }
            }
        }
        assert!(
            hw_pages.is_subset(&sw_pages),
            "hardware dirty pages not covered by software DirtyBitmap"
        );
        assert_eq!(sw_pages, expected_pages);

        // 3. After re-arming with no further writes, a second harvest must be empty.
        assert!(tracker.harvest_and_rearm().unwrap().is_empty());
    }
}
