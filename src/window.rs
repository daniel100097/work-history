//! The window: a door that asks for the password, and behind it the pages. It runs as a process of
//! its own and holds nothing but what the recorder tells it.

use crate::control::{Client, Details, MAX_MCP_MINUTES, Request, State};
use crate::gallery::{Gallery, day_name};
use crate::{PAUSES, pause_text, random_hex, update};
use anyhow::{Context as _, Result, ensure};
use gpui_kit::assets::IconName;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::input::{Input, InputEvent, InputState, NumberInput};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, Theme, ThemeSet,
    TitleBar, WindowExt as _, h_flex, v_flex, window_paddings,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

const NAME: &str = "Work History";
/// Offered when the password is entered to let agents in
const MCP_MINUTES: &str = "15";
const SIDEBAR_WIDTH: Pixels = px(210.);
/// The sidebar shows only its icons in a window that is narrower than this.
const NARROW: Pixels = px(760.);
const NARROW_SIDEBAR_WIDTH: Pixels = px(57.);

pub fn open() -> Result<()> {
    // The password passes through here, so it must not end up in a core dump.
    let nothing = rustix::process::Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    rustix::process::setrlimit(rustix::process::Resource::Core, nothing)?;

    application().with_assets(assets::AllAssets).run(|cx| {
        init(cx);
        let ours: ThemeSet =
            serde_json::from_str(include_str!("../assets/theme.json")).expect("the theme is valid");
        let theme = Theme::global_mut(cx);
        theme.notification.placement = Anchor::BottomRight; // the buttons are at the top
        for colors in ours.themes {
            match colors.mode.is_dark() {
                true => theme.dark_theme = Rc::new(colors),
                false => theme.light_theme = Rc::new(colors),
            }
        }
        let bounds = Bounds::centered(None, size(px(1080.), px(780.)), cx);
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

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Overview,
    History,
    Agents,
    Settings,
}

struct View {
    /// `None` while the recorder is not running.
    client: Option<Arc<Client>>,
    state: Option<State>,
    page: Page,
    /// While it is on display
    gallery: Option<Entity<Gallery>>,
    error: Option<String>,
    busy: bool,
    password: Entity<InputState>,
    repeat: Entity<InputState>,
    /// Whether the password also lets agents in when it opens the door
    let_agents_in: bool,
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
            page: Page::Overview,
            gallery: None,
            error: None,
            busy: false,
            password: text(window, cx, Self::enter_password, |i| i.masked(true)),
            repeat: text(window, cx, Self::enter_password, |i| i.masked(true)),
            let_agents_in: false,
            minutes: text(window, cx, Self::enter_password, |i| {
                let max = MAX_MCP_MINUTES as f64;
                i.default_value(MCP_MINUTES).min(1.).max(max)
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
            self.page = Page::Overview;
            window.close_all_dialogs(cx);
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
        let done = match request {
            Request::SaveSettings(_) => Some("Saved"),
            Request::Compact => Some("The space is free again"),
            _ => None,
        };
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
                            this.let_agents_in = false;
                        }
                        if let Some(done) = done {
                            window.push_notification(Notification::success(done), cx);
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
            _ if self.details().is_none() && !self.let_agents_in => Request::Unlock {
                password,
                mcp_minutes: 0,
            },
            _ => match number(&self.minutes, "minutes", cx) {
                Ok(0) => return self.fail("Enter for how many minutes agents get access", cx),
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

    fn go(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.page = page;
        self.error = None;
        self.gallery = match (page, &self.client) {
            (Page::History, Some(client)) => {
                let client = client.clone();
                let gallery = cx.new(|cx| Gallery::new(client, window, cx));
                cx.observe(&gallery, |_, _, cx| cx.notify()).detach();
                Some(gallery)
            }
            _ => None,
        };
        cx.notify();
    }

    /// Whether the fields differ from what is saved
    fn has_changes(&self, details: &Details, cx: &App) -> bool {
        let saved = &details.settings;
        let differs = |input: &Entity<InputState>, saved: &str| input.read(cx).value() != saved;
        differs(&self.interval, &saved.interval_secs.to_string())
            || differs(&self.keep_days, &saved.keep_days.to_string())
            || differs(&self.languages, &saved.ocr_langs)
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

    fn resume_button(&self, cx: &mut Context<Self>) -> Button {
        self.button("resume", "Resume recording", || Request::Resume, cx)
            .icon(IconName::Play)
    }

    fn pause_button(&self, anchor: Anchor, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let button = Button::new("pause")
            .label("Pause recording")
            .icon(IconName::Pause)
            .dropdown_caret(true);
        self.pause_menu(button, anchor, cx)
    }

    /// Lets the button ask for how long.
    fn pause_menu(
        &self,
        button: Button,
        anchor: Anchor,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        button
            .disabled(self.busy)
            .dropdown_menu_with_anchor(anchor, move |menu, _, _| {
                PAUSES.into_iter().fold(menu, |menu, (label, minutes)| {
                    let this = this.clone();
                    let item = PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.send(Request::Pause(minutes), window, cx)
                        });
                    });
                    menu.when(minutes.is_none(), |menu| menu.separator())
                        .item(item)
                })
            })
    }

    fn error(&self, cx: &mut Context<Self>) -> Option<Alert> {
        let close = cx.listener(|this, _, _, cx| {
            this.error = None;
            cx.notify();
        });
        let error = self.error.clone()?;
        Some(Alert::error("error", error).on_close(close))
    }

    /// Everything that is visible without the password
    fn door(&self, state: &State, cx: &mut Context<Self>) -> Div {
        let password = Input::new(&self.password).mask_toggle();
        let form = v_flex().gap_4().w_full();
        let (title, text, form) = if !state.initialized {
            let form = form
                .child(field("Password", None, password, cx))
                .child(field("Repeat password", None, Input::new(&self.repeat), cx))
                .child(
                    self.action("create", "Start recording", Self::enter_password, cx)
                        .primary()
                        .loading(self.busy),
                );
            (
                "Choose a password",
                "It encrypts everything that gets recorded. There is no way to recover it.".into(),
                form,
            )
        } else {
            let (title, text, button) = match (state.unlocked, state.paused_until) {
                (false, _) => ("Locked", "Nothing is being recorded.".into(), "Unlock"),
                (true, Some(until)) => ("Sign in", format!("{}.", pause_text(until)), "Sign in"),
                (true, None) => ("Sign in", "Recording is running.".into(), "Sign in"),
            };
            let form = form
                .child(field("Password", None, password, cx))
                .child(
                    h_flex()
                        .h(px(32.))
                        .gap_2()
                        .child(
                            Checkbox::new("let-agents-in")
                                .label("Let agents read for")
                                .checked(self.let_agents_in)
                                .on_change(cx.listener(|this, on: &bool, _, cx| {
                                    this.let_agents_in = *on;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .w(px(110.))
                                .child(NumberInput::new(&self.minutes).small()),
                        )
                        .child(div().text_sm().child("min")),
                )
                .child(
                    self.action("unlock", button, Self::enter_password, cx)
                        .primary()
                        .loading(self.busy),
                )
                .when(state.unlocked, |form| match state.paused_until {
                    Some(_) => form.child(self.resume_button(cx)),
                    // There is not enough space for the menu below it.
                    None => form.child(self.pause_button(Anchor::BottomLeft, cx)),
                });
            (title, text, form)
        };
        centered()
            .child(
                card(cx)
                    .items_center()
                    .p_8()
                    .child(logo(64.))
                    .child(
                        v_flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_xl().font_semibold().child(title))
                            .child(dim(text, cx).text_center()),
                    )
                    .children(self.error(cx))
                    .child(form),
            )
            .children(has_news(state).then(|| self.update_card(state, cx)))
    }

    fn sidebar(
        &self,
        state: &State,
        details: &Details,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let items = [
            (Page::Overview, "Overview", IconName::LayoutDashboard),
            (Page::History, "History", IconName::Images),
            (Page::Agents, "Agents", IconName::Bot),
            (Page::Settings, "Settings", IconName::Settings),
        ];
        let theme = cx.theme();
        let (radius, hover, hint) = (theme.radius, theme.accent, theme.ring);
        let (chosen, chosen_text) = (theme.sidebar_accent, theme.sidebar_accent_foreground);
        let items = items.map(|(page, label, icon)| {
            h_flex()
                .id(label)
                .h(px(36.))
                .px(px(9.))
                .gap_2p5()
                .rounded(radius)
                .border_1()
                .border_color(transparent_black())
                .text_sm()
                .cursor_pointer()
                .tab_index(0) // Enter opens it, too
                .focus_visible(|style| style.border_color(hint))
                .map(|item| match self.page == page {
                    true => item.bg(chosen).text_color(chosen_text).font_medium(),
                    false => item.hover(|style| style.bg(hover)),
                })
                .child(Icon::new(icon))
                .map(|item| match narrow {
                    true => item.tooltip(move |window, cx| Tooltip::new(label).build(window, cx)),
                    false => item.child(label),
                })
                .on_click(cx.listener(move |this, _, window, cx| this.go(page, window, cx)))
        });
        let (status, color) = match recording(state, details, cx) {
            // The recorder waits while somebody looks at old screenshots.
            (status, ..) if status == "Recording" && self.page == Page::History => {
                ("On hold".into(), cx.theme().warning)
            }
            (status, _, color) => (status, color),
        };
        let quick = |id, icon, tooltip| Button::new(id).icon(icon).tooltip(tooltip).small().ghost();
        let toggle = match state.paused_until {
            Some(_) => quick("quick-resume", IconName::Play, "Resume recording")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| this.send(Request::Resume, window, cx)))
                .into_any_element(),
            None => {
                let button = quick("quick-pause", IconName::Pause, "Pause recording");
                self.pause_menu(button, Anchor::BottomLeft, cx)
                    .into_any_element()
            }
        };
        v_flex()
            .h_full()
            .flex_none()
            .w(if narrow {
                NARROW_SIDEBAR_WIDTH
            } else {
                SIDEBAR_WIDTH
            })
            .p_2()
            .gap_1()
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().sidebar_foreground)
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .children(items)
            .child(div().flex_1())
            .child(
                h_flex()
                    .gap_2()
                    .when(narrow, |row| row.justify_center())
                    .when(!narrow, |row| {
                        row.pl_2()
                            .child(div().size_2().flex_none().rounded_full().bg(color))
                            .child(div().flex_1().min_w_0().truncate().text_sm().child(status))
                    })
                    .child(toggle),
            )
    }

    fn overview(&self, state: &State, details: &Details, cx: &mut Context<Self>) -> Div {
        let stats = &details.stats;
        let (title, icon, color) = recording(state, details, cx);
        let mut last = match &stats.last_screenshot {
            None => "No screenshots yet".into(),
            Some(time) => {
                let clock = time.get(11..16).unwrap_or_default();
                format!("Last screenshot: {}, {clock}", day_name(time))
            }
        };
        if stats.waiting_for_ocr > 0 {
            last += &format!(". Text of {} not read yet", stats.waiting_for_ocr);
        }
        let status = card(cx).child(
            h_flex()
                .flex_wrap()
                .gap_4()
                .child(badge(icon, color))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(200.))
                        .child(div().text_lg().font_semibold().child(title))
                        .child(dim(last, cx)),
                )
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .map(|row| match state.paused_until {
                            Some(_) => row.child(self.resume_button(cx).primary()),
                            None => row.child(self.pause_button(Anchor::TopLeft, cx)),
                        })
                        .child(
                            self.button("lock", "Lock", || Request::Lock, cx)
                                .icon(IconName::Lock)
                                .tooltip("Stops the recording until you enter the password again"),
                        ),
                ),
        );
        let days = match stats.days {
            1 => "Recorded on 1 day".into(),
            days => format!("Recorded on {} days", thousands(days)),
        };
        let free = details.free_bytes.map(|free| megabytes(free as i64));
        let numbers = h_flex()
            .flex_wrap()
            .items_stretch()
            .gap_4()
            .child(tile(
                IconName::Clock,
                "Active today",
                duration(stats.active_today),
                days,
                cx,
            ))
            .child(tile(
                IconName::Images,
                "Screenshots",
                thousands(stats.screenshots),
                format!("{} today", thousands(stats.screenshots_today)),
                cx,
            ))
            .child(tile(
                IconName::HardDrive,
                "Storage",
                megabytes(stats.bytes),
                free.map_or(String::new(), |free| format!("{free} free on the disk")),
                cx,
            ));
        let agents = card(cx).child(
            h_flex()
                .flex_wrap()
                .gap_4()
                .child(badge(IconName::Bot, agents_color(details, cx)))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(200.))
                        .child(div().font_semibold().child(agents_title(details)))
                        .child(dim(
                            "They can search the history only while you allow it.",
                            cx,
                        )),
                )
                .child(match details.mcp_seconds_left {
                    0 => self.action(
                        "to-agents",
                        "Allow access",
                        |this, window, cx| this.go(Page::Agents, window, cx),
                        cx,
                    ),
                    _ => self.button("mcp-off", "Switch off now", || Request::McpOff, cx),
                }),
        );
        page("Overview")
            .children(self.error(cx))
            .children(details.problems.iter().map(|(part, problem)| {
                Alert::error(SharedString::from(part.clone()), problem.clone()).title(
                    match &part[..] {
                        "ocr" => "The text cannot be read".into(),
                        "recorder" => "No screenshots can be taken".into(),
                        part => SharedString::from(part.to_string()),
                    },
                )
            }))
            // An update comes first, because after it the password is needed again.
            .children(has_news(state).then(|| self.update_card(state, cx)))
            .child(status)
            .child(numbers)
            .child(agents)
    }

    fn agents(&self, details: &Details, cx: &mut Context<Self>) -> Div {
        let allowed = details.mcp_seconds_left > 0;
        let presets = [
            ("15 min", "15"),
            ("1 hour", "60"),
            ("4 hours", "240"),
            ("8 hours", "480"),
        ];
        let presets = presets.map(|(label, minutes)| {
            self.action(
                label,
                label,
                move |this, window, cx| set(&this.minutes, minutes, window, cx),
                cx,
            )
            .small()
        });
        let access = card(cx)
            .child(
                h_flex()
                    .gap_4()
                    .child(badge(IconName::Bot, agents_color(details, cx)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_lg().font_semibold().child(agents_title(details)))
                            .child(dim(
                                "They can search and look at screenshots, but not delete any. \
                                 What an agent reads goes to the company that runs its model.",
                                cx,
                            )),
                    ),
            )
            .child(field(
                "Minutes",
                None,
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(div().w(px(140.)).child(NumberInput::new(&self.minutes)))
                    .children(presets),
                cx,
            ))
            .child(field(
                "Password",
                None,
                Input::new(&self.password).mask_toggle(),
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        self.action(
                            "allow",
                            if allowed {
                                "Change the time"
                            } else {
                                "Allow access"
                            },
                            Self::enter_password,
                            cx,
                        )
                        .primary()
                        .loading(self.busy),
                    )
                    .when(allowed, |row| {
                        row.child(self.button("mcp-off", "Switch off now", || Request::McpOff, cx))
                    }),
            );

        let command = format!(
            "claude mcp add --transport http work-history {} --header \"Authorization: Bearer {}\"",
            details.mcp_url, details.settings.mcp_token
        );
        let new_token = |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            set(&this.token, &random_hex(), window, cx)
        };
        let token_changed = self.token.read(cx).value() != details.settings.mcp_token;
        let connect = card(cx)
            .child(heading("Connect an agent"))
            .child(dim("Run this once to add the server to Claude Code:", cx))
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .p_3()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().muted)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .child(command.clone()),
                    )
                    .child(Clipboard::new("copy").tooltip("Copy").value(command)),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        Checkbox::new("expose")
                            .label("Let agents on other computers connect (0.0.0.0)")
                            .checked(details.exposed)
                            .disabled(self.busy)
                            .on_change(cx.listener(|this, on: &bool, window, cx| {
                                this.send(Request::Expose(*on), window, cx)
                            })),
                    )
                    .child(
                        dim(
                            "They also need the token, and access as above. The connection is not \
                             encrypted, so do this only in a network you trust.",
                            cx,
                        )
                        .text_xs(),
                    ),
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
                    .child(
                        self.action("save-token", "Save token", Self::save_token, cx)
                            .disabled(self.busy || !token_changed),
                    )
                    .child(
                        self.action("new-token", "Generate a new one", new_token, cx)
                            .ghost(),
                    ),
            );
        page("Agents")
            .children(self.error(cx))
            .child(access)
            .child(connect)
    }

    fn settings(&self, state: &State, details: &Details, cx: &mut Context<Self>) -> Div {
        let number = |input| div().w(px(150.)).child(NumberInput::new(input));
        let changed = self.has_changes(details, cx);
        let recording = card(cx)
            .child(heading("Recording"))
            .child(setting(
                "Seconds between screenshots",
                "Only while you use the keyboard or the mouse.",
                number(&self.interval),
                cx,
            ))
            .child(setting(
                "Delete after days",
                "0 keeps everything.",
                number(&self.keep_days),
                cx,
            ))
            .child(setting(
                "Languages of the text",
                "eng, deu, fra, spa, ita, por, nld, pol. Several as eng+deu.",
                div().w(px(150.)).child(Input::new(&self.languages)),
                cx,
            ))
            .child(
                h_flex().child(
                    self.action("save", "Save", Self::save_settings, cx)
                        .primary()
                        .disabled(self.busy || !changed),
                ),
            );

        let stats = &details.stats;
        let mut used = format!("{} used.", megabytes(stats.bytes));
        // The first day is not over yet, so it says little.
        if stats.days > 1 {
            let per_day = (stats.bytes - stats.unused_bytes) / stats.days;
            used += &format!(" About {} for each day of work.", megabytes(per_day));
        }
        if let Some(free) = details.free_bytes {
            used += &format!(" {} are free on this disk.", megabytes(free as i64));
        }
        let storage = card(cx)
            .child(heading("Storage"))
            .child(dim(used, cx))
            .when(stats.unused_bytes > 1_000_000, |card| {
                card.child(setting(
                    format!("{} are empty", megabytes(stats.unused_bytes)),
                    "Left by deleted screenshots. New ones fill it first. Giving it back to the disk \
                     can take minutes, and nothing is recorded meanwhile.",
                    self.button("compact", "Give it back", || Request::Compact, cx)
                        .loading(self.busy),
                    cx,
                ))
            });
        page("Settings")
            .children(self.error(cx))
            .child(recording)
            .child(storage)
            .child(self.update_card(state, cx))
    }

    fn update_card(&self, state: &State, cx: &mut Context<Self>) -> Div {
        use update::{Status, VERSION};
        let card = card(cx);
        let (title, text) = match &state.update {
            Status::Available(version) => (
                format!("Version {version} is available"),
                format!(
                    "You have {VERSION}. After the update, nothing is recorded until you enter the \
                     password again."
                ),
            ),
            Status::Installing(version) => (
                format!("Installing version {version}"),
                "This window closes and opens again when that is done.".into(),
            ),
            Status::Checking => (
                "Updates".into(),
                format!("Version {VERSION}. Looking for a newer one…"),
            ),
            Status::Unknown => ("Updates".into(), format!("Version {VERSION}.")),
            Status::UpToDate => (
                "Updates".into(),
                format!("Version {VERSION} is the newest."),
            ),
            Status::Failed(error) => ("Updates".into(), format!("Version {VERSION}. {error}")),
        };
        let buttons = match &state.update {
            Status::Available(version) => {
                let page = update::release_page(version);
                h_flex()
                    .gap_2()
                    .child(
                        self.button(
                            "install",
                            "Update and restart",
                            || Request::InstallUpdate,
                            cx,
                        )
                        .icon(IconName::Download)
                        .primary(),
                    )
                    .child(
                        Button::new("changes")
                            .label("What is new")
                            .ghost()
                            .on_click(move |_, _, cx| cx.open_url(&page)),
                    )
            }
            Status::Installing(_) => h_flex(),
            status => h_flex().child(
                self.button("check", "Look now", || Request::CheckForUpdate, cx)
                    .loading(matches!(status, Status::Checking)),
            ),
        };
        card.child(heading(title))
            .child(dim(text, cx))
            .child(buttons)
            .when(self.page == Page::Settings, |card| {
                card.child(
                    Switch::new("automatic")
                        .label("Ask GitHub for a new version once a day")
                        .checked(state.check_automatically)
                        .on_change(cx.listener(|this, on: &bool, window, cx| {
                            this.send(Request::CheckAutomatically(*on), window, cx)
                        })),
                )
            })
    }
}

