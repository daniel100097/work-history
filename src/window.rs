//! The window: password, access for agents, settings, updates and the gallery. It runs as a process of its own
//! and holds nothing but what the recorder tells it.

use crate::control::{Client, Details, MAX_MCP_MINUTES, Request, State};
use crate::gallery::Gallery;
use crate::{random_hex, update};
use anyhow::{Context as _, Result, ensure};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::input::{Input, InputEvent, InputState, NumberInput};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, StyledExt as _, Theme, TitleBar, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::sync::Arc;
use std::time::Duration;

const NAME: &str = "Work History";
/// Offered when the password is entered to let agents in
const MCP_MINUTES: &str = "15";

pub fn open() -> Result<()> {
    // The password passes through here, so it must not end up in a core dump.
    let nothing = rustix::process::Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    rustix::process::setrlimit(rustix::process::Resource::Core, nothing)?;

    application().with_assets(assets::Assets).run(|cx| {
        init(cx);
        let bounds = Bounds::centered(None, size(px(960.), px(800.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(380.), px(300.))),
            app_id: Some("work-history".into()), // the name of the .desktop file, for the icon
            // KDE draws the title bar, GNOME leaves that to the program.
            window_decorations: Some(WindowDecorations::Server),
            titlebar: Some(TitlebarOptions {
                title: Some(NAME.into()),
                ..TitleBar::title_bar_options()
            }),
            ..TitleBar::window_options()
        };
        let window = open_window(options, cx, |window, cx| cx.new(|cx| View::new(window, cx)));
        cx.spawn(async move |_| {
            if let Err(e) = window.await {
                eprintln!("Cannot open a window: {e:#}");
                std::process::exit(1);
            }
        })
        .detach();
    });
    Ok(())
}

struct View {
    /// `None` while the recorder is not running.
    client: Option<Arc<Client>>,
    state: Option<State>,
    /// While it is on display
    gallery: Option<Entity<Gallery>>,
    error: Option<String>,
    busy: bool,
    password: Entity<InputState>,
    repeat: Entity<InputState>,
    minutes: Entity<InputState>,
    token: Entity<InputState>,
    interval: Entity<InputState>,
    keep_days: Entity<InputState>,
    languages: Entity<InputState>,
}

impl View {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Theme::sync_system_appearance(Some(window), cx);
        cx.observe_window_appearance(window, |_, window, cx| {
            Theme::sync_system_appearance(Some(window), cx)
        })
        .detach();

