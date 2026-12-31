//! What the camera, the encoder, the network server and the UI share.

use iphone_mic_protocol::video::{Config, Frame, Lens, Lenses, Paused, State};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Pictures between the camera and the socket before new ones are skipped.
/// Skipping happens before encoding, so it never breaks the stream.
const MAX_IN_FLIGHT: usize = 3;

pub struct Hub {
    outbox: Mutex<Outbox>,
    news: Condvar,
    /// Pictures being encoded, queued, or written to the socket.
    in_flight: AtomicUsize,
    keyframe: AtomicBool,
    /// What the connected computer asked for; `None` without one.
    config: Mutex<Option<Config>>,
    error: Mutex<Option<String>>,
    sent: AtomicU32,
    skipped: AtomicU32,
}

struct Outbox {
    frames: VecDeque<Frame>,
    state: State,
    state_changed: bool,
}

pub enum News {
    Frame(Frame),
    State(State),
    /// Nothing new for a while.
    Quiet(State),
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Hub {
    pub fn new() -> Hub {
        Hub {
            outbox: Mutex::new(Outbox {
                frames: VecDeque::new(),
                state: State {
                    lens: Lens::Wide,
                    lenses: Lenses::default(),
                    zoom: 100,
                    max_zoom: 100,
                    torch: false,
                    has_torch: false,
                    focus_lock: false,
                    paused: Paused::No,
                },
                state_changed: false,
            }),
            news: Condvar::new(),
            in_flight: AtomicUsize::new(0),
            keyframe: AtomicBool::new(false),
            config: Mutex::new(None),
            error: Mutex::new(None),
            sent: AtomicU32::new(0),
            skipped: AtomicU32::new(0),
        }
    }

    pub fn config(&self) -> Option<Config> {
        *lock(&self.config)
    }

    /// A computer connected and wants this format, or (`None`) it left.
    pub fn set_config(&self, config: Option<Config>) {
        *lock(&self.config) = config;
        lock(&self.outbox).frames.clear();
        self.in_flight.store(0, Ordering::Relaxed);
        self.want_keyframe();
    }

    pub fn want_keyframe(&self) {
        self.keyframe.store(true, Ordering::Relaxed);
    }

    pub fn take_keyframe_wish(&self) -> bool {
        self.keyframe.swap(false, Ordering::Relaxed)
    }

    /// Claims a slot for a new picture; `false` means skip it, the link is
    /// behind. Every claim ends in [`Hub::push`] and [`Hub::sent`], or in
    /// [`Hub::release`].
    pub fn claim(&self) -> bool {
        if self.in_flight.load(Ordering::Relaxed) >= MAX_IN_FLIGHT {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        true
    }

    pub fn release(&self) {
        // Saturating: a new connection starts the count over while the encoder
        // may still hold a picture of the old one.
        let _ = self
            .in_flight
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_sub(1)));
    }

    pub fn push(&self, frame: Frame) {
        lock(&self.outbox).frames.push_back(frame);
        self.news.notify_all();
    }

    pub fn sent(&self) {
        self.sent.fetch_add(1, Ordering::Relaxed);
        self.release();
    }

    /// Pictures sent and skipped since the previous call.
    pub fn take_counts(&self) -> (u32, u32) {
        (self.sent.swap(0, Ordering::Relaxed), self.skipped.swap(0, Ordering::Relaxed))
    }

    pub fn state(&self) -> State {
        lock(&self.outbox).state
    }

    pub fn update_state(&self, change: impl FnOnce(&mut State)) {
        let mut outbox = lock(&self.outbox);
        let before = outbox.state;
        change(&mut outbox.state);
        if outbox.state != before {
            outbox.state_changed = true;
            self.news.notify_all();
        }
    }

    pub fn error(&self) -> Option<String> {
        lock(&self.error).clone()
    }

    pub fn set_error(&self, error: Option<String>) {
        *lock(&self.error) = error;
    }

    /// The next thing to send, state changes first; waits up to `timeout`.
    pub fn next(&self, timeout: Duration) -> News {
        let quiet = |o: &mut Outbox| !o.state_changed && o.frames.is_empty();
        let mut outbox = self
            .news
            .wait_timeout_while(lock(&self.outbox), timeout, quiet)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        if std::mem::take(&mut outbox.state_changed) {
            return News::State(outbox.state);
        }
        match outbox.frames.pop_front() {
            Some(frame) => News::Frame(frame),
            None => News::Quiet(outbox.state),
        }
    }
}
