//! The phone's camera as a video stream. A thread of its own owns the capture
//! session, because starting and reconfiguring one blocks for a good part of a
//! second. The camera runs only while a computer is connected; see `server`.
//!
//! `videoOrientation` is deprecated since iOS 17 in favour of rotation angles
//! that iOS 15 doesn't have; it still works everywhere.
#![allow(deprecated)]

mod encoder;
mod hub;
pub mod server;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use encoder::Encoder;
pub use hub::Hub;
use iphone_mic_protocol::video::{Config, Lens, Lenses, Paused, ToPhone};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, Bool, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceFormat,
    AVCaptureDeviceInput, AVCaptureDevicePosition, AVCaptureDeviceTypeBuiltInTelephotoCamera,
    AVCaptureDeviceTypeBuiltInUltraWideCamera, AVCaptureDeviceTypeBuiltInWideAngleCamera,
    AVCaptureExposureMode, AVCaptureFocusMode, AVCaptureOutput, AVCaptureSession,
    AVCaptureSessionErrorKey, AVCaptureSessionInterruptionEndedNotification,
    AVCaptureSessionInterruptionReasonKey, AVCaptureSessionPresetInputPriority,
    AVCaptureSessionRuntimeErrorNotification, AVCaptureSessionWasInterruptedNotification,
    AVCaptureTorchMode, AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate,
    AVCaptureVideoOrientation, AVCaptureWhiteBalanceMode, AVMediaTypeVideo,
};
use objc2_core_foundation::CGPoint;
use objc2_core_media::{
    CMFormatDescriptionGetMediaSubType, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetDimensions,
};
use objc2_core_video::{
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth,
};
use objc2_foundation::{
    NSDictionary, NSError, NSNotification, NSNotificationCenter, NSNumber, NSObject, NSString,
};
use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Beyond this the picture is only enlarged pixels.
const MAX_ZOOM: f64 = 10.0;
/// After a failure, how long to wait before trying the camera again.
const RETRY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    Portrait,
    UpsideDown,
    /// Home button or bottom edge on the right.
    LandscapeLeft,
    LandscapeRight,
}

pub enum Command {
    /// The Camera switch.
    Enable(bool),
    /// A computer wants pictures in this format, or left.
    Configure(Option<Config>),
    Lens(Lens),
    Zoom(u16),
    Torch(bool),
    FocusLock(bool),
    /// Focus and expose for a point of the picture, in the device's 0..1 space.
    FocusAt(f64, f64),
    Rotate(Rotation),
    /// Whether the app is on screen; iOS gives no pictures otherwise.
    Foreground(bool),
    /// Half the frame rate, to let a hot phone recover.
    Slow(bool),
    Interrupted(Paused),
    Resumed,
    Failed(String),
    /// The permission question was answered.
    Recheck,
}

impl From<ToPhone> for Command {
    fn from(m: ToPhone) -> Command {
        match m {
            ToPhone::Configure(c) => Command::Configure(Some(c)),
            ToPhone::Lens(l) => Command::Lens(l),
            ToPhone::Zoom(z) => Command::Zoom(z),
            ToPhone::Torch(on) => Command::Torch(on),
            ToPhone::FocusLock(on) => Command::FocusLock(on),
            // The server handles this one itself; asking again is harmless.
            ToPhone::Keyframe => Command::Recheck,
        }
    }
}

/// The UI's handle on the camera.
pub struct Camera {
    pub hub: Arc<Hub>,
    /// For the preview layer, which may be used from the main thread.
    pub session: Retained<AVCaptureSession>,
    commands: Sender<Command>,
    door: Arc<server::Door>,
}

struct SendSession(Retained<AVCaptureSession>);
// SAFETY: Apple's own pattern is to configure a session on a background queue
// while a preview layer on the main thread refers to it. Only the camera thread
// calls methods on it.
unsafe impl Send for SendSession {}

