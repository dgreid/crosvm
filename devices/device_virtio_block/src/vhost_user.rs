// Copyright 2021 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod sys;

use anyhow::Context;
use cros_async::Executor;
use devices::virtio;
use devices::virtio::vhost_user_backend::handler::DeviceRequestHandler;
use devices::virtio::vhost_user_backend::handler::VhostUserDevice;
use devices::virtio::vhost_user_backend::VhostUserDeviceBuilder;
use devices::virtio::VirtioDevice;
use serde::Deserialize;
use serde::Serialize;
use snapshot::AnySnapshot;
pub use sys::start_device as run_block_device;
pub use sys::Options;
use vm_memory::GuestMemory;
use vmm_vhost::message::*;

use crate::asynchronous::BlockAsync;

const NUM_QUEUES: u16 = 16;

struct BlockBackend {
    inner: Box<BlockAsync>,

    avail_features: u64,
}

#[derive(Serialize, Deserialize)]
struct BlockBackendSnapshot {
    // `avail_features` don't need to be snapshotted, but they are
    // to be used to make sure that the proper features are used on `restore`.
    avail_features: u64,
}

impl VhostUserDeviceBuilder for BlockAsync {
    fn build(self: Box<Self>, _ex: &Executor) -> anyhow::Result<Box<dyn vmm_vhost::Backend>> {
        let avail_features = self.features() | 1 << VHOST_USER_F_PROTOCOL_FEATURES;
        let backend = BlockBackend {
            inner: self,
            avail_features,
        };
        let handler = DeviceRequestHandler::new(backend);
        Ok(Box::new(handler))
    }
}

impl VhostUserDevice for BlockBackend {
    fn max_queue_num(&self) -> usize {
        NUM_QUEUES as usize
    }

    fn features(&self) -> u64 {
        self.avail_features
    }

    fn protocol_features(&self) -> VhostUserProtocolFeatures {
        VhostUserProtocolFeatures::CONFIG
            | VhostUserProtocolFeatures::MQ
            | VhostUserProtocolFeatures::BACKEND_REQ
            | VhostUserProtocolFeatures::DEVICE_STATE
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        self.inner.read_config(offset, data)
    }

    fn reset(&mut self) {
        if let Err(e) = self.inner.reset() {
            base::error!("reset failed: {:#}", e);
        }
    }

    fn start_queue(
        &mut self,
        idx: usize,
        queue: virtio::Queue,
        mem: GuestMemory,
    ) -> anyhow::Result<()> {
        self.inner.start_queue(idx, queue, mem)
    }

    fn stop_queue(&mut self, idx: usize) -> anyhow::Result<virtio::Queue> {
        self.inner.stop_queue(idx)
    }

    fn enter_suspended_state(&mut self) -> anyhow::Result<()> {
        // TODO: This assumes that `reset` only stops workers which might not be true in the
        // future. Consider moving the `reset` code into a `stop_all_workers` method or, maybe,
        // make `stop_queue` implicitly stop a worker thread when there is no active queue.
        self.inner.reset()?;
        self.inner.flush_disk()?;
        Ok(())
    }

    fn snapshot(&mut self) -> anyhow::Result<AnySnapshot> {
        // The queue states are being snapshotted in the device handler.
        AnySnapshot::to_any(BlockBackendSnapshot {
            avail_features: self.avail_features,
        })
        .context("Failed to serialize BlockBackendSnapshot")
    }

