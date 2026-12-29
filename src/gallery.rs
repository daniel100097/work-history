//! Looking through the recorded screenshots, and deleting them: a grid, newest first, and a view of
//! a single one.

use crate::control::{Client, PAGE, Request};
use crate::db::Shot;
use anyhow::{Context as _, Result};
use chrono::{Local, NaiveDate};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::date_picker::{DatePicker, DatePickerEvent, DatePickerState};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _,
    VirtualListScrollHandle, WindowExt as _, h_flex, v_flex, v_virtual_list,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use image::{ExtendedColorType, Frame, RgbaImage, imageops};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// The grid has as many columns of at least this width as fit.
const TILE_WIDTH: f32 = 230.;
const GAP: f32 = 16.;
/// Around everything
const PADDING: f32 = 24.;
const DAY_HEIGHT: f32 = 44.;
const LINE_HEIGHT: f32 = 20.;
/// How many thumbnails are loaded at the same time
const LOADERS: usize = 4;
/// How many thumbnails outside of the visible part are kept in memory, in both directions
const KEEP: usize = 40;

pub struct Gallery {
    client: Arc<Client>,
    /// How much space there is, set by the window
    pub width: Pixels,
    words: Entity<InputState>,
    day: Entity<DatePickerState>,
    /// Newest first, loaded page by page
    shots: Vec<Shot>,
    has_more: bool,
    loading: bool,
    /// Counts the searches, to ignore a late answer to an earlier one
    search: usize,
    error: Option<String>,
    /// `None` while loading, and for broken ones
    thumbnails: HashMap<i64, Option<Arc<RenderImage>>>,
    loaders: usize,
    visible: Range<usize>,
    scroll: VirtualListScrollHandle,
    open: Option<Open>,
    /// By their ids
    selected: HashSet<i64>,
    /// Where a selection with Shift begins
    anchor: usize,
    focus: FocusHandle,
}

/// What is next to each other in the grid
enum Row {
    Day(String),
    /// Indexes into `shots`
    Shots(Range<usize>),
}

/// The screenshot that fills the window
struct Open {
    index: usize,
    /// The one before stays until the next is loaded.
    image: Option<Arc<RenderImage>>,
    text: SharedString,
    actual_size: bool,
}

impl Gallery {
    pub fn new(client: Arc<Client>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let words =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search the text on the screen"));
        cx.subscribe_in(&words, window, |this, _, event, _, cx| {
            if let InputEvent::Change = event {
                this.find(Duration::from_millis(250), cx)
            }
        })
        .detach();
        let day = cx.new(|cx| DatePickerState::new(window, cx).date_format("%Y-%m-%d"));
        cx.subscribe_in(&day, window, |this, _, _: &DatePickerEvent, _, cx| {
            this.find(Duration::ZERO, cx)
        })
        .detach();
        cx.on_release(|this, cx| {
            let open = this.open.take().and_then(|open| open.image);
            for image in this.thumbnails.drain().filter_map(|(_, i)| i).chain(open) {
                cx.drop_image(image, None);
            }
        })
        .detach();
        words.update(cx, |input, cx| input.focus(window, cx));

        let mut gallery = Gallery {
            client,
            width: px(0.),
            words,
            day,
            shots: vec![],
            has_more: false,
            loading: false,
            search: 0,
            error: None,
            thumbnails: HashMap::new(),
            loaders: 0,
            visible: 0..0,
            scroll: VirtualListScrollHandle::new(),
            open: None,
            selected: HashSet::new(),
            anchor: 0,
            focus: cx.focus_handle(),
        };
        gallery.find(Duration::ZERO, cx);
        gallery
    }

