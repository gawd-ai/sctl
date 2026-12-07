//! USB from user space: the adapter found in sysfs, its usbfs node opened,
//! and its interface claimed and driven through the usbfs ioctls
//! (`linux/usbdevice_fs.h`). No kernel driver and no library.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::ftdi::{self, Chip, Transport};

/// The ioctl request numbers, computed for the target from its encoding
/// and the structs' sizes, never written out for one architecture.
pub mod ioc {
    use std::mem::size_of;

    /// How a target encodes `_IOC(dir, type, nr, size)`.
    #[derive(Clone, Copy, Debug)]
    pub struct Layout {
        pub none: u32,
        pub read: u32,
        pub write: u32,
        pub size_bits: u32,
    }

    /// x86, ARM, AArch64, RISC-V and most others: 2 direction bits, 14
    /// size bits.
    pub const GENERIC: Layout = Layout {
        none: 0,
        read: 2,
        write: 1,
        size_bits: 14,
    };

    /// MIPS, PowerPC and SPARC: 3 direction bits, 13 size bits, and
    /// "none" is a bit of its own.
    pub const THREE_BIT: Layout = Layout {
        none: 1,
        read: 2,
        write: 4,
        size_bits: 13,
    };

    #[cfg(any(
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "mips32r6",
        target_arch = "mips64r6",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "sparc",
        target_arch = "sparc64"
    ))]
    pub const TARGET: Layout = THREE_BIT;
    #[cfg(not(any(
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "mips32r6",
        target_arch = "mips64r6",
        target_arch = "powerpc",
        target_arch = "powerpc64",
        target_arch = "sparc",
        target_arch = "sparc64"
    )))]
    pub const TARGET: Layout = GENERIC;

    #[allow(clippy::cast_lossless)]
    pub const fn ioc(layout: Layout, dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
        assert!(size < (1 << layout.size_bits), "the argument is too large");
        (dir << (16 + layout.size_bits)) | ((size as u32) << 16) | ((ty as u32) << 8) | nr as u32
    }

    /// `struct usbdevfs_ctrltransfer`.
    #[repr(C)]
    pub struct CtrlTransfer {
        pub request_type: u8,
        pub request: u8,
        pub value: u16,
        pub index: u16,
        pub length: u16,
        pub timeout: u32,
        pub data: *mut libc::c_void,
    }

    /// `struct usbdevfs_bulktransfer`.
    #[repr(C)]
    pub struct BulkTransfer {
        pub ep: libc::c_uint,
        pub len: libc::c_uint,
        pub timeout: libc::c_uint,
        pub data: *mut libc::c_void,
    }

    /// `struct usbdevfs_getdriver`.
    #[repr(C)]
    pub struct GetDriver {
        pub interface: libc::c_uint,
        pub driver: [u8; 256],
    }

    /// `struct usbdevfs_ioctl`.
    #[repr(C)]
    pub struct UsbIoctl {
        pub ifno: libc::c_int,
        pub ioctl_code: libc::c_int,
        pub data: *mut libc::c_void,
    }

    const U: u8 = b'U';

    pub const fn control(l: Layout) -> u32 {
        ioc(l, l.read | l.write, U, 0, size_of::<CtrlTransfer>())
    }
    pub const fn bulk(l: Layout) -> u32 {
        ioc(l, l.read | l.write, U, 2, size_of::<BulkTransfer>())
    }
    pub const fn getdriver(l: Layout) -> u32 {
        ioc(l, l.write, U, 8, size_of::<GetDriver>())
    }
    pub const fn claim_interface(l: Layout) -> u32 {
        ioc(l, l.read, U, 15, size_of::<libc::c_uint>())
    }
    pub const fn release_interface(l: Layout) -> u32 {
        ioc(l, l.read, U, 16, size_of::<libc::c_uint>())
    }
    pub const fn ioctl(l: Layout) -> u32 {
        ioc(l, l.read | l.write, U, 18, size_of::<UsbIoctl>())
    }
    pub const fn disconnect(l: Layout) -> u32 {
        ioc(l, l.none, U, 22, 0)
    }
    pub const fn connect(l: Layout) -> u32 {
        ioc(l, l.none, U, 23, 0)
    }

    pub const CONTROL: u32 = control(TARGET);
    pub const BULK: u32 = bulk(TARGET);
    pub const GETDRIVER: u32 = getdriver(TARGET);
    pub const CLAIMINTERFACE: u32 = claim_interface(TARGET);
    pub const RELEASEINTERFACE: u32 = release_interface(TARGET);
    pub const IOCTL: u32 = ioctl(TARGET);
    pub const DISCONNECT: u32 = disconnect(TARGET);
    pub const CONNECT: u32 = connect(TARGET);

    /// The request as `ioctl(2)` takes it on this libc (an `int` on musl,
    /// an `unsigned long` on glibc): the same bits.
    #[allow(clippy::cast_possible_wrap, clippy::cast_lossless)]
    pub fn request(code: u32) -> libc::Ioctl {
        code as libc::Ioctl
    }
}