    fn restore(&mut self, data: AnySnapshot) -> anyhow::Result<()> {
        let block_backend_snapshot: BlockBackendSnapshot =
            AnySnapshot::from_any(data).context("Failed to deserialize BlockBackendSnapshot")?;
        anyhow::ensure!(
            self.avail_features == block_backend_snapshot.avail_features,
            "Vhost user block restored avail_features do not match. Live: {:?}, snapshot: {:?}",
            self.avail_features,
            block_backend_snapshot.avail_features,
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::Read;
    use std::mem::size_of;
    use std::time::Duration;
    use std::time::Instant;

    use base::Event;
    use data_model::Le16;
    use data_model::Le32;
    use data_model::Le64;
    use devices::virtio::device_constants::block::virtio_blk_req_header;
    use devices::virtio::device_constants::block::VIRTIO_BLK_S_OK;
    use devices::virtio::device_constants::block::VIRTIO_BLK_T_OUT;
    use devices::virtio::Desc;
    use devices::virtio::Interrupt;
    use devices::virtio::QueueConfig;
    use disk::DiskFileParams;
    use disk::QcowFile;
    use hypervisor::ProtectionType;
    use tempfile::NamedTempFile;
    use virtio_sys::virtio_ring::VRING_DESC_F_NEXT;
    use virtio_sys::virtio_ring::VRING_DESC_F_WRITE;
    use vm_memory::GuestAddress;

    use super::*;
    use crate::DiskOption;

    #[test]
    fn qcow2_suspend_flushes_metadata_caches() {
        const DESC_TABLE: u64 = 0x1000;
        const AVAIL_RING: u64 = 0x2000;
        const USED_RING: u64 = 0x3000;
        const REQ_HDR: u64 = 0x10000;
        const DATA_ADDR: u64 = 0x11000;
        const STATUS_ADDR: u64 = 0x12000;
        const QUEUE_SIZE: u16 = 16;

        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path().to_path_buf();
        let qcow_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let qcow = QcowFile::new(
            qcow_file,
            DiskFileParams {
                path: path.clone(),
                lock: false,
                ..Default::default()
            },
            1024 * 1024,
        )
        .unwrap();

        let features = virtio::base_features(ProtectionType::Unprotected);
        let disk_option = DiskOption::default();
        let block = Box::new(
            BlockAsync::new(features, Box::new(qcow), &disk_option, None, None, None).unwrap(),
        );
        let avail_features = block.features() | 1 << VHOST_USER_F_PROTOCOL_FEATURES;
        let mut backend = BlockBackend {
            inner: block,
            avail_features,
        };

        let mem = GuestMemory::new(&[(GuestAddress(0), 0x40000)]).unwrap();
        let payload = vec![0x5au8; 4096];
        mem.write_obj_at_addr(
            virtio_blk_req_header {
                req_type: Le32::from(VIRTIO_BLK_T_OUT),
                reserved: Le32::from(0),
                sector: Le64::from(0),
            },
            GuestAddress(REQ_HDR),
        )
        .unwrap();
        mem.write_all_at_addr(&payload, GuestAddress(DATA_ADDR))
            .unwrap();
        mem.write_obj_at_addr(0xffu8, GuestAddress(STATUS_ADDR))
            .unwrap();

        let descs = [
            Desc {
                addr: Le64::from(REQ_HDR),
                len: Le32::from(size_of::<virtio_blk_req_header>() as u32),
                flags: Le16::from(VRING_DESC_F_NEXT as u16),
                next: Le16::from(1),
            },
            Desc {
                addr: Le64::from(DATA_ADDR),
                len: Le32::from(payload.len() as u32),
                flags: Le16::from(VRING_DESC_F_NEXT as u16),
                next: Le16::from(2),
            },
            Desc {
                addr: Le64::from(STATUS_ADDR),
                len: Le32::from(1),
                flags: Le16::from(VRING_DESC_F_WRITE as u16),
                next: Le16::from(0),
            },
        ];
        for (i, desc) in descs.iter().enumerate() {
            mem.write_obj_at_addr(*desc, GuestAddress(DESC_TABLE + (i as u64) * 16))
                .unwrap();
        }
        mem.write_obj_at_addr(Le16::from(0), GuestAddress(AVAIL_RING + 4))
            .unwrap();
        mem.write_obj_at_addr(Le16::from(1), GuestAddress(AVAIL_RING + 2))
            .unwrap();

        let mut queue_config = QueueConfig::new(QUEUE_SIZE, 0);
        queue_config.set_size(QUEUE_SIZE);
        queue_config.set_desc_table(GuestAddress(DESC_TABLE));
        queue_config.set_avail_ring(GuestAddress(AVAIL_RING));
        queue_config.set_used_ring(GuestAddress(USED_RING));
        queue_config.set_ready(true);

        let kick_evt = Event::new().unwrap();
        let interrupt = Interrupt::new_for_test();
        let queue = queue_config
            .activate(&mem, kick_evt.try_clone().unwrap(), interrupt.clone())
            .unwrap();

        backend.start_queue(0, queue, mem.clone()).unwrap();
        kick_evt.signal().unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let used_idx = mem
                .read_obj_from_addr::<Le16>(GuestAddress(USED_RING + 2))
                .unwrap()
                .to_native();
            if used_idx == 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for block write request to complete"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let status = mem
            .read_obj_from_addr::<u8>(GuestAddress(STATUS_ADDR))
            .unwrap();
        assert_eq!(status, VIRTIO_BLK_S_OK);

        let _queue = backend.stop_queue(0).unwrap();
        backend.enter_suspended_state().unwrap();

        // Reopen the QCOW2 image before dropping `backend` so this test verifies that
        // `enter_suspended_state()` itself flushed newly allocated L1/L2/refcount tables to disk.
        let mut reopened = QcowFile::from(
            OpenOptions::new().read(true).open(&path).unwrap(),
            DiskFileParams {
                path: path.clone(),
                is_read_only: true,
                lock: false,
                ..Default::default()
            },
        )
        .unwrap();
        let mut read_back = vec![0u8; payload.len()];
        reopened.read_exact(&mut read_back).unwrap();
        assert_eq!(read_back, payload);

        drop(backend);
    }
}
