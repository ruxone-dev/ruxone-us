// SPDX-License-Identifier: GPL-2.0-or-later
//! Userspace USB transport for Microsoft's Xbox Wireless receivers.
//!
//! This layer does not load firmware or initialize the MT76 radio. Opening it
//! requires an explicit claim and fails if a kernel driver owns interface 0.

use std::ffi::c_void;
use std::fmt;
use std::time::{Duration, Instant};

pub const VENDOR_ID: u16 = 0x045e;
/// The receivers driven, in order of preference when several are present.
/// xone drives all four alike (same interface and endpoints); only `02fe`
/// has been tested with this driver.
pub const PRODUCT_IDS: [u16; 4] = [0x02fe, 0x02e6, 0x02f9, 0x091e];
const INTERFACE: libc::c_int = 0;
const EP_IN_COMMAND: u8 = 0x85;
const EP_IN_WLAN: u8 = 0x84;
const EP_OUT: u8 = 0x04;
const COMMAND_BUFFER_SIZE: usize = 0x0654;
const WLAN_BUFFER_SIZE: usize = 0x8400;
const TIMEOUT_MS: u32 = 1_000;
/// For packets that may be lost, such as audio.
const OPTIONAL_TIMEOUT_MS: u32 = 4;
const LIBUSB_ERROR_TIMEOUT: i32 = -7;
const TELEMETRY_TIMEOUT_MS: u32 = 5;
const LIBUSB_ERROR_NO_DEVICE: i32 = -4;
const CFG_REGISTER: u32 = 1 << 30;
const MAX_MCU_PAYLOAD: usize = 0x3800;

/// Where a receiver is plugged in: USB bus number and the port numbers
/// from the root hub down, as sysfs names it (`3-1.2`). Unlike the device
/// address it stays the same when the receiver re-enumerates after its
/// firmware starts.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Port {
    pub bus: u8,
    pub path: Vec<u8>,
}

impl Port {
    /// The longest port path USB allows (libusb: 7).
    pub const MAX_DEPTH: usize = 7;

    /// Parse a sysfs device name such as `3-1.2`; `None` for interfaces
    /// (`3-1.2:1.0`), root hubs (`usb3`) and anything else.
    pub fn parse(name: &str) -> Option<Self> {
        let (bus, path) = name.split_once('-')?;
        let bus = bus.parse().ok()?;
        let path: Vec<u8> = path
            .split('.')
            .map(|p| p.parse().ok().filter(|&n| n > 0))
            .collect::<Option<_>>()?;
        (!path.is_empty() && path.len() <= Self::MAX_DEPTH).then_some(Self { bus, path })
    }
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-", self.bus)?;
        for (i, number) in self.path.iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            write!(f, "{number}")?;
        }
        Ok(())
    }
}

/// Which receiver to open: a product, and with several receivers the
/// port it is plugged into. Without a port the first `product` found.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Target {
    pub product: u16,
    pub port: Option<Port>,
}

impl Target {
    pub const fn any(product: u16) -> Self {
        Self {
            product,
            port: None,
        }
    }
}

/// What `UsbOps::open` looks for in the device list.
#[derive(Clone, Copy, Debug)]
struct Wanted<'a> {
    product: u16,
    port: Option<&'a Port>,
    location: Option<(u8, u8)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UsbError {
    ExplicitClaimRequired,
    Init(i32),
    NotFoundOrInaccessible,
    DriverBound,
    DriverStatus(i32),
    WrongDevice {
        expected: (u8, u8),
        actual: (u8, u8),
    },
    Claim(i32),
    Reset(i32),
    InvalidBufferSize,
    Transfer(i32),
    Control(i32),
    ShortControl {
        expected: usize,
        received: usize,
    },
    InvalidTransferLength(i32),
    ShortWrite {
        requested: usize,
        sent: usize,
    },
    StaleHandle,
    InvalidTimeout,
    DeadlineExceeded,
    /// A numbered MCU command got no answer after every try.
    McuNoAnswer,
    /// The firmware answered a numbered MCU command with an error event.
    McuError(u8),
}

impl fmt::Display for UsbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for UsbError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InEndpoint {
    Command,
    Wlan,
}

impl InEndpoint {
    const fn address(self) -> u8 {
        match self {
            Self::Command => EP_IN_COMMAND,
            Self::Wlan => EP_IN_WLAN,
        }
    }

    pub const fn buffer_size(self) -> usize {
        match self {
            Self::Command => COMMAND_BUFFER_SIZE,
            Self::Wlan => WLAN_BUFFER_SIZE,
        }
    }
}

/// `struct libusb_device_descriptor`.
#[repr(C)]
#[derive(Default)]
struct DeviceDescriptor {
    length: u8,
    descriptor_type: u8,
    bcd_usb: u16,
    class: u8,
    subclass: u8,
    protocol: u8,
    max_packet_size0: u8,
    vendor: u16,
    product: u16,
    bcd_device: u16,
    manufacturer: u8,
    product_string: u8,
    serial_number: u8,
    configurations: u8,
}

#[link(name = "usb-1.0")]
unsafe extern "C" {
    fn libusb_init(context: *mut *mut c_void) -> libc::c_int;
    fn libusb_exit(context: *mut c_void);
    fn libusb_get_device_list(context: *mut c_void, list: *mut *mut *mut c_void) -> isize;
    fn libusb_free_device_list(list: *mut *mut c_void, unref_devices: libc::c_int);
    fn libusb_get_device_descriptor(
        device: *mut c_void,
        descriptor: *mut DeviceDescriptor,
    ) -> libc::c_int;
    fn libusb_get_port_numbers(
        device: *mut c_void,
        numbers: *mut u8,
        length: libc::c_int,
    ) -> libc::c_int;
    fn libusb_open(device: *mut c_void, handle: *mut *mut c_void) -> libc::c_int;
    fn libusb_reset_device(handle: *mut c_void) -> libc::c_int;
    fn libusb_close(handle: *mut c_void);
    fn libusb_get_device(handle: *mut c_void) -> *mut c_void;
    fn libusb_get_bus_number(device: *mut c_void) -> u8;
    fn libusb_get_device_address(device: *mut c_void) -> u8;
    fn libusb_kernel_driver_active(handle: *mut c_void, interface: libc::c_int) -> libc::c_int;
    fn libusb_claim_interface(handle: *mut c_void, interface: libc::c_int) -> libc::c_int;
    fn libusb_release_interface(handle: *mut c_void, interface: libc::c_int) -> libc::c_int;
    fn libusb_bulk_transfer(
        handle: *mut c_void,
        endpoint: u8,
        data: *mut u8,
        length: libc::c_int,
        transferred: *mut libc::c_int,
        timeout: u32,
    ) -> libc::c_int;
    fn libusb_control_transfer(
        handle: *mut c_void,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: *mut u8,
        length: u16,
        timeout: u32,
    ) -> libc::c_int;
}