/// A USB device sysfs lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Its sysfs name (`1-1.2`).
    pub name: String,
    pub bus: u16,
    pub dev: u16,
    pub vendor: u16,
    pub product: u16,
    pub bcd_device: Option<u16>,
    pub manufacturer: Option<String>,
    pub product_name: Option<String>,
    /// The chip's serial string (its iSerial), as sysfs `serial` gives it:
    /// what `[obd] adapter = "serial:..."` and the pin name it by.
    pub serial: Option<String>,
    /// The bulk IN endpoint's packet size on interface 0.
    pub max_packet: Option<usize>,
    /// The tty a kernel driver made for interface 0, if one did.
    pub tty: Option<String>,
}

impl Found {
    /// `BBB/DDD`, as usbfs names it.
    pub fn node(&self) -> String {
        format!("{:03}/{:03}", self.bus, self.dev)
    }

    pub fn ids(&self) -> String {
        format!("{:04x}:{:04x}", self.vendor, self.product)
    }
}

fn read_trim(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The string sysfs gives, without the newline it ends with, and nothing
/// else trimmed: a serial string is compared whole.
fn read_string(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.strip_suffix('\n').unwrap_or(&text);
    (!text.is_empty()).then(|| text.to_string())
}

fn read_hex(path: &Path) -> Option<u16> {
    u16::from_str_radix(&read_trim(path)?, 16).ok()
}

fn read_dec(path: &Path) -> Option<u16> {
    read_trim(path)?.parse().ok()
}

/// Every USB device under `root` (`/sys/bus/usb/devices`) with its ids,
/// sorted by bus and device number. Interfaces (`1-1:1.0`) and entries
/// without ids are skipped.
pub fn scan(root: &Path) -> Vec<Found> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<Found> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.contains(':') {
                return None;
            }
            let dir = root.join(&name);
            let vendor = read_hex(&dir.join("idVendor"))?;
            let product = read_hex(&dir.join("idProduct"))?;
            let bus = read_dec(&dir.join("busnum"))?;
            let dev = read_dec(&dir.join("devnum"))?;
            let interface = dir.join(format!("{name}:1.0"));
            Some(Found {
                bcd_device: read_hex(&dir.join("bcdDevice")),
                manufacturer: read_trim(&dir.join("manufacturer")),
                product_name: read_trim(&dir.join("product")),
                serial: read_string(&dir.join("serial")),
                max_packet: read_hex(&interface.join("ep_81").join("wMaxPacketSize"))
                    .map(usize::from),
                tty: tty_of(&interface),
                name,
                bus,
                dev,
                vendor,
                product,
            })
        })
        .collect();
    out.sort_by_key(|f| (f.bus, f.dev));
    out
}

/// The tty a driver made under an interface: `ttyUSB0` as a directory of
/// the interface, or under its `tty/` directory.
fn tty_of(interface: &Path) -> Option<String> {
    let is_tty = |n: &str| n.starts_with("ttyUSB") || n.starts_with("ttyACM");
    let first = |dir: &Path| {
        std::fs::read_dir(dir).ok().and_then(|entries| {
            let mut names: Vec<String> = entries
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| is_tty(n))
                .collect();
            names.sort();
            names.into_iter().next()
        })
    };
    first(interface).or_else(|| first(&interface.join("tty")))
}

/// What a found device is to `sctl obd`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Supported(Chip),
    /// A USB serial chip an OBD adapter may carry, not on the list.
    Unsupported(&'static str),
    Other,
}

