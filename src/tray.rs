//! The icon in the system tray. It shows whether something is being recorded and whether agents
//! have access. KDE has a tray, GNOME needs the AppIndicator extension for it.

use crate::{App, now, show_window, update};
use ksni::menu::{MenuItem, StandardItem};
use ksni::{Tray, TrayMethods};
use resvg::{tiny_skia, usvg};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

const LOGO: &str = include_str!("../assets/logo.svg");

struct Icon {
    app: Arc<App>,
    shown: Shown,
}

#[derive(Clone, PartialEq)]
struct Shown {
    recording: bool,
    problem: bool,
    /// Minutes that are left
    agents: i64,
    update: Option<String>,
}

impl Shown {
    fn now(app: &App) -> Self {
        let recording = app.with_db(|_| Ok(())).is_some();
        let seconds = app.mcp_until.load(Relaxed) - now();
        Shown {
            recording,
            problem: recording && app.problems.lock().unwrap().contains_key("recorder"),
            agents: (seconds.max(0) + 59) / 60,
            update: match app.updates.status() {
                update::Status::Available(version) => Some(version),
                _ => None,
            },
        }
    }

    fn text(&self) -> String {
        let recording = match (self.recording, self.problem) {
            (false, _) => "Locked, nothing is being recorded",
            (true, false) => "Recording",
            (true, true) => "Recording has a problem",
        };
        match self.agents {
            0 => recording.into(),
            minutes => format!("{recording}, agents can read for {minutes} more min"),
        }
    }
}

pub async fn run(app: Arc<App>) {
    let mut shown = Shown::now(&app);
    let icon = Icon {
        app: app.clone(),
        shown: shown.clone(),
    };
    // The panel may start later than this, or never.
    let handle = match icon.assume_sni_available(true).spawn().await {
        Ok(handle) => handle,
        Err(e) => return eprintln!("No tray icon: {e}"),
    };
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let now = Shown::now(&app);
        if now != shown {
            shown = now.clone();
            handle.update(|icon| icon.shown = now).await;
        }
    }
}

impl Tray for Icon {
    fn id(&self) -> String {
        "work-history".into()
    }

    fn title(&self) -> String {
        "Work History".into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.title(),
            description: self.shown.text(),
            ..Default::default()
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        [22, 44, 88]
            .into_iter()
            .map(|size| draw(size, self.shown.recording, self.shown.agents > 0))
            .collect()
    }

    fn activate(&mut self, _: i32, _: i32, token: Option<String>) {
        show_window(token);
    }

    // Everything here only takes access away, so it needs no password.
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let item = |label: String, action: fn(&App, Option<String>)| {
            MenuItem::from(StandardItem {
                label,
                activate: Box::new(move |icon: &mut Self, token| action(&icon.app, token)),
                ..Default::default()
            })
        };
        let mut menu = vec![
            MenuItem::from(StandardItem {
                label: self.shown.text(),
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Separator,
            item("Open Work History".into(), |_, token| show_window(token)),
        ];
        if let Some(version) = &self.shown.update {
            menu.push(item(
                format!("Update to version {version}…"),
                |_, token| show_window(token),
            ));
        }
        if self.shown.agents > 0 {
            menu.push(item("Switch off access for agents".into(), |app, _| {
                app.mcp_off()
            }));
        }
        if self.shown.recording {
            menu.push(item("Stop recording and lock".into(), |app, _| app.lock()));
        }
        menu
    }
}

/// The logo, grey while locked and with an orange dot while agents have access.
fn draw(size: u32, recording: bool, agents: bool) -> ksni::Icon {
    let dot =
        r##"<circle cx="100" cy="100" r="26" fill="#f97316" stroke="#fff" stroke-width="6"/>"##;
    let svg = match agents {
        true => LOGO.replace("</svg>", &format!("{dot}</svg>")),
        false => LOGO.into(),
    };
    let tree = usvg::Tree::from_str(&svg, &usvg::Options::default()).expect("the logo is valid");
    let mut image = tiny_skia::Pixmap::new(size, size).unwrap();
    let scale = size as f32 / tree.size().width();
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut image.as_mut(),
    );
    let argb = image.pixels().iter().flat_map(|pixel| {
        let c = pixel.demultiply();
        let (r, g, b, a) = (c.red(), c.green(), c.blue(), c.alpha());
        if recording {
            return [a, r, g, b];
        }
        let grey = ((r as u32 * 3 + g as u32 * 6 + b as u32) / 10) as u8;
        [a, grey, grey, grey]
    });
    ksni::Icon {
        width: size as i32,
        height: size as i32,
        data: argb.collect(),
    }
}

#[test]
fn icon_shows_the_state() {
    let pixel = |icon: &ksni::Icon, x: usize, y: usize| {
        let i = (y * icon.width as usize + x) * 4;
        <[u8; 4]>::try_from(&icon.data[i..i + 4]).unwrap()
    };
    let [recording, locked, agents] =
        [(true, false), (false, false), (true, true)].map(|(r, a)| draw(44, r, a));
    // The frame of the screen
    let [a, r, _, b] = pixel(&recording, 22, 5);
    assert!(a == 255 && b > r);
    let [a, r, g, b] = pixel(&locked, 22, 5);
    assert!(a == 255 && r == g && g == b);
    assert_eq!(pixel(&agents, 34, 34), [255, 0xf9, 0x73, 0x16]);
    assert_eq!(pixel(&recording, 0, 0)[0], 0);
}
