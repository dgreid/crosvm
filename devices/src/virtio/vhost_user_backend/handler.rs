// Copyright 2021 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Library for implementing vhost-user device executables.
//!
//! This crate provides
//! * `VhostUserDevice` trait, which is a collection of methods to handle vhost-user requests, and
//! * `DeviceRequestHandler` struct, which makes a connection to a VMM and starts an event loop.
//!
//! They are expected to be used as follows:
//!
//! 1. Define a struct and implement `VhostUserDevice` for it.
//! 2. Create a `DeviceRequestHandler` with the backend struct.
//! 3. Drive the `DeviceRequestHandler::run` async fn with an executor.
//!
//! ```ignore
//! struct MyBackend {
//!   /* fields */
//! }
//!
//! impl VhostUserDevice for MyBackend {
//!   /* implement methods */
//! }
//!
//! fn main() -> Result<(), Box<dyn Error>> {
//!   let backend = MyBackend { /* initialize fields */ };
//!   let handler = DeviceRequestHandler::new(backend);
//!   let socket = std::path::Path("/path/to/socket");
//!   let ex = cros_async::Executor::new()?;
//!
//!   if let Err(e) = ex.run_until(handler.run(socket, &ex)) {
//!     eprintln!("error happened: {}", e);
//!   }
//!   Ok(())
//! }
//! ```
// Implementation note:
// This code lets us take advantage of the vmm_vhost low level implementation of the vhost user
// protocol. DeviceRequestHandler implements the Backend trait from vmm_vhost, and includes some
// common code for setting up guest memory and managing partially configured vrings.
// DeviceRequestHandler::run watches the vhost-user socket and then calls handle_request() when it
// becomes readable. handle_request() reads and parses the message and then calls one of the
// Backend trait methods. These dispatch back to the supplied VhostUserDevice implementation (this
// is what our devices implement).

pub mod sys;

use std::collections::BTreeMap;
use std::convert::From;
use std::fs::File;
use std::io::BufReader;
use std::io::Write;
use std::num::Wrapping;
#[cfg(any(target_os = "android", target_os = "linux"))]
use std::os::unix::io::AsRawFd;
use std::sync::Arc;

use anyhow::bail;
use anyhow::Context;
#[cfg(any(target_os = "android", target_os = "linux"))]
use base::clear_fd_flags;
use base::error;
use base::trace;
use base::warn;
use base::Event;
use base::Protection;
use base::SafeDescriptor;
use base::SharedMemory;
use base::WorkerThread;
use cros_async::TaskHandle;
use hypervisor::MemCacheType;
use serde::Deserialize;
use serde::Serialize;
use snapshot::AnySnapshot;
use sync::Mutex;
use thiserror::Error as ThisError;
use vm_control::VmMemorySource;
#[cfg(any(target_os = "android", target_os = "linux"))]
use vm_memory::DirtyBitmap;
use vm_memory::DirtyLog;
use vm_memory::GuestAddress;
use vm_memory::GuestMemory;
use vm_memory::MemoryRegion;
use vmm_vhost::message::VhostUserConfigFlags;
use vmm_vhost::message::VhostUserExternalMapMsg;
use vmm_vhost::message::VhostUserGpuMapMsg;
use vmm_vhost::message::VhostUserInflight;
use vmm_vhost::message::VhostUserLog;
use vmm_vhost::message::VhostUserMMap;
use vmm_vhost::message::VhostUserMMapFlags;
use vmm_vhost::message::VhostUserMemoryRegion;
use vmm_vhost::message::VhostUserMigrationPhase;
use vmm_vhost::message::VhostUserProtocolFeatures;
use vmm_vhost::message::VhostUserSingleMemoryRegion;
use vmm_vhost::message::VhostUserTransferDirection;
use vmm_vhost::message::VhostUserVringAddrFlags;
use vmm_vhost::message::VhostUserVringState;
use vmm_vhost::Connection;
use vmm_vhost::Error as VhostError;
use vmm_vhost::Frontend;
use vmm_vhost::FrontendClient;
use vmm_vhost::Result as VhostResult;
use vmm_vhost::VHOST_F_LOG_ALL;
use vmm_vhost::VHOST_USER_F_PROTOCOL_FEATURES;

use crate::virtio::Interrupt;
use crate::virtio::Queue;
use crate::virtio::QueueConfig;
use crate::virtio::SharedMemoryMapper;
use crate::virtio::SharedMemoryRegion;

/// Keeps a mapping from the vmm's virtual addresses to guest addresses.
/// used to translate messages from the vmm to guest offsets.
#[derive(Default)]
pub struct MappingInfo {
    pub vmm_addr: u64,
    pub guest_phys: u64,
    pub size: u64,
}

pub fn vmm_va_to_gpa(maps: &[MappingInfo], vmm_va: u64) -> VhostResult<GuestAddress> {
    for map in maps {
        if vmm_va >= map.vmm_addr && vmm_va < map.vmm_addr + map.size {
            return Ok(GuestAddress(vmm_va - map.vmm_addr + map.guest_phys));
        }
    }
    Err(VhostError::InvalidMessage)
}

/// Trait for vhost-user devices. Analogous to the `VirtioDevice` trait.
///
/// In contrast with [[vmm_vhost::Backend]], which closely matches the vhost-user spec, this trait
/// is designed to follow crosvm conventions for implementing devices.
pub trait VhostUserDevice {
    /// The maximum number of queues that this backend can manage.
    fn max_queue_num(&self) -> usize;

    /// The set of feature bits that this backend supports.
    fn features(&self) -> u64;

    /// Acknowledges that this set of features should be enabled.
    ///
    /// Implementations only need to handle device-specific feature bits; the `DeviceRequestHandler`
    /// framework will manage generic vhost and vring features.
    ///
    /// `DeviceRequestHandler` checks for valid features before calling this function, so the
    /// features in `value` will always be a subset of those advertised by `features()`.
    fn ack_features(&mut self, _value: u64) -> anyhow::Result<()> {
        Ok(())
    }

    /// The set of protocol feature bits that this backend supports.
    fn protocol_features(&self) -> VhostUserProtocolFeatures;

    /// Whether this backend supports `vhost-user` dirty-page logging (`VHOST_F_LOG_ALL` /
    /// `VHOST_USER_PROTOCOL_F_LOG_SHMFD`).
    fn supports_dirty_log(&self) -> bool {
        cfg!(any(target_os = "android", target_os = "linux"))
            && self
                .protocol_features()
                .contains(VhostUserProtocolFeatures::DEVICE_STATE)
    }

    /// Reads this device configuration space at `offset`.
    fn read_config(&self, offset: u64, dst: &mut [u8]);

    /// writes `data` to this device's configuration space at `offset`.
    fn write_config(&self, _offset: u64, _data: &[u8]) {}

    /// Indicates that the backend should start processing requests for virtio queue number `idx`.
    /// This method must not block the current thread so device backends should either spawn an
    /// async task or another thread to handle messages from the Queue.
    fn start_queue(&mut self, idx: usize, queue: Queue, mem: GuestMemory) -> anyhow::Result<()>;

    /// Indicates that the backend should stop processing requests for virtio queue number `idx`.
    /// This method should return the queue passed to `start_queue` for the corresponding `idx`.
    /// This method will only be called for queues that were previously started by `start_queue`.
    fn stop_queue(&mut self, idx: usize) -> anyhow::Result<Queue>;

    /// Resets the vhost-user backend.
    fn reset(&mut self);

    /// Returns the device's shared memory region if present.
    fn get_shared_memory_region(&self) -> Option<SharedMemoryRegion> {
        None
    }

    /// Accepts `VhostBackendReqConnection` to conduct Vhost backend to frontend message
    /// handling.
    ///
    /// This method will be called when `VhostUserProtocolFeatures::BACKEND_REQ` is
    /// negotiated.
    fn set_backend_req_connection(&mut self, _conn: VhostBackendReqConnection) {}

    /// Enter the "suspended device state" described in the vhost-user spec. See the spec for
    /// requirements.
    ///
    /// One reasonably foolproof way to satisfy the requirements is to stop all worker threads.
    ///
    /// Called after a `stop_queue` call if there are no running queues left. Also called soon
    /// after device creation to ensure the device is acting suspended immediately on construction.
    ///
    /// The next `start_queue` call implicitly exits the "suspend device state".
    ///
    /// * Ok(())    => device successfully suspended
    /// * Err(_)    => unrecoverable error
    fn enter_suspended_state(&mut self) -> anyhow::Result<()>;

    /// Snapshot device and return serialized state.
    fn snapshot(&mut self) -> anyhow::Result<AnySnapshot>;

    /// Restore device state from a snapshot.
    fn restore(&mut self, data: AnySnapshot) -> anyhow::Result<()>;

    /// Whether guest memory should be unmapped in forked processes.
    ///
    /// This is intended for use in combination with --protected-vm, where the guest memory can be
    /// dangerous to access. Some systems, e.g. Android, have tools that fork processes and examine
    /// their memory. This flag effectively hides the guest memory from those tools.
    ///
    /// Not compatible with sandboxing.
    fn unmap_guest_memory_on_fork(&self) -> bool {
        false
    }
}

/// A virtio ring entry.
struct Vring {
    // The queue config. This doesn't get mutated by the queue workers.
    queue: QueueConfig,
    doorbell: Option<Interrupt>,
    enabled: bool,
}

impl Vring {
    fn new(max_size: u16, features: u64) -> Self {
        Self {
            queue: QueueConfig::new(max_size, features),
            doorbell: None,
            enabled: false,
        }
    }

    fn reset(&mut self) {
        self.queue.reset();
        self.doorbell = None;
        self.enabled = false;
    }
}

/// Ops for running vhost-user over a stream (i.e. regular protocol).
pub(super) struct VhostUserRegularOps;