    /// Starts a new search, unless another one follows within `delay`.
    fn find(&mut self, delay: Duration, cx: &mut Context<Self>) {
        self.search += 1;
        let search = self.search;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| {
                if this.search == search {
                    this.load(0, cx)
                }
            })
        })
        .detach();
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// The words and the day that are searched for
    fn filter(&self, cx: &App) -> (String, Option<String>) {
        let day = self.day.read(cx).date_time().format("%Y-%m-%d");
        let words = self.words.read(cx).value().trim().to_string();
        (words, day.map(|day| day.to_string()))
    }

    /// Loads the page that starts at `offset`.
    fn load(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.loading = true;
        let (search, client) = (self.search, self.client.clone());
        let (words, day) = self.filter(cx);
        let page = cx.background_spawn(async move { client.shots(words, day, offset as u32) });
        cx.spawn(async move |this, cx| {
            let page = page.await;
            this.update(cx, |this, cx| {
                if this.search != search {
                    return;
                }
                this.loading = false;
                this.error = None;
                if offset == 0 {
                    this.shots.clear();
                    this.selected.clear();
                    this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                }
                match page {
                    Ok(page) => {
                        this.has_more = page.len() == PAGE as usize;
                        // New screenshots push the pages back, so they can overlap.
                        let known: HashSet<i64> = this.shots.iter().map(|s| s.id).collect();
                        let new = page.into_iter().filter(|s| !known.contains(&s.id));
                        this.shots.extend(new);
                    }
                    Err(e) => {
                        this.has_more = false;
                        this.error = Some(format!("{e:#}"));
                    }
                }
                cx.notify();
            })
        })
        .detach();
    }

    /// Loads the next page when the end of the list comes near.
    fn load_more(&mut self, needed: usize, cx: &mut Context<Self>) {
        if self.has_more && !self.loading && needed + KEEP > self.shots.len() {
            self.load(self.shots.len(), cx);
        }
    }

    /// Loads the visible thumbnails, a few at a time. Each one that is done causes a new frame,
    /// which continues here with whatever is visible by then.
    fn load_thumbnails(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let visible = self.visible.start..self.visible.end.min(self.shots.len());
        if visible.start >= visible.end {
            return;
        }
        if self.thumbnails.len() > visible.len() + 2 * KEEP {
            let kept = visible.start.saturating_sub(KEEP)..visible.end + KEEP;
            let kept = kept.start..kept.end.min(self.shots.len());
            let kept: HashSet<i64> = self.shots[kept].iter().map(|s| s.id).collect();
            let distant = self.thumbnails.extract_if(|id, _| !kept.contains(id));
            for image in distant.filter_map(|(_, image)| image).collect::<Vec<_>>() {
                cx.drop_image(image, Some(window));
            }
        }
        // A tile can become almost twice as wide as the narrowest one.
        let width = (TILE_WIDTH * 1.5 * window.scale_factor()) as u32;
        for shot in &self.shots[visible] {
            let id = shot.id;
            if self.loaders == LOADERS {
                break;
            }
            if self.thumbnails.contains_key(&id) {
                continue;
            }
            self.thumbnails.insert(id, None);
            self.loaders += 1;
            let client = self.client.clone();
            let image = cx.background_spawn(async move {
                let webp = client.shot(id).and_then(|shot| shot.webp());
                webp.and_then(|webp| decode(&webp, width))
            });
            cx.spawn(async move |this, cx| {
                let image = image.await;
                this.update(cx, |this, cx| {
                    this.loaders -= 1;
                    if let Ok(image) = image {
                        this.thumbnails.insert(id, Some(image));
                    }
                    cx.notify();
                })
            })
            .detach();
        }
    }

    fn show(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shot) = self.shots.get(index) else {
            return;
        };
        let (id, client) = (shot.id, self.client.clone());
        match &mut self.open {
            Some(open) => open.index = index,
            None => {
                self.open = Some(Open {
                    index,
                    image: None,
                    text: SharedString::default(),
                    actual_size: false,
                })
            }
        }
        self.focus.focus(window, cx);
        self.load_more(index, cx);
        cx.notify();
        let picture = cx.background_spawn(async move {
            let picture = client.shot(id)?;
            anyhow::Ok((decode(&picture.webp()?, u32::MAX)?, picture.text))
        });
        cx.spawn_in(window, async move |this, cx| {
            let picture = picture.await;
            this.update_in(cx, |this, window, cx| {
                // Another one may have been opened meanwhile.
                let Some(open) = this.open.as_mut().filter(|open| open.index == index) else {
                    return;
                };
                let (image, text) = match picture {
                    Ok((image, text)) => (Some(image), text),
                    Err(e) => (None, format!("{e:#}")),
                };
                open.text = text.into();
                if let Some(old) = std::mem::replace(&mut open.image, image) {
                    cx.drop_image(old, Some(window));
                }
                cx.notify();
            })
        })
        .detach();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(image) = self.open.take().and_then(|open| open.image) {
            cx.drop_image(image, Some(window));
        }
        self.words.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// To the next older one with 1, to the next newer one with -1.
    fn step(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.open.as_ref().map(|open| open.index);
        if let Some(index) = index.and_then(|index| index.checked_add_signed(step)) {
            self.show(index, window, cx);
        }
    }

    /// Adds or removes one, or adds everything from the last one up to this.
    fn select(&mut self, index: usize, range: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.shots.get(index).map(|shot| shot.id) else {
            return;
        };
        if range {
            let (from, to) = (self.anchor.min(index), self.anchor.max(index));
            let ids = self.shots[from..=to].iter().map(|shot| shot.id);
            self.selected.extend(ids);
        } else if !self.selected.remove(&id) {
            self.selected.insert(id);
        }
        self.anchor = index;
        self.focus.focus(window, cx); // for the keys
        cx.notify();
    }

    fn delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = match self.selected.len() {
            0 => return,
            1 => "Delete this screenshot?".into(),
            n => format!("Delete {n} screenshots?"),
        };
        let ids = self.selected.iter().copied().collect();
        self.confirm(title, Request::Delete(ids), window, cx);
    }

    fn delete_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shot = self.open.as_ref().and_then(|o| self.shots.get(o.index));
        if let Some(id) = shot.map(|shot| shot.id) {
            let request = Request::Delete(vec![id]);
            self.confirm("Delete this screenshot?".into(), request, window, cx);
        }
    }

    /// Asks before it deletes.
    fn confirm(
        &mut self,
        title: String,
        request: Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (this, request) = (this.clone(), request.clone());
            dialog
                .title(title.clone())
                .description("This cannot be undone.")
                .confirm()
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let request = request.clone();
                    let _ = this.update(cx, |this, cx| this.delete(request, window, cx));
                    true
                })
        });
    }

    fn delete(&mut self, request: Request, window: &mut Window, cx: &mut Context<Self>) {
        let (client, sent) = (self.client.clone(), request.clone());
        let reply = cx.background_spawn(async move { client.call(&sent) });
        cx.spawn_in(window, async move |this, cx| {
            let reply = reply.await;
            this.update_in(cx, |this, window, cx| {
                match (reply, request) {
                    (Ok(Ok(_)), Request::Delete(ids)) => this.forget(&ids, window, cx),
                    (Ok(Ok(_)), _) => this.find(Duration::ZERO, cx),
                    (Ok(Err(e)), _) => {
                        return window.push_notification(Notification::error(e), cx);
                    }
                    (Err(_), _) => return, // the window closes
                }
                window.push_notification(Notification::success("Deleted"), cx);
            })
        })
        .detach();
    }

    /// Takes deleted ones out of the list, without losing the place in it.
    fn forget(&mut self, ids: &[i64], window: &mut Window, cx: &mut Context<Self>) {
        let ids: HashSet<i64> = ids.iter().copied().collect();
        self.shots.retain(|shot| !ids.contains(&shot.id));
        self.selected.retain(|id| !ids.contains(id));
        self.anchor = 0;
        let gone = self.thumbnails.extract_if(|id, _| ids.contains(id));
        for image in gone.filter_map(|(_, image)| image).collect::<Vec<_>>() {
            cx.drop_image(image, Some(window));
        }
        match self.open.as_ref().map(|open| open.index) {
            Some(_) if self.shots.is_empty() => self.close(window, cx),
            Some(index) => self.show(index.min(self.shots.len() - 1), window, cx),
            None => self.load_more(self.visible.end, cx),
        }
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shot = self.open.as_ref().and_then(|o| self.shots.get(o.index));
        let (Some(shot), Some(home)) = (shot, std::env::home_dir()) else {
            return;
        };
        let (id, client) = (shot.id, self.client.clone());
        let name = format!("{} {}.png", shot.time.replace(':', "-"), shot.screen);
        let pictures = home.join("Pictures");
        let folder = if pictures.is_dir() { pictures } else { home };
        let path = cx.prompt_for_new_path(&folder, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let saved = async {
                let Some(path) = path.await?? else {
                    return Ok(None); // cancelled
                };
                cx.background_spawn(async move {
                    save_png(&client.shot(id)?.webp()?, &path)?;
                    anyhow::Ok(Some(path))
                })
                .await
            };
            let note = match saved.await {
                Ok(None) => return anyhow::Ok(()),
                Ok(Some(path)) => Notification::success(format!("Saved as {}", path.display())),
                Err(e) => Notification::error(format!("Cannot save it: {e:#}")),
            };
            this.update_in(cx, |_, window, cx| window.push_notification(note, cx))
        })
        .detach();
    }

    // ---- What it looks like ----

    /// The days and their screenshots, in rows of so many columns
    // ponytail: made anew for every frame, which takes well under a millisecond for 10,000. Keep
    // it if somebody scrolls down further than that.
    fn rows(&self, columns: usize) -> Vec<Row> {
        let mut rows = vec![];
        let mut start = 0;
        for day in self
            .shots
            .chunk_by(|a, b| a.time.get(..10) == b.time.get(..10))
        {
            rows.push(Row::Day(day_name(&day[0].time)));
            let end = start + day.len();
            let firsts = (start..end).step_by(columns);
            rows.extend(firsts.map(|first| Row::Shots(first..end.min(first + columns))));
            start = end;
        }
        rows
    }

    fn grid(&mut self, cx: &mut Context<Self>) -> Div {
        let space = f32::from(self.width) - 2. * PADDING;
        let columns = (((space + GAP) / (TILE_WIDTH + GAP)) as usize).max(1);
        let width = (space + GAP) / columns as f32 - GAP;
        let picture = width * 9. / 16.;
        let searching = !self.words.read(cx).value().trim().is_empty();
        let lines = if searching { 2. } else { 1. };
        let height = picture + 4. + lines * LINE_HEIGHT + GAP;
        let rows = Rc::new(self.rows(columns));
        let sizes = rows.iter().map(|row| match row {
            Row::Day(_) => size(px(0.), px(DAY_HEIGHT)),
            Row::Shots(_) => size(px(0.), px(height)),
        });
        let grid = v_virtual_list(
            cx.entity(),
            "shots",
            Rc::new(sizes.collect()),
            move |this, visible: Range<usize>, window, cx| {
                let rows = &rows[visible];
                let shots = rows.iter().filter_map(|row| match row {
                    Row::Shots(shots) => Some(shots.clone()),
                    Row::Day(_) => None,
                });
                if let Some(shots) = shots.reduce(|a, b| a.start..b.end) {
                    this.visible = shots;
                }
                // Can be called more than once for a frame, so the loading waits until that is over.
                cx.defer_in(window, |this, window, cx| {
                    this.load_thumbnails(window, cx);
                    this.load_more(this.visible.end, cx);
                });
                rows.iter()
                    .map(|row| match row {
                        Row::Day(day) => h_flex()
                            .h(px(DAY_HEIGHT))
                            .w_full()
                            .px(px(PADDING))
                            .text_sm()
                            .font_semibold()
                            .child(day.clone()),
                        Row::Shots(shots) => h_flex()
                            .w_full()
                            .h(px(height))
                            .px(px(PADDING))
                            .items_start()
                            .gap(px(GAP))
                            .children(shots.clone().map(|index| {
                                this.tile(index, size(px(width), px(picture)), searching, cx)
                            })),
                    })
                    .collect::<Vec<_>>()
            },
        );
        let bar = match self.selected.len() {
            0 => self.search_bar(cx),
            _ => self.selection_bar(cx),
        };
        let content = match (&self.error, self.shots.is_empty(), self.loading) {
            (Some(error), ..) => nothing(IconName::TriangleAlert, error.clone(), cx),
            (None, true, false) => match self.filter(cx) {
                (words, None) if words.is_empty() => {
                    nothing(IconName::Images, "There are no screenshots yet", cx)
                }
                _ => nothing(IconName::Search, "Nothing was found", cx),
            },
            _ => div()
                .relative()
                .size_full()
                .child(grid.track_scroll(&self.scroll).size_full())
                .vertical_scrollbar(&self.scroll),
        };
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    // Without a selection these belong to the search field.
                    _ if this.selected.is_empty() => {}
                    "delete" => this.delete_selected(window, cx),
                    "escape" => {
                        this.selected.clear();
                        cx.notify();
                    }
                    _ => {}
                }
            }))
            .child(
                div()
                    .px(px(PADDING))
                    .py_3()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().popover)
                    .child(bar.h(px(32.))),
            )
            .child(div().flex_1().min_h_0().child(content))
            .child(
                div()
                    .px(px(PADDING))
                    .py_1p5()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Nothing is recorded while you look at this."),
            )
    }

    fn search_bar(&self, cx: &mut Context<Self>) -> Div {
        let this = cx.entity().downgrade();
        let (words, day) = self.filter(cx);
        let delete = Button::new("delete-menu")
            .icon(IconName::Trash)
            .label("Delete")
            .dropdown_caret(true)
            .disabled(self.shots.is_empty())
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let item = |label: &'static str, title: String, request: Request| {
                    let this = this.clone();
                    PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        let (title, request) = (title.clone(), request.clone());
                        let _ =
                            this.update(cx, |this, cx| this.confirm(title, request, window, cx));
                    })
                };
                let last = |label: &'static str, seconds| {
                    let title = format!("Delete the {}?", label.to_lowercase());
                    item(label, title, Request::DeleteLast { seconds })
                };
                let found = |words: &str, day: &Option<String>| Request::DeleteFound {
                    words: words.into(),
                    day: day.clone(),
                };
                let title = match (&words[..], &day) {
                    ("", None) => None,
                    ("", Some(day)) => Some(format!("Delete everything from {day}?")),
                    (words, None) => Some(format!("Delete all screenshots with “{words}”?")),
                    (words, Some(day)) => {
                        Some(format!("Delete all screenshots with “{words}” from {day}?"))
                    }
                };
                let today = Local::now().format("%Y-%m-%d").to_string();
                menu.when_some(title, |menu, title| {
                    menu.item(item("Everything found", title, found(&words, &day)))
                        .separator()
                })
                .item(last("Last 15 minutes", 15 * 60))
                .item(last("Last hour", 3600))
                .item(item(
                    "Today",
                    "Delete everything from today?".into(),
                    found("", &Some(today)),
                ))
                .separator()
                .item(
                    item(
                        "Whole history",
                        "Delete the whole history?".into(),
                        found("", &None),
                    )
                    .danger(),
                )
            });
        let icon = Icon::new(IconName::Search).text_color(cx.theme().muted_foreground);
        h_flex()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&self.words).prefix(icon.small()).cleanable(true)),
            )
            .child(
                div().w(px(160.)).child(
                    DatePicker::new(&self.day)
                        .placeholder("Any day")
                        .cleanable(true),
                ),
            )
            .child(delete)
    }

    fn selection_bar(&self, cx: &mut Context<Self>) -> Div {
        h_flex()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .text_sm()
                    .font_medium()
                    .child(format!("{} selected", self.selected.len())),
            )
            .child(
                Button::new("unselect")
                    .label("Cancel")
                    .ghost()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.selected.clear();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("delete-selected")
                    .icon(IconName::Trash)
                    .label("Delete")
                    .danger()
                    .on_click(cx.listener(|this, _, window, cx| this.delete_selected(window, cx))),
            )
    }

    fn tile(
        &self,
        index: usize,
        picture: Size<Pixels>,
        searching: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(shot) = self.shots.get(index) else {
            return div().into_any_element(); // deleted since the rows were made
        };
        let theme = cx.theme();
        let selected = self.selected.contains(&shot.id);
        let line = || div().h(px(LINE_HEIGHT)).truncate().text_xs();
        let image = self.thumbnails.get(&shot.id).cloned().flatten();
        v_flex()
            .id(("shot", shot.id as u64))
            .group("shot")
            .relative()
            .w(picture.width)
            .flex_none()
            .gap_1()
            .cursor_pointer()
            .tab_index(0) // Enter opens it, too
            .child(
                div()
                    .h(picture.height)
                    .w_full()
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .rounded(theme.radius)
                    .bg(theme.muted)
                    .shadow_xs()
                    .group_hover("shot", |style| style.border_color(theme.ring))
                    .when(selected, |frame| {
                        frame.border_2().border_color(theme.primary)
                    })
                    .children(image.map(|image| {
                        // Only what is far from the shape of the tile gets bars.
                        let (width, height) = (image.size(0).width.0, image.size(0).height.0);
                        let shape = width as f32 / height as f32;
                        fit(
                            image,
                            match (1.5..1.9).contains(&shape) {
                                true => ObjectFit::Cover,
                                false => ObjectFit::Contain,
                            },
                        )
                        .rounded(theme.radius - px(1.))
                    })),
            )
            .child(
                line()
                    .flex()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .font_medium()
                            .child(shot.time.get(11..16).unwrap_or_default().to_string()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(shot.screen.clone()),
                    ),
            )
            .when(searching, |tile| {
                let text = shot.text.as_deref().unwrap_or_default();
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                tile.child(line().text_color(theme.muted_foreground).child(text))
            })
            .child(
                div()
                    .absolute()
                    .top_2()
                    .left_2()
                    .when(self.selected.is_empty(), |corner| {
                        corner
                            .invisible()
                            .group_hover("shot", |style| style.visible())
                    })
                    // Otherwise the click would open the screenshot as well.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Checkbox::new(("select", shot.id as u64))
                            .checked(selected)
                            .on_change(cx.listener(move |this, _: &bool, window, cx| {
                                this.select(index, window.modifiers().shift, window, cx)
                            })),
                    ),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                let keys = event.modifiers();
                match keys.shift || keys.control || !this.selected.is_empty() {
                    true => this.select(index, keys.shift, window, cx),
                    false => this.show(index, window, cx),
                }
            }))
            .into_any_element()
    }

    fn single(&self, open: &Open, window: &Window, cx: &mut Context<Self>) -> Div {
        let step = |id: &'static str, icon, tooltip: &'static str, step: isize| {
            let index = open.index.checked_add_signed(step);
            Button::new(id)
                .icon(icon)
                .tooltip(tooltip)
                .ghost()
                .disabled(index.is_none_or(|index| index >= self.shots.len()))
        };
        let size = open.image.as_ref().map(|image| {
            let pixels = image.size(0);
            let scale = window.scale_factor();
            size(
                px(pixels.width.0 as f32 / scale),
                px(pixels.height.0 as f32 / scale),
            )
        });
        let picture = match (open.image.clone(), size) {
            (Some(image), Some(size)) if open.actual_size => div()
                .size_full()
                .overflow_scrollbar()
                .child(img(image).w(size.width).h(size.height).flex_none())
                .into_any_element(),
            (Some(image), _) => fit(image, ObjectFit::ScaleDown).into_any_element(),
            _ => div().into_any_element(),
        };
        let shot = self.shots.get(open.index);
        let (icon, tooltip) = match open.actual_size {
            true => (IconName::Minimize, "Fit into the window"),
            false => (IconName::Maximize, "Actual size"),
        };
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "left" => this.step(-1, window, cx),
                    "right" => this.step(1, window, cx),
                    "delete" => this.delete_open(window, cx),
                    "escape" => this.close(window, cx),
                    _ => {}
                }
            }))
            .child(
                h_flex()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().popover)
                    .child(
                        Button::new("back")
                            .icon(IconName::ArrowLeft)
                            .tooltip("Back")
                            .ghost()
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .children(shot.map(|shot| {
                                let clock = shot.time.get(11..).unwrap_or_default();
                                let title = format!("{}, {clock}", day_name(&shot.time));
                                div().truncate().text_sm().font_medium().child(title)
                            }))
                            .children(shot.map(|shot| {
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(shot.screen.clone())
                            })),
                    )
                    .child(
                        step("newer", IconName::ChevronLeft, "Newer", -1)
                            .on_click(cx.listener(|this, _, window, cx| this.step(-1, window, cx))),
                    )
                    .child(
                        step("older", IconName::ChevronRight, "Older", 1)
                            .on_click(cx.listener(|this, _, window, cx| this.step(1, window, cx))),
                    )
                    .child(
                        Button::new("size")
                            .icon(icon)
                            .tooltip(tooltip)
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(open) = &mut this.open {
                                    open.actual_size = !open.actual_size;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("save")
                            .icon(IconName::Download)
                            .tooltip("Save as a picture")
                            .ghost()
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    )
                    .child(
                        Button::new("delete")
                            .icon(IconName::Trash)
                            .tooltip("Delete")
                            .ghost()
                            .on_click(
                                cx.listener(|this, _, window, cx| this.delete_open(window, cx)),
                            ),
                    ),
            )
            .child(div().flex_1().min_h_0().p_4().child(picture))
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .px_4()
                    .py_3()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().popover)
                    .child(
                        div().flex_1().min_w_0().h(px(110.)).child(
                            div()
                                .size_full()
                                .overflow_y_scrollbar()
                                .child(Label::new(open.text.clone()).text_xs().selectable(true)),
                        ),
                    )
                    .child(
                        Clipboard::new("copy-text")
                            .tooltip("Copy the text")
                            .value(open.text.clone()),
                    ),
            )
    }
}

