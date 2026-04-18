// Copyright 2023 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Helper functions for PCI hotplug.

#![deny(missing_docs)]

use std::os::unix::net::UnixStream;

use anyhow::Context;
use anyhow::Result;
use base::RawDescriptor;
use device_virtio_block::BlockAsync;
use device_virtio_block::BlockPciHotplugResourceCarrier;
use device_virtio_net::NetPciHotplugResourceCarrier;
use devices::virtio;
use devices::virtio::VhostUserFrontend;
use devices::HotPluggable;
use devices::IntxParameter;
use devices::IrqLevelEvent;
use devices::PciAddress;
use devices::PciDevice;
use devices::PciDeviceError;
use devices::PciInterruptPin;
use devices::VhostUserBlockResourceCarrier;
use devices::VirtioPciDevice;
use hypervisor::ProtectionType;
use serde::Deserialize;
use serde::Serialize;
use vm_memory::GuestMemory;

/// Delegates a method call to the inner carrier variant.
macro_rules! carrier_delegate {
    ($self:ident, $method:ident $(, $arg:expr)*) => {
        match $self {
            PciHotplugResourceCarrier::VirtioNet(c) => c.$method($($arg),*),
            PciHotplugResourceCarrier::VirtioBlock(c) => c.$method($($arg),*),
            PciHotplugResourceCarrier::VhostUserBlock(c) => c.$method($($arg),*),
        }
    }
}

/// A PciHotplugResourceCarrier moves resources for PCI device across process boundary.
///
/// PciHotplugResourceCarrier can be sent across processes using De/Serialize. All the variants
/// shall be able to convert into a HotPluggable device.
#[derive(Serialize, Deserialize)]
pub enum PciHotplugResourceCarrier {
    /// virtio-net device.
    VirtioNet(NetPciHotplugResourceCarrier),
    /// virtio-block device.
    VirtioBlock(BlockPciHotplugResourceCarrier),
    /// vhost-user-block device.
    VhostUserBlock(VhostUserBlockResourceCarrier),
}

impl PciHotplugResourceCarrier {
    /// Returns debug label for the target device.
    #[allow(dead_code)]
    pub fn debug_label(&self) -> String {
        carrier_delegate!(self, debug_label)
    }

    /// A vector of device-specific file descriptors that must be kept open
    /// after jailing. Must be called before the process is jailed.
    #[allow(dead_code)]
    pub fn keep_rds(&self) -> Vec<RawDescriptor> {
        carrier_delegate!(self, keep_rds)
    }
    /// Allocate the preferred address to the device.
    pub fn allocate_address(
        &mut self,
        preferred_address: PciAddress,
        resources: &mut resources::SystemAllocator,
    ) -> std::result::Result<(), PciDeviceError> {
        carrier_delegate!(self, allocate_address, preferred_address, resources)
    }
    /// Assign a legacy PCI IRQ to this device.
    /// The device may write to `irq_evt` to trigger an interrupt.
    /// When `irq_resample_evt` is signaled, the device should re-assert `irq_evt` if necessary.
    pub fn assign_irq(&mut self, irq_evt: IrqLevelEvent, pin: PciInterruptPin, irq_num: u32) {
        carrier_delegate!(self, assign_irq, irq_evt, pin, irq_num)
    }
}

/// Builds HotPlugPci from NetPciHotplugResourceCarrier and NetLocalParameters.
pub fn build_hotplug_net_device(
    net_carrier_device: NetPciHotplugResourceCarrier,
    net_local_parameters: NetLocalParameters,
) -> Result<Box<dyn HotPluggable>> {
    let pci_address = net_carrier_device
        .pci_address
        .context("PCI address not allocated")?;
    let virtio_device = net_carrier_device
        .net_param
        .create_net_device(net_local_parameters.protection_type)
        .context("create virtio device")?;
    let mut virtio_pci_device = VirtioPciDevice::new(
        net_local_parameters.guest_memory,
        virtio_device,
        net_carrier_device.msi_device_tube,
        true,
        None,
        net_carrier_device.ioevent_vm_memory_client,
        net_carrier_device.vm_control_tube,
    )
    .context("create virtio PCI device")?;
    virtio_pci_device
        .set_pci_address(pci_address)
        .context("set PCI address")?;
    virtio_pci_device
        .configure_io_bars()
        .context("configure IO BAR")?;
    virtio_pci_device
        .configure_device_bars()
        .context("configure device BAR")?;
    let IntxParameter {
        irq_evt,
        irq_num,
        pin,
    } = net_carrier_device
        .intx_parameter
        .context("Missing INTx parameter.")?;
    virtio_pci_device.assign_irq(irq_evt, pin, irq_num);
    Ok(Box::new(virtio_pci_device))
}