impl Render for View {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let paddings = window_paddings(window);
        let width = window.viewport_size().width - paddings.left - paddings.right;
        let scrolling = |page: Div| div().size_full().overflow_y_scrollbar().child(page);
        let content = match (&self.state, self.details()) {
            (None, _) => centered()
                .child(
                    card(cx)
                        .items_center()
                        .p_8()
                        .child(logo(64.))
                        .child(
                            div()
                                .text_xl()
                                .font_semibold()
                                .child("The recorder is not running"),
                        )
                        .children(self.error(cx))
                        .child(
                            self.action("start", "Start it", Self::start_recorder, cx)
                                .primary(),
                        ),
                )
                .into_any_element(),
            (Some(state), None) => scrolling(self.door(state, cx)).into_any_element(),
            (Some(state), Some(details)) => {
                let narrow = width < NARROW;
                // A single screenshot gets the whole window.
                let single = self.gallery.as_ref().is_some_and(|g| g.read(cx).is_open());
                let sidebar = match (single, narrow) {
                    (true, _) => px(0.),
                    (_, true) => NARROW_SIDEBAR_WIDTH,
                    _ => SIDEBAR_WIDTH,
                };
                let page = match (self.page, &self.gallery) {
                    (Page::History, Some(gallery)) => {
                        gallery.update(cx, |gallery, _| gallery.width = width - sidebar);
                        gallery.clone().into_any_element()
                    }
                    (Page::Agents, _) => scrolling(self.agents(details, cx)).into_any_element(),
                    (Page::Settings, _) => {
                        scrolling(self.settings(state, details, cx)).into_any_element()
                    }
                    _ => scrolling(self.overview(state, details, cx)).into_any_element(),
                };
                h_flex()
                    .size_full()
                    .when(!single, |row| {
                        row.child(self.sidebar(state, details, narrow, cx))
                    })
                    .child(div().flex_1().min_w_0().h_full().child(page))
                    .into_any_element()
            }
        };
        let own_title_bar = matches!(window.window_decorations(), Decorations::Client { .. });
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .when(own_title_bar, |view| {
                view.child(
                    TitleBar::new().child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .font_medium()
                            .child(logo(18.))
                            .child(NAME),
                    ),
                )
            })
            .child(div().flex_1().min_h_0().child(content))
    }
}

