use super::{
    config::{Behavior, Item, ItemId},
    Contents, Panel, Slot, HEIGHT,
};
use ab_glyph::{Font, FontRef, GlyphId, ScaleFont};
use lock_common::bar::{BatteryWarning, Status};
use std::{cell::RefCell, collections::HashMap};

const BACKGROUND: u32 = 0xff243c50;
const MENU_BG: u32 = 0xff192f43;
const FOREGROUND: u32 = 0xffe0e8f0;
const ACCENT: u32 = 0xff80d8ff;
const REMOTE_ACCENT: u32 = 0xffd5ba84;
const ICON: usize = 16;
const GAP: usize = 6;
const PAD: usize = 8;
const PANEL_WIDTH: usize = 1200;
pub(super) const CARD_HEIGHT: u32 = 88;

pub(super) struct Typeface {
    height: f32,
    font: FontRef<'static>,
    masks: RefCell<HashMap<(GlyphId, usize), Mask>>,
}

#[derive(Default)]
struct Mask {
    x: i32,
    y: i32,
    width: usize,
    alpha: Vec<u8>,
}

impl Typeface {
    pub fn new(height: f32) -> Self {
        Self {
            height,
            font: FontRef::try_from_slice(include_bytes!("../../fonts/LiberationSans-Regular.ttf"))
                .expect("bundled Liberation Sans"),
            masks: RefCell::default(),
        }
    }

    fn id(&self, ch: char) -> GlyphId {
        let id = self.font.glyph_id(ch);
        if id.0 == 0 {
            self.font.glyph_id('?')
        } else {
            id
        }
    }

    // Keep fractional advances until painting so long labels don't drift.
    fn layout(&self, text: &str, limit: usize) -> (Vec<(GlyphId, f32)>, usize) {
        let font = self.font.as_scaled(self.height);
        let mut glyphs = Vec::new();
        let mut pen = 0.;
        for ch in text.chars() {
            let id = self.id(ch);
            let x = pen + glyphs.last().map_or(0., |&(prev, _)| font.kern(prev, id));
            let end = x + font.h_advance(id);
            if end > limit as f32 {
                let dots = self.id('…');
                while pen + font.h_advance(dots) > limit as f32 {
                    let Some((_, start)) = glyphs.pop() else {
                        return (glyphs, 0);
                    };
                    pen = start;
                }
                glyphs.push((dots, pen));
                pen += font.h_advance(dots);
                break;
            }
            glyphs.push((id, x));
            pen = end;
        }
        (glyphs, pen.ceil() as usize)
    }

    fn width(&self, text: &str) -> usize {
        self.layout(text, usize::MAX).1
    }

