//! H.264 from the phone to I420 frames of the webcam's fixed size. The phone
//! may turn, change lens or lower its resolution at any keyframe; whatever it
//! sends is scaled to fit, with black bars where the shape differs.

use anyhow::{anyhow, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc};
use gstreamer_video::{VideoFrameExt, VideoFrameRef, VideoInfo};
use iphone_mic_protocol::video::{Config, Frame};

/// Encoded frames waiting to be decoded before we skip ahead: late video is
/// worse than a short freeze.
const MAX_QUEUED: u64 = 6;

pub struct Decoder {
    pipeline: gst::Pipeline,
    src: AppSrc,
    /// Dropping frames until the next one that needs no earlier frame.
    skipping: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Pushed {
    Queued,
    Skipped,
    /// Skipped, and this is the first one: ask the phone for a keyframe.
    NeedKeyframe,
}

/// `gst` caps of the webcam's frames.
pub fn output_caps(c: &Config) -> String {
    format!(
        "video/x-raw,format=I420,width={},height={},pixel-aspect-ratio=1/1,colorimetry=bt709",
        c.width, c.height
    )
}

impl Decoder {
    pub fn new(config: &Config, on_frame: impl Fn(Vec<u8>) + Send + 'static) -> Result<Decoder> {
        gst::init()?;
        let pipeline = gst::parse::launch(&format!(
            "appsrc name=src is-live=true do-timestamp=true format=time \
               caps=video/x-h264,stream-format=byte-stream,alignment=au \
             ! avdec_h264 max-threads=1 qos=false \
             ! videoconvertscale add-borders=true n-threads=2 \
             ! {} \
             ! appsink name=sink sync=false max-buffers=1 drop=true",
            output_caps(config)
        ))
        .context("building the decoder (are the GStreamer base and libav plugins installed?)")?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
        let src = named::<AppSrc>(&pipeline, "src")?;
        named::<AppSink>(&pipeline, "sink")?.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    on_frame(packed_i420(&sample).ok_or(gst::FlowError::NotNegotiated)?);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        pipeline.set_state(gst::State::Playing).context("starting the decoder")?;
        Ok(Decoder { pipeline, src, skipping: true })
    }

    pub fn push(&mut self, frame: Frame) -> Result<Pushed> {
        if let Some(message) =
            self.pipeline.bus().and_then(|b| b.pop_filtered(&[gst::MessageType::Error]))
        {
            if let gst::MessageView::Error(e) = message.view() {
                return Err(anyhow!("decoding: {}", e.error()));
            }
        }
        if frame.keyframe {
            self.skipping = false;
        } else if self.skipping {
            return Ok(Pushed::Skipped);
        } else if self.src.current_level_buffers() > MAX_QUEUED {
            self.skipping = true;
            return Ok(Pushed::NeedKeyframe);
        }
        self.src
            .push_buffer(gst::Buffer::from_slice(frame.data))
            .map_err(|e| anyhow!("decoding: {e}"))?;
        Ok(Pushed::Queued)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

pub fn named<T: IsA<gst::Element>>(pipeline: &gst::Pipeline, name: &str) -> Result<T> {
    pipeline
        .by_name(name)
        .and_then(|e| e.downcast::<T>().ok())
        .with_context(|| format!("no element '{name}'"))
}

/// The frame's planes back to back without row padding, as V4L2 wants them.
pub fn packed_i420(sample: &gst::Sample) -> Option<Vec<u8>> {
    let info = VideoInfo::from_caps(sample.caps()?).ok()?;
    let frame = VideoFrameRef::from_buffer_ref_readable(sample.buffer()?, &info).ok()?;
    let mut out = Vec::with_capacity(info.width() as usize * info.height() as usize * 3 / 2);
    for plane in 0..3 {
        let (w, h) = (frame.comp_width(plane) as usize, frame.comp_height(plane) as usize);
        let stride = frame.plane_stride()[plane as usize] as usize;
        let data = frame.plane_data(plane).ok()?;
        for row in data.chunks(stride).take(h) {
            out.extend_from_slice(row.get(..w)?);
        }
    }
    Some(out)
}