/// Whether the update is worth showing outside of the settings
fn has_news(state: &State) -> bool {
    use update::Status::{Available, Installing};
    matches!(state.update, Available(_) | Installing(_))
}

fn recording(state: &State, details: &Details, cx: &App) -> (String, IconName, Hsla) {
    let theme = cx.theme();
    match (
        state.paused_until,
        details.problems.contains_key("recorder"),
    ) {
        (Some(until), _) => (pause_text(until), IconName::Pause, theme.warning),
        (None, true) => (
            "Recording has a problem".into(),
            IconName::TriangleAlert,
            theme.danger,
        ),
        (None, false) => ("Recording".into(), IconName::Monitor, theme.success),
    }
}

fn agents_title(details: &Details) -> String {
    match (details.mcp_seconds_left + 59) / 60 {
        0 => "Agents have no access".into(),
        minutes => format!("Agents can read for {} more", duration(minutes)),
    }
}

fn agents_color(details: &Details, cx: &App) -> Hsla {
    match details.mcp_seconds_left {
        0 => cx.theme().muted_foreground,
        _ => cx.theme().warning,
    }
}

/// In decimal units, as file managers do it
fn megabytes(bytes: i64) -> String {
    match bytes as f64 / 1e6 {
        mb if mb < 1000. => format!("{mb:.1} MB"),
        mb => format!("{:.1} GB", mb / 1000.),
    }
}