    fn wrap<'a>(&self, text: &'a str, width: usize) -> (&'a str, &'a str) {
        let font = self.font.as_scaled(self.height);
        let mut pen = 0.;
        let mut previous = None;
        let mut space = None;
        for (i, ch) in text.char_indices() {
            let id = self.id(ch);
            pen += previous.map_or(0., |p| font.kern(p, id)) + font.h_advance(id);
            if ch.is_whitespace() {
                space = Some(i);
            }
            if pen > width as f32 {
                let (line, rest) = text.split_at(space.unwrap_or(i));
                return (line, rest.trim_start());
            }
            previous = Some(id);
        }
        (text, "")
    }

    fn edit_line(&self, prefix: &str, value: &str, width: usize) -> String {
        let room = width.saturating_sub(2 * PAD + self.width("_") + 2);
        let prefix = if self.width(prefix) <= room / 2 {
            prefix
        } else {
            ""
        };
        let font = self.font.as_scaled(self.height);
        let mut left = (room - self.width(prefix)) as f32;
        let mut start = value.len();
        let mut next = None;
        for (index, ch) in value.char_indices().rev() {
            let id = self.id(ch);
            left -= font.h_advance(id) + next.map_or(0., |n| font.kern(id, n));
            if left < 0. {
                break;
            }
            start = index;
            next = Some(id);
        }
        format!("{prefix}{}_", &value[start..])
    }

    fn rasterize(&self, id: GlyphId, scale: usize) -> Mask {
        let glyph = id.with_scale(self.height * scale as f32);
        let Some(outline) = self.font.outline_glyph(glyph) else {
            return Mask::default();
        };
        let bounds = outline.px_bounds();
        let width = bounds.width() as usize;
        let mut alpha = vec![0; width * bounds.height() as usize];
        outline.draw(|x, y, c| alpha[y as usize * width + x as usize] = (c * 255.).round() as u8);
        Mask {
            x: bounds.min.x as i32,
            y: bounds.min.y as i32,
            width,
            alpha,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    pub fn contains(self, (x, y): (f64, f64)) -> bool {
        x >= self.x as f64
            && x < (self.x + self.w) as f64
            && y >= self.y as f64
            && y < (self.y + self.h) as f64
    }
}

#[derive(Clone, Copy)]
pub(super) enum Target {
    Action(usize),
    Result(usize),
    Pick(usize),
    Identity(usize),
    Back,
    Item(ItemId),
    Option { item: ItemId, index: usize },
    Submit,
    Cancel,
}

pub(super) fn paint(
    bytes: &mut [u8],
    size: (u32, u32),
    scale: usize,
    contents: &Contents<'_>,
    panel: Option<&Panel>,
) -> Vec<(Rect, Target)> {
    let (w, h) = (size.0 as usize, size.1 as usize);
    let mut canvas = Canvas {
        font: contents.font,
        bytes,
        stride: w * scale * 4,
        scale,
    };
    canvas.bytes.fill(0);
    let top = Rect {
        x: 0,
        y: 0,
        w,
        h: h.min(HEIGHT as usize),
    };
    canvas.fill(top, BACKGROUND);
    let mut hits = Vec::new();
    let available = canvas.status(top, contents.status);
    let plain_bar = contents.config.regions.iter().all(Vec::is_empty)
        && contents.input.items().next().is_none();

    for region in 0..2 {
        let x = region * available / 3;
        let mut bounds = Rect {
            x,
            w: (region + 1) * available / 3 - x,
            ..top
        };
        if region == 0 {
            if let Some(hit) = canvas.label(
                bounds,
                &Slot {
                    text: String::new(),
                    icon: Some('⠿'),
                },
                0,
            ) {
                hits.push((hit, Target::Item(ItemId::Apps)));
                bounds.x += hit.w;
                bounds.w -= hit.w;
            }
        }
        if let Some(item) = contents.config.regions[region].first() {
            if region == 1 {
                bounds.w /= 2;
            }
            let align = if region == 1 { 2 } else { region };
            canvas.item(
                bounds,
                item,
                ItemId::Local { region, index: 0 },
                align,
                &mut hits,
            );
            if region == 1 {
                let x = bounds.x + bounds.w;
                canvas.label(
                    Rect {
                        x,
                        w: 2 * available / 3 - x,
                        ..bounds
                    },
                    contents.caption,
                    0,
                );
            }
        } else if region == 1 && !plain_bar {
            canvas.label(bounds, contents.caption, 1);
        }
    }

    let right_start = 2 * available / 3;
    let mut right = available;
    if let Some(item) = contents.notification_item {
        if let Some(hit) = canvas.item(
            Rect {
                x: right_start,
                w: right - right_start,
                ..top
            },
            item,
            ItemId::Notifications,
            2,
            &mut hits,
        ) {
            right = hit.x;
        }
    }
    if plain_bar {
        canvas.label(
            Rect {
                x: right_start,
                w: right - right_start,
                ..top
            },
            contents.caption,
            2,
        );
    }
    let local = &contents.config.regions[2];
    for (index, item) in local.iter().enumerate().rev() {
        let width = (right - right_start) / (index + 1);
        if let Some(hit) = canvas.item(
            Rect {
                x: right - width,
                w: width,
                ..top
            },
            item,
            ItemId::Local { region: 2, index },
            2,
            &mut hits,
        ) {
            right = hit.x;
        }
    }
    for (id, item) in contents.input.items().rev() {
        let width = (right - right_start).min(160);
        if let Some(hit) = canvas.item(
            Rect {
                x: right - width,
                w: width,
                ..top
            },
            item,
            id,
            2,
            &mut hits,
        ) {
            right = hit.x;
        }
    }

    let width = w.min(PANEL_WIDTH);
    let card = Rect {
        x: w - width,
        y: HEIGHT as usize,
        w: width,
        h: CARD_HEIGHT as usize,
    };
    let Some(panel) = panel else {
        if let Some(preview) = &contents.notifications.summary {
            if card.y + card.h <= h {
                canvas.font = contents.search_font;
                canvas.card(card, preview);
                if contents.notification_item.is_some() {
                    hits.push((card, Target::Item(ItemId::Notifications)));
                }
            }
        }
        return hits;
    };
    let item_id = panel.item();
    let region = item_id.region();
    let anchor = hits
        .iter()
        .find_map(|(hit, target)| match target {
            Target::Item(id) if *id == item_id => Some(hit.x + hit.w),
            _ => None,
        })
        .unwrap_or(w);
    let place = |width| [0, (w - width) / 2, anchor.saturating_sub(width)][region];
    match panel {
        Panel::Menu { menu, page, .. } => {
            let preview = &menu.preview;
            let card = Rect {
                x: place(width),
                h: if menu.header() { card.h } else { 0 },
                ..card
            };
            canvas.font = contents.search_font;
            if menu.header() {
                if h < card.y + card.h {
                    return hits;
                }
                canvas.card(card, preview);
                hits.push((card, Target::Cancel));
            }
            let first = menu.cursor / page * page;
            let mut row = Rect {
                y: card.y + card.h,
                h: super::search::ROW_HEIGHT as usize,
                ..card
            };
            for (index, action) in preview.menu.iter().enumerate().skip(first).take(*page) {
                if row.y + row.h > h {
                    break;
                }
                canvas.fill(
                    row,
                    if index == menu.cursor && !action.disabled {
                        0xff33648a
                    } else {
                        MENU_BG
                    },
                );
                let text = if action.disabled {
                    format!("{} (unavailable)", action.label)
                } else {
                    action.label.clone()
                };
                canvas.label(
                    row,
                    &Slot {
                        text,
                        icon: symbol(&action.icon),
                    },
                    0,
                );
                hits.push((row, Target::Action(index)));
                row.y += row.h;
            }
        }
        Panel::Inbox { lines, first } => {
            canvas.font = contents.search_font;
            let line = super::search::ROW_HEIGHT as usize;
            let bottom = h.min(card.y + lines * line);
            if bottom < card.y + line {
                return hits;
            }
            let header = Rect { h: line, ..card };
            canvas.fill(header, BACKGROUND);
            let messages = &contents.notifications.recent;
            let title = if messages.is_empty() {
                "No notifications".to_string()
            } else {
                format!("Notifications  {}/{}   ↑ ↓", first + 1, messages.len())
            };
            canvas.label(
                header,
                &Slot {
                    text: title,
                    icon: Some('🔔'),
                },
                0,
            );
            hits.push((header, Target::Cancel));
            let mut bounds = Rect {
                y: card.y + line,
                ..card
            };
            for (index, message) in messages.iter().enumerate().skip(*first) {
                if bounds.y + bounds.h > bottom {
                    break;
                }
                canvas.card(bounds, &message.preview);
                hits.push((
                    bounds,
                    Target::Option {
                        item: item_id,
                        index,
                    },
                ));
                bounds.y += bounds.h;
            }
        }
        Panel::Search(search) => {
            canvas.font = contents.search_font;
            let row_h = super::search::ROW_HEIGHT as usize;
            let row = |n: usize| Rect {
                x: 0,
                y: HEIGHT as usize + (n - 1) * row_h,
                w: width,
                h: row_h,
            };
            if h < HEIGHT as usize + row_h {
                return hits;
            }
            if let Some(picker) = &search.picker {
                let label = |text| Slot { text, icon: None };
                canvas.fill(row(1), BACKGROUND);
                canvas.label(row(1), &label(format!("< Back    {}", picker.title)), 0);
                hits.push((row(1), Target::Back));
                if picker.confirm_system {
                    if row(2).y + row_h <= h {
                        canvas.fill(row(2), 0xff763828);
                        canvas.label(row(2), &label("Run as system? Grants access to your desktop and home. Click or press Enter to confirm.".into()), 0);
                        hits.push((row(2), Target::Submit));
                    }
                } else if let Some(input) = &picker.input {
                    if row(2).y + row_h <= h {
                        canvas.fill(row(2), MENU_BG);
                        let prompt = picker.error.as_ref().map_or_else(
                            || "New compartment (Enter to launch): ".into(),
                            |e| format!("{e} · Retry: "),
                        );
                        let text = canvas.font.edit_line(&prompt, input, width);
                        canvas.label(row(2), &label(text), 0);
                        hits.push((row(2), Target::Submit));
                    }
                } else {
                    let first = picker.cursor / search.page * search.page;
                    for (offset, index) in (first..picker.count()).take(search.page).enumerate() {
                        let bounds = row(offset + 2);
                        if bounds.y + bounds.h > h {
                            break;
                        }
                        let text = match picker.choices.get(index) {
                            Some((text, _)) => text.clone(),
                            None if index == picker.choices.len() => "+ New compartment…".into(),
                            None => "Run as system…".into(),
                        };
                        canvas.fill(
                            bounds,
                            if index == picker.cursor {
                                0xff33648a
                            } else {
                                MENU_BG
                            },
                        );
                        canvas.label(bounds, &label(text), 0);
                        hits.push((bounds, Target::Identity(index)));
                    }
                }
                return hits;
            }
            let name = if search.open.is_some() {
                "Open with"
            } else if search.item == ItemId::Apps {
                "Apps + Windows"
            } else {
                "Windows"
            };
            let count = search.matches.len();
            let current = if count == 0 { 0 } else { search.cursor + 1 };
            let prefix = format!("{name} {current}/{count} > ");
            canvas.fill(row(1), BACKGROUND);
            canvas.label(
                row(1),
                &Slot {
                    text: canvas.font.edit_line(&prefix, &search.query, width),
                    icon: None,
                },
                0,
            );
            let first = search.cursor / search.page * search.page;
            for offset in 0..search.page {
                let index = first + offset;
                let bounds = row(offset + 2);
                if bounds.y + bounds.h > h {
                    break;
                }
                if let Some(&i) = search.matches.get(index) {
                    canvas.fill(
                        bounds,
                        if index == search.cursor {
                            0xff33648a
                        } else {
                            MENU_BG
                        },
                    );
                    let mut body = bounds;
                    if search.rows[i].selectable_identity() && width >= 96 {
                        body.w -= 44;
                        let button = Rect {
                            x: bounds.x + body.w,
                            w: 44,
                            ..bounds
                        };
                        canvas.fill(button, BACKGROUND);
                        canvas.label(
                            button,
                            &Slot {
                                text: "›".into(),
                                icon: None,
                            },
                            1,
                        );
                        hits.push((button, Target::Pick(index)));
                    }
                    canvas.result(body, &search.rows[i]);
                    hits.push((body, Target::Result(index)));
                } else if index == 0 {
                    let message = if search.loading {
                        "Finding applications..."
                    } else if search.item == ItemId::Apps && search.rows.is_empty() {
                        "No desktop applications found"
                    } else {
                        "No matches"
                    };
                    canvas.fill(bounds, MENU_BG);
                    canvas.label(
                        bounds,
                        &Slot {
                            text: message.into(),
                            icon: None,
                        },
                        0,
                    );
                }
            }
        }
        Panel::Prompt(prompt) if h >= 4 * HEIGHT as usize => {
            let width = w.min(480);
            let x = place(width);
            let row = |row: usize| Rect {
                x,
                y: row * HEIGHT as usize,
                w: width,
                h: HEIGHT as usize,
            };
            for index in 1..=3 {
                canvas.fill(row(index), MENU_BG);
            }
            let notice = match item_id {
                ItemId::Remote { .. } => format!("Remote: {}", prompt.input.prompt),
                ItemId::Local { .. } | ItemId::Notifications | ItemId::Windows | ItemId::Apps => {
                    prompt.input.prompt.clone()
                }
            };
            canvas.label(
                row(1),
                &Slot {
                    text: notice,
                    icon: None,
                },
                0,
            );
            canvas.label(
                row(2),
                &Slot {
                    text: contents.font.edit_line("", &prompt.value, width),
                    icon: None,
                },
                0,
            );
            let send = Rect {
                w: width / 2,
                ..row(3)
            };
            let cancel = Rect {
                x: x + send.w,
                w: width - send.w,
                ..row(3)
            };
            for (rect, text, target) in [
                (send, "Send", Target::Submit),
                (cancel, "Cancel", Target::Cancel),
            ] {
                canvas.label(
                    rect,
                    &Slot {
                        text: text.into(),
                        icon: None,
                    },
                    1,
                );
                hits.push((rect, target));
            }
        }
        Panel::Prompt(_) => {}
    }
    hits
}

struct Canvas<'a> {
    font: &'a Typeface,
    bytes: &'a mut [u8],
    stride: usize,
    scale: usize,
}

