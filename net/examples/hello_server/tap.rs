use std::ffi::{c_int, c_short, c_ulong};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

use xnuil_net::{Device, MAX_FRAME, TransmitError};

// From <fcntl.h>, <linux/if.h> and <linux/if_tun.h>, for x86-64.
const O_NONBLOCK: c_int = 0o4000;
const IFNAMSIZ: usize = 16;
const TUNSETIFF: c_ulong = 0x4004_54ca;
const IFF_TAP: c_short = 0x0002;
/// Without this, Linux puts 4 extra bytes before every frame.
const IFF_NO_PI: c_short = 0x1000;

/// `struct ifreq`. The kernel copies all 40 bytes, so the padding is needed.
#[repr(C)]
struct IfReq {
    name: [u8; IFNAMSIZ],
    flags: c_short,
    _rest: [u8; 22],
}

const _: () = assert!(size_of::<IfReq>() == 40);

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

pub struct Tap {
    file: File,
    mac: [u8; 6],
}

impl Tap {
    /// Attaches to the TAP interface `name`. `mac` is the address of our end,
    /// and must differ from the one Linux gave the interface.
    pub fn open(name: &str, mac: [u8; 6]) -> io::Result<Self> {
        // Strictly shorter, to leave room for the terminating NUL.
        if name.len() >= IFNAMSIZ {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "interface name is longer than 15 bytes",
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open("/dev/net/tun")?;

        let mut request = IfReq {
            name: [0; IFNAMSIZ],
            flags: IFF_TAP | IFF_NO_PI,
            _rest: [0; 22],
        };
        request.name[..name.len()].copy_from_slice(name.as_bytes());

        // SAFETY: the fd is open, and TUNSETIFF reads and writes one `ifreq`,
        // which `request` matches in size and layout.
        if unsafe { ioctl(file.as_raw_fd(), TUNSETIFF, &raw mut request) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { file, mac })
    }
}

impl Device for Tap {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), TransmitError> {
        if frame.len() > MAX_FRAME {
            return Err(TransmitError::TooLong);
        }
        // One write is one frame, so there is no partial write to continue.
        match self.file.write(frame) {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == ErrorKind::WouldBlock => Err(TransmitError::Busy),
            Err(error) => {
                eprintln!("tap: transmit failed: {error}");
                Err(TransmitError::Failed)
            }
        }
    }

    fn receive(&mut self, buf: &mut [u8; MAX_FRAME]) -> Option<usize> {
        match self.file.read(buf) {
            Ok(len) => Some(len),
            Err(error) if error.kind() == ErrorKind::WouldBlock => None,
            // The interface is down or gone, and polling again will not fix it.
            Err(error) => panic!("tap: receive failed: {error}"),
        }
    }
}
