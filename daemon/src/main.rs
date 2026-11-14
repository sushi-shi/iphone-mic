//! Linux side of iphone-mic: finds the phone (over USB via usbmuxd, on Wi-Fi
//! via mDNS, or at an explicit TCP address), receives its PCM stream, and
//! exposes it as a PipeWire microphone.

mod discovery;
mod jitter;
mod output;
mod usbmux;

use anyhow::{bail, Context, Result};
use clap::Parser;
use iphone_mic_protocol::{StreamHeader, BYTES_PER_SAMPLE, DEFAULT_PORT, HEADER_LEN};
use std::io::Read;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The phone sends continuously, so this much silence means the link is dead
/// (e.g. the phone walked out of Wi-Fi range without closing the socket).
const READ_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Parser)]
#[command(version, about)]
struct Args {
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
}

struct Sources {
    tcp: Option<String>,
    discovery: Option<discovery::Discovery>,
    port: u16,
    serial: Option<String>,
    usb_latency_ms: u32,
    wifi_latency_ms: u32,
}

struct Link {
    name: String,
    stream: Box<dyn Read + Send>,
    latency_ms: u32,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();

    let (sessions_tx, sessions_rx) = std::sync::mpsc::channel();
    let stats = Arc::new(jitter::Stats::default());
    let resampler = jitter::Resampler::new(sessions_rx, output::RATE, stats.clone());

    let sources = Sources {
        discovery: if args.wifi { Some(discovery::Discovery::start()?) } else { None },
        tcp: args.tcp,
        port: args.port,
        serial: args.serial,
        usb_latency_ms: args.latency_ms,
        wifi_latency_ms: args.wifi_latency_ms,
    };
    std::thread::Builder::new()
        .name("network".into())
        .spawn(move || network_loop(sources, sessions_tx, stats))?;

    output::run(
        &output::Config { node_name: args.node_name, description: args.description },
        resampler,
    )
}

/// Forever: find the phone, stream from it until the connection drops, retry.
fn network_loop(sources: Sources, sessions: Sender<jitter::Session>, stats: Arc<jitter::Stats>) {
    let mut last_error = String::new();
    loop {
        let result = connect(&sources).and_then(|link| receive(link, &sessions, &stats));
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

fn tcp_link(name: String, addr: SocketAddr, latency_ms: u32) -> Result<Link> {
    let s = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .with_context(|| format!("connecting to {name} at {addr}"))?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(READ_TIMEOUT))?;
    Ok(Link { name, stream: Box::new(s), latency_ms })
}

/// Explicit address first, then USB, then Wi-Fi.
fn connect(src: &Sources) -> Result<Link> {
    if let Some(addr) = &src.tcp {
        let resolved = addr
            .to_socket_addrs()
            .with_context(|| format!("resolving {addr}"))?
            .next()
            .with_context(|| format!("{addr} has no address"))?;
        return tcp_link(addr.clone(), resolved, src.wifi_latency_ms);
    }

    let usb = usbmux::list_devices().and_then(|devices| {
        let device = devices
            .iter()
            .filter(|d| d.connection == "USB")
            .find(|d| src.serial.as_deref().is_none_or(|s| d.serial == s))
            .context("no iPhone on USB")?;
        let s = usbmux::connect(device, src.port)?;
        s.set_read_timeout(Some(READ_TIMEOUT))?;
        Ok(Link {
            name: format!("iPhone {} (USB)", device.serial),
            stream: Box::new(s),
            latency_ms: src.usb_latency_ms,
        })
    });
    let usb_error = match usb {
        Ok(link) => return Ok(link),
        Err(e) => e,
    };

    let Some(discovery) = &src.discovery else {
        return Err(usb_error.context("waiting for an iPhone on USB"));
    };
    for (name, addr) in discovery.phones() {
        match tcp_link(format!("{name} (Wi-Fi)"), addr, src.wifi_latency_ms) {
            Ok(link) => return Ok(link),
            Err(e) => log::debug!("{e:#}"),
        }
    }
    bail!("waiting for an iPhone on USB ({usb_error:#}) or Wi-Fi (none found)")
}

fn receive(link: Link, sessions: &Sender<jitter::Session>, stats: &jitter::Stats) -> Result<()> {
    let Link { name, mut stream, latency_ms } = link;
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