impl Camera {
    pub fn new(lens: Lens) -> Camera {
        // SAFETY: plain object creation.
        let session = unsafe { AVCaptureSession::new() };
        let hub = Arc::new(Hub::new());
        hub.update_state(|s| s.lens = lens);
        let door = Arc::new(server::Door::default());
        let (tx, rx) = std::sync::mpsc::channel();
        observe(&session, &tx);
        server::spawn(hub.clone(), door.clone(), tx.clone());
        let (shared, hub2, tx2) = (SendSession(session.clone()), hub.clone(), tx.clone());
        std::thread::Builder::new()
            .name("camera".into())
            .spawn(move || {
                let shared = shared; // the whole wrapper, not just its field
                Worker::new(shared.0, hub2, tx2, lens).run(rx)
            })
            .expect("spawn camera thread");
        Camera { hub, session, commands: tx, door }
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    pub fn set_reach(&self, reach: server::Reach) {
        self.door.set(reach);
        self.send(Command::Enable(reach != server::Reach::Closed));
    }
}

/// Turns the session's notifications into commands. They arrive on whatever
/// thread caused them, hence the channel.
fn observe(session: &AVCaptureSession, commands: &Sender<Command>) {
    let center = NSNotificationCenter::defaultCenter();
    let add = |name: &NSString, to_command: fn(&NSNotification) -> Command| {
        let commands = commands.clone();
        let block = RcBlock::new(move |n: NonNull<NSNotification>| {
            // SAFETY: valid for the duration of the call.
            let _ = commands.send(to_command(unsafe { n.as_ref() }));
        });
        // SAFETY: the block only uses a channel. The observer is never removed:
        // the camera lives as long as the app.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(name), Some(session), None, &block)
        };
        std::mem::forget(token);
    };
    // SAFETY: framework constants, present on every iOS this app runs on.
    unsafe {
        add(AVCaptureSessionWasInterruptedNotification, |n| {
            let reason = info(n, AVCaptureSessionInterruptionReasonKey)
                .and_then(|v| v.downcast::<NSNumber>().ok())
                .map_or(0, |v| v.integerValue());
            Command::Interrupted(match reason {
                1 => Paused::Background,
                5 => Paused::TooHot,
                _ => Paused::InUse,
            })
        });
        add(AVCaptureSessionInterruptionEndedNotification, |_| Command::Resumed);
        add(AVCaptureSessionRuntimeErrorNotification, |n| {
            let error = info(n, AVCaptureSessionErrorKey)
                .and_then(|v| v.downcast::<NSError>().ok())
                .map_or("unknown error".into(), |e| e.localizedDescription().to_string());
            Command::Failed(error)
        });
    }
}

fn info(n: &NSNotification, key: &NSString) -> Option<Retained<AnyObject>> {
    n.userInfo()?.objectForKey(key)
}

struct SinkIvars {
    hub: Arc<Hub>,
    encoder: RefCell<Option<Encoder>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl. Pictures
    // come in on one serial queue, the only user of the RefCell.
    #[unsafe(super(NSObject))]
    #[name = "IPMVideoSink"]
    #[ivars = SinkIvars]
    struct VideoSink;

    unsafe impl NSObjectProtocol for VideoSink {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for VideoSink {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(
            &self,
            _output: &AVCaptureOutput,
            sample: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            self.encode(sample);
        }
    }
);

impl VideoSink {
    fn new(hub: Arc<Hub>) -> Retained<Self> {
        let this: Allocated<Self> = Self::alloc();
        let this = this.set_ivars(SinkIvars { hub, encoder: RefCell::new(None) });
        // SAFETY: NSObject's plain init.
        unsafe { msg_send![super(this), init] }
    }

