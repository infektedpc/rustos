//! Device enumeration: the standard USB bring-up sequence.
//!
//! ```text
//!   Idle --reset port--> Resetting --read device descriptor--> Addressing
//!        --set address--> Addressed --read config--> Configured
//!        --set configuration--> Done
//! ```
//!
//! The control transfers themselves are done by the kernel's xHCI
//! driver; this module is the state machine plus the device tree, so
//! it is fully testable on the host with canned descriptors.

use crate::descriptor::{ConfigDescriptor, DeviceDescriptor, InterfaceDescriptor};
use crate::UsbError;
use alloc::vec::Vec;

/// USB speeds (from PORTSC speed field / device descriptor context).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbSpeed {
    Low,
    Full,
    High,
    Super,
    SuperPlus,
    Unknown(u8),
}

impl UsbSpeed {
    pub fn from_portsc_speed(v: u8) -> Self {
        match v {
            1 => UsbSpeed::Low,
            0 => UsbSpeed::Full,
            2 => UsbSpeed::High,
            3 => UsbSpeed::Super,
            4 => UsbSpeed::SuperPlus,
            other => UsbSpeed::Unknown(other),
        }
    }
}

/// Where a device is in the enumeration sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnumState {
    Idle,
    Resetting,
    Addressing,
    Addressed,
    Configured,
    Done,
    Failed,
}

/// One enumerated USB device.
#[derive(Debug, Clone)]
pub struct UsbDevice {
    /// USB address assigned by SET_ADDRESS (1..127).
    pub address: u8,
    /// Root-hub port number (1-based).
    pub port: u8,
    /// Hub depth: 0 = root hub, 1 = device on a hub, … (one hub level supported).
    pub hub_depth: u8,
    pub speed: UsbSpeed,
    pub device: DeviceDescriptor,
    pub config: Option<ConfigDescriptor>,
    /// Interfaces parsed from the configuration blob.
    pub interfaces: Vec<InterfaceDescriptor>,
    pub state: EnumState,
}

impl UsbDevice {
    pub fn new(port: u8, speed: UsbSpeed, device: DeviceDescriptor) -> Self {
        Self {
            address: 0,
            port,
            hub_depth: 0,
            speed,
            device,
            config: None,
            interfaces: Vec::new(),
            state: EnumState::Idle,
        }
    }

    pub fn is_hid_keyboard(&self) -> bool {
        self.interfaces.iter().any(|i| i.is_hid_keyboard())
    }
    pub fn is_hid_mouse(&self) -> bool {
        self.interfaces.iter().any(|i| i.is_hid_mouse())
    }
    pub fn is_mass_storage(&self) -> bool {
        self.interfaces.iter().any(|i| i.is_mass_storage_bot())
    }
}

/// The device tree: every device the controller has enumerated.
pub struct DeviceTree {
    devices: Vec<UsbDevice>,
    next_address: u8,
}

impl DeviceTree {
    pub fn new() -> Self {
        Self { devices: Vec::new(), next_address: 1 }
    }

    /// Assign the next free USB address (1..127, wrapping).
    pub fn alloc_address(&mut self) -> Result<u8, UsbError> {
        for _ in 0..127 {
            let addr = self.next_address;
            self.next_address = if self.next_address >= 127 { 1 } else { self.next_address + 1 };
            if !self.devices.iter().any(|d| d.address == addr) {
                return Ok(addr);
            }
        }
        Err(UsbError::QueueFull)
    }

    pub fn add(&mut self, dev: UsbDevice) {
        self.devices.push(dev);
    }

    pub fn get(&self, address: u8) -> Option<&UsbDevice> {
        self.devices.iter().find(|d| d.address == address)
    }

    pub fn get_mut(&mut self, address: u8) -> Option<&mut UsbDevice> {
        self.devices.iter_mut().find(|d| d.address == address)
    }

    pub fn remove(&mut self, address: u8) -> bool {
        let before = self.devices.len();
        self.devices.retain(|d| d.address != address);
        self.devices.len() != before
    }

    pub fn len(&self) -> usize {
        self.devices.len()
    }
    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    pub fn devices(&self) -> &[UsbDevice] {
        &self.devices
    }
}