impl VhostUserRegularOps {
    pub fn set_mem_table(
        contexts: &[VhostUserMemoryRegion],
        files: Vec<File>,
    ) -> VhostResult<(GuestMemory, Vec<MappingInfo>)> {
        if files.len() != contexts.len() {
            return Err(VhostError::InvalidParam(
                "number of files & contexts was not equal",
            ));
        }

        let mut regions = Vec::with_capacity(files.len());
        for (region, file) in contexts.iter().zip(files.into_iter()) {
            let region = MemoryRegion::new_from_shm(
                region.memory_size,
                GuestAddress(region.guest_phys_addr),
                region.mmap_offset,
                Arc::new(
                    SharedMemory::from_safe_descriptor(
                        SafeDescriptor::from(file),
                        region.memory_size,
                    )
                    .unwrap(),
                ),
            )
            .map_err(|e| {
                error!("failed to create a memory region: {}", e);
                VhostError::InvalidOperation
            })?;
            regions.push(region);
        }
        let guest_mem = GuestMemory::from_regions(regions).map_err(|e| {
            error!("failed to create guest memory: {}", e);
            VhostError::InvalidOperation
        })?;

        let vmm_maps = contexts
            .iter()
            .map(|region| MappingInfo {
                vmm_addr: region.user_addr,
                guest_phys: region.guest_phys_addr,
                size: region.memory_size,
            })
            .collect();
        Ok((guest_mem, vmm_maps))
    }
}

/// An adapter that implements `vmm_vhost::Backend` for any type implementing `VhostUserDevice`.
pub struct DeviceRequestHandler<T: VhostUserDevice> {
    vrings: Vec<Vring>,
    owned: bool,
    vmm_maps: Option<Vec<MappingInfo>>,
    mem: Option<GuestMemory>,
    acked_features: u64,
    has_acked_features: bool,
    acked_protocol_features: VhostUserProtocolFeatures,
    dirty_log: Arc<DirtyLog>,
    backend: T,
    backend_req_connection: Option<VhostBackendReqConnection>,
    // Thread processing active device state FD.
    device_state_thread: Option<DeviceStateThread>,
}

enum DeviceStateThread {
    Save(WorkerThread<Result<(), ciborium::ser::Error<std::io::Error>>>),
    Load(WorkerThread<Result<DeviceRequestHandlerSnapshot, ciborium::de::Error<std::io::Error>>>),
}

#[derive(Serialize, Deserialize)]
pub struct DeviceRequestHandlerSnapshot {
    acked_features: u64,
    acked_protocol_features: u64,
    backend: AnySnapshot,
}

impl<T: VhostUserDevice> DeviceRequestHandler<T> {
    /// Creates a vhost-user handler instance for `backend`.
    pub fn new(mut backend: T) -> Self {
        let mut vrings = Vec::with_capacity(backend.max_queue_num());
        for _ in 0..backend.max_queue_num() {
            vrings.push(Vring::new(Queue::MAX_SIZE, backend.features()));
        }

        // VhostUserDevice implementations must support `enter_suspended_state()`.
        // Call it on startup to ensure it works and to initialize the device in a suspended state.
        backend
            .enter_suspended_state()
            .expect("enter_suspended_state failed on device init");

        DeviceRequestHandler {
            vrings,
            owned: false,
            vmm_maps: None,
            mem: None,
            acked_features: 0,
            has_acked_features: false,
            acked_protocol_features: VhostUserProtocolFeatures::empty(),
            dirty_log: Arc::new(DirtyLog::new()),
            backend,
            backend_req_connection: None,
            device_state_thread: None,
        }
    }

    /// Check if all queues are stopped.
    ///
    /// The device can be suspended with `enter_suspended_state()` only when all queues are stopped.
    fn all_queues_stopped(&self) -> bool {
        self.vrings.iter().all(|vring| !vring.queue.ready())
    }
}

impl<T: VhostUserDevice> Drop for DeviceRequestHandler<T> {
    fn drop(&mut self) {
        for (index, vring) in self.vrings.iter().enumerate() {
            if vring.queue.ready() {
                if let Err(e) = self.backend.stop_queue(index) {
                    error!("Failed to stop queue {} during drop: {:#}", index, e);
                }
            }
        }
    }
}

impl<T: VhostUserDevice> AsRef<T> for DeviceRequestHandler<T> {
    fn as_ref(&self) -> &T {
        &self.backend
    }
}

impl<T: VhostUserDevice> AsMut<T> for DeviceRequestHandler<T> {
    fn as_mut(&mut self) -> &mut T {
        &mut self.backend
    }
}

impl<T: VhostUserDevice> vmm_vhost::Backend for DeviceRequestHandler<T> {
    fn set_owner(&mut self) -> VhostResult<()> {
        if self.owned {
            return Err(VhostError::InvalidOperation);
        }
        self.owned = true;
        Ok(())
    }

    fn reset_owner(&mut self) -> VhostResult<()> {
        self.owned = false;
        self.acked_features = 0;
        self.has_acked_features = false;
        self.dirty_log.clear();
        for vring in &mut self.vrings {
            vring.queue.vring_log().disable();
        }
        self.backend.reset();
        Ok(())
    }

    fn get_features(&mut self) -> VhostResult<u64> {
        let mut features = self.backend.features();
        if self.backend.supports_dirty_log() {
            features |= 1 << VHOST_F_LOG_ALL;
        }
        Ok(features)
    }

    fn set_features(&mut self, features: u64) -> VhostResult<()> {
        if !self.owned {
            return Err(VhostError::InvalidOperation);
        }

        let mut allowed_features = self.backend.features();
        if self.backend.supports_dirty_log() {
            allowed_features |= 1 << VHOST_F_LOG_ALL;
        }
        let unexpected_features = features & !allowed_features;
        if unexpected_features != 0 {
            error!("unexpected set_features {:#x}", unexpected_features);
            return Err(VhostError::InvalidParam("unexpected set_features"));
        }

        let log_all = (features & (1 << VHOST_F_LOG_ALL)) != 0;
        let device_features = features & !(1 << VHOST_F_LOG_ALL);
        let prev_device_features = self.acked_features & !(1 << VHOST_F_LOG_ALL);

        if !self.has_acked_features || device_features != prev_device_features {
            if let Err(e) = self.backend.ack_features(device_features) {
                error!(
                    "failed to acknowledge features 0x{:x}: {}",
                    device_features, e
                );
                return Err(VhostError::InvalidOperation);
            }
        }

        self.dirty_log.set_log_all_enabled(log_all).map_err(|e| {
            error!("failed to update dirty log state: {:#}", e);
            VhostError::BackendInternalError
        })?;

        // If VHOST_USER_F_PROTOCOL_FEATURES has not been negotiated, the ring is initialized in an
        // enabled state.
        // If VHOST_USER_F_PROTOCOL_FEATURES has been negotiated, the ring is initialized in a
        // disabled state.
        // Client must not pass data to/from the backend until ring is enabled by
        // VHOST_USER_SET_VRING_ENABLE with parameter 1, or after it has been disabled by
        // VHOST_USER_SET_VRING_ENABLE with parameter 0.
        if !self.has_acked_features && self.all_queues_stopped() {
            let vring_enabled = device_features & 1 << VHOST_USER_F_PROTOCOL_FEATURES != 0;
            for v in &mut self.vrings {
                v.enabled = vring_enabled;
            }
        }

        self.acked_features = features;
        self.has_acked_features = true;

        Ok(())
    }

    fn get_protocol_features(&mut self) -> VhostResult<VhostUserProtocolFeatures> {
        let mut features = self.backend.protocol_features() | VhostUserProtocolFeatures::REPLY_ACK;
        if self.backend.supports_dirty_log() {
            features |= VhostUserProtocolFeatures::LOG_SHMFD;
        }
        Ok(features)
    }

    fn set_protocol_features(&mut self, features: u64) -> VhostResult<()> {
        let features = match VhostUserProtocolFeatures::from_bits(features) {
            Some(proto_features) => proto_features,
            None => {
                error!(
                    "unsupported bits in VHOST_USER_SET_PROTOCOL_FEATURES: {:#x}",
                    features
                );
                return Err(VhostError::InvalidOperation);
            }
        };
        let supported = self.get_protocol_features()?;
        self.acked_protocol_features = features & supported;
        Ok(())
    }

