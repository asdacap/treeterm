//! Find in the diff (`StackedDiffList`'s find bar): Cmd/Ctrl+F opens [`crate::search_panel`]
//! under the diff, over the matches the model finds; the chosen match is scrolled to and
//! selected in the diff. The diff's context menu offers "Search" and "Copy" for the
//! selected text or the word under the pointer.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::diff::{DiffLinePosition, DiffLineRange, DiffSide, DiffState};
use gpui_kit::component::input::{InputEvent, InputState, Search};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, Entity, KeyBinding, MouseButton, MouseDownEvent,
    Pixels, Point, SharedString, Window, actions, div,
};
use treeterm_core::review::Side;
use treeterm_core::search::{DiffStyle, UnchangedRegions, word_at};
use treeterm_model::review::DiffFind;
use treeterm_model::review_find::{DiffLayout, DiffMenu};

use super::ReviewView;

actions!(review, [FindInDiff]);

/// The Review tab, where Cmd/Ctrl+F finds in the diff.
pub(super) const CONTEXT: &str = "Review";

/// How far down the diff a chosen match's line is parked: a third, clear of the pinned file
/// header.
const MATCH_AT: f32 = 1. / 3.;

/// `isFindShortcut`: Cmd+F or Ctrl+F on every platform.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-f", FindInDiff, Some(CONTEXT)),
        KeyBinding::new("ctrl-f", FindInDiff, Some(CONTEXT)),
    ]);
}

fn diff_side(side: Side) -> DiffSide {
    match side {
        Side::Original => DiffSide::Original,
        Side::Modified => DiffSide::Modified,
    }
}

impl ReviewView {
    /// How the diff lays its rows out now.
    pub(super) fn layout(&self) -> DiffLayout {
        DiffLayout {
            style: if self.split {
                DiffStyle::Split
            } else {
                DiffStyle::Unified
            },
            unchanged: if self.hide_unchanged {
                UnchangedRegions::Collapsed
            } else {
                UnchangedRegions::Expanded
            },
        }
    }

    /// The file being read (`topVisibleFile`): the one at the top of the diff, else (before
    /// the diff is laid out) its first.
    fn reading(&self, cx: &App) -> String {
        let Some(diff) = &self.diff else {
            return String::new();
        };
        match diff.state.read(cx).top_band().first() {
            Some(top) => top.to_string(),
            None => diff.paths().first().cloned().unwrap_or_default(),
        }
    }

    /// Cmd/Ctrl+F (also from a text box in the tab: its own Search action bubbles here).
    pub(super) fn on_find(&mut self, _: &FindInDiff, _: &mut Window, cx: &mut Context<Self>) {
        self.open_find(cx);
    }

    pub(super) fn on_search(&mut self, _: &Search, _: &mut Window, cx: &mut Context<Self>) {
        self.open_find(cx);
    }

    /// The model opens the bar only while the diff is on screen.
    fn open_find(&mut self, cx: &mut Context<Self>) {
        let file = self.reading(cx);
        self.model.update(cx, |m, cx| m.open_find(&file, cx));
    }

    fn find_input(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.find_input {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let events =
            cx.subscribe_in(
                &input,
                window,
                |view, input, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => {
                        let query = input.read(cx).value().to_string();
                        view.model.update(cx, |m, cx| m.set_find_query(&query, cx));
                    }
                    InputEvent::PressEnter { shift, .. } => {
                        let (forward, matches) = (!*shift, view.find_matches.clone());
                        view.model
                            .update(cx, |m, cx| m.step_find(&matches, forward, cx));
                    }
                    InputEvent::Focus | InputEvent::Blur => cx.notify(),
                },
            );
        self.find_input = Some((input.clone(), events));
        input
    }

