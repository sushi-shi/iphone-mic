//! Hardware H.264 through VideoToolbox, set up for latency: no reordering, and
//! every picture comes out as soon as it's done.

use super::hub::Hub;
use iphone_mic_protocol::video::{avcc_to_annex_b, Config, Frame};
use objc2_core_foundation::{
    kCFBooleanFalse, kCFBooleanTrue, CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    kCMSampleAttachmentKey_NotSync, kCMTimeInvalid, kCMVideoCodecType_H264, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
};
use objc2_core_video::CVImageBuffer;
use objc2_video_toolbox::{
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_DataRateLimits, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_RealTime, kVTEncodeFrameOptionKey_ForceKeyFrame,
    kVTProfileLevel_H264_High_AutoLevel, VTCompressionSession, VTEncodeInfoFlags,
    VTSessionSetProperty,
};
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    /// From `Arc::into_raw`; the session's callback borrows it.
    hub: *const Hub,
    size: (usize, usize),
    config: Config,
}

impl Encoder {
    pub fn new(size: (usize, usize), config: Config, hub: Arc<Hub>) -> Result<Encoder, String> {
        let hub = Arc::into_raw(hub);
        let mut session: *mut VTCompressionSession = ptr::null_mut();
        // SAFETY: `hub` outlives the session, see Drop.
        let status = unsafe {
            VTCompressionSession::create(
                None,
                size.0 as i32,
                size.1 as i32,
                kCMVideoCodecType_H264,
                None,
                None,
                None,
                Some(on_encoded),
                hub as *mut c_void,
                NonNull::from(&mut session),
            )
        };
        let session = match NonNull::new(session) {
            // SAFETY: Create returns a session we own.
            Some(s) if status == 0 => unsafe { CFRetained::from_raw(s) },
            _ => {
                // SAFETY: undoes the into_raw above; no session borrows it.
                drop(unsafe { Arc::from_raw(hub) });
                return Err(format!("video encoder: error {status}"));
            }
        };
        let encoder = Encoder { session, hub, size, config };

        let bits = config.kbps as i64 * 1000;
        // At most 1.5 times the average in any second.
        let limits = CFArray::from_retained_objects(&[
            CFNumber::new_i64(bits / 8 * 3 / 2),
            CFNumber::new_i64(1),
        ]);
        // SAFETY: the statics are always present, and each value has the type
        // its property documents.
        unsafe {
            let yes = kCFBooleanTrue.unwrap();
            let no = kCFBooleanFalse.unwrap();
            encoder.set(kVTCompressionPropertyKey_RealTime, yes);
            encoder.set(kVTCompressionPropertyKey_AllowFrameReordering, no);
            encoder.set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel);
            encoder.set(kVTCompressionPropertyKey_AverageBitRate, &CFNumber::new_i64(bits));
            encoder.set(kVTCompressionPropertyKey_DataRateLimits, &limits);
            encoder.set(
                kVTCompressionPropertyKey_ExpectedFrameRate,
                &CFNumber::new_i32(config.fps as i32),
            );
            encoder.set(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, &CFNumber::new_i32(2));
            encoder.session.prepare_to_encode_frames();
        }
        Ok(encoder)
    }

    pub fn fits(&self, size: (usize, usize), config: &Config) -> bool {
        self.size == size && self.config == *config
    }

    /// # Safety
    /// `value` must be of the type `key` takes.
    unsafe fn set(&self, key: &CFString, value: &CFType) {
        // An encoder may not know a property; the defaults still work.
        let _ = unsafe { VTSessionSetProperty(&self.session, key, Some(value)) };
    }

    /// Queues one picture. The result goes to the hub from another thread.
    pub fn encode(&self, image: &CVImageBuffer, time: CMTime, keyframe: bool) -> Result<(), i32> {
        // SAFETY: the static is always present; the option takes a boolean.
        let options = keyframe.then(|| unsafe {
            CFDictionary::<CFString, CFType>::from_slices(
                &[kVTEncodeFrameOptionKey_ForceKeyFrame],
                &[kCFBooleanTrue.unwrap() as &CFType],
            )
        });
        let status = unsafe {
            self.session.encode_frame(
                image,
                time,
                kCMTimeInvalid,
                options.as_deref().map(|o| o.as_opaque()),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status == 0 { Ok(()) } else { Err(status) }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: once complete_frames and invalidate return, the callback can't
        // run any more, so its reference to the hub can go.
        unsafe {
            self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
            drop(Arc::from_raw(self.hub));
        }
    }
}

unsafe extern "C-unwind" fn on_encoded(
    hub: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: the pointer given to create(), alive as long as the session.
    let hub = unsafe { &*(hub as *const Hub) };
    let sample = if status == 0 { unsafe { sample.as_ref() } } else { None };
    match sample.and_then(to_frame) {
        Some(frame) => hub.push(frame),
        // Dropped by the encoder, or failed: the slot is free again.
        None => hub.release(),
    }
}

fn to_frame(sample: &CMSampleBuffer) -> Option<Frame> {
    let keyframe = is_keyframe(sample);
    let mut length_size = 4;
    let mut data = Vec::new();
    // SAFETY: all of these only read the sample, and the parameter sets live as
    // long as the format description, which is held across the copy.
    unsafe {
        let format = sample.format_description()?;
        let mut count = 0;
        let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            &format,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut count,
            &mut length_size,
        );
        if status != 0 {
            return None;
        }
        if keyframe {
            for i in 0..count {
                let (mut set, mut len) = (ptr::null(), 0);
                let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    &format,
                    i,
                    &mut set,
                    &mut len,
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                if status != 0 || set.is_null() {
                    return None;
                }
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(std::slice::from_raw_parts(set, len));
            }
        }
        let block = sample.data_buffer()?;
        let mut avcc = vec![0u8; block.data_length()];
        let to = NonNull::new(avcc.as_mut_ptr())?.cast();
        if avcc.is_empty() || block.copy_data_bytes(0, avcc.len(), to) != 0 {
            return None;
        }
        if !avcc_to_annex_b(&avcc, length_size as usize, &mut data) {
            return None;
        }
        let pts_us = (sample.presentation_time_stamp().seconds() * 1e6) as u64;
        Some(Frame { keyframe, pts_us, data })
    }
}

/// A sample is self-contained unless it's marked "not sync".
fn is_keyframe(sample: &CMSampleBuffer) -> bool {
    // SAFETY: CoreMedia documents an array of one dictionary per picture, whose
    // values for this key are booleans.
    unsafe {
        let Some(attachments) = sample.sample_attachments_array(false) else { return true };
        if attachments.count() == 0 {
            return true;
        }
        let Some(first) = (attachments.value_at_index(0) as *const CFDictionary).as_ref() else {
            return true;
        };
        let not_sync = first.value(kCMSampleAttachmentKey_NotSync as *const CFString as *const c_void);
        not_sync != kCFBooleanTrue.unwrap() as *const _ as *const c_void
    }
}
