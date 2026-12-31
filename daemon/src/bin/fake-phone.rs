//! Stands in for the iPhone app: serves the iphone-mic protocol on TCP with a
//! test tone, from a deliberately wrong clock, so the daemon's drift handling
//! gets exercised. Run the daemon with `--tcp 127.0.0.1:50505`. With
//! `--camera` it is also a camera: a test pattern per lens.

use clap::Parser;
use gstreamer as gst;
use gstreamer::prelude::*;
use iphone_mic_protocol::video::{
    self, Config, Frame, FromPhone, Lens, Lenses, Paused, State, ToPhone, VIDEO_PORT,
};
use iphone_mic_protocol::{StreamHeader, DEFAULT_PORT, MDNS_SERVICE_TYPE};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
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
    /// Also serve a camera, like the app does with its Camera switch on.
    #[arg(long)]
    camera: bool,
    #[arg(long, default_value_t = VIDEO_PORT)]
    camera_port: u16,
    /// Act as if the app were in the background: connected, but no picture.
    #[arg(long)]
    camera_paused: bool,
}

fn main() -> std::io::Result<()> {
    let args = Args::parse();
    let host = if args.mdns.is_some() { "0.0.0.0" } else { "127.0.0.1" };
    let listener = TcpListener::bind((host, args.port))?;
    eprintln!("fake phone on {host}:{}", args.port);
    let _mdns = args.mdns.as_deref().map(|name| advertise(name, args.port));
    if args.camera {
        let listener = TcpListener::bind((host, args.camera_port))?;
        let paused = if args.camera_paused { Paused::Background } else { Paused::No };
        eprintln!("fake camera on {host}:{}", args.camera_port);
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                eprintln!("camera client connected");
                if let Err(e) = serve_camera(conn, paused) {
                    eprintln!("camera client gone: {e}");
                }
            }
        });
    }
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

fn serve_camera(mut conn: TcpStream, paused: Paused) -> std::io::Result<()> {
    conn.set_nodelay(true)?;
    video::expect_preamble(&mut conn)?;
    conn.write_all(&video::preamble())?;
    let out = Arc::new(Mutex::new(conn.try_clone()?));
    let mut lenses = Lenses::default();
    for l in [Lens::Front, Lens::Wide, Lens::UltraWide] {
        lenses.insert(l);
    }
    let state = Arc::new(Mutex::new(State {
        lens: Lens::Wide,
        lenses,
        zoom: 100,
        max_zoom: 500,
        torch: false,
        has_torch: true,
        focus_lock: false,
        paused,
    }));
    let (heartbeat, beat_out) = (state.clone(), out.clone());
    std::thread::spawn(move || loop {
        let message = FromPhone::State(*heartbeat.lock().unwrap());
        if message.write(&mut *beat_out.lock().unwrap()).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(video::HEARTBEAT_MS));
    });
    let mut camera = None;
    loop {
        let Some(message) = ToPhone::read(&mut conn)? else { continue };
        eprintln!("camera: {message:?}");
        let mut s = *state.lock().unwrap();
        match message {
            ToPhone::Configure(c) if paused == Paused::No => {
                camera = Some(TestCamera::start(&c, s.lens, out.clone()));
            }
            ToPhone::Configure(_) | ToPhone::Keyframe => {}
            ToPhone::Lens(l) => s.lens = l,
            ToPhone::Zoom(z) => s.zoom = z.min(s.max_zoom),
            ToPhone::Torch(on) => s.torch = on,
            ToPhone::FocusLock(on) => s.focus_lock = on,
        }
        if let Some(camera) = &camera {
            camera.show(s.lens);
        }
        *state.lock().unwrap() = s;
        FromPhone::State(s).write(&mut *out.lock().unwrap())?;
    }
}

struct TestCamera {
    pipeline: gst::Pipeline,
    config: Config,
}

impl TestCamera {
    fn start(c: &Config, lens: Lens, out: Arc<Mutex<TcpStream>>) -> TestCamera {
        gst::init().expect("GStreamer");
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc name=lens is-live=true \
             ! capsfilter name=size \
             ! x264enc tune=zerolatency speed-preset=veryfast bitrate={} key-int-max={} \
             ! video/x-h264,stream-format=byte-stream,alignment=au \
             ! appsink name=out sync=false",
            c.kbps,
            c.fps as u32 * 2
        ))
        .expect("test camera (needs the x264enc GStreamer plugin)")
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink = pipeline.by_name("out").unwrap().downcast::<gstreamer_app::AppSink>().unwrap();
        sink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let frame = FromPhone::Frame(Frame {
                        keyframe: !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT),
                        pts_us: buffer.pts().map_or(0, |t| t.useconds()),
                        data: buffer.map_readable().map_err(|_| gst::FlowError::Error)?.to_vec(),
                    });
                    match frame.write(&mut *out.lock().unwrap()) {
                        Ok(()) => Ok(gst::FlowSuccess::Ok),
                        Err(_) => Err(gst::FlowError::Eos),
                    }
                })
                .build(),
        );
        let camera = TestCamera { pipeline, config: *c };
        camera.show(lens);
        camera.pipeline.set_state(gst::State::Playing).expect("starting the test camera");
        camera
    }

    /// A picture per lens that is easy to tell apart after decoding. The front
    /// camera's is upright, as from a phone held that way.
    fn show(&self, lens: Lens) {
        let pattern = match lens {
            Lens::Front => "red",
            Lens::Wide => "smpte",
            Lens::UltraWide => "green",
            Lens::Tele => "blue",
        };
        let Config { width, height, fps, .. } = self.config;
        let (width, height) = if lens == Lens::Front { (height, width) } else { (width, height) };
        let caps: gst::Caps = format!(
            "video/x-raw,format=I420,width={width},height={height},framerate={fps}/1,colorimetry=bt709"
        )
        .parse()
        .unwrap();
        self.pipeline.by_name("size").unwrap().set_property("caps", caps);
        self.pipeline.by_name("lens").unwrap().set_property_from_str("pattern", pattern);
    }
}

impl Drop for TestCamera {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
