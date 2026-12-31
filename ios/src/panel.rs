//! The camera's part of the screen: the switch, and below it, while the switch
//! is on, lenses, preview and buttons. Laid out by hand, down to the SE's
//! 320x568 points.
//!
//! UIScreen.mainScreen is deprecated for the same reason as in `app`: what
//! replaces it needs scenes.
#![allow(deprecated)]

use crate::camera::{Camera, Command, Hub};
use iphone_mic_protocol::video::{Lens, Paused};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{sel, MainThreadMarker, MainThreadOnly};
use objc2_av_foundation::{AVCaptureVideoPreviewLayer, AVLayerVideoGravityResizeAspect};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSArray, NSString};
use objc2_ui_kit::{
    UIButton, UIButtonType, UIColor, UIControlEvents, UIControlState, UIFont, UILabel, UIScreen,
    UISegmentedControl, UISwitch, UITapGestureRecognizer, UIView,
};
use std::cell::{Cell, RefCell};

const GAP: f64 = 8.0;
const ROW: f64 = 32.0;

fn lens_label(lens: Lens) -> &'static str {
    match lens {
        Lens::Front => "Front",
        Lens::Wide => "1x",
        Lens::UltraWide => "0.5x",
        Lens::Tele => "Tele",
    }
}

pub struct Panel {
    /// Everything that shows only while the camera is on.
    details: Retained<UIView>,
    lenses: Retained<UISegmentedControl>,
    shown_lenses: RefCell<Vec<Lens>>,
    preview: Retained<UIView>,
    layer: Retained<AVCaptureVideoPreviewLayer>,
    torch: Retained<UIButton>,
    focus: Retained<UIButton>,
    /// A black cover, to save the screen while the phone sits on a stand.
    cover: Retained<UIView>,
    brightness: Cell<Option<f64>>,
}

impl Panel {
    /// Adds the switch at `top` and the rest between it and `bottom`. The
    /// actions go to `target`: cameraChanged:, lensChanged:, torchTapped:,
    /// focusTapped:, dimTapped:, previewTapped: and coverTapped:.
    pub fn new(
        mtm: MainThreadMarker,
        view: &UIView,
        target: &AnyObject,
        camera: &Camera,
        on: bool,
        top: f64,
        bottom: f64,
    ) -> Panel {
        let screen = view.bounds();
        let width = screen.size.width - 32.0;
        let rect = |x, y, w, h| CGRect::new(CGPoint::new(x, y), CGSize::new(w, h));

        let label = UILabel::initWithFrame(UILabel::alloc(mtm), rect(16.0, top, width, 31.0));
        label.setText(Some(&NSString::from_str("Camera")));
        // SAFETY: plain property setters.
        unsafe {
            label.setFont(Some(&UIFont::systemFontOfSize(17.0)));
            label.setTextColor(Some(&UIColor::whiteColor()));
        }
        view.addSubview(&label);
        let switch = UISwitch::initWithFrame(
            UISwitch::alloc(mtm),
            rect(16.0 + width - 51.0, top, 51.0, 31.0),
        );
        switch.setOn(on);
        // SAFETY: the target implements the action with a matching sender.
        unsafe {
            switch.addTarget_action_forControlEvents(
                Some(target),
                sel!(cameraChanged:),
                UIControlEvents::ValueChanged,
            );
        }
        view.addSubview(&switch);

        let top = top + 31.0 + GAP;
        let height = bottom - top;
        let details = UIView::initWithFrame(UIView::alloc(mtm), rect(16.0, top, width, height));
        details.setHidden(!on);
        view.addSubview(&details);

        let empty = NSArray::<AnyObject>::new();
        // SAFETY: an empty array has no items of a wrong type.
        let lenses = unsafe {
            UISegmentedControl::initWithItems(UISegmentedControl::alloc(mtm), Some(&empty))
        };
        lenses.setFrame(rect(0.0, 0.0, width, ROW));
        // SAFETY: as for the switch.
        unsafe {
            lenses.addTarget_action_forControlEvents(
                Some(target),
                sel!(lensChanged:),
                UIControlEvents::ValueChanged,
            );
        }
        details.addSubview(&lenses);

        let preview_height = height - 2.0 * (ROW + GAP);
        let preview = UIView::initWithFrame(
            UIView::alloc(mtm),
            rect(0.0, ROW + GAP, width, preview_height),
        );
        preview.setBackgroundColor(Some(&UIColor::darkGrayColor()));
        preview.setClipsToBounds(true);
        // SAFETY: the session is configured on the camera thread; showing it in
        // a layer here is the use AVFoundation has in mind.
        let layer = unsafe {
            let layer = AVCaptureVideoPreviewLayer::layerWithSession(&camera.session);
            if let Some(gravity) = AVLayerVideoGravityResizeAspect {
                layer.setVideoGravity(gravity);
            }
            layer
        };
        layer.setFrame(rect(0.0, 0.0, width, preview_height));
        preview.layer().setCornerRadius(8.0);
        preview.layer().addSublayer(&layer);
        add_tap(mtm, &preview, target, sel!(previewTapped:));
        details.addSubview(&preview);

        let third = (width - 2.0 * GAP) / 3.0;
        let button = |i: f64, title: &str, action: Sel| {
            let b = UIButton::buttonWithType(UIButtonType::System, mtm);
            b.setFrame(rect(i * (third + GAP), height - ROW, third, ROW));
            b.setTitle_forState(Some(&NSString::from_str(title)), UIControlState::Normal);
            b.setBackgroundColor(Some(&UIColor::darkGrayColor()));
            b.setTitleColor_forState(Some(&UIColor::whiteColor()), UIControlState::Normal);
            b.setTitleColor_forState(Some(&UIColor::grayColor()), UIControlState::Disabled);
            b.layer().setCornerRadius(8.0);
            // SAFETY: as for the switch.
            unsafe {
                b.addTarget_action_forControlEvents(
                    Some(target),
                    action,
                    UIControlEvents::TouchUpInside,
                );
            }
            details.addSubview(&b);
            b
        };
        let torch = button(0.0, "Light", sel!(torchTapped:));
        let focus = button(1.0, "Lock focus", sel!(focusTapped:));
        button(2.0, "Dim screen", sel!(dimTapped:));

        let cover = UIView::initWithFrame(UIView::alloc(mtm), screen);
        cover.setBackgroundColor(Some(&UIColor::blackColor()));
        cover.setHidden(true);
        add_tap(mtm, &cover, target, sel!(coverTapped:));
        view.addSubview(&cover);

        Panel {
            details,
            lenses,
            shown_lenses: RefCell::new(Vec::new()),
            preview,
            layer,
            torch,
            focus,
            cover,
            brightness: Cell::new(None),
        }
    }

