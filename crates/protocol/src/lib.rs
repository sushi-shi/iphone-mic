//! Wire formats between the iPhone app (server) and the Linux daemon (client).
//! This file is the microphone; the camera is in [`video`].
//!
//! The phone listens on [`DEFAULT_PORT`]. usbmuxd tunnels a host connection to
//! that port over the Lightning cable, and the same socket also works over Wi-Fi.
//! With Wi-Fi allowed, the phone also listens on its LAN address and advertises
//! itself as [`MDNS_SERVICE_TYPE`]. On accept, the phone sends one
//! [`StreamHeader`], then an endless stream of
//! interleaved signed 16-bit little-endian PCM frames. Nothing flows back.

pub mod video;

pub const MAGIC: [u8; 4] = *b"IPMC";
pub const VERSION: u8 = 1;
pub const DEFAULT_PORT: u16 = 50505;
/// Bonjour/mDNS service type the phone advertises while Wi-Fi is allowed.
pub const MDNS_SERVICE_TYPE: &str = "_iphonemic._tcp";
pub const HEADER_LEN: usize = 12;
pub const BYTES_PER_SAMPLE: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamHeader {
    pub sample_rate: u32,
    pub channels: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HeaderError {
    BadMagic([u8; 4]),
    UnsupportedVersion(u8),
    BadFormat { sample_rate: u32, channels: u8 },
}

impl std::fmt::Display for HeaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadMagic(m) => write!(f, "not an iphone-mic stream (magic {m:02x?})"),
            Self::UnsupportedVersion(v) => {
                write!(f, "protocol version {v}, this build speaks {VERSION}")
            }
            Self::BadFormat { sample_rate, channels } => {
                write!(f, "unusable format: {sample_rate} Hz, {channels} channels")
            }
        }
    }
}

impl std::error::Error for HeaderError {}

impl StreamHeader {
    /// Layout: magic[4] version[1] channels[1] reserved[2] sample_rate[4 LE].
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..4].copy_from_slice(&MAGIC);
        b[4] = VERSION;
        b[5] = self.channels;
        b[8..12].copy_from_slice(&self.sample_rate.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8; HEADER_LEN]) -> Result<Self, HeaderError> {
        let magic: [u8; 4] = b[0..4].try_into().unwrap();
        if magic != MAGIC {
            return Err(HeaderError::BadMagic(magic));
        }
        if b[4] != VERSION {
            return Err(HeaderError::UnsupportedVersion(b[4]));
        }
        let channels = b[5];
        let sample_rate = u32::from_le_bytes(b[8..12].try_into().unwrap());
        if channels == 0 || channels > 2 || !(8_000..=192_000).contains(&sample_rate) {
            return Err(HeaderError::BadFormat { sample_rate, channels });
        }
        Ok(Self { sample_rate, channels })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let h = StreamHeader { sample_rate: 48_000, channels: 1 };
        assert_eq!(StreamHeader::decode(&h.encode()), Ok(h));
    }

    #[test]
    fn rejects_garbage() {
        let mut b = StreamHeader { sample_rate: 48_000, channels: 1 }.encode();
        b[0] = b'X';
        assert!(matches!(StreamHeader::decode(&b), Err(HeaderError::BadMagic(_))));
        let mut b = StreamHeader { sample_rate: 48_000, channels: 1 }.encode();
        b[5] = 0;
        assert!(matches!(StreamHeader::decode(&b), Err(HeaderError::BadFormat { .. })));
    }
}
