//! The tab: one editor for each folder visited in it, with navigation between them.

use std::any::TypeId;

use anyhow::{Context as _, Result, anyhow};
use editor::{
    Editor, EditorEvent, SelectionEffects,
    actions::{
        Backspace as EditorBackspace, DeleteToBeginningOfLine, DeleteToPreviousSubwordStart,
        DeleteToPreviousWordStart,
    },
};
use gpui::{
    Action as _, AnyEntity, App, Context, Entity, EventEmitter, FocusHandle, Focusable,
    PromptLevel, Render, SharedString, Subscription, Task, WeakEntity, Window,
};
use language::{Buffer, Point, language_settings::SoftWrap};
use multi_buffer::MultiBufferRow;
use project::{Project, ProjectPath};
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    Item, SaveIntent, ToolbarItemLocation, Workspace,
    item::{ItemBufferKind, ItemEvent, SaveOptions},
    notifications::NotifyTaskExt as _,
    searchable::SearchableItemHandle,
};

use crate::{
    Backspace, ChangeName, DiscardChanges, OpenEntry, OpenParent,
    listing::{Listing, ProjectFiles, ensure_loaded, is_loaded, read_listing},
    markers::{
        EmptiedLines, keep_cursor_after_marker, line_text, marker_length, restore_markers,
        sync_folds,
    },
    plan::{self, FolderText, Plan, Problem, ProjectTree as _},
    registry::{EntryId, EntryRegistry, parse_marker},
    saving::SaveOutcome,
    show_toast,
};

pub(crate) struct FolderBuffer {
    pub location: ProjectPath,
    pub editor: Entity<Editor>,
    pub baseline: Vec<EntryId>,
    /// The listing the editor was filled with, to tell whether it was edited since.
    loaded_text: String,
    pub hidden_names: usize,
    _subscriptions: [Subscription; 2],
}

#[derive(Clone, Copy, Default, PartialEq)]
struct PendingStatus {
    changes: usize,
    problems: usize,
}

pub struct FolderEditor {
    pub(crate) workspace: WeakEntity<Workspace>,
    pub(crate) project: Entity<Project>,
    focus_handle: FocusHandle,
    /// In the order in which they were first visited.
    pub(crate) folders: Vec<FolderBuffer>,
    pub(crate) current: usize,
    status: PendingStatus,
    pub(crate) is_saving: bool,
    navigation: Task<()>,
    refresh: Task<()>,
    _subscriptions: [Subscription; 2],
}

impl FolderEditor {
    pub(crate) fn open(
        workspace: &mut Workspace,
        folder: ProjectPath,
        entry: Option<ProjectPath>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let project = workspace.project().clone();
        cx.spawn_in(window, async move |workspace, cx| {
            ensure_loaded(&project, &folder, cx).await?;
            workspace.update_in(cx, |workspace, window, cx| {
                // Another request may have opened one while the folder was being scanned.
                let existing = workspace
                    .active_pane()
                    .read(cx)
                    .items_of_type::<FolderEditor>()
                    .next();
                if let Some(existing) = existing {
                    workspace.activate_item(&existing, true, true, window, cx);
                    existing.update(cx, |existing, cx| existing.show(folder, entry, window, cx));
                    return anyhow::Ok(());
                }
                let listing =
                    read_listing(&project, &folder, cx).context("the folder no longer exists")?;
                let weak_workspace = workspace.weak_handle();
                let view = cx.new(|cx| {
                    Self::new(weak_workspace, project, folder, listing, entry, window, cx)
                });
                workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
                Ok(())
            })?
        })
        .detach_and_notify_err(workspace.weak_handle(), window, cx);
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        folder: ProjectPath,
        listing: Listing,
        entry: Option<ProjectPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let subscriptions = [
            cx.subscribe_in(&project, window, |this, _, event, window, cx| {
                if matches!(
                    event,
                    project::Event::WorktreeUpdatedEntries(..) | project::Event::WorktreeRemoved(_)
                ) {
                    this.refresh_from_disk(window, cx);
                }
            }),
            cx.on_focus(&focus_handle, window, |this, window, cx| {
                if let Some(editor) = this.editor() {
                    window.focus(&editor.focus_handle(cx), cx);
                }
            }),
        ];
        let mut this = Self {
            workspace,
            project,
            focus_handle,
            folders: Vec::new(),
            current: 0,
            status: PendingStatus::default(),
            is_saving: false,
            navigation: Task::ready(()),
            refresh: Task::ready(()),
            _subscriptions: subscriptions,
        };
        let buffer = this.folder_buffer(folder, listing, window, cx);
        this.folders.push(buffer);
        if let Some(entry) = entry {
            this.place_cursor_on_entry(&entry, window, cx);
        }
        this
    }