impl Canvas<'_> {
    fn card(&mut self, bounds: Rect, preview: &super::Preview) {
        self.fill(bounds, MENU_BG);
        let mut row = Rect { h: 30, ..bounds };
        self.fill(row, BACKGROUND);
        self.label(
            row,
            &Slot {
                text: if preview.menu.is_empty() {
                    preview.title.clone()
                } else {
                    format!("{}  ›", preview.title)
                },
                icon: symbol(&preview.icon),
            },
            0,
        );
        let (first, rest) = self
            .font
            .wrap(&preview.body, bounds.w.saturating_sub(2 * PAD));
        row.y += row.h;
        row.h = 28;
        for text in [first, rest] {
            self.label(
                row,
                &Slot {
                    text: text.into(),
                    icon: None,
                },
                0,
            );
            row.y += row.h;
        }
        self.fill(
            Rect {
                y: bounds.y + bounds.h - 1,
                h: 1,
                ..bounds
            },
            BACKGROUND,
        );
    }

    fn status(&mut self, mut bounds: Rect, status: &Status) -> usize {
        let reserved = status
            .battery
            .map_or(0, |_| ICON + GAP + self.font.width("AC+ 100%") + 2 * PAD);
        if bounds.w >= reserved + self.font.width(&status.clock.text) + 2 * PAD {
            if let Some(hit) = self.label(bounds, &status.clock, 2) {
                bounds.w = hit.x;
            }
        }
        if let Some(battery) = status.battery {
            let label = battery.label();
            let width = (ICON + GAP + self.font.width(&label.text) + 2 * PAD).min(bounds.w);
            let cell = Rect {
                x: bounds.w - width,
                w: width,
                ..bounds
            };
            if let Some(level) = battery.warning() {
                self.fill(
                    cell,
                    match level {
                        BatteryWarning::Critical => 0xffb51d29,
                        BatteryWarning::Low => 0xff985300,
                    },
                );
            }
            if let Some(hit) = self.label(cell, &label, 2) {
                self.fill(
                    Rect {
                        x: hit.x + PAD + 2,
                        y: hit.y + (hit.h - ICON) / 2 + 5,
                        w: (battery.percent as usize + 5) / 10,
                        h: 6,
                    },
                    ACCENT,
                );
            }
            bounds.w = cell.x;
        }
        bounds.w
    }

    fn result(&mut self, bounds: Rect, row: &super::search::Row) {
        let mut name = bounds;
        if let Some(detail) = &row.detail {
            name.w = (bounds.w * 2 / 5).min(420);
            self.label(
                Rect {
                    x: bounds.x + name.w,
                    w: bounds.w - name.w,
                    ..bounds
                },
                detail,
                0,
            );
        }
        if let Some(image) = &row.image {
            if name.w >= 48 {
                self.image(name, 24, image, 32);
                name.x += 32;
                name.w -= 32;
            }
        }
        self.label(name, &row.label, 0);
    }

    fn image(&mut self, bounds: Rect, size: usize, image: &[u8], source: usize) {
        let side = size * self.scale;
        let x = (bounds.x + PAD) * self.scale;
        let y = (bounds.y + (bounds.h - size) / 2) * self.scale;
        for dy in 0..side {
            for dx in 0..side {
                let i = ((dy * source / side) * source + dx * source / side) * 4;
                let color = u32::from_be_bytes([255, image[i], image[i + 1], image[i + 2]]);
                self.blend(x + dx, y + dy, color.to_ne_bytes(), image[i + 3]);
            }
        }
    }

    fn blend(&mut self, x: usize, y: usize, color: [u8; 4], alpha: u8) {
        let start = y * self.stride + x * 4;
        let a = u16::from(alpha);
        for (dst, src) in self.bytes[start..start + 4].iter_mut().zip(color) {
            *dst = ((u16::from(src) * a + u16::from(*dst) * (255 - a) + 127) / 255) as u8;
        }
    }

    fn item(
        &mut self,
        bounds: Rect,
        item: &Item,
        id: ItemId,
        align: usize,
        hits: &mut Vec<(Rect, Target)>,
    ) -> Option<Rect> {
        let hit = if let Behavior::Menu {
            image: Some(icon), ..
        } = &item.behavior
        {
            let w = ICON + 2 * PAD;
            if bounds.w < w || bounds.h < ICON {
                return None;
            }
            let hit = Rect {
                x: bounds.x + (bounds.w - w) * align / 2,
                w,
                ..bounds
            };
            self.image(hit, ICON, &icon.rgba, icon.side);
            hit
        } else {
            self.label(bounds, &item.label, align)?
        };
        let color = match id {
            ItemId::Remote { .. } => REMOTE_ACCENT,
            ItemId::Notifications | ItemId::Windows | ItemId::Apps => ACCENT,
            ItemId::Local { .. } => {
                if matches!(&item.behavior, Behavior::Button(choice) if choice.action.is_none()) {
                    return Some(hit);
                }
                ACCENT
            }
        };
        hits.push((hit, Target::Item(id)));
        self.fill(
            Rect {
                y: hit.y + hit.h - 1,
                h: 1,
                ..hit
            },
            color,
        );
        Some(hit)
    }

    fn fill(&mut self, rect: Rect, color: u32) {
        let color = color.to_ne_bytes();
        let x = rect.x * self.scale * 4;
        let width = rect.w * self.scale * 4;
        for y in rect.y * self.scale..(rect.y + rect.h) * self.scale {
            let start = y * self.stride + x;
            for pixel in self.bytes[start..start + width].chunks_exact_mut(4) {
                pixel.copy_from_slice(&color);
            }
        }
    }

    /// Returns the visible label's hit box, including its padding.
    fn label(&mut self, rect: Rect, label: &Slot, align: usize) -> Option<Rect> {
        let available = rect.w.saturating_sub(2 * PAD);
        let icon_width = usize::from(label.icon.is_some()) * ICON;
        if rect.h < ICON || available < icon_width || label.is_empty() {
            return None;
        }
        let gap = if label.icon.is_some() { GAP } else { 0 };
        let (glyphs, text_width) = self
            .font
            .layout(&label.text, available.saturating_sub(icon_width + gap));
        if text_width == 0 && icon_width == 0 {
            return None;
        }
        let offset = icon_width + if text_width > 0 { gap } else { 0 };
        let width = offset + text_width + 2 * PAD;
        let x = rect.x + (rect.w - width) * align / 2;
        let hit = Rect {
            x,
            w: width,
            ..rect
        };
        if let Some(ch) = label.icon {
            if let Some(icon) = icon_bitmap(ch) {
                let y = rect.y + (rect.h - ICON) / 2;
                for (row, bits) in icon.into_iter().enumerate() {
                    for col in 0..ICON {
                        if bits & (0x8000 >> col) != 0 {
                            self.fill(
                                Rect {
                                    x: x + PAD + col,
                                    y: y + row,
                                    w: 1,
                                    h: 1,
                                },
                                ACCENT,
                            );
                        }
                    }
                }
            } else {
                let id = self.font.id(ch);
                let advance = self.font.font.as_scaled(self.font.height).h_advance(id);
                self.glyph(
                    hit,
                    id,
                    (x + PAD) as f32 + (ICON as f32 - advance) / 2.,
                    ACCENT,
                );
            }
        }
        for (id, pen) in glyphs {
            self.glyph(hit, id, (x + PAD + offset) as f32 + pen, FOREGROUND);
        }
        Some(hit)
    }

    fn glyph(&mut self, rect: Rect, id: GlyphId, x: f32, color: u32) {
        let scale = self.scale;
        let baseline = rect.y as f32
            + (rect.h as f32 - self.font.height) / 2.
            + self.font.font.as_scaled(self.font.height).ascent();
        let mut masks = self.font.masks.borrow_mut();
        if masks.len() >= 512 && !masks.contains_key(&(id, scale)) {
            masks.clear();
        }
        let mask = masks
            .entry((id, scale))
            .or_insert_with(|| self.font.rasterize(id, scale));
        if mask.width == 0 {
            return;
        }
        let left = (x * scale as f32).round() as i32 + mask.x;
        let top = (baseline * scale as f32).round() as i32 + mask.y;
        let color = color.to_ne_bytes();
        for (row, line) in mask.alpha.chunks_exact(mask.width).enumerate() {
            let y = (top + row as i32) as usize;
            if !(rect.y * scale..(rect.y + rect.h) * scale).contains(&y) {
                continue;
            }
            for (col, &a) in line.iter().enumerate() {
                let x = (left + col as i32) as usize;
                if a == 0 || !(rect.x * scale..(rect.x + rect.w) * scale).contains(&x) {
                    continue;
                }
                self.blend(x, y, color, a);
            }
        }
    }
}

