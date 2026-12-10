//! Building blocks shared by the sections, sized as Electron's `settings-*` classes are
//! (measured from its computed styles).

use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu};
use gpui_kit::prelude::*;
use gpui_kit::{
    App, Context, Div, ElementId, FocusHandle, Font, FontWeight, Hsla, SharedString, Stateful,
    StyledText, TextRun, Window, div, px,
};
use treeterm_core::settings::Settings;

use super::SettingsView;
use crate::theme::colors;
use crate::ui;

/// `.settings-section`: a section's fields, 16px apart.
pub fn section() -> Div {
    div().flex().flex_col().gap(px(16.))
}

/// `.settings-label`: 13px, weight 500.
pub fn label(text: impl Into<SharedString>, cx: &App) -> Div {
    let text: SharedString = text.into();
    div()
        .text_size(px(ui::BODY))
        .line_height(px(15.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(colors(cx).text_primary)
        .child(text)
}

/// A `<label htmlFor>`: a click on it focuses its control, with `focus`.
pub fn label_for(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    focus: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> Stateful<Div> {
    let id = id.into();
    let selector = format!("{id}");
    label(text, cx)
        .id(id)
        .debug_selector(move || selector)
        .on_click(move |_, window, cx| focus(window, cx))
}

/// `.settings-group`: a label above its control (6px apart), an optional hint below.
pub fn group(
    label_text: &'static str,
    control: impl IntoElement,
    hint: Option<&'static str>,
    cx: &App,
) -> Div {
    labelled(label(label_text, cx), control, hint, cx)
}

/// [`group`] with its own label element ([`label_for`]).
pub fn labelled(
    label: impl IntoElement,
    control: impl IntoElement,
    hint: Option<&'static str>,
    cx: &App,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(label)
        .child(control)
        .when_some(hint, |group, text| group.child(self::hint(text, cx)))
}

/// A `.settings-group` without a label (checkboxes carry their own).
pub fn unlabeled(control: impl IntoElement, hint: Option<&'static str>, cx: &App) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(control)
        .when_some(hint, |group, text| group.child(self::hint(text, cx)))
}

/// `.settings-hint`: 11px secondary text, 2px below what precedes it.
pub fn hint(text: impl Into<SharedString>, cx: &App) -> Div {
    let text: SharedString = text.into();
    hint_box(cx).child(text)
}

/// A `.settings-hint` with a `<code>` in it: `code` between `before` and `after`, in
/// Chromium's `monospace` (Menlo) at the hint's size.
pub fn hint_with_code(before: &str, code: &str, after: &str, window: &Window, cx: &App) -> Div {
    let lens = [before.len(), code.len(), after.len()];
    let runs = code_runs(lens, window.text_style().font(), colors(cx).text_secondary);
    hint_box(cx).child(StyledText::new(format!("{before}{code}{after}")).with_runs(runs))
}

/// The runs of text `lens` bytes long around a `<code>` (the middle one): `font`, the code
/// in [`ui::MONO`].
fn code_runs(lens: [usize; 3], font: Font, color: Hsla) -> Vec<TextRun> {
    let code = Font {
        family: ui::MONO.into(),
        ..font.clone()
    };
    let run = |len: usize, font: Font| TextRun {
        len,
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    vec![
        run(lens[0], font.clone()),
        run(lens[1], code),
        run(lens[2], font),
    ]
}

/// The box of a [`hint`].
fn hint_box(cx: &App) -> Div {
    div()
        .mt(px(2.))
        .text_size(px(ui::SMALL))
        .line_height(px(13.))
        .text_color(colors(cx).text_secondary)
}

/// `.settings-hint.webapp-error`: a problem with an instance, in #f44336.
pub fn error_text(text: impl Into<SharedString>, cx: &App) -> Div {
    hint(text, cx)
        .px(px(8.))
        .text_color(gpui_kit::rgb(0xf44336))
}

/// `<h3 class="settings-section-title">`: Chromium's h3 (18.72px bold), 24px above.
pub fn heading(text: &'static str, cx: &App) -> Div {
    div()
        .mt(px(24.))
        .text_size(px(18.72))
        .line_height(px(22.))
        .font_weight(FontWeight::BOLD)
        .text_color(colors(cx).text_primary)
        .child(text)
}

/// `<hr class="settings-divider">`.
pub fn divider(cx: &App) -> Div {
    div().my(px(8.)).h(px(1.)).bg(colors(cx).border)
}

/// `.settings-reset-btn` (a `<button>`): 11px secondary text, 4px 8px padding, 3px radius, a
/// border, 4px below what precedes it; disabled at half opacity, and then skipped by Tab.
pub fn reset_button(
    id: impl Into<ElementId>,
    text: &'static str,
    disabled: bool,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::base::Button {
    let button = ui::key_button(id, 3., window, cx).disabled(disabled);
    let c = colors(cx);
    let (hover_bg, primary) = (c.bg_hover, c.text_primary);
    button
        .mt(px(4.))
        .px(px(8.))
        .py(px(4.))
        .border_1()
        .border_color(c.border)
        .bg(c.bg_tertiary)
        .text_size(px(ui::SMALL))
        .line_height(px(13.))
        .text_color(c.text_secondary)
        .when(disabled, |d| d.opacity(0.5))
        .when(!disabled, |d| {
            d.cursor_pointer()
                .hover(move |d| d.bg(hover_bg).text_color(primary))
        })
        .child(text)
}

/// `.settings-checkbox-label` bound to a boolean of the draft settings.
pub fn toggle(
    id: &'static str,
    text: &'static str,
    checked: bool,
    disabled: bool,
    set: fn(&mut Settings, bool),
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> gpui_kit::base::Checkbox {
    let view = cx.entity().downgrade();
    let on_click = move |on, _: &mut Window, cx: &mut App| {
        if let Err(error) = view.update(cx, |view, cx| {
            set(&mut view.draft, on);
            cx.notify();
        }) {
            tracing::debug!(%error, "settings closed");
        }
    };
    ui::key_checkbox_label(id, checked, disabled, text, on_click, window, cx)
}

/// The label of the option `selected` among `options`.
pub fn option_label<T: PartialEq>(
    options: &'static [(T, &'static str)],
    selected: &T,
) -> &'static str {
    options
        .iter()
        .find(|(value, _)| value == selected)
        .map_or("", |(_, label)| *label)
}

/// A `.settings-select` (`<select>`): the chosen option's label in the box; the options in
/// a menu below it, the chosen one ticked. `focus` is the box's focus handle.
pub fn select<T: Copy + PartialEq + 'static>(
    id: &'static str,
    options: &'static [(T, &'static str)],
    selected: T,
    set: fn(&mut Settings, T),
    focus: &FocusHandle,
    cx: &mut Context<SettingsView>,
) -> impl IntoElement + use<T> {
    let boxed = ui::key_select_box(id, option_label(options, &selected), focus, cx);
    select_from(boxed, options, selected, set, cx)
}