fn duration(minutes: i64) -> String {
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes} min"),
        (hours, 0) => format!("{hours} h"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    }
}

/// 1234567 as 1,234,567
fn thousands(number: i64) -> String {
    let digits = number.to_string().into_bytes();
    let groups: Vec<_> = digits
        .rchunks(3)
        .rev()
        .map(String::from_utf8_lossy)
        .collect();
    groups.join(",")
}

fn logo(size: f32) -> Img {
    let svg = include_bytes!("../assets/logo.svg").to_vec();
    img(Arc::new(Image::from_bytes(ImageFormat::Svg, svg))).size(px(size))
}

fn page(title: &'static str) -> Div {
    v_flex()
        .gap_4()
        .p_6()
        .w_full()
        .max_w(px(780.))
        .mx_auto()
        .child(div().text_2xl().font_semibold().child(title))
}

/// For the little there is to see before signing in
fn centered() -> Div {
    v_flex()
        .min_h_full()
        .justify_center()
        .gap_4()
        .p_4()
        .w_full()
        .max_w(px(420.))
        .mx_auto()
}

fn card(cx: &App) -> Div {
    v_flex()
        .gap_4()
        .p_5()
        .border_1()
        .border_color(cx.theme().border)
        .rounded(cx.theme().radius_lg)
        .bg(cx.theme().popover)
        .shadow_xs()
}

