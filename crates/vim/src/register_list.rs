use std::sync::Arc;

use editor::{
    Editor,
    display_map::{is_invisible, replacement},
};
use gpui::{
    Action, App, AppContext as _, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    HighlightStyle, StyledText, Subscription, Task, TextStyle, WeakEntity,
};
use picker::{Picker, PickerDelegate};
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::{KeyBinding, prelude::*};
use workspace::{ModalView, Workspace};

use crate::{
    ToggleRegistersView, Vim, VimAddon,
    normal::paste::Paste,
    state::{Mode, Register, VimGlobals},
};

#[derive(Clone)]
pub(crate) enum RegisterRow {
    Register { name: char, register: Register },
    RecentYanksHeader,
    RecentYank(Register),
}

fn matching_rows(
    registers: &[(char, Register)],
    recent_yanks: &[Register],
    query: &str,
) -> Vec<RegisterRow> {
    let lowercase_query = query.to_lowercase();
    let contains_query =
        |register: &Register| register.text.to_lowercase().contains(&lowercase_query);
    let mut characters = query.chars();
    let queried_name = match (characters.next(), characters.next()) {
        (Some(name), None) => Some(name),
        _ => None,
    };

    let mut matching_registers = registers
        .iter()
        .filter(|(name, register)| queried_name == Some(*name) || contains_query(register))
        .collect::<Vec<_>>();
    matching_registers.sort_by_key(|(name, _)| queried_name != Some(*name));
    let mut rows = matching_registers
        .into_iter()
        .map(|(name, register)| RegisterRow::Register {
            name: *name,
            register: register.clone(),
        })
        .collect::<Vec<_>>();

    let mut matching_yanks = recent_yanks
        .iter()
        .filter(|register| contains_query(register))
        .peekable();
    if matching_yanks.peek().is_some() {
        rows.push(RegisterRow::RecentYanksHeader);
        rows.extend(matching_yanks.cloned().map(RegisterRow::RecentYank));
    }
    rows
}

pub(crate) struct RegisterList {
    pub(crate) picker: Entity<Picker<RegisterListDelegate>>,
    _subscription: Subscription,
}

impl RegisterList {
    pub(crate) fn register(workspace: &mut Workspace) {
        workspace.register_action(|workspace, _: &ToggleRegistersView, window, cx| {
            let editor = Vim::globals(cx)
                .focused_vim()
                .and_then(|vim| vim.read(cx).editor())
                .filter(|editor| editor.focus_handle(cx).is_focused(window))
                .or_else(|| {
                    workspace
                        .active_item(cx)
                        .and_then(|item| item.act_as::<Editor>(cx))
                });
            workspace.toggle_modal(window, cx, move |window, cx| {
                RegisterList::new(editor, window, cx)
            });
        });
    }

    fn new(editor: Option<Entity<Editor>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let delegate = RegisterListDelegate::new(editor, cx);
        let picker =
            cx.new(|cx| Picker::uniform_list(delegate, window, cx).initial_width(rems(36.)));
        let subscription = cx.subscribe(&picker, |_, _, _: &DismissEvent, cx| {
            cx.emit(DismissEvent);
        });
        Self {
            picker,
            _subscription: subscription,
        }
    }
}

impl Render for RegisterList {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("RegisterList")
            .child(self.picker.clone())
    }
}

impl Focusable for RegisterList {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for RegisterList {}
impl ModalView for RegisterList {}

pub(crate) struct RegisterListDelegate {
    registers: Vec<(char, Register)>,
    recent_yanks: Vec<Register>,
    pub(crate) matches: Vec<RegisterRow>,
    selected_index: usize,
    editor: Option<WeakEntity<Editor>>,
}

impl RegisterListDelegate {
    fn new(editor: Option<Entity<Editor>>, cx: &mut App) -> Self {
        let mut registers = Vec::new();
        let mut recent_yanks = Vec::new();
        cx.update_global(|globals: &mut VimGlobals, cx| {
            for name in ['"', '+', '*'] {
                if let Some(register) = globals.read_register(Some(name), None, cx) {
                    registers.push((name, register));
                }
            }
            if let Some(editor) = &editor {
                let file_name = editor.update(cx, |editor, cx| {
                    globals.read_register(Some('%'), Some(editor), cx)
                });
                if let Some(register) = file_name {
                    registers.push(('%', register));
                }
            }
            for (name, register) in globals.registers.iter() {
                if !['"', '+', '*', '%'].contains(name) {
                    registers.push((*name, register.clone()));
                }
            }
            let last_yank = globals.registers.get(&'0').map(|register| &register.text);
            recent_yanks.extend(
                globals
                    .yank_history
                    .iter()
                    .filter(|yank| Some(&yank.text) != last_yank)
                    .cloned(),
            );
        });
        registers.sort_by_key(|(name, _)| *name);

        Self {
            registers,
            recent_yanks,
            matches: Vec::new(),
            selected_index: 0,
            editor: editor.map(|editor| editor.downgrade()),
        }
    }

