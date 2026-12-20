use crate::{
    Vim,
    motion::Motion,
    object::Object,
    state::{Mode, Operator},
};
use collections::HashMap;
use editor::{Anchor, Bias, Editor, SelectionEffects, display_map::ToDisplayPoint};
use gpui::{Action, App, Context, Entity, Window, actions};
use language::{Point, SelectionGoal};
use project::ProjectItem as _;
use workspace::Workspace;

actions!(
    vim,
    [
        /// Sends the selected text to the agent thread as context.
        SendToAgent,
        /// Starts an operator that sends the covered text to the agent thread.
        PushSendToAgent,
    ]
);

pub(crate) fn register(editor: &mut editor::Editor, cx: &mut Context<Vim>) {
    Vim::action(editor, cx, |vim, _: &PushSendToAgent, window, cx| {
        vim.push_operator(Operator::SendToAgent, window, cx)
    });
    Vim::action(editor, cx, |vim, _: &SendToAgent, window, cx| {
        vim.stop_recording(cx);
        Vim::take_count(cx);
        Vim::take_forced_motion(cx);
        vim.store_visual_marks(window, cx);
        if let Some(editor) = vim.editor() {
            dispatch_selection(&editor, window, cx);
        }
        if vim.mode.is_visual() {
            cx.defer_in(window, |vim, window, cx| {
                vim.switch_mode(Mode::Normal, false, window, cx);
            });
        }
    });
}

impl Vim {
    pub fn send_to_agent_motion(
        &mut self,
        motion: Motion,
        times: Option<usize>,
        forced_motion: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stop_recording(cx);
        let Some(editor) = self.editor() else {
            return;
        };
        let text_layout_details = editor.update(cx, |editor, cx| editor.text_layout_details(window, cx));
        let original_positions = editor.update(cx, |editor, cx| {
            let mut original_positions: HashMap<_, _> = Default::default();
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                s.move_with(&mut |map, selection| {
                    let anchor = map.display_point_to_anchor(selection.head(), Bias::Right);
                    original_positions.insert(selection.id, anchor);
                    motion.expand_selection(
                        map,
                        selection,
                        times,
                        &text_layout_details,
                        forced_motion,
                    );
                });
            });
            original_positions
        });
        send_selection_and_collapse(editor, original_positions, window, cx);
    }

    pub fn send_to_agent_object(
        &mut self,
        object: Object,
        around: bool,
        times: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stop_recording(cx);
        let Some(editor) = self.editor() else {
            return;
        };
        let original_positions = editor.update(cx, |editor, cx| {
            let mut original_positions: HashMap<_, _> = Default::default();
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                s.move_with(&mut |map, selection| {
                    let anchor = map.display_point_to_anchor(selection.head(), Bias::Right);
                    original_positions.insert(selection.id, anchor);
                    object.expand_selection(map, selection, around, times);
                });
            });
            original_positions
        });
        send_selection_and_collapse(editor, original_positions, window, cx);
    }
}

/// Sends the selection to the Claude Code terminal when the workspace has one,
/// and to the agent panel otherwise. The check is synchronous because the
/// caller restores the cursor right after dispatching.
fn dispatch_selection(editor: &Entity<Editor>, window: &mut Window, cx: &mut App) {
    let has_claude_code_terminal = Workspace::for_window(window, cx)
        .is_some_and(|workspace| workspace.read(cx).has_claude_code_terminal(cx));
    let reference = if has_claude_code_terminal {
        selection_reference(editor, cx)
    } else {
        None
    };
    match reference {
        Some(reference) => window.dispatch_action(reference.boxed_clone(), cx),
        None => window.dispatch_action(zed_actions::agent::AddSelectionToThread.boxed_clone(), cx),
    }
}

fn selection_reference(
    editor: &Entity<Editor>,
    cx: &mut App,
) -> Option<zed_actions::claude_code::InsertReference> {
    editor.update(cx, |editor, cx| {
        let display_snapshot = editor.display_snapshot(cx);
        let selection = editor.selections.newest::<Point>(&display_snapshot);
        let (buffer, buffer_start) = editor
            .buffer()
            .read(cx)
            .point_to_buffer_point(selection.start, cx)?;
        let project_path = buffer.read(cx).project_path(cx)?;
        let path = project_path.path.as_unix_str().to_string();
        if selection.is_empty() {
            return Some(zed_actions::claude_code::InsertReference {
                path,
                start_line: None,
                end_line: None,
            });
        }
        let mut end_row = selection.end.row;
        if selection.end.column == 0 && end_row > selection.start.row {
            end_row -= 1;
        }
        let start_line = buffer_start.row + 1;
        Some(zed_actions::claude_code::InsertReference {
            path,
            start_line: Some(start_line),
            end_line: Some(start_line + (end_row - selection.start.row)),
        })
    })
}

fn send_selection_and_collapse(
    editor: gpui::Entity<editor::Editor>,
    mut original_positions: HashMap<usize, Anchor>,
    window: &mut Window,
    cx: &mut App,
) {
    dispatch_selection(&editor, window, cx);
    window.defer(cx, move |window, cx| {
        editor.update(cx, |editor, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                s.move_with(&mut |map, selection| {
                    if let Some(anchor) = original_positions.remove(&selection.id) {
                        selection.collapse_to(anchor.to_display_point(map), SelectionGoal::None);
                    }
                });
            });
        });
    });
}
