//! Pins a few files of each project to numbered slots that open with one key.

mod file_slot_list;
mod slot_store;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use gpui::{Action, App, Context, Entity, Task, Window, actions};
use project::Project;
use schemars::JsonSchema;
use serde::Deserialize;
use util::paths::PathStyle;
use workspace::{
    Toast, Workspace,
    item::ItemBufferKind,
    notifications::{NotificationId, NotifyResultExt as _, NotifyTaskExt as _},
};

use crate::{
    file_slot_list::FileSlotList,
    slot_store::{FileSlots, Pin, ProjectKey, SLOT_COUNT},
};

actions!(
    file_slots,
    [
        /// Pins the current file to the next free slot.
        PinFile,
        /// Opens or closes the list of pinned files.
        ToggleList,
        /// Unpins the selected file.
        RemoveSlot,
        /// Swaps the selected file with the one in the slot above.
        MoveSlotUp,
        /// Swaps the selected file with the one in the slot below.
        MoveSlotDown,
    ]
);

/// Opens the file pinned to a slot, counting from 1.
#[derive(Clone, PartialEq, Debug, Deserialize, JsonSchema, Action)]
#[action(namespace = file_slots)]
pub struct OpenSlot(pub usize);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        cx.subscribe_in(
            workspace.project(),
            window,
            |workspace, _, event, window, cx| {
                if let project::Event::EntryRenamed {
                    old_abs_path,
                    new_abs_path,
                    ..
                } = event
                {
                    follow_rename(workspace, old_abs_path, new_abs_path, window, cx);
                }
            },
        )
        .detach();

        workspace.register_action(|workspace, _: &PinFile, window, cx| {
            if let Some(message) = pin_active_file(workspace, window, cx) {
                show_toast(workspace, message, cx);
            }
        });
        workspace.register_action(|workspace, action: &OpenSlot, window, cx| {
            if let Some(message) = open_slot(workspace, action.0, window, cx) {
                show_toast(workspace, message, cx);
            }
        });
        workspace.register_action(|workspace, _: &ToggleList, window, cx| {
            toggle_list(workspace, window, cx);
        });
    })
    .detach();
}

const NO_FOLDER_MESSAGE: &str = "Open a folder to use file slots";

struct FileSlotToast;

fn show_toast(workspace: &mut Workspace, message: String, cx: &mut Context<Workspace>) {
    let id = NotificationId::unique::<FileSlotToast>();
    workspace.show_toast(Toast::new(id, message).autohide(), cx);
}

/// The slots of the workspace's project, read from the database if needed. A failure to read is
/// shown in the workspace.
fn project_slots(
    workspace: &mut Workspace,
    key: &ProjectKey,
    cx: &mut Context<Workspace>,
) -> Option<Entity<FileSlots>> {
    let slots = FileSlots::global(cx);
    slots
        .update(cx, |slots, cx| slots.load(key, cx))
        .notify_err(workspace, cx)?;
    Some(slots)
}

/// The file of the active tab, if the tab shows exactly one.
fn active_file_path(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    let item = workspace.active_item(cx)?;
    if item.buffer_kind(cx) != ItemBufferKind::Singleton {
        return None;
    }
    let project_path = item.project_path(cx)?;
    workspace
        .project()
        .read(cx)
        .absolute_path(&project_path, cx)
}

