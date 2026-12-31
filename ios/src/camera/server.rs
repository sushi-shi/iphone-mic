//! The camera's own port. It is open only while the Camera switch is on, and
//! like the microphone's, reachable from the LAN only with Wi-Fi allowed. One
//! computer at a time.

use super::hub::{Hub, News};
use super::Command;
use iphone_mic_protocol::video::{self, FromPhone, ToPhone, HEARTBEAT_MS, VIDEO_PORT};
use std::io::{self, BufReader, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Reach {
    Closed = 0,
    Usb = 1,
    Lan = 2,
}

/// Who may connect, set by the UI and followed by the server.
#[derive(Default)]
pub struct Door(AtomicU8);

impl Door {
    pub fn set(&self, reach: Reach) {
        self.0.store(reach as u8, Ordering::Relaxed);
    }

    fn get(&self) -> Reach {
        match self.0.load(Ordering::Relaxed) {
            1 => Reach::Usb,
            2 => Reach::Lan,
            _ => Reach::Closed,
        }
    }
}

pub fn spawn(hub: Arc<Hub>, door: Arc<Door>, commands: Sender<Command>) {
    std::thread::Builder::new()
        .name("camera-server".into())
        .spawn(move || loop {
            let reach = door.get();
            if reach != Reach::Closed {
                if let Err(e) = listen(reach, &hub, &door, &commands) {
                    hub.set_error(Some(format!("port {VIDEO_PORT}: {e}")));
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        })
        .expect("spawn camera server thread");
}

/// Accepts computers until the door setting changes.
fn listen(reach: Reach, hub: &Arc<Hub>, door: &Door, commands: &Sender<Command>) -> io::Result<()> {
    let host = if reach == Reach::Lan { Ipv4Addr::UNSPECIFIED } else { Ipv4Addr::LOCALHOST };
    let listener = TcpListener::bind((host, VIDEO_PORT))?;
    listener.set_nonblocking(true)?;
    hub.set_error(None);
    while door.get() == reach {
        match listener.accept() {
            Ok((stream, _)) => {
                // Errors here only mean that this computer is gone.
                let _ = serve(stream, hub, || door.get() == reach, commands);
                let _ = commands.send(Command::Configure(None));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            // iOS takes sockets away from suspended apps: bind a new one.
            Err(_) => return Ok(()),
        }
    }
    Ok(())
}

fn serve(
    mut stream: TcpStream,
    hub: &Arc<Hub>,
    allowed: impl Fn() -> bool,
    commands: &Sender<Command>,
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    limit_send_buffer(&stream);
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(&video::preamble())?;
    video::expect_preamble(&mut stream)?;
    stream.set_read_timeout(None)?;

    let gone = Arc::new(AtomicBool::new(false));
    let reader = {
        let (stream, commands, gone) = (stream.try_clone()?, commands.clone(), gone.clone());
        let hub = hub.clone();
        std::thread::Builder::new().name("camera-control".into()).spawn(move || {
            let mut stream = BufReader::new(stream);
            while let Ok(message) = ToPhone::read(&mut stream) {
                match message {
                    Some(ToPhone::Keyframe) => hub.want_keyframe(),
                    Some(m) => {
                        let _ = commands.send(m.into());
                    }
                    None => {}
                }
            }
            gone.store(true, Ordering::Relaxed);
        })?
    };

    let result = send(&mut stream, hub, || allowed() && !gone.load(Ordering::Relaxed));
    let _ = stream.shutdown(Shutdown::Both); // ends the reader
    let _ = reader.join();
    result
}

fn send(stream: &mut TcpStream, hub: &Hub, go_on: impl Fn() -> bool) -> io::Result<()> {
    FromPhone::State(hub.state()).write(stream)?;
    // Half the promised interval, so the computer never doubts the link.
    let heartbeat = Duration::from_millis(HEARTBEAT_MS / 2);
    while go_on() {
        match hub.next(heartbeat) {
            News::State(state) | News::Quiet(state) => FromPhone::State(state).write(stream)?,
            News::Frame(frame) => {
                let result = FromPhone::Frame(frame).write(stream);
                hub.sent();
                result?;
            }
        }
    }
    Ok(())
}

/// Pictures waiting inside the kernel are latency nobody can take back.
fn limit_send_buffer(stream: &TcpStream) {
    let size: libc::c_int = 256 << 10;
    // SAFETY: a valid socket and an option value of the size given.
    unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            &size as *const libc::c_int as *const libc::c_void,
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}
