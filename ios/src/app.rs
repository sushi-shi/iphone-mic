//! UIKit shell: a mode switcher, the "Allow Wi-Fi" switch, the camera panel and
//! a status line, plus the glue that keeps audio running across interruptions
//! (calls, Siri) and route changes (plugging the jack, Bluetooth connecting),
//! and tells the camera about the screen, the heat and which way is up.
//!
//! Targets iOS 15 (the SE's last): the non-deprecated replacements for the
//! permission request (AVAudioApplication) and window setup (scenes) are iOS 17+
//! or need a scene manifest, so the older APIs are used on purpose.
#![allow(deprecated)]

use crate::audio::{self, Mode};
use crate::camera::server::Reach;
use crate::camera::{Camera, Command, Rotation};
use crate::panel::{self, Panel};
use crate::server::{self, Control, Feed, Status};
use block2::RcBlock;
use iphone_mic_protocol::video::Lens;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, Bool, NSObjectProtocol, ProtocolObject};
use objc2::{
    define_class, msg_send, sel, AllocAnyThread, ClassType, DefinedClass, MainThreadMarker,
    MainThreadOnly, Message,
};
use objc2_avf_audio::{
    AVAudioEngineConfigurationChangeNotification, AVAudioSession,
    AVAudioSessionInterruptionNotification, AVAudioSessionMediaServicesWereResetNotification,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_motion::CMMotionManager;
use objc2_foundation::{
    NSArray, NSDictionary, NSNotification, NSNotificationCenter, NSObject, NSOperationQueue,
    NSNetService, NSObjectNSThreadPerformAdditions, NSProcessInfo, NSProcessInfoThermalState,
    NSString, NSTimer, NSUserDefaults,
};
use objc2_ui_kit::{
    NSTextAlignment, UIApplication, UIApplicationDelegate,
    UIApplicationDidEnterBackgroundNotification, UIApplicationWillEnterForegroundNotification,
    UIApplicationWillResignActiveNotification, UIColor, UIControlEvents, UIFont, UIDevice, UILabel,
    UIScreen, UISegmentedControl, UISwitch, UITapGestureRecognizer, UIViewController, UIWindow,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::ptr::NonNull;
use std::sync::mpsc::Sender;
use std::sync::Arc;

const MODE_KEY: &str = "mode";
const WIFI_KEY: &str = "wifi";
const CAMERA_KEY: &str = "camera";
const LENS_KEY: &str = "lens";
const REFRESH_SECS: f64 = 0.5;
/// Room for the status text under the camera panel.
const STATUS_HEIGHT: f64 = 120.0;

pub struct Ivars {
    window: OnceCell<Retained<UIWindow>>,
    status_label: OnceCell<Retained<UILabel>>,
    mode: Cell<Mode>,
    running: RefCell<Option<audio::Running>>,
    last_error: RefCell<Option<String>>,
    control: OnceCell<Sender<Control>>,
    wifi: Cell<bool>,
    wifi_switch: OnceCell<Retained<UISwitch>>,
    wifi_label: OnceCell<Retained<UILabel>>,
    bonjour: RefCell<Option<Retained<NSNetService>>>,
    camera: Camera,
    camera_on: Cell<bool>,
    panel: OnceCell<Panel>,
    motion: Retained<CMMotionManager>,
    rotation: Cell<Rotation>,
    hot: Cell<bool>,
    /// The status label's place with the camera panel closed and open.
    status_frames: Cell<[CGRect; 2]>,
    server: Arc<Status>,
    observers: RefCell<Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
    timer: OnceCell<Retained<NSTimer>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "IPMAppDelegate"]
    #[ivars = Ivars]
    struct AppDelegate;

    impl AppDelegate {
        #[unsafe(method_id(init))]
        fn init(this: Allocated<Self>) -> Retained<Self> {
            let defaults = NSUserDefaults::standardUserDefaults();
            let saved = defaults.integerForKey(&NSString::from_str(MODE_KEY));
            let wifi = defaults.boolForKey(&NSString::from_str(WIFI_KEY));
            let camera_on = defaults.boolForKey(&NSString::from_str(CAMERA_KEY));
            let lens = defaults
                .stringForKey(&NSString::from_str(LENS_KEY))
                .and_then(|s| Lens::from_name(&s.to_string()))
                .unwrap_or(Lens::Wide);
            let this = this.set_ivars(Ivars {
                window: OnceCell::new(),
                status_label: OnceCell::new(),
                mode: Cell::new(Mode::from_index(saved)),
                running: RefCell::new(None),
                last_error: RefCell::new(None),
                control: OnceCell::new(),
                wifi: Cell::new(wifi),
                wifi_switch: OnceCell::new(),
                wifi_label: OnceCell::new(),
                bonjour: RefCell::new(None),
                camera: Camera::new(lens),
                camera_on: Cell::new(camera_on),
                panel: OnceCell::new(),
                // SAFETY: plain object creation.
                motion: unsafe { CMMotionManager::new() },
                rotation: Cell::new(Rotation::Portrait),
                hot: Cell::new(false),
                status_frames: Cell::new([CGRect::ZERO; 2]),
                server: Arc::new(Status::default()),
                observers: RefCell::new(Vec::new()),
                timer: OnceCell::new(),
            });
            unsafe { msg_send![super(this), init] }
        }

        #[unsafe(method(modeChanged:))]
        fn mode_changed(&self, sender: &UISegmentedControl) {
            let mode = Mode::from_index(sender.selectedSegmentIndex());
            NSUserDefaults::standardUserDefaults()
                .setInteger_forKey(sender.selectedSegmentIndex(), &NSString::from_str(MODE_KEY));
            self.ivars().mode.set(mode);
            self.restart();
        }

        #[unsafe(method(wifiChanged:))]
        fn wifi_changed(&self, sender: &UISwitch) {
            let on = sender.isOn();
            NSUserDefaults::standardUserDefaults().setBool_forKey(on, &NSString::from_str(WIFI_KEY));
            self.ivars().wifi.set(on);
            if let Some(control) = self.ivars().control.get() {
                let _ = control.send(Control::Wifi(on));
            }
            self.update_camera();
            self.update_advertising();
            self.refresh_status();
        }

        #[unsafe(method(cameraChanged:))]
        fn camera_changed(&self, sender: &UISwitch) {
            let on = sender.isOn();
            NSUserDefaults::standardUserDefaults()
                .setBool_forKey(on, &NSString::from_str(CAMERA_KEY));
            self.ivars().camera_on.set(on);
            self.update_camera();
            self.update_wifi_row();
            self.update_advertising();
            self.refresh_status();
        }

        #[unsafe(method(lensChanged:))]
        fn lens_changed(&self, _sender: &UISegmentedControl) {
            if let Some(lens) = self.ivars().panel.get().and_then(Panel::selected_lens) {
                self.ivars().camera.send(Command::Lens(lens));
            }
        }

        #[unsafe(method(torchTapped:))]
        fn torch_tapped(&self, _sender: &AnyObject) {
            let camera = &self.ivars().camera;
            camera.send(Command::Torch(!camera.hub.state().torch));
        }

        #[unsafe(method(focusTapped:))]
        fn focus_tapped(&self, _sender: &AnyObject) {
            let camera = &self.ivars().camera;
            camera.send(Command::FocusLock(!camera.hub.state().focus_lock));
        }

        #[unsafe(method(previewTapped:))]
        fn preview_tapped(&self, tap: &UITapGestureRecognizer) {
            if let Some(panel) = self.ivars().panel.get() {
                self.ivars().camera.send(panel.focus_command(tap));
            }
        }

        #[unsafe(method(dimTapped:))]
        fn dim_tapped(&self, _sender: &AnyObject) {
            self.dim(true);
        }

        #[unsafe(method(coverTapped:))]
        fn cover_tapped(&self, _tap: &UITapGestureRecognizer) {
            self.dim(false);
        }

        // Target of performSelectorOnMainThread from the permission callback.
        #[unsafe(method(restartAudio))]
        fn restart_audio(&self) {
            self.restart();
        }
    }

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl UIApplicationDelegate for AppDelegate {
        #[unsafe(method(application:didFinishLaunchingWithOptions:))]
        fn did_finish_launching(
            &self,
            _app: &UIApplication,
            _options: Option<&NSDictionary<NSString, AnyObject>>,
        ) -> Bool {
            let mtm = self.mtm();
            self.build_ui(mtm);

            let (tx, rx) = std::sync::mpsc::channel();
            let _ = self.ivars().control.set(tx);
            server::spawn(rx, self.ivars().wifi.get(), self.ivars().server.clone());

            self.observe_audio_events();
            self.observe_screen();
            self.update_camera();
            self.start_status_timer();

            // Ask for the mic first; start (or show the error) once answered.
            let this = self.retain();
            let block = RcBlock::new(move |_granted: Bool| unsafe {
                this.performSelectorOnMainThread_withObject_waitUntilDone(sel!(restartAudio), None, false);
            });
            unsafe { AVAudioSession::sharedInstance().requestRecordPermission(&block) };
            Bool::YES
        }
    }
);

impl AppDelegate {
    fn build_ui(&self, mtm: MainThreadMarker) {
        let bounds = UIScreen::mainScreen(mtm).bounds();
        let window = UIWindow::initWithFrame(UIWindow::alloc(mtm), bounds);
        let controller = UIViewController::new(mtm);
        let view = controller.view().expect("view controller has a view");
        view.setBackgroundColor(Some(&UIColor::blackColor()));

        window.setRootViewController(Some(&controller));
        window.makeKeyAndVisible();
        // Known only now that the window is on screen.
        let insets = window.safeAreaInsets();
        let top = insets.top.max(20.0);
        let bottom = bounds.size.height - insets.bottom - 8.0;

        let w = bounds.size.width;
        let rect = |y: f64, h: f64| CGRect::new(CGPoint::new(16.0, y), CGSize::new(w - 32.0, h));

        let title = UILabel::initWithFrame(UILabel::alloc(mtm), rect(top + 4.0, 32.0));
        title.setText(Some(&NSString::from_str("iPhone Mic")));
        unsafe {
            title.setFont(Some(&UIFont::boldSystemFontOfSize(24.0)));
            title.setTextColor(Some(&UIColor::whiteColor()));
        }
        title.setTextAlignment(NSTextAlignment::Center);
        view.addSubview(&title);

        let items: Vec<Retained<NSString>> =
            Mode::ALL.iter().map(|m| NSString::from_str(m.label())).collect();
        // SAFETY: initWithItems takes an untyped array; strings are valid items.
        let items: Retained<NSArray> =
            unsafe { Retained::cast_unchecked(NSArray::from_retained_slice(&items)) };
        let modes =
            unsafe { UISegmentedControl::initWithItems(UISegmentedControl::alloc(mtm), Some(&items)) };
        modes.setFrame(rect(top + 44.0, 32.0));
        modes.setSelectedSegmentIndex(Mode::ALL.iter().position(|m| *m == self.ivars().mode.get()).unwrap_or(0) as isize);
        unsafe {
            modes.addTarget_action_forControlEvents(
                Some(self),
                sel!(modeChanged:),
                UIControlEvents::ValueChanged,
            );
        }
        view.addSubview(&modes);

        let wifi_label = UILabel::initWithFrame(UILabel::alloc(mtm), rect(top + 86.0, 31.0));
        wifi_label.setText(Some(&NSString::from_str("Allow Wi-Fi")));
        unsafe {
            wifi_label.setFont(Some(&UIFont::systemFontOfSize(17.0)));
            wifi_label.setTextColor(Some(&UIColor::whiteColor()));
        }
        view.addSubview(&wifi_label);
        // UISwitch has a fixed 51x31 size; pin it to the right edge.
        let wifi_switch = UISwitch::initWithFrame(
            UISwitch::alloc(mtm),
            CGRect::new(CGPoint::new(w - 16.0 - 51.0, top + 86.0), CGSize::new(51.0, 31.0)),
        );
        wifi_switch.setOn(self.ivars().wifi.get());
        unsafe {
            wifi_switch.addTarget_action_forControlEvents(
                Some(self),
                sel!(wifiChanged:),
                UIControlEvents::ValueChanged,
            );
        }
        view.addSubview(&wifi_switch);
        let _ = self.ivars().wifi_switch.set(wifi_switch);
        let _ = self.ivars().wifi_label.set(wifi_label);

        let camera_top = top + 125.0;
        let open = rect(bottom - STATUS_HEIGHT, STATUS_HEIGHT);
        let closed = rect(camera_top + 39.0, bottom - camera_top - 39.0);
        self.ivars().status_frames.set([closed, open]);
        let status = UILabel::initWithFrame(UILabel::alloc(mtm), closed);
        status.setNumberOfLines(0);
        unsafe {
            status.setFont(Some(&UIFont::systemFontOfSize(13.0)));
            status.setTextColor(Some(&UIColor::lightGrayColor()));
        }
        view.addSubview(&status);
        let _ = self.ivars().status_label.set(status);

        // Last, so that its black cover is on top.
        let panel = Panel::new(
            mtm,
            &view,
            self,
            &self.ivars().camera,
            self.ivars().camera_on.get(),
            camera_top,
            bottom - STATUS_HEIGHT - 8.0,
        );
        let _ = self.ivars().panel.set(panel);

        let _ = self.ivars().window.set(window);
    }

    /// (Re)starts audio in the current mode.
    fn restart(&self) {
        let ivars = self.ivars();
        // Stop first: the old engine must release the hardware.
        ivars.running.replace(None);
        let mode = ivars.mode.get();
        let (tx, rx) = rtrb::RingBuffer::new(48_000 * 2);
        let result = if mode == Mode::Off {
            audio::release_session();
            Ok(None)
        } else {
            audio::start(mode, (mode == Mode::Usb).then_some(tx)).map(Some)
        };
        let (running, error) = match result {
            Ok(running) => (running, None),
            Err(e) => (None, Some(e)),
        };
        if let Some(control) = ivars.control.get() {
            let _ = control.send(match &running {
                Some(r) if mode == Mode::Usb => {
                    Control::Feed(Feed { rx, sample_rate: r.sample_rate })
                }
                _ => Control::Stop,
            });
        }
        ivars.running.replace(running);
        ivars.last_error.replace(error);
        self.update_wifi_row();
        self.update_advertising();
        self.refresh_status();
    }

    /// The Wi-Fi switch only applies to what is streamed to a daemon.
    fn update_wifi_row(&self) {
        let ivars = self.ivars();
        let streaming = ivars.mode.get() == Mode::Usb || ivars.camera_on.get();
        if let (Some(switch), Some(label)) = (ivars.wifi_switch.get(), ivars.wifi_label.get()) {
            switch.setHidden(!streaming);
            label.setHidden(!streaming);
        }
    }

    /// Makes everything around the camera match its switch.
    fn update_camera(&self) {
        let ivars = self.ivars();
        let on = ivars.camera_on.get();
        ivars.camera.set_reach(match (on, ivars.wifi.get()) {
            (false, _) => Reach::Closed,
            (true, false) => Reach::Usb,
            (true, true) => Reach::Lan,
        });
        // iOS stops the camera when the screen locks.
        UIApplication::sharedApplication(self.mtm()).setIdleTimerDisabled(on);
        // SAFETY: plain calls on the one motion manager.
        unsafe {
            if on {
                ivars.motion.setAccelerometerUpdateInterval(0.2);
                ivars.motion.startAccelerometerUpdates();
            } else {
                ivars.motion.stopAccelerometerUpdates();
            }
        }
        if let Some(panel) = ivars.panel.get() {
            panel.set_on(on);
        }
        if let Some(label) = ivars.status_label.get() {
            label.setFrame(ivars.status_frames.get()[on as usize]);
        }
    }

    fn dim(&self, on: bool) {
        if let Some(panel) = self.ivars().panel.get() {
            panel.dim(self.mtm(), on);
        }
    }

    fn observe_screen(&self) {
        let center = NSNotificationCenter::defaultCenter();
        let queue = NSOperationQueue::mainQueue();
        let add = |name: &NSString, react: fn(&AppDelegate)| {
            let this = self.retain();
            let block = RcBlock::new(move |_n: NonNull<NSNotification>| react(&this));
            // SAFETY: the block runs on the main queue, where the delegate lives.
            let token = unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    Some(&queue),
                    &block,
                )
            };
            self.ivars().observers.borrow_mut().push(token);
        };
        // SAFETY: framework constants.
        unsafe {
            add(UIApplicationDidEnterBackgroundNotification, |this| {
                this.ivars().camera.send(Command::Foreground(false));
            });
            add(UIApplicationWillEnterForegroundNotification, |this| {
                this.ivars().camera.send(Command::Foreground(true));
            });
            // Never leave the phone dark for the next app.
            add(UIApplicationWillResignActiveNotification, |this| this.dim(false));
        }
    }

    /// The parts of the camera that have no notification of their own.
    fn watch_camera(&self) {
        let ivars = self.ivars();
        if !ivars.camera_on.get() {
            return;
        }
        // From gravity and not UIDevice's orientation, which the rotation lock
        // in Control Center holds still.
        // SAFETY: reads the latest sample.
        let gravity = unsafe { ivars.motion.accelerometerData().map(|d| d.acceleration()) };
        if let Some(rotation) = gravity.and_then(|g| which_way_up(g.x, g.y)) {
            if ivars.rotation.replace(rotation) != rotation {
                ivars.camera.send(Command::Rotate(rotation));
            }
        }
        let thermal = NSProcessInfo::processInfo().thermalState();
        let hot = thermal.0 >= NSProcessInfoThermalState::Serious.0;
        if ivars.hot.replace(hot) != hot {
            ivars.camera.send(Command::Slow(hot));
        }
        // Whoever changed the lens, start with the same one next time.
        let lens = NSString::from_str(ivars.camera.hub.state().lens.name());
        let defaults = NSUserDefaults::standardUserDefaults();
        let key = NSString::from_str(LENS_KEY);
        if defaults.stringForKey(&key).as_deref() != Some(&*lens) {
            // SAFETY: a string is a property list value.
            unsafe { defaults.setObject_forKey(Some(&lens), &key) };
        }
        if let Some(panel) = ivars.panel.get() {
            panel.refresh(&ivars.camera.hub);
        }
    }

    /// Advertise over Bonjour exactly while a Wi-Fi client could connect, so
    /// `iphone-mic --wifi` finds the phone without an address.
    fn update_advertising(&self) {
        let ivars = self.ivars();
        let wanted =
            ivars.wifi.get() && (ivars.mode.get() == Mode::Usb || ivars.camera_on.get());
        let mut bonjour = ivars.bonjour.borrow_mut();
        match (wanted, bonjour.is_some()) {
            (true, false) => {
                let name = UIDevice::currentDevice(self.mtm()).name();
                let service = NSNetService::initWithDomain_type_name_port(
                    NSNetService::alloc(),
                    &NSString::from_str("local."),
                    &NSString::from_str(&format!("{}.", iphone_mic_protocol::MDNS_SERVICE_TYPE)),
                    &name,
                    iphone_mic_protocol::DEFAULT_PORT as i32,
                );
                service.publish();
                *bonjour = Some(service);
            }
            (false, true) => {
                if let Some(service) = bonjour.take() {
                    service.stop();
                }
            }
            _ => {}
        }
    }

    fn observe_audio_events(&self) {
        let center = NSNotificationCenter::defaultCenter();
        let queue = NSOperationQueue::mainQueue();
        // The engine stops itself on configuration changes (route change,
        // sample-rate change) and on interruptions; bring it back.
        let names: [&NSString; 3] = unsafe {
            [
                AVAudioEngineConfigurationChangeNotification,
                AVAudioSessionInterruptionNotification.unwrap(),
                AVAudioSessionMediaServicesWereResetNotification.unwrap(),
            ]
        };
        for name in names {
            let this = self.retain();
            let block = RcBlock::new(move |_n: NonNull<NSNotification>| this.restart());
            let token = unsafe {
                center.addObserverForName_object_queue_usingBlock(Some(name), None, Some(&queue), &block)
            };
            self.ivars().observers.borrow_mut().push(token);
        }
    }

    fn start_status_timer(&self) {
        let this = self.retain();
        let block = RcBlock::new(move |_t: NonNull<NSTimer>| {
            this.watch_camera();
            this.refresh_status();
        });
        let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(REFRESH_SECS, true, &block) };
        let _ = self.ivars().timer.set(timer);
    }

    fn refresh_status(&self) {
        let ivars = self.ivars();
        let Some(label) = ivars.status_label.get() else { return };
        let mode = ivars.mode.get();
        let mut lines = Vec::new();
        match (&*ivars.running.borrow(), &*ivars.last_error.borrow()) {
            (_, Some(e)) => lines.push(format!("Error: {e}")),
            (Some(r), None) => {
                lines.push(format!("Microphone on, {} Hz", r.sample_rate));
                if let Some(db) = r.take_peak_db() {
                    lines.push(format!("Level: {db:.0} dBFS"));
                }
            }
            (None, None) if mode == Mode::Off => lines.push("Microphone off.".into()),
            (None, None) => lines.push("Waiting for microphone permission…".into()),
        }
        match mode {
            Mode::Off => {}
            Mode::Usb => {
                if let Some(e) = &*ivars.server.error.lock().unwrap() {
                    lines.push(format!("Server error: {e}"));
                }
                match &*ivars.server.client.lock().unwrap() {
                    Some(peer) => lines.push(format!("Streaming to {peer}")),
                    None if ivars.wifi.get() => lines.push(
                        "Waiting for the PC: plug in the cable, or run `iphone-mic --wifi` \
                         on the same network."
                            .into(),
                    ),
                    None => lines.push(
                        "Waiting for the PC: plug in the cable and run iphone-mic.".into(),
                    ),
                }
                if ivars.wifi.get() {
                    match server::wifi_address() {
                        Some(ip) => lines.push(format!(
                            "Wi-Fi: {ip}:{} (anyone on this network can connect)",
                            iphone_mic_protocol::DEFAULT_PORT
                        )),
                        None => lines.push("Wi-Fi: not connected".into()),
                    }
                }
            }
            Mode::Jack => lines.push(
                "Mic is playing to the headphone jack. Use a 3-pole (TRS) cable into \
                 line-in; keep the phone volume low."
                    .into(),
            ),
            Mode::Bluetooth => lines.push(
                "Mic is playing to Bluetooth. Pair the PC as a speaker (A2DP) and pick it \
                 in Control Center; expect ~200 ms delay."
                    .into(),
            ),
        }
        if ivars.camera_on.get() {
            lines.push(panel::status(&ivars.camera.hub, REFRESH_SECS));
        }
        label.setText(Some(&NSString::from_str(&lines.join("\n"))));
    }
}

/// Which edge is up, from gravity in the phone's axes. `None` while it lies
/// flat or is held at an angle, where the last answer should stay.
fn which_way_up(x: f64, y: f64) -> Option<Rotation> {
    if x.abs().max(y.abs()) < 0.5 || (x.abs() - y.abs()).abs() < 0.2 {
        return None;
    }
    Some(match (x.abs() > y.abs(), x < 0.0, y < 0.0) {
        (true, true, _) => Rotation::LandscapeLeft,
        (true, false, _) => Rotation::LandscapeRight,
        (false, _, true) => Rotation::Portrait,
        (false, _, false) => Rotation::UpsideDown,
    })
}

pub fn run() {
    let mtm = MainThreadMarker::new().expect("main thread");
    let delegate = NSString::from_class(AppDelegate::class());
    UIApplication::main(None, Some(&delegate), mtm);
}