/// [`select`] around a box already made.
pub fn select_from<T: Copy + PartialEq + 'static>(
    boxed: Stateful<Div>,
    options: &'static [(T, &'static str)],
    selected: T,
    set: fn(&mut Settings, T),
    cx: &mut Context<SettingsView>,
) -> impl IntoElement + use<T> {
    let view = cx.entity().downgrade();
    select_menu(boxed, move |mut menu| {
        for (value, text) in options.iter().copied() {
            let view = view.clone();
            menu = menu.item(ui::menu_item(text).checked(value == selected).on_click(
                move |_, _, cx| {
                    if let Err(error) = view.update(cx, |view, cx| {
                        set(&mut view.draft, value);
                        cx.notify();
                    }) {
                        tracing::debug!(%error, "settings closed");
                    }
                },
            ));
        }
        menu
    })
}

/// A select box opening `build`'s menu, at least as wide as Electron's popup.
pub fn select_menu(
    boxed: Stateful<Div>,
    build: impl Fn(PopupMenu) -> PopupMenu + 'static,
) -> impl IntoElement {
    ui::Trigger::new(boxed).dropdown_menu(move |menu, _, _| build(menu.min_w(px(200.))))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hint's `<code>` is set in Menlo, the text around it in the hint's font and weight.
    #[test]
    fn the_code_in_a_hint_is_menlo_and_the_rest_the_hint_font() {
        let font = Font {
            weight: FontWeight::MEDIUM,
            ..gpui_kit::font("Helvetica")
        };
        let color = gpui_kit::black();
        let runs = code_runs([19, 13, 4], font, color);
        let shown: Vec<_> = runs
            .iter()
            .map(|run| (run.len, run.font.family.to_string(), run.font.weight))
            .collect();
        assert_eq!(
            shown,
            [
                (19, "Helvetica".to_owned(), FontWeight::MEDIUM),
                (13, "Menlo".to_owned(), FontWeight::MEDIUM),
                (4, "Helvetica".to_owned(), FontWeight::MEDIUM),
            ]
        );
        assert!(
            runs.iter()
                .all(|run| run.color == color && run.background_color.is_none())
        );
    }
}
