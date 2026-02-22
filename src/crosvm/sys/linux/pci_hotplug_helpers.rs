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
