// Copyright 2026 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::fs::File;
use std::io;
use std::mem;
use std::ops::Range;
use std::os::unix::io::FromRawFd;
use std::os::unix::io::RawFd;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use base::ioctl_ior_nr;
use base::ioctl_iowr_nr;
use base::ioctl_with_mut_ref;
use base::ioctl_with_ref;
use base::pagesize;

use crate::dirty_log::PagemapError;
use crate::dirty_log::DIRTY_LOG_PAGE_SIZE;
use crate::GuestMemory;

const MEMBARRIER_CMD_PRIVATE_EXPEDITED: libc::c_int = 1 << 3;
const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED: libc::c_int = 1 << 4;

const UFFD_API: u64 = 0xAA;
const UFFDIO: u32 = 0xAA;
const UFFD_USER_MODE_ONLY: libc::c_int = 1;

const UFFD_FEATURE_WP_HUGETLBFS_SHMEM: u64 = 1 << 12;
const UFFD_FEATURE_WP_UNPOPULATED: u64 = 1 << 13;
const UFFD_FEATURE_WP_ASYNC: u64 = 1 << 15;
const REQUIRED_UFFD_FEATURES: u64 =
    UFFD_FEATURE_WP_ASYNC | UFFD_FEATURE_WP_HUGETLBFS_SHMEM | UFFD_FEATURE_WP_UNPOPULATED;

const UFFDIO_REGISTER_MODE_WP: u64 = 1 << 1;

const PROCFS_IOCTL_MAGIC: u32 = b'f' as u32;
const PAGE_IS_WRITTEN: u64 = 1 << 1;
const PM_SCAN_WP_MATCHING: u64 = 1 << 0;
const PM_SCAN_CHECK_WPASYNC: u64 = 1 << 1;

#[repr(C)]
#[derive(Default)]
struct UffdioApi {
    api: u64,
    features: u64,
    ioctls: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UffdioRange {
    start: u64,
    len: u64,
}

#[repr(C)]
#[derive(Default)]
struct UffdioRegister {
    range: UffdioRange,
    mode: u64,
    ioctls: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PageRegion {
    start: u64,
    end: u64,
    categories: u64,
}

#[repr(C)]
#[derive(Default)]
struct PmScanArg {
    size: u64,
    flags: u64,
    start: u64,
    end: u64,
    walk_end: u64,
    vec: u64,
    vec_len: u64,
    max_pages: u64,
    category_inverted: u64,
    category_mask: u64,
    category_anyof_mask: u64,
    return_mask: u64,
}

ioctl_iowr_nr!(UFFDIO_API, UFFDIO, 0x3f, UffdioApi);
ioctl_iowr_nr!(UFFDIO_REGISTER, UFFDIO, 0x00, UffdioRegister);
ioctl_ior_nr!(UFFDIO_UNREGISTER, UFFDIO, 0x01, UffdioRange);
ioctl_iowr_nr!(PAGEMAP_SCAN, PROCFS_IOCTL_MAGIC, 16, PmScanArg);

/// Issues a process-wide `MEMBARRIER_CMD_PRIVATE_EXPEDITED` barrier to pair with the
/// compiler-only fences on the worker fast path.
pub(crate) fn synchronize_workers() -> io::Result<()> {
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    if !REGISTERED.load(Ordering::Acquire) {
        // SAFETY: `SYS_membarrier` takes `(cmd, flags)` with `flags == 0`.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_membarrier,
                MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED,
                0 as libc::c_uint,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        REGISTERED.store(true, Ordering::Release);
    }

    // SAFETY: `SYS_membarrier` takes `(cmd, flags)` with `flags == 0`.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_membarrier,
            MEMBARRIER_CMD_PRIVATE_EXPEDITED,
            0 as libc::c_uint,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[derive(Debug)]
struct TrackedRegion {
    host_addr: u64,
    size: u64,
    guest_base: u64,
}

/// Linux 6.7+ `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` 4 KiB-page shadow dirty-page tracker for
/// quiesced tests.
#[derive(Debug)]
pub struct PagemapDirtyTracker {
    pagemap: File,
    uffd: File,
    regions: Vec<TrackedRegion>,
    // Keep the guest memory mappings alive until after `Drop` unregisters every range.
    _mem: GuestMemory,
}

impl PagemapDirtyTracker {
    /// Creates a new `PagemapDirtyTracker` monitoring all writable regions of `mem`.
    ///
    /// Returns `Err(PagemapError::Unsupported)` if the host page size is not 4 KiB or the kernel
    /// does not support `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN`.
    pub fn new(mem: &GuestMemory) -> Result<Self, PagemapError> {
        if pagesize() != DIRTY_LOG_PAGE_SIZE as usize {
            return Err(PagemapError::Unsupported);
        }

        let pagemap = File::open("/proc/self/pagemap").map_err(PagemapError::Io)?;

        // SAFETY: `SYS_userfaultfd` takes a single `c_int` flags argument and returns a new FD or
        // -1.
        let mut fd = unsafe {
            libc::syscall(
                libc::SYS_userfaultfd,
                libc::O_CLOEXEC | libc::O_NONBLOCK | UFFD_USER_MODE_ONLY,
            )
        };
        if fd < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
            // SAFETY: `SYS_userfaultfd` takes a single `c_int` flags argument.
            fd =
                unsafe { libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC | libc::O_NONBLOCK) };
        }
        if fd < 0 {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOSYS | libc::EPERM | libc::EACCES | libc::EINVAL) => {
                    Err(PagemapError::Unsupported)
                }
                _ => Err(PagemapError::Io(err)),
            };
        }
        // SAFETY: `fd` is a freshly created valid FD owned exclusively by this function.
        let uffd = unsafe { File::from_raw_fd(fd as RawFd) };

