//! Linux side of iphone-mic: finds the phone (over USB via usbmuxd, on Wi-Fi
//! via mDNS, or at an explicit TCP address), receives its PCM stream, and
//! exposes it as a PipeWire microphone. With `--camera` it does the same for
//! the phone's camera, as a V4L2 webcam.

mod camera;
mod control;
mod discovery;
mod jitter;
mod link;
mod output;
mod usbmux;

use anyhow::{Context, Result};
use clap::Parser;
use iphone_mic_protocol::video::{Config, VIDEO_PORT};
use iphone_mic_protocol::{StreamHeader, BYTES_PER_SAMPLE, DEFAULT_PORT, HEADER_LEN};
use link::{Link, Service, Sources};
use std::io::Read;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(version, about)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// Connect to this host:port instead of discovering the phone (or to `fake-phone`).
    #[arg(long)]
    tcp: Option<String>,
    /// Also look for the phone on Wi-Fi (its "Allow Wi-Fi" switch must be on).
    /// USB is still preferred whenever the phone is plugged in.
    #[arg(long)]
    wifi: bool,
    /// Port the phone app listens on.
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// Only use the phone with this serial (UDID), when several are attached over USB.
    #[arg(long)]
    serial: Option<String>,
    /// Audio buffered against jitter on USB. Lower = less latency, more dropouts.
    #[arg(long, default_value_t = 40)]
    latency_ms: u32,
    /// Same, for Wi-Fi and --tcp, where delivery is much burstier.
    #[arg(long, default_value_t = 120)]
    wifi_latency_ms: u32,
    #[arg(long, default_value = "iphone_mic")]
    node_name: String,
    #[arg(long, default_value = "iPhone Mic")]
    description: String,
    /// Also offer the phone's camera as a webcam, through a v4l2loopback device.
    #[arg(long)]
    camera: bool,
    /// The v4l2loopback device to use, if not the one labelled "iPhone Camera".
    #[arg(long, requires = "camera")]
    camera_device: Option<PathBuf>,
    /// Size of the webcam's picture.
    #[arg(long, default_value = "1280x720", value_parser = parse_size)]
    camera_size: (u16, u16),
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u8).range(1..=60))]
    camera_fps: u8,
    /// H.264 bitrate from the phone in kbit/s; picked from size and rate if not given.
    #[arg(long)]
    camera_kbps: Option<u32>,
    /// Port the phone app's camera listens on.
    #[arg(long, default_value_t = VIDEO_PORT)]
    camera_port: u16,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Show or change the camera's lens, zoom, torch and focus while it's in use.
    Camera(control::CameraArgs),
}

fn parse_size(s: &str) -> Result<(u16, u16), String> {
    s.split_once('x')
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .ok_or_else(|| "expected WIDTHxHEIGHT, like 1280x720".into())
}

/// 0.2 bits per pixel: 5.5 Mbit/s at 720p30, 12 Mbit/s at 1080p30. A cable
/// carries far more, so this favours quality over what a web call would use.
fn default_kbps((width, height): (u16, u16), fps: u8) -> u32 {
    (width as u32 * height as u32 / 1000 * fps as u32 / 5).max(500)
}

/// Audio cushion per kind of link.
#[derive(Clone, Copy)]
struct Latency {
    usb_ms: u32,
    network_ms: u32,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();
    if let Some(Command::Camera(camera)) = &args.command {
        return control::run_client(camera);
    }

    let (sessions_tx, sessions_rx) = std::sync::mpsc::channel();
    let stats = Arc::new(jitter::Stats::default());
    let resampler = jitter::Resampler::new(sessions_rx, output::RATE, stats.clone());

    let latency = Latency { usb_ms: args.latency_ms, network_ms: args.wifi_latency_ms };
    let sources = Arc::new(Sources {
        discovery: if args.wifi { Some(discovery::Discovery::start()?) } else { None },
        tcp: args.tcp,
        port: args.port,
        camera_port: args.camera_port,
        serial: args.serial,
    });
    if args.camera {
        let (width, height) = args.camera_size;
        let kbps =
            args.camera_kbps.unwrap_or_else(|| default_kbps(args.camera_size, args.camera_fps));
        let config = Config { width, height, fps: args.camera_fps, kbps };
        anyhow::ensure!(config.is_sane(), "unusable camera format {config:?}");
        let options = camera::Options { device: args.camera_device, config };
        // The microphone is worth having even if the camera can't start.
        if let Err(e) = camera::spawn(sources.clone(), options).and_then(control::serve) {
            log::error!("camera: {e:#}");
        }
    }
    std::thread::Builder::new()
        .name("network".into())
        .spawn(move || network_loop(&sources, latency, sessions_tx, stats))?;

