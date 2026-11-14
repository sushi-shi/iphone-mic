//! UIKit shell: a mode switcher, the "Allow Wi-Fi" switch and a status line, plus the glue that keeps
//! audio running across interruptions (calls, Siri) and route changes
//! (plugging the jack, Bluetooth connecting).
//!
//! Targets iOS 15 (the SE's last): the non-deprecated replacements for the
//! permission request (AVAudioApplication) and window setup (scenes) are iOS 17+
//! or need a scene manifest, so the older APIs are used on purpose.
#![allow(deprecated)]

use crate::audio::{self, Mode};
use crate::server::{self, Control, Feed, Status};
use block2::RcBlock;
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
use objc2_foundation::{
    NSArray, NSDictionary, NSNotification, NSNotificationCenter, NSObject, NSOperationQueue,
    NSNetService, NSObjectNSThreadPerformAdditions, NSString, NSTimer, NSUserDefaults,
};
use objc2_ui_kit::{
    NSTextAlignment, UIApplication, UIApplicationDelegate, UIColor, UIControlEvents, UIFont,
    UIDevice, UILabel, UIScreen, UISegmentedControl, UISwitch, UIViewController, UIWindow,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::ptr::NonNull;
use std::sync::mpsc::Sender;
use std::sync::Arc;

const MODE_KEY: &str = "mode";
const WIFI_KEY: &str = "wifi";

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
            self.update_advertising();
            self.refresh_status();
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

        let w = bounds.size.width;
        let rect = |y: f64, h: f64| CGRect::new(CGPoint::new(16.0, y), CGSize::new(w - 32.0, h));

        let title = UILabel::initWithFrame(UILabel::alloc(mtm), rect(60.0, 40.0));
        title.setText(Some(&NSString::from_str("iPhone Mic")));
        unsafe {
            title.setFont(Some(&UIFont::boldSystemFontOfSize(28.0)));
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
        modes.setFrame(rect(130.0, 36.0));
        modes.setSelectedSegmentIndex(Mode::ALL.iter().position(|m| *m == self.ivars().mode.get()).unwrap_or(0) as isize);
        unsafe {
            modes.addTarget_action_forControlEvents(
                Some(self),
                sel!(modeChanged:),
                UIControlEvents::ValueChanged,
            );
        }
        view.addSubview(&modes);

        let wifi_label = UILabel::initWithFrame(UILabel::alloc(mtm), rect(186.0, 31.0));
        wifi_label.setText(Some(&NSString::from_str("Allow Wi-Fi")));
        unsafe {
            wifi_label.setFont(Some(&UIFont::systemFontOfSize(17.0)));
            wifi_label.setTextColor(Some(&UIColor::whiteColor()));
        }
        view.addSubview(&wifi_label);
        // UISwitch has a fixed 51x31 size; pin it to the right edge.
        let wifi_switch = UISwitch::initWithFrame(
            UISwitch::alloc(mtm),
            CGRect::new(CGPoint::new(w - 16.0 - 51.0, 186.0), CGSize::new(51.0, 31.0)),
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

        let status = UILabel::initWithFrame(UILabel::alloc(mtm), rect(236.0, 300.0));
        status.setNumberOfLines(0);
        unsafe {
            status.setFont(Some(&UIFont::systemFontOfSize(16.0)));
            status.setTextColor(Some(&UIColor::lightGrayColor()));
        }
        view.addSubview(&status);
        let _ = self.ivars().status_label.set(status);

        window.setRootViewController(Some(&controller));
        window.makeKeyAndVisible();
        let _ = self.ivars().window.set(window);
    }

    /// (Re)starts audio in the current mode.
    fn restart(&self) {
        let ivars = self.ivars();
        // Stop first: the old engine must release the hardware.
        ivars.running.replace(None);
        let mode = ivars.mode.get();
        let (tx, rx) = rtrb::RingBuffer::new(48_000 * 2);
        let result = audio::start(mode, (mode == Mode::Usb).then_some(tx));
        match result {
            Ok(running) => {
                if mode == Mode::Usb {
                    if let Some(control) = ivars.control.get() {
                        let _ = control.send(Control::Feed(Feed { rx, sample_rate: running.sample_rate }));
                    }
                }
                ivars.running.replace(Some(running));
                ivars.last_error.replace(None);
            }
            Err(e) => {
                ivars.last_error.replace(Some(e));
            }
        }
        // The Wi-Fi switch only applies to the streaming mode.
        let streaming = mode == Mode::Usb;
        if let (Some(switch), Some(label)) = (ivars.wifi_switch.get(), ivars.wifi_label.get()) {
            switch.setHidden(!streaming);
            label.setHidden(!streaming);
        }
        self.update_advertising();
        self.refresh_status();
    }

    /// Advertise over Bonjour exactly while a Wi-Fi client could connect, so
    /// `iphone-mic --wifi` finds the phone without an address.
    fn update_advertising(&self) {
        let ivars = self.ivars();
        let wanted = ivars.wifi.get() && ivars.mode.get() == Mode::Usb;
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
        let block = RcBlock::new(move |_t: NonNull<NSTimer>| this.refresh_status());
        let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.5, true, &block) };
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
            (None, None) => lines.push("Waiting for microphone permission…".into()),
        }
        match mode {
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
        label.setText(Some(&NSString::from_str(&lines.join("\n\n"))));
    }
}

pub fn run() {
    let mtm = MainThreadMarker::new().expect("main thread");
    let delegate = NSString::from_class(AppDelegate::class());
    UIApplication::main(None, Some(&delegate), mtm);
}