    fn encode(&self, sample: &CMSampleBuffer) {
        let SinkIvars { hub, encoder } = self.ivars();
        let mut encoder = encoder.borrow_mut();
        let Some(config) = hub.config() else {
            *encoder = None;
            return;
        };
        // SAFETY: reads a valid sample.
        let Some(image) = (unsafe { sample.image_buffer() }) else { return };
        if !hub.claim() {
            return;
        }
        // Turning the phone swaps the sides: that takes a new encoder.
        let size = (CVPixelBufferGetWidth(&image), CVPixelBufferGetHeight(&image));
        if !encoder.as_ref().is_some_and(|e| e.fits(size, &config)) {
            *encoder = None;
            match Encoder::new(size, config, hub.clone()) {
                Ok(e) => *encoder = Some(e),
                Err(e) => {
                    hub.release();
                    hub.set_error(Some(e));
                    return;
                }
            }
        }
        let Some(e) = encoder.as_ref() else { return };
        // SAFETY: as above.
        let time = unsafe { sample.presentation_time_stamp() };
        if e.encode(&image, time, hub.take_keyframe_wish()).is_err() {
            // iOS invalidates encoders in the background; the next picture
            // gets a new one, which starts with a keyframe.
            hub.release();
            *encoder = None;
        }
    }
}

struct Input {
    lens: Lens,
    config: Config,
    device: Retained<AVCaptureDevice>,
    input: Retained<AVCaptureDeviceInput>,
}

struct Worker {
    session: Retained<AVCaptureSession>,
    output: Retained<AVCaptureVideoDataOutput>,
    hub: Arc<Hub>,
    commands: Sender<Command>,
    input: Option<Input>,
    enabled: bool,
    config: Option<Config>,
    lens: Lens,
    zoom: u16,
    torch: bool,
    focus_lock: bool,
    rotation: Rotation,
    foreground: bool,
    slow: bool,
    interrupted: Paused,
    started: bool,
    asked_permission: bool,
    retry_at: Option<Instant>,
}

fn describe(e: Retained<NSError>) -> String {
    e.localizedDescription().to_string()
}

fn device_for(lens: Lens) -> Option<Retained<AVCaptureDevice>> {
    // SAFETY: framework constants and a lookup.
    unsafe {
        let (kind, position) = match lens {
            Lens::Front => {
                (AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDevicePosition::Front)
            }
            Lens::Wide => (AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDevicePosition::Back),
            Lens::UltraWide => {
                (AVCaptureDeviceTypeBuiltInUltraWideCamera, AVCaptureDevicePosition::Back)
            }
            Lens::Tele => (AVCaptureDeviceTypeBuiltInTelephotoCamera, AVCaptureDevicePosition::Back),
        };
        AVCaptureDevice::defaultDeviceWithDeviceType_mediaType_position(
            kind,
            AVMediaTypeVideo,
            position,
        )
    }
}

pub fn available_lenses() -> Lenses {
    let mut lenses = Lenses::default();
    for lens in Lens::ALL {
        if device_for(lens).is_some() {
            lenses.insert(lens);
        }
    }
    lenses
}

/// The smallest format that covers the wanted size at the wanted rate, or else
/// the largest there is. The computer scales the rest.
fn pick_format(device: &AVCaptureDevice, c: &Config) -> Option<Retained<AVCaptureDeviceFormat>> {
    let (want_w, want_h) = (c.width as i64, c.height as i64);
    // SAFETY: reads the device's list of formats.
    unsafe {
        device
            .formats()
            .iter()
            .filter(|f| {
                CMFormatDescriptionGetMediaSubType(&f.formatDescription())
                    == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            })
            .min_by_key(|f| {
                let d = CMVideoFormatDescriptionGetDimensions(&f.formatDescription());
                let (w, h) = (d.width as i64, d.height as i64);
                let fast = f
                    .videoSupportedFrameRateRanges()
                    .iter()
                    .any(|r| r.maxFrameRate() + 0.01 >= c.fps as f64);
                let covers = w >= want_w && h >= want_h;
                let same_shape = (w * want_h - h * want_w).abs() * 50 <= w * want_h;
                let area = w * h;
                // Binned formats trade sharpness for speed, so they come last.
                (!fast, !covers, !same_shape, if covers { area } else { -area }, f.isVideoBinned())
            })
    }
}

impl Worker {
    fn new(
        session: Retained<AVCaptureSession>,
        hub: Arc<Hub>,
        commands: Sender<Command>,
        lens: Lens,
    ) -> Worker {
        // SAFETY: setup of objects nobody else uses yet.
        let output = unsafe {
            session.setAutomaticallyConfiguresApplicationAudioSession(false);
            let output = AVCaptureVideoDataOutput::new();
            let format = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            // CFString and NSString are the same object.
            let key: &NSString =
                &*(kCVPixelBufferPixelFormatTypeKey as *const _ as *const NSString);
            let settings = NSDictionary::<NSString, AnyObject>::from_slices(&[key], &[&*format]);
            output.setVideoSettings(Some(&settings));
            output.setAlwaysDiscardsLateVideoFrames(true);
            let sink = VideoSink::new(hub.clone());
            let queue = DispatchQueue::new("iphone-mic.camera", None);
            output.setSampleBufferDelegate_queue(
                Some(ProtocolObject::from_ref(&*sink)),
                Some(&queue),
            );
            // The output holds its delegate weakly; this one is for life.
            std::mem::forget(sink);
            output
        };
        hub.update_state(|s| s.lenses = available_lenses());
        Worker {
            session,
            output,
            hub,
            commands,
            input: None,
            enabled: false,
            config: None,
            lens,
            zoom: 100,
            torch: false,
            focus_lock: false,
            rotation: Rotation::Portrait,
            foreground: true,
            slow: false,
            interrupted: Paused::No,
            started: false,
            asked_permission: false,
            retry_at: None,
        }
    }