impl Default for DeviceTree {
    fn default() -> Self {
        Self::new()
    }
}

/// Drives one device through the enumeration sequence. The caller
/// supplies descriptor bytes (in a kernel, from control transfers);
/// this struct validates them and advances the state machine.
pub struct Enumerator {
    pub state: EnumState,
    pub port: u8,
    pub speed: UsbSpeed,
    pub device: Option<DeviceDescriptor>,
    pub config: Option<ConfigDescriptor>,
    pub interfaces: Vec<InterfaceDescriptor>,
}

impl Enumerator {
    pub fn new(port: u8, speed: UsbSpeed) -> Self {
        Self {
            state: EnumState::Idle,
            port,
            speed,
            device: None,
            config: None,
            interfaces: Vec::new(),
        }
    }

    /// Step 1: the port has been reset by the controller.
    pub fn port_reset_done(&mut self) -> Result<(), UsbError> {
        if self.state != EnumState::Idle {
            return Err(UsbError::InvalidState);
        }
        self.state = EnumState::Resetting;
        Ok(())
    }

    /// Step 2: feed the 18-byte device descriptor (address 0).
    pub fn device_descriptor(&mut self, bytes: &[u8]) -> Result<(), UsbError> {
        if self.state != EnumState::Resetting {
            return Err(UsbError::InvalidState);
        }
        self.device = Some(DeviceDescriptor::parse(bytes)?);
        self.state = EnumState::Addressing;
        Ok(())
    }

    /// Step 3: SET_ADDRESS completed; `address` is the assigned address.
    pub fn address_assigned(&mut self, address: u8) -> Result<(), UsbError> {
        if self.state != EnumState::Addressing {
            return Err(UsbError::InvalidState);
        }
        if address == 0 || address > 127 {
            return Err(UsbError::BadDescriptor);
        }
        self.state = EnumState::Addressed;
        Ok(())
    }

    /// Step 4: feed the full configuration blob (config + interfaces +
    /// endpoints). Parses the config header and every interface descriptor.
    pub fn configuration(&mut self, blob: &[u8]) -> Result<(), UsbError> {
        if self.state != EnumState::Addressed {
            return Err(UsbError::InvalidState);
        }
        self.config = Some(ConfigDescriptor::parse(blob)?);
        self.interfaces.clear();
        crate::descriptor::walk_descriptors(blob, |dtype, bytes| {
            if dtype == crate::descriptor::dtype::INTERFACE {
                self.interfaces.push(InterfaceDescriptor::parse(bytes)?);
            }
            Ok(())
        })?;
        self.state = EnumState::Configured;
        Ok(())
    }

    /// Step 5: SET_CONFIGURATION completed — the device is usable.
    pub fn configuration_set(&mut self) -> Result<(), UsbError> {
        if self.state != EnumState::Configured {
            return Err(UsbError::InvalidState);
        }
        self.state = EnumState::Done;
        Ok(())
    }

    pub fn fail(&mut self) {
        self.state = EnumState::Failed;
    }

