//! Stands in for the iPhone app: serves the iphone-mic protocol on TCP with a
//! test tone, from a deliberately wrong clock, so the daemon's drift handling
//! gets exercised. Run the daemon with `--tcp 127.0.0.1:50505`.

use clap::Parser;
use iphone_mic_protocol::{StreamHeader, DEFAULT_PORT, MDNS_SERVICE_TYPE};
use std::io::Write;
use std::net::TcpListener;
use std::time::{Duration, Instant};

#[derive(Parser)]
struct Args {
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// Rate announced in the header.
    #[arg(long, default_value_t = 48_000)]
    rate: u32,
    /// Real clock error in ppm (the phone's crystal is never exactly right).
    #[arg(long, default_value_t = 300.0)]
    drift_ppm: f64,
    #[arg(long, default_value_t = 440.0)]
    freq: f64,
    /// Samples per packet (the iOS app sends one per hardware IO cycle).
    #[arg(long, default_value_t = 256)]
    chunk: usize,
    /// Listen on all interfaces and advertise over mDNS under this name, like
    /// the app does with "Allow Wi-Fi" on.
    #[arg(long)]
    mdns: Option<String>,
}

fn main() -> std::io::Result<()> {
    let args = Args::parse();
    let host = if args.mdns.is_some() { "0.0.0.0" } else { "127.0.0.1" };
    let listener = TcpListener::bind((host, args.port))?;
    eprintln!("fake phone on {host}:{}", args.port);
    let _mdns = args.mdns.as_deref().map(|name| advertise(name, args.port));
    for conn in listener.incoming() {
        let mut conn = conn?;
        conn.set_nodelay(true)?;
        eprintln!("client connected");
        let header = StreamHeader { sample_rate: args.rate, channels: 1 };
        if conn.write_all(&header.encode()).is_err() {
            continue;
        }
        let real_rate = args.rate as f64 * (1.0 + args.drift_ppm * 1e-6);
        let start = Instant::now();
        let mut sent = 0u64;
        let mut packet = Vec::with_capacity(args.chunk * 2);
        loop {
            packet.clear();
            for i in 0..args.chunk as u64 {
                let t = (sent + i) as f64 / args.rate as f64;
                let v = (0.3 * (2.0 * std::f64::consts::PI * args.freq * t).sin() * 32767.0) as i16;
                packet.extend_from_slice(&v.to_le_bytes());
            }
            if conn.write_all(&packet).is_err() {
                eprintln!("client gone");
                break;
            }
            sent += args.chunk as u64;
            let due = start + Duration::from_secs_f64(sent as f64 / real_rate);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
    }
    Ok(())
}

fn advertise(name: &str, port: u16) -> mdns_sd::ServiceDaemon {
    let daemon = mdns_sd::ServiceDaemon::new().expect("mdns daemon");
    let info = mdns_sd::ServiceInfo::new(
        &format!("{MDNS_SERVICE_TYPE}.local."),
        name,
        "fake-phone.local.",
        "",
        port,
        None,
    )
    .expect("service info")
    .enable_addr_auto();
    daemon.register(info).expect("mdns register");
    eprintln!("advertising '{name}' as {MDNS_SERVICE_TYPE}");
    daemon
}