pub fn classify(vendor: u16, product: u16) -> Kind {
    if let Some(chip) = ftdi::chip(vendor, product) {
        return Kind::Supported(chip);
    }
    match (vendor, product) {
        (0x0403, _) => Kind::Unsupported("FTDI"),
        (0x1a86, 0x7523 | 0x5523 | 0x55d4) => Kind::Unsupported("CH340"),
        (0x10c4, 0xea60 | 0xea70 | 0xea71) => Kind::Unsupported("CP210x"),
        (0x067b, 0x2303 | 0x23a3 | 0x23c3 | 0x23d3) => Kind::Unsupported("PL2303"),
        _ => Kind::Other,
    }
}

/// The processes holding `/dev/<tty>` open, read from `/proc/*/fd`.
pub fn tty_holders(tty: &str, proc_root: &Path) -> Vec<u32> {
    let target = Path::new("/dev").join(tty);
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut pids: Vec<u32> = entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")).is_ok_and(|fds| {
                fds.filter_map(Result::ok)
                    .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|l| l == target))
            })
        })
        .collect();
    pids.sort_unstable();
    pids
}

/// The interface `sctl obd` claims: port A.
const INTERFACE: libc::c_uint = 0;

/// The usbfs nodes to try for `BBB/DDD`: `/dev/bus/usb`, else
/// `/proc/bus/usb` where an older kernel mounts usbfs.
pub const NODE_ROOTS: [&str; 2] = ["/dev/bus/usb", "/proc/bus/usb"];

/// One USB device opened through usbfs, its interface 0 claimed while it
/// lives.
pub struct UsbDevice {
    file: File,
    claimed: bool,
    /// A kernel driver this run detached, given the interface back on drop.
    detached: Option<String>,
    max_packet: usize,
}

/// What stood in the way of claiming the interface.
#[derive(Debug)]
pub enum ClaimError {
    /// A process holds the tty the bound driver made; nothing was detached.
    TtyHeld {
        tty: String,
        pids: Vec<u32>,
    },
    /// Another program holds the interface through usbfs.
    Held,
    Io(io::Error),
}

impl From<io::Error> for ClaimError {
    fn from(e: io::Error) -> Self {
        ClaimError::Io(e)
    }
}

fn errno_result(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

impl UsbDevice {
    /// Open `BBB/DDD` under the first of `roots` that has it.
    pub fn open(
        bus: u16,
        dev: u16,
        roots: &[&str],
        max_packet: usize,
    ) -> io::Result<(Self, PathBuf)> {
        let mut last = io::Error::new(io::ErrorKind::NotFound, "no usbfs node");
        for root in roots {
            let path = Path::new(root).join(format!("{bus:03}/{dev:03}"));
            match OpenOptions::new().read(true).write(true).open(&path) {
                Ok(file) => {
                    return Ok((
                        Self {
                            file,
                            claimed: false,
                            detached: None,
                            max_packet,
                        },
                        path,
                    ))
                }
                Err(e) => last = io::Error::new(e.kind(), format!("{}: {e}", path.display())),
            }
        }
        Err(last)
    }

    /// The kernel driver bound to interface 0, if any.
    pub fn driver(&self) -> io::Result<Option<String>> {
        let mut arg = ioc::GetDriver {
            interface: INTERFACE,
            driver: [0; 256],
        };
        // SAFETY: the descriptor is an open usbfs node owned by `self`;
        // `arg` is a live, properly laid out `usbdevfs_getdriver` the kernel
        // writes at most 256 bytes into (USBDEVFS_MAXDRIVERNAME + 1), and the
        // request number was computed from that struct's size.
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                ioc::request(ioc::GETDRIVER),
                &raw mut arg,
            )
        };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ENODATA) {
                Ok(None)
            } else {
                Err(e)
            };
        }
        let len = arg
            .driver
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(arg.driver.len());
        Ok(Some(
            String::from_utf8_lossy(&arg.driver[..len]).into_owned(),
        ))
    }

    /// Run a no-argument usbfs request (`DISCONNECT`, `CONNECT`) on
    /// interface 0 through `USBDEVFS_IOCTL`.
    fn interface_ioctl(&self, code: u32) -> io::Result<()> {
        let mut arg = ioc::UsbIoctl {
            ifno: 0,
            // The same bits: the kernel reads the field as the request.
            ioctl_code: libc::c_int::from_ne_bytes(code.to_ne_bytes()),
            data: std::ptr::null_mut(),
        };
        // SAFETY: the descriptor is an open usbfs node owned by `self`;
        // `arg` is a live `usbdevfs_ioctl` whose inner code takes no
        // argument, so its null data pointer is never followed, and the
        // request number was computed from that struct's size.
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                ioc::request(ioc::IOCTL),
                &raw mut arg,
            )
        };
        errno_result(rc).map(|_| ())
    }

    /// Claim interface 0: a bound kernel driver is detached first, only
    /// when no process holds its tty; an interface another program holds
    /// through usbfs is never taken.
    pub fn claim(&mut self, tty: Option<&str>, proc_root: &Path) -> Result<(), ClaimError> {
        if let Some(driver) = self.driver()? {
            if driver == "usbfs" {
                return Err(ClaimError::Held);
            }
            if let Some(tty) = tty {
                let pids = tty_holders(tty, proc_root);
                if !pids.is_empty() {
                    return Err(ClaimError::TtyHeld {
                        tty: tty.to_string(),
                        pids,
                    });
                }
            }
            self.interface_ioctl(ioc::DISCONNECT)?;
            self.detached = Some(driver);
        }
        let mut interface: libc::c_uint = INTERFACE;
        // SAFETY: the descriptor is an open usbfs node owned by `self`;
        // the kernel reads one `unsigned int` from `interface`, which lives
        // across the call.
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                ioc::request(ioc::CLAIMINTERFACE),
                &raw mut interface,
            )
        };
        match errno_result(rc) {
            Ok(_) => {
                self.claimed = true;
                Ok(())
            }
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => Err(ClaimError::Held),
            Err(e) => Err(ClaimError::Io(e)),
        }
    }

    /// The kernel driver this run detached, if it did.
    pub fn detached(&self) -> Option<&str> {
        self.detached.as_deref()
    }
}

