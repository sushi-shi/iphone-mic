//! Bridges the network (phone clock) to PipeWire (PC clock).
//!
//! The network thread pushes mono f32 samples into an SPSC ring. The realtime
//! PipeWire callback pulls from it through a cubic resampler whose ratio is
//! nudged by a proportional controller on the ring's fill level. That absorbs
//! clock drift between the two devices (and converts 44.1k to 48k, if needed)
//! without the clicks you'd get from dropping or duplicating samples.
//!
//! Nothing in [`Resampler::fill`] allocates or locks.

use rtrb::Consumer;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

/// Glitch counters, bumped on the realtime thread and read (and reset) by
/// whoever logs them; atomics because the realtime side must not lock.
#[derive(Default)]
pub struct Stats {
    /// Ran dry while playing: the rest of that quantum went silent.
    pub underruns: AtomicU64,
    /// Backlog grew past [`RESYNC_FACTOR`] targets and was thrown away: an
    /// audible jump. Expected once when recording starts after an idle spell.
    pub resyncs: AtomicU64,
    /// Input samples discarded by those resyncs.
    pub skipped: AtomicU64,
}

impl Stats {
    /// (underruns, resyncs, skipped samples) since the previous call.
    pub fn take(&self) -> (u64, u64, u64) {
        (
            self.underruns.swap(0, Ordering::Relaxed),
            self.resyncs.swap(0, Ordering::Relaxed),
            self.skipped.swap(0, Ordering::Relaxed),
        )
    }
}

/// A new phone connection: a fresh ring, the sample rate it carries, and how
/// much cushion to keep (Wi-Fi needs more than USB).
pub struct Session {
    pub rx: Consumer<f32>,
    pub in_rate: u32,
    pub target_ms: u32,
}

/// Largest correction applied to the nominal ratio (±0.5%, ~9 cents).
const MAX_CORRECTION: f64 = 0.005;
/// Correction per unit of relative fill error.
const GAIN: f64 = 0.01;
/// Fill-level smoothing per callback (~1-2 s time constant at typical quanta).
const FILL_SMOOTHING: f64 = 0.02;
/// Above this many targets' worth of backlog, jump straight back to the target
/// (e.g. the source was suspended while nobody was recording).
const RESYNC_FACTOR: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Prebuffering,
    Running,
}

pub struct Resampler {
    sessions: Receiver<Session>,
    session: Option<Session>,
    out_rate: u32,
    target: usize,
    nominal_step: f64,
    state: State,
    /// Last four input samples; output is interpolated between hist[1] and hist[2].
    hist: [f32; 4],
    frac: f64,
    fill_avg: f64,
    stats: Arc<Stats>,
}

impl Resampler {
    pub fn new(sessions: Receiver<Session>, out_rate: u32, stats: Arc<Stats>) -> Self {
        Self {
            sessions,
            session: None,
            out_rate,
            target: 0,
            nominal_step: 1.0,
            state: State::Idle,
            hist: [0.0; 4],
            frac: 0.0,
            fill_avg: 0.0,
            stats,
        }
    }

    #[cfg(test)]
    pub fn state(&self) -> State {
        self.state
    }

    fn start(&mut self, s: Session) {
        self.nominal_step = s.in_rate as f64 / self.out_rate as f64;
        self.target = (s.in_rate as usize * s.target_ms as usize / 1000).max(1);
        self.session = Some(s);
        self.state = State::Prebuffering;
        self.hist = [0.0; 4];
        self.frac = 0.0;
    }

    /// Fills `out` with mono samples at the output rate, silence when starved.
    pub fn fill(&mut self, out: &mut [f32]) {
        // Only the newest pending connection matters.
        while let Ok(s) = self.sessions.try_recv() {
            self.start(s);
        }
        let Some(session) = self.session.as_mut() else {
            out.fill(0.0);
            return;
        };
        let rx = &mut session.rx;
        let fill = rx.slots();

        if self.state == State::Prebuffering {
            if fill < self.target {
                out.fill(0.0);
                if rx.is_abandoned() {
                    self.session = None;
                    self.state = State::Idle;
                }
                return;
            }
            self.state = State::Running;
            self.fill_avg = fill as f64;
        }

        if fill > self.target * RESYNC_FACTOR {
            skip(rx, fill - self.target);
            self.fill_avg = self.target as f64;
            self.stats.resyncs.fetch_add(1, Ordering::Relaxed);
            self.stats.skipped.fetch_add((fill - self.target) as u64, Ordering::Relaxed);
        }

        let fill = rx.slots() as f64;
        self.fill_avg += (fill - self.fill_avg) * FILL_SMOOTHING;
        let err = (self.fill_avg - self.target as f64) / self.target as f64;
        // More backlog than wanted means read faster.
        let step = self.nominal_step * (1.0 + (err * GAIN).clamp(-MAX_CORRECTION, MAX_CORRECTION));

        for (i, o) in out.iter_mut().enumerate() {
            *o = catmull_rom(&self.hist, self.frac as f32);
            self.frac += step;
            while self.frac >= 1.0 {
                self.frac -= 1.0;
                match rx.pop() {
                    Ok(x) => self.hist = [self.hist[1], self.hist[2], self.hist[3], x],
                    Err(_) => {
                        // Underrun: go quiet and rebuild the cushion.
                        out[i + 1..].fill(0.0);
                        self.stats.underruns.fetch_add(1, Ordering::Relaxed);
                        self.state = State::Prebuffering;
                        self.frac = 0.0;
                        return;
                    }
                }
            }
        }
    }
}