    fn run(mut self, commands: Receiver<Command>) {
        loop {
            let first = match self.retry_at {
                None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(at) => commands.recv_timeout(at.saturating_duration_since(Instant::now())),
            };
            match first {
                Ok(c) => self.take(c),
                Err(RecvTimeoutError::Timeout) => self.retry_at = None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
            // Take what else is waiting before the slow part.
            while let Ok(c) = commands.try_recv() {
                self.take(c);
            }
            if self.retry_at.is_some() {
                continue;
            }
            let result = objc2::rc::autoreleasepool(|_| self.apply());
            if let Err(e) = result {
                self.fail(e);
            }
        }
    }

    fn fail(&mut self, error: String) {
        self.hub.set_error(Some(error));
        self.hub.update_state(|s| s.paused = Paused::Failed);
        self.retry_at = Some(Instant::now() + RETRY);
    }

    fn take(&mut self, command: Command) {
        match command {
            Command::Enable(on) => {
                self.enabled = on;
                self.asked_permission &= on;
                self.hub.set_error(None);
            }
            Command::Configure(c) => {
                self.config = c;
                self.hub.set_config(c);
            }
            Command::Lens(l) => {
                if self.hub.state().lenses.contains(l) && self.lens != l {
                    self.lens = l;
                    self.zoom = 100;
                    self.focus_lock = false;
                }
            }
            Command::Zoom(z) => self.zoom = z.max(100),
            Command::Torch(on) => self.torch = on,
            Command::FocusLock(on) => self.focus_lock = on,
            Command::FocusAt(x, y) => {
                if let Some(i) = &self.input {
                    let _ = focus_at(&i.device, CGPoint::new(x, y), self.focus_lock);
                }
            }
            Command::Rotate(r) => self.rotation = r,
            Command::Foreground(on) => self.foreground = on,
            Command::Slow(on) => self.slow = on,
            // Going to the background has a command of its own, and stopping then
            // means that no "interruption ended" follows.
            Command::Interrupted(Paused::Background) => {}
            Command::Interrupted(why) => self.interrupted = why,
            Command::Resumed => self.interrupted = Paused::No,
            Command::Failed(e) => {
                // Set up from scratch: after a media services reset the old
                // input is dead.
                self.drop_input();
                self.started = false;
                self.fail(e);
            }
            Command::Recheck => {}
        }
    }

    fn drop_input(&mut self) {
        if let Some(old) = self.input.take() {
            // SAFETY: an input of this session.
            unsafe { self.session.removeInput(&old.input) };
        }
    }

    /// Whether the user lets us use the camera, asking the first time.
    fn permitted(&mut self) -> bool {
        // SAFETY: AVMediaTypeVideo is a framework constant; the block only uses
        // a channel.
        unsafe {
            let video = AVMediaTypeVideo.expect("AVMediaTypeVideo");
            match AVCaptureDevice::authorizationStatusForMediaType(video) {
                AVAuthorizationStatus::Authorized => true,
                AVAuthorizationStatus::NotDetermined => {
                    if !std::mem::replace(&mut self.asked_permission, true) {
                        let commands = self.commands.clone();
                        let block = RcBlock::new(move |_granted: Bool| {
                            let _ = commands.send(Command::Recheck);
                        });
                        AVCaptureDevice::requestAccessForMediaType_completionHandler(video, &block);
                    }
                    false
                }
                _ => false,
            }
        }
    }

    /// Makes the camera match what is wanted now.
    fn apply(&mut self) -> Result<(), String> {
        // Asking as soon as the switch goes on, not when a call has started.
        let permitted = self.enabled && self.permitted();
        let config = self.config.filter(|_| self.enabled);
        let paused = if !self.foreground {
            Paused::Background
        } else if self.enabled && !permitted {
            Paused::NoPermission
        } else {
            self.interrupted
        };

        // SAFETY (all of the session calls): only this thread uses it.
        match config {
            Some(config) if permitted && self.foreground => {
                self.configure(config)?;
                if !self.started || unsafe { !self.session.isRunning() } {
                    unsafe { self.session.startRunning() };
                    self.started = true;
                }
                // After starting: iOS turns the torch off with the session.
                self.adjust(&config)?;
                self.hub.set_error(None);
            }
            _ => {
                // Not isRunning(): an interrupted session would come back.
                if std::mem::take(&mut self.started) {
                    unsafe { self.session.stopRunning() };
                }
                self.torch = false;
                self.interrupted = Paused::No;
                self.hub.set_error(None);
            }
        }
        self.publish(paused);
        Ok(())
    }

    /// Lens and format.
    fn configure(&mut self, config: Config) -> Result<(), String> {
        if self.input.as_ref().is_some_and(|i| i.lens == self.lens && i.config == config) {
            return Ok(());
        }
        let device = device_for(self.lens).ok_or("this phone has no such lens")?;
        // SAFETY: as in apply(). Every path from begin leads to commit.
        unsafe {
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&device).map_err(describe)?;
            self.session.beginConfiguration();
            self.drop_input();
            // The device's format decides, not a preset.
            if self.session.canSetSessionPreset(AVCaptureSessionPresetInputPriority) {
                self.session.setSessionPreset(AVCaptureSessionPresetInputPriority);
            }
            let result = if !self.session.canAddInput(&input) {
                Err("the camera can't be used right now".to_owned())
            } else {
                self.session.addInput(&input);
                self.input = Some(Input { lens: self.lens, config, device: device.clone(), input });
                if self.session.outputs().count() == 0 && self.session.canAddOutput(&self.output) {
                    self.session.addOutput(&self.output);
                }
                match pick_format(&device, &config) {
                    None => Err("no usable camera format".to_owned()),
                    Some(format) => device
                        .lockForConfiguration()
                        .map(|()| {
                            device.setActiveFormat(&format);
                            // It may still be locked from an earlier turn.
                            set_focus_lock(&device, self.focus_lock);
                            device.unlockForConfiguration();
                        })
                        .map_err(describe),
                }
            };
            self.session.commitConfiguration();
            if result.is_err() {
                self.drop_input();
            }
            result
        }
    }