    fn set_mem_table(
        &mut self,
        contexts: &[VhostUserMemoryRegion],
        files: Vec<File>,
    ) -> VhostResult<()> {
        let (guest_mem, vmm_maps) = VhostUserRegularOps::set_mem_table(contexts, files)?;
        let guest_mem = guest_mem.with_dirty_log(self.dirty_log.clone());
        if self.backend.unmap_guest_memory_on_fork() {
            #[cfg(any(target_os = "android", target_os = "linux"))]
            if let Err(e) = guest_mem.use_dontfork() {
                error!("failed to set MADV_DONTFORK on guest memory: {e:#}");
            }
            #[cfg(not(any(target_os = "android", target_os = "linux")))]
            error!("unmap_guest_memory_on_fork unsupported; skipping");
        }
        self.mem = Some(guest_mem);
        self.vmm_maps = Some(vmm_maps);
        Ok(())
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    fn set_log_base(&mut self, log: &VhostUserLog, file: File) -> VhostResult<()> {
        if !self.backend.supports_dirty_log() {
            return Err(VhostError::InvalidOperation);
        }
        let bitmap =
            DirtyBitmap::from_file(&file, log.mmap_offset, log.mmap_size).map_err(|e| {
                error!(
                    "failed to map dirty log bitmap (offset={:#x}, size={:#x}): {:#}",
                    log.mmap_offset, log.mmap_size, e
                );
                VhostError::InvalidParam("set_log_base: invalid dirty log bitmap")
            })?;
        self.dirty_log.set_bitmap(bitmap).map_err(|e| {
            error!("failed to activate dirty log bitmap: {:#}", e);
            VhostError::BackendInternalError
        })?;
        Ok(())
    }

    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    fn set_log_base(&mut self, _log: &VhostUserLog, _file: File) -> VhostResult<()> {
        Err(VhostError::InvalidOperation)
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    fn set_log_fd(&mut self, file: Option<File>) -> VhostResult<()> {
        if !self.backend.supports_dirty_log() {
            return Err(VhostError::InvalidOperation);
        }
        let event = file.map(|f| Event::from(SafeDescriptor::from(f)));
        self.dirty_log.set_log_event(event);
        Ok(())
    }

    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    fn set_log_fd(&mut self, _file: Option<File>) -> VhostResult<()> {
        Err(VhostError::InvalidOperation)
    }

    fn get_queue_num(&mut self) -> VhostResult<u64> {
        Ok(self.vrings.len() as u64)
    }

    fn set_vring_num(&mut self, index: u32, num: u32) -> VhostResult<()> {
        if index as usize >= self.vrings.len() || num == 0 || num > Queue::MAX_SIZE.into() {
            return Err(VhostError::InvalidParam(
                "set_vring_num: invalid index or num",
            ));
        }
        self.vrings[index as usize].queue.set_size(num as u16);

        Ok(())
    }

    fn set_vring_addr(
        &mut self,
        index: u32,
        flags: VhostUserVringAddrFlags,
        descriptor: u64,
        used: u64,
        available: u64,
        log: u64,
    ) -> VhostResult<()> {
        if index as usize >= self.vrings.len() {
            return Err(VhostError::InvalidParam(
                "set_vring_addr: index out of range",
            ));
        }

        let vmm_maps = self
            .vmm_maps
            .as_ref()
            .ok_or(VhostError::InvalidParam("set_vring_addr: missing vmm_maps"))?;
        let desc_gpa = vmm_va_to_gpa(vmm_maps, descriptor)?;
        let avail_gpa = vmm_va_to_gpa(vmm_maps, available)?;
        let used_gpa = vmm_va_to_gpa(vmm_maps, used)?;

        let log_enabled = flags.contains(VhostUserVringAddrFlags::VHOST_VRING_F_LOG);
        if log_enabled {
            // Reject the `VRING_LOG_DISABLED` (`u64::MAX`) sentinel and any offset overflow when
            // logging used-ring entries or avail_event.
            if log
                .checked_add(6 + 8 * u64::from(Queue::MAX_SIZE))
                .is_none()
            {
                return Err(VhostError::InvalidParam("set_vring_addr: invalid log addr"));
            }
        }

        let vring = &mut self.vrings[index as usize];
        if vring.queue.ready() {
            if vring.queue.desc_table() != desc_gpa
                || vring.queue.avail_ring() != avail_gpa
                || vring.queue.used_ring() != used_gpa
            {
                return Err(VhostError::InvalidOperation);
            }
        } else {
            vring.queue.set_desc_table(desc_gpa);
            vring.queue.set_avail_ring(avail_gpa);
            vring.queue.set_used_ring(used_gpa);
        }

        if log_enabled {
            vring.queue.vring_log().set(log).map_err(|e| {
                error!("failed to enable vring dirty logging: {:#}", e);
                VhostError::BackendInternalError
            })?;
        } else {
            vring.queue.vring_log().disable();
        }

        Ok(())
    }

    fn set_vring_base(&mut self, index: u32, base: u32) -> VhostResult<()> {
        if index as usize >= self.vrings.len() {
            return Err(VhostError::InvalidParam(
                "set_vring_base: index out of range",
            ));
        }

        let vring = &mut self.vrings[index as usize];
        vring.queue.set_next_avail(Wrapping(base as u16));
        vring.queue.set_next_used(Wrapping(base as u16));

        Ok(())
    }

    fn get_vring_base(&mut self, index: u32) -> VhostResult<VhostUserVringState> {
        let vring = self
            .vrings
            .get_mut(index as usize)
            .ok_or(VhostError::InvalidParam(
                "get_vring_base: index out of range",
            ))?;

        // Quotation from vhost-user spec:
        // "The back-end must [...] stop ring upon receiving VHOST_USER_GET_VRING_BASE."
        // We only call `queue.set_ready()` when starting the queue, so if the queue is ready, that
        // means it is started and should be stopped.
        let vring_base = if vring.queue.ready() {
            let queue = match self.backend.stop_queue(index as usize) {
                Ok(q) => q,
                Err(e) => {
                    error!("Failed to stop queue in get_vring_base: {:#}", e);
                    return Err(VhostError::BackendInternalError);
                }
            };

            trace!("stopped queue {index}");
            vring.reset();

            if self.all_queues_stopped() {
                trace!("all queues stopped; entering suspended state");
                self.backend
                    .enter_suspended_state()
                    .map_err(VhostError::EnterSuspendedState)?;
            }

            queue.next_avail_to_process()
        } else {
            0
        };

        Ok(VhostUserVringState::new(index, vring_base.into()))
    }

    fn set_vring_kick(&mut self, index: u8, file: Option<File>) -> VhostResult<()> {
        if index as usize >= self.vrings.len() {
            return Err(VhostError::InvalidParam(
                "set_vring_kick: index out of range",
            ));
        }

        let vring = &mut self.vrings[index as usize];
        if vring.queue.ready() {
            error!("kick fd cannot replaced after queue is started");
            return Err(VhostError::InvalidOperation);
        }

        let file = file.ok_or(VhostError::InvalidParam("missing file for set_vring_kick"))?;

        // Remove O_NONBLOCK from kick_fd. Otherwise, uring_executor will fails when we read
        // values via `next_val()` later.
        // This is only required (and can only be done) on Unix platforms.
        #[cfg(any(target_os = "android", target_os = "linux"))]
        if let Err(e) = clear_fd_flags(file.as_raw_fd(), libc::O_NONBLOCK) {
            error!("failed to remove O_NONBLOCK for kick fd: {}", e);
            return Err(VhostError::InvalidParam(
                "could not remove O_NONBLOCK from vring_kick",
            ));
        }

        let kick_evt = Event::from(SafeDescriptor::from(file));

        // Enable any virtqueue features that were negotiated (like VIRTIO_RING_F_EVENT_IDX).
        vring
            .queue
            .ack_features(self.acked_features & !(1 << VHOST_F_LOG_ALL));
        vring.queue.set_ready(true);

        let mem = self
            .mem
            .as_ref()
            .cloned()
            .ok_or(VhostError::InvalidOperation)?;

        let doorbell = vring.doorbell.clone().ok_or(VhostError::InvalidOperation)?;

        let queue = match vring.queue.activate(&mem, kick_evt, doorbell) {
            Ok(queue) => queue,
            Err(e) => {
                error!("failed to activate vring: {:#}", e);
                return Err(VhostError::BackendInternalError);
            }
        };

        if let Err(e) = self.backend.start_queue(index as usize, queue, mem) {
            error!("Failed to start queue {}: {}", index, e);
            return Err(VhostError::BackendInternalError);
        }
        trace!("started queue {index}");

        Ok(())
    }

    fn set_vring_call(&mut self, index: u8, file: Option<File>) -> VhostResult<()> {
        if index as usize >= self.vrings.len() {
            return Err(VhostError::InvalidParam(
                "set_vring_call: index out of range",
            ));
        }

        let backend_req_conn = self.backend_req_connection.clone();
        let signal_config_change_fn = Box::new(move || {
            if let Some(frontend) = backend_req_conn.as_ref() {
                if let Err(e) = frontend.send_config_changed() {
                    error!("Failed to notify config change: {:#}", e);
                }
            } else {
                error!("No Backend request connection found");
            }
        });

        let file = file.ok_or(VhostError::InvalidParam("missing file for set_vring_call"))?;
        self.vrings[index as usize].doorbell = Some(Interrupt::new_vhost_user(
            Event::from(SafeDescriptor::from(file)),
            signal_config_change_fn,
        ));
        Ok(())
    }

    fn set_vring_err(&mut self, _index: u8, _fd: Option<File>) -> VhostResult<()> {
        // TODO
        Ok(())
    }

    fn set_vring_enable(&mut self, index: u32, enable: bool) -> VhostResult<()> {
        if index as usize >= self.vrings.len() {
            return Err(VhostError::InvalidParam(
                "set_vring_enable: index out of range",
            ));
        }

        // This request should be handled only when VHOST_USER_F_PROTOCOL_FEATURES
        // has been negotiated.
        if self.acked_features & 1 << VHOST_USER_F_PROTOCOL_FEATURES == 0 {
            return Err(VhostError::InvalidOperation);
        }

        // Backend must not pass data to/from the ring until ring is enabled by
        // VHOST_USER_SET_VRING_ENABLE with parameter 1, or after it has been disabled by
        // VHOST_USER_SET_VRING_ENABLE with parameter 0.
        self.vrings[index as usize].enabled = enable;

        Ok(())
    }

    fn get_config(
        &mut self,
        offset: u32,
        size: u32,
        _flags: VhostUserConfigFlags,
    ) -> VhostResult<Vec<u8>> {
        let mut data = vec![0; size as usize];
        self.backend.read_config(u64::from(offset), &mut data);
        Ok(data)
    }

    fn set_config(
        &mut self,
        offset: u32,
        buf: &[u8],
        _flags: VhostUserConfigFlags,
    ) -> VhostResult<()> {
        self.backend.write_config(u64::from(offset), buf);
        Ok(())
    }

    fn set_backend_req_fd(&mut self, ep: Connection) {
        let conn = VhostBackendReqConnection::new(
            FrontendClient::new(
                ep,
                self.acked_protocol_features
                    .contains(VhostUserProtocolFeatures::REPLY_ACK),
            ),
            self.backend.get_shared_memory_region().map(|r| r.id),
        );

        if self.backend_req_connection.is_some() {
            warn!("Backend Request Connection already established. Overwriting");
        }
        self.backend_req_connection = Some(conn.clone());

        self.backend.set_backend_req_connection(conn);
    }

    fn get_inflight_fd(
        &mut self,
        _inflight: &VhostUserInflight,
    ) -> VhostResult<(VhostUserInflight, File)> {
        unimplemented!("get_inflight_fd");
    }

    fn set_inflight_fd(&mut self, _inflight: &VhostUserInflight, _file: File) -> VhostResult<()> {
        unimplemented!("set_inflight_fd");
    }

    fn get_max_mem_slots(&mut self) -> VhostResult<u64> {
        //TODO
        Ok(0)
    }

    fn add_mem_region(
        &mut self,
        _region: &VhostUserSingleMemoryRegion,
        _fd: File,
    ) -> VhostResult<()> {
        //TODO
        Ok(())
    }

    fn remove_mem_region(&mut self, _region: &VhostUserSingleMemoryRegion) -> VhostResult<()> {
        //TODO
        Ok(())
    }

    fn set_device_state_fd(
        &mut self,
        transfer_direction: VhostUserTransferDirection,
        migration_phase: VhostUserMigrationPhase,
        fd: File,
    ) -> VhostResult<Option<File>> {
        if migration_phase != VhostUserMigrationPhase::Stopped {
            return Err(VhostError::InvalidOperation);
        }
        if !self.all_queues_stopped() {
            return Err(VhostError::InvalidOperation);
        }
        if self.device_state_thread.is_some() {
            error!("must call check_device_state before starting new state transfer");
            return Err(VhostError::InvalidOperation);
        }
        // `set_device_state_fd` is designed to allow snapshot/restore concurrently with other
        // methods, but, for simplicitly, we do those operations inline and only spawn a thread to
        // handle the serialization and data transfer (the latter which seems necessary to
        // implement the API correctly without, e.g., deadlocking because a pipe is full).
        match transfer_direction {
            VhostUserTransferDirection::Save => {
                // Snapshot the state.
                let snapshot = DeviceRequestHandlerSnapshot {
                    acked_features: self.acked_features & !(1 << VHOST_F_LOG_ALL),
                    acked_protocol_features: self.acked_protocol_features.bits(),
                    backend: self.backend.snapshot().map_err(VhostError::SnapshotError)?,
                };
                // Spawn thread to write the serialized bytes.
                self.device_state_thread = Some(DeviceStateThread::Save(WorkerThread::start(
                    "device_state_save",
                    move |_kill_event| -> Result<(), ciborium::ser::Error<std::io::Error>> {
                        let mut w = std::io::BufWriter::new(fd);
                        ciborium::into_writer(&snapshot, &mut w)?;
                        w.flush()?;
                        Ok(())
                    },
                )));
                Ok(None)
            }
            VhostUserTransferDirection::Load => {
                // Spawn a thread to read the bytes and deserialize. Restore will happen in
                // `check_device_state`.
                self.device_state_thread = Some(DeviceStateThread::Load(WorkerThread::start(
                    "device_state_load",
                    move |_kill_event| ciborium::from_reader(&mut BufReader::new(fd)),
                )));
                Ok(None)
            }
        }
    }

    fn check_device_state(&mut self) -> VhostResult<()> {
        let Some(thread) = self.device_state_thread.take() else {
            error!("check_device_state: no active state transfer");
            return Err(VhostError::InvalidOperation);
        };
        match thread {
            DeviceStateThread::Save(worker) => {
                worker.stop().map_err(|e| {
                    error!("device state save thread failed: {:#}", e);
                    VhostError::BackendInternalError
                })?;
                Ok(())
            }
            DeviceStateThread::Load(worker) => {
                let snapshot = worker.stop().map_err(|e| {
                    error!("device state load thread failed: {:#}", e);
                    VhostError::BackendInternalError
                })?;
                let live_log_all = self.acked_features & (1 << VHOST_F_LOG_ALL);
                self.acked_features =
                    (snapshot.acked_features & !(1 << VHOST_F_LOG_ALL)) | live_log_all;
                self.has_acked_features = false;
                self.acked_protocol_features =
                    VhostUserProtocolFeatures::from_bits(snapshot.acked_protocol_features)
                        .with_context(|| {
                            format!(
                                "unsupported bits in acked_protocol_features: {:#x}",
                                snapshot.acked_protocol_features
                            )
                        })
                        .map_err(VhostError::RestoreError)?;
                self.backend
                    .restore(snapshot.backend)
                    .map_err(VhostError::RestoreError)?;
                Ok(())
            }
        }
    }

    fn get_shmem_config(&mut self) -> VhostResult<Vec<SharedMemoryRegion>> {
        Ok(self
            .backend
            .get_shared_memory_region()
            .into_iter()
            .collect())
    }
}

/// Keeps track of Vhost user backend request connection.
#[derive(Clone)]
pub struct VhostBackendReqConnection {
    shared: Arc<Mutex<VhostBackendReqConnectionShared>>,
    shmid: Option<u8>,
}

struct VhostBackendReqConnectionShared {
    conn: FrontendClient,
    mapped_regions: BTreeMap<u64 /* offset */, u64 /* size */>,
}

impl VhostBackendReqConnection {
    fn new(conn: FrontendClient, shmid: Option<u8>) -> Self {
        Self {
            shared: Arc::new(Mutex::new(VhostBackendReqConnectionShared {
                conn,
                mapped_regions: BTreeMap::new(),
            })),
            shmid,
        }
    }

    /// Send `VHOST_USER_CONFIG_CHANGE_MSG` to the frontend
    fn send_config_changed(&self) -> anyhow::Result<()> {
        let mut shared = self.shared.lock();
        shared
            .conn
            .handle_config_change()
            .context("Could not send config change message")?;
        Ok(())
    }

    /// Create a SharedMemoryMapper trait object using this backend request connection.
    pub fn shmem_mapper(&self) -> Option<Box<dyn SharedMemoryMapper>> {
        if let Some(shmid) = self.shmid {
            Some(Box::new(VhostShmemMapper {
                shared: self.shared.clone(),
                shmid,
            }))
        } else {
            None
        }
    }
}

#[derive(Clone)]
struct VhostShmemMapper {
    shared: Arc<Mutex<VhostBackendReqConnectionShared>>,
    shmid: u8,
}

impl SharedMemoryMapper for VhostShmemMapper {
    fn add_mapping(
        &mut self,
        source: VmMemorySource,
        offset: u64,
        prot: Protection,
        _cache: MemCacheType,
    ) -> anyhow::Result<()> {
        let mut shared = self.shared.lock();
        let size = match source {
            VmMemorySource::Vulkan {
                descriptor,
                handle_type,
                memory_idx,
                device_uuid,
                driver_uuid,
                size,
            } => {
                let msg = VhostUserGpuMapMsg::new(
                    self.shmid,
                    offset,
                    size,
                    memory_idx,
                    handle_type,
                    device_uuid,
                    driver_uuid,
                );
                shared
                    .conn
                    .gpu_map(&msg, &descriptor)
                    .context("map GPU memory")?;
                size
            }
            VmMemorySource::ExternalMapping { ptr, size } => {
                let msg = VhostUserExternalMapMsg::new(self.shmid, offset, size, ptr);
                shared
                    .conn
                    .external_map(&msg)
                    .context("create external mapping")?;
                size
            }
            source => {
                // The last two sources use the same VhostUserMMap, continue matching here
                // on the aliased `source` above.
                let (descriptor, fd_offset, size) = match source {
                    VmMemorySource::Descriptor {
                        descriptor,
                        offset,
                        size,
                    } => (descriptor, offset, size),
                    VmMemorySource::SharedMemory(shmem) => {
                        let size = shmem.size();
                        let descriptor = SafeDescriptor::from(shmem);
                        (descriptor, 0, size)
                    }
                    _ => bail!("unsupported source"),
                };
                let mut flags = VhostUserMMapFlags::empty();
                anyhow::ensure!(prot.allows(&Protection::read()), "mapping must be readable");
                if prot.allows(&Protection::write()) {
                    flags |= VhostUserMMapFlags::MAP_RW;
                }
                let msg = VhostUserMMap {
                    shmid: self.shmid,
                    padding: Default::default(),
                    fd_offset,
                    shm_offset: offset,
                    len: size,
                    flags,
                };
                shared
                    .conn
                    .shmem_map(&msg, &descriptor)
                    .context("map shmem")?;
                size
            }
        };

        shared.mapped_regions.insert(offset, size);
        Ok(())
    }

    fn remove_mapping(&mut self, offset: u64) -> anyhow::Result<()> {
        let mut shared = self.shared.lock();
        let size = shared
            .mapped_regions
            .remove(&offset)
            .context("unknown offset")?;
        let msg = VhostUserMMap {
            shmid: self.shmid,
            padding: Default::default(),
            fd_offset: 0,
            shm_offset: offset,
            len: size,
            flags: VhostUserMMapFlags::empty(),
        };
        shared
            .conn
            .shmem_unmap(&msg)
            .context("unmap shmem")
            .map(|_| ())
    }
}

pub struct WorkerState<T, U> {
    pub queue_task: TaskHandle<U>,
    pub queue: T,
}

/// Errors for device operations
#[derive(Debug, ThisError)]
pub enum Error {
    #[error("worker not found when stopping queue")]
    WorkerNotFound,
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use anyhow::bail;
    use base::Event;
    use virtio_sys::virtio_ring::VIRTIO_RING_F_EVENT_IDX;
    use vmm_vhost::BackendServer;
    use vmm_vhost::FrontendReq;
    use zerocopy::FromBytes;
    use zerocopy::FromZeros;
    use zerocopy::Immutable;
    use zerocopy::IntoBytes;
    use zerocopy::KnownLayout;

    use super::*;
    use crate::virtio::vhost_user_frontend::VhostUserFrontend;
    use crate::virtio::DeviceType;
    use crate::virtio::VirtioDevice;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, FromBytes, Immutable, IntoBytes, KnownLayout)]
    #[repr(C, packed(4))]
    struct FakeConfig {
        x: u32,
        y: u64,
    }

