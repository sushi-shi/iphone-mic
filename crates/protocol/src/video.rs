//! Camera wire format.
//!
//! Video has its own TCP connection on [`VIDEO_PORT`], so a large frame never
//! holds up the audio stream. The phone only listens there while its Camera
//! switch is on, and only captures while a client is connected and has sent
//! [`ToPhone::Configure`].
//!
//! Both sides open with an 8-byte [`preamble`]. After that each direction is a
//! sequence of messages: kind[1] flags[1] reserved[2] payload_len[4 LE], then
//! the payload. All integers are little-endian.
//!
//! The phone sends a [`State`] at least every [`HEARTBEAT_MS`], also while it
//! has no picture to send, so silence means the link is dead.

use std::io::{self, Read, Write};

pub const VIDEO_PORT: u16 = 50506;
pub const VIDEO_MAGIC: [u8; 4] = *b"IPMV";
pub const VIDEO_VERSION: u8 = 1;
pub const PREAMBLE_LEN: usize = 8;
pub const MESSAGE_HEADER_LEN: usize = 8;
/// No encoded frame comes near this; a larger length is a corrupt stream.
pub const MAX_PAYLOAD: usize = 8 << 20;
pub const HEARTBEAT_MS: u64 = 1000;

const KIND_CONFIGURE: u8 = 1;
const KIND_LENS: u8 = 2;
const KIND_ZOOM: u8 = 3;
const KIND_TORCH: u8 = 4;
const KIND_FOCUS_LOCK: u8 = 5;
const KIND_KEYFRAME: u8 = 6;
const KIND_STATE: u8 = 64;
const KIND_FRAME: u8 = 65;

const FLAG_KEYFRAME: u8 = 1;

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

pub fn preamble() -> [u8; PREAMBLE_LEN] {
    let mut b = [0u8; PREAMBLE_LEN];
    b[..4].copy_from_slice(&VIDEO_MAGIC);
    b[4] = VIDEO_VERSION;
    b
}

