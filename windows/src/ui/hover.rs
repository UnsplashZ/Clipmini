//! Passive hover preview shown beside the history panel.

use std::cell::Cell;
use std::rc::Rc;

use windows_reactor::*;

use crate::config::{
    HOVER_HEADER_GAP, HOVER_HEADER_HEIGHT, HOVER_PADDING, HOVER_WIDTH, RowKind,
};
use crate::ui::font::WithUiFont;
use crate::ui::strings::Strings;

#[derive(Clone)]
pub struct HoverInput {
    pub id: i64,
    pub kind: RowKind,
    pub summary: String,
    pub excerpt: bool,
    pub image: Option<Rc<Vec<u8>>>,
    pub image_size: Option<(u32, u32)>,
    pub image_display: Option<(f64, f64)>,
    pub loaded: bool,
    pub scale: f64,
    pub width: f64,
    pub height: f64,
    pub position: ScreenPoint,
    /// Panel-facing edge for the pointer accent: -1 left, 1 right, 0 none.
    pub indicator_side: i8,
    pub hwnd: Rc<Cell<isize>>,
    pub strings: Strings,
}

pub type WindowInput = HoverInput;

impl PartialEq for HoverInput {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.kind == other.kind
            && self.summary == other.summary
            && self.excerpt == other.excerpt
            && match (&self.image, &other.image) {
                (Some(left), Some(right)) => Rc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
            && self.image_size == other.image_size
            && self.image_display == other.image_display
            && self.loaded == other.loaded
            && self.scale == other.scale
            && self.width == other.width
            && self.height == other.height
            && self.position == other.position
            && self.indicator_side == other.indicator_side
            && Rc::ptr_eq(&self.hwnd, &other.hwnd)
            && self.strings == other.strings
    }
}

pub struct HoverWindow;

