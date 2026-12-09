// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Asynchronous disk image helpers.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base::AsRawDescriptors;
use base::FileAllocate;
use base::FileSetLen;
use base::FileSync;
use base::PunchHole;
use base::RawDescriptor;
use base::WriteZeroesAt;
use cros_async::BackingMemory;
use cros_async::BlockingPool;
use cros_async::Executor;
use cros_async::IoOptions;

use crate::AsyncDisk;
use crate::DiskFile;
use crate::DiskGetLen;
use crate::Error;
use crate::Result;

/// Async wrapper around a non-async `DiskFile` using a `BlockingPool`.
///
/// This is meant to be a transitional type, not a long-term solution for async disk support. Disk
/// formats should be migrated to support async instead (b/219595052).
pub struct AsyncDiskFileWrapper<T: DiskFile + Send> {
    blocking_pool: BlockingPool,
    inner: Arc<T>,
}

impl<T: DiskFile + Send> AsyncDiskFileWrapper<T> {
    #[allow(dead_code)] // Only used if qcow or android-sparse features are enabled
    pub fn new(disk_file: T, _ex: &Executor) -> Self {
        Self {
            blocking_pool: BlockingPool::new(1, Duration::from_secs(10)),
            inner: Arc::new(disk_file),
        }
    }
}

impl<T: DiskFile + Send> DiskGetLen for AsyncDiskFileWrapper<T> {
    fn get_len(&self) -> io::Result<u64> {
        self.inner.get_len()
    }
}

impl<T: DiskFile + Send + FileSetLen> FileSetLen for AsyncDiskFileWrapper<T> {
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
}

impl<T: DiskFile + Send + FileAllocate> FileAllocate for AsyncDiskFileWrapper<T> {
    fn allocate(&self, offset: u64, len: u64) -> io::Result<()> {
        self.inner.allocate(offset, len)
    }
}

impl<T: DiskFile + Send> AsRawDescriptors for AsyncDiskFileWrapper<T> {
    fn as_raw_descriptors(&self) -> Vec<RawDescriptor> {
        self.inner.as_raw_descriptors()
    }
}

pub trait DiskFlush {
    /// Flush intermediary buffers and/or dirty state to file. fsync not required.
    fn flush(&self) -> io::Result<()>;
}

