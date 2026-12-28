//! Looking through the recorded screenshots: a grid, newest first, and a view of a single one.

use crate::control::{Client, PAGE};
use crate::db::Shot;
use anyhow::{Context as _, Result};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::date_picker::{DatePicker, DatePickerEvent, DatePickerState};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use image::{Frame, RgbaImage, imageops};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

/// The grid has as many columns of about this width as fit.
const TILE_WIDTH: f32 = 250.;
const TILE_HEIGHT: f32 = 150.;
/// How many thumbnails are loaded at the same time
const LOADERS: usize = 4;
/// How many thumbnails outside of the visible part are kept in memory, in both directions
const KEEP: usize = 40;

pub struct Gallery {
    client: Arc<Client>,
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
    scroll: UniformListScrollHandle,
    open: Option<Open>,
    focus: FocusHandle,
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
            scroll: UniformListScrollHandle::new(),
            open: None,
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

    /// Loads the page that starts at `offset`.
    fn load(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.loading = true;
        let (search, client) = (self.search, self.client.clone());
        let words = self.words.read(cx).value().to_string();
        let day = self.day.read(cx).date_time().format("%Y-%m-%d");
        let page = cx.background_spawn(async move {
            client.shots(words, day.map(|day| day.to_string()), offset as u32)
        });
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
        let width = (TILE_WIDTH * 1.2 * window.scale_factor()) as u32;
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

    // ---- What it looks like ----

    fn grid(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let columns = ((f32::from(window.viewport_size().width) / TILE_WIDTH) as usize).max(1);
        let rows = self.shots.len().div_ceil(columns);
        let grid = uniform_list(
            "shots",
            rows,
            cx.processor(move |this, rows: Range<usize>, window, cx| {
                // Also called for the first row alone, to measure it, but before the visible
                // rows. That is why the loading waits until all calls are done.
                this.visible = rows.start * columns..rows.end * columns;
                cx.defer_in(window, |this, window, cx| {
                    this.load_thumbnails(window, cx);
                    this.load_more(this.visible.end, cx);
                });
                rows.map(|row| {
                    let tiles = row * columns..(row + 1) * columns;
                    h_flex()
                        .w_full()
                        .items_start()
                        .gap_3()
                        .pb_3()
                        .children(tiles.map(|index| this.tile(index, cx)))
                })
                .collect::<Vec<_>>()
            }),
        );
        let message = match (&self.error, self.shots.is_empty(), self.loading) {
            (Some(error), ..) => Some(error.clone()),
            (None, true, false) => Some("Nothing was found.".into()),
            _ => None,
        };
        v_flex()
            .size_full()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.words).cleanable(true)),
                    )
                    .child(
                        div().w(px(180.)).child(
                            DatePicker::new(&self.day)
                                .placeholder("Any day")
                                .cleanable(true),
                        ),
                    ),
            )
            .children(message.map(|text| div().text_sm().child(text)))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(grid.track_scroll(&self.scroll).size_full())
                    .vertical_scrollbar(&self.scroll),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Nothing is recorded while you look at this."),
            )
    }

    fn tile(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(shot) = self.shots.get(index) else {
            return div().flex_1().into_any_element(); // fills up the last row
        };
        let searching = !self.words.read(cx).value().trim().is_empty();
        let line = || div().w_full().truncate().text_xs();
        let image = self.thumbnails.get(&shot.id).cloned().flatten();
        v_flex()
            .id(("shot", shot.id as u64))
            .flex_1()
            .min_w_0()
            .gap_1()
            .cursor_pointer()
            .rounded(cx.theme().radius)
            .tab_index(0) // Enter opens it, too
            .focus_visible(|style| style.bg(cx.theme().accent))
            .child(
                div()
                    .h(px(TILE_HEIGHT))
                    .w_full()
                    .overflow_hidden()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().muted)
                    .hover(|style| style.border_color(cx.theme().foreground))
                    .children(image.map(|image| fit(image, ObjectFit::Contain))),
            )
            .child(line().child(caption(shot)))
            .when(searching, |tile| {
                let text = shot.text.as_deref().unwrap_or_default();
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                tile.child(line().text_color(cx.theme().muted_foreground).child(text))
            })
            .on_click(cx.listener(move |this, _, window, cx| this.show(index, window, cx)))
            .into_any_element()
    }

    fn single(&self, open: &Open, window: &Window, cx: &mut Context<Self>) -> Div {
        let step = |id: &'static str, label: &'static str, step: isize, cx: &mut Context<Self>| {
            let index = open.index.checked_add_signed(step);
            Button::new(id)
                .label(label)
                .disabled(index.is_none_or(|index| index >= self.shots.len()))
                .on_click(cx.listener(move |this, _, window, cx| this.step(step, window, cx)))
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
        v_flex()
            .size_full()
            .gap_3()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "left" => this.step(-1, window, cx),
                    "right" => this.step(1, window, cx),
                    "escape" => this.close(window, cx),
                    _ => {}
                }
            }))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("back")
                            .label("Back")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .children(self.shots.get(open.index).map(caption)),
                    )
                    .child(
                        Button::new("size")
                            .label(if open.actual_size {
                                "Fit"
                            } else {
                                "Actual size"
                            })
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(open) = &mut this.open {
                                    open.actual_size = !open.actual_size;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(step("newer", "← Newer", -1, cx))
                    .child(step("older", "Older →", 1, cx)),
            )
            .child(div().flex_1().min_h_0().child(picture))
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .p_3()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().muted)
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
            None => self.grid(window, cx),
        }
    }
}

/// The whole image in the space that there is. Unless it is placed absolutely, GPUI makes it as high
/// as its width demands.
fn fit(image: Arc<RenderImage>, how: ObjectFit) -> Div {
    let image = img(image).absolute().top_0().left_0().size_full();
    div().relative().size_full().child(image.object_fit(how))
}

/// Date and time without the seconds, and the screen
fn caption(shot: &Shot) -> String {
    let time = shot.time.get(..16).unwrap_or(&shot.time);
    format!("{time} on {}", shot.screen)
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
    }
}
