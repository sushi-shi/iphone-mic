//! The PipeWire side: a stream that registers as an `Audio/Source` node, so
//! apps list it as a microphone. PipeWire calls `process` on its realtime
//! thread whenever someone is recording from it.

use crate::jitter::Resampler;
use anyhow::Result;
use pipewire as pw;
use pw::{properties::properties, spa};
use spa::pod::Pod;

pub const RATE: u32 = 48_000;

pub struct Config {
    pub node_name: String,
    pub description: String,
}

pub fn run(cfg: &Config, mut resampler: Resampler) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;

    let stream = pw::stream::StreamRc::new(
        core,
        "iphone-mic",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Communication",
            *pw::keys::MEDIA_CLASS => "Audio/Source",
            *pw::keys::NODE_NAME => cfg.node_name.as_str(),
            *pw::keys::NODE_DESCRIPTION => cfg.description.as_str(),
            *pw::keys::AUDIO_CHANNELS => "1",
        },
    )?;

    let _listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested = buffer.requested() as usize;
            let datas = buffer.datas_mut();
            let data = &mut datas[0];
            let stride = std::mem::size_of::<f32>();
            let mut frames = 0;
            if let Some(bytes) = data.data() {
                let max = bytes.len() / stride;
                frames = if requested > 0 { requested.min(max) } else { max };
                // SAFETY: PipeWire buffers are suitably aligned for the
                // negotiated F32 format, and `frames * stride <= bytes.len()`.
                let samples = unsafe {
                    std::slice::from_raw_parts_mut(bytes.as_mut_ptr().cast::<f32>(), frames)
                };
                resampler.fill(samples);
            }
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as i32;
            *chunk.size_mut() = (frames * stride) as u32;
        })
        .register()?;

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(1);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    info.set_position(position);
    let format = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: info.into(),
        }),
    )?
    .0
    .into_inner();
    let mut params = [Pod::from_bytes(&format).expect("serialized format pod")];

    // No AUTOCONNECT: a source is linked by whoever records from it.
    stream.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    )?;

    log::info!("PipeWire source '{}' ready", cfg.description);
    mainloop.run();
    Ok(())
}