impl Render for Gallery {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.open {
            Some(open) => self.single(open, window, cx),
            None => self.grid(cx),
        }
    }
}

/// Fills the place of the grid when there is none.
fn nothing(icon: IconName, text: impl Into<SharedString>, cx: &App) -> Div {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .text_color(cx.theme().muted_foreground)
        .child(Icon::new(icon).with_size(px(36.)))
        .child(div().text_sm().child(text.into()))
}

/// The whole image in the space that there is. Unless it is placed absolutely, GPUI makes it as high
/// as its width demands.
fn fit(image: Arc<RenderImage>, how: ObjectFit) -> Div {
    let image = img(image).absolute().top_0().left_0().size_full();
    div().relative().size_full().child(image.object_fit(how))
}

/// The day of a time like 2026-12-29 14:05:00, in words
pub fn day_name(time: &str) -> String {
    let date = time.get(..10).unwrap_or(time);
    let Ok(day) = NaiveDate::parse_from_str(date, "%Y-%m-%d") else {
        return date.into();
    };
    match (Local::now().date_naive() - day).num_days() {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        _ => day.format("%A, %-d %B %Y").to_string(),
    }
}

fn save_png(webp: &[u8], path: &Path) -> Result<()> {
    let image = webp::Decoder::new(webp)
        .decode()
        .context("Broken screenshot")?;
    let color = match image.is_alpha() {
        true => ExtendedColorType::Rgba8,
        false => ExtendedColorType::Rgb8,
    };
    let (width, height) = (image.width(), image.height());
    let png = image::ImageFormat::Png;
    Ok(image::save_buffer_with_format(
        path, &image, width, height, color, png,
    )?)
}