    output::run(
        &output::Config { node_name: args.node_name, description: args.description },
        resampler,
    )
}

/// Forever: find the phone, stream from it until the connection drops, retry.
fn network_loop(
    sources: &Sources,
    latency: Latency,
    sessions: Sender<jitter::Session>,
    stats: Arc<jitter::Stats>,
) {
    let mut last_error = String::new();
    loop {
        let result = sources.connect(Service::Mic).and_then(|link| {
            let ms = if link.usb { latency.usb_ms } else { latency.network_ms };
            receive(link, ms, &sessions, &stats)
        });
        match result {
            Ok(()) => last_error.clear(),
            Err(e) => {
                // Waiting for the phone is the normal idle state; don't spam.
                let msg = format!("{e:#}");
                if msg != last_error {
                    log::info!("{msg}");
                    last_error = msg;
                }
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn receive(
    link: Link,
    latency_ms: u32,
    sessions: &Sender<jitter::Session>,
    stats: &jitter::Stats,
) -> Result<()> {
    let Link { name, socket: mut stream, .. } = link;
    let name = name.as_str();
    let mut header = [0u8; HEADER_LEN];
    stream.read_exact(&mut header).context("reading stream header")?;
    let header = StreamHeader::decode(&header)?;
    log::info!("{name}: streaming {} Hz, {} ch", header.sample_rate, header.channels);

    // Two seconds of room; the resampler resyncs if a stalled source lets it fill.
    let (mut tx, rx) = rtrb::RingBuffer::new(header.sample_rate as usize * 2);
    sessions
        .send(jitter::Session { rx, in_rate: header.sample_rate, target_ms: latency_ms })
        .map_err(|_| anyhow::anyhow!("audio output has stopped"))?;

    let channels = header.channels as usize;
    let frame_bytes = BYTES_PER_SAMPLE * channels;
    let mut buf = vec![0u8; 4096 * frame_bytes];
    let mut pending = 0; // bytes of a partial frame carried over between reads
    let mut dropped = 0usize;
    let mut last_report = Instant::now();
    loop {
        if last_report.elapsed() >= Duration::from_secs(1) {
            last_report = Instant::now();
            report_glitches(name, stats, header.sample_rate);
        }
        let n = stream
            .read(&mut buf[pending..])
            .with_context(|| format!("{name}: connection lost"))?;
        if n == 0 {
            log::info!("{name}: disconnected");
            return Ok(());
        }
        let total = pending + n;
        let whole = total - total % frame_bytes;
        for frame in buf[..whole].chunks_exact(frame_bytes) {
            let sum: f32 = frame
                .as_chunks::<BYTES_PER_SAMPLE>()
                .0
                .iter()
                .map(|s| i16::from_le_bytes(*s) as f32 / 32768.0)
                .sum();
            // A full ring means nobody is recording right now; newest audio wins
            // once someone is, via the resampler's resync.
            if tx.push(sum / channels as f32).is_err() {
                dropped += 1;
            }
        }
        buf.copy_within(whole..total, 0);
        pending = total - whole;
        if dropped >= header.sample_rate as usize * 60 {
            log::debug!("{name}: source idle, discarded {dropped} samples");
            dropped = 0;
        }
    }
}

/// Logs what the realtime side ran into since the last call, if anything.
fn report_glitches(name: &str, stats: &jitter::Stats, rate: u32) {
    let (underruns, resyncs, skipped) = stats.take();
    if underruns > 0 {
        log::warn!("{name}: {underruns} underrun(s): audio arrived late, gaps of silence");
    }
    if resyncs > 0 {
        let ms = skipped * 1000 / rate.max(1) as u64;
        log::warn!("{name}: {resyncs} resync(s): skipped {ms} ms of backlog (a jump in the audio)");
    }
}
