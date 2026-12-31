//! The still picture an app gets while there is no live one: it says what is
//! missing, right where the user is looking.

use super::decode::{named, output_caps, packed_i420};
use super::v4l2::frame_len;
use anyhow::{anyhow, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSink;
use iphone_mic_protocol::video::Config;

pub fn render(text: &str, config: &Config) -> Vec<u8> {
    draw(text, config).unwrap_or_else(|e| {
        log::warn!("can't draw the camera's status card: {e:#}");
        blank(config)
    })
}

/// Dark grey, limited range.
fn blank(config: &Config) -> Vec<u8> {
    let luma = config.width as usize * config.height as usize;
    let mut frame = vec![128u8; frame_len(config)];
    frame[..luma].fill(40);
    frame
}

fn draw(text: &str, config: &Config) -> Result<Vec<u8>> {
    gst::init()?;
    let caps = output_caps(config);
    let pipeline = gst::parse::launch(&format!(
        "videotestsrc num-buffers=1 pattern=solid-color foreground-color=0xff1c1f24 \
         ! {caps},framerate=1/1 \
         ! textoverlay name=text valignment=center halignment=center line-alignment=center \
             font-desc=\"Sans 20\" draw-shadow=false draw-outline=false \
         ! {caps} ! appsink name=sink sync=false"
    ))?
    .downcast::<gst::Pipeline>()
    .map_err(|_| anyhow!("not a pipeline"))?;
    named::<gst::Element>(&pipeline, "text")?.set_property("text", text);
    let sink = named::<AppSink>(&pipeline, "sink")?;
    pipeline.set_state(gst::State::Playing)?;
    let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(5));
    let _ = pipeline.set_state(gst::State::Null);
    let frame = packed_i420(&sample.context("no picture")?).context("unusable picture")?;
    if frame.len() != frame_len(config) {
        return Err(anyhow!("picture of {} bytes", frame.len()));
    }
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_text() {
        let config = Config { width: 640, height: 360, fps: 30, kbps: 1000 };
        let frame = draw("Open iPhone Mic", &config).unwrap();
        assert_eq!(frame.len(), frame_len(&config));
        let luma = &frame[..640 * 360];
        assert!(luma[0] < 60, "dark background, got {}", luma[0]);
        assert!(luma.iter().any(|&y| y > 180), "no text drawn");
        assert_eq!(blank(&config).len(), frame.len());
    }
}