    /// Everything that can change while the camera runs.
    fn adjust(&mut self, config: &Config) -> Result<(), String> {
        let Some(input) = &self.input else { return Ok(()) };
        let device = &input.device;
        // SAFETY: values are clamped to what the device says it supports, and
        // the device is locked while they are set.
        unsafe {
            device.lockForConfiguration().map_err(describe)?;
            let format = device.activeFormat();
            let wanted = if self.slow { config.fps.div_ceil(2) } else { config.fps } as f64;
            let ranges = format.videoSupportedFrameRateRanges();
            if let Some(range) =
                ranges.iter().max_by(|a, b| a.maxFrameRate().total_cmp(&b.maxFrameRate()))
            {
                // The range's own limits, not computed ones: a rounding error
                // past them is an exception, which ends the app.
                let frame_time = if wanted >= range.maxFrameRate() {
                    range.minFrameDuration()
                } else if wanted <= range.minFrameRate() {
                    range.maxFrameDuration()
                } else {
                    CMTime::new((600_000.0 / wanted).round() as i64, 600_000)
                };
                device.setActiveVideoMinFrameDuration(frame_time);
                device.setActiveVideoMaxFrameDuration(frame_time);
            }

            let max_zoom = format.videoMaxZoomFactor().min(MAX_ZOOM);
            self.zoom = self.zoom.min((max_zoom * 100.0) as u16);
            device.setVideoZoomFactor(self.zoom as f64 / 100.0);

            self.torch &= device.hasTorch() && device.isTorchAvailable();
            let mode = if self.torch { AVCaptureTorchMode::On } else { AVCaptureTorchMode::Off };
            if device.hasTorch() && device.isTorchModeSupported(mode) && device.torchMode() != mode {
                device.setTorchMode(mode);
            }
            if self.hub.state().focus_lock != self.focus_lock {
                set_focus_lock(device, self.focus_lock);
            }
            device.unlockForConfiguration();

            let video = AVMediaTypeVideo.expect("AVMediaTypeVideo");
            if let Some(connection) = self.output.connectionWithMediaType(video) {
                let orientation = match self.rotation {
                    Rotation::Portrait => AVCaptureVideoOrientation::Portrait,
                    Rotation::UpsideDown => AVCaptureVideoOrientation::PortraitUpsideDown,
                    // Named after opposite edges in UIKit and AVFoundation.
                    Rotation::LandscapeLeft => AVCaptureVideoOrientation::LandscapeRight,
                    Rotation::LandscapeRight => AVCaptureVideoOrientation::LandscapeLeft,
                };
                if connection.isVideoOrientationSupported()
                    && connection.videoOrientation() != orientation
                {
                    connection.setVideoOrientation(orientation);
                }
                // Apps mirror the self-view themselves; others should see text
                // the right way round.
                if connection.isVideoMirroringSupported() {
                    connection.setAutomaticallyAdjustsVideoMirroring(false);
                    connection.setVideoMirrored(false);
                }
            }
        }
        Ok(())
    }