    /// Bring the chosen match into view and select its line, once per choice; with none
    /// chosen, its line is no longer selected. Focus the box when the bar was (re)opened.
    fn apply_find(
        &mut self,
        state: &Entity<DiffState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let DiffFind::Open(find) = self.model.read(cx).find().clone() else {
            return;
        };
        if find.focus != self.find_focused {
            self.find_focused = find.focus;
            let input = self.find_input(window, cx);
            input.update(cx, |input, cx| {
                if input.value().as_ref() != find.query {
                    input.set_value(find.query.clone(), window, cx);
                }
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        }
        match find.active {
            Some(target) if target.seq != self.find_revealed => {
                self.find_revealed = target.seq;
                let side = diff_side(target.side);
                let line = target.line as usize;
                let position = DiffLinePosition::new(target.path.clone(), side, line);
                self.find_selection = state.update(cx, |s, cx| {
                    s.scroll_to_line_at(position.clone(), MATCH_AT, cx);
                    s.set_selected_lines(
                        Some(DiffLineRange::new(target.path.clone(), side, line, line)),
                        cx,
                    );
                    s.selected_lines()
                });
                // The rows above it are estimated until laid out: aim again once they are.
                let state = state.clone();
                window.on_next_frame(move |_, cx| {
                    state.update(cx, |s, cx| s.scroll_to_line_at(position, MATCH_AT, cx))
                });
            }
            Some(_) => {}
            None => self.clear_find_selection(state, cx),
        }
    }

    /// No match is chosen any more (the bar closed, the query changed): its line is no longer
    /// selected, unless something else has been selected since.
    fn clear_find_selection(&mut self, state: &Entity<DiffState>, cx: &mut Context<Self>) {
        let Some(selected) = self.find_selection.take() else {
            return;
        };
        if state.read(cx).selected_lines().as_ref() == Some(&selected) {
            state.update(cx, |s, cx| s.set_selected_lines(None, cx));
        }
    }

    /// The find bar under the diff of `patch` (whose files are `paths`, in list order). Only
    /// the rows shown are searched: an image, or a file shown loading, failed or too large,
    /// has none (`findLinesInDiff` searches text contents alone).
    pub(super) fn find_panel(
        &mut self,
        state: &Entity<DiffState>,
        patch: &str,
        paths: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let DiffFind::Open(find) = self.model.read(cx).find().clone() else {
            self.find_matches = Rc::new(Vec::new());
            self.clear_find_selection(state, cx);
            return None;
        };
        let layout = self.layout();
        let searched: Vec<String> = match &self.diff {
            Some(diff) => paths
                .iter()
                .filter(|path| !diff.has_placeholder(path))
                .cloned()
                .collect(),
            None => paths.to_vec(),
        };
        let (matches, rows, count) = {
            let model = self.model.read(cx);
            let matches = model.find_matches(patch, &searched, layout);
            let rows = model.find_rows(&matches, paths);
            let count = model.find_count_label(&matches);
            (Rc::new(matches), rows, count)
        };
        self.find_matches = matches.clone();
        self.apply_find(state, window, cx);
        let input = self.find_input(window, cx);
        let (select, step, open, close) = (
            self.model.clone(),
            self.model.clone(),
            self.model.clone(),
            self.model.clone(),
        );
        let (select_matches, step_matches) = (matches.clone(), matches.clone());
        let actions = crate::search_panel::PanelActions {
            select: Rc::new(move |index, cx| {
                select.update(cx, |m, cx| m.select_find_match(&select_matches, index, cx))
            }),
            open_repo: Rc::new(move |hit, cx| open.update(cx, |m, cx| m.open_find_hit(hit, cx))),
            step: Rc::new(move |forward, cx| {
                step.update(cx, |m, cx| m.step_find(&step_matches, forward, cx))
            }),
            close: Rc::new(move |cx| close.update(cx, |m, cx| m.close_find(cx))),
        };
        let bar = crate::search_panel::Bar {
            input,
            count,
            has_matches: !matches.is_empty(),
            has_query: !find.query.is_empty(),
        };
        Some(crate::search_panel::panel(
            bar,
            rows,
            &mut self.find_results,
            &actions,
            window,
            cx,
        ))
    }

    /// The diff with its right-click menu (`contextTarget`): "Search “…”" for a one-line
    /// selection, else the word under the pointer, its "In this file" the file right-clicked;
    /// "Copy" for the selection, else that word. The chosen match's line is no selection here.
    /// With neither, or below the files, there is no menu; file headers and comments have none
    /// (they keep the right button).
    pub(super) fn with_diff_menu(
        &self,
        diff: AnyElement,
        state: &Entity<DiffState>,
        cx: &Context<Self>,
    ) -> AnyElement {
        // What the press under way points at, for the menu the Kit builds after it.
        let pressed: Rc<Cell<Option<(SharedString, DiffMenu)>>> = Rc::default();
        let (target, state, model, this) = (
            pressed.clone(),
            state.clone(),
            self.model.clone(),
            cx.weak_entity(),
        );
        div()
            .id("review-diff")
            .size_full()
            .child(diff)
            .on_mouse_down(MouseButton::Right, move |event: &MouseDownEvent, _, cx| {
                // Read now: the match is chosen after this render builds the diff.
                let find_selection = this
                    .upgrade()
                    .and_then(|view| view.read(cx).find_selection.clone());
                let found = diff_menu_at(&state, event.position, find_selection.as_ref(), cx);
                if found.is_none() {
                    // No menu: the Kit's would open empty, and hold focus unseen.
                    cx.stop_propagation();
                }
                pressed.set(found);
            })
            .context_menu(move |menu: PopupMenu, _, _| {
                let Some((file, DiffMenu { copy, search })) = target.take() else {
                    return menu;
                };
                let model = model.clone();
                let menu = if search.is_empty() {
                    menu
                } else {
                    menu.item(
                        PopupMenuItem::new(format!("Search \u{201c}{search}\u{201d}")).on_click(
                            move |_, _, cx| {
                                model.update(cx, |m, cx| m.search_in_diff(&search, &file, cx));
                            },
                        ),
                    )
                };
                menu.item(PopupMenuItem::new("Copy").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                }))
            })
            .into_any_element()
    }
}

