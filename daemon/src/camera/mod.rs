//! The phone as a webcam. Two threads share a [`Shared`]:
//!
//! - *output* owns the v4l2loopback device. It learns from the driver when an
//!   app starts capturing, and always has something for it: live frames, or a
//!   card saying why there are none.
//! - *link* connects to the phone while an app is capturing, so the phone's
//!   camera is off the rest of the time.

mod card;
mod decode;
mod v4l2;

use crate::link::{not_listening, Link, NotListening, Service, Socket, Sources};
use anyhow::{bail, Context, Result};
use decode::{Decoder, Pushed};
use iphone_mic_protocol::video::{self, Config, FromPhone, Paused, State, ToPhone};
use std::io::{BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Card label of the device made by the NixOS module.
const LABEL: &str = "iPhone Camera";
/// Apps reopen the camera when switching settings; keep the phone's camera on
/// across that instead of restarting it.
const LINGER: Duration = Duration::from_secs(5);
/// A gap this long in the live picture brings the card back.
const STALE: Duration = Duration::from_millis(700);
/// How often the card is repeated: apps give up on a camera without frames.
const CARD_INTERVAL: Duration = Duration::from_millis(200);
/// The same while nobody watches. An app gets the newest picture in the device
/// first, however old: it must not be the end of the last call, and a timestamp
/// far in the past would make some apps' recordings jump.
const IDLE_INTERVAL: Duration = Duration::from_secs(1);
const STARTING: &str = "Starting the iPhone camera…";

pub struct Options {
    /// Device path; found by its label if not given.
    pub device: Option<PathBuf>,
    pub config: Config,
}

struct Remote {
    socket: Socket,
    state: Option<State>,
}

pub struct Shared {
    config: Config,
    /// Whether an app is capturing.
    demand: Mutex<bool>,
    demand_changed: Condvar,
    /// The newest decoded frame, until the output thread takes it.
    frame: Mutex<Option<Vec<u8>>>,
    card: Mutex<(String, Arc<Vec<u8>>)>,
    /// Wakes the output thread out of poll().
    waker: UnixStream,
    remote: Mutex<Option<Remote>>,
    state_changed: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn spawn(sources: Arc<Sources>, options: Options) -> Result<Arc<Shared>> {
    let (waker, wakeups) = UnixStream::pair()?;
    waker.set_nonblocking(true)?;
    wakeups.set_nonblocking(true)?;
    let shared = Arc::new(Shared {
        config: options.config,
        demand: Mutex::new(false),
        demand_changed: Condvar::new(),
        frame: Mutex::new(None),
        card: Mutex::new((STARTING.into(), Arc::new(card::render(STARTING, &options.config)))),
        waker,
        remote: Mutex::new(None),
        state_changed: Condvar::new(),
    });
    let s = shared.clone();
    std::thread::Builder::new()
        .name("camera-output".into())
        .spawn(move || output_loop(options.device, &s, wakeups))?;
    let s = shared.clone();
    std::thread::Builder::new()
        .name("camera-link".into())
        .spawn(move || link_loop(&sources, &s))?;
    Ok(shared)
}

impl Shared {
    fn set_demand(&self, on: bool) {
        let mut demand = lock(&self.demand);
        if *demand != on {
            log::info!("camera: {}", if on { "an app is watching" } else { "no longer in use" });
            *demand = on;
            self.demand_changed.notify_all();
        }
    }

    fn demanded(&self) -> bool {
        *lock(&self.demand)
    }

    fn wait_for_demand(&self) {
        let mut demand = lock(&self.demand);
        while !*demand {
            demand = self.demand_changed.wait(demand).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn show_card(&self, text: &str) {
        if lock(&self.card).0 != text {
            let picture = Arc::new(card::render(text, &self.config));
            *lock(&self.card) = (text.into(), picture);
        }
    }

    fn show_frame(&self, frame: Vec<u8>) {
        *lock(&self.frame) = Some(frame);
        // Full means the output thread already has a wakeup pending.
        let _ = (&self.waker).write(&[0]);
    }

    fn send(&self, message: ToPhone) -> Result<()> {
        let mut remote = lock(&self.remote);
        let Some(remote) = remote.as_mut() else {
            bail!("the camera isn't in use: open it in an app first");
        };
        remote.socket.write_all(&message.encode()).context("sending to the phone")
    }

    /// Sends `messages` and describes the camera as the phone then reports it.
    pub fn control(&self, messages: &[ToPhone]) -> Result<String> {
        let known = lock(&self.remote).as_ref().and_then(|r| r.state);
        for m in messages {
            if let (ToPhone::Lens(lens), Some(s)) = (m, known) {
                if !s.lenses.contains(*lens) {
                    bail!("this phone has no {} lens, only {}", lens.name(), lens_names(&s));
                }
            }
            self.send(*m)?;
        }
        // The phone reports every change. Switching lenses takes it the longest.
        let pending = |r: &mut Option<Remote>| {
            r.as_ref().and_then(|r| r.state).is_some_and(|s| !messages.iter().all(|m| done(m, &s)))
        };
        let remote = self
            .state_changed
            .wait_timeout_while(lock(&self.remote), Duration::from_secs(2), pending)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        Ok(match remote.as_ref() {
            None if self.demanded() => format!("no picture: {}", lock(&self.card).0),
            None => "idle: no app is using the camera".into(),
            Some(Remote { state: None, .. }) => "connecting".into(),
            Some(Remote { state: Some(s), .. }) => describe(s),
        })
    }
}

/// Whether the phone's state shows that it did what `m` asks for.
fn done(m: &ToPhone, s: &State) -> bool {
    match *m {
        ToPhone::Lens(l) => s.lens == l,
        ToPhone::Zoom(z) => s.zoom == z.min(s.max_zoom),
        ToPhone::Torch(on) => s.torch == on || !s.has_torch,
        ToPhone::FocusLock(on) => s.focus_lock == on,
        ToPhone::Configure(_) | ToPhone::Keyframe => true,
    }
}

fn lens_names(s: &State) -> String {
    let names: Vec<_> = s.lenses.iter().map(|l| l.name()).collect();
    names.join(", ")
}

fn describe(s: &State) -> String {
    let on_off = |on| if on { "on" } else { "off" };
    let mut lines = vec![
        format!("lens: {} (of {})", s.lens.name(), lens_names(s)),
        format!("zoom: {:.1} (up to {:.1})", s.zoom as f32 / 100.0, s.max_zoom as f32 / 100.0),
        format!("torch: {}", if s.has_torch { on_off(s.torch) } else { "none on this lens" }),
        format!("focus lock: {}", on_off(s.focus_lock)),
    ];
    if let Some(why) = paused_text(s.paused) {
        lines.push(format!("paused: {}", why.replace('\n', " ")));
    }
    lines.join("\n")
}

fn paused_text(p: Paused) -> Option<&'static str> {
    Some(match p {
        Paused::No => return None,
        Paused::Background => "The camera is paused.\nOpen iPhone Mic on the phone.",
        Paused::InUse => "Another app on the phone\nis using the camera.",
        Paused::TooHot => "The phone is too hot.\nThe camera resumes when it cools down.",
        Paused::NoPermission => {
            "Allow the camera on the phone:\nSettings, Apps, iPhone Mic, Camera."
        }
        Paused::Failed => "The phone's camera failed.\nSee iPhone Mic on the phone.",
    })
}

/// Forever: open the device and serve it; reopen it if it goes away.
fn output_loop(path: Option<PathBuf>, shared: &Shared, mut wakeups: UnixStream) {
    let mut last_error = String::new();
    loop {
        let result = path
            .clone()
            .map_or_else(|| v4l2::find(LABEL), Ok)
            .and_then(|p| v4l2::Device::open(&p, &shared.config))
            .and_then(|dev| {
                last_error.clear();
                serve_device(dev, shared, &mut wakeups)
            });
        shared.set_demand(false);
        if let Err(e) = result {
            let msg = format!("camera: {e:#}");
            if msg != last_error {
                log::warn!("{msg}");
                last_error = msg;
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

fn serve_device(mut dev: v4l2::Device, shared: &Shared, wakeups: &mut UnixStream) -> Result<()> {
    let c = &shared.config;
    log::info!("camera '{}' ready at {}x{}, {} fps", dev.path.display(), c.width, c.height, c.fps);
    if !dev.reports_usage {
        log::warn!("camera: this v4l2loopback can't tell when it's used; the phone's camera stays on");
        shared.set_demand(true);
    }
    // The device only becomes a camera to apps once something was written.
    let card = lock(&shared.card).1.clone();
    dev.write_frame(&card)?;

    let mut last_live: Option<Instant> = None;
    loop {
        let watched = shared.demanded();
        let timeout = if watched { CARD_INTERVAL } else { IDLE_INTERVAL }.as_millis() as i32;
        let mut fds = [
            libc::pollfd {
                fd: std::os::fd::AsFd::as_fd(&dev).as_raw_fd(),
                events: libc::POLLPRI,
                revents: 0,
            },
            libc::pollfd { fd: wakeups.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: `fds` is a valid array of the length given.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e).context("waiting for the camera device");
        }
        if fds[0].revents & (libc::POLLNVAL | libc::POLLHUP) != 0 {
            bail!("{} is gone", dev.path.display());
        }
        if dev.reports_usage {
            if let Some(used) = dev.take_usage() {
                shared.set_demand(used);
            }
        }
        if fds[1].revents != 0 {
            let _ = wakeups.read(&mut [0u8; 64]);
        }
        if let Some(frame) = lock(&shared.frame).take() {
            dev.write_frame(&frame)?;
            last_live = Some(Instant::now());
        } else if last_live.is_none_or(|t| t.elapsed() > STALE) {
            let card = lock(&shared.card).1.clone();
            dev.write_frame(&card)?;
        }
    }
}

/// Forever: while an app is watching, keep a connection to the phone.
fn link_loop(sources: &Sources, shared: &Arc<Shared>) {
    let mut last_error = String::new();
    loop {
        if !shared.demanded() {
            shared.show_card(STARTING);
            shared.wait_for_demand();
        }
        let result = sources.connect(Service::Camera).and_then(|link| {
            last_error.clear();
            stream(link, shared)
        });
        *lock(&shared.remote) = None;
        if let Err(e) = result {
            shared.show_card(if e.is::<NotListening>() {
                "Open iPhone Mic on the phone\nand turn on Camera."
            } else {
                "The iPhone isn't connected."
            });
            let msg = format!("camera: {e:#}");
            if msg != last_error {
                log::info!("{msg}");
                last_error = msg;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// Streams until nobody has been watching for [`LINGER`].
fn stream(link: Link, shared: &Arc<Shared>) -> Result<()> {
    let Link { name, mut socket, .. } = link;
    shared.show_card(STARTING);
    socket.write_all(&video::preamble())?;
    let mut reader = BufReader::with_capacity(256 << 10, socket.try_clone()?);
    // An app that iOS has suspended still gets connections, but can't answer.
    video::expect_preamble(&mut reader).map_err(|e| {
        not_listening(Service::Camera).context(format!("{name}: no greeting ({e})"))
    })?;
    socket.write_all(&ToPhone::Configure(shared.config).encode())?;
    *lock(&shared.remote) = Some(Remote { socket, state: None });
    log::info!("{name}: camera connected");

    let out = shared.clone();
    let mut decoder = Decoder::new(&shared.config, move |f| out.show_frame(f))?;
    let mut unwatched: Option<Instant> = None;
    let mut last_state = None;
    loop {
        match FromPhone::read(&mut reader)
            .with_context(|| format!("{name}: camera connection lost"))?
        {
            Some(FromPhone::Frame(frame)) => {
                if decoder.push(frame)? == Pushed::NeedKeyframe {
                    log::debug!("{name}: decoding fell behind, skipping ahead");
                    shared.send(ToPhone::Keyframe)?;
                }
            }
            Some(FromPhone::State(state)) if last_state != Some(state) => {
                last_state = Some(state);
                match paused_text(state.paused) {
                    Some(text) => {
                        log::info!("{name}: {}", text.replace('\n', " "));
                        shared.show_card(text);
                    }
                    None => shared.show_card(STARTING),
                }
                if let Some(remote) = lock(&shared.remote).as_mut() {
                    remote.state = Some(state);
                }
                shared.state_changed.notify_all();
            }
            _ => {}
        }
        if shared.demanded() {
            unwatched = None;
        } else if unwatched.get_or_insert_with(Instant::now).elapsed() > LINGER {
            log::info!("{name}: camera off");
            return Ok(());
        }
    }
}