#[async_trait(?Send)]
impl<
        T: 'static
            + DiskFile
            + DiskFlush
            + Send
            + Sync
            + FileAllocate
            + FileSetLen
            + FileSync
            + PunchHole
            + WriteZeroesAt,
    > AsyncDisk for AsyncDiskFileWrapper<T>
{
    async fn flush(&self) -> Result<()> {
        let inner_clone = self.inner.clone();
        self.blocking_pool
            .spawn(move || inner_clone.flush().map_err(Error::IoFlush))
            .await
    }

    async fn fsync(&self) -> Result<()> {
        let inner_clone = self.inner.clone();
        self.blocking_pool
            .spawn(move || inner_clone.fsync().map_err(Error::IoFsync))
            .await
    }

    async fn fdatasync(&self) -> Result<()> {
        let inner_clone = self.inner.clone();
        self.blocking_pool
            .spawn(move || inner_clone.fdatasync().map_err(Error::IoFdatasync))
            .await
    }

    async fn read_to_mem<'a>(
        &'a self,
        mut file_offset: u64,
        mem: Arc<dyn BackingMemory + Send + Sync>,
        mem_offsets: cros_async::MemRegionIter<'a>,
        _options: IoOptions,
    ) -> Result<usize> {
        let inner_clone = self.inner.clone();
        let mem_offsets: Vec<cros_async::MemRegion> = mem_offsets.collect();
        self.blocking_pool
            .spawn(move || {
                let mut size = 0;
                for region in mem_offsets {
                    let mem_slice = mem.get_volatile_slice(region).unwrap();
                    match inner_clone.read_at_volatile(mem_slice, file_offset) {
                        Ok(bytes_read) => {
                            mem.mark_dirty(cros_async::MemRegion {
                                offset: region.offset,
                                len: bytes_read,
                            });
                            size += bytes_read;
                            if bytes_read < mem_slice.size() {
                                break;
                            }
                            file_offset += bytes_read as u64;
                        }
                        Err(e) => {
                            mem.mark_dirty(region);
                            return Err(Error::ReadingData(e));
                        }
                    }
                }
                Ok(size)
            })
            .await
    }

    async fn write_from_mem<'a>(
        &'a self,
        mut file_offset: u64,
        mem: Arc<dyn BackingMemory + Send + Sync>,
        mem_offsets: cros_async::MemRegionIter<'a>,
        _options: IoOptions,
    ) -> Result<usize> {
        let inner_clone = self.inner.clone();
        let mem_offsets: Vec<cros_async::MemRegion> = mem_offsets.collect();
        self.blocking_pool
            .spawn(move || {
                let mut size = 0;
                for region in mem_offsets {
                    let mem_slice = mem.get_volatile_slice(region).unwrap();
                    let bytes_written = inner_clone
                        .write_at_volatile(mem_slice, file_offset)
                        .map_err(Error::ReadingData)?;
                    size += bytes_written;
                    if bytes_written < mem_slice.size() {
                        break;
                    }
                    file_offset += bytes_written as u64;
                }
                Ok(size)
            })
            .await
    }

    async fn punch_hole(&self, file_offset: u64, length: u64) -> Result<()> {
        let inner_clone = self.inner.clone();
        self.blocking_pool
            .spawn(move || {
                inner_clone
                    .punch_hole(file_offset, length)
                    .map_err(Error::IoPunchHole)
            })
            .await
    }

    async fn write_zeroes_at(&self, file_offset: u64, length: u64) -> Result<()> {
        let inner_clone = self.inner.clone();
        self.blocking_pool
            .spawn(move || {
                inner_clone
                    .write_zeroes_all_at(file_offset, length as usize)
                    .map_err(Error::WriteZeroes)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use cros_async::MemRegion;
    use cros_async::MemRegionIter;
    use sync::Mutex;

    use super::*;

    struct TrackingMem {
        inner: cros_async::VecIoWrapper,
        dirty: Mutex<Vec<MemRegion>>,
    }

    // SAFETY: delegates `get_volatile_slice` directly to `VecIoWrapper`.
    unsafe impl BackingMemory for TrackingMem {
        fn get_volatile_slice(
            &self,
            mem_range: MemRegion,
        ) -> cros_async::mem::Result<base::VolatileSlice> {
            self.inner.get_volatile_slice(mem_range)
        }

        fn mark_dirty(&self, mem_range: MemRegion) {
            self.dirty.lock().push(mem_range);
        }
    }

    #[derive(Debug)]
    struct TestFileDisk(std::fs::File);

    impl DiskGetLen for TestFileDisk {
        fn get_len(&self) -> io::Result<u64> {
            self.0.get_len()
        }
    }

    impl FileSetLen for TestFileDisk {
        fn set_len(&self, len: u64) -> io::Result<()> {
            self.0.set_len(len)
        }
    }

    impl FileAllocate for TestFileDisk {
        fn allocate(&self, offset: u64, len: u64) -> io::Result<()> {
            self.0.allocate(offset, len)
        }
    }

    impl FileSync for TestFileDisk {
        fn fsync(&self) -> io::Result<()> {
            self.0.fsync()
        }
        fn fdatasync(&self) -> io::Result<()> {
            self.0.fdatasync()
        }
    }

    impl PunchHole for TestFileDisk {
        fn punch_hole(&self, offset: u64, length: u64) -> io::Result<()> {
            self.0.punch_hole(offset, length)
        }
    }

    impl WriteZeroesAt for TestFileDisk {
        fn write_zeroes_at(&self, offset: u64, length: usize) -> io::Result<usize> {
            self.0.write_zeroes_at(offset, length)
        }
    }

    impl DiskFlush for TestFileDisk {
        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    impl AsRawDescriptors for TestFileDisk {
        fn as_raw_descriptors(&self) -> Vec<RawDescriptor> {
            self.0.as_raw_descriptors()
        }
    }

    impl base::FileReadWriteAtVolatile for TestFileDisk {
        fn read_at_volatile(&self, slice: base::VolatileSlice, offset: u64) -> io::Result<usize> {
            self.0.read_at_volatile(slice, offset)
        }

        fn write_at_volatile(&self, slice: base::VolatileSlice, offset: u64) -> io::Result<usize> {
            self.0.write_at_volatile(slice, offset)
        }
    }

    impl crate::ToAsyncDisk for TestFileDisk {
        fn to_async_disk(self: Box<Self>, ex: &Executor) -> Result<Box<dyn AsyncDisk>> {
            Ok(Box::new(AsyncDiskFileWrapper::new(*self, ex)))
        }
    }

    impl DiskFile for TestFileDisk {}

    #[derive(Debug)]
    struct FailingDisk;

    impl DiskGetLen for FailingDisk {
        fn get_len(&self) -> io::Result<u64> {
            Ok(4096)
        }
    }

    impl FileSetLen for FailingDisk {
        fn set_len(&self, _len: u64) -> io::Result<()> {
            Ok(())
        }
    }

    impl FileAllocate for FailingDisk {
        fn allocate(&self, _offset: u64, _len: u64) -> io::Result<()> {
            Ok(())
        }
    }

    impl FileSync for FailingDisk {
        fn fsync(&self) -> io::Result<()> {
            Ok(())
        }
        fn fdatasync(&self) -> io::Result<()> {
            Ok(())
        }
    }

    impl PunchHole for FailingDisk {
        fn punch_hole(&self, _offset: u64, _length: u64) -> io::Result<()> {
            Ok(())
        }
    }

    impl WriteZeroesAt for FailingDisk {
        fn write_zeroes_at(&self, _offset: u64, _length: usize) -> io::Result<usize> {
            Ok(0)
        }
    }

    impl DiskFlush for FailingDisk {
        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    impl AsRawDescriptors for FailingDisk {
        fn as_raw_descriptors(&self) -> Vec<RawDescriptor> {
            Vec::new()
        }
    }

    impl base::FileReadWriteAtVolatile for FailingDisk {
        fn read_at_volatile(&self, _slice: base::VolatileSlice, _offset: u64) -> io::Result<usize> {
            Err(io::Error::other("injected read error"))
        }

        fn write_at_volatile(
            &self,
            _slice: base::VolatileSlice,
            _offset: u64,
        ) -> io::Result<usize> {
            Ok(0)
        }
    }

    impl crate::ToAsyncDisk for FailingDisk {
        fn to_async_disk(self: Box<Self>, ex: &Executor) -> Result<Box<dyn AsyncDisk>> {
            Ok(Box::new(AsyncDiskFileWrapper::new(*self, ex)))
        }
    }

    impl DiskFile for FailingDisk {}

    #[test]
    fn async_disk_file_wrapper_read_to_mem_marks_dirty() {
        let ex = Executor::new().unwrap();

        // Short read across multiple regions marks exact read prefixes only.
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"abcdef").unwrap();
        let wrapper = AsyncDiskFileWrapper::new(TestFileDisk(file), &ex);
        let mem = Arc::new(TrackingMem {
            inner: cros_async::VecIoWrapper::from(vec![0u8; 4096]),
            dirty: Mutex::new(Vec::new()),
        });
        let regions = [
            MemRegion { offset: 16, len: 4 },
            MemRegion { offset: 64, len: 8 },
            MemRegion {
                offset: 128,
                len: 8,
            },
        ];
        let n = ex
            .run_until(wrapper.read_to_mem(
                0,
                mem.clone(),
                MemRegionIter::new(&regions),
                IoOptions::default(),
            ))
            .unwrap()
            .unwrap();
        assert_eq!(n, 6);
        assert_eq!(
            *mem.dirty.lock(),
            vec![
                MemRegion { offset: 16, len: 4 },
                MemRegion { offset: 64, len: 2 },
            ]
        );

        // Read error still marks the attempted region dirty.
        let failing = AsyncDiskFileWrapper::new(FailingDisk, &ex);
        let mem_err = Arc::new(TrackingMem {
            inner: cros_async::VecIoWrapper::from(vec![0u8; 4096]),
            dirty: Mutex::new(Vec::new()),
        });
        let err_regions = [MemRegion {
            offset: 32,
            len: 16,
        }];
        let res = ex
            .run_until(failing.read_to_mem(
                0,
                mem_err.clone(),
                MemRegionIter::new(&err_regions),
                IoOptions::default(),
            ))
            .unwrap();
        assert!(res.is_err());
        assert_eq!(
            *mem_err.dirty.lock(),
            vec![MemRegion {
                offset: 32,
                len: 16
            }]
        );
    }
}