/// Encodes the MT76 command envelope without touching USB.
pub fn encode_mcu_command(command: u8, payload: &[u8]) -> Result<Vec<u8>, UsbError> {
    encode_mcu_command_seq(command, 0, payload)
}

/// As [`encode_mcu_command`], with a command sequence number (bits 19:16).
/// The firmware answers numbered commands (1..=15); sequence 0 is never
/// answered, which is how xone sends everything.
pub fn encode_mcu_command_seq(command: u8, seq: u8, payload: &[u8]) -> Result<Vec<u8>, UsbError> {
    if command > 0x7f || seq > 0x0f || payload.len() > MAX_MCU_PAYLOAD {
        return Err(UsbError::InvalidBufferSize);
    }
    let padded = (payload.len() + 3) & !3;
    let mut packet = vec![0; 4 + padded + 4];
    let header = (1u32 << 30)
        | (2u32 << 27)
        | (u32::from(command) << 20)
        | (u32::from(seq) << 16)
        | padded as u32;
    packet[..4].copy_from_slice(&header.to_le_bytes());
    packet[4..4 + payload.len()].copy_from_slice(payload);
    Ok(packet)
}

#[derive(Clone, Copy)]
struct ControlRequest {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
}

#[derive(Clone, Copy)]
enum ControlMode {
    Required,
    /// Another try follows a failed transfer unless the device is gone.
    First,
    Telemetry,
}

