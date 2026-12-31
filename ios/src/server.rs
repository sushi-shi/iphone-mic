//! Serves the captured audio to one client at a time. usbmuxd delivers USB
//! connections as ordinary TCP connections on the phone's loopback, so by
//! default only loopback is bound: nothing on the LAN can listen in. With
//! Wi-Fi allowed, the server binds every interface instead.

use iphone_mic_protocol::{StreamHeader, DEFAULT_PORT};
use rtrb::Consumer;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A fresh sample queue from a (re)started engine, with its rate.
pub struct Feed {
    pub rx: Consumer<i16>,
    pub sample_rate: u32,
}

pub enum Control {
    Feed(Feed),
    /// The microphone isn't streamed any more: refuse connections, so that the
    /// daemon can look for it on another phone.
    Stop,
    /// Allow connections from the LAN (true) or only through USB (false).
    Wifi(bool),
}

#[derive(Default)]
pub struct Status {
    pub client: Mutex<Option<String>>,
    pub listening: AtomicBool,
    pub error: Mutex<Option<String>>,
}

fn bind(wifi: bool, status: &Status) -> Option<TcpListener> {
    let host = if wifi { Ipv4Addr::UNSPECIFIED } else { Ipv4Addr::LOCALHOST };
    match TcpListener::bind((host, DEFAULT_PORT)).and_then(|l| {
        l.set_nonblocking(true)?;
        Ok(l)
    }) {
        Ok(l) => {
            *status.error.lock().unwrap() = None;
            status.listening.store(true, Ordering::Relaxed);
            Some(l)
        }
        Err(e) => {
            *status.error.lock().unwrap() = Some(format!("port {DEFAULT_PORT}: {e}"));
            status.listening.store(false, Ordering::Relaxed);
            None
        }
    }
}

pub fn spawn(control: Receiver<Control>, wifi: bool, status: Arc<Status>) {
    std::thread::Builder::new()
        .name("server".into())
        .spawn(move || {
            // Bound only while there is something to stream.
            let mut listener: Option<TcpListener> = None;
            let mut wifi = wifi;
            let mut feed: Option<Feed> = None;
            let mut client: Option<TcpStream> = None;
            let mut buf = Vec::with_capacity(8192);
            loop {
                loop {
                    match control.try_recv() {
                        // A new feed means the engine restarted, possibly at another
                        // rate: drop the client so it reconnects and reads a new header.
                        Ok(Control::Feed(f)) => {
                            feed = Some(f);
                            client = None;
                            if listener.is_none() {
                                listener = bind(wifi, &status);
                            }
                        }
                        // Rebinding also drops a Wi-Fi client when Wi-Fi gets disallowed.
                        Ok(Control::Wifi(on)) => {
                            wifi = on;
                            client = None;
                            drop(listener.take()); // release the port before rebinding
                            if feed.is_some() {
                                listener = bind(wifi, &status);
                            }
                        }
                        Ok(Control::Stop) => {
                            feed = None;
                            client = None;
                            listener = None;
                            status.listening.store(false, Ordering::Relaxed);
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return,
                    }
                }
                if client.is_none() {
                    if let Some(Ok((mut s, peer))) = listener.as_ref().map(TcpListener::accept) {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_nodelay(true);
                        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                        let rate = feed.as_ref().map_or(0, |f| f.sample_rate);
                        let header = StreamHeader { sample_rate: rate, channels: 1 };
                        // Only accept while audio is actually running.
                        if rate != 0 && s.write_all(&header.encode()).is_ok() {
                            // Start from "now", not from whatever queued up.
                            if let Some(f) = feed.as_mut() {
                                let n = f.rx.slots();
                                if let Ok(c) = f.rx.read_chunk(n) {
                                    c.commit_all();
                                }
                            }
                            let via = if peer.ip().is_loopback() {
                                "the computer (USB)".to_owned()
                            } else {
                                format!("{} (Wi-Fi)", peer.ip())
                            };
                            *status.client.lock().unwrap() = Some(via);
                            client = Some(s);
                        }
                    }
                }
                buf.clear();
                if let Some(f) = feed.as_mut() {
                    let n = f.rx.slots();
                    if let Ok(chunk) = f.rx.read_chunk(n) {
                        let (a, b) = chunk.as_slices();
                        for s in a.iter().chain(b) {
                            buf.extend_from_slice(&s.to_le_bytes());
                        }
                        // Without a client this simply discards, keeping the queue fresh.
                        chunk.commit_all();
                    }
                }
                if let Some(s) = client.as_mut() {
                    if !buf.is_empty() && s.write_all(&buf).is_err() {
                        client = None;
                    }
                }
                if client.is_none() {
                    *status.client.lock().unwrap() = None;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })
        .expect("spawn server thread");
}

/// The phone's Wi-Fi IPv4 address (interface en0), for display.
pub fn wifi_address() -> Option<Ipv4Addr> {
    let mut found = None;
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return None;
        }
        let mut cur = list;
        while !cur.is_null() {
            let ifa = &*cur;
            let addr = ifa.ifa_addr;
            if !addr.is_null()
                && (*addr).sa_family as i32 == libc::AF_INET
                && std::ffi::CStr::from_ptr(ifa.ifa_name).to_bytes() == b"en0"
            {
                let sin = &*(addr as *const libc::sockaddr_in);
                found = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
                break;
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    found
}