/// Builds HotPlugPci from BlockPciHotplugResourceCarrier and BlockLocalParameters.
pub fn build_hotplug_block_device(
    block_carrier: BlockPciHotplugResourceCarrier,
    local_parameters: BlockLocalParameters,
) -> Result<Box<dyn HotPluggable>> {
    let pci_address = block_carrier
        .pci_address
        .context("PCI address not allocated")?;
    let disk_image = block_carrier
        .disk_option
        .open()
        .context("open disk image")?;
    let base_features = virtio::base_features(local_parameters.protection_type);
    let virtio_device = Box::new(
        BlockAsync::new(
            base_features,
            disk_image,
            &block_carrier.disk_option,
            None, // control_tube
            None, // queue_size
            None, // num_queues
        )
        .context("create block device")?,
    );
    let mut virtio_pci_device = VirtioPciDevice::new(
        local_parameters.guest_memory,
        virtio_device,
        block_carrier.msi_device_tube,
        true,
        None,
        block_carrier.ioevent_vm_memory_client,
        block_carrier.vm_control_tube,
    )
    .context("create virtio PCI device")?;
    virtio_pci_device
        .set_pci_address(pci_address)
        .context("set PCI address")?;
    virtio_pci_device
        .configure_io_bars()
        .context("configure IO BAR")?;
    virtio_pci_device
        .configure_device_bars()
        .context("configure device BAR")?;
    let IntxParameter {
        irq_evt,
        irq_num,
        pin,
    } = block_carrier
        .intx_parameter
        .context("Missing INTx parameter.")?;
    virtio_pci_device.assign_irq(irq_evt, pin, irq_num);
    Ok(Box::new(virtio_pci_device))
}

/// Additional parameters required on the destination process to configure net VirtioPciDevice.
pub struct NetLocalParameters {
    guest_memory: GuestMemory,
    protection_type: ProtectionType,
}

impl NetLocalParameters {
    /// Constructs NetLocalParameters.
    pub fn new(guest_memory: GuestMemory, protection_type: ProtectionType) -> Self {
        Self {
            guest_memory,
            protection_type,
        }
    }
}

/// Additional parameters required on the destination process to configure block VirtioPciDevice.
pub struct BlockLocalParameters {
    guest_memory: GuestMemory,
    protection_type: ProtectionType,
}

impl BlockLocalParameters {
    /// Constructs BlockLocalParameters.
    pub fn new(guest_memory: GuestMemory, protection_type: ProtectionType) -> Self {
        Self {
            guest_memory,
            protection_type,
        }
    }
}

/// Additional parameters required on the destination process to configure vhost-user-block
/// VirtioPciDevice.
pub struct VhostUserBlockLocalParameters {
    guest_memory: GuestMemory,
    protection_type: ProtectionType,
}

impl VhostUserBlockLocalParameters {
    /// Constructs VhostUserBlockLocalParameters.
    pub fn new(guest_memory: GuestMemory, protection_type: ProtectionType) -> Self {
        Self {
            guest_memory,
            protection_type,
        }
    }
}