    pub fn set_on(&self, on: bool) {
        self.details.setHidden(!on);
    }

    pub fn selected_lens(&self) -> Option<Lens> {
        let i = usize::try_from(self.lenses.selectedSegmentIndex()).ok()?;
        self.shown_lenses.borrow().get(i).copied()
    }

    /// A tap on the preview as a point of the camera's picture.
    pub fn focus_command(&self, tap: &UITapGestureRecognizer) -> Command {
        let at = tap.locationInView(Some(&self.preview));
        // SAFETY: plain conversion; the layer fills the preview view.
        let p = unsafe { self.layer.captureDevicePointOfInterestForPoint(at) };
        Command::FocusAt(p.x.clamp(0.0, 1.0), p.y.clamp(0.0, 1.0))
    }

    /// Blacks the screen out, or brings it back.
    pub fn dim(&self, mtm: MainThreadMarker, on: bool) {
        let screen = UIScreen::mainScreen(mtm);
        if on {
            if self.brightness.get().is_none() {
                self.brightness.set(Some(screen.brightness()));
            }
            screen.setBrightness(0.0);
        } else if let Some(before) = self.brightness.take() {
            screen.setBrightness(before);
        }
        self.cover.setHidden(!on);
    }

    /// Follows the camera: the computer can change all of this too.
    pub fn refresh(&self, hub: &Hub) {
        let state = hub.state();
        let available: Vec<Lens> =
            Lens::ALL.into_iter().filter(|l| state.lenses.contains(*l)).collect();
        if *self.shown_lenses.borrow() != available {
            self.lenses.removeAllSegments();
            for (i, lens) in available.iter().enumerate() {
                let title = NSString::from_str(lens_label(*lens));
                self.lenses.insertSegmentWithTitle_atIndex_animated(Some(&title), i, false);
            }
            self.shown_lenses.replace(available);
        }
        let selected = self.shown_lenses.borrow().iter().position(|l| *l == state.lens);
        if let Some(i) = selected {
            if self.lenses.selectedSegmentIndex() != i as isize {
                self.lenses.setSelectedSegmentIndex(i as isize);
            }
        }
        self.torch.setEnabled(state.has_torch);
        set_title(&self.torch, if state.torch { "Light off" } else { "Light" });
        set_title(&self.focus, if state.focus_lock { "Unlock" } else { "Lock focus" });
    }
}

fn set_title(button: &UIButton, title: &str) {
    button.setTitle_forState(Some(&NSString::from_str(title)), UIControlState::Normal);
}

fn add_tap(mtm: MainThreadMarker, view: &UIView, target: &AnyObject, action: Sel) {
    // SAFETY: the target implements the action with a recognizer as sender.
    let tap = unsafe {
        UITapGestureRecognizer::initWithTarget_action(
            UITapGestureRecognizer::alloc(mtm),
            Some(target),
            Some(action),
        )
    };
    view.addGestureRecognizer(&tap);
}

/// The camera's line in the status text.
pub fn status(hub: &Hub, seconds: f64) -> String {
    let state = hub.state();
    let (sent, skipped) = hub.take_counts();
    if let Some(e) = hub.error() {
        return format!("Camera error: {e}");
    }
    match (state.paused, hub.config()) {
        (Paused::NoPermission, _) => {
            "Camera: not allowed. Turn it on in Settings > Privacy > Camera.".into()
        }
        (Paused::InUse, _) => "Camera: another app is using it.".into(),
        (Paused::TooHot, _) => "Camera: paused, the phone is too hot.".into(),
        (Paused::Failed, _) => "Camera: failed, trying again…".into(),
        (_, None) => "Camera: ready. It films only while an app on the PC watches.".into(),
        (_, Some(c)) => {
            let fps = sent as f64 / seconds.max(0.1);
            let slow = if skipped > 0 { ", link is slow" } else { "" };
            format!("Camera: live, {}x{}, {fps:.0} fps{slow}", c.width, c.height)
        }
    }
}