/// Reads the other side's preamble and checks that it speaks our version.
pub fn expect_preamble(r: &mut impl Read) -> io::Result<()> {
    let mut b = [0u8; PREAMBLE_LEN];
    r.read_exact(&mut b)?;
    if b[..4] != VIDEO_MAGIC {
        return Err(invalid("not an iphone-mic camera connection"));
    }
    if b[4] != VIDEO_VERSION {
        return Err(invalid(format!(
            "the other side speaks camera protocol version {}, this build speaks {VIDEO_VERSION}: \
             update the older one",
            b[4]
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Lens {
    Front = 0,
    Wide = 1,
    UltraWide = 2,
    Tele = 3,
}

impl Lens {
    pub const ALL: [Lens; 4] = [Lens::Front, Lens::Wide, Lens::UltraWide, Lens::Tele];

    pub fn name(self) -> &'static str {
        match self {
            Lens::Front => "front",
            Lens::Wide => "wide",
            Lens::UltraWide => "ultrawide",
            Lens::Tele => "tele",
        }
    }

    pub fn from_name(name: &str) -> Option<Lens> {
        Self::ALL.into_iter().find(|l| l.name() == name)
    }

    pub fn from_u8(v: u8) -> Option<Lens> {
        Self::ALL.into_iter().find(|l| *l as u8 == v)
    }
}

/// The lenses a phone has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Lenses(pub u8);

impl Lenses {
    pub fn insert(&mut self, lens: Lens) {
        self.0 |= 1 << lens as u8;
    }

    pub fn contains(self, lens: Lens) -> bool {
        self.0 & (1 << lens as u8) != 0
    }

    pub fn iter(self) -> impl Iterator<Item = Lens> {
        Lens::ALL.into_iter().filter(move |l| self.contains(*l))
    }
}

/// Why the phone is connected but not sending pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Paused {
    No = 0,
    /// iOS stops the camera for apps that aren't on screen.
    Background = 1,
    /// Another app, a call or split view has the camera.
    InUse = 2,
    TooHot = 3,
    NoPermission = 4,
    /// Capture failed; the app shows the details.
    Failed = 5,
}

impl Paused {
    fn from_u8(v: u8) -> Paused {
        match v {
            0 => Paused::No,
            1 => Paused::Background,
            2 => Paused::InUse,
            3 => Paused::TooHot,
            4 => Paused::NoPermission,
            _ => Paused::Failed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Landscape size. Held upright, the phone sends the transposed size.
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub kbps: u32,
}

impl Config {
    pub fn is_sane(&self) -> bool {
        (160..=3840).contains(&self.width)
            && (120..=2160).contains(&self.height)
            && self.width.is_multiple_of(8)
            && self.height.is_multiple_of(2)
            && (1..=60).contains(&self.fps)
            && (100..=100_000).contains(&self.kbps)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToPhone {
    /// Start capturing, or change the format.
    Configure(Config),
    Lens(Lens),
    /// Zoom in hundredths: 100 is the lens's own field of view.
    Zoom(u16),
    Torch(bool),
    /// Hold focus, exposure and white balance where they are.
    FocusLock(bool),
    /// The decoder lost its place and needs a self-contained frame.
    Keyframe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    pub lens: Lens,
    pub lenses: Lenses,
    pub zoom: u16,
    pub max_zoom: u16,
    pub torch: bool,
    pub has_torch: bool,
    pub focus_lock: bool,
    pub paused: Paused,
}

const STATE_LEN: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromPhone {
    State(State),
    Frame(Frame),
}

/// One encoded picture: a complete H.264 access unit in Annex B form. Keyframes
/// carry their own SPS and PPS, so decoding can start at any of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub keyframe: bool,
    /// Capture time on the phone's clock.
    pub pts_us: u64,
    pub data: Vec<u8>,
}

fn header(kind: u8, flags: u8, len: usize) -> [u8; MESSAGE_HEADER_LEN] {
    let mut b = [0u8; MESSAGE_HEADER_LEN];
    b[0] = kind;
    b[1] = flags;
    b[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    b
}

fn read_message(r: &mut impl Read) -> io::Result<(u8, u8, Vec<u8>)> {
    let mut h = [0u8; MESSAGE_HEADER_LEN];
    r.read_exact(&mut h)?;
    let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(invalid(format!("message of {len} bytes")));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok((h[0], h[1], payload))
}

fn short(kind: u8) -> io::Error {
    invalid(format!("message kind {kind} is too short"))
}

fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

impl ToPhone {
    pub fn encode(&self) -> Vec<u8> {
        let (kind, payload) = match *self {
            ToPhone::Configure(c) => {
                let mut p = Vec::with_capacity(9);
                p.extend_from_slice(&c.width.to_le_bytes());
                p.extend_from_slice(&c.height.to_le_bytes());
                p.push(c.fps);
                p.extend_from_slice(&c.kbps.to_le_bytes());
                (KIND_CONFIGURE, p)
            }
            ToPhone::Lens(l) => (KIND_LENS, vec![l as u8]),
            ToPhone::Zoom(z) => (KIND_ZOOM, z.to_le_bytes().to_vec()),
            ToPhone::Torch(on) => (KIND_TORCH, vec![on as u8]),
            ToPhone::FocusLock(on) => (KIND_FOCUS_LOCK, vec![on as u8]),
            ToPhone::Keyframe => (KIND_KEYFRAME, Vec::new()),
        };
        let mut b = header(kind, 0, payload.len()).to_vec();
        b.extend_from_slice(&payload);
        b
    }

    /// `None` for a kind this build doesn't know, so newer clients can add some.
    pub fn read(r: &mut impl Read) -> io::Result<Option<ToPhone>> {
        let (kind, _, p) = read_message(r)?;
        let need = |n: usize| if p.len() < n { Err(short(kind)) } else { Ok(()) };
        Ok(Some(match kind {
            KIND_CONFIGURE => {
                need(9)?;
                let c = Config {
                    width: le16(&p[0..]),
                    height: le16(&p[2..]),
                    fps: p[4],
                    kbps: u32::from_le_bytes([p[5], p[6], p[7], p[8]]),
                };
                if !c.is_sane() {
                    return Err(invalid(format!("unusable camera format {c:?}")));
                }
                ToPhone::Configure(c)
            }
            KIND_LENS => {
                need(1)?;
                match Lens::from_u8(p[0]) {
                    Some(l) => ToPhone::Lens(l),
                    None => return Ok(None),
                }
            }
            KIND_ZOOM => {
                need(2)?;
                ToPhone::Zoom(le16(&p))
            }
            KIND_TORCH => {
                need(1)?;
                ToPhone::Torch(p[0] != 0)
            }
            KIND_FOCUS_LOCK => {
                need(1)?;
                ToPhone::FocusLock(p[0] != 0)
            }
            KIND_KEYFRAME => ToPhone::Keyframe,
            _ => return Ok(None),
        }))
    }
}

impl State {
    fn encode(&self) -> [u8; STATE_LEN] {
        let mut p = [0u8; STATE_LEN];
        p[0] = self.lens as u8;
        p[1] = self.lenses.0;
        p[2..4].copy_from_slice(&self.zoom.to_le_bytes());
        p[4..6].copy_from_slice(&self.max_zoom.to_le_bytes());
        p[6] = self.torch as u8;
        p[7] = self.has_torch as u8;
        p[8] = self.focus_lock as u8;
        p[9] = self.paused as u8;
        p
    }

    fn decode(p: &[u8]) -> io::Result<State> {
        if p.len() < STATE_LEN {
            return Err(short(KIND_STATE));
        }
        Ok(State {
            lens: Lens::from_u8(p[0]).ok_or_else(|| invalid(format!("unknown lens {}", p[0])))?,
            lenses: Lenses(p[1]),
            zoom: le16(&p[2..]),
            max_zoom: le16(&p[4..]),
            torch: p[6] != 0,
            has_torch: p[7] != 0,
            focus_lock: p[8] != 0,
            paused: Paused::from_u8(p[9]),
        })
    }
}

impl FromPhone {
    pub fn write(&self, w: &mut impl Write) -> io::Result<()> {
        match self {
            FromPhone::State(s) => {
                let mut b = header(KIND_STATE, 0, STATE_LEN).to_vec();
                b.extend_from_slice(&s.encode());
                w.write_all(&b)
            }
            FromPhone::Frame(f) => {
                let flags = if f.keyframe { FLAG_KEYFRAME } else { 0 };
                let mut b = Vec::with_capacity(MESSAGE_HEADER_LEN + 8 + f.data.len());
                b.extend_from_slice(&header(KIND_FRAME, flags, 8 + f.data.len()));
                b.extend_from_slice(&f.pts_us.to_le_bytes());
                b.extend_from_slice(&f.data);
                w.write_all(&b)
            }
        }
    }

    /// `None` for a kind this build doesn't know.
    pub fn read(r: &mut impl Read) -> io::Result<Option<FromPhone>> {
        let (kind, flags, mut p) = read_message(r)?;
        Ok(match kind {
            KIND_STATE => Some(FromPhone::State(State::decode(&p)?)),
            KIND_FRAME => {
                let Some(pts) = p.first_chunk::<8>() else { return Err(short(kind)) };
                let pts_us = u64::from_le_bytes(*pts);
                p.drain(..8);
                Some(FromPhone::Frame(Frame { keyframe: flags & FLAG_KEYFRAME != 0, pts_us, data: p }))
            }
            _ => None,
        })
    }
}

/// Appends `avcc` (NAL units, each behind a big-endian length of `length_size`
/// bytes, as VideoToolbox writes them) to `out` in Annex B form. `false` if the
/// lengths don't add up; `out` is then unusable.
pub fn avcc_to_annex_b(avcc: &[u8], length_size: usize, out: &mut Vec<u8>) -> bool {
    if !(1..=4).contains(&length_size) {
        return false;
    }
    let mut rest = avcc;
    while !rest.is_empty() {
        if rest.len() < length_size {
            return false;
        }
        let (len, tail) = rest.split_at(length_size);
        let len = len.iter().fold(0usize, |n, b| n << 8 | *b as usize);
        if len > tail.len() {
            return false;
        }
        let (nal, tail) = tail.split_at(len);
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        rest = tail;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATE: State = State {
        lens: Lens::UltraWide,
        lenses: Lenses(0b0111),
        zoom: 150,
        max_zoom: 500,
        torch: true,
        has_torch: true,
        focus_lock: false,
        paused: Paused::Background,
    };

    #[test]
    fn preamble_roundtrip_and_mismatch() {
        assert!(expect_preamble(&mut &preamble()[..]).is_ok());
        let mut other = preamble();
        other[4] = 9;
        assert!(expect_preamble(&mut &other[..]).unwrap_err().to_string().contains("version 9"));
        // Someone connected the audio side to the camera port.
        assert!(expect_preamble(&mut &b"IPMC\x01\x01\0\0"[..]).is_err());
    }

    #[test]
    fn to_phone_roundtrip() {
        let config = Config { width: 1280, height: 720, fps: 30, kbps: 6000 };
        let all = [
            ToPhone::Configure(config),
            ToPhone::Lens(Lens::Front),
            ToPhone::Zoom(250),
            ToPhone::Torch(true),
            ToPhone::FocusLock(true),
            ToPhone::Keyframe,
        ];
        let bytes: Vec<u8> = all.iter().flat_map(ToPhone::encode).collect();
        let mut r = &bytes[..];
        for want in all {
            assert_eq!(ToPhone::read(&mut r).unwrap(), Some(want));
        }
        assert!(r.is_empty());
    }

    #[test]
    fn from_phone_roundtrip() {
        let frame = Frame { keyframe: true, pts_us: 123_456_789_012, data: vec![0, 0, 0, 1, 0x65] };
        let all = [FromPhone::State(STATE), FromPhone::Frame(frame)];
        let mut bytes = Vec::new();
        for m in &all {
            m.write(&mut bytes).unwrap();
        }
        let mut r = &bytes[..];
        for want in all {
            assert_eq!(FromPhone::read(&mut r).unwrap(), Some(want));
        }
    }

    #[test]
    fn rejects_bad_messages() {
        let bad = Config { width: 1281, height: 720, fps: 30, kbps: 6000 };
        assert!(ToPhone::read(&mut &ToPhone::Configure(bad).encode()[..]).is_err());
        let huge = header(KIND_FRAME, 0, MAX_PAYLOAD + 1);
        assert!(FromPhone::read(&mut &huge[..]).is_err());
        let truncated = header(KIND_ZOOM, 0, 0);
        assert!(ToPhone::read(&mut &truncated[..]).is_err());
        // Unknown kinds are skipped whole.
        let mut unknown = header(200, 0, 3).to_vec();
        unknown.extend_from_slice(&[1, 2, 3]);
        unknown.extend_from_slice(&ToPhone::Keyframe.encode());
        let mut r = &unknown[..];
        assert_eq!(ToPhone::read(&mut r).unwrap(), None);
        assert_eq!(ToPhone::read(&mut r).unwrap(), Some(ToPhone::Keyframe));
    }

    #[test]
    fn converts_avcc() {
        let mut out = Vec::new();
        assert!(avcc_to_annex_b(&[0, 0, 0, 2, 0x65, 7, 0, 0, 0, 1, 9], 4, &mut out));
        assert_eq!(out, [0, 0, 0, 1, 0x65, 7, 0, 0, 0, 1, 9]);
        assert!(!avcc_to_annex_b(&[0, 0, 0, 9, 1], 4, &mut Vec::new()));
        assert!(!avcc_to_annex_b(&[0, 0], 4, &mut Vec::new()));
    }

    #[test]
    fn lens_names() {
        for l in Lens::ALL {
            assert_eq!(Lens::from_name(l.name()), Some(l));
        }
        assert_eq!(Lenses(0b0101).iter().collect::<Vec<_>>(), [Lens::Front, Lens::UltraWide]);
    }
}
