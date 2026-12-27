//! Watches for user input and takes the screenshots.
//!
//! KDE:   ext-idle-notify (Wayland) + org.kde.KWin.ScreenShot2 (D-Bus)
//! GNOME: org.gnome.Mutter.IdleMonitor + org.gnome.Mutter.ScreenCast (D-Bus, frame via PipeWire)

use crate::{App, now};
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, Write, pipe};
use std::os::fd::AsFd;
use std::process::{Command, Stdio};
use std::time::Duration;
use wayland_client::protocol::{wl_output, wl_registry, wl_seat};
use wayland_client::{Connection as Wayland, Dispatch, Proxy as _, QueueHandle, delegate_noop};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1 as notification, ext_idle_notifier_v1::ExtIdleNotifierV1,
};
use zbus::{Connection as Bus, Fd, OwnedObjectPath, OwnedVariant, Proxy, Variant};

/// KWin reports "idle" after this much time without input.
const IDLE_MS: u32 = 1000;
/// Good enough for OCR and for reading small text, at about a third of the size of quality 90.
const WEBP_QUALITY: f32 = 60.0;

#[derive(Clone, Copy)]
enum Desktop {
    Kde,
    Gnome,
}

struct Image {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

pub async fn run(app: &App) {
    loop {
        if let Err(e) = record(app).await {
            app.report("recorder", Some(e));
        }
        // The compositor may be restarting.
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn record(app: &App) -> Result<()> {
    let desktop = match std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default() {
        d if d.contains("KDE") => Desktop::Kde,
        d if d.contains("GNOME") => Desktop::Gnome,
        d => bail!("Unsupported desktop {d:?}, only KDE Plasma and GNOME on Wayland work"),
    };
    let bus = Bus::session().await?;
    let wayland = Wayland::connect_to_env().context("No Wayland session")?;
    let mut queue = wayland.new_event_queue();
    let qh = queue.handle();
    wayland.display().get_registry(&qh, ());
    let mut screen = Session {
        active: true,
        ..Default::default()
    };
    queue.roundtrip(&mut screen)?;
    if let Desktop::Kde = desktop {
        let notifier = screen
            .notifier
            .as_ref()
            .context("KWin lacks ext-idle-notify, needs Plasma 6")?;
        let seat = screen.seat.as_ref().context("No Wayland seat")?;
        // Version 1 also counts "a video is playing" as activity; version 2 is input only.
        if notifier.version() >= 2 {
            notifier.get_input_idle_notification(IDLE_MS, seat, &qh, ());
        } else {
            notifier.get_idle_notification(IDLE_MS, seat, &qh, ());
        }
    }

    let mut last_input = 0;
    let mut last_shot = 0;
    let mut last_hash = HashMap::new();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        queue.roundtrip(&mut screen)?;
        let input = match desktop {
            Desktop::Kde if screen.active => now(),
            Desktop::Kde => screen.last_input,
            Desktop::Gnome => now() - mutter_idle_ms(&bus).await? as i64 / 1000,
        };
        let Some(settings) = app.with_db(|db| db.settings()).transpose()? else {
            last_hash.clear(); // locked
            continue;
        };
        if input > last_input {
            last_input = input;
            app.with_db(|db| db.touch_activity(input)).transpose()?;
        }
        if last_input <= last_shot || now() - last_shot < settings.interval_secs {
            continue;
        }
        if !screen_locked(&bus, desktop).await {
            let names: Vec<_> = screen
                .outputs
                .values()
                .filter_map(|(_, name)| name.clone())
                .collect();
            let ts = now();
            let images = match desktop {
                Desktop::Kde => kwin_capture(&bus, &names).await?,
                Desktop::Gnome => mutter_capture(&bus, &names).await?,
            };
            for (name, image) in names.iter().zip(images) {
                // ponytail: exact match only, so a ticking panel clock stores a new copy.
                // Compare with a tolerance if idle second screens take up too much space.
                let mut hasher = DefaultHasher::new();
                image.rgb.hash(&mut hasher);
                if last_hash.insert(name.clone(), hasher.finish()) == Some(hasher.finish()) {
                    continue;
                }
                let webp = webp::Encoder::from_rgb(&image.rgb, image.width, image.height)
                    .encode_simple(false, WEBP_QUALITY)
                    .map_err(|e| anyhow::anyhow!("WebP encoding failed: {e:?}"))?;
                app.with_db(|db| db.add_shot(ts, name, &webp)).transpose()?;
            }
            if settings.keep_days > 0 {
                app.with_db(|db| db.delete_before(ts - settings.keep_days * 86400))
                    .transpose()?;
            }
            app.report("recorder", None);
        }
        // Taken after the capture: events that queued up meanwhile must not trigger another one.
        last_shot = now();
    }
}

// ---- Wayland: screens, and input activity on KDE ----

#[derive(Default)]
struct Session {
    seat: Option<wl_seat::WlSeat>,
    notifier: Option<ExtIdleNotifierV1>,
    outputs: BTreeMap<u32, (wl_output::WlOutput, Option<String>)>,
    active: bool,
    last_input: i64,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Session {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Wayland,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_seat" => state.seat = Some(registry.bind(name, 1, qh, ())),
                "ext_idle_notifier_v1" => {
                    state.notifier = Some(registry.bind(name, version.min(2), qh, ()))
                }
                "wl_output" => {
                    let output = registry.bind(name, version.min(4), qh, name);
                    state.outputs.insert(name, (output, None));
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs.remove(&name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Session {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Wayland,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(output) = state.outputs.get_mut(global)
        {
            output.1 = Some(name);
        }
    }
}

impl Dispatch<notification::ExtIdleNotificationV1, ()> for Session {
    fn event(
        state: &mut Self,
        _: &notification::ExtIdleNotificationV1,
        event: notification::Event,
        _: &(),
        _: &Wayland,
        _: &QueueHandle<Self>,
    ) {
        state.active = matches!(event, notification::Event::Resumed);
        if !state.active {
            state.last_input = now() - IDLE_MS as i64 / 1000;
        }
    }
}

delegate_noop!(Session: ignore wl_seat::WlSeat);
delegate_noop!(Session: ignore ExtIdleNotifierV1);

// ---- D-Bus ----

/// Desktops without a lock screen (GNOME without GDM, for example) don't answer, so record there.
async fn screen_locked(bus: &Bus, desktop: Desktop) -> bool {
    let (name, path) = match desktop {
        Desktop::Kde => (
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
        ),
        Desktop::Gnome => ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver"),
    };
    let Ok(screensaver) = Proxy::new(bus, name, path, name).await else {
        return false;
    };
    screensaver.call("GetActive", &()).await.unwrap_or(false)
}

async fn kwin_capture(bus: &Bus, screens: &[String]) -> Result<Vec<Image>> {
    let name = "org.kde.KWin.ScreenShot2";
    let kwin = Proxy::new(bus, name, "/org/kde/KWin/ScreenShot2", name).await?;
    let mut images = vec![];
    for screen in screens {
        let (mut reader, writer) = pipe()?;
        let options = HashMap::from([("native-resolution", Variant::from(true))]);
        let reply: HashMap<String, OwnedVariant> = kwin
            .call(
                "CaptureScreen",
                &(screen, options, Fd::from(writer.as_fd())),
            )
            .await
            .context("KWin refused the screenshot, was install.sh run?")?;
        drop(writer); // otherwise the read below never ends
        let mut data = vec![];
        reader.read_to_end(&mut data)?;

        let field = |key| -> Result<u32> {
            Ok(reply
                .get(key)
                .with_context(|| format!("KWin sent no {key}"))?
                .try_into()?)
        };
        let (width, height, stride) =
            (field("width")?, field("height")?, field("stride")? as usize);
        // QImage::Format, all 32 bits per pixel
        let [r, g, b] = match field("format")? {
            4..=6 => [2, 1, 0],   // (A)RGB32, little endian
            16..=18 => [0, 1, 2], // RGB(A/X)8888
            f => bail!("KWin sent an unknown pixel format {f}"),
        };
        let row = width as usize * 4;
        ensure!(
            row > 0 && stride >= row && data.len() >= stride * height as usize,
            "KWin sent a truncated image"
        );
        let rgb = data
            .chunks_exact(stride)
            .take(height as usize)
            .flat_map(|line| line[..row].as_chunks::<4>().0)
            .flat_map(|p| [p[r], p[g], p[b]])
            .collect();
        images.push(Image { width, height, rgb });
    }
    Ok(images)
}

async fn mutter_idle_ms(bus: &Bus) -> Result<u64> {
    let name = "org.gnome.Mutter.IdleMonitor";
    let monitor = Proxy::new(bus, name, "/org/gnome/Mutter/IdleMonitor/Core", name).await?;
    Ok(monitor.call("GetIdletime", &()).await?)
}

async fn mutter_capture(bus: &Bus, screens: &[String]) -> Result<Vec<Image>> {
    let name = "org.gnome.Mutter.ScreenCast";
    let cast = Proxy::new(bus, name, "/org/gnome/Mutter/ScreenCast", name).await?;
    let path: OwnedObjectPath = cast
        .call("CreateSession", &(HashMap::<&str, Variant>::new(),))
        .await?;
    let session = Proxy::new(bus, name, path, "org.gnome.Mutter.ScreenCast.Session").await?;
    let images = mutter_frames(bus, &session, screens).await;
    let _ = session.call::<_, _, ()>("Stop", &()).await;
    images
}

async fn mutter_frames(bus: &Bus, session: &Proxy<'_>, screens: &[String]) -> Result<Vec<Image>> {
    let mut streams = vec![];
    for screen in screens {
        let options = HashMap::from([("is-recording", Variant::from(true))]);
        let path: OwnedObjectPath = session.call("RecordMonitor", &(screen, options)).await?;
        let stream = Proxy::new(
            bus,
            "org.gnome.Mutter.ScreenCast",
            path,
            "org.gnome.Mutter.ScreenCast.Stream",
        )
        .await?;
        streams.push(stream.receive_signal("PipeWireStreamAdded").await?);
    }
    session.call::<_, _, ()>("Start", &()).await?;
    let mut images = vec![];
    for mut stream in streams {
        let added = tokio::time::timeout(Duration::from_secs(10), stream.next()).await;
        let node: u32 = added
            .ok()
            .flatten()
            .context("GNOME started no PipeWire stream")?
            .body()
            .deserialize()?;
        images.push(pipewire_frame(node).await?);
    }
    Ok(images)
}

/// Grabs one frame with GStreamer, which GNOME Shell already needs for its own screen recorder.
async fn pipewire_frame(node: u32) -> Result<Image> {
    let pipeline = format!(
        "pipewiresrc path={node} num-buffers=1 ! videoconvert ! video/x-raw,format=RGB \
         ! pngenc compression-level=1 ! fdsink fd=1"
    );
    let output = tokio::process::Command::new("gst-launch-1.0")
        .arg("-q")
        .args(pipeline.split_whitespace())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(15), output)
        .await
        .context("Timed out waiting for a frame from PipeWire")?
        .context("Cannot run gst-launch-1.0, is GStreamer installed?")?;
    ensure!(
        output.status.success(),
        "GStreamer: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );

    let mut png = png::Decoder::new(std::io::Cursor::new(output.stdout)).read_info()?;
    let mut rgb = vec![0; png.output_buffer_size().context("PNG too large")?];
    let info = png.next_frame(&mut rgb)?;
    Ok(Image {
        width: info.width,
        height: info.height,
        rgb,
    })
}

// ---- Text recognition ----

/// Works through screenshots without text, including those left over from an earlier run.
pub fn ocr_loop(app: &App) {
    loop {
        let wait = match ocr_next(app) {
            Ok(true) => 0,
            Ok(false) => 2,
            Err(e) => {
                app.report("ocr", Some(e));
                30
            }
        };
        std::thread::sleep(Duration::from_secs(wait));
    }
}

fn ocr_next(app: &App) -> Result<bool> {
    let job = app
        .with_db(|db| Ok((db.next_without_text()?, db.settings()?.ocr_langs)))
        .transpose()?;
    let Some((Some((id, image)), langs)) = job else {
        return Ok(false);
    };
    let mut tesseract = Command::new("tesseract")
        .args(["stdin", "stdout", "-l", &langs])
        .env("OMP_THREAD_LIMIT", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Cannot run tesseract, screenshots stay unsearchable until it is installed")?;
    let written = tesseract.stdin.take().unwrap().write_all(&image);
    let output = tesseract.wait_with_output()?;
    ensure!(
        output.status.success(),
        "tesseract: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    written?;
    app.with_db(|db| db.set_text(id, String::from_utf8_lossy(&output.stdout).trim()))
        .transpose()?;
    app.report("ocr", None);
    Ok(true)
}