fn millis(d: Duration) -> u32 {
    u32::try_from(d.as_millis()).unwrap_or(u32::MAX).max(1)
}

impl Transport for UsbDevice {
    fn vendor_out(&mut self, request: u8, value: u16, index: u16) -> io::Result<()> {
        let mut arg = ioc::CtrlTransfer {
            request_type: 0x40,
            request,
            value,
            index,
            length: 0,
            timeout: 1000,
            data: std::ptr::null_mut(),
        };
        // SAFETY: the descriptor is an open usbfs node owned by `self`;
        // `arg` is a live `usbdevfs_ctrltransfer` with a zero length, so the
        // kernel copies nothing through its null data pointer, and the
        // request number was computed from that struct's size.
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                ioc::request(ioc::CONTROL),
                &raw mut arg,
            )
        };
        errno_result(rc).map(|_| ())
    }

    fn bulk_in(&mut self, endpoint: u8, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let mut arg = ioc::BulkTransfer {
            ep: libc::c_uint::from(endpoint),
            len: libc::c_uint::try_from(buf.len()).unwrap_or(libc::c_uint::MAX),
            timeout: millis(timeout),
            data: buf.as_mut_ptr().cast(),
        };
        // SAFETY: the descriptor is an open usbfs node owned by `self`;
        // `arg.data` points at `buf`, which is exclusively borrowed for the
        // call and at least `arg.len` bytes long, so the kernel's copy of at
        // most `len` bytes stays inside it; the request number was computed
        // from the struct's size.
        let rc =
            unsafe { libc::ioctl(self.file.as_raw_fd(), ioc::request(ioc::BULK), &raw mut arg) };
        match errno_result(rc) {
            Ok(n) => Ok(usize::try_from(n).unwrap_or(0).min(buf.len())),
            Err(e) if e.raw_os_error() == Some(libc::ETIMEDOUT) => Ok(0),
            Err(e) => Err(e),
        }
    }

    fn bulk_out(&mut self, endpoint: u8, data: &[u8], timeout: Duration) -> io::Result<usize> {
        let mut arg = ioc::BulkTransfer {
            ep: libc::c_uint::from(endpoint),
            len: libc::c_uint::try_from(data.len()).unwrap_or(libc::c_uint::MAX),
            timeout: millis(timeout),
            // The kernel only reads an OUT transfer's buffer.
            data: data.as_ptr().cast_mut().cast(),
        };
        // SAFETY: the descriptor is an open usbfs node owned by `self`;
        // `arg.data` points at `data`, borrowed for the call and at least
        // `arg.len` bytes long; for an OUT endpoint the kernel only reads
        // from it, so the shared borrow is never written through.
        let rc =
            unsafe { libc::ioctl(self.file.as_raw_fd(), ioc::request(ioc::BULK), &raw mut arg) };
        errno_result(rc).map(|n| usize::try_from(n).unwrap_or(0))
    }

    fn max_packet(&self) -> usize {
        self.max_packet
    }
}

