//! The virtual webcam: a v4l2loopback device this process writes frames to and
//! any app reads as a camera. The few ioctls it takes are declared here.

use anyhow::{bail, Context, Result};
use iphone_mic_protocol::video::Config;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::mem::size_of;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
const PIX_FMT_YUV420: u32 = u32::from_le_bytes(*b"YU12");
/// Tells the kernel that the fields after `private` are filled in.
const PIX_FMT_PRIV_MAGIC: u32 = 0xfeed_cafe;
const FIELD_NONE: u32 = 1;
const COLORSPACE_REC709: u32 = 3;
const YCBCR_ENC_709: u32 = 2;
const QUANTIZATION_LIM_RANGE: u32 = 2;
const XFER_FUNC_709: u32 = 1;
/// v4l2loopback's own event: how many apps are capturing (it reports 0 or 1).
const EVENT_CLIENT_USAGE: u32 = 0x0800_0000 + 0x08e0_0000 + 1;
const EVENT_SUB_FL_SEND_INITIAL: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    private: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

/// `struct v4l2_format`; the union holds pointers, hence its alignment.
#[repr(C, align(8))]
struct Format {
    kind: u32,
    _pad: u32,
    pix: PixFormat,
    _rest: [u8; 200 - size_of::<PixFormat>()],
}

#[repr(C)]
struct StreamParm {
    kind: u32,
    capability: u32,
    mode: u32,
    interval_numerator: u32,
    interval_denominator: u32,
    _rest: [u8; 200 - 16],
}

#[repr(C)]
#[derive(Default)]
struct EventSubscription {
    kind: u32,
    id: u32,
    flags: u32,
    reserved: [u32; 5],
}

#[repr(C, align(8))]
struct Event {
    kind: u32,
    _pad: u32,
    data: [u32; 16],
    pending: u32,
    sequence: u32,
    timestamp: [i64; 2],
    id: u32,
    reserved: [u32; 8],
}

const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    dir << 30 | (size as u64) << 16 | (b'V' as u64) << 8 | nr
}
const WRITE: u64 = 1;
const READ: u64 = 2;
const S_FMT: u64 = ioc(READ | WRITE, 5, size_of::<Format>());
const S_PARM: u64 = ioc(READ | WRITE, 22, size_of::<StreamParm>());
const DQEVENT: u64 = ioc(READ, 89, size_of::<Event>());
const SUBSCRIBE_EVENT: u64 = ioc(WRITE, 90, size_of::<EventSubscription>());

// The kernel's own sizes, from <linux/videodev2.h> on 64-bit.
const _: () = assert!(size_of::<Format>() == 208);
const _: () = assert!(size_of::<StreamParm>() == 204);
const _: () = assert!(size_of::<EventSubscription>() == 32);
const _: () = assert!(size_of::<Event>() == 136);

pub struct Device {
    file: File,
    pub path: PathBuf,
    frame_len: usize,
    /// Whether the driver tells us when apps start and stop capturing.
    pub reports_usage: bool,
}

/// Bytes in one I420 frame.
pub fn frame_len(c: &Config) -> usize {
    c.width as usize * c.height as usize * 3 / 2
}

/// The device whose card label is `label`, as set by the module option.
pub fn find(label: &str) -> Result<PathBuf> {
    let dir = Path::new("/sys/class/video4linux");
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = std::fs::read_to_string(entry.path().join("name")).unwrap_or_default();
        if name.trim_end() == label {
            return Ok(Path::new("/dev").join(entry.file_name()));
        }
    }
    bail!("no v4l2loopback device labelled '{label}' (is services.iphone-mic.camera enabled?)")
}

impl Device {
    /// Opens `path` for output and fixes its format to I420 at `config`'s size.
    pub fn open(path: &Path, config: &Config) -> Result<Device> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        let mut dev =
            Device { file, path: path.to_owned(), frame_len: frame_len(config), reports_usage: false };

        let (w, h) = (config.width as u32, config.height as u32);
        let mut format = Format {
            kind: BUF_TYPE_VIDEO_OUTPUT,
            _pad: 0,
            pix: PixFormat {
                width: w,
                height: h,
                pixelformat: PIX_FMT_YUV420,
                field: FIELD_NONE,
                bytesperline: w,
                sizeimage: dev.frame_len as u32,
                colorspace: COLORSPACE_REC709,
                private: PIX_FMT_PRIV_MAGIC,
                flags: 0,
                ycbcr_enc: YCBCR_ENC_709,
                quantization: QUANTIZATION_LIM_RANGE,
                xfer_func: XFER_FUNC_709,
            },
            _rest: [0; 200 - size_of::<PixFormat>()],
        };
        // SAFETY: each request code encodes the size of the struct passed with it.
        unsafe { dev.ioctl(S_FMT, &mut format) }
            .with_context(|| format!("setting the format of {}", path.display()))?;
        let got = format.pix;
        if (got.width, got.height, got.pixelformat, got.sizeimage as usize)
            != (w, h, PIX_FMT_YUV420, dev.frame_len)
        {
            bail!("{} only accepts {}x{}", path.display(), got.width, got.height);
        }

        let mut parm = StreamParm {
            kind: BUF_TYPE_VIDEO_OUTPUT,
            capability: 0,
            mode: 0,
            interval_numerator: 1,
            interval_denominator: config.fps as u32,
            _rest: [0; 200 - 16],
        };
        // Only advisory: apps show it, nothing is paced by it.
        if let Err(e) = unsafe { dev.ioctl(S_PARM, &mut parm) } {
            log::debug!("setting the frame rate of {}: {e}", path.display());
        }

        let mut sub = EventSubscription {
            kind: EVENT_CLIENT_USAGE,
            flags: EVENT_SUB_FL_SEND_INITIAL,
            ..Default::default()
        };
        dev.reports_usage = unsafe { dev.ioctl(SUBSCRIBE_EVENT, &mut sub) }.is_ok();
        Ok(dev)
    }

    /// # Safety
    /// `request` must take a pointer to a `T`.
    unsafe fn ioctl<T>(&self, request: u64, arg: &mut T) -> io::Result<()> {
        loop {
            if unsafe { libc::ioctl(self.file.as_raw_fd(), request as _, arg as *mut T) } >= 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    /// The latest news on whether an app is capturing, if there is any.
    pub fn take_usage(&self) -> Option<bool> {
        let mut latest = None;
        loop {
            let mut event = Event {
                kind: 0,
                _pad: 0,
                data: [0; 16],
                pending: 0,
                sequence: 0,
                timestamp: [0; 2],
                id: 0,
                reserved: [0; 8],
            };
            if unsafe { self.ioctl(DQEVENT, &mut event) }.is_err() {
                return latest;
            }
            if event.kind == EVENT_CLIENT_USAGE {
                latest = Some(event.data[0] > 0);
            }
        }
    }

    pub fn write_frame(&mut self, i420: &[u8]) -> Result<()> {
        debug_assert_eq!(i420.len(), self.frame_len);
        let n = self
            .file
            .write(i420)
            .with_context(|| format!("writing to {}", self.path.display()))?;
        if n != self.frame_len {
            bail!("{} took {n} of {} bytes", self.path.display(), self.frame_len);
        }
        Ok(())
    }
}

impl AsFd for Device {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}
