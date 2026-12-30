//! Watches for user input and takes the screenshots.
//!
//! KDE:   ext-idle-notify (Wayland) + org.kde.KWin.ScreenShot2 (D-Bus)
//! GNOME: org.gnome.Mutter.IdleMonitor + org.gnome.Mutter.ScreenCast (D-Bus, frame via PipeWire)

use crate::{App, now};
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, pipe};
use std::os::fd::AsFd;
use std::sync::atomic::Ordering::Relaxed;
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
    let mut last_unwanted = 0;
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
        // A pause leaves no trace, not even that there was input.
        if app.paused_until().is_some() {
            last_input = now();
            last_unwanted = last_input;
            continue;
        }
        if input > last_input {
            last_input = input;
            app.with_db(|db| db.touch_activity(input)).transpose()?;
        }
        // Looking through the history is input too, but not something to record.
        if app.viewing_until.load(Relaxed) > now() {
            last_unwanted = now();
        }
        if last_input <= last_shot.max(last_unwanted) || now() - last_shot < settings.interval_secs
        {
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
            // That took a moment, so these may show what the pause was meant for.
            if app.paused_until().is_some() {
                continue;
            }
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
                app.with_db(|db| db.delete_between(0, ts - settings.keep_days * 86400))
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
        let order = match field("format")? {
            4..=6 => [2, 1, 0],   // (A)RGB32, little endian
            16..=18 => [0, 1, 2], // RGB(A/X)8888
            f => bail!("KWin sent an unknown pixel format {f}"),
        };
        let rgb = rgb(&data, width, height, stride, order)?;
        images.push(Image { width, height, rgb });
    }
    Ok(images)
}

/// Drops the padding and the fourth channel. `order` says where red, green and blue are.
pub fn rgb(
    data: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    order: [usize; 3],
) -> Result<Vec<u8>> {
    let (row, height) = (width as usize * 4, height as usize);
    ensure!(
        row > 0 && stride >= row && data.len() >= stride * height,
        "The desktop sent a truncated image"
    );
    Ok(data
        .chunks_exact(stride)
        .take(height)
        .flat_map(|line| line[..row].as_chunks::<4>().0)
        .flat_map(|p| order.map(|i| p[i]))
        .collect())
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
        let (width, height, rgb) = crate::screencast::frame(node).await?;
        images.push(Image { width, height, rgb });
    }
    Ok(images)
}

#[test]
fn rgb_drops_padding_and_reorders() {
    let bgrx = [
        3, 2, 1, 0, 6, 5, 4, 0, 99, 99, 99, 99, 9, 8, 7, 0, 12, 11, 10, 0, 99, 99, 99, 99,
    ];
    let expected: Vec<u8> = (1..=12).collect();
    assert_eq!(rgb(&bgrx, 2, 2, 12, [2, 1, 0]).unwrap(), expected);
    assert!(rgb(&bgrx, 2, 3, 12, [2, 1, 0]).is_err());
}
