//! Minimal usbmuxd client: list attached iOS devices and open a TCP tunnel to
//! a port on one of them. Speaks the plist protocol (message type 8) that
//! libimobiledevice's `iproxy` uses, over usbmuxd's unix socket.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

const DEFAULT_SOCKET: &str = "/var/run/usbmuxd";
const MSG_PLIST: u32 = 8;
const HEADER_LEN: usize = 16;
/// usbmuxd answers at once. It has been seen to accept and then say nothing,
/// which must not hang us.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Nothing on the phone listens on the port.
#[derive(Debug)]
pub struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("connection refused")
    }
}

impl std::error::Error for Refused {}

#[derive(Debug, Clone)]
pub struct Device {
    pub id: u64,
    pub serial: String,
    pub connection: String,
}

fn socket_path() -> String {
    // libimobiledevice honours this too (e.g. for usbmuxd-over-network setups).
    std::env::var("USBMUXD_SOCKET_ADDRESS")
        .ok()
        .and_then(|s| s.strip_prefix("UNIX:").map(str::to_owned))
        .unwrap_or_else(|| DEFAULT_SOCKET.to_owned())
}

fn open() -> Result<UnixStream> {
    let path = socket_path();
    let sock = UnixStream::connect(&path)
        .with_context(|| format!("connecting to usbmuxd at {path} (is services.usbmuxd enabled?)"))?;
    sock.set_read_timeout(Some(REPLY_TIMEOUT))?;
    sock.set_write_timeout(Some(REPLY_TIMEOUT))?;
    Ok(sock)
}

fn send<T: Serialize>(sock: &mut UnixStream, tag: u32, body: &T) -> Result<()> {
    let mut xml = Vec::new();
    plist::to_writer_xml(&mut xml, body)?;
    let mut msg = Vec::with_capacity(HEADER_LEN + xml.len());
    msg.extend_from_slice(&((HEADER_LEN + xml.len()) as u32).to_le_bytes());
    msg.extend_from_slice(&1u32.to_le_bytes()); // protocol version
    msg.extend_from_slice(&MSG_PLIST.to_le_bytes());
    msg.extend_from_slice(&tag.to_le_bytes());
    msg.extend_from_slice(&xml);
    sock.write_all(&msg)?;
    Ok(())
}

fn recv(sock: &mut UnixStream) -> Result<plist::Dictionary> {
    let mut header = [0u8; HEADER_LEN];
    sock.read_exact(&mut header)
        .context("usbmuxd isn't answering (try `sudo systemctl restart usbmuxd`)")?;
    let len = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
    let kind = u32::from_le_bytes(header[8..12].try_into().unwrap());
    if kind != MSG_PLIST || len < HEADER_LEN {
        bail!("unexpected usbmuxd message type {kind} (len {len})");
    }
    let mut body = vec![0u8; len - HEADER_LEN];
    sock.read_exact(&mut body)?;
    Ok(plist::from_bytes(&body)?)
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Request<'a> {
    message_type: &'a str,
    client_version_string: &'a str,
    prog_name: &'a str,
    #[serde(rename = "DeviceID", skip_serializing_if = "Option::is_none")]
    device_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    port_number: Option<u64>,
}

impl<'a> Request<'a> {
    fn new(message_type: &'a str) -> Self {
        Self {
            message_type,
            client_version_string: "iphone-mic",
            prog_name: "iphone-mic",
            device_id: None,
            port_number: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DeviceList {
    device_list: Vec<DeviceEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DeviceEntry {
    properties: DeviceProperties,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DeviceProperties {
    #[serde(rename = "DeviceID")]
    device_id: u64,
    #[serde(default)]
    serial_number: String,
    #[serde(default)]
    connection_type: String,
}

pub fn list_devices() -> Result<Vec<Device>> {
    let mut sock = open()?;
    send(&mut sock, 1, &Request::new("ListDevices"))?;
    let reply: DeviceList = plist::from_value(&plist::Value::Dictionary(recv(&mut sock)?))
        .context("parsing usbmuxd device list")?;
    Ok(reply
        .device_list
        .into_iter()
        .map(|d| Device {
            id: d.properties.device_id,
            serial: d.properties.serial_number,
            connection: d.properties.connection_type,
        })
        .collect())
}

/// Opens a tunnel to `port` on the device. On success the returned socket is a
/// raw byte pipe to whatever accepted on the phone. Fails with [`Refused`] if
/// nothing did.
pub fn connect(device: &Device, port: u16) -> Result<UnixStream> {
    let mut sock = open()?;
    let mut req = Request::new("Connect");
    req.device_id = Some(device.id);
    // usbmuxd wants the port in network byte order, stored in a plain integer.
    req.port_number = Some(port.to_be() as u64);
    send(&mut sock, 2, &req)?;
    let reply = recv(&mut sock)?;
    let code = reply
        .get("Number")
        .and_then(plist::Value::as_unsigned_integer)
        .context("usbmuxd Connect reply without a result code")?;
    match code {
        0 => Ok(sock),
        2 => bail!("device {} is gone", device.serial),
        3 => Err(Refused.into()),
        n => bail!("usbmuxd Connect failed with code {n}"),
    }
}