/// Turns WebP into what the graphics card wants, scaled down to `max_width`.
fn decode(webp: &[u8], max_width: u32) -> Result<Arc<RenderImage>> {
    let image = webp::Decoder::new(webp)
        .decode()
        .context("Broken screenshot")?;
    let (width, height) = (image.width(), image.height());
    let channels = if image.is_alpha() { 4 } else { 3 };
    let bgra = image
        .chunks_exact(channels)
        .flat_map(|p| [p[2], p[1], p[0], 255])
        .collect();
    let mut bgra = RgbaImage::from_raw(width, height, bgra).context("Broken screenshot")?;
    if width > max_width {
        let height = (height as u64 * max_width as u64 / width as u64).max(1);
        bgra = imageops::thumbnail(&bgra, max_width, height as u32);
    }
    Ok(Arc::new(RenderImage::new(vec![Frame::new(bgra)])))
}

// In a module, because GPUI has its own `test`.
#[cfg(test)]
mod tests {
    #[test]
    fn decode_scales_down_and_keeps_the_colours() {
        let red = [200, 30, 10].repeat(64 * 32);
        let webp = webp::Encoder::from_rgb(&red, 64, 32).encode(90.);
        for (max_width, expected) in [(u32::MAX, (64, 32)), (16, (16, 8))] {
            let image = super::decode(&webp, max_width).unwrap();
            assert_eq!((image.size(0).width.0, image.size(0).height.0), expected);
            let pixel = &image.as_bytes(0).unwrap()[..4];
            assert!(pixel[0] < 40 && pixel[2] > 170 && pixel[3] == 255); // BGRA
        }
        assert!(super::decode(b"image", 16).is_err());

        let name = format!("work-history-test-{}.png", crate::random_hex());
        let path = std::env::temp_dir().join(name);
        super::save_png(&webp, &path).unwrap();
        let png = std::fs::read(&path).unwrap();
        assert!(png.starts_with(b"\x89PNG") && png[16..24] == [0, 0, 0, 64, 0, 0, 0, 32]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn days_have_names() {
        let today = chrono::Local::now().date_naive();
        let at = |ago| format!("{} 14:05:00", today - chrono::Days::new(ago));
        assert_eq!(super::day_name(&at(0)), "Today");
        assert_eq!(super::day_name(&at(1)), "Yesterday");
        assert_eq!(
            super::day_name("2024-02-29 00:00:00"),
            "Thursday, 29 February 2024"
        );
        assert_eq!(super::day_name("?"), "?");
    }
}
