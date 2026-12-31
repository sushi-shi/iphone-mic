//! AVAudioSession + AVAudioEngine setup for each mode.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::AllocAnyThread;
use objc2_avf_audio::{
    AVAudioEngine, AVAudioSession, AVAudioSessionCategoryOptions,
    AVAudioSessionCategoryPlayAndRecord, AVAudioSessionModeDefault,
    AVAudioSessionPortBuiltInMic, AVAudioSinkNode,
};
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};
use objc2_foundation::NSError;
use rtrb::Producer;
use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Usb,
    Jack,
    Bluetooth,
    /// No microphone, e.g. on a phone that is only the camera.
    Off,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Usb, Mode::Jack, Mode::Bluetooth, Mode::Off];

    pub fn label(self) -> &'static str {
        match self {
            Mode::Usb => "USB/Wi-Fi",
            Mode::Jack => "Jack",
            Mode::Bluetooth => "Bluetooth",
            Mode::Off => "Off",
        }
    }

    pub fn from_index(i: isize) -> Mode {
        *Self::ALL.get(i as usize).unwrap_or(&Mode::Usb)
    }
}

pub struct Running {
    engine: Retained<AVAudioEngine>,
    pub sample_rate: u32,
    /// Peak |sample| since the last [`Running::take_peak_db`], as f32 bits.
    peak: Arc<AtomicU32>,
}

impl Running {
    /// Peak level in dBFS since the previous call (USB mode only).
    pub fn take_peak_db(&self) -> Option<f32> {
        let peak = f32::from_bits(self.peak.swap(0, Ordering::Relaxed));
        (peak > 0.0).then(|| 20.0 * peak.log10())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        unsafe { self.engine.stop() };
    }
}

fn describe(e: Retained<NSError>) -> String {
    e.localizedDescription().to_string()
}

/// Lets other apps have the sound again, once nothing of ours runs.
pub fn release_session() {
    // SAFETY: plain call. It fails if the session is still in use, which is fine.
    unsafe {
        let _ = AVAudioSession::sharedInstance().setActive_error(false);
    }
}

/// Configures the session for `mode` and starts the engine. In USB mode,
/// captured samples go to `usb_out` as i16; otherwise the mic is monitored
/// straight to the current output route.
pub fn start(mode: Mode, usb_out: Option<Producer<i16>>) -> Result<Running, String> {
    unsafe {
        let session = AVAudioSession::sharedInstance();
        // Default mode, as Telegram uses for voice messages: no voice-call
        // processing (that's VoiceChat/VideoChat). Measurement mode would be
        // flatter, but on an iPhone 13 mini (iOS 26) it leaves speech ~19 dB
        // quieter (peaks ~-35 vs ~-16 dBFS), barely above the noise floor.
        let options = match mode {
            // Without this option PlayAndRecord would only route Bluetooth via
            // HFP (8/16 kHz call audio). A2DP is output-only, so the input
            // stays on the built-in mic, which is exactly what we want.
            Mode::Bluetooth => AVAudioSessionCategoryOptions::AllowBluetoothA2DP,
            // A plugged-in jack becomes the output route automatically; with
            // nothing plugged in, PlayAndRecord uses the quiet earpiece, so
            // there is no feedback loop through the loudspeaker.
            Mode::Jack | Mode::Usb | Mode::Off => AVAudioSessionCategoryOptions::empty(),
        };
        session
            .setCategory_mode_options_error(
                AVAudioSessionCategoryPlayAndRecord.unwrap(),
                AVAudioSessionModeDefault.unwrap(),
                options,
            )
            .map_err(describe)?;
        // Small IO buffers: this is the phone-side latency floor.
        let _ = session.setPreferredIOBufferDuration_error(0.005);
        session.setActive_error(true).map_err(describe)?;
        // A TRRS cable would otherwise make iOS switch to the "headset mic"
        // (i.e. the PC's side of the cable).
        if let Some(inputs) = session.availableInputs() {
            let builtin = AVAudioSessionPortBuiltInMic.unwrap();
            if let Some(port) = inputs.iter().find(|p| &*p.portType() == builtin) {
                let _ = session.setPreferredInput_error(Some(&port));
            }
        }

        let engine = AVAudioEngine::new();
        let input = engine.inputNode();
        let format = input.outputFormatForBus(0);
        let sample_rate = format.sampleRate() as u32;
        if sample_rate == 0 || format.channelCount() == 0 {
            return Err("no microphone input (permission denied?)".into());
        }

        let peak = Arc::new(AtomicU32::new(0));
        match (mode, usb_out) {
            (Mode::Usb, Some(tx)) => {
                let sink = AVAudioSinkNode::initWithReceiverBlock(
                    AVAudioSinkNode::alloc(),
                    RcBlock::as_ptr(&sink_block(tx, peak.clone())),
                );
                engine.attachNode(&sink);
                engine.connect_to_format(&input, &sink, Some(&format));
            }
            (Mode::Usb, None) => unreachable!("USB mode needs a sample queue"),
            (Mode::Off, _) => unreachable!("nothing to start"),
            (Mode::Jack | Mode::Bluetooth, _) => {
                engine.connect_to_format(&input, &engine.mainMixerNode(), Some(&format));
            }
        }

        engine.prepare();
        engine.startAndReturnError().map_err(describe)?;
        Ok(Running { engine, sample_rate, peak })
    }
}

type SinkBlock = RcBlock<
    dyn Fn(NonNull<AudioTimeStamp>, u32, NonNull<AudioBufferList>) -> i32,
>;

/// Runs on the realtime IO thread: convert channel 0 to i16 and queue it.
/// The sink node retains its own copy of the block.
fn sink_block(tx: Producer<i16>, peak: Arc<AtomicU32>) -> SinkBlock {
    let tx = RefCell::new(tx);
    RcBlock::new(move |_ts: NonNull<AudioTimeStamp>, frames: u32, list: NonNull<AudioBufferList>| {
        let mut tx = tx.borrow_mut();
        let list = unsafe { list.as_ref() };
        if list.mNumberBuffers == 0 {
            return 0;
        }
        let buf = &list.mBuffers[0];
        if buf.mData.is_null() {
            return 0;
        }
        // Non-interleaved float32 is the norm (stride 1); handle interleaved too.
        let stride = buf.mNumberChannels.max(1) as usize;
        let available = buf.mDataByteSize as usize / 4 / stride;
        let n = (frames as usize).min(available);
        let samples = unsafe { std::slice::from_raw_parts(buf.mData as *const f32, n * stride) };
        let max = samples.iter().step_by(stride).fold(0.0f32, |m, s| m.max(s.abs()));
        // Lock-free max with the UI's read-and-reset; positive floats order like their bits.
        peak.fetch_max(max.to_bits(), Ordering::Relaxed);
        let room = tx.slots();
        if let Ok(mut chunk) = tx.write_chunk_uninit(n.min(room)) {
            let (a, b) = chunk.as_mut_slices();
            for (dst, src) in a.iter_mut().chain(b.iter_mut()).zip(samples.iter().step_by(stride)) {
                dst.write((src.clamp(-1.0, 1.0) * 32767.0) as i16);
            }
            let len = chunk.len();
            unsafe { chunk.commit(len) };
        }
        0
    })
}