    const FAKE_CONFIG_DATA: FakeConfig = FakeConfig { x: 1, y: 2 };

    pub(super) struct FakeBackend {
        avail_features: u64,
        acked_features: u64,
        ack_features_count: usize,
        active_queues: Vec<Mutex<Option<Queue>>>,
        allow_backend_req: bool,
        allow_device_state: bool,
        backend_conn: Option<VhostBackendReqConnection>,
    }

    #[derive(Deserialize, Serialize)]
    struct FakeBackendSnapshot {
        data: Vec<u8>,
    }

    impl FakeBackend {
        const MAX_QUEUE_NUM: usize = 16;

        pub(super) fn new() -> Self {
            let mut active_queues = Vec::with_capacity(Self::MAX_QUEUE_NUM);
            for _ in 0..Self::MAX_QUEUE_NUM {
                active_queues.push(Mutex::new(None));
            }
            Self {
                avail_features: 1 << VHOST_USER_F_PROTOCOL_FEATURES | 1 << VIRTIO_RING_F_EVENT_IDX,
                acked_features: 0,
                ack_features_count: 0,
                active_queues,
                allow_backend_req: false,
                allow_device_state: true,
                backend_conn: None,
            }
        }
    }

    impl VhostUserDevice for FakeBackend {
        fn max_queue_num(&self) -> usize {
            Self::MAX_QUEUE_NUM
        }