fn skip(rx: &mut Consumer<f32>, n: usize) {
    if let Ok(chunk) = rx.read_chunk(n.min(rx.slots())) {
        chunk.commit_all();
    }
}

fn catmull_rom(p: &[f32; 4], t: f32) -> f32 {
    let (p0, p1, p2, p3) = (p[0], p[1], p[2], p[3]);
    p1 + 0.5
        * t
        * (p2 - p0 + t * (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3 + t * (3.0 * (p1 - p2) + p3 - p0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtrb::RingBuffer;
    use std::sync::mpsc;

    fn setup(in_rate: u32, cap: usize) -> (Resampler, rtrb::Producer<f32>) {
        let (tx, rx) = mpsc::channel();
        let (prod, cons) = RingBuffer::new(cap);
        tx.send(Session { rx: cons, in_rate, target_ms: 40 }).unwrap();
        (Resampler::new(rx, 48_000, Arc::default()), prod)
    }

    #[test]
    fn silent_until_prebuffered() {
        let (mut r, mut tx) = setup(48_000, 48_000);
        let mut out = [1.0f32; 256];
        r.fill(&mut out);
        assert!(out.iter().all(|&x| x == 0.0));
        assert_eq!(r.state(), State::Prebuffering);
        for _ in 0..1920 {
            tx.push(0.5).unwrap();
        }
        r.fill(&mut out);
        assert_eq!(r.state(), State::Running);
        assert!((out[255] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn underrun_returns_to_prebuffering() {
        let (mut r, mut tx) = setup(48_000, 48_000);
        for _ in 0..1920 {
            tx.push(0.25).unwrap();
        }
        let mut out = [0.0f32; 4096];
        r.fill(&mut out);
        assert_eq!(r.state(), State::Prebuffering);
        assert_eq!(*out.last().unwrap(), 0.0);
        assert_eq!(r.stats.take(), (1, 0, 0));
    }

    #[test]
    fn huge_backlog_resyncs_to_target() {
        let (mut r, mut tx) = setup(48_000, 48_000);
        for _ in 0..20_000 {
            tx.push(0.0).unwrap();
        }
        let mut out = [0.0f32; 128];
        r.fill(&mut out);
        let left = r.session.as_ref().unwrap().rx.slots();
        assert!(left <= 1920 && left > 1700, "left {left}");
        assert_eq!(r.stats.take(), (0, 1, 20_000 - 1920));
    }

    #[test]
    fn abandoned_session_goes_idle() {
        let (mut r, tx) = setup(48_000, 1024);
        drop(tx);
        r.fill(&mut [0.0; 64]);
        assert_eq!(r.state(), State::Idle);
    }

    /// Feed a producer running 0.3% fast (a badly drifting phone) for a
    /// simulated minute: the fill level must stay bounded with no underruns
    /// once running, i.e. the controller tracks the drift.
    #[test]
    fn tracks_clock_drift() {
        for (in_rate, drift) in [(48_000u32, 1.003f64), (48_000, 0.997), (44_100, 1.0)] {
            let (mut r, mut tx) = setup(in_rate, 96_000);
            let quantum = 1024;
            let produced_per_quantum = quantum as f64 * in_rate as f64 / 48_000.0 * drift;
            let mut owed = 0.0;
            let mut out = vec![0.0f32; quantum];
            let mut underruns = 0;
            for i in 0..(48_000 * 60 / quantum) {
                owed += produced_per_quantum;
                while owed >= 1.0 {
                    tx.push(0.1).unwrap();
                    owed -= 1.0;
                }
                let was_running = r.state() == State::Running;
                r.fill(&mut out);
                if was_running && r.state() != State::Running && i > 10 {
                    underruns += 1;
                }
            }
            let fill = r.session.as_ref().unwrap().rx.slots();
            let target = r.target;
            assert_eq!(underruns, 0, "rate {in_rate} drift {drift}");
            assert!(
                fill < target * 2 && fill + quantum > target / 2,
                "rate {in_rate} drift {drift}: fill {fill} target {target}"
            );
        }
    }

    #[test]
    fn resampling_preserves_a_tone() {
        // 1 kHz at 44.1k in, check it comes out as 1 kHz at 48k (zero crossings).
        let (tx_s, rx_s) = mpsc::channel();
        let (mut tx, cons) = RingBuffer::new(200_000);
        tx_s.send(Session { rx: cons, in_rate: 44_100, target_ms: 1000 }).unwrap();
        // A 1 s target keeps two seconds of backlog under the resync threshold.
        let mut r = Resampler::new(rx_s, 48_000, Arc::default());
        for n in 0..88_200 {
            tx.push((2.0 * std::f32::consts::PI * 1000.0 * n as f32 / 44_100.0).sin()).unwrap();
        }
        let mut out = vec![0.0f32; 48_000];
        r.fill(&mut out);
        let crossings = out.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        assert!((995..=1005).contains(&crossings), "crossings {crossings}");
    }
}