/// Builds HotPlugPci from VhostUserBlockResourceCarrier and VhostUserBlockLocalParameters.
pub fn build_hotplug_vhost_user_block_device(
    carrier: VhostUserBlockResourceCarrier,
    local_parameters: VhostUserBlockLocalParameters,
) -> Result<Box<dyn HotPluggable>> {
    let pci_address = carrier.pci_address.context("PCI address not allocated")?;
    let connection: vmm_vhost::Connection = UnixStream::connect(&carrier.socket_path)
        .context("connect to vhost-user socket")?
        .try_into()
        .context("failed to construct Connection from UnixStream")?;
    let base_features = virtio::base_features(local_parameters.protection_type);
    let virtio_device = Box::new(
        VhostUserFrontend::new(
            virtio::DeviceType::Block,
            base_features,
            connection,
            carrier.vm_evt_wrtube,
            carrier.max_queue_size,
            Some(pci_address),
            /* is_remote_backend= */ true,
        )
        .context("create vhost-user frontend")?,
    );
    let mut virtio_pci_device = VirtioPciDevice::new(
        local_parameters.guest_memory,
        virtio_device,
        carrier.msi_device_tube,
        true,
        None,
        carrier.ioevent_vm_memory_client,
        carrier.vm_control_tube,
    )
    .context("create virtio PCI device")?;
    virtio_pci_device
        .set_pci_address(pci_address)
        .context("set PCI address")?;
    virtio_pci_device
        .configure_io_bars()
        .context("configure IO BAR")?;
    virtio_pci_device
        .configure_device_bars()
        .context("configure device BAR")?;
    let IntxParameter {
        irq_evt,
        irq_num,
        pin,
    } = carrier.intx_parameter.context("Missing INTx parameter.")?;
    virtio_pci_device.assign_irq(irq_evt, pin, irq_num);
    Ok(Box::new(virtio_pci_device))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use base::Tube;
    use device_virtio_block::DiskOption;
    use device_virtio_net::NetParameters;
    use device_virtio_net::NetParametersMode;
    use resources::AddressRange;
    use resources::SystemAllocator;
    use resources::SystemAllocatorConfig;
    use vm_control::api::VmMemoryClient;

    use super::*;

    fn test_allocator() -> SystemAllocator {
        SystemAllocator::new(
            SystemAllocatorConfig {
                io: Some(AddressRange {
                    start: 0x1000,
                    end: 0xffff,
                }),
                low_mmio: AddressRange {
                    start: 0x3000_0000,
                    end: 0x3000_ffff,
                },
                high_mmio: AddressRange {
                    start: 0x1_0000_0000,
                    end: 0x1_ffff_ffff,
                },
                platform_mmio: None,
                first_irq: 5,
            },
            None,
            &[],
        )
        .unwrap()
    }

    fn test_addr() -> PciAddress {
        PciAddress {
            bus: 1,
            dev: 0,
            func: 0,
        }
    }

    fn net_params() -> NetParameters {
        NetParameters {
            mode: NetParametersMode::TapName {
                tap_name: "t".to_owned(),
                mac: None,
            },
            vq_pairs: None,
            vhost_net: None,
            packed_queue: false,
            pci_address: None,
            mrg_rxbuf: false,
        }
    }

    fn new_net_carrier() -> NetPciHotplugResourceCarrier {
        let (_msi_h, msi_d) = Tube::pair().unwrap();
        let (_io_h, io_d) = Tube::pair().unwrap();
        let (_vmc_h, vmc_d) = Tube::pair().unwrap();
        NetPciHotplugResourceCarrier::new(net_params(), msi_d, VmMemoryClient::new(io_d), vmc_d)
    }

    fn new_block_carrier() -> BlockPciHotplugResourceCarrier {
        let (_msi_h, msi_d) = Tube::pair().unwrap();
        let (_io_h, io_d) = Tube::pair().unwrap();
        let (_vmc_h, vmc_d) = Tube::pair().unwrap();
        BlockPciHotplugResourceCarrier::new(
            DiskOption::default(),
            msi_d,
            VmMemoryClient::new(io_d),
            vmc_d,
        )
    }

    fn new_vhost_user_block_carrier() -> VhostUserBlockResourceCarrier {
        let (_msi_h, msi_d) = Tube::pair().unwrap();
        let (_io_h, io_d) = Tube::pair().unwrap();
        let (_vmc_h, vmc_d) = Tube::pair().unwrap();
        let (_evt_h, evt_d) = Tube::pair().unwrap();
        let evt_send = evt_d.try_clone_send_tube().unwrap();
        VhostUserBlockResourceCarrier::new(
            PathBuf::from("/tmp/test.sock"),
            None,
            msi_d,
            VmMemoryClient::new(io_d),
            vmc_d,
            evt_send,
        )
    }

    #[test]
    fn debug_labels() {
        assert_eq!(
            PciHotplugResourceCarrier::VirtioNet(new_net_carrier()).debug_label(),
            "virtio-net"
        );
        assert_eq!(
            PciHotplugResourceCarrier::VirtioBlock(new_block_carrier()).debug_label(),
            "virtio-block"
        );
        assert_eq!(
            PciHotplugResourceCarrier::VhostUserBlock(new_vhost_user_block_carrier()).debug_label(),
            "vhost-user-block"
        );
    }

    #[test]
    fn net_keep_rds_without_irq() {
        let c = PciHotplugResourceCarrier::VirtioNet(new_net_carrier());
        assert_eq!(c.keep_rds().len(), 2);
    }

    #[test]
    fn block_keep_rds_without_irq() {
        let c = PciHotplugResourceCarrier::VirtioBlock(new_block_carrier());
        assert_eq!(c.keep_rds().len(), 2);
    }

    // vhost-user-block uniquely threads vm_evt_wrtube through keep_rds.
    #[test]
    fn vhost_user_block_keep_rds_includes_vm_evt_wrtube() {
        let c = PciHotplugResourceCarrier::VhostUserBlock(new_vhost_user_block_carrier());
        assert_eq!(c.keep_rds().len(), 3);
    }

    #[test]
    fn keep_rds_includes_irq_after_assign() {
        let mut c = PciHotplugResourceCarrier::VhostUserBlock(new_vhost_user_block_carrier());
        let pre = c.keep_rds().len();
        c.assign_irq(IrqLevelEvent::new().unwrap(), PciInterruptPin::IntA, 5);
        assert_eq!(c.keep_rds().len(), pre + 2);
    }

    #[test]
    fn allocate_address_reserves_exactly_once() {
        let mut allocator = test_allocator();
        let addr = test_addr();
        let mut c = PciHotplugResourceCarrier::VirtioBlock(new_block_carrier());

        c.allocate_address(addr, &mut allocator).unwrap();
        c.allocate_address(addr, &mut allocator).unwrap();
        assert!(!allocator.reserve_pci(addr, "other".to_owned()));
    }

    #[test]
    fn allocate_address_rejects_different_address_after_first() {
        let mut allocator = test_allocator();
        let first = test_addr();
        let second = PciAddress {
            bus: 1,
            dev: 1,
            func: 0,
        };
        let mut c = PciHotplugResourceCarrier::VirtioNet(new_net_carrier());

        c.allocate_address(first, &mut allocator).unwrap();
        assert!(matches!(
            c.allocate_address(second, &mut allocator),
            Err(PciDeviceError::PciAllocationFailed)
        ));
    }

    #[test]
    fn allocate_address_fails_if_slot_taken() {
        let mut allocator = test_allocator();
        let addr = test_addr();
        assert!(allocator.reserve_pci(addr, "sitter".to_owned()));

        let mut c = PciHotplugResourceCarrier::VhostUserBlock(new_vhost_user_block_carrier());
        assert!(matches!(
            c.allocate_address(addr, &mut allocator),
            Err(PciDeviceError::PciAllocationFailed)
        ));
    }

    // Regression for the PCI-address-leak-on-failure path: after a carrier reserves an address and
    // that address is released (as cleanup_hotplug_resources would do on a failed hotplug), a
    // fresh carrier must be able to reserve the same slot.
    #[test]
    fn released_address_is_reusable_by_next_carrier() {
        let mut allocator = test_allocator();
        let addr = test_addr();

        let mut first = PciHotplugResourceCarrier::VirtioNet(new_net_carrier());
        first.allocate_address(addr, &mut allocator).unwrap();
        assert!(!allocator.reserve_pci(addr, "other".to_owned()));

        assert!(allocator.release_pci(addr));

        let mut second = PciHotplugResourceCarrier::VirtioBlock(new_block_carrier());
        second.allocate_address(addr, &mut allocator).unwrap();
    }
}