        let text = |window: &mut Window,
                    cx: &mut Context<Self>,
                    submit: fn(&mut Self, &mut Window, &mut Context<Self>),
                    build: fn(InputState) -> InputState| {
            let input = cx.new(|cx| build(InputState::new(window, cx)));
            cx.subscribe_in(&input, window, move |this, _, event, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    submit(this, window, cx)
                }
            })
            .detach();
            input
        };
        let view = View {
            client: None,
            state: None,
            gallery: None,
            error: None,
            busy: false,
            password: text(window, cx, Self::enter_password, |i| i.masked(true)),
            repeat: text(window, cx, Self::enter_password, |i| i.masked(true)),
            minutes: text(window, cx, Self::enter_password, |i| {
                i.default_value("0").min(0.).max(MAX_MCP_MINUTES as f64)
            }),
            token: text(window, cx, Self::save_token, |i| i),
            interval: text(window, cx, Self::save_settings, |i| i.min(5.).max(3600.)),
            keep_days: text(window, cx, Self::save_settings, |i| i.min(0.).max(36500.)),
            languages: text(window, cx, Self::save_settings, |i| i),
        };
        view.password
            .update(cx, |input, cx| input.focus(window, cx));
        Self::follow(window, cx);
        view
    }

    /// Keeps showing what the recorder does.
    fn follow(window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let (client, viewing) = this.update_in(cx, |this, window, _| {
                    let viewing = this.gallery.is_some() && window.is_window_active();
                    (this.client.clone(), viewing)
                })?;
                let reply = cx
                    .background_spawn(async move {
                        let client = match client {
                            Some(client) => client,
                            None => Arc::new(Client::connect().ok()?),
                        };
                        Some((client.clone(), client.call(&Request::State { viewing })))
                    })
                    .await;
                this.update_in(cx, |this, window, cx| match reply {
                    None => {}
                    Some((client, Ok(Ok(state)))) => {
                        this.client = Some(client);
                        this.show(state, false, window, cx);
                    }
                    Some((_, Ok(Err(e)))) => this.fail(e, cx),
                    // A newer window has taken over, or the recorder has ended. When that starts
                    // again, it opens a window.
                    Some((_, Err(_))) => cx.quit(),
                })?;
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
            #[allow(unreachable_code)]
            anyhow::Ok(())
        })
        .detach();
    }

    fn details(&self) -> Option<&Details> {
        self.state.as_ref()?.details.as_ref()
    }

    fn fail(&mut self, error: impl ToString, cx: &mut Context<Self>) {
        self.error = Some(error.to_string());
        cx.notify();
    }

    /// `reload` puts the saved settings into the fields. Otherwise that happens only after signing
    /// in, so that it does not overwrite what is being typed.
    fn show(&mut self, state: State, reload: bool, window: &mut Window, cx: &mut Context<Self>) {
        let was_signed_in = self.details().is_some();
        if was_signed_in != state.details.is_some() {
            let minutes = if was_signed_in { "0" } else { MCP_MINUTES };
            set(&self.minutes, minutes, window, cx);
        }
        if let Some(details) = &state.details
            && (reload || !was_signed_in)
        {
            let saved = &details.settings;
            set(&self.token, &saved.mcp_token, window, cx);
            set(&self.interval, &saved.interval_secs.to_string(), window, cx);
            set(&self.keep_days, &saved.keep_days.to_string(), window, cx);
            set(&self.languages, &saved.ocr_langs, window, cx);
        }
        if was_signed_in && state.details.is_none() {
            self.gallery = None; // nothing may stay visible
            self.password
                .update(cx, |input, cx| input.focus(window, cx));
        }
        self.state = Some(state);
        cx.notify();
    }

    fn send(&mut self, request: Request, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone().filter(|_| !self.busy) else {
            return;
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        let password = matches!(request, Request::Create { .. } | Request::Unlock { .. });
        let reload = matches!(request, Request::SaveSettings(_));
        let reply = cx.background_spawn(async move { client.call(&request) });
        cx.spawn_in(window, async move |this, cx| {
            let reply = reply.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match reply {
                    Ok(Ok(state)) => {
                        if password {
                            set(&this.password, "", window, cx);
                            set(&this.repeat, "", window, cx);
                        }
                        this.show(state, reload, window, cx);
                    }
                    Ok(Err(e)) => this.fail(e, cx),
                    Err(_) => cx.quit(),
                }
            })
        })
        .detach();
    }

    fn enter_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let password = self.password.read(cx).value().to_string();
        let request = match &self.state {
            Some(state) if !state.initialized => {
                if password != self.repeat.read(cx).value() {
                    return self.fail("The passwords do not match", cx);
                }
                Request::Create { password }
            }
            _ => match number(&self.minutes, "minutes", cx) {
                Ok(0) if self.details().is_some() => {
                    return self.fail("Enter for how many minutes agents get access", cx);
                }
                Ok(mcp_minutes) => Request::Unlock {
                    password,
                    mcp_minutes,
                },
                Err(e) => return self.fail(e, cx),
            },
        };
        self.send(request, window, cx);
    }

    fn save_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut settings) = self.details().map(|d| d.settings.clone()) else {
            return;
        };
        settings.mcp_token = self.token.read(cx).value().trim().into();
        self.send(Request::SaveSettings(settings), window, cx);
    }

    fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut settings) = self.details().map(|d| d.settings.clone()) else {
            return;
        };
        let numbers = number(&self.interval, "seconds", cx)
            .and_then(|interval| Ok((interval, number(&self.keep_days, "days", cx)?)));
        match numbers {
            Ok(numbers) => (settings.interval_secs, settings.keep_days) = numbers,
            Err(e) => return self.fail(e, cx),
        }
        settings.ocr_langs = self.languages.read(cx).value().trim().into();
        self.send(Request::SaveSettings(settings), window, cx);
    }

    fn select_tab(&mut self, tab: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.gallery = match (tab, &self.client) {
            (1, Some(client)) => {
                let client = client.clone();
                Some(cx.new(|cx| Gallery::new(client, window, cx)))
            }
            _ => None,
        };
        cx.notify();
    }

    fn start_recorder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        cx.notify();
        let started = cx.background_spawn(async {
            let started = std::process::Command::new("systemctl")
                .args(["--user", "start", "work-history"])
                .output()?;
            ensure!(
                started.status.success(),
                "It does not start. {}",
                String::from_utf8_lossy(&started.stderr).trim()
            );
            anyhow::Ok(())
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Err(e) = started.await {
                let _ = this.update(cx, |this, cx| this.fail(format!("{e:#}"), cx));
            }
        })
        .detach();
    }

    // ---- What it looks like ----

    /// A button that sends a request.
    fn button(
        &self,
        id: &'static str,
        label: &'static str,
        request: fn() -> Request,
        cx: &mut Context<Self>,
    ) -> Button {
        self.action(
            id,
            label,
            move |this, window, cx| this.send(request(), window, cx),
            cx,
        )
    }

    fn action(
        &self,
        id: &'static str,
        label: &'static str,
        run: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .label(label)
            .disabled(self.busy)
            .on_click(cx.listener(move |this, _, window, cx| run(this, window, cx)))
    }

    fn pause_button(&self, state: &State, cx: &mut Context<Self>) -> Button {
        match state.paused {
            true => self.button("resume", "Resume recording", || Request::Pause(false), cx),
            false => self.button("pause", "Pause recording", || Request::Pause(true), cx),
        }
    }

    fn password_section(&self, state: &State, cx: &mut Context<Self>) -> Div {
        let password = field(
            "Password",
            None,
            Input::new(&self.password).mask_toggle(),
            cx,
        );
        if !state.initialized {
            return section("Choose a password", cx)
                .child(dim(
                    "It encrypts everything that gets recorded. There is no way to recover it.",
                    cx,
                ))
                .child(password)
                .child(field("Repeat password", None, Input::new(&self.repeat), cx))
                .child(
                    h_flex().child(
                        self.action(
                            "create",
                            "Set password and start recording",
                            Self::enter_password,
                            cx,
                        )
                        .primary()
                        .loading(self.busy),
                    ),
                );
        }
        let minutes_left = self.details().map(|d| (d.mcp_seconds_left + 59) / 60);
        let (title, text, button) = match minutes_left {
            Some(0) => (
                "Agents have no access".into(),
                "Enter the password to allow access.",
                "Allow access",
            ),
            Some(minutes) => (
                format!("Agents can read the history for {minutes} more min"),
                "Enter the password to change the time that is left.",
                "Allow access",
            ),
            None if state.paused => ("Sign in".into(), "Recording is paused.", "Sign in"),
            None if state.unlocked => ("Sign in".into(), "Recording is running.", "Sign in"),
            None => (
                "Locked, nothing is being recorded".into(),
                "Enter the password to start recording.",
                "Unlock",
            ),
        };
        let allow = field(
            "Let agents read the history for this many minutes",
            None,
            div().w(px(150.)).child(NumberInput::new(&self.minutes)),
            cx,
        );
        section(title, cx)
            .child(dim(text, cx))
            .child(password)
            .child(allow)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        self.action("unlock", button, Self::enter_password, cx)
                            .primary()
                            .loading(self.busy),
                    )
                    .when(minutes_left.is_some_and(|m| m > 0), |row| {
                        row.child(self.button("mcp-off", "Switch off now", || Request::McpOff, cx))
                    })
                    // Signed in, it is in the section about the recording.
                    .when(minutes_left.is_none() && state.unlocked, |row| {
                        row.child(self.pause_button(state, cx))
                    }),
            )
    }

    fn recording_section(&self, state: &State, details: &Details, cx: &mut Context<Self>) -> Div {
        let stats = &details.stats;
        let mut text = format!(
            "{} screenshot{}. Last one: {}.",
            stats.screenshots,
            if stats.screenshots == 1 { "" } else { "s" },
            stats.last_screenshot.as_deref().unwrap_or("none yet"),
        );
        if stats.waiting_for_ocr > 0 {
            text += &format!(" {} waiting for text recognition.", stats.waiting_for_ocr);
        }
        let title = match details.problems.contains_key("recorder") {
            _ if state.paused => "Recording is paused",
            true => "Recording has a problem",
            false => "Recording",
        };
        section(title, cx)
            .child(dim(text, cx))
            .children(details.problems.iter().map(|(part, problem)| {
                div()
                    .text_color(cx.theme().danger)
                    .child(format!("{part}: {problem}"))
            }))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        self.pause_button(state, cx)
                            .when(state.paused, |button| button.primary()),
                    )
                    .child(self.button("lock", "Stop recording and lock", || Request::Lock, cx)),
            )
    }

    fn storage_section(&self, details: &Details, cx: &mut Context<Self>) -> Div {
        let stats = &details.stats;
        let mut growth = String::new();
        // The first day is not over yet, so it says little.
        if stats.days > 1 {
            let per_day = (stats.bytes - stats.unused_bytes) / stats.days;
            growth = format!("About {} for each day of work. ", megabytes(per_day));
        }
        if let Some(free) = details.free_bytes {
            growth += &format!("{} are free on this disk.", megabytes(free as i64));
        }
        let limit = match details.settings.keep_days {
            0 => {
                "Nothing gets deleted. You can change that below with \"Delete after days\".".into()
            }
            1 => "Screenshots are deleted after 1 day.".into(),
            days => format!("Screenshots are deleted after {days} days."),
        };
        section(format!("{} of storage used", megabytes(stats.bytes)), cx)
            .when(stats.unused_bytes > 1_000_000, |section| {
                let unused = megabytes(stats.unused_bytes);
                section.child(dim(
                    format!("{unused} of that is empty, left by deleted screenshots. New ones fill it first."),
                    cx,
                ))
            })
            .child(dim(growth, cx))
            .child(dim(limit, cx))
    }

    fn connect_section(&self, details: &Details, cx: &mut Context<Self>) -> Div {
        let command = format!(
            "claude mcp add --transport http work-history {} --header \"Authorization: Bearer {}\"",
            details.mcp_url, details.settings.mcp_token
        );
        let new_token = |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            set(&this.token, &random_hex(), window, cx)
        };
        section("Connect an agent", cx)
            .child(dim("Run this once to add the server to Claude Code:", cx))
            .child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().muted)
                    .child(
                        div()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .child(command.clone()),
                    )
                    .child(h_flex().child(Clipboard::new("copy").label("Copy").value(command))),
            )
            .child(field(
                "Token",
                Some("Agents that use the old token lose access when you save another one."),
                Input::new(&self.token),
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .child(self.action("save-token", "Save token", Self::save_token, cx))
                    .child(
                        self.action("new-token", "Generate a new one", new_token, cx)
                            .ghost(),
                    ),
            )
    }

    fn settings_section(&self, cx: &mut Context<Self>) -> Div {
        let number = |input| div().w(px(150.)).child(NumberInput::new(input));
        section("Settings", cx)
            .child(field(
                "Seconds between screenshots",
                None,
                number(&self.interval),
                cx,
            ))
            .child(field(
                "Delete after days",
                Some("0 keeps everything."),
                number(&self.keep_days),
                cx,
            ))
            .child(field(
                "Text recognition languages",
                Some("eng, deu, fra, spa, ita, por, nld, pol. Several as eng+deu."),
                Input::new(&self.languages),
                cx,
            ))
            .child(h_flex().child(self.action("save", "Save", Self::save_settings, cx)))
    }

    fn update_section(&self, state: &State, cx: &mut Context<Self>) -> Div {
        use update::{Status, VERSION};
        let check = self.button("check", "Look now", || Request::CheckForUpdate, cx);
        let section = match &state.update {
            Status::Available(version) => {
                let page = update::release_page(version);
                section(format!("Version {version} is available"), cx)
                    .child(dim(
                        format!(
                            "You have {VERSION}. After the update, nothing is recorded until you \
                             enter the password again."
                        ),
                        cx,
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                self.button(
                                    "install",
                                    "Update and restart",
                                    || Request::InstallUpdate,
                                    cx,
                                )
                                .primary(),
                            )
                            .child(
                                Button::new("changes")
                                    .label("What is new")
                                    .ghost()
                                    .on_click(move |_, _, cx| cx.open_url(&page)),
                            ),
                    )
            }
            Status::Installing(version) => section(format!("Installing version {version}"), cx)
                .child(dim(
                    "This window closes and opens again when that is done.",
                    cx,
                )),
            Status::Checking => section("Updates", cx).child(dim(
                format!("Version {VERSION}. Looking for a newer one…"),
                cx,
            )),
            Status::Unknown => section("Updates", cx)
                .child(dim(format!("Version {VERSION}."), cx))
                .child(h_flex().child(check)),
            Status::UpToDate => section("Updates", cx)
                .child(dim(format!("Version {VERSION} is the newest."), cx))
                .child(h_flex().child(check)),
            Status::Failed(error) => section("Updates", cx)
                .child(dim(format!("Version {VERSION}. {error}"), cx))
                .child(h_flex().child(check)),
        };
        section.child(
            Switch::new("automatic")
                .label("Ask GitHub for a new version once a day")
                .checked(state.check_automatically)
                .on_change(cx.listener(|this, on: &bool, window, cx| {
                    this.send(Request::CheckAutomatically(*on), window, cx)
                })),
        )
    }
}

