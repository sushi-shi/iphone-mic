//! Finds the phone and opens a connection to one of the app's two ports: over
//! USB via usbmuxd, over Wi-Fi via mDNS, or at an explicit address.

use crate::{discovery, usbmux};
use anyhow::{anyhow, bail, Context, Result};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Both streams send at least once a second, so this much silence means the
/// link is dead (e.g. the phone left Wi-Fi range without closing the socket).
const READ_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Mic,
    Camera,
}

pub struct Sources {
    pub tcp: Option<String>,
    pub discovery: Option<discovery::Discovery>,
    pub port: u16,
    pub camera_port: u16,
    pub serial: Option<String>,
}

pub enum Socket {
    Tcp(TcpStream),
    Usb(UnixStream),
}

impl Socket {
    pub fn try_clone(&self) -> io::Result<Socket> {
        Ok(match self {
            Socket::Tcp(s) => Socket::Tcp(s.try_clone()?),
            Socket::Usb(s) => Socket::Usb(s.try_clone()?),
        })
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Socket::Tcp(s) => s.read(buf),
            Socket::Usb(s) => s.read(buf),
        }
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Socket::Tcp(s) => s.write(buf),
            Socket::Usb(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Link {
    pub name: String,
    pub socket: Socket,
    pub usb: bool,
}

/// The phone is there, but the app isn't listening on this service's port.
#[derive(Debug)]
pub struct NotListening(Service);

impl std::fmt::Display for NotListening {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            Service::Mic => "connection refused: is the iphone-mic app running on the phone?",
            Service::Camera => {
                "connection refused: is the iphone-mic app open, with its Camera switch on?"
            }
        })
    }
}

impl std::error::Error for NotListening {}

pub fn not_listening(service: Service) -> anyhow::Error {
    anyhow!(NotListening(service))
}

impl Sources {
    fn port_for(&self, service: Service) -> u16 {
        match service {
            Service::Mic => self.port,
            Service::Camera => self.camera_port,
        }
    }

    /// Explicit address first, then USB, then Wi-Fi.
    pub fn connect(&self, service: Service) -> Result<Link> {
        if let Some(addr) = &self.tcp {
            let mut resolved = addr
                .to_socket_addrs()
                .with_context(|| format!("resolving {addr}"))?
                .next()
                .with_context(|| format!("{addr} has no address"))?;
            if service == Service::Camera {
                resolved.set_port(self.camera_port);
            }
            return tcp_link(addr.clone(), resolved, service);
        }

        let usb_error = match self.connect_usb(service) {
            Ok(link) => return Ok(link),
            Err(e) => e,
        };
        let Some(discovery) = &self.discovery else {
            return Err(usb_error.context("waiting for an iPhone on USB"));
        };
        for (name, mut addr) in discovery.phones() {
            // Only the microphone is advertised; the camera is at the same address.
            if service == Service::Camera {
                addr.set_port(self.camera_port);
            }
            match tcp_link(format!("{name} (Wi-Fi)"), addr, service) {
                Ok(link) => return Ok(link),
                Err(e) => log::debug!("{e:#}"),
            }
        }
        if usb_error.is::<NotListening>() {
            return Err(usb_error);
        }
        bail!("waiting for an iPhone on USB ({usb_error:#}) or Wi-Fi (none found)")
    }

    fn connect_usb(&self, service: Service) -> Result<Link> {
        let phones = usbmux::list_devices()?.into_iter().filter(|d| {
            d.connection == "USB" && self.serial.as_deref().is_none_or(|s| d.serial == s)
        });
        first_serving(phones, |device| {
            let s = usbmux::connect(device, self.port_for(service)).map_err(|e| {
                if e.is::<usbmux::Refused>() { not_listening(service) } else { e }
            })?;
            s.set_read_timeout(Some(READ_TIMEOUT))?;
            Ok(Link {
                name: format!("iPhone {} (USB)", device.serial),
                socket: Socket::Usb(s),
                usb: true,
            })
        })
    }
}

/// The first phone that takes the connection. With two attached, one may be the
/// microphone and the other the camera, so a refusal means trying the next.
fn first_serving<D, L>(
    phones: impl IntoIterator<Item = D>,
    connect: impl Fn(&D) -> Result<L>,
) -> Result<L> {
    let mut error = None;
    for phone in phones {
        match connect(&phone) {
            Ok(link) => return Ok(link),
            // The most useful error to end up with: a phone that is there.
            Err(e) if e.is::<NotListening>() || error.is_none() => error = Some(e),
            Err(_) => {}
        }
    }
    Err(error.unwrap_or_else(|| anyhow!("no iPhone on USB")))
}

fn tcp_link(name: String, addr: SocketAddr, service: Service) -> Result<Link> {
    let s = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|e| {
        if e.kind() == io::ErrorKind::ConnectionRefused {
            not_listening(service)
        } else {
            anyhow!(e)
        }
        .context(format!("connecting to {name} at {addr}"))
    })?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(READ_TIMEOUT))?;
    s.set_write_timeout(Some(READ_TIMEOUT))?;
    Ok(Link { name, socket: Socket::Tcp(s), usb: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_phone_that_serves() {
        let connect = |phone: &&str| match *phone {
            "camera" => Ok("camera"),
            "microphone" => Err(not_listening(Service::Camera)),
            _ => Err(anyhow!("locked")),
        };
        assert_eq!(first_serving(["microphone", "camera"], connect).unwrap(), "camera");
        assert_eq!(first_serving(["locked", "camera"], connect).unwrap(), "camera");
        let refused = |phones: &[&'static str]| {
            first_serving(phones.to_vec(), connect).unwrap_err().is::<NotListening>()
        };
        assert!(refused(&["locked", "microphone"]));
        assert!(refused(&["microphone", "locked"]));
        assert!(!refused(&["locked"]));
        assert!(!refused(&[]));
    }
}