// All FFI is confined to this implementation. The private operations seam lets
// tests exercise the same session state machine without opening a USB device.
trait UsbOps {
    fn init(&self, context: &mut *mut c_void) -> i32;
    fn exit(&self, context: *mut c_void);
    fn open(&self, context: *mut c_void, wanted: Wanted<'_>) -> *mut c_void;
    fn close(&self, handle: *mut c_void);
    fn driver_active(&self, handle: *mut c_void) -> i32;
    fn location(&self, handle: *mut c_void) -> (u8, u8);
    fn claim(&self, handle: *mut c_void) -> i32;
    fn release(&self, handle: *mut c_void) -> i32;
    fn reset(&self, handle: *mut c_void) -> i32;
    fn bulk_read(
        &self,
        handle: *mut c_void,
        endpoint: u8,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> (i32, i32);
    fn bulk_write(
        &self,
        handle: *mut c_void,
        endpoint: u8,
        data: &[u8],
        timeout_ms: u32,
    ) -> (i32, i32);
    fn control(
        &self,
        handle: *mut c_void,
        request: ControlRequest,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> i32;
}

struct LibUsbOps;

impl UsbOps for LibUsbOps {
    fn init(&self, context: &mut *mut c_void) -> i32 {
        // SAFETY: context is writable storage for a libusb context pointer.
        unsafe { libusb_init(context) }
    }
    fn exit(&self, context: *mut c_void) {
        // SAFETY: called only after successful init.
        unsafe { libusb_exit(context) }
    }
    fn open(&self, context: *mut c_void, wanted: Wanted<'_>) -> *mut c_void {
        let mut list = std::ptr::null_mut();
        // SAFETY: context is live; list is writable storage for the list pointer.
        let count = unsafe { libusb_get_device_list(context, &mut list) };
        let Ok(count) = usize::try_from(count) else {
            return std::ptr::null_mut();
        };
        // SAFETY: libusb returned `count` valid device pointers at `list`.
        let devices = unsafe { std::slice::from_raw_parts(list, count) };
        let mut handle = std::ptr::null_mut();
        for &device in devices {
            if device_matches(device, wanted) {
                // SAFETY: device is in the live list; handle is writable.
                if unsafe { libusb_open(device, &mut handle) } != 0 {
                    handle = std::ptr::null_mut();
                }
                // The first match only, as libusb_open_device_with_vid_pid.
                break;
            }
        }
        // SAFETY: list came from libusb_get_device_list; an open handle
        // keeps its own reference to the device.
        unsafe { libusb_free_device_list(list, 1) };
        handle
    }
    fn close(&self, handle: *mut c_void) {
        // SAFETY: handle came from a successful open.
        unsafe { libusb_close(handle) }
    }
    fn driver_active(&self, handle: *mut c_void) -> i32 {
        // SAFETY: handle is live; this query does not change driver state.
        unsafe { libusb_kernel_driver_active(handle, INTERFACE) }
    }
    fn location(&self, handle: *mut c_void) -> (u8, u8) {
        // SAFETY: handle is live; its device remains valid until close.
        let device = unsafe { libusb_get_device(handle) };
        // SAFETY: device belongs to the live handle.
        unsafe {
            (
                libusb_get_bus_number(device),
                libusb_get_device_address(device),
            )
        }
    }
    fn claim(&self, handle: *mut c_void) -> i32 {
        // SAFETY: handle is live and driver query reported no owner.
        unsafe { libusb_claim_interface(handle, INTERFACE) }
    }
    fn reset(&self, handle: *mut c_void) -> i32 {
        // SAFETY: the caller holds a live, claimed device handle.
        unsafe { libusb_reset_device(handle) }
    }
    fn release(&self, handle: *mut c_void) -> i32 {
        // SAFETY: this session successfully claimed interface 0. Release is
        // best effort after unplug; close still follows.
        unsafe { libusb_release_interface(handle, INTERFACE) }
    }
    fn bulk_read(
        &self,
        handle: *mut c_void,
        endpoint: u8,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> (i32, i32) {
        let mut transferred = 0;
        // SAFETY: data is writable for its requested length and handle is live.
        let status = unsafe {
            libusb_bulk_transfer(
                handle,
                endpoint,
                data.as_mut_ptr(),
                data.len() as libc::c_int,
                &raw mut transferred,
                timeout_ms,
            )
        };
        (status, transferred)
    }
    fn bulk_write(
        &self,
        handle: *mut c_void,
        endpoint: u8,
        data: &[u8],
        timeout_ms: u32,
    ) -> (i32, i32) {
        let mut transferred = 0;
        // SAFETY: libusb reads but does not write the OUT buffer.
        let status = unsafe {
            libusb_bulk_transfer(
                handle,
                endpoint,
                data.as_ptr().cast_mut(),
                data.len() as libc::c_int,
                &raw mut transferred,
                timeout_ms,
            )
        };
        (status, transferred)
    }
    fn control(
        &self,
        handle: *mut c_void,
        request: ControlRequest,
        data: &mut [u8],
        timeout_ms: u32,
    ) -> i32 {
        // SAFETY: data remains valid during this transfer; direction is in request_type.
        unsafe {
            libusb_control_transfer(
                handle,
                request.request_type,
                request.request,
                request.value,
                request.index,
                data.as_mut_ptr(),
                data.len() as u16,
                timeout_ms,
            )
        }
    }
}

/// Whether `device` (from a live device list) is the one `wanted` names.
fn device_matches(device: *mut c_void, wanted: Wanted<'_>) -> bool {
    let mut descriptor = DeviceDescriptor::default();
    // SAFETY: device is live; descriptor is writable and laid out as libusb's.
    if unsafe { libusb_get_device_descriptor(device, &mut descriptor) } != 0
        || descriptor.vendor != VENDOR_ID
        || descriptor.product != wanted.product
    {
        return false;
    }
    // SAFETY: device is live.
    let bus = unsafe { libusb_get_bus_number(device) };
    if let Some(location) = wanted.location {
        // SAFETY: device is live.
        if (bus, unsafe { libusb_get_device_address(device) }) != location {
            return false;
        }
    }
    let Some(port) = wanted.port else {
        return true;
    };
    let mut numbers = [0u8; Port::MAX_DEPTH];
    // SAFETY: numbers is writable for its full length.
    let depth = unsafe {
        libusb_get_port_numbers(device, numbers.as_mut_ptr(), numbers.len() as libc::c_int)
    };
    usize::try_from(depth)
        .ok()
        .and_then(|depth| numbers.get(..depth))
        .is_some_and(|path| bus == port.bus && path == port.path.as_slice())
}

/// Owns interface 0 until dropped. Cleanup releases, closes, then exits.
pub struct UsbSession {
    ops: Box<dyn UsbOps>,
    context: *mut c_void,
    handle: *mut c_void,
    claimed: bool,
    invalidated: bool,
    deadline: Option<Instant>,
}

impl Drop for UsbSession {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            if self.claimed {
                let _ = self.ops.release(self.handle);
            }
            self.ops.close(self.handle);
        }
        if !self.context.is_null() {
            self.ops.exit(self.context);
        }
    }
}

impl UsbSession {
    /// Bound subsequent transfers to the remaining sleep preparation window.
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    fn bounded_timeout(&self, timeout_ms: u32) -> Result<u32, UsbError> {
        let Some(deadline) = self.deadline else {
            return Ok(timeout_ms);
        };
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        if remaining == 0 {
            return Err(UsbError::DeadlineExceeded);
        }
        Ok(timeout_ms.min(u32::try_from(remaining).unwrap_or(u32::MAX)))
    }

    /// Drop the interface and handle after a possible remove or activation.
    /// No further I/O can use this session, even if close/release fails.
    pub fn invalidate(&mut self) {
        self.invalidated = true;
        if !self.handle.is_null() {
            if self.claimed {
                self.claimed = false;
                let _ = self.ops.release(self.handle);
            }
            self.ops.close(self.handle);
            self.handle = std::ptr::null_mut();
        }
    }

    fn require_live(&self) -> Result<(), UsbError> {
        if self.invalidated || self.handle.is_null() {
            Err(UsbError::StaleHandle)
        } else {
            Ok(())
        }
    }

    /// Release the claimed interface, close the handle and exit libusb. The
    /// release result is retained even after a disconnect; close still runs.
    pub fn finish(mut self) -> i32 {
        let status = if self.claimed {
            self.claimed = false;
            self.ops.release(self.handle)
        } else {
            0
        };
        if !self.handle.is_null() {
            self.ops.close(self.handle);
            self.handle = std::ptr::null_mut();
        }
        if !self.context.is_null() {
            self.ops.exit(self.context);
            self.context = std::ptr::null_mut();
        }
        status
    }
    /// Query libusb's interface-0 kernel-driver status at the preflighted
    /// receiver location. This opens and closes a handle without claiming,
    /// detaching, or transferring. The raw libusb return value is preserved.
    pub fn kernel_driver_status_at(product: u16, bus: u8, address: u8) -> Result<i32, UsbError> {
        Self::kernel_driver_status_with_ops(product, (bus, address), Box::new(LibUsbOps))
    }

    fn kernel_driver_status_with_ops(
        product: u16,
        expected: (u8, u8),
        ops: Box<dyn UsbOps>,
    ) -> Result<i32, UsbError> {
        let mut context = std::ptr::null_mut();
        let result = ops.init(&mut context);
        if result != 0 {
            return Err(UsbError::Init(result));
        }
        let mut session = Self {
            ops,
            context,
            handle: std::ptr::null_mut(),
            claimed: false,
            invalidated: false,
            deadline: None,
        };
        session.handle = session.ops.open(
            session.context,
            Wanted {
                product,
                port: None,
                location: Some(expected),
            },
        );
        if session.handle.is_null() {
            return Err(UsbError::NotFoundOrInaccessible);
        }
        let actual = session.ops.location(session.handle);
        if actual != expected {
            return Err(UsbError::WrongDevice { expected, actual });
        }
        Ok(session.ops.driver_active(session.handle))
    }

    /// Only call during an intentional receiver test session. This never
    /// detaches xone or another kernel driver automatically.
    pub fn open(product: u16, explicit_claim: bool) -> Result<Self, UsbError> {
        Self::open_target(&Target::any(product), explicit_claim)
    }

    /// As [`Self::open`], for the receiver `target` names (its port, if given).
    pub fn open_target(target: &Target, explicit_claim: bool) -> Result<Self, UsbError> {
        Self::open_with_ops(
            Wanted {
                product: target.product,
                port: target.port.as_ref(),
                location: None,
            },
            explicit_claim,
            Box::new(LibUsbOps),
        )
    }

    /// Claim only the receiver at the location established by read-only preflight.
    /// A changed location is refused before driver status or claim.
    pub fn open_at(
        product: u16,
        bus: u8,
        address: u8,
        explicit_claim: bool,
    ) -> Result<Self, UsbError> {
        Self::open_with_ops(
            Wanted {
                product,
                port: None,
                location: Some((bus, address)),
            },
            explicit_claim,
            Box::new(LibUsbOps),
        )
    }

    fn open_with_ops(
        wanted: Wanted<'_>,
        explicit_claim: bool,
        ops: Box<dyn UsbOps>,
    ) -> Result<Self, UsbError> {
        if !explicit_claim {
            return Err(UsbError::ExplicitClaimRequired);
        }
        let mut context = std::ptr::null_mut();
        let result = ops.init(&mut context);
        if result != 0 {
            return Err(UsbError::Init(result));
        }
        let mut session = Self {
            ops,
            context,
            handle: std::ptr::null_mut(),
            claimed: false,
            invalidated: false,
            deadline: None,
        };
        session.handle = session.ops.open(session.context, wanted);
        if session.handle.is_null() {
            return Err(UsbError::NotFoundOrInaccessible);
        }
        if let Some(expected) = wanted.location {
            let actual = session.ops.location(session.handle);
            if actual != expected {
                return Err(UsbError::WrongDevice { expected, actual });
            }
        }
        match session.ops.driver_active(session.handle) {
            0 => {}
            1 => return Err(UsbError::DriverBound),
            code => return Err(UsbError::DriverStatus(code)),
        }
        let result = session.ops.claim(session.handle);
        if result != 0 {
            return Err(UsbError::Claim(result));
        }
        session.claimed = true;
        Ok(session)
    }

    pub fn read(&mut self, endpoint: InEndpoint, buffer: &mut [u8]) -> Result<usize, UsbError> {
        self.read_timeout(
            endpoint,
            buffer,
            Duration::from_millis(u64::from(TIMEOUT_MS)),
        )
    }

    /// Bounded bulk IN read. A timeout with no data returns `Transfer(-7)`
    /// and keeps the session usable; bytes delivered before a timeout are
    /// returned. A zero timeout is refused because libusb treats it as
    /// unlimited; sub-millisecond timeouts round up to 1 ms.
    pub fn read_timeout(
        &mut self,
        endpoint: InEndpoint,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, UsbError> {
        self.require_live()?;
        if timeout.is_zero() {
            return Err(UsbError::InvalidTimeout);
        }
        let timeout_ms = u32::try_from(timeout.as_millis())
            .unwrap_or(u32::MAX)
            .max(1);
        let timeout_ms = self.bounded_timeout(timeout_ms)?;
        if buffer.len() < endpoint.buffer_size() {
            return Err(UsbError::InvalidBufferSize);
        }
        let (result, transferred) = self.ops.bulk_read(
            self.handle,
            endpoint.address(),
            &mut buffer[..endpoint.buffer_size()],
            timeout_ms,
        );
        if result == -7 && transferred > 0 {
            // libusb can report a timeout after a partial transfer.
            if transferred as usize > endpoint.buffer_size() {
                return Err(UsbError::InvalidTransferLength(transferred));
            }
            return Ok(transferred as usize);
        }
        if result != 0 {
            // A bounded IN poll may time out without changing identity.
            // Every other libusb error makes this handle unusable.
            if result != -7 {
                self.invalidate();
            }
            return Err(UsbError::Transfer(result));
        }
        if transferred < 0 || transferred as usize > endpoint.buffer_size() {
            return Err(UsbError::InvalidTransferLength(transferred));
        }
        Ok(transferred as usize)
    }

    pub fn write(&mut self, packet: &[u8]) -> Result<(), UsbError> {
        self.require_live()?;
        if packet.is_empty() || packet.len() > WLAN_BUFFER_SIZE {
            return Err(UsbError::InvalidBufferSize);
        }
        let timeout = self.bounded_timeout(TIMEOUT_MS)?;
        let (result, transferred) = self.ops.bulk_write(self.handle, EP_OUT, packet, timeout);
        if result != 0 {
            self.invalidate();
            return Err(UsbError::Transfer(result));
        }
        if transferred < 0 || transferred as usize > packet.len() {
            return Err(UsbError::InvalidTransferLength(transferred));
        }
        if transferred as usize != packet.len() {
            return Err(UsbError::ShortWrite {
                requested: packet.len(),
                sent: transferred as usize,
            });
        }
        Ok(())
    }

    /// Send a packet that may be lost: at most [`OPTIONAL_TIMEOUT_MS`] if the
    /// receiver takes nothing, which is `false` and leaves the session as it
    /// was. One it took a part of is finished, or fails like any other write.
    pub fn write_optional(&mut self, packet: &[u8]) -> Result<bool, UsbError> {
        self.require_live()?;
        if packet.is_empty() || packet.len() > WLAN_BUFFER_SIZE {
            return Err(UsbError::InvalidBufferSize);
        }
        let timeout = self.bounded_timeout(OPTIONAL_TIMEOUT_MS)?;
        let (result, sent) = self.ops.bulk_write(self.handle, EP_OUT, packet, timeout);
        if result != 0 && result != LIBUSB_ERROR_TIMEOUT {
            self.invalidate();
            return Err(UsbError::Transfer(result));
        }
        match usize::try_from(sent) {
            Ok(sent) if sent == packet.len() => Ok(true),
            Ok(0) if result == LIBUSB_ERROR_TIMEOUT => Ok(false),
            Ok(part) if result == LIBUSB_ERROR_TIMEOUT && part < packet.len() => {
                self.write(&packet[part..]).map(|()| true)
            }
            _ => Err(UsbError::InvalidTransferLength(sent)),
        }
    }

    fn control(
        &mut self,
        request: ControlRequest,
        data: &mut [u8],
        mode: ControlMode,
    ) -> Result<(), UsbError> {
        self.require_live()?;
        if data.len() > u16::MAX as usize {
            return Err(UsbError::InvalidBufferSize);
        }
        let timeout = match mode {
            ControlMode::Required | ControlMode::First => TIMEOUT_MS,
            ControlMode::Telemetry => TELEMETRY_TIMEOUT_MS,
        };
        let timeout = self.bounded_timeout(timeout)?;
        let result = self.ops.control(self.handle, request, data, timeout);
        if result < 0 {
            if matches!(mode, ControlMode::Required) || result == LIBUSB_ERROR_NO_DEVICE {
                self.invalidate();
            }
            return Err(UsbError::Control(result));
        }
        if result as usize != data.len() {
            if !matches!(mode, ControlMode::Telemetry) {
                self.invalidate();
            }
            return Err(UsbError::ShortControl {
                expected: data.len(),
                received: result as usize,
            });
        }
        Ok(())
    }

    /// Returns a real error on a failed control read; unlike xone, failure is
    /// never converted into a zero register value.
    pub fn read_register(&mut self, address: u32) -> Result<u32, UsbError> {
        self.read_register_with(address, ControlMode::Required)
    }

    /// Best-effort register sample while the bulk input loop is running.
    /// The transfer has a short timeout and only a device removal invalidates
    /// the handle. The next bulk read still applies its normal error handling.
    pub fn read_register_for_telemetry(&mut self, address: u32) -> Result<u32, UsbError> {
        self.read_register_with(address, ControlMode::Telemetry)
    }

    fn read_register_with(&mut self, address: u32, mode: ControlMode) -> Result<u32, UsbError> {
        let cfg = address & CFG_REGISTER != 0;
        let address = address & !CFG_REGISTER;
        let mut bytes = [0u8; 4];
        self.control(
            ControlRequest {
                request_type: 0xc0,
                request: if cfg { 0x47 } else { 0x07 },
                value: (address >> 16) as u16,
                index: address as u16,
            },
            &mut bytes,
            mode,
        )?;
        Ok(u32::from_le_bytes(bytes))
    }

    pub fn write_register(&mut self, address: u32, value: u32) -> Result<(), UsbError> {
        self.write_register_with(address, value, ControlMode::Required)
    }

    /// Write a register that may be written twice. The first control transfer
    /// after a pause can fail and wakes the link, so it is tried once more on
    /// the same handle. Returns the first error if only the second try worked.
    pub fn write_register_twice(
        &mut self,
        address: u32,
        value: u32,
    ) -> Result<Option<UsbError>, UsbError> {
        match self.write_register_with(address, value, ControlMode::First) {
            Ok(()) => Ok(None),
            Err(first @ UsbError::Control(code)) if code != LIBUSB_ERROR_NO_DEVICE => {
                self.write_register(address, value).map(|()| Some(first))
            }
            Err(error) => Err(error),
        }
    }

    fn write_register_with(
        &mut self,
        address: u32,
        value: u32,
        mode: ControlMode,
    ) -> Result<(), UsbError> {
        let cfg = address & CFG_REGISTER != 0;
        let address = address & !CFG_REGISTER;
        self.control(
            ControlRequest {
                request_type: 0x40,
                request: if cfg { 0x46 } else { 0x06 },
                value: (address >> 16) as u16,
                index: address as u16,
            },
            &mut value.to_le_bytes(),
            mode,
        )
    }

    /// Identify this handle before a transfer that could invalidate it.
    pub fn location(&self) -> Result<(u8, u8), UsbError> {
        self.require_live()?;
        Ok(self.ops.location(self.handle))
    }

    /// Issue one USB port reset and discard the handle even if the device
    /// re-enumerates or the reset fails.
    pub fn reset_device(self) -> Result<(), UsbError> {
        self.require_live()?;
        let rc = self.ops.reset(self.handle);
        if rc == 0 {
            Ok(())
        } else {
            Err(UsbError::Reset(rc))
        }
    }

    /// Vendor `DEV_MODE` value 1: reset the MCU to ROM (mainline
    /// `mt76x02u_mcu_fw_reset`). The device stays enumerated.
    pub fn reset_mcu(&mut self) -> Result<(), UsbError> {
        self.device_mode(0x01)
    }

    /// Triggers firmware execution. The receiver may re-enumerate afterwards;
    /// callers must not assume this session remains usable.
    pub fn start_firmware(&mut self) -> Result<(), UsbError> {
        let result = self.device_mode(0x12);
        self.invalidate();
        result
    }

    fn device_mode(&mut self, value: u16) -> Result<(), UsbError> {
        self.control(
            ControlRequest {
                request_type: 0x40,
                request: 0x01,
                value,
                index: 0,
            },
            &mut [],
            ControlMode::Required,
        )
    }

    pub fn send_mcu_command(&mut self, command: u8, payload: &[u8]) -> Result<(), UsbError> {
        let packet = encode_mcu_command(command, payload)?;
        self.write(&packet)
    }

    /// [`Self::send_mcu_command`] through [`Self::write_optional`].
    pub fn send_optional_command(&mut self, command: u8, payload: &[u8]) -> Result<bool, UsbError> {
        let packet = encode_mcu_command(command, payload)?;
        self.write_optional(&packet)
    }

    pub fn send_mcu_command_seq(
        &mut self,
        command: u8,
        seq: u8,
        payload: &[u8],
    ) -> Result<(), UsbError> {
        let packet = encode_mcu_command_seq(command, seq, payload)?;
        self.write(&packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn wanted(product: u16) -> Wanted<'static> {
        Wanted {
            product,
            port: None,
            location: None,
        }
    }

    #[derive(Default)]
    struct MockState {
        calls: Vec<&'static str>,
        init_result: i32,
        open_fails: bool,
        opened_product: u16,
        opened_port: Option<Port>,
        driver_status: i32,
        claim_result: i32,
        release_result: i32,
        reset_result: i32,
        bulk_result: (i32, i32),
        control_result: i32,
        /// Used up before `control_result`.
        control_results: std::collections::VecDeque<i32>,
        control_timeout_ms: u32,
    }

    #[derive(Clone)]
    struct MockOps(Rc<RefCell<MockState>>);

    impl MockOps {
        fn new() -> (Self, Rc<RefCell<MockState>>) {
            let state = Rc::new(RefCell::new(MockState::default()));
            (Self(Rc::clone(&state)), state)
        }
    }

    impl UsbOps for MockOps {
        fn init(&self, context: &mut *mut c_void) -> i32 {
            let mut state = self.0.borrow_mut();
            state.calls.push("init");
            *context = std::ptr::dangling_mut::<c_void>();
            state.init_result
        }
        fn exit(&self, _: *mut c_void) {
            self.0.borrow_mut().calls.push("exit");
        }
        fn open(&self, _: *mut c_void, wanted: Wanted<'_>) -> *mut c_void {
            let mut state = self.0.borrow_mut();
            state.opened_product = wanted.product;
            state.opened_port = wanted.port.cloned();
            state.calls.push("open");
            if state.open_fails {
                std::ptr::null_mut()
            } else {
                std::ptr::dangling_mut::<c_void>()
            }
        }
        fn close(&self, _: *mut c_void) {
            self.0.borrow_mut().calls.push("close");
        }
        fn driver_active(&self, _: *mut c_void) -> i32 {
            let mut state = self.0.borrow_mut();
            state.calls.push("driver_active");
            state.driver_status
        }
        fn location(&self, _: *mut c_void) -> (u8, u8) {
            self.0.borrow_mut().calls.push("location");
            (6, 3)
        }
        fn claim(&self, _: *mut c_void) -> i32 {
            let mut state = self.0.borrow_mut();
            state.calls.push("claim");
            state.claim_result
        }
        fn reset(&self, _: *mut c_void) -> i32 {
            let mut state = self.0.borrow_mut();
            state.calls.push("reset");
            state.reset_result
        }
        fn release(&self, _: *mut c_void) -> i32 {
            let mut state = self.0.borrow_mut();
            state.calls.push("release");
            state.release_result
        }
        fn bulk_read(
            &self,
            _: *mut c_void,
            endpoint: u8,
            data: &mut [u8],
            _timeout_ms: u32,
        ) -> (i32, i32) {
            assert_eq!(endpoint, EP_IN_COMMAND);
            assert_eq!(data.len(), COMMAND_BUFFER_SIZE);
            let mut state = self.0.borrow_mut();
            state.calls.push("bulk_read");
            state.bulk_result
        }
        fn bulk_write(&self, _: *mut c_void, endpoint: u8, data: &[u8], _: u32) -> (i32, i32) {
            assert_eq!(endpoint, EP_OUT);
            assert_eq!(data, [1, 2, 3, 4]);
            let mut state = self.0.borrow_mut();
            state.calls.push("bulk_write");
            state.bulk_result
        }
        fn control(
            &self,
            _: *mut c_void,
            request: ControlRequest,
            data: &mut [u8],
            timeout_ms: u32,
        ) -> i32 {
            let ControlRequest {
                request_type,
                request,
                ..
            } = request;
            assert!(
                (request_type, request, data.len()) == (0xc0, 0x07, 4)
                    || (request_type, request, data.len()) == (0x40, 0x06, 4)
                    || (request_type, request, data.len()) == (0x40, 0x01, 0)
            );
            let mut state = self.0.borrow_mut();
            state.calls.push("control");
            state.control_timeout_ms = timeout_ms;
            let next = state.control_results.pop_front();
            next.unwrap_or(state.control_result)
        }
    }

    fn mock_session() -> (UsbSession, Rc<RefCell<MockState>>) {
        let (ops, state) = MockOps::new();
        let Ok(session) = UsbSession::open_with_ops(wanted(0x02fe), true, Box::new(ops)) else {
            panic!("mock claim should succeed");
        };
        (session, state)
    }

    #[test]
    fn expired_sleep_deadline_skips_all_usb_transfers() {
        let (mut session, state) = mock_session();
        let before = state.borrow().calls.len();
        session.set_deadline(Some(Instant::now()));
        let mut input = vec![0; InEndpoint::Command.buffer_size()];
        assert_eq!(
            session.read(InEndpoint::Command, &mut input),
            Err(UsbError::DeadlineExceeded)
        );
        assert_eq!(session.write(&[1]), Err(UsbError::DeadlineExceeded));
        assert_eq!(
            session.write_register(0x1004, 0),
            Err(UsbError::DeadlineExceeded)
        );
        assert_eq!(state.borrow().calls.len(), before);
        assert!(session.location().is_ok());
    }

    #[test]
    fn diagnostic_query_never_claims_or_transfers_and_cleans_up() {
        for status in [0, 1, -3] {
            let (ops, state) = MockOps::new();
            state.borrow_mut().driver_status = status;
            assert_eq!(
                UsbSession::kernel_driver_status_with_ops(0x02fe, (6, 3), Box::new(ops)),
                Ok(status)
            );
            assert_eq!(
                state.borrow().calls,
                ["init", "open", "location", "driver_active", "close", "exit"]
            );
        }
    }

    #[test]
    fn diagnostic_query_rejects_wrong_location_before_driver_query() {
        let (ops, state) = MockOps::new();
        assert_eq!(
            UsbSession::kernel_driver_status_with_ops(0x02fe, (6, 4), Box::new(ops)),
            Err(UsbError::WrongDevice {
                expected: (6, 4),
                actual: (6, 3),
            })
        );
        assert_eq!(
            state.borrow().calls,
            ["init", "open", "location", "close", "exit"]
        );
    }

    #[test]
    fn diagnostic_query_open_failures_cleanup_without_claim() {
        for (configure, expected, calls) in [
            (0, UsbError::Init(-1), vec!["init"]),
            (
                1,
                UsbError::NotFoundOrInaccessible,
                vec!["init", "open", "exit"],
            ),
        ] {
            let (ops, state) = MockOps::new();
            if configure == 0 {
                state.borrow_mut().init_result = -1;
            } else {
                state.borrow_mut().open_fails = true;
            }
            assert_eq!(
                UsbSession::kernel_driver_status_with_ops(0x02fe, (6, 3), Box::new(ops)),
                Err(expected)
            );
            assert_eq!(state.borrow().calls, calls);
        }
    }

    #[test]
    fn opens_only_the_requested_receiver() {
        for product in PRODUCT_IDS {
            let (ops, state) = MockOps::new();
            assert!(UsbSession::open_with_ops(wanted(product), true, Box::new(ops)).is_ok());
            assert_eq!(state.borrow().opened_product, product);
        }
    }

    #[test]
    fn opens_the_receiver_on_the_given_port() {
        let port = Port::parse("3-1.2").unwrap_or_else(|| panic!("port"));
        let (ops, state) = MockOps::new();
        let wanted = Wanted {
            port: Some(&port),
            ..wanted(0x02e6)
        };
        assert!(UsbSession::open_with_ops(wanted, true, Box::new(ops)).is_ok());
        assert_eq!(state.borrow().opened_port, Some(port));
    }

    #[test]
    fn ports_parse_from_sysfs_names_only() {
        let port = Port::parse("3-1.2").unwrap_or_else(|| panic!("port"));
        assert_eq!((port.bus, port.path.as_slice()), (3, &[1, 2][..]));
        assert_eq!(port.to_string(), "3-1.2");
        assert_eq!(
            Port::parse("1-4").map(|p| p.to_string()),
            Some("1-4".into())
        );
        for bad in [
            "usb3",
            "3-1.2:1.0",
            "3-",
            "-1",
            "3-0",
            "3-1..2",
            "300-1",
            "3-1.2.3.4.5.6.7.8",
        ] {
            assert_eq!(Port::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn refuses_implicit_claim_without_touching_usb() {
        let (ops, state) = MockOps::new();
        assert!(matches!(
            UsbSession::open_with_ops(wanted(0x02fe), false, Box::new(ops)),
            Err(UsbError::ExplicitClaimRequired)
        ));
        assert!(state.borrow().calls.is_empty());
    }

    #[test]
    fn refuses_changed_receiver_before_driver_check_or_claim() {
        let (ops, state) = MockOps::new();
        assert!(matches!(
            UsbSession::open_with_ops(
                Wanted {
                    location: Some((6, 4)),
                    ..wanted(0x02fe)
                },
                true,
                Box::new(ops)
            ),
            Err(UsbError::WrongDevice {
                expected: (6, 4),
                actual: (6, 3)
            })
        ));
        assert_eq!(
            state.borrow().calls,
            ["init", "open", "location", "close", "exit"]
        );
    }

    #[test]
    fn opening_failures_cleanup_without_releasing_unclaimed_interface() {
        for (configure, error, calls) in [
            (0, UsbError::Init(-1), vec!["init"]),
            (
                1,
                UsbError::NotFoundOrInaccessible,
                vec!["init", "open", "exit"],
            ),
            (
                2,
                UsbError::DriverBound,
                vec!["init", "open", "driver_active", "close", "exit"],
            ),
            (
                3,
                UsbError::DriverStatus(-3),
                vec!["init", "open", "driver_active", "close", "exit"],
            ),
            (
                4,
                UsbError::Claim(-6),
                vec!["init", "open", "driver_active", "claim", "close", "exit"],
            ),
        ] {
            let (ops, state) = MockOps::new();
            match configure {
                0 => state.borrow_mut().init_result = -1,
                1 => state.borrow_mut().open_fails = true,
                2 => state.borrow_mut().driver_status = 1,
                3 => state.borrow_mut().driver_status = -3,
                4 => state.borrow_mut().claim_result = -6,
                _ => unreachable!(),
            }
            assert!(
                matches!(UsbSession::open_with_ops(wanted(0x02fe), true, Box::new(ops)), Err(actual) if actual == error)
            );
            assert_eq!(state.borrow().calls, calls);
        }
    }

    #[test]
    fn optional_write_may_be_lost_without_ending_the_session() {
        let (mut session, state) = mock_session();
        state.borrow_mut().bulk_result = (-7, 0);
        assert_eq!(session.write_optional(&[1, 2, 3, 4]), Ok(false));
        assert_eq!(session.write_optional(&[1, 2, 3, 4]), Ok(false));
        state.borrow_mut().bulk_result = (0, 4);
        assert_eq!(session.write_optional(&[1, 2, 3, 4]), Ok(true));
        assert_eq!(session.write(&[1, 2, 3, 4]), Ok(()));
        state.borrow_mut().bulk_result = (-4, 0);
        assert_eq!(
            session.write_optional(&[1, 2, 3, 4]),
            Err(UsbError::Transfer(-4))
        );
        assert_eq!(
            session.write_optional(&[1, 2, 3, 4]),
            Err(UsbError::StaleHandle)
        );
    }

    #[test]
    fn short_and_failed_transfers_are_bounded_and_unplug_still_cleans_up() {
        let (mut session, state) = mock_session();
        let mut input = vec![0; COMMAND_BUFFER_SIZE];
        assert_eq!(
            session.read(InEndpoint::Command, &mut input[..1]),
            Err(UsbError::InvalidBufferSize)
        );
        assert_eq!(session.write(&[]), Err(UsbError::InvalidBufferSize));
        assert_eq!(
            session.write(&vec![0; WLAN_BUFFER_SIZE + 1]),
            Err(UsbError::InvalidBufferSize)
        );
        assert_eq!(
            state.borrow().calls,
            ["init", "open", "driver_active", "claim"]
        );

        state.borrow_mut().bulk_result = (0, -1);
        assert_eq!(
            session.read(InEndpoint::Command, &mut input),
            Err(UsbError::InvalidTransferLength(-1))
        );
        state.borrow_mut().bulk_result = (0, COMMAND_BUFFER_SIZE as i32 + 1);
        assert_eq!(
            session.read(InEndpoint::Command, &mut input),
            Err(UsbError::InvalidTransferLength(
                COMMAND_BUFFER_SIZE as i32 + 1
            ))
        );
        state.borrow_mut().bulk_result = (0, 2);
        assert_eq!(session.read(InEndpoint::Command, &mut input), Ok(2));
        assert_eq!(
            session.write(&[1, 2, 3, 4]),
            Err(UsbError::ShortWrite {
                requested: 4,
                sent: 2
            })
        );
        state.borrow_mut().bulk_result = (0, 5);
        assert_eq!(
            session.write(&[1, 2, 3, 4]),
            Err(UsbError::InvalidTransferLength(5))
        );
        state.borrow_mut().bulk_result = (-7, 0); // libusb TIMEOUT on IN poll
        assert_eq!(
            session.read(InEndpoint::Command, &mut input),
            Err(UsbError::Transfer(-7))
        );
        let short = Duration::from_millis(20);
        assert_eq!(
            session.read_timeout(InEndpoint::Command, &mut input, Duration::ZERO),
            Err(UsbError::InvalidTimeout)
        );
        assert_eq!(
            session.read_timeout(InEndpoint::Command, &mut input, short),
            Err(UsbError::Transfer(-7)),
            "timeout without data keeps the session"
        );
        state.borrow_mut().bulk_result = (-7, 3);
        assert_eq!(
            session.read_timeout(InEndpoint::Command, &mut input, Duration::from_micros(10)),
            Ok(3),
            "partial data before a timeout is returned"
        );
        state.borrow_mut().bulk_result = (0, 4);
        assert_eq!(
            session.read_timeout(InEndpoint::Command, &mut input, short),
            Ok(4)
        );
        state.borrow_mut().bulk_result = (-4, 0); // libusb NO_DEVICE
        assert_eq!(
            session.read(InEndpoint::Command, &mut input),
            Err(UsbError::Transfer(-4))
        );
        drop(session);
        assert!(
            state
                .borrow()
                .calls
                .ends_with(&["bulk_read", "release", "close", "exit"])
        );
        assert_eq!(
            state
                .borrow()
                .calls
                .iter()
                .filter(|&&call| call == "release")
                .count(),
            1
        );
    }

    #[test]
    fn port_reset_consumes_claim_even_on_error() {
        for rc in [0, -4] {
            let (session, state) = mock_session();
            state.borrow_mut().reset_result = rc;
            assert_eq!(session.location(), Ok((6, 3)));
            let result = session.reset_device();
            assert_eq!(
                result,
                if rc == 0 {
                    Ok(())
                } else {
                    Err(UsbError::Reset(rc))
                }
            );
            assert!(
                state
                    .borrow()
                    .calls
                    .ends_with(&["location", "reset", "release", "close", "exit"])
            );
        }
    }

    #[test]
    fn explicit_finish_reports_release_result_and_closes_once_after_unplug() {
        let (mut session, state) = mock_session();
        state.borrow_mut().bulk_result = (-4, 0);
        state.borrow_mut().release_result = -4;
        let mut input = vec![0; COMMAND_BUFFER_SIZE];
        assert_eq!(
            session.read(InEndpoint::Command, &mut input),
            Err(UsbError::Transfer(-4))
        );
        assert_eq!(
            session.read(InEndpoint::Command, &mut input),
            Err(UsbError::StaleHandle)
        );
        assert_eq!(session.finish(), 0);
        assert_eq!(
            state.borrow().calls,
            [
                "init",
                "open",
                "driver_active",
                "claim",
                "bulk_read",
                "release",
                "close",
                "exit"
            ]
        );
    }

    #[test]
    fn control_failure_and_short_result_propagate_before_register_decode() {
        let (mut session, state) = mock_session();
        state.borrow_mut().control_result = -4;
        assert_eq!(session.read_register(0x1234), Err(UsbError::Control(-4)));
        assert_eq!(session.read_register(0x1234), Err(UsbError::StaleHandle));
        drop(session);

        let (mut session, state) = mock_session();
        state.borrow_mut().control_result = 2;
        assert_eq!(
            session.read_register(0x1234),
            Err(UsbError::ShortControl {
                expected: 4,
                received: 2
            })
        );
        assert_eq!(session.read_register(0x1234), Err(UsbError::StaleHandle));
        drop(session);
        assert_eq!(
            state.borrow().calls,
            [
                "init",
                "open",
                "driver_active",
                "claim",
                "control",
                "release",
                "close",
                "exit"
            ]
        );
    }

    #[test]
    fn telemetry_errors_preserve_bulk_reads_except_on_removal() {
        let (mut session, state) = mock_session();
        let mut buffer = vec![0; InEndpoint::Command.buffer_size()];
        state.borrow_mut().bulk_result = (0, 4);
        for (result, expected) in [
            (-7, UsbError::Control(-7)),
            (-1, UsbError::Control(-1)),
            (
                2,
                UsbError::ShortControl {
                    expected: 4,
                    received: 2,
                },
            ),
        ] {
            state.borrow_mut().control_result = result;
            assert_eq!(session.read_register_for_telemetry(0x1130), Err(expected));
            assert_eq!(state.borrow().control_timeout_ms, TELEMETRY_TIMEOUT_MS);
            assert_eq!(session.read(InEndpoint::Command, &mut buffer), Ok(4));
        }
        state.borrow_mut().control_result = LIBUSB_ERROR_NO_DEVICE;
        assert_eq!(
            session.read_register_for_telemetry(0x1130),
            Err(UsbError::Control(LIBUSB_ERROR_NO_DEVICE))
        );
        assert_eq!(
            session.read(InEndpoint::Command, &mut buffer),
            Err(UsbError::StaleHandle)
        );
    }

    #[test]
    fn a_register_write_is_tried_once_more_on_the_same_handle() {
        let (mut session, state) = mock_session();
        state.borrow_mut().control_result = 4;
        state.borrow_mut().control_results = [-1].into();
        assert_eq!(
            session.write_register_twice(0x1004, 0),
            Ok(Some(UsbError::Control(-1)))
        );
        assert_eq!(session.write_register_twice(0x1004, 0), Ok(None));
        let controls = |state: &Rc<RefCell<MockState>>| {
            let state = state.borrow();
            state.calls.iter().filter(|c| **c == "control").count()
        };
        assert_eq!(controls(&state), 3);
        // Both fail: as any failed write.
        state.borrow_mut().control_results = [-1, -7].into();
        assert_eq!(
            session.write_register_twice(0x1004, 0),
            Err(UsbError::Control(-7))
        );
        assert_eq!(session.write(&[1, 2, 3, 4]), Err(UsbError::StaleHandle));
        assert_eq!(controls(&state), 5);
        // Gone: no second try.
        let (mut session, state) = mock_session();
        state.borrow_mut().control_result = LIBUSB_ERROR_NO_DEVICE;
        assert_eq!(
            session.write_register_twice(0x1004, 0),
            Err(UsbError::Control(LIBUSB_ERROR_NO_DEVICE))
        );
        assert_eq!(controls(&state), 1);
    }

    #[test]
    fn endpoint_sizes_cover_receiver_transfers() {
        assert_eq!(InEndpoint::Command.buffer_size(), 0x0654);
        assert_eq!(InEndpoint::Wlan.buffer_size(), 0x8400);
    }

    #[test]
    fn ivb_always_invalidates_handle_even_when_status_is_ambiguous() {
        for status in [0, -4] {
            let (mut session, state) = mock_session();
            state.borrow_mut().control_result = status;
            assert_eq!(
                session.start_firmware(),
                if status == 0 {
                    Ok(())
                } else {
                    Err(UsbError::Control(status))
                }
            );
            assert_eq!(session.write(&[1, 2, 3, 4]), Err(UsbError::StaleHandle));
            assert_eq!(session.read_register(0x1234), Err(UsbError::StaleHandle));
            assert_eq!(session.start_firmware(), Err(UsbError::StaleHandle));
            drop(session);
            assert_eq!(
                state.borrow().calls,
                [
                    "init",
                    "open",
                    "driver_active",
                    "claim",
                    "control",
                    "release",
                    "close",
                    "exit"
                ]
            );
        }
    }

    #[test]
    fn mcu_envelope_has_zero_padding_and_trailer() {
        let Ok(numbered) = encode_mcu_command_seq(0x14, 5, &[1, 2, 3, 4]) else {
            panic!("numbered command should encode");
        };
        assert_eq!(
            u32::from_le_bytes([numbered[0], numbered[1], numbered[2], numbered[3]]),
            (1 << 30) | (2 << 27) | (0x14 << 20) | (5 << 16) | 4
        );
        assert_eq!(
            encode_mcu_command_seq(1, 16, &[]),
            Err(UsbError::InvalidBufferSize)
        );
        let Ok(packet) = encode_mcu_command(0, &[0x11, 0x22, 0x33]) else {
            panic!("small command should encode");
        };
        assert_eq!(packet, [4, 0, 0, 0x50, 0x11, 0x22, 0x33, 0, 0, 0, 0, 0]);
        assert_eq!(
            encode_mcu_command(0, &[0; MAX_MCU_PAYLOAD + 1]),
            Err(UsbError::InvalidBufferSize)
        );
    }
}