fn heading(title: impl Into<SharedString>) -> Div {
    div().font_semibold().child(title.into())
}

fn badge(icon: IconName, color: Hsla) -> Div {
    h_flex()
        .flex_none()
        .size(px(44.))
        .justify_center()
        .rounded_full()
        .bg(color.opacity(0.14))
        .child(Icon::new(icon).text_color(color).with_size(px(22.)))
}

/// One number
fn tile(
    icon: IconName,
    label: &'static str,
    value: String,
    more: impl Into<SharedString>,
    cx: &App,
) -> Div {
    card(cx)
        .flex_1()
        .min_w(px(170.))
        .gap_1()
        .child(
            h_flex()
                .gap_2()
                .text_color(cx.theme().muted_foreground)
                .child(Icon::new(icon).small())
                .child(div().text_sm().child(label)),
        )
        .child(div().text_2xl().font_semibold().child(value))
        .child(dim(more, cx).text_xs())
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
        .w_full()
        .gap_1p5()
        .child(div().text_sm().font_medium().child(label))
        .child(input)
        .children(hint.map(|hint| dim(hint, cx).text_xs()))
}

/// What it is on the left, and the control for it on the right
fn setting(
    label: impl Into<SharedString>,
    hint: &'static str,
    control: impl IntoElement,
    cx: &App,
) -> Div {
    h_flex()
        .justify_between()
        .gap_4()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().text_sm().font_medium().child(label.into()))
                .child(dim(hint, cx).text_xs()),
        )
        .child(div().flex_none().child(control))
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

// In a module, because GPUI has its own `test`.
#[cfg(test)]
mod tests {
    #[test]
    fn numbers_are_readable() {
        assert_eq!(
            [0, 999, 1000, 1234567].map(super::thousands),
            ["0", "999", "1,000", "1,234,567"]
        );
        assert_eq!(
            [0, 59, 120, 192].map(super::duration),
            ["0 min", "59 min", "2 h", "3 h 12 min"]
        );
    }
}