/// Returns the message to show.
fn pin_active_file(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Option<String> {
    let project = workspace.project().read(cx);
    let path_style = project.path_style(cx);
    let Some(key) = ProjectKey::of(project, cx) else {
        return Some(NO_FOLDER_MESSAGE.into());
    };
    let Some(path) =
        active_file_path(workspace, cx).and_then(|path| path.into_os_string().into_string().ok())
    else {
        return Some("This tab has no file to pin".into());
    };
    let name = file_name(&path, path_style);
    let slots = project_slots(workspace, &key, cx)?;
    Some(
        match slots.update(cx, |slots, cx| slots.pin(&key, path, cx)) {
            Pin::Added { number, saved } => {
                saved.detach_and_notify_err(workspace.weak_handle(), window, cx);
                format!("Pinned {name} to slot {number}")
            }
            Pin::AlreadyPinned { number } => format!("{name} is already in slot {number}"),
            Pin::Full => format!("All {SLOT_COUNT} slots are in use"),
        },
    )
}

/// Returns the message to show if there is nothing to open.
fn open_slot(
    workspace: &mut Workspace,
    number: usize,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Option<String> {
    let Some(key) = ProjectKey::of(workspace.project().read(cx), cx) else {
        return Some(NO_FOLDER_MESSAGE.into());
    };
    let slots = project_slots(workspace, &key, cx)?;
    let path = number
        .checked_sub(1)
        .and_then(|index| slots.read(cx).paths(&key).get(index).cloned());
    let Some(path) = path else {
        return Some(format!("Slot {number} is empty"));
    };
    open_file(workspace, path, window, cx).detach_and_notify_err(
        workspace.weak_handle(),
        window,
        cx,
    );
    None
}

fn open_file(
    workspace: &mut Workspace,
    path: String,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<anyhow::Result<()>> {
    let project: Entity<Project> = workspace.project().clone();
    let pane = workspace.active_pane().downgrade();
    cx.spawn_in(window, async move |workspace, cx| {
        // Opening a path that does not exist would create an empty buffer for it.
        let resolved = project
            .update(cx, |project, cx| project.resolve_abs_path(&path, cx))
            .await;
        anyhow::ensure!(
            resolved.is_some_and(|resolved| resolved.is_file()),
            "Could not find the file {path}"
        );
        // The worktree of a file outside the project is dropped unless it is held until the file
        // is open.
        let (worktree, relative_path) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(Path::new(&path), false, cx)
            })
            .await
            .with_context(|| format!("Could not open {path}"))?;
        let project_path = project::ProjectPath {
            worktree_id: worktree.read_with(cx, |worktree, _| worktree.id()),
            path: relative_path,
        };
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(project_path, Some(pane), true, window, cx)
            })?
            .await?;
        Ok(())
    })
}

fn toggle_list(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(key) = ProjectKey::of(workspace.project().read(cx), cx) else {
        show_toast(workspace, NO_FOLDER_MESSAGE.into(), cx);
        return;
    };
    let Some(slots) = project_slots(workspace, &key, cx) else {
        return;
    };
    let current_path = active_file_path(workspace, cx);
    let selected = slots
        .read(cx)
        .paths(&key)
        .iter()
        .position(|path| current_path.as_deref() == Some(Path::new(path)))
        .unwrap_or(0);
    let project = workspace.project().clone();
    let weak_workspace = workspace.weak_handle();
    workspace.toggle_modal(window, cx, |_, cx| {
        FileSlotList::new(weak_workspace, project, slots, key, selected, cx)
    });
}

fn follow_rename(
    workspace: &mut Workspace,
    old_abs_path: &Path,
    new_abs_path: &Path,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().read(cx);
    let path_style = project.path_style(cx);
    let Some(key) = ProjectKey::of(project, cx) else {
        return;
    };
    let old_abs_path = in_project_style(old_abs_path, path_style);
    let new_abs_path = in_project_style(new_abs_path, path_style);
    let saved = FileSlots::global(cx).update(cx, |slots, cx| {
        slots.follow_rename(&key, &old_abs_path, &new_abs_path, path_style, cx)
    });
    if let Some(saved) = saved.notify_err(workspace, cx) {
        saved.detach_and_notify_err(workspace.weak_handle(), window, cx);
    }
}

/// The paths of a rename are joined with this machine's separator, which on Windows is not the
/// separator of a remote project. A renamed worktree root also ends in a separator.
fn in_project_style(path: &Path, path_style: PathStyle) -> PathBuf {
    if cfg!(windows) && path_style.is_posix() {
        path_style.normalize_separators(path.to_string_lossy().replace('\\', "/"))
    } else {
        path_style.normalize_separators(path)
    }
}

fn file_name(path: &str, path_style: PathStyle) -> String {
    path_style
        .file_name(Path::new(path))
        .map_or_else(|| path.into(), |name| name.to_string_lossy().into_owned())
}
