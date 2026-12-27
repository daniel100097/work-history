//! Receives a single video frame from PipeWire, which is how GNOME hands out screenshots.

use anyhow::{Context, Result, bail, ensure};
use pipewire as pw;
use pw::properties::properties;
use pw::spa::buffer::ChunkFlags;
use pw::spa::param::ParamType;
use pw::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pw::spa::param::video::{VideoFormat, VideoInfoRaw};
use pw::spa::pod::{Pod, Value, object, property, serialize::PodSerializer};
use pw::spa::utils::{Direction, Fraction, Rectangle, SpaTypes};
use pw::stream::{StreamFlags, StreamState};
use std::cell::RefCell;
use std::io::Write;
use std::rc::Rc;
use std::time::Duration;

/// Width, height, RGB pixels
pub type Frame = (u32, u32, Vec<u8>);

pub async fn frame(node: u32) -> Result<Frame> {
    let output = tokio::process::Command::new("/proc/self/exe")
        .args(["frame", &node.to_string()])
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(15), output)
        .await
        .context("Timed out waiting for a frame from PipeWire")??;
    ensure!(
        output.status.success(),
        "PipeWire: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let (header, rgb) = output
        .stdout
        .split_first_chunk::<8>()
        .context("PipeWire sent no frame")?;
    let [width, height] =
        [&header[..4], &header[4..]].map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    Ok((width, height, rgb.to_vec()))
}

/// `work-history frame <node>`: writes the frame to stdout. In a process of its own, because
/// PipeWire wants its own event loop, and so that a crash or hang there does not end the recording.
pub fn child(node: u32) -> Result<()> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "work-history",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let result: Rc<RefCell<Option<Result<Frame>>>> = Rc::default();
    let done = {
        let (result, main_loop) = (result.clone(), main_loop.clone());
        move |r| {
            result.borrow_mut().get_or_insert(r);
            main_loop.quit();
        }
    };
    let failed = done.clone();
    let _listener = stream
        .add_local_listener_with_user_data(VideoInfoRaw::default())
        .state_changed(move |_, _, _, state| match state {
            StreamState::Error(e) => failed(Err(anyhow::anyhow!("{e}"))),
            StreamState::Unconnected => failed(Err(anyhow::anyhow!("the stream ended"))),
            _ => {}
        })
        .param_changed(|_, format, id, param| {
            if let Some(param) = param
                && id == ParamType::Format.as_raw()
            {
                // Without a format, the first frame reports the error.
                let _ = format.parse(param);
            }
        })
        .process(move |stream, format| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let chunk = data.chunk();
            // Mutter also sends buffers that only say that the pointer moved.
            if chunk.size() == 0 || chunk.flags().contains(ChunkFlags::CORRUPTED) {
                return;
            }
            let (offset, stride) = (chunk.offset() as usize, chunk.stride() as usize);
            let pixels = data.data().and_then(|d| d.get(offset..));
            done(
                pixels
                    .context("the frame is not mapped")
                    .and_then(|p| to_rgb(format, stride, p)),
            );
        })
        .register()?;

    let format = object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        property!(FormatProperties::MediaType, Id, MediaType::Video),
        property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 65535,
                height: 65535
            }
        ),
        property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 0, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );
    let format = PodSerializer::serialize(std::io::Cursor::new(vec![]), &Value::Object(format))?;
    let format = format.0.into_inner();
    stream.connect(
        Direction::Input,
        Some(node),
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut [Pod::from_bytes(&format).unwrap()],
    )?;
    main_loop.run();

    let (width, height, rgb) = result.take().context("no frame")??;
    let mut out = std::io::stdout().lock();
    out.write_all(&width.to_le_bytes())?;
    out.write_all(&height.to_le_bytes())?;
    Ok(out.write_all(&rgb)?)
}

fn to_rgb(format: &VideoInfoRaw, stride: usize, pixels: &[u8]) -> Result<Frame> {
    let order = match format.format() {
        VideoFormat::BGRx | VideoFormat::BGRA => [2, 1, 0],
        VideoFormat::RGBx | VideoFormat::RGBA => [0, 1, 2],
        f => bail!("unknown pixel format {f:?}"),
    };
    let (width, height) = (format.size().width, format.size().height);
    let rgb = crate::recorder::rgb(pixels, width, height, stride, order)?;
    Ok((width, height, rgb))
}