    /// Build the finished `UsbDevice` (only in state Done).
    pub fn finish(self, address: u8) -> Result<UsbDevice, UsbError> {
        if self.state != EnumState::Done {
            return Err(UsbError::InvalidState);
        }
        let device = self.device.ok_or(UsbError::InvalidState)?;
        Ok(UsbDevice {
            address,
            port: self.port,
            hub_depth: 0,
            speed: self.speed,
            device,
            config: self.config,
            interfaces: self.interfaces,
            state: EnumState::Done,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device_bytes() -> [u8; 18] {
        let mut b = [0u8; 18];
        b[0] = 18;
        b[1] = 1;
        b[2] = 0x00;
        b[3] = 0x02;
        b[7] = 64;
        b[8] = 0x34;
        b[9] = 0x12;
        b[10] = 0x78;
        b[11] = 0x56;
        b[17] = 1;
        b
    }

    fn config_blob() -> Vec<u8> {
        vec![
            9, 2, 25, 0, 1, 1, 0, 0x80, 50, // config
            9, 4, 0, 0, 1, 3, 1, 1, 0, // HID keyboard interface
            7, 5, 0x81, 0x03, 8, 0, 10, // interrupt IN endpoint
        ]
    }

    #[test]
    fn full_enumeration_sequence() {
        let mut e = Enumerator::new(1, UsbSpeed::High);
        assert_eq!(e.state, EnumState::Idle);
        e.port_reset_done().unwrap();
        e.device_descriptor(&device_bytes()).unwrap();
        assert_eq!(e.state, EnumState::Addressing);
        e.address_assigned(3).unwrap();
        e.configuration(&config_blob()).unwrap();
        assert_eq!(e.state, EnumState::Configured);
        assert_eq!(e.interfaces.len(), 1);
        assert!(e.interfaces[0].is_hid_keyboard());
        e.configuration_set().unwrap();
        let dev = e.finish(3).unwrap();
        assert_eq!(dev.address, 3);
        assert_eq!(dev.vendor_id(), 0x1234);
        assert!(dev.is_hid_keyboard());
    }

    #[test]
    fn out_of_order_steps_rejected() {
        let mut e = Enumerator::new(1, UsbSpeed::Full);
        assert_eq!(e.device_descriptor(&device_bytes()), Err(UsbError::InvalidState));
        assert_eq!(e.address_assigned(2), Err(UsbError::InvalidState));
        assert_eq!(e.configuration(&config_blob()), Err(UsbError::InvalidState));
        assert_eq!(e.configuration_set(), Err(UsbError::InvalidState));
        e.port_reset_done().unwrap();
        assert_eq!(e.port_reset_done(), Err(UsbError::InvalidState));
        // finish() consumes the enumerator and fails outside Done.
        let fresh = Enumerator::new(1, UsbSpeed::Full);
        assert!(fresh.finish(2).is_err());
    }

    #[test]
    fn bad_address_rejected() {
        let mut e = Enumerator::new(1, UsbSpeed::Full);
        e.port_reset_done().unwrap();
        e.device_descriptor(&device_bytes()).unwrap();
        assert_eq!(e.address_assigned(0), Err(UsbError::BadDescriptor));
        assert_eq!(e.address_assigned(128), Err(UsbError::BadDescriptor));
    }

    #[test]
    fn bad_device_descriptor_fails_enumeration() {
        let mut e = Enumerator::new(1, UsbSpeed::Full);
        e.port_reset_done().unwrap();
        assert_eq!(e.device_descriptor(&[0u8; 5]), Err(UsbError::TooShort));
        e.fail();
        assert_eq!(e.state, EnumState::Failed);
    }

    #[test]
    fn device_tree_allocates_addresses_and_finds_devices() {
        let mut tree = DeviceTree::new();
        assert_eq!(tree.alloc_address().unwrap(), 1);
        assert_eq!(tree.alloc_address().unwrap(), 2);
        let mut e = Enumerator::new(2, UsbSpeed::High);
        e.port_reset_done().unwrap();
        e.device_descriptor(&device_bytes()).unwrap();
        e.address_assigned(1).unwrap();
        e.configuration(&config_blob()).unwrap();
        e.configuration_set().unwrap();
        tree.add(e.finish(1).unwrap());
        assert_eq!(tree.len(), 1);
        assert!(tree.get(1).is_some());
        assert!(tree.get(2).is_none());
        assert!(tree.remove(1));
        assert!(tree.is_empty());
        assert!(!tree.remove(1));
    }

    #[test]
    fn speed_from_portsc() {
        assert_eq!(UsbSpeed::from_portsc_speed(2), UsbSpeed::High);
        assert_eq!(UsbSpeed::from_portsc_speed(0), UsbSpeed::Full);
        assert_eq!(UsbSpeed::from_portsc_speed(1), UsbSpeed::Low);
        assert_eq!(UsbSpeed::from_portsc_speed(9), UsbSpeed::Unknown(9));
    }
}

// Helper used by tests above (and handy for callers).
impl UsbDevice {
    pub fn vendor_id(&self) -> u16 {
        self.device.vendor_id
    }
    pub fn product_id(&self) -> u16 {
        self.device.product_id
    }
}