    pub(crate) fn editor(&self) -> Option<&Entity<Editor>> {
        self.folders.get(self.current).map(|folder| &folder.editor)
    }

    fn location(&self) -> Option<&ProjectPath> {
        self.folders
            .get(self.current)
            .map(|folder| &folder.location)
    }

    pub(crate) fn project_id(&self) -> u64 {
        self.project.entity_id().as_u64()
    }

    pub(crate) fn files<'a>(&self, cx: &'a App) -> ProjectFiles<'a>
    where
        Self: 'a,
    {
        ProjectFiles {
            project: self.project.read(cx),
            cx,
        }
    }

    fn new_editor(
        &self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<Editor>, [Subscription; 2]) {
        let buffer = cx.new(|cx| Buffer::local(text, cx));
        let is_read_only = self.is_saving;
        let editor = cx.new(|cx| {
            let mut editor = Editor::for_buffer(buffer.clone(), None, window, cx);
            editor.set_read_only(is_read_only);
            editor.set_soft_wrap_mode(SoftWrap::None, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.set_show_indent_guides(false, cx);
            editor.set_show_completions_on_input(Some(false));
            editor.set_completion_provider(None);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.disable_inline_diagnostics();
            editor.disable_diagnostics(cx);
            editor.set_show_git_diff_gutter(false, cx);
            editor.set_show_code_actions(false, cx);
            editor.set_show_runnables(false, cx);
            editor.set_show_breakpoints(false, cx);
            editor.set_show_bookmarks(false, cx);
            editor
        });
        let mut seen = buffer.read(cx).text_snapshot();
        let subscriptions = [
            cx.subscribe_in(
                &editor,
                window,
                move |this, editor, event, window, cx| match event {
                    EditorEvent::BufferEdited => {
                        restore_markers(editor, &seen, EmptiedLines::Leave, window, cx);
                        seen = buffer.read(cx).text_snapshot();
                        this.update_status(cx);
                    }
                    EditorEvent::SelectionsChanged { .. } => {
                        let project = this.project_id();
                        editor.update(cx, |editor, cx| {
                            sync_folds(editor, project, window, cx);
                            keep_cursor_after_marker(editor, window, cx);
                        });
                    }
                    _ => {}
                },
            ),
            // Edits, undo and unfolding all notify, and can each leave a marker unfolded.
            cx.observe_in(&editor, window, |this, editor, window, cx| {
                let project = this.project_id();
                editor.update(cx, |editor, cx| sync_folds(editor, project, window, cx));
            }),
        ];
        (editor, subscriptions)
    }

    fn folder_buffer(
        &self,
        location: ProjectPath,
        listing: Listing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> FolderBuffer {
        let (editor, subscriptions) = self.new_editor(listing.text.clone(), window, cx);
        let project = self.project_id();
        editor.update(cx, |editor, cx| {
            sync_folds(editor, project, window, cx);
            place_cursor(editor, Point::zero(), window, cx);
        });
        FolderBuffer {
            location,
            editor,
            baseline: listing.entries,
            loaded_text: listing.text,
            hidden_names: listing.hidden_names,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn is_pristine(&self, index: usize, cx: &App) -> bool {
        self.folders
            .get(index)
            .is_some_and(|folder| folder.editor.read(cx).text(cx) == folder.loaded_text)
    }

    /// Fills the folder from disk. `replace_editor` also forgets the undo history of an editor
    /// that already shows the listing. Returns false if the folder is gone.
    fn reload(
        &mut self,
        index: usize,
        replace_editor: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(folder) = self.folders.get(index) else {
            return false;
        };
        let location = folder.location.clone();
        let editor = folder.editor.clone();
        let Some(listing) = read_listing(&self.project, &location, cx) else {
            return false;
        };
        if !replace_editor && editor.read(cx).text(cx) == listing.text {
            if let Some(folder) = self.folders.get_mut(index) {
                folder.baseline = listing.entries;
                folder.loaded_text = listing.text;
                folder.hidden_names = listing.hidden_names;
            }
            return true;
        }

        let (cursor, cursor_entry) = editor.update(cx, |editor, cx| cursor_and_entry(editor, cx));
        let was_focused = editor.focus_handle(cx).is_focused(window);
        let buffer = self.folder_buffer(location, listing, window, cx);
        buffer.editor.update(cx, |editor, cx| {
            let row = cursor_entry
                .and_then(|entry| row_of(editor, cx, |id| id == entry))
                .unwrap_or(cursor.row);
            place_cursor(editor, Point::new(row, cursor.column), window, cx);
        });
        if was_focused {
            window.focus(&buffer.editor.focus_handle(cx), cx);
        }
        if let Some(folder) = self.folders.get_mut(index) {
            *folder = buffer;
        }
        true
    }

    fn place_cursor_on_entry(
        &mut self,
        entry: &ProjectPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.editor().cloned() else {
            return;
        };
        let project = self.project_id();
        editor.update(cx, |editor, cx| {
            let row = row_of(editor, cx, |id| {
                cx.global::<EntryRegistry>()
                    .get(project, id)
                    .is_some_and(|registered| registered.location.as_ref() == Some(entry))
            });
            if let Some(row) = row {
                place_cursor(editor, Point::new(row, 0), window, cx);
            }
        });
    }

    /// Switches to a folder, keeping the edits made to the ones visited before.
    pub(crate) fn show(
        &mut self,
        folder: ProjectPath,
        entry: Option<ProjectPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_saving {
            return;
        }
        // Switching at once lets keys typed right after the navigation reach the new folder.
        if is_loaded(&self.project, &folder, cx) {
            self.navigation = Task::ready(());
            self.display_or_report(Ok(()), folder, entry, window, cx);
            return;
        }
        let project = self.project.clone();
        self.navigation = cx.spawn_in(window, async move |this, cx| {
            let loaded = ensure_loaded(&project, &folder, cx).await;
            this.update_in(cx, |this, window, cx| {
                this.display_or_report(loaded, folder, entry, window, cx)
            })
            .log_err();
        });
    }

    fn display_or_report(
        &mut self,
        loaded: Result<()>,
        folder: ProjectPath,
        entry: Option<ProjectPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = loaded.and_then(|()| self.display(folder, entry, window, cx));
        if let Err(error) = shown {
            // The workspace may be the caller, and it shows the toast.
            let this = cx.weak_entity();
            window.defer(cx, move |_, cx| {
                this.update(cx, |this, cx| this.toast(format!("{error:#}"), cx))
                    .log_err();
            });
        }
    }

    fn display(
        &mut self,
        location: ProjectPath,
        entry: Option<ProjectPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        if self.is_saving {
            return Ok(());
        }
        let was_focused = self.focus_handle.contains_focused(window, cx);
        let position = self
            .folders
            .iter()
            .position(|folder| folder.location == location);
        match position {
            Some(index) => {
                if self.is_pristine(index, cx) && !self.reload(index, false, window, cx) {
                    return Err(anyhow!("the folder no longer exists"));
                }
                self.current = index;
            }
            None => {
                let listing = read_listing(&self.project, &location, cx)
                    .context("the folder no longer exists")?;
                let buffer = self.folder_buffer(location, listing, window, cx);
                self.folders.push(buffer);
                self.current = self.folders.len() - 1;
            }
        }
        if let Some(entry) = entry {
            self.place_cursor_on_entry(&entry, window, cx);
        }
        self.current_folder_changed(was_focused, window, cx);
        Ok(())
    }

    fn current_folder_changed(&mut self, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if focus && let Some(editor) = self.editor() {
            window.focus(&editor.focus_handle(cx), cx);
        }
        // The toolbar holds on to the editor it searches, and reads this entity to replace it.
        let this = cx.entity();
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    let pane = workspace.active_pane().clone();
                    let is_active = pane
                        .read(cx)
                        .active_item()
                        .is_some_and(|item| item.item_id() == this.entity_id());
                    if is_active {
                        let toolbar = pane.read(cx).toolbar().clone();
                        toolbar.update(cx, |toolbar, cx| {
                            toolbar.set_active_item(Some(&this), window, cx)
                        });
                    }
                })
                .log_err();
        });
        self.update_status(cx);
        cx.emit(ItemEvent::UpdateTab);
        cx.notify();
    }

    /// Shows `location`, or the closest folder above it that still exists.
    pub(crate) fn show_nearest(
        &mut self,
        location: &ProjectPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let position = self
            .folders
            .iter()
            .position(|folder| folder.location == *location);
        if let Some(index) = position {
            let was_focused = self.focus_handle.contains_focused(window, cx);
            self.current = index;
            self.current_folder_changed(was_focused, window, cx);
            return;
        }
        self.current = self.current.min(self.folders.len().saturating_sub(1));
        let nearest = location
            .path
            .ancestors()
            .map(|ancestor| ProjectPath {
                worktree_id: location.worktree_id,
                path: ancestor.into_arc(),
            })
            .find(|ancestor| self.files(cx).is_dir(ancestor) == Some(true));
        if let Some(nearest) = nearest {
            self.show(nearest, None, window, cx);
        }
    }

    /// Fills every folder from disk and drops the ones that are gone.
    pub(crate) fn reload_all(
        &mut self,
        shown: &ProjectPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for index in (0..self.folders.len()).rev() {
            if !self.reload(index, true, window, cx) && self.folders.len() > 1 {
                self.folders.remove(index);
            }
        }
        self.show_nearest(shown, window, cx);
    }

    fn scan_folders(&self, window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
        let project = self.project.clone();
        let files = self.files(cx);
        let locations = self
            .folders
            .iter()
            .map(|folder| folder.location.clone())
            .filter(|location| files.is_dir(location) == Some(true))
            .collect::<Vec<_>>();
        cx.spawn_in(window, async move |_, cx| {
            for location in locations {
                ensure_loaded(&project, &location, cx).await.log_err();
            }
        })
    }

    /// Brings unedited folders up to date with the disk.
    pub(crate) fn refresh_from_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_saving {
            return;
        }
        let scan = self.scan_folders(window, cx);
        self.refresh = cx.spawn_in(window, async move |this, cx| {
            scan.await;
            this.update_in(cx, |this, window, cx| {
                if this.is_saving {
                    return;
                }
                let shown = this.location().cloned();
                for index in (0..this.folders.len()).rev() {
                    if this.is_pristine(index, cx)
                        && !this.reload(index, false, window, cx)
                        && this.folders.len() > 1
                    {
                        this.folders.remove(index);
                        if index < this.current {
                            this.current -= 1;
                        }
                    }
                }
                if let Some(shown) = shown {
                    let is_gone = this.files(cx).is_dir(&shown) != Some(true);
                    if is_gone || this.location() != Some(&shown) {
                        this.show_nearest(&shown, window, cx);
                    }
                }
                this.update_status(cx);
            })
            .log_err();
        });
    }

    fn discard_all(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<Result<()>> {
        if self.is_saving {
            return Task::ready(Err(anyhow!("the changes are being saved")));
        }
        let scan = self.scan_folders(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            scan.await;
            this.update_in(cx, |this, window, cx| {
                if this.is_saving {
                    return;
                }
                if let Some(shown) = this.location().cloned() {
                    this.reload_all(&shown, window, cx);
                }
            })
        })
    }

    pub(crate) fn plan(&self, cx: &App) -> Result<Plan, Vec<Problem>> {
        if (0..self.folders.len()).all(|index| self.is_pristine(index, cx)) {
            return Ok(Plan::default());
        }
        let texts = self
            .folders
            .iter()
            .map(|folder| folder.editor.read(cx).text(cx))
            .collect::<Vec<_>>();
        let folders = self
            .folders
            .iter()
            .zip(&texts)
            .map(|(folder, text)| FolderText {
                folder: folder.location.clone(),
                baseline: &folder.baseline,
                text,
            })
            .collect::<Vec<_>>();
        plan::build(
            &folders,
            cx.global::<EntryRegistry>(),
            self.project_id(),
            &self.files(cx),
            self.project.read(cx).path_style(cx),
        )
    }

    pub(crate) fn update_status(&mut self, cx: &mut Context<Self>) {
        let status = match self.plan(cx) {
            Ok(plan) => PendingStatus {
                changes: plan.changes.len(),
                problems: 0,
            },
            Err(problems) => PendingStatus {
                changes: 0,
                problems: problems.len(),
            },
        };
        if status != self.status {
            self.status = status;
            cx.emit(ItemEvent::UpdateTab);
            cx.notify();
        }
    }

    pub(crate) fn toast(&self, message: impl Into<String>, cx: &mut App) {
        self.workspace
            .update(cx, |workspace, cx| show_toast(workspace, message, cx))
            .log_err();
    }

    /// Handled here, so that the workspace doesn't report a second time what the review or a
    /// toast already said.
    fn save_action(
        &mut self,
        action: &workspace::Save,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action.save_intent == Some(SaveIntent::Skip) {
            cx.propagate();
            return;
        }
        let workspace = self.workspace.clone();
        self.save_changes(window, cx)
            .detach_and_notify_err(workspace, window, cx);
    }

    fn open_entry(&mut self, _: &OpenEntry, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor().cloned() else {
            return;
        };
        let (_, entry) = editor.update(cx, |editor, cx| cursor_and_entry(editor, cx));
        let Some(entry) = entry else {
            self.toast("Save first to open new entries", cx);
            return;
        };
        let target = cx
            .global::<EntryRegistry>()
            .get(self.project_id(), entry)
            .and_then(|registered| Some((registered.location.clone()?, registered.is_dir)))
            .filter(|(location, is_dir)| self.files(cx).is_dir(location) == Some(*is_dir));
        match target {
            None => self.toast("This entry no longer exists", cx),
            Some((folder, true)) => self.show(folder, None, window, cx),
            Some((file, false)) => {
                let workspace = self.workspace.clone();
                workspace
                    .update(cx, |workspace, cx| {
                        workspace
                            .open_path(file, None, true, window, cx)
                            .detach_and_notify_err(workspace.weak_handle(), window, cx);
                    })
                    .log_err();
            }
        }
    }

    fn open_parent(&mut self, _: &OpenParent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(location) = self.location().cloned() else {
            return;
        };
        let Some(parent) = location.path.parent() else {
            return;
        };
        let parent = ProjectPath {
            worktree_id: location.worktree_id,
            path: parent.into_arc(),
        };
        self.show(parent, Some(location), window, cx);
    }

    fn backspace(&mut self, _: &Backspace, _: &mut Window, cx: &mut Context<Self>) {
        let would_damage_marker = self.editor().is_some_and(|editor| {
            editor.update(cx, |editor, cx| {
                cursors_after_markers(editor, cx).contains(&true)
            })
        });
        if !would_damage_marker {
            cx.propagate();
        }
    }

    fn delete_to_beginning_of_line(
        &mut self,
        _: &DeleteToBeginningOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.keep_markers_through_deletion(window, cx);
    }

    /// For the deletions that take the text before an empty cursor. Deleting a selection is
    /// left alone.
    fn delete_backwards<A>(&mut self, _: &A, window: &mut Window, cx: &mut Context<Self>) {
        let has_selection = self.editor().is_some_and(|editor| {
            editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                editor
                    .selections
                    .all::<Point>(&snapshot)
                    .iter()
                    .any(|selection| !selection.is_empty())
            })
        });
        if !has_selection {
            self.keep_markers_through_deletion(window, cx);
        }
    }

    /// Runs before the editor handles a deletion, which may then take at most the text after
    /// a marker.
    fn keep_markers_through_deletion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor().cloned() else {
            return;
        };
        let cursors = editor.update(cx, |editor, cx| cursors_after_markers(editor, cx));
        if cursors.iter().all(|is_after_marker| *is_after_marker) {
            cx.stop_propagation();
            return;
        }
        let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
            return;
        };
        let before = buffer.read(cx).text_snapshot();
        window.defer(cx, move |window, cx| {
            restore_markers(&editor, &before, EmptiedLines::Restore, window, cx);
        });
    }

    fn change_name(&mut self, _: &ChangeName, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor().cloned() else {
            return;
        };
        // Vim has to be in insert mode before the edit, so that one undo reverts both the
        // removed name and the typed one.
        match cx.build_action("vim::SwitchToInsertMode", None) {
            Ok(action) => window.dispatch_action(action, cx),
            Err(error) => {
                log::error!("failed to switch to insert mode: {error}");
                return;
            }
        }
        window.defer(cx, move |window, cx| {
            editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                let row = editor.selections.newest::<Point>(&snapshot).head().row;
                let buffer = snapshot.buffer_snapshot();
                let start = Point::new(row, marker_length(buffer, row).unwrap_or(0));
                let end = Point::new(row, buffer.line_len(MultiBufferRow(row)));
                editor.transact(window, cx, |editor, window, cx| {
                    editor.edit([(start..end, "")], cx);
                    editor.change_selections(
                        SelectionEffects::default(),
                        window,
                        cx,
                        |selections| selections.select_ranges([start..start]),
                    );
                });
            });
        });
    }

    fn discard_changes(&mut self, _: &DiscardChanges, window: &mut Window, cx: &mut Context<Self>) {
        let answer = (self.status != PendingStatus::default()).then(|| {
            window.prompt(
                PromptLevel::Warning,
                "Discard all changes in these folders?",
                None,
                &["Discard", "Cancel"],
                cx,
            )
        });
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            if let Some(answer) = answer
                && answer.await? != 0
            {
                return anyhow::Ok(());
            }
            this.update_in(cx, |this, window, cx| this.discard_all(window, cx))?
                .await
        })
        .detach_and_notify_err(workspace, window, cx);
    }

    fn folder_name(&self, cx: &App) -> String {
        let Some(location) = self.location() else {
            return String::new();
        };
        match location.path.file_name() {
            Some(name) => name.to_string(),
            None => self.files(cx).describe(location),
        }
    }

    fn absolute_path(&self, cx: &App) -> Option<SharedString> {
        let location = self.location()?;
        let worktree = self
            .project
            .read(cx)
            .worktree_for_id(location.worktree_id, cx)?;
        let path = worktree.read(cx).absolutize(&location.path);
        Some(path.to_string_lossy().into_owned().into())
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let count = |count: usize, noun: &str| {
            let plural = if count == 1 { "" } else { "s" };
            format!("{count} {noun}{plural}")
        };
        let hidden_names = self
            .folders
            .get(self.current)
            .map_or(0, |folder| folder.hidden_names);
        let is_dirty = self.status != PendingStatus::default();
        h_flex()
            .flex_none()
            .w_full()
            .justify_between()
            .gap_2()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().toolbar_background)
            .child(
                h_flex()
                    .gap_2()
                    .children(
                        self.absolute_path(cx)
                            .map(|path| Label::new(path).size(LabelSize::Small)),
                    )
                    .when(self.status.changes > 0, |this| {
                        this.child(
                            Label::new(count(self.status.changes, "change"))
                                .size(LabelSize::Small)
                                .color(Color::Modified),
                        )
                    })
                    .when(self.status.problems > 0, |this| {
                        this.child(
                            Label::new(count(self.status.problems, "problem"))
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        )
                    })
                    .when(hidden_names > 0, |this| {
                        let entries = if hidden_names == 1 {
                            "entry"
                        } else {
                            "entries"
                        };
                        this.child(
                            Label::new(format!(
                                "{hidden_names} {entries} with line breaks in their names are \
                                 not shown"
                            ))
                            .size(LabelSize::Small)
                            .color(Color::Warning),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(is_dirty, |this| {
                        this.child(
                            Button::new("discard-folder-changes", "Discard")
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.discard_changes(&DiscardChanges, window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("review-folder-changes", "Review changes")
                            .label_size(LabelSize::Small)
                            .tooltip(Tooltip::text("Save these folders"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                window.focus(&this.focus_handle, cx);
                                window.dispatch_action(
                                    workspace::Save { save_intent: None }.boxed_clone(),
                                    cx,
                                );
                            })),
                    ),
            )
    }
}

/// For each selection, whether it is an empty cursor directly after a marker.
fn cursors_after_markers(editor: &mut Editor, cx: &mut Context<Editor>) -> Vec<bool> {
    let snapshot = editor.display_snapshot(cx);
    editor
        .selections
        .all::<Point>(&snapshot)
        .iter()
        .map(|selection| {
            selection.is_empty()
                && marker_length(snapshot.buffer_snapshot(), selection.head().row)
                    == Some(selection.head().column)
        })
        .collect()
}

fn cursor_and_entry(editor: &mut Editor, cx: &mut Context<Editor>) -> (Point, Option<EntryId>) {
    let snapshot = editor.display_snapshot(cx);
    let cursor = editor.selections.newest::<Point>(&snapshot).head();
    let line = line_text(snapshot.buffer_snapshot(), cursor.row);
    (cursor, parse_marker(&line).map(|(entry, _)| entry))
}

fn row_of(editor: &Editor, cx: &App, is_wanted: impl Fn(EntryId) -> bool) -> Option<u32> {
    editor
        .text(cx)
        .split('\n')
        .position(|line| parse_marker(line).is_some_and(|(entry, _)| is_wanted(entry)))
        .map(|row| row as u32)
}

/// Puts the cursor as close to `point` as the text allows, after any marker.
fn place_cursor(editor: &mut Editor, point: Point, window: &mut Window, cx: &mut Context<Editor>) {
    let snapshot = editor.display_snapshot(cx);
    let buffer = snapshot.buffer_snapshot();
    let row = point.row.min(buffer.max_point().row);
    let column = point
        .column
        .max(marker_length(buffer, row).unwrap_or(0))
        .min(buffer.line_len(MultiBufferRow(row)));
    let column = buffer
        .clip_point(Point::new(row, column), language::Bias::Left)
        .column;
    let target = Point::new(row, column);
    editor.change_selections(SelectionEffects::default(), window, cx, |selections| {
        selections.select_ranges([target..target])
    });
}

impl EventEmitter<ItemEvent> for FolderEditor {}

impl Focusable for FolderEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for FolderEditor {
    type Event = ItemEvent;

    fn to_item_events(event: &ItemEvent, f: &mut dyn FnMut(ItemEvent)) {
        f(*event);
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        format!("{}/", self.folder_name(cx)).into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Folder))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        self.absolute_path(cx)
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        _: &'a App,
    ) -> Option<AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            self.editor().map(|editor| editor.clone().into())
        } else {
            None
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        let editor = self.editor()?;
        Some(Box::new(editor.clone()))
    }

    fn breadcrumb_location(&self, _: &App) -> ToolbarItemLocation {
        ToolbarItemLocation::Hidden
    }

    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn is_dirty(&self, _: &App) -> bool {
        self.status != PendingStatus::default()
    }

    fn can_save(&self, _: &App) -> bool {
        true
    }

    fn save(
        &mut self,
        options: SaveOptions,
        _: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if options.autosave {
            return Task::ready(Ok(()));
        }
        let save = self.save_changes(window, cx);
        cx.spawn(async move |_, _| match save.await? {
            SaveOutcome::Applied => Ok(()),
            // The pane has to keep the tab open.
            SaveOutcome::NotApplied => Err(anyhow!("the changes were not applied")),
        })
    }

    fn reload(
        &mut self,
        _: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.discard_all(window, cx)
    }
}

impl Render for FolderEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .key_context("FolderEditor")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::open_entry))
            .on_action(cx.listener(Self::open_parent))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::change_name))
            .on_action(cx.listener(Self::discard_changes))
            .on_action(cx.listener(Self::save_action))
            .capture_action(cx.listener(Self::delete_backwards::<EditorBackspace>))
            .capture_action(cx.listener(Self::delete_backwards::<DeleteToPreviousWordStart>))
            .capture_action(cx.listener(Self::delete_backwards::<DeleteToPreviousSubwordStart>))
            .capture_action(cx.listener(Self::delete_to_beginning_of_line))
            .child(div().flex_1().min_h_0().children(self.editor().cloned()))
            .child(self.render_status_bar(cx))
    }
}