    fn publish(&self, paused: Paused) {
        // SAFETY: reads properties of a valid device.
        let (max_zoom, has_torch) = self.input.as_ref().map_or((100, false), |i| unsafe {
            let max = i.device.activeFormat().videoMaxZoomFactor().min(MAX_ZOOM);
            ((max * 100.0) as u16, i.device.hasTorch())
        });
        self.hub.update_state(|s| {
            s.lens = self.lens;
            s.zoom = self.zoom;
            s.max_zoom = max_zoom;
            s.torch = self.torch;
            s.has_torch = has_torch;
            s.focus_lock = self.focus_lock;
            s.paused = paused;
        });
    }
}

/// Hold everything as it is, or go back to following the scene.
///
/// # Safety
/// The device must be locked for configuration.
unsafe fn set_focus_lock(device: &AVCaptureDevice, lock: bool) {
    let (focus, exposure, white) = if lock {
        (
            AVCaptureFocusMode::Locked,
            AVCaptureExposureMode::Locked,
            AVCaptureWhiteBalanceMode::Locked,
        )
    } else {
        (
            AVCaptureFocusMode::ContinuousAutoFocus,
            AVCaptureExposureMode::ContinuousAutoExposure,
            AVCaptureWhiteBalanceMode::ContinuousAutoWhiteBalance,
        )
    };
    unsafe {
        if device.isFocusModeSupported(focus) {
            device.setFocusMode(focus);
        }
        if device.isExposureModeSupported(exposure) {
            device.setExposureMode(exposure);
        }
        if device.isWhiteBalanceModeSupported(white) {
            device.setWhiteBalanceMode(white);
        }
    }
}

/// Focus and expose for `point`: once if locked, else from now on.
fn focus_at(device: &AVCaptureDevice, point: CGPoint, locked: bool) -> Result<(), String> {
    let (focus, exposure) = if locked {
        (AVCaptureFocusMode::AutoFocus, AVCaptureExposureMode::AutoExpose)
    } else {
        (AVCaptureFocusMode::ContinuousAutoFocus, AVCaptureExposureMode::ContinuousAutoExposure)
    };
    // SAFETY: locked for configuration, and only supported modes are set. The
    // point takes effect when the mode is set after it.
    unsafe {
        device.lockForConfiguration().map_err(describe)?;
        if device.isFocusPointOfInterestSupported() && device.isFocusModeSupported(focus) {
            device.setFocusPointOfInterest(point);
            device.setFocusMode(focus);
        }
        if device.isExposurePointOfInterestSupported() && device.isExposureModeSupported(exposure) {
            device.setExposurePointOfInterest(point);
            device.setExposureMode(exposure);
        }
        device.unlockForConfiguration();
    }
    Ok(())
}