        let mut api = UffdioApi {
            api: UFFD_API,
            features: REQUIRED_UFFD_FEATURES,
            ioctls: 0,
        };
        // SAFETY: `uffd` is a valid userfaultfd FD and `api` is properly initialized.
        let ret = unsafe { ioctl_with_mut_ref(&uffd, UFFDIO_API, &mut api) };
        if ret < 0 {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::EINVAL | libc::ENOSYS | libc::ENOTTY) => Err(PagemapError::Unsupported),
                _ => Err(PagemapError::Io(err)),
            };
        }
        if (api.features & REQUIRED_UFFD_FEATURES) != REQUIRED_UFFD_FEATURES {
            return Err(PagemapError::Unsupported);
        }

        let mut tracker = Self {
            pagemap,
            uffd,
            regions: Vec::new(),
            _mem: mem.clone(),
        };

        for region in mem.regions() {
            if region.size == 0 {
                continue;
            }
            if let Some(file_backed) = &region.options.file_backed {
                if !file_backed.writable {
                    continue;
                }
            }

            // Disable transparent hugepages on tracked regions so PAGEMAP_SCAN tracks at 4 KiB
            // granularity without THP collapsing/promotion noise.
            // SAFETY: `region.host_addr..+region.size` is a valid mapping held alive by `_mem`.
            let ret = unsafe {
                libc::madvise(
                    region.host_addr as *mut libc::c_void,
                    region.size,
                    libc::MADV_NOHUGEPAGE,
                )
            };
            if ret < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINVAL) {
                    return Err(PagemapError::Io(err));
                }
            }

            let host_addr = region.host_addr as u64;
            let size = region.size as u64;
            let end = host_addr
                .checked_add(size)
                .ok_or_else(|| PagemapError::Io(io::Error::from_raw_os_error(libc::EOVERFLOW)))?;

            let mut reg = UffdioRegister {
                range: UffdioRange {
                    start: host_addr,
                    len: size,
                },
                mode: UFFDIO_REGISTER_MODE_WP,
                ioctls: 0,
            };
            // SAFETY: `uffd` is a valid userfaultfd FD and `reg` describes a live mapping in
            // `_mem`.
            let ret = unsafe { ioctl_with_mut_ref(&tracker.uffd, UFFDIO_REGISTER, &mut reg) };
            if ret < 0 {
                let err = io::Error::last_os_error();
                return match err.raw_os_error() {
                    Some(libc::EINVAL | libc::ENOSYS | libc::ENOTTY) => {
                        Err(PagemapError::Unsupported)
                    }
                    _ => Err(PagemapError::Io(err)),
                };
            }

            tracker.regions.push(TrackedRegion {
                host_addr,
                size,
                guest_base: region.guest_addr.0,
            });

            // Arm initial write-protection with all category masks zero so unpopulated PTE holes
            // receive `PTE_MARKER_UFFD_WP` markers too.
            let mut walk_start = host_addr;
            while walk_start < end {
                let mut arg = PmScanArg {
                    size: mem::size_of::<PmScanArg>() as u64,
                    flags: PM_SCAN_WP_MATCHING | PM_SCAN_CHECK_WPASYNC,
                    start: walk_start,
                    end,
                    walk_end: 0,
                    vec: 0,
                    vec_len: 0,
                    max_pages: 0,
                    category_inverted: 0,
                    category_mask: 0,
                    category_anyof_mask: 0,
                    return_mask: 0,
                };
                // SAFETY: `pagemap` is a valid `/proc/self/pagemap` FD and `arg` is valid.
                let ret = unsafe { ioctl_with_mut_ref(&tracker.pagemap, PAGEMAP_SCAN, &mut arg) };
                if ret < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return match err.raw_os_error() {
                        Some(libc::ENOTTY | libc::ENOSYS | libc::EINVAL) => {
                            Err(PagemapError::Unsupported)
                        }
                        _ => Err(PagemapError::Io(err)),
                    };
                }
                if arg.walk_end == 0 || arg.walk_end <= walk_start {
                    break;
                }
                walk_start = arg.walk_end;
            }
        }

        Ok(tracker)
    }

    /// Harvests all guest physical address ranges written since construction or the previous call,
    /// atomically re-arming async write protection on each scanned page.
    pub fn harvest_and_rearm(&self) -> io::Result<Vec<Range<u64>>> {
        let mut dirty_ranges = Vec::new();
        let mut buf = [PageRegion::default(); 256];

        for region in &self.regions {
            let region_end = region.host_addr + region.size;
            let mut walk_start = region.host_addr;
            while walk_start < region_end {
                let mut arg = PmScanArg {
                    size: mem::size_of::<PmScanArg>() as u64,
                    flags: PM_SCAN_WP_MATCHING | PM_SCAN_CHECK_WPASYNC,
                    start: walk_start,
                    end: region_end,
                    walk_end: 0,
                    vec: buf.as_mut_ptr() as u64,
                    vec_len: buf.len() as u64,
                    max_pages: 0,
                    category_inverted: 0,
                    category_mask: PAGE_IS_WRITTEN,
                    category_anyof_mask: 0,
                    return_mask: PAGE_IS_WRITTEN,
                };
                // SAFETY: `pagemap` is valid and `buf` is writable for `buf.len()` `PageRegion`s.
                let ret = unsafe { ioctl_with_mut_ref(&self.pagemap, PAGEMAP_SCAN, &mut arg) };
                if ret < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return Err(err);
                }

                let n = ret as usize;
                for entry in &buf[..n.min(buf.len())] {
                    if entry.start >= region.host_addr
                        && entry.end <= region_end
                        && entry.start < entry.end
                    {
                        let gpa_start = region.guest_base + (entry.start - region.host_addr);
                        let gpa_end = region.guest_base + (entry.end - region.host_addr);
                        dirty_ranges.push(gpa_start..gpa_end);
                    }
                }

                if arg.walk_end == 0 || (n == 0 && arg.walk_end <= walk_start) {
                    break;
                }
                if arg.walk_end <= walk_start {
                    break;
                }
                walk_start = arg.walk_end;
            }
        }

        Ok(dirty_ranges)
    }
}

impl Drop for PagemapDirtyTracker {
    fn drop(&mut self) {
        for region in &self.regions {
            let range = UffdioRange {
                start: region.host_addr,
                len: region.size,
            };
            // SAFETY: `uffd` is valid and `range` was registered against mappings kept alive by
            // `_mem`, which is dropped only after `Drop::drop` finishes.
            let _ = unsafe { ioctl_with_ref(&self.uffd, UFFDIO_UNREGISTER, &range) };
        }
    }
}