impl Drop for UsbDevice {
    fn drop(&mut self) {
        if self.claimed {
            let mut interface: libc::c_uint = INTERFACE;
            // SAFETY: the descriptor is still open (the file closes after
            // this body); the kernel reads one `unsigned int` from
            // `interface`, which lives across the call.
            let _ = unsafe {
                libc::ioctl(
                    self.file.as_raw_fd(),
                    ioc::request(ioc::RELEASEINTERFACE),
                    &raw mut interface,
                )
            };
        }
        if self.detached.is_some() {
            // Give the interface back to the driver this run detached.
            let _ = self.interface_ioctl(ioc::CONNECT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ioc::*;
    use super::*;

    #[test]
    fn struct_sizes_follow_the_pointer_width() {
        let ptr = std::mem::size_of::<usize>();
        assert_eq!(
            std::mem::size_of::<CtrlTransfer>(),
            if ptr == 8 { 24 } else { 16 }
        );
        assert_eq!(
            std::mem::size_of::<BulkTransfer>(),
            if ptr == 8 { 24 } else { 16 }
        );
        assert_eq!(
            std::mem::size_of::<UsbIoctl>(),
            if ptr == 8 { 16 } else { 12 }
        );
        assert_eq!(std::mem::size_of::<GetDriver>(), 260);
    }

    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    #[test]
    fn the_x86_64_numbers_are_the_kernel_headers() {
        assert_eq!(CONTROL, 0xC018_5500);
        assert_eq!(BULK, 0xC018_5502);
        assert_eq!(GETDRIVER, 0x4104_5508);
        assert_eq!(CLAIMINTERFACE, 0x8004_550F);
        assert_eq!(RELEASEINTERFACE, 0x8004_5510);
        assert_eq!(IOCTL, 0xC010_5512);
        assert_eq!(DISCONNECT, 0x5516);
        assert_eq!(CONNECT, 0x5517);
    }

    #[test]
    fn thirty_two_bit_mips_and_arm_encode_their_own_way() {
        // The 32-bit struct sizes: ctrltransfer and bulktransfer 16,
        // usbdevfs_ioctl 12, getdriver 260, unsigned int 4.
        let mips = THREE_BIT;
        assert_eq!(ioc(mips, mips.read | mips.write, b'U', 0, 16), 0xC010_5500);
        assert_eq!(ioc(mips, mips.read | mips.write, b'U', 2, 16), 0xC010_5502);
        assert_eq!(ioc(mips, mips.write, b'U', 8, 260), 0x8104_5508);
        assert_eq!(ioc(mips, mips.read, b'U', 15, 4), 0x4004_550F);
        assert_eq!(ioc(mips, mips.read, b'U', 16, 4), 0x4004_5510);
        assert_eq!(ioc(mips, mips.read | mips.write, b'U', 18, 12), 0xC00C_5512);
        assert_eq!(disconnect(mips), 0x2000_5516);
        assert_eq!(connect(mips), 0x2000_5517);

        let arm = GENERIC;
        assert_eq!(ioc(arm, arm.read | arm.write, b'U', 0, 16), 0xC010_5500);
        assert_eq!(ioc(arm, arm.write, b'U', 8, 260), 0x4104_5508);
        assert_eq!(ioc(arm, arm.read, b'U', 15, 4), 0x8004_550F);
        assert_eq!(ioc(arm, arm.read | arm.write, b'U', 18, 12), 0xC00C_5512);
        assert_eq!(disconnect(arm), 0x5516);
    }

    #[test]
    fn the_target_s_numbers_come_from_its_layout_and_sizes() {
        assert_eq!(CONTROL, control(TARGET));
        assert_eq!(
            (CONTROL >> 16) & ((1 << TARGET.size_bits) - 1),
            std::mem::size_of::<CtrlTransfer>() as u32
        );
        assert_eq!(
            (BULK >> 16) & ((1 << TARGET.size_bits) - 1),
            std::mem::size_of::<BulkTransfer>() as u32
        );
        assert_eq!(
            (IOCTL >> 16) & ((1 << TARGET.size_bits) - 1),
            std::mem::size_of::<UsbIoctl>() as u32
        );
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("sctl-obd-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn device(s: &Scratch, name: &str, ids: (&str, &str), bus: u16, dev: u16) {
        s.write(&format!("{name}/idVendor"), &format!("{}\n", ids.0));
        s.write(&format!("{name}/idProduct"), &format!("{}\n", ids.1));
        s.write(&format!("{name}/busnum"), &format!("{bus}\n"));
        s.write(&format!("{name}/devnum"), &format!("{dev}\n"));
    }

    #[test]
    fn sysfs_lists_devices_with_their_ids_and_skips_interfaces() {
        let s = Scratch::new("scan");
        device(&s, "1-1.2", ("0403", "6015"), 1, 4);
        s.write("1-1.2/product", "FT230X Basic UART\n");
        s.write("1-1.2/serial", "FAKE 0001\n");
        s.write("1-1.2/bcdDevice", "1000\n");
        s.write("1-1.2/1-1.2:1.0/ep_81/wMaxPacketSize", "0040\n");
        std::fs::create_dir_all(s.0.join("1-1.2/1-1.2:1.0/ttyUSB0")).unwrap();
        device(&s, "1-1.1", ("2c7c", "0125"), 1, 3);
        device(&s, "usb1", ("1d6b", "0002"), 1, 1);
        // An interface entry, and a device sysfs lists without its ids.
        s.write("1-1.1:1.0/bInterfaceNumber", "00\n");
        s.write("1-1.3/busnum", "1\n");

        let found = scan(&s.0);
        let names: Vec<&str> = found.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["usb1", "1-1.1", "1-1.2"]);
        let adapter = &found[2];
        assert_eq!(adapter.node(), "001/004");
        assert_eq!(adapter.ids(), "0403:6015");
        assert_eq!(adapter.max_packet, Some(64));
        assert_eq!(adapter.bcd_device, Some(0x1000));
        assert_eq!(adapter.product_name.as_deref(), Some("FT230X Basic UART"));
        assert_eq!(adapter.tty.as_deref(), Some("ttyUSB0"));
        // The serial string whole, its space kept, its newline dropped.
        assert_eq!(adapter.serial.as_deref(), Some("FAKE 0001"));
        assert_eq!(found[1].tty, None);
        assert_eq!(found[1].serial, None);
        assert!(scan(&s.0.join("absent")).is_empty());
    }

    #[test]
    fn classify_names_supported_and_unsupported_chips() {
        assert!(matches!(classify(0x0403, 0x6015), Kind::Supported(c) if c.name == "FT-X"));
        assert_eq!(classify(0x0403, 0x6016), Kind::Unsupported("FTDI"));
        assert_eq!(classify(0x1a86, 0x7523), Kind::Unsupported("CH340"));
        assert_eq!(classify(0x10c4, 0xea60), Kind::Unsupported("CP210x"));
        assert_eq!(classify(0x067b, 0x2303), Kind::Unsupported("PL2303"));
        assert_eq!(classify(0x2c7c, 0x0125), Kind::Other);
    }

    #[test]
    fn tty_holders_read_proc_fd_links() {
        let s = Scratch::new("proc");
        std::fs::create_dir_all(s.0.join("42/fd")).unwrap();
        std::fs::create_dir_all(s.0.join("43/fd")).unwrap();
        std::fs::create_dir_all(s.0.join("self")).unwrap();
        std::os::unix::fs::symlink("/dev/ttyUSB0", s.0.join("42/fd/3")).unwrap();
        std::os::unix::fs::symlink("/dev/null", s.0.join("43/fd/0")).unwrap();
        assert_eq!(tty_holders("ttyUSB0", &s.0), [42]);
        assert!(tty_holders("ttyUSB1", &s.0).is_empty());
    }

    #[test]
    fn a_missing_node_is_an_error_naming_the_path() {
        let s = Scratch::new("nodes");
        let root = s.0.to_string_lossy().into_owned();
        let Err(e) = UsbDevice::open(1, 4, &[&root], 64) else {
            panic!("no node exists there");
        };
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(e.to_string().contains("001/004"));
    }
}
