//! Shows a folder as editable text. Saving the text renames, moves, copies, creates and trashes
//! files to match it, after a review.

mod editor_view;
mod listing;
mod markers;
mod plan;
mod registry;
mod review;
mod saving;
#[cfg(test)]
mod tests;

use gpui::{App, Context, Focusable as _, Global, Window, actions};
use project::ProjectPath;
use project_panel::ProjectPanel;
use workspace::{Toast, Workspace, notifications::NotificationId};

pub use crate::editor_view::FolderEditor;
use crate::{listing::first_folder_root, registry::EntryRegistry};

actions!(
    folder_editor,
    [
        /// Opens the folder of the current file as editable text.
        OpenFolder,
        /// Opens the file or folder on the current line.
        OpenEntry,
        /// Shows the parent folder.
        OpenParent,
        /// Deletes backwards without damaging the current entry.
        Backspace,
        /// Replaces the name on the current line.
        ChangeName,
        /// Restores the folders of this tab to what is on disk.
        DiscardChanges,
    ]
);

impl Global for EntryRegistry {}

pub fn init(cx: &mut App) {
    cx.set_global(EntryRegistry::default());
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &OpenFolder, window, cx| {
            open_folder(workspace, window, cx);
        });
    })
    .detach();
}

struct FolderEditorToast;

fn show_toast(workspace: &mut Workspace, message: impl Into<String>, cx: &mut Context<Workspace>) {
    let id = NotificationId::unique::<FolderEditorToast>();
    workspace.show_toast(Toast::new(id, message.into()), cx);
}

/// The folder to show, and the entry in it to put the cursor on.
fn folder_to_open(
    workspace: &Workspace,
    window: &Window,
    cx: &App,
) -> Option<(ProjectPath, Option<ProjectPath>)> {
    let project = workspace.project().read(cx);
    let focused_panel = workspace
        .panel::<ProjectPanel>(cx)
        .filter(|panel| panel.read(cx).focus_handle(cx).contains_focused(window, cx));
    let selected = match &focused_panel {
        Some(panel) => panel.read(cx).selected_entry_project_path(cx),
        None => workspace
            .active_item(cx)
            .and_then(|item| item.project_path(cx)),
    };
    let from_selection = selected.and_then(|selected| {
        let entry = project.entry_for_path(&selected, cx)?;
        if focused_panel.is_some() && entry.is_dir() {
            return Some((selected, None));
        }
        // A file that was opened on its own has no folder in the project.
        let parent = ProjectPath {
            worktree_id: selected.worktree_id,
            path: selected.path.parent()?.into_arc(),
        };
        let worktree = project.worktree_for_id(selected.worktree_id, cx)?;
        worktree
            .read(cx)
            .is_visible()
            .then_some((parent, Some(selected)))
    });
    from_selection.or_else(|| first_folder_root(workspace, cx).map(|root| (root, None)))
}

fn open_folder(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let project = workspace.project().read(cx);
    if project.is_read_only(cx) || project.is_via_collab() {
        show_toast(workspace, "This project is read-only", cx);
        return;
    }
    let Some((folder, entry)) = folder_to_open(workspace, window, cx) else {
        show_toast(workspace, "Open a folder first", cx);
        return;
    };

    let pane = workspace.active_pane().clone();
    let existing = pane.read(cx).items_of_type::<FolderEditor>().next();
    if let Some(existing) = existing {
        workspace.activate_item(&existing, true, true, window, cx);
        existing.update(cx, |existing, cx| existing.show(folder, entry, window, cx));
        return;
    }
    FolderEditor::open(workspace, folder, entry, window, cx);
}