impl Component for HoverWindow {
    type Input = WindowInput;
    type Message = ();

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let hwnd = Rc::clone(&input.hwnd);
        let _ = context.run_window(move |handle| {
            let raw = handle.as_raw() as isize;
            hwnd.set(raw);
            crate::platform::process::make_preview_window(raw);
        });
        Self
    }

    fn update(&mut self, _: (), _: &ComponentContext<Self>) {}

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        let s = input.scale;
        let hwnd = Rc::clone(&input.hwnd);
        let position = input.position;
        context.use_effect(
            "hover-position",
            (position.x, position.y),
            move || {
                crate::platform::process::move_window(hwnd.get(), position);
                None
            },
        );
        context.window_visuals(
            WindowVisuals::new()
                .client_size(input.width, input.height)
                .initial_position(input.position)
                .backdrop(SystemBackdrop::Acrylic)
                .always_on_top(true)
                .non_activating(true)
                .minimizable(false)
                .maximizable(false)
                .theme(crate::ui::theme::window()),
        );

        let (glyph, color, title, meta) = match input.kind {
            RowKind::Image => (
                "\u{E91B}",
                ThemeBrush::AccentText,
                strings.hover_image_note(),
                input
                    .image_size
                    .map(|(width, height)| format!("{width} × {height}"))
                    .unwrap_or_default(),
            ),
            RowKind::Table => (
                "\u{E80A}",
                ThemeBrush::SystemSuccess,
                strings.hover_table_title(),
                String::new(),
            ),
            RowKind::Rich => (
                "\u{E8D2}",
                ThemeBrush::SystemCaution,
                strings.hover_rich_title(),
                String::new(),
            ),
            RowKind::Text => (
                "\u{E8C8}",
                ThemeBrush::PrimaryText,
                strings.hover_text_title(),
                String::new(),
            ),
        };
        let badge: View = Border::new()
            .width(24.0 * s)
            .height(24.0 * s)
            .corner_radius(CornerRadius::uniform(6.0 * s))
            .background(ThemeBrush::CardBackground)
            .border_brush(ThemeBrush::CardStroke)
            .border_thickness(Thickness::uniform(1.0))
            .vertical_alignment(VerticalAlignment::Center)
            .content(
                FontIcon::new()
                    .glyph(glyph)
                    .font_size(13.0 * s)
                    .foreground(color),
            )
            .into();
        let title_view: View = TextBlock::new()
            .text(title)
            .font_size(12.0 * s)
            .font_weight(FontWeight::SEMI_BOLD)
            .foreground(ThemeBrush::PrimaryText)
            .opacity(0.82)
            .vertical_alignment(VerticalAlignment::Center)
            .ui_font()
            .into();
        let mut header_children: Vec<View> = vec![badge, title_view];
        if !meta.is_empty() {
            header_children.push(
                TextBlock::new()
                    .text(meta)
                    .font_size(11.0 * s)
                    .foreground(ThemeBrush::PrimaryText)
                    .opacity(0.55)
                    .vertical_alignment(VerticalAlignment::Center)
                    .ui_font()
                    .into(),
            );
        }
        let header: View = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0 * s)
            .height(HOVER_HEADER_HEIGHT * s)
            .vertical_alignment(VerticalAlignment::Center)
            .children(header_children)
            .into();

        let note_text: Option<String> = if input.kind != RowKind::Image && input.excerpt {
            Some(strings.hover_text_note().to_owned())
        } else {
            None
        };
        let used = HOVER_PADDING * 2.0
            + HOVER_HEADER_HEIGHT
            + HOVER_HEADER_GAP
            + if note_text.is_some() {
                HOVER_HEADER_GAP + 15.0
            } else {
                0.0
            };
        let max_body = (input.height - used * s).max(20.0 * s);

        let body: View = if input.kind == RowKind::Image {
            if let Some(image) = input.image.as_ref() {
                let (display_width, display_height) = input
                    .image_display
                    .unwrap_or((input.width - HOVER_PADDING * 2.0 * s, max_body));
                let image_view: View = Image::new()
                    .source_data(EncodedImage::new(image.as_slice()))
                    .width(display_width)
                    .height(display_height)
                    .stretch(Stretch::Uniform)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center)
                    .into();
                Border::new()
                    .corner_radius(CornerRadius::uniform(6.0 * s))
                    .background(ThemeBrush::CardBackground)
                    .border_brush(ThemeBrush::CardStroke)
                    .border_thickness(Thickness::uniform(1.0))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center)
                    .content(image_view)
                    .into()
            } else {
                let note = if input.loaded {
                    strings.hover_no_image()
                } else {
                    strings.hover_loading()
                };
                StackPanel::new()
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center)
                    .spacing(6.0 * s)
                    .height(max_body)
                    .children(vec![
                        FontIcon::new()
                            .glyph("\u{E91B}")
                            .font_size(22.0 * s)
                            .foreground(ThemeBrush::PrimaryText)
                            .opacity(0.35)
                            .into(),
                        TextBlock::new()
                            .text(note)
                            .font_size(12.0 * s)
                            .foreground(ThemeBrush::PrimaryText)
                            .opacity(0.6)
                            .ui_font()
                            .into(),
                    ])
                    .into()
            }
        } else if input.summary.trim().is_empty() {
            TextBlock::new()
                .text(strings.hover_no_text())
                .font_size(12.5 * s)
                .foreground(ThemeBrush::PrimaryText)
                .opacity(0.6)
                .text_wrapping(TextWrapping::Wrap)
                .ui_font()
                .into()
        } else {
            let body_text: View = TextBlock::new()
                .text(input.summary.clone())
                .font_size(13.0 * s)
                .line_height(19.0 * s)
                .foreground(ThemeBrush::PrimaryText)
                .text_wrapping(TextWrapping::Wrap)
                .is_text_selection_enabled(false)
                .ui_font()
                .into();
            ScrollViewer::new()
                .content(body_text)
                .max_height(max_body)
                .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                .into()
        };

        let mut children: Vec<View> = vec![header, body];
        if let Some(note) = note_text {
            children.push(
                TextBlock::new()
                    .text(note)
                    .font_size(11.0 * s)
                    .foreground(ThemeBrush::PrimaryText)
                    .opacity(0.55)
                    .ui_font()
                    .into(),
            );
        }
        let card: View = StackPanel::new()
            .spacing(HOVER_HEADER_GAP * s)
            .children(children)
            .into();
        let card_border: View = Border::new()
            .background(ThemeBrush::CardBackground)
            .border_brush(ThemeBrush::CardStroke)
            .border_thickness(Thickness::uniform(1.0))
            .corner_radius(CornerRadius::uniform(8.0))
            .padding(HOVER_PADDING * s)
            .content(card)
            .into();
        if input.indicator_side == 0 {
            return card_border;
        }
        let indicator: View = if input.indicator_side < 0 {
            Border::new()
                .width(3.0 * s)
                .height(28.0 * s)
                .corner_radius(CornerRadius::uniform(1.5 * s))
                .background(ThemeBrush::Accent)
                .horizontal_alignment(HorizontalAlignment::Left)
                .vertical_alignment(VerticalAlignment::Center)
                .margin(Thickness {
                    left: 2.0 * s,
                    top: 0.0,
                    right: 0.0,
                    bottom: 0.0,
                })
                .into()
        } else {
            Border::new()
                .width(3.0 * s)
                .height(28.0 * s)
                .corner_radius(CornerRadius::uniform(1.5 * s))
                .background(ThemeBrush::Accent)
                .horizontal_alignment(HorizontalAlignment::Right)
                .vertical_alignment(VerticalAlignment::Center)
                .margin(Thickness {
                    left: 0.0,
                    top: 0.0,
                    right: 2.0 * s,
                    bottom: 0.0,
                })
                .into()
        };
        Grid::new().children((card_border, indicator)).into()
    }
}

/// Logical width used for both hover placement and window creation.
pub fn hover_width(scale: f64) -> f64 {
    HOVER_WIDTH * scale
}