    fn render_contents(
        label: String,
        contents: &str,
        cx: &App,
    ) -> (String, Vec<(std::ops::Range<usize>, HighlightStyle)>) {
        let mut output = label;
        let mut runs = vec![(
            0..output.len(),
            HighlightStyle::color(cx.theme().colors().text_accent),
        )];
        output.push_str("  ");
        for (index, character) in contents.char_indices() {
            if index > 100 {
                break;
            }
            let replaced = match character {
                '\t' => Some("\\t".to_string()),
                '\n' => Some("\\n".to_string()),
                '\r' => Some("\\r".to_string()),
                character if is_invisible(character) => {
                    if character <= '\x1f' {
                        replacement(character).map(|symbol| symbol.to_string())
                    } else {
                        Some(format!("\\u{:04X}", character as u32))
                    }
                }
                _ => None,
            };
            let Some(replaced) = replaced else {
                output.push(character);
                continue;
            };
            let start = output.len();
            output.push_str(&replaced);
            runs.push((
                start..output.len(),
                HighlightStyle::color(cx.theme().colors().text_muted),
            ));
        }
        (output, runs)
    }
}

impl PickerDelegate for RegisterListDelegate {
    type ListItem = Div;

    fn name() -> &'static str {
        "registers view"
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected_index = ix;
        cx.notify();
    }

    fn can_select(&self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) -> bool {
        !matches!(self.matches.get(ix), Some(RegisterRow::RecentYanksHeader))
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Filter registers…".into()
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.matches = matching_rows(&self.registers, &self.recent_yanks, &query);
        self.selected_index = self
            .matches
            .iter()
            .position(|row| !matches!(row, RegisterRow::RecentYanksHeader))
            .unwrap_or_default();
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let chosen = match self.matches.get(self.selected_index) {
            Some(RegisterRow::Register { name, register }) => Some((Some(*name), register.clone())),
            Some(RegisterRow::RecentYank(register)) => Some((None, register.clone())),
            Some(RegisterRow::RecentYanksHeader) | None => return,
        };
        if let Some((name, register)) = chosen
            && let Some(editor) = self.editor.as_ref().and_then(|editor| editor.upgrade())
            && !editor.read(cx).read_only(cx)
        {
            let vim = editor
                .read(cx)
                .addon::<VimAddon>()
                .map(|addon| addon.entity.clone());
            if let Some(vim) = vim {
                vim.update(cx, |vim, cx| {
                    vim.paste_listed_register(name, register, secondary, window, cx)
                });
            } else {
                editor.update(cx, |editor, cx| {
                    editor.do_paste(
                        &register.text.to_string(),
                        register.clipboard_selections,
                        false,
                        window,
                        cx,
                    )
                });
            }
        }
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let theme = ThemeSettings::get_global(cx);
        let row = h_flex()
            .font_buffer(cx)
            .text_buffer(cx)
            .h(theme.buffer_font_size(cx) * theme.line_height())
            .px_2()
            .gap_1();
        let (label, register) = match self.matches.get(ix)? {
            RegisterRow::Register { name, register } => (format!("\"{name}"), register),
            RegisterRow::RecentYank(register) => ("  ".to_string(), register),
            RegisterRow::RecentYanksHeader => {
                return Some(row.child(Label::new("Recent yanks").color(Color::Muted)));
            }
        };
        let (output, runs) = Self::render_contents(label, &register.text, cx);
        let text_style = TextStyle {
            color: cx.theme().colors().editor_foreground,
            font_family: theme.buffer_font.family.clone(),
            font_features: theme.buffer_font.features.clone(),
            font_fallbacks: theme.buffer_font.fallbacks.clone(),
            font_size: theme.buffer_font_size(cx).into(),
            line_height: (theme.line_height() * theme.buffer_font_size(cx)).into(),
            font_weight: theme.buffer_font.weight,
            font_style: theme.buffer_font.style,
            ..Default::default()
        };

        Some(
            row.when(selected, |element| {
                element.bg(cx.theme().colors().element_selected)
            })
            .child(StyledText::new(output).with_default_highlights(&text_style, runs)),
        )
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        if self.matches.is_empty() {
            return None;
        }

        let hint = |id: &'static str, label: &'static str, action: Box<dyn Action>, cx: &App| {
            Button::new(id, label)
                .key_binding(
                    KeyBinding::for_action(action.as_ref(), cx)
                        .map(|binding| binding.size(rems_from_px(12_f32))),
                )
                .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
        };

        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .gap_0p5()
                .justify_end()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(hint(
                    "paste-before",
                    "Paste Before",
                    menu::SecondaryConfirm.boxed_clone(),
                    cx,
                ))
                .child(hint("paste", "Paste", menu::Confirm.boxed_clone(), cx))
                .into_any_element(),
        )
    }
}

impl Vim {
    fn paste_listed_register(
        &mut self,
        name: Option<char>,
        register: Register,
        before: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.mode, Mode::Insert | Mode::Replace) {
            self.update_editor(cx, |_, editor, cx| {
                editor.do_paste(
                    &register.text.to_string(),
                    register.clipboard_selections,
                    false,
                    window,
                    cx,
                )
            });
            return;
        }

        // Visual `P` differs from `p` only in leaving the registers alone.
        let is_visual = self.mode.is_visual();
        let action = Paste {
            before: before && !is_visual,
            preserve_clipboard: before && is_visual,
        };
        self.selected_register = name;
        self.paste_register(&action, Some(register), window, cx);
        // The keystroke that confirmed the list must not become what `.` repeats.
        self.stop_recording_immediately(action.boxed_clone(), cx);
        Vim::globals(cx).recorded_register_for_dot = name;
    }
}

#[cfg(test)]
mod tests;