/// The diff's menu for a right-click at `point` (window coordinates), and the file it is
/// on: the selection and the word under the pointer, on a file's rows. `find_selection` is
/// the line the find's chosen match selected: while it is still the diff's selection it is
/// no selection of the user's (Electron highlights the match through Pierre's
/// `selectedLines`, not the page's selection), so the word under the pointer is offered.
pub(super) fn diff_menu_at(
    state: &Entity<DiffState>,
    point: Point<Pixels>,
    find_selection: Option<&DiffLineRange>,
    cx: &App,
) -> Option<(SharedString, DiffMenu)> {
    let state = state.read(cx);
    let file = state.file_at(point)?;
    let word = state
        .text_at(point)
        .map(|(_, text, offset)| word_at(&text, offset).to_owned())
        .unwrap_or_default();
    let selected = match (state.selected_lines(), find_selection) {
        (Some(lines), Some(found)) if &lines == found => String::new(),
        _ => state.selected_text(cx),
    };
    DiffMenu::new(&selected, &word).map(|menu| (file, menu))
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Keystroke, TestAppContext};

    use super::*;

    /// `isFindShortcut` takes Cmd+F and Ctrl+F alike, on macOS and elsewhere, in the Review tab.
    #[gpui_kit::test]
    fn cmd_f_and_ctrl_f_both_find_on_every_platform(cx: &mut TestAppContext) {
        cx.update(|cx| {
            bind_keys(cx);
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            for keys in ["cmd-f", "ctrl-f"] {
                let typed = [Keystroke::parse(keys).expect("a keystroke")];
                let finds = keymap
                    .bindings_for_action(&FindInDiff)
                    .any(|binding| binding.match_keystrokes(&typed) == Some(false));
                assert!(finds, "{keys}");
            }
            let shift = [Keystroke::parse("cmd-shift-f").expect("a keystroke")];
            assert!(
                !keymap
                    .bindings_for_action(&FindInDiff)
                    .any(|binding| binding.match_keystrokes(&shift).is_some())
            );
        });
    }
}