impl Render for View {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut page = v_flex().gap_4().p_4().w_full().max_w(px(640.)).mx_auto();
        if let Some(error) = &self.error {
            page = page.child(div().text_color(cx.theme().danger).child(error.clone()));
        }
        if let Some(state) = &self.state {
            // An update comes first, because after it the password is needed again.
            let update = self.update_section(state, cx);
            let (first, last) = match state.update {
                update::Status::Available(_) | update::Status::Installing(_) => {
                    (Some(update), None)
                }
                _ => (None, Some(update)),
            };
            page = page
                .children(first)
                .children(self.details().map(|d| self.recording_section(state, d, cx)))
                .children(self.details().map(|d| self.storage_section(d, cx)))
                .child(self.password_section(state, cx))
                .children(self.details().map(|d| self.connect_section(d, cx)))
                .children(self.details().map(|_| self.settings_section(cx)))
                .children(last);
        } else {
            page = page.child(
                section("The recorder is not running", cx).child(
                    h_flex().child(
                        self.action("start", "Start it", Self::start_recorder, cx)
                            .primary(),
                    ),
                ),
            );
        }
        let tabs = self.details().map(|_| {
            div().px_4().pt_3().child(
                TabBar::new("tabs")
                    .segmented()
                    .selected_index(self.gallery.is_some() as usize)
                    .on_click(cx.listener(|this, tab: &usize, window, cx| {
                        this.select_tab(*tab, window, cx)
                    }))
                    .child(Tab::new().label("Overview"))
                    .child(Tab::new().label("History")),
            )
        });
        let content = match &self.gallery {
            Some(gallery) => div()
                .size_full()
                .p_4()
                .child(gallery.clone())
                .into_any_element(),
            None => div()
                .size_full()
                .overflow_y_scrollbar()
                .child(page)
                .into_any_element(),
        };
        let own_title_bar = matches!(window.window_decorations(), Decorations::Client { .. });
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .when(own_title_bar, |view| {
                view.child(TitleBar::new().child(NAME))
            })
            .children(tabs)
            .child(div().flex_1().min_h_0().child(content))
    }
}

/// In decimal units, as file managers do it
fn megabytes(bytes: i64) -> String {
    match bytes as f64 / 1e6 {
        mb if mb < 1000. => format!("{mb:.1} MB"),
        mb => format!("{:.1} GB", mb / 1000.),
    }
}

fn section(title: impl Into<SharedString>, cx: &App) -> Div {
    v_flex()
        .gap_3()
        .p_4()
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius_lg)
        .child(div().font_semibold().child(title.into()))
}

fn dim(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

fn field(
    label: &'static str,
    hint: Option<&'static str>,
    input: impl IntoElement,
    cx: &App,
) -> Div {
    v_flex()
        .gap_1()
        .child(div().text_sm().child(label))
        .child(input)
        .children(hint.map(|hint| dim(hint, cx).text_xs()))
}

fn set(input: &Entity<InputState>, value: &str, window: &mut Window, cx: &mut App) {
    let value = SharedString::from(value.to_string());
    input.update(cx, |input, cx| input.set_value(value, window, cx));
}

fn number(input: &Entity<InputState>, what: &str, cx: &App) -> Result<i64> {
    let value = input.read(cx).value();
    value
        .trim()
        .parse()
        .with_context(|| format!("Enter the {what} as a whole number"))
}