        fn features(&self) -> u64 {
            self.avail_features
        }

        fn ack_features(&mut self, value: u64) -> anyhow::Result<()> {
            let unrequested_features = value & !self.avail_features;
            if unrequested_features != 0 {
                bail!(
                    "invalid protocol features are given: 0x{:x}",
                    unrequested_features
                );
            }
            self.acked_features |= value;
            self.ack_features_count += 1;
            Ok(())
        }

        fn protocol_features(&self) -> VhostUserProtocolFeatures {
            let mut features = VhostUserProtocolFeatures::CONFIG;
            if self.allow_device_state {
                features |= VhostUserProtocolFeatures::DEVICE_STATE;
            }
            if self.allow_backend_req {
                features |= VhostUserProtocolFeatures::BACKEND_REQ;
            }
            features
        }

        fn read_config(&self, offset: u64, dst: &mut [u8]) {
            dst.copy_from_slice(&FAKE_CONFIG_DATA.as_bytes()[offset as usize..]);
        }

        fn reset(&mut self) {}

        fn start_queue(
            &mut self,
            idx: usize,
            queue: Queue,
            _mem: GuestMemory,
        ) -> anyhow::Result<()> {
            *self.active_queues[idx].lock() = Some(queue);
            Ok(())
        }

        fn stop_queue(&mut self, idx: usize) -> anyhow::Result<Queue> {
            Ok(self.active_queues[idx]
                .lock()
                .take()
                .ok_or(Error::WorkerNotFound)?)
        }

        fn set_backend_req_connection(&mut self, conn: VhostBackendReqConnection) {
            self.backend_conn = Some(conn);
        }

        fn enter_suspended_state(&mut self) -> anyhow::Result<()> {
            Ok(())
        }

        fn snapshot(&mut self) -> anyhow::Result<AnySnapshot> {
            AnySnapshot::to_any(FakeBackendSnapshot {
                data: vec![1, 2, 3],
            })
            .context("failed to serialize snapshot")
        }

        fn restore(&mut self, data: AnySnapshot) -> anyhow::Result<()> {
            let snapshot: FakeBackendSnapshot =
                AnySnapshot::from_any(data).context("failed to deserialize snapshot")?;
            assert_eq!(snapshot.data, vec![1, 2, 3], "bad snapshot data");
            Ok(())
        }
    }

    fn create_queues(
        num: usize,
        mem: &GuestMemory,
        interrupt: &Interrupt,
    ) -> BTreeMap<usize, Queue> {
        let mut queues = BTreeMap::new();
        for idx in 0..num {
            let mut queue = QueueConfig::new(0x10, 0);
            queue.set_ready(true);
            let queue = queue
                .activate(mem, Event::new().unwrap(), interrupt.clone())
                .expect("QueueConfig::activate");
            queues.insert(idx, queue);
        }
        queues
    }

    #[test]
    fn test_vhost_user_lifecycle() {
        test_vhost_user_lifecycle_parameterized(false);
    }