// Native 16-pixel icons, independent of font coverage.
// Only local symbols. A publisher never chooses a file or image decoder.
pub(super) fn symbol(name: &str) -> Option<char> {
    match name.trim_end_matches("-symbolic") {
        "bell" | "notification" => Some('🔔'),
        "check" => Some('✓'),
        "mail" | "mail-unread" => Some('✉'),
        "settings" | "preferences-system" => Some('⚙'),
        "network" | "network-wireless" => Some('◎'),
        "power" | "system-shutdown" => Some('⏻'),
        n if n.starts_with("blueman") || n.starts_with("bluetooth") => Some('ᛒ'),
        _ => name
            .chars()
            .next()
            .filter(|c| c.len_utf8() == name.len() && !c.is_control() && !c.is_whitespace()),
    }
}

fn icon_bitmap(ch: char) -> Option<[u16; 16]> {
    Some(match ch {
        '🔋' => [
            0, 0, 0, 0xfffc, 0x8004, 0x8004, 0x8007, 0x8007, 0x8007, 0x8007, 0x8004, 0x8004,
            0xfffc, 0, 0, 0,
        ],
        'ᛒ' => [
            0x0100, 0x0180, 0x0140, 0x0120, 0x1110, 0x0920, 0x0540, 0x0380, 0x0380, 0x0540, 0x0920,
            0x1110, 0x0120, 0x0140, 0x0180, 0x0100,
        ],
        '✓' => [
            0, 0, 0, 0x0006, 0x000c, 0x0018, 0x0030, 0x0060, 0x30c0, 0x1980, 0x0f00, 0x0600, 0, 0,
            0, 0,
        ],
        '✉' => [
            0, 0, 0, 0x7ffe, 0x6006, 0x500a, 0x4812, 0x4422, 0x4242, 0x4182, 0x4002, 0x4002,
            0x7ffe, 0, 0, 0,
        ],
        '⏻' => [
            0x0180, 0x0180, 0x0180, 0x0990, 0x1998, 0x318c, 0x318c, 0x318c, 0x300c, 0x300c, 0x300c,
            0x1818, 0x0ff0, 0x07e0, 0, 0,
        ],
        '⚙' => [
            0, 0x0180, 0x0990, 0x1ff8, 0x0ff0, 0x1c38, 0x1818, 0x381c, 0x381c, 0x1818, 0x1c38,
            0x0ff0, 0x1ff8, 0x0990, 0x0180, 0,
        ],
        '◎' => [
            0, 0, 0x0ff0, 0x1818, 0x300c, 0x6006, 0x07e0, 0x0c30, 0x1818, 0, 0x03c0, 0x0420, 0,
            0x0180, 0x0180, 0,
        ],
        '🗗' => [
            0x0000, 0x07fe, 0x07fe, 0x0606, 0x0606, 0x7fe6, 0x7fe6, 0x6066, 0x6066, 0x607e, 0x6060,
            0x6060, 0x6060, 0x7fe0, 0x7fe0, 0x0000,
        ],
        '🔔' => [
            0x0180, 0x03c0, 0x0ff0, 0x1c38, 0x1818, 0x300c, 0x300c, 0x300c, 0x300c, 0x6006, 0x6006,
            0x7ffe, 0x7ffe, 0x0000, 0x03c0, 0x0180,
        ],
        '⠿' => [
            0x0000, 0x739c, 0x739c, 0x739c, 0x0000, 0x0000, 0x739c, 0x739c, 0x739c, 0x0000, 0x0000,
            0x739c, 0x739c, 0x739c, 0x0000, 0x0000,
        ],
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_and_low_battery_reserve_space_at_both_scales() {
        use lock_common::bar::Battery;
        let mut status = Status::default();
        status.clock.text = "09:05".into();
        let bounds = Rect {
            x: 0,
            y: 0,
            w: 320,
            h: HEIGHT as usize,
        };
        for scale in [1, 2] {
            let stride = bounds.w * scale * 4;
            let mut pixels = vec![0; stride * bounds.h * scale];
            let mut canvas = Canvas {
                bytes: &mut pixels,
                stride,
                scale,
                font: &Typeface::new(18.),
            };
            status.battery = None;
            let clock = canvas.status(bounds, &status);
            assert!(clock < bounds.w);
            for (percent, color) in [(20, 0xff985300u32), (10, 0xffb51d29)] {
                status.battery = Some(Battery {
                    percent,
                    charging: false,
                    plugged: false,
                    discharging: true,
                });
                let left = canvas.status(bounds, &status);
                assert!(left < clock);
                let offset = left * scale * 4;
                assert_eq!(&canvas.bytes[offset..offset + 4], &color.to_ne_bytes());
                for w in 0..150 {
                    assert!(canvas.status(Rect { w, ..bounds }, &status) <= w);
                }
            }
        }
    }

    #[test]
    fn tray_pixels_replace_title_and_keep_menu_target() {
        let icon = super::super::tray::Icon {
            side: 1,
            rgba: bytes::Bytes::from_static(&[255, 0, 0, 255]),
        };
        let title = "chrome_status_icon_1";
        let item = Item {
            label: Slot {
                text: title.into(),
                icon: None,
            },
            behavior: Behavior::Menu {
                menu: lock_common::bar::Menu::new(
                    lock_common::bar::MenuOrigin::Card,
                    lock_common::notify::service::Preview::new("", title, "").into(),
                ),
                choices: vec![],
                image: Some(icon),
            },
        };
        let id = ItemId::Remote {
            publisher: 1,
            index: 0,
        };
        let bounds = Rect {
            x: 0,
            y: 0,
            w: 160,
            h: HEIGHT as usize,
        };
        for scale in [1, 2] {
            let stride = bounds.w * scale * 4;
            let mut pixels = vec![0; stride * bounds.h * scale];
            let mut canvas = Canvas {
                bytes: &mut pixels,
                stride,
                scale,
                font: &Typeface::new(18.),
            };
            let mut hits = Vec::new();
            let hit = canvas.item(bounds, &item, id, 2, &mut hits).unwrap();
            assert_eq!(hit.w, ICON + 2 * PAD);
            assert!(
                matches!(hits.as_slice(), [(r, Target::Item(t))] if *t == id && r.contains((144., 12.)))
            );
            assert_eq!(
                pixels
                    .chunks_exact(4)
                    .filter(|p| *p == 0xffff0000u32.to_ne_bytes())
                    .count(),
                (ICON * scale).pow(2)
            );
        }
    }

    #[test]
    fn proportional_labels_scale_and_clip_to_click_targets() {
        let font = Typeface::new(18.);
        assert!(font.width("WWW") > 2 * font.width("iii"));
        let (clipped, width) = font.layout("Window manager", 60);
        assert!(width <= 60);
        assert_eq!(clipped.last().unwrap().0, font.id('…'));
        let tail = font.edit_line("Apps + Windows ", "é".repeat(80).as_str(), 140);
        assert!(tail.ends_with("é_") && font.width(&tail) <= 140 - 2 * PAD);
        for scale in [1, 2] {
            let stride = 160 * scale * 4;
            let mut bytes = vec![0; stride * HEIGHT as usize * scale];
            let mut canvas = Canvas {
                bytes: &mut bytes,
                stride,
                scale,
                font: &font,
            };
            let rect = Rect {
                x: 0,
                y: 0,
                w: 160,
                h: HEIGHT as usize,
            };
            canvas.fill(rect, BACKGROUND);
            let label = Slot {
                text: "Wi-Fi".into(),
                icon: None,
            };
            let hit = canvas.label(rect, &label, 2).unwrap();
            assert_eq!(hit.w, font.width("Wi-Fi") + 2 * PAD);
            assert_eq!(hit.x + hit.w, rect.w);
            let mut antialiased = false;
            for (i, px) in bytes.chunks_exact(4).enumerate() {
                if px != BACKGROUND.to_ne_bytes() {
                    assert!(i % (160 * scale) >= hit.x * scale);
                    antialiased |= px != FOREGROUND.to_ne_bytes();
                }
            }
            assert!(antialiased);
        }
    }
}