    #[test]
    fn test_vhost_user_lifecycle_by_ref() {
        const QUEUES_NUM: usize = 2;
        const BASE_FEATURES: u64 = 1 << VIRTIO_RING_F_EVENT_IDX;

        let (client_connection, server_connection) = vmm_vhost::Connection::pair().unwrap();
        let (shutdown_tx, shutdown_rx) = channel();
        let (vm_evt_wrtube, _vm_evt_rdtube) = base::Tube::directional_pair().unwrap();
        let vmm_thread = std::thread::spawn(move || {
            let mut vmm_device = VhostUserFrontend::new(
                DeviceType::Console,
                BASE_FEATURES,
                client_connection,
                vm_evt_wrtube,
                None,
                None,
                /* is_remote_backend= */ true,
            )
            .unwrap();

            vmm_device.ack_features(BASE_FEATURES);

            let mem = GuestMemory::new(&[(GuestAddress(0x0), 0x10000)]).unwrap();
            let interrupt = Interrupt::new_for_test_with_msix();
            vmm_device
                .activate(
                    mem.clone(),
                    interrupt.clone(),
                    create_queues(QUEUES_NUM, &mem, &interrupt),
                )
                .unwrap();

            shutdown_rx.recv().unwrap();
        });

        let mut handler = DeviceRequestHandler::new(FakeBackend::new());
        let mut req_handler = BackendServer::new(
            server_connection,
            &mut handler as &mut dyn vmm_vhost::Backend,
        );

        // VhostUserFrontend::new()
        handle_request(&mut req_handler, FrontendReq::SET_OWNER).unwrap();
        handle_request(&mut req_handler, FrontendReq::GET_FEATURES).unwrap();
        handle_request(&mut req_handler, FrontendReq::GET_PROTOCOL_FEATURES).unwrap();
        handle_request(&mut req_handler, FrontendReq::SET_PROTOCOL_FEATURES).unwrap();

        // VhostUserFrontend::activate()
        handle_request(&mut req_handler, FrontendReq::SET_FEATURES).unwrap();
        handle_request(&mut req_handler, FrontendReq::SET_MEM_TABLE).unwrap();
        for _ in 0..QUEUES_NUM {
            handle_request(&mut req_handler, FrontendReq::SET_VRING_NUM).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_ADDR).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_BASE).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_CALL).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_KICK).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_ENABLE).unwrap();
        }

        drop(req_handler);
        // `handler` is not dropped when `req_handler` is dropped, so its queues remain active
        // and `GuestMemory` is not dropped.
        assert!(!handler.all_queues_stopped());
        assert!(handler.mem.is_some());

        shutdown_tx.send(()).unwrap();
        vmm_thread.join().unwrap();
    }

    #[test]
    #[cfg(not(windows))] // Windows requries more complex connection setup.
    fn test_vhost_user_lifecycle_with_backend_req() {
        test_vhost_user_lifecycle_parameterized(true);
    }

    fn test_vhost_user_lifecycle_parameterized(allow_backend_req: bool) {
        const QUEUES_NUM: usize = 2;
        const BASE_FEATURES: u64 = 1 << VIRTIO_RING_F_EVENT_IDX;
        const EXPECTED_FEATURES: u64 =
            1 << VHOST_USER_F_PROTOCOL_FEATURES | 1 << VIRTIO_RING_F_EVENT_IDX;

        // First phase: Test normal usage, then take a snapshot and shutdown.
        let snapshot = {
            let (client_connection, server_connection) = vmm_vhost::Connection::pair().unwrap();
            let (shutdown_tx, shutdown_rx) = channel();
            let (vm_evt_wrtube, _vm_evt_rdtube) = base::Tube::directional_pair().unwrap();
            let vmm_thread = std::thread::spawn(move || {
                // VMM side
                let mut vmm_device = VhostUserFrontend::new(
                    DeviceType::Console,
                    BASE_FEATURES,
                    client_connection,
                    vm_evt_wrtube,
                    None,
                    None,
                    /* is_remote_backend= */ true,
                )
                .unwrap();

                vmm_device.ack_features(BASE_FEATURES);

                let mem = GuestMemory::new(&[(GuestAddress(0x0), 0x10000)]).unwrap();
                let interrupt = Interrupt::new_for_test_with_msix();

                println!("read_config");
                let mut config = FakeConfig::new_zeroed();
                vmm_device.read_config(0, config.as_mut_bytes());
                // Check if the obtained config data is correct.
                assert_eq!(config, FAKE_CONFIG_DATA);

                println!("activate");
                vmm_device
                    .activate(
                        mem.clone(),
                        interrupt.clone(),
                        create_queues(QUEUES_NUM, &mem, &interrupt),
                    )
                    .unwrap();

                println!("reset");
                let reset_result = vmm_device.reset();
                assert!(
                    reset_result.is_ok(),
                    "reset failed: {:#}",
                    reset_result.unwrap_err()
                );

                println!("activate");
                vmm_device
                    .activate(
                        mem.clone(),
                        interrupt.clone(),
                        create_queues(QUEUES_NUM, &mem, &interrupt),
                    )
                    .unwrap();

                println!("virtio_sleep");
                let queues = vmm_device
                    .virtio_sleep()
                    .unwrap()
                    .expect("virtio_sleep unexpectedly returned None");

                println!("virtio_snapshot");
                let snapshot = vmm_device
                    .virtio_snapshot()
                    .expect("virtio_snapshot failed");

                println!("virtio_wake");
                vmm_device
                    .virtio_wake(Some((mem.clone(), interrupt.clone(), queues)))
                    .unwrap();

                println!("wait for shutdown signal");
                shutdown_rx.recv().unwrap();

                // The VMM side is supposed to stop before the device side.
                println!("drop");

                snapshot
            });

            // Device side
            let mut handler = DeviceRequestHandler::new(FakeBackend::new());
            handler.as_mut().allow_backend_req = allow_backend_req;

            let mut req_handler = BackendServer::new(server_connection, handler);

            // VhostUserFrontend::new()
            handle_request(&mut req_handler, FrontendReq::SET_OWNER).unwrap();
            handle_request(&mut req_handler, FrontendReq::GET_FEATURES).unwrap();
            handle_request(&mut req_handler, FrontendReq::GET_PROTOCOL_FEATURES).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_PROTOCOL_FEATURES).unwrap();
            if allow_backend_req {
                handle_request(&mut req_handler, FrontendReq::SET_BACKEND_REQ_FD).unwrap();
            }

            // VhostUserFrontend::read_config()
            handle_request(&mut req_handler, FrontendReq::GET_CONFIG).unwrap();

            // VhostUserFrontend::activate()
            handle_request(&mut req_handler, FrontendReq::SET_FEATURES).unwrap();
            assert_eq!(req_handler.as_ref().acked_features, EXPECTED_FEATURES);
            handle_request(&mut req_handler, FrontendReq::SET_MEM_TABLE).unwrap();
            for _ in 0..QUEUES_NUM {
                handle_request(&mut req_handler, FrontendReq::SET_VRING_NUM).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_ADDR).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_BASE).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_CALL).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_KICK).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_ENABLE).unwrap();
            }

            // VhostUserFrontend::reset()
            for _ in 0..QUEUES_NUM {
                handle_request(&mut req_handler, FrontendReq::SET_VRING_ENABLE).unwrap();
                handle_request(&mut req_handler, FrontendReq::GET_VRING_BASE).unwrap();
            }

            // VhostUserFrontend::activate()
            handle_request(&mut req_handler, FrontendReq::SET_MEM_TABLE).unwrap();
            for _ in 0..QUEUES_NUM {
                handle_request(&mut req_handler, FrontendReq::SET_VRING_NUM).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_ADDR).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_BASE).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_CALL).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_KICK).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_ENABLE).unwrap();
            }

            if allow_backend_req {
                // Make sure the connection still works even after reset/reactivate.
                req_handler
                    .as_ref()
                    .as_ref()
                    .backend_conn
                    .as_ref()
                    .expect("backend_conn missing")
                    .send_config_changed()
                    .expect("send_config_changed failed");
            }

            // VhostUserFrontend::virtio_sleep()
            for _ in 0..QUEUES_NUM {
                handle_request(&mut req_handler, FrontendReq::SET_VRING_ENABLE).unwrap();
                handle_request(&mut req_handler, FrontendReq::GET_VRING_BASE).unwrap();
            }

            // VhostUserFrontend::virtio_snapshot()
            handle_request(&mut req_handler, FrontendReq::SET_DEVICE_STATE_FD).unwrap();
            handle_request(&mut req_handler, FrontendReq::CHECK_DEVICE_STATE).unwrap();

            // VhostUserFrontend::virtio_wake()
            handle_request(&mut req_handler, FrontendReq::SET_MEM_TABLE).unwrap();
            for _ in 0..QUEUES_NUM {
                handle_request(&mut req_handler, FrontendReq::SET_VRING_NUM).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_ADDR).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_BASE).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_CALL).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_KICK).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_ENABLE).unwrap();
            }

            if allow_backend_req {
                // Make sure the connection still works even after sleep/wake.
                req_handler
                    .as_ref()
                    .as_ref()
                    .backend_conn
                    .as_ref()
                    .expect("backend_conn missing")
                    .send_config_changed()
                    .expect("send_config_changed failed");
            }

            // Ask the client to shutdown, then wait to it to finish.
            shutdown_tx.send(()).unwrap();

            // Verify recv_header fails with `ClientExit` after the client has disconnected.
            match req_handler.recv_header() {
                Err(VhostError::ClientExit) => (),
                r => panic!("expected Err(ClientExit) but got {r:?}"),
            }

            vmm_thread.join().unwrap()
        };

        // Second phase: Restore the snapshot.
        {
            let (client_connection, server_connection) = vmm_vhost::Connection::pair().unwrap();
            let (shutdown_tx, shutdown_rx) = channel();
            let (vm_evt_wrtube, _vm_evt_rdtube) = base::Tube::directional_pair().unwrap();
            let vmm_thread = std::thread::spawn(move || {
                // VMM side
                let mut vmm_device = VhostUserFrontend::new(
                    DeviceType::Console,
                    BASE_FEATURES,
                    client_connection,
                    vm_evt_wrtube,
                    None,
                    None,
                    /* is_remote_backend= */ true,
                )
                .unwrap();

                let mem = GuestMemory::new(&[(GuestAddress(0x0), 0x10000)]).unwrap();
                let interrupt = Interrupt::new_for_test_with_msix();

                println!("virtio_sleep");
                assert!(vmm_device.virtio_sleep().unwrap().is_none());

                println!("virtio_restore");
                vmm_device
                    .virtio_restore(snapshot)
                    .expect("virtio_restore failed");

                println!("virtio_wake");
                vmm_device
                    .virtio_wake(Some((
                        mem.clone(),
                        interrupt.clone(),
                        create_queues(QUEUES_NUM, &mem, &interrupt),
                    )))
                    .unwrap();

                println!("wait for shutdown signal");
                shutdown_rx.recv().unwrap();

                // The VMM side is supposed to stop before the device side.
                println!("drop");
            });

            // Device side
            let mut handler = DeviceRequestHandler::new(FakeBackend::new());
            handler.as_mut().allow_backend_req = allow_backend_req;

            let mut req_handler = BackendServer::new(server_connection, handler);

            // VhostUserFrontend::new()
            handle_request(&mut req_handler, FrontendReq::SET_OWNER).unwrap();
            handle_request(&mut req_handler, FrontendReq::GET_FEATURES).unwrap();
            handle_request(&mut req_handler, FrontendReq::GET_PROTOCOL_FEATURES).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_PROTOCOL_FEATURES).unwrap();
            if allow_backend_req {
                handle_request(&mut req_handler, FrontendReq::SET_BACKEND_REQ_FD).unwrap();
            }

            // VhostUserFrontend::virtio_sleep()
            // (no-op)

            // VhostUserFrontend::virtio_restore()
            handle_request(&mut req_handler, FrontendReq::SET_FEATURES).unwrap();
            assert_eq!(req_handler.as_ref().acked_features, EXPECTED_FEATURES);
            handle_request(&mut req_handler, FrontendReq::SET_DEVICE_STATE_FD).unwrap();
            handle_request(&mut req_handler, FrontendReq::CHECK_DEVICE_STATE).unwrap();

            // VhostUserFrontend::virtio_wake()
            handle_request(&mut req_handler, FrontendReq::SET_MEM_TABLE).unwrap();
            for _ in 0..QUEUES_NUM {
                handle_request(&mut req_handler, FrontendReq::SET_VRING_NUM).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_ADDR).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_BASE).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_CALL).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_KICK).unwrap();
                handle_request(&mut req_handler, FrontendReq::SET_VRING_ENABLE).unwrap();
            }

            if allow_backend_req {
                // Make sure the connection still works even after restore.
                req_handler
                    .as_ref()
                    .as_ref()
                    .backend_conn
                    .as_ref()
                    .expect("backend_conn missing")
                    .send_config_changed()
                    .expect("send_config_changed failed");
            }

            // Ask the client to shutdown, then wait to it to finish.
            shutdown_tx.send(()).unwrap();
            // Verify recv_header fails with `ClientExit` after the client has disconnected.
            match req_handler.recv_header() {
                Err(VhostError::ClientExit) => (),
                r => panic!("expected Err(ClientExit) but got {r:?}"),
            }
            vmm_thread.join().unwrap();
        }
    }

    #[track_caller]
    fn handle_request<S: vmm_vhost::Backend>(
        handler: &mut BackendServer<S>,
        expected_message_type: FrontendReq,
    ) -> Result<(), VhostError> {
        let (hdr, files) = handler.recv_header()?;
        assert_eq!(hdr.get_code(), Ok(expected_message_type));
        handler.process_message(hdr, files)
    }

    #[test]
    fn test_supports_dirty_log_gating() {
        use vmm_vhost::Backend;

        let mut backend_no_state = FakeBackend::new();
        backend_no_state.allow_device_state = false;
        let mut handler_no_state = DeviceRequestHandler::new(backend_no_state);
        assert!(!handler_no_state.as_ref().supports_dirty_log());

        handler_no_state.set_owner().unwrap();
        let features = handler_no_state.get_features().unwrap();
        assert_eq!(features & (1 << VHOST_F_LOG_ALL), 0);
        let proto_features = handler_no_state.get_protocol_features().unwrap();
        assert!(!proto_features.contains(VhostUserProtocolFeatures::LOG_SHMFD));
        assert!(matches!(
            handler_no_state.set_features(features | (1 << VHOST_F_LOG_ALL)),
            Err(VhostError::InvalidParam(_))
        ));

        #[cfg(any(target_os = "android", target_os = "linux"))]
        {
            let log_shm = SharedMemory::new("gating_log", 4096).unwrap();
            let log_file = File::from(SafeDescriptor::from(log_shm));
            assert!(matches!(
                handler_no_state.set_log_base(&VhostUserLog::new(4096, 0), log_file),
                Err(VhostError::InvalidOperation)
            ));
            let evt = Event::new().unwrap();
            let evt_file = File::from(SafeDescriptor::from(evt));
            assert!(matches!(
                handler_no_state.set_log_fd(Some(evt_file)),
                Err(VhostError::InvalidOperation)
            ));
        }

        let mut handler_with_state = DeviceRequestHandler::new(FakeBackend::new());
        let expected_supported = cfg!(any(target_os = "android", target_os = "linux"));
        assert_eq!(
            handler_with_state.as_ref().supports_dirty_log(),
            expected_supported
        );
        assert_eq!(
            handler_with_state.get_features().unwrap() & (1 << VHOST_F_LOG_ALL) != 0,
            expected_supported
        );
        assert_eq!(
            handler_with_state
                .get_protocol_features()
                .unwrap()
                .contains(VhostUserProtocolFeatures::LOG_SHMFD),
            expected_supported
        );
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    #[test]
    fn test_set_vring_addr_validation() {
        use vmm_vhost::Backend;

        const MEM_SIZE: u64 = 0x10_0000;
        const VMM_BASE: u64 = 0x1000_0000;
        const DESC_TABLE: u64 = 0x1000;
        const AVAIL_RING: u64 = 0x2000;
        const USED_RING: u64 = 0x3000;

        let mut handler = DeviceRequestHandler::new(FakeBackend::new());
        handler.set_owner().unwrap();
        let features = handler.get_features().unwrap() & !(1 << VHOST_F_LOG_ALL);
        handler.set_features(features).unwrap();

        let guest_shm = SharedMemory::new("vring_addr_guest_mem", MEM_SIZE).unwrap();
        let region = VhostUserMemoryRegion {
            guest_phys_addr: 0,
            memory_size: MEM_SIZE,
            user_addr: VMM_BASE,
            mmap_offset: 0,
        };
        handler
            .set_mem_table(&[region], vec![File::from(SafeDescriptor::from(guest_shm))])
            .unwrap();

        handler.set_vring_num(0, 16).unwrap();
        handler
            .set_vring_addr(
                0,
                VhostUserVringAddrFlags::empty(),
                VMM_BASE + DESC_TABLE,
                VMM_BASE + USED_RING,
                VMM_BASE + AVAIL_RING,
                0,
            )
            .unwrap();
        handler.set_vring_base(0, 0).unwrap();
        handler
            .set_vring_call(
                0,
                Some(File::from(SafeDescriptor::from(Event::new().unwrap()))),
            )
            .unwrap();
        handler
            .set_vring_kick(
                0,
                Some(File::from(SafeDescriptor::from(Event::new().unwrap()))),
            )
            .unwrap();

        // Live SET_VRING_ADDR with matching addresses and valid VHOST_VRING_F_LOG succeeds.
        handler
            .set_vring_addr(
                0,
                VhostUserVringAddrFlags::VHOST_VRING_F_LOG,
                VMM_BASE + DESC_TABLE,
                VMM_BASE + USED_RING,
                VMM_BASE + AVAIL_RING,
                USED_RING,
            )
            .unwrap();

        // Live SET_VRING_ADDR with mismatched ring address on a ready queue is rejected.
        assert!(matches!(
            handler.set_vring_addr(
                0,
                VhostUserVringAddrFlags::VHOST_VRING_F_LOG,
                VMM_BASE + DESC_TABLE + 0x100,
                VMM_BASE + USED_RING,
                VMM_BASE + AVAIL_RING,
                USED_RING,
            ),
            Err(VhostError::InvalidOperation)
        ));

        // VHOST_VRING_F_LOG with sentinel (`u64::MAX`) or overflowing log address is rejected.
        assert!(matches!(
            handler.set_vring_addr(
                0,
                VhostUserVringAddrFlags::VHOST_VRING_F_LOG,
                VMM_BASE + DESC_TABLE,
                VMM_BASE + USED_RING,
                VMM_BASE + AVAIL_RING,
                u64::MAX,
            ),
            Err(VhostError::InvalidParam(_))
        ));
        assert!(matches!(
            handler.set_vring_addr(
                0,
                VhostUserVringAddrFlags::VHOST_VRING_F_LOG,
                VMM_BASE + DESC_TABLE,
                VMM_BASE + USED_RING,
                VMM_BASE + AVAIL_RING,
                u64::MAX - 8,
            ),
            Err(VhostError::InvalidParam(_))
        ));

        // Clearing VHOST_VRING_F_LOG live succeeds.
        handler
            .set_vring_addr(
                0,
                VhostUserVringAddrFlags::empty(),
                VMM_BASE + DESC_TABLE,
                VMM_BASE + USED_RING,
                VMM_BASE + AVAIL_RING,
                0,
            )
            .unwrap();
    }

    #[cfg(any(target_os = "android", target_os = "linux"))]
    #[test]
    fn test_live_dirty_log_migration_and_restore_cycle() {
        use std::io::Read;
        use std::time::Duration;

        use base::AsRawDescriptor;
        use base::EventWaitResult;
        use base::MemoryMappingBuilder;
        use data_model::Le16;
        use data_model::Le32;
        use data_model::Le64;
        use virtio_sys::virtio_ring::VRING_DESC_F_WRITE;
        use vm_memory::PagemapDirtyTracker;
        use vm_memory::PagemapError;
        use vm_memory::DIRTY_LOG_PAGE_SIZE;
        use vmm_vhost::BackendClient;
        use vmm_vhost::VhostUserMemoryRegionInfo;
        use vmm_vhost::VringConfigData;

        use crate::virtio::Desc;

        const MEM_SIZE: u64 = 0x10_0000; // 1 MiB (256 x 4 KiB pages)
        const LOG_SIZE: u64 = (MEM_SIZE / DIRTY_LOG_PAGE_SIZE).div_ceil(8);
        const VMM_BASE: u64 = 0x1000_0000;
        const DESC_TABLE: u64 = 0x1000;
        const AVAIL_RING: u64 = 0x2000;
        const USED_RING: u64 = 0x3000;
        const QUEUE_SIZE: u16 = 16;
        const BUF1_GPA: u64 = 0x40000;
        const BUF1_LEN: usize = 0x1800; // spans 2 pages: 0x40000 and 0x41000
        const BUF2_GPA: u64 = 0x50000;
        const BUF2_LEN: usize = 0x1000;
        const BUF3_GPA: u64 = 0x60000;
        const BUF3_LEN: usize = 0x1000;

        fn read_bitmap(shm: &SharedMemory, size: usize) -> Vec<u8> {
            let mapping = MemoryMappingBuilder::new(size)
                .from_shared_memory(shm)
                .build()
                .unwrap();
            let mut bytes = vec![0u8; size];
            for (idx, slot) in bytes.iter_mut().enumerate() {
                *slot = mapping.read_obj::<u8>(idx).unwrap();
            }
            bytes
        }

        fn is_page_dirty(bitmap: &[u8], gpa: u64) -> bool {
            let page = (gpa / DIRTY_LOG_PAGE_SIZE) as usize;
            (bitmap[page / 8] & (1u8 << (page % 8))) != 0
        }

        fn make_vring_cfg(flags: u32, log_addr: Option<u64>) -> VringConfigData {
            VringConfigData {
                queue_size: QUEUE_SIZE,
                flags,
                desc_table_addr: VMM_BASE + DESC_TABLE,
                used_ring_addr: VMM_BASE + USED_RING,
                avail_ring_addr: VMM_BASE + AVAIL_RING,
                log_addr,
            }
        }

        let guest_shm = SharedMemory::new("dirty_log_guest_mem", MEM_SIZE).unwrap();
        let log_shm_1 = SharedMemory::new("dirty_log_1", 4096).unwrap();
        let log_shm_2 = SharedMemory::new("dirty_log_2", 4096).unwrap();
        let log_evt = Event::new().unwrap();
        let log_evt_wait = log_evt.try_clone().unwrap();

        let guest_shm_client = guest_shm.try_clone().unwrap();
        let log_shm_1_client = log_shm_1.try_clone().unwrap();
        let log_shm_2_client = log_shm_2.try_clone().unwrap();

        let (client_conn, server_conn) = vmm_vhost::Connection::pair().unwrap();
        let (step_tx, step_rx) = channel::<()>();

        // Phase 1: Live dirty logging, swap, stop, quiesce, and save state.
        let (saved_state, device_features) = {
            let client_thread = std::thread::spawn(move || {
                let mut client = BackendClient::new(client_conn);
                client.set_owner().unwrap();
                let features = client.get_features().unwrap();
                assert_ne!(features & (1 << VHOST_F_LOG_ALL), 0);
                let proto = client.get_protocol_features().unwrap();
                assert!(proto.contains(
                    VhostUserProtocolFeatures::LOG_SHMFD
                        | VhostUserProtocolFeatures::DEVICE_STATE
                        | VhostUserProtocolFeatures::REPLY_ACK
                ));
                client.set_protocol_features(proto).unwrap();
                client.set_need_reply(true);

                let device_features = features & !(1 << VHOST_F_LOG_ALL);
                client.set_features(device_features).unwrap();

                let region = VhostUserMemoryRegionInfo {
                    guest_phys_addr: 0,
                    memory_size: MEM_SIZE,
                    userspace_addr: VMM_BASE,
                    mmap_offset: 0,
                    mmap_handle: guest_shm_client.as_raw_descriptor(),
                };
                client.set_mem_table(&[region]).unwrap();

                let call_evt = Event::new().unwrap();
                let kick_evt = Event::new().unwrap();
                client.set_vring_num(0, QUEUE_SIZE).unwrap();
                client.set_vring_addr(0, &make_vring_cfg(0, None)).unwrap();
                client.set_vring_base(0, 0).unwrap();
                client.set_vring_call(0, &call_evt).unwrap();
                client.set_vring_kick(0, &kick_evt).unwrap();
                client.set_vring_enable(0, true).unwrap();

                // Wait for main thread to set up descriptor chains and arm PagemapDirtyTracker.
                step_rx.recv().unwrap();

                // Start dirty logging: SET_LOG_BASE -> SET_LOG_FD -> SET_FEATURES(LOG_ALL) ->
                // live SET_VRING_ADDR(VHOST_VRING_F_LOG).
                let log_msg = VhostUserLog::new(LOG_SIZE, 0);
                let reply = client
                    .set_log_base_shmfd(&log_msg, log_shm_1_client.as_raw_descriptor())
                    .unwrap();
                assert_eq!(reply, log_msg);
                client.set_log_fd(log_evt.as_raw_descriptor()).unwrap();
                client
                    .set_features(device_features | (1 << VHOST_F_LOG_ALL))
                    .unwrap();
                client
                    .set_vring_addr(
                        0,
                        &make_vring_cfg(
                            VhostUserVringAddrFlags::VHOST_VRING_F_LOG.bits(),
                            Some(USED_RING),
                        ),
                    )
                    .unwrap();

                // Wait for chain 0 write to complete.
                step_rx.recv().unwrap();

                // Swap dirty bitmap to log_shm_2.
                let reply2 = client
                    .set_log_base_shmfd(&log_msg, log_shm_2_client.as_raw_descriptor())
                    .unwrap();
                assert_eq!(reply2, log_msg);

                // Wait for chain 1 write to complete.
                step_rx.recv().unwrap();

                // Stop dirty logging: clear VHOST_VRING_F_LOG then clear VHOST_F_LOG_ALL.
                client.set_vring_addr(0, &make_vring_cfg(0, None)).unwrap();
                client.set_features(device_features).unwrap();

                // Wait for chain 2 write (must NOT be logged).
                step_rx.recv().unwrap();

                // Re-enable VHOST_F_LOG_ALL before saving to prove Save masks out VHOST_F_LOG_ALL.
                client
                    .set_features(device_features | (1 << VHOST_F_LOG_ALL))
                    .unwrap();
                let vring_base = client.get_vring_base(0).unwrap();
                assert_eq!(vring_base, 3);

                let (mut read_end, write_end) = base::pipe().unwrap();
                assert!(client
                    .set_device_state_fd(
                        VhostUserTransferDirection::Save,
                        VhostUserMigrationPhase::Stopped,
                        &write_end,
                    )
                    .unwrap()
                    .is_none());
                drop(write_end);
                let mut saved_state = Vec::new();
                read_end.read_to_end(&mut saved_state).unwrap();
                client.check_device_state().unwrap();

                (saved_state, device_features)
            });

            let mut req_handler =
                BackendServer::new(server_conn, DeviceRequestHandler::new(FakeBackend::new()));

            // Setup & activate queue 0.
            handle_request(&mut req_handler, FrontendReq::SET_OWNER).unwrap();
            handle_request(&mut req_handler, FrontendReq::GET_FEATURES).unwrap();
            handle_request(&mut req_handler, FrontendReq::GET_PROTOCOL_FEATURES).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_PROTOCOL_FEATURES).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_FEATURES).unwrap();
            assert_eq!(req_handler.as_ref().as_ref().ack_features_count, 1);
            handle_request(&mut req_handler, FrontendReq::SET_MEM_TABLE).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_NUM).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_ADDR).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_BASE).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_CALL).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_KICK).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_ENABLE).unwrap();

            // Populate 3 single-descriptor writable chains in guest RAM before arming the
            // PagemapDirtyTracker so only subsequent device writes show up in the oracle.
            let backend_mem = req_handler.as_ref().mem.as_ref().unwrap().clone();
            let descs = [
                (BUF1_GPA, BUF1_LEN as u32),
                (BUF2_GPA, BUF2_LEN as u32),
                (BUF3_GPA, BUF3_LEN as u32),
            ];
            for (i, (addr, len)) in descs.iter().enumerate() {
                let desc = Desc {
                    addr: Le64::from(*addr),
                    len: Le32::from(*len),
                    flags: Le16::from(VRING_DESC_F_WRITE as u16),
                    next: Le16::from(0),
                };
                backend_mem
                    .write_obj_at_addr(desc, GuestAddress(DESC_TABLE + (i as u64) * 16))
                    .unwrap();
                backend_mem
                    .write_obj_at_addr(
                        Le16::from(i as u16),
                        GuestAddress(AVAIL_RING + 4 + (i as u64) * 2),
                    )
                    .unwrap();
            }
            backend_mem
                .write_obj_at_addr(Le16::from(3), GuestAddress(AVAIL_RING + 2))
                .unwrap();

            let pagemap = match PagemapDirtyTracker::new(&backend_mem) {
                Ok(tracker) => Some(tracker),
                Err(PagemapError::Unsupported) => None,
                Err(PagemapError::Io(e)) => panic!("PagemapDirtyTracker::new failed: {e}"),
            };

            // Release client to start dirty logging.
            step_tx.send(()).unwrap();

            handle_request(&mut req_handler, FrontendReq::SET_LOG_BASE).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_LOG_FD).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_FEATURES).unwrap();
            assert_eq!(
                req_handler.as_ref().as_ref().ack_features_count,
                1,
                "live VHOST_F_LOG_ALL toggle must not re-invoke backend.ack_features"
            );
            assert!(
                req_handler.as_ref().vrings[0].enabled,
                "live SET_FEATURES must not clobber vring.enabled"
            );
            handle_request(&mut req_handler, FrontendReq::SET_VRING_ADDR).unwrap();

            // Process chain 0 (writes BUF1_GPA..+0x1800 and USED_RING).
            {
                let mut queue_guard = req_handler.as_ref().as_ref().active_queues[0].lock();
                let queue = queue_guard.as_mut().unwrap();
                let mut chain = queue.pop().expect("chain 0 missing");
                chain.writer.write_all(&vec![0xabu8; BUF1_LEN]).unwrap();
                queue.add_used_with_bytes_written(chain, BUF1_LEN as u32);
            }
            assert_eq!(
                log_evt_wait.wait_timeout(Duration::from_secs(1)).unwrap(),
                EventWaitResult::Signaled
            );

            // Swap to log_shm_2.
            step_tx.send(()).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_LOG_BASE).unwrap();

            // Verify log_shm_1 captured payload pages + used ring and matches PagemapDirtyTracker.
            let log1_snapshot = read_bitmap(&log_shm_1, LOG_SIZE as usize);
            assert!(is_page_dirty(&log1_snapshot, BUF1_GPA));
            assert!(is_page_dirty(
                &log1_snapshot,
                BUF1_GPA + DIRTY_LOG_PAGE_SIZE
            ));
            assert!(is_page_dirty(&log1_snapshot, USED_RING));
            assert!(!is_page_dirty(&log1_snapshot, BUF2_GPA));

            if let Some(tracker) = &pagemap {
                let hw_ranges = tracker.harvest_and_rearm().unwrap();
                assert!(
                    !hw_ranges.is_empty(),
                    "PagemapDirtyTracker should observe hardware writes for chain 0"
                );
                for range in hw_ranges {
                    let mut gpa = range.start;
                    while gpa < range.end {
                        assert!(
                            is_page_dirty(&log1_snapshot, gpa),
                            "hardware dirty page {gpa:#x} missing from software DirtyBitmap"
                        );
                        gpa += DIRTY_LOG_PAGE_SIZE;
                    }
                }
            }

            // Process chain 1 after swap (must dirty log_shm_2 and leave log_shm_1 untouched).
            {
                let mut queue_guard = req_handler.as_ref().as_ref().active_queues[0].lock();
                let queue = queue_guard.as_mut().unwrap();
                let mut chain = queue.pop().expect("chain 1 missing");
                chain.writer.write_all(&vec![0xcdu8; BUF2_LEN]).unwrap();
                queue.add_used_with_bytes_written(chain, BUF2_LEN as u32);
            }
            assert_eq!(
                read_bitmap(&log_shm_1, LOG_SIZE as usize),
                log1_snapshot,
                "post-swap write leaked into previous dirty bitmap"
            );
            let log2_after_chain1 = read_bitmap(&log_shm_2, LOG_SIZE as usize);
            assert!(is_page_dirty(&log2_after_chain1, BUF2_GPA));
            assert!(is_page_dirty(&log2_after_chain1, USED_RING));
            assert!(!is_page_dirty(&log2_after_chain1, BUF1_GPA));

            // Stop dirty logging.
            step_tx.send(()).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_VRING_ADDR).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_FEATURES).unwrap();
            assert_eq!(req_handler.as_ref().as_ref().ack_features_count, 1);
            assert_eq!(
                req_handler.as_ref().acked_features & (1 << VHOST_F_LOG_ALL),
                0
            );

            // Process chain 2 after stopping dirty logging (must NOT dirty BUF3_GPA).
            {
                let mut queue_guard = req_handler.as_ref().as_ref().active_queues[0].lock();
                let queue = queue_guard.as_mut().unwrap();
                let mut chain = queue.pop().expect("chain 2 missing");
                chain.writer.write_all(&vec![0xefu8; BUF3_LEN]).unwrap();
                queue.add_used_with_bytes_written(chain, BUF3_LEN as u32);
            }
            let log2_after_stop = read_bitmap(&log_shm_2, LOG_SIZE as usize);
            assert!(!is_page_dirty(&log2_after_stop, BUF3_GPA));

            // Re-enable LOG_ALL, GET_VRING_BASE, and Save device state.
            step_tx.send(()).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_FEATURES).unwrap();
            assert_ne!(
                req_handler.as_ref().acked_features & (1 << VHOST_F_LOG_ALL),
                0
            );
            handle_request(&mut req_handler, FrontendReq::GET_VRING_BASE).unwrap();
            assert!(req_handler.as_ref().all_queues_stopped());
            handle_request(&mut req_handler, FrontendReq::SET_DEVICE_STATE_FD).unwrap();
            handle_request(&mut req_handler, FrontendReq::CHECK_DEVICE_STATE).unwrap();

            client_thread.join().unwrap()
        };

        // Phase 2: Restore into a fresh DeviceRequestHandler and verify:
        // - VHOST_F_LOG_ALL was stripped on Save
        // - Load keeps `has_acked_features == false` so post-restore SET_FEATURES invokes
        //   `backend.ack_features`
        // - reset_owner clears dirty-log state and feature tracking.
        {
            let (client_conn, server_conn) = vmm_vhost::Connection::pair().unwrap();
            let client_thread = std::thread::spawn(move || {
                let mut client = BackendClient::new(client_conn);
                client.set_owner().unwrap();
                let _ = client.get_features().unwrap();
                let proto = client.get_protocol_features().unwrap();
                client.set_protocol_features(proto).unwrap();
                client.set_need_reply(true);

                let (read_end, mut write_end) = base::pipe().unwrap();
                assert!(client
                    .set_device_state_fd(
                        VhostUserTransferDirection::Load,
                        VhostUserMigrationPhase::Stopped,
                        &read_end,
                    )
                    .unwrap()
                    .is_none());
                drop(read_end);
                write_end.write_all(&saved_state).unwrap();
                drop(write_end);
                client.check_device_state().unwrap();

                // Post-restore SET_FEATURES with the exact restored device_features.
                client.set_features(device_features).unwrap();
                client.reset_owner().unwrap();
            });

            let mut req_handler =
                BackendServer::new(server_conn, DeviceRequestHandler::new(FakeBackend::new()));

            handle_request(&mut req_handler, FrontendReq::SET_OWNER).unwrap();
            handle_request(&mut req_handler, FrontendReq::GET_FEATURES).unwrap();
            handle_request(&mut req_handler, FrontendReq::GET_PROTOCOL_FEATURES).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_PROTOCOL_FEATURES).unwrap();
            handle_request(&mut req_handler, FrontendReq::SET_DEVICE_STATE_FD).unwrap();
            handle_request(&mut req_handler, FrontendReq::CHECK_DEVICE_STATE).unwrap();

            assert_eq!(req_handler.as_ref().acked_features, device_features);
            assert_eq!(
                req_handler.as_ref().acked_features & (1 << VHOST_F_LOG_ALL),
                0
            );
            assert!(!req_handler.as_ref().has_acked_features);
            assert_eq!(req_handler.as_ref().as_ref().ack_features_count, 0);

            handle_request(&mut req_handler, FrontendReq::SET_FEATURES).unwrap();
            assert_eq!(
                req_handler.as_ref().as_ref().ack_features_count,
                1,
                "post-restore SET_FEATURES must invoke backend.ack_features"
            );
            assert!(req_handler.as_ref().has_acked_features);

            handle_request(&mut req_handler, FrontendReq::RESET_OWNER).unwrap();
            assert!(!req_handler.as_ref().owned);
            assert_eq!(req_handler.as_ref().acked_features, 0);
            assert!(!req_handler.as_ref().has_acked_features);

            client_thread.join().unwrap();
        }
    }
}
