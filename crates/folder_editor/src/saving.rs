//! Saving: plan, review, check that the plan still holds, and apply it one step at a time.

use anyhow::{Context as _, Result, anyhow, bail};
use gpui::{
    AsyncWindowContext, BorrowAppContext as _, Context, Entity, EntityId, Task, WeakEntity, Window,
};
use language::Point;
use project::{Project, ProjectPath};
use worktree::{CreatedEntry, EntryKind};

use crate::{
    editor_view::FolderEditor,
    plan::{Change, Plan, Problem, ProjectTree as _, Step},
    registry::{EntryRegistry, is_at_or_below, parse_marker, relocated},
    review::FolderChangeReview,
};

/// The line that asked for a step, in a form that survives edits to other lines.
struct LineTarget {
    editor: EntityId,
    anchor: language::Anchor,
}

pub(crate) enum SaveOutcome {
    Applied,
    /// The user already saw why: a review, or a toast.
    NotApplied,
}

#[derive(PartialEq)]
enum Outcome {
    Done,
    /// The result is excluded from the project, so it can't be listed.
    Excluded,
}

impl FolderEditor {
    pub(crate) fn save_changes(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<SaveOutcome>> {
        if self.is_saving {
            return Task::ready(Err(anyhow!("these changes are already being saved")));
        }
        self.set_saving(true, cx);
        cx.spawn_in(window, async move |this, cx| {
            let outcome = review_and_apply(&this, cx).await;
            this.update_in(cx, |this, window, cx| {
                this.set_saving(false, cx);
                this.refresh_from_disk(window, cx);
            })?;
            outcome
        })
    }

    fn set_saving(&mut self, is_saving: bool, cx: &mut Context<Self>) {
        self.is_saving = is_saving;
        for folder in &self.folders {
            folder
                .editor
                .update(cx, |editor, _| editor.set_read_only(is_saving));
        }
    }

    fn line_target(&self, step: &Step, cx: &Context<Self>) -> Option<LineTarget> {
        let line = step.line?;
        let editor = &self.folders.get(line.folder)?.editor;
        let buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
        Some(LineTarget {
            editor: editor.entity_id(),
            anchor: buffer.read(cx).anchor_before(Point::new(line.row, 0)),
        })
    }

    /// Updates the registry and the edited text for a step that was applied, so that what is
    /// left of the plan is exactly what remains to be done.
    fn record_step(
        &mut self,
        step: &Step,
        line: Option<&LineTarget>,
        outcome: Outcome,
        shown: &mut ProjectPath,
        cx: &mut Context<Self>,
    ) {
        let project = self.project_id();
        let is_dir = match &step.change {
            Change::CreateFolder { .. } => true,
            Change::CreateFile { .. } => false,
            Change::Copy { is_dir, .. } => *is_dir,
            Change::Move { from, to, .. } => {
                cx.update_global::<EntryRegistry, _>(|registry, _| {
                    registry.moved(project, from, to);
                    if outcome == Outcome::Excluded {
                        registry.retire(project, to);
                    }
                });
                for folder in &mut self.folders {
                    if let Some(location) = relocated(&folder.location, from, to) {
                        folder.location = location;
                    }
                }
                if let Some(location) = relocated(shown, from, to) {
                    *shown = location;
                }
                if outcome == Outcome::Excluded {
                    self.remove_line(line, cx);
                }
                return;
            }
            Change::Trash { path, .. } => {
                cx.update_global::<EntryRegistry, _>(|registry, _| registry.retire(project, path));
                if is_at_or_below(shown, path)
                    && let Some(parent) = path.path.parent()
                {
                    *shown = ProjectPath {
                        worktree_id: path.worktree_id,
                        path: parent.into_arc(),
                    };
                }
                self.folders
                    .retain(|folder| !is_at_or_below(&folder.location, path));
                self.current = self.current.min(self.folders.len().saturating_sub(1));
                return;
            }
        };
        if outcome == Outcome::Excluded {
            self.remove_line(line, cx);
            return;
        }
        let (Some(line), Some(target)) = (line, step.change.target()) else {
            return;
        };
        let id = cx.update_global::<EntryRegistry, _>(|registry, _| {
            registry.id_for(project, target.clone(), is_dir, false)
        });
        let Some(folder) = self
            .folders
            .iter_mut()
            .find(|folder| folder.editor.entity_id() == line.editor)
        else {
            return;
        };
        folder.baseline.push(id);
        let Some(buffer) = folder.editor.read(cx).buffer().read(cx).as_singleton() else {
            return;
        };
        buffer.update(cx, |buffer, cx| {
            let start = language::ToPoint::to_point(&line.anchor, buffer);
            let end = Point::new(start.row, buffer.line_len(start.row));
            let text = buffer.text_for_range(start..end).collect::<String>();
            let old_marker = parse_marker(&text).map_or(0, |(_, length)| length as u32);
            let marker_end = Point::new(start.row, old_marker);
            buffer.edit([(start..marker_end, id.marker())], None, cx);
        });
    }

    fn remove_line(&mut self, line: Option<&LineTarget>, cx: &mut Context<Self>) {
        let Some(line) = line else {
            return;
        };
        let buffer = self
            .folders
            .iter()
            .find(|folder| folder.editor.entity_id() == line.editor)
            .and_then(|folder| folder.editor.read(cx).buffer().read(cx).as_singleton());
        let Some(buffer) = buffer else {
            return;
        };
        buffer.update(cx, |buffer, cx| {
            let start = language::ToPoint::to_point(&line.anchor, buffer);
            let end = Point::new(start.row, buffer.line_len(start.row));
            buffer.edit([(start..end, "")], None, cx);
        });
    }
}

/// Builds the plan, scanning the folders it writes into that weren't scanned yet, since the
/// worktree doesn't know what is in them.
async fn current_plan(
    this: &WeakEntity<FolderEditor>,
    cx: &mut AsyncWindowContext,
) -> Result<Result<Plan, Vec<Problem>>> {
    loop {
        let (plan, expansions) = this.update(cx, |this, cx| {
            let plan = this.plan(cx);
            let mut unloaded = Vec::new();
            let targets = plan
                .iter()
                .flat_map(|plan| &plan.changes)
                .filter_map(Change::target);
            for target in targets {
                for ancestor in target.path.ancestors().skip(1) {
                    let ancestor = ProjectPath {
                        worktree_id: target.worktree_id,
                        path: ancestor.into_arc(),
                    };
                    let entry = this.project.read(cx).entry_for_path(&ancestor, cx);
                    if let Some(entry) = entry
                        && matches!(entry.kind, EntryKind::UnloadedDir | EntryKind::PendingDir)
                    {
                        unloaded.push((ancestor.worktree_id, entry.id));
                    }
                }
            }
            unloaded.sort();
            unloaded.dedup();
            let expansions = this.project.update(cx, |project, cx| {
                unloaded
                    .into_iter()
                    .filter_map(|(worktree, entry)| project.expand_entry(worktree, entry, cx))
                    .collect::<Vec<_>>()
            });
            (plan, expansions)
        })?;
        if expansions.is_empty() {
            return Ok(plan);
        }
        for expansion in expansions {
            expansion.await?;
        }
    }
}

async fn review_and_apply(
    this: &WeakEntity<FolderEditor>,
    cx: &mut AsyncWindowContext,
) -> Result<SaveOutcome> {
    let workspace = this.read_with(cx, |this, _| this.workspace.clone())?;
    let plan = match current_plan(this, cx).await? {
        Ok(plan) => plan,
        Err(problems) => {
            match problems.as_slice() {
                [problem] => this.update(cx, |this, cx| this.toast(problem.to_string(), cx))?,
                _ => FolderChangeReview::show_problems(&workspace, &problems, cx),
            }
            return Ok(SaveOutcome::NotApplied);
        }
    };
    if plan.is_empty() {
        return Ok(SaveOutcome::Applied);
    }

    let changes = this.update(cx, |this, cx| {
        plan.changes
            .iter()
            .map(|change| (change.clone(), describe(this, change, cx)))
            .collect::<Vec<_>>()
    })?;
    if !FolderChangeReview::ask(&workspace, &changes, cx).await {
        return Ok(SaveOutcome::NotApplied);
    }
    if current_plan(this, cx).await?.as_ref() != Ok(&plan) {
        let message = "The folder changed on disk while you were reviewing. Review the changes \
                       again.";
        this.update(cx, |this, cx| this.toast(message, cx))?;
        return Ok(SaveOutcome::NotApplied);
    }
    apply(this, &plan, &changes, cx).await
}

fn describe(this: &FolderEditor, change: &Change, cx: &gpui::App) -> String {
    let files = this.files(cx);
    change.description(|path| files.describe(path))
}

async fn apply(
    this: &WeakEntity<FolderEditor>,
    plan: &Plan,
    changes: &[(Change, String)],
    cx: &mut AsyncWindowContext,
) -> Result<SaveOutcome> {
    let (project, lines, mut shown) = this.update(cx, |this, cx| {
        let lines = plan
            .steps
            .iter()
            .map(|step| this.line_target(step, cx))
            .collect::<Vec<_>>();
        let shown = this
            .folders
            .get(this.current)
            .map(|folder| folder.location.clone());
        anyhow::Ok((
            this.project.clone(),
            lines,
            shown.context("no folder is shown")?,
        ))
    })??;

    let mut applied = 0;
    let mut failure = None;
    for (step, line) in plan.steps.iter().zip(&lines) {
        match apply_step(&project, step, cx).await {
            Ok(outcome) => {
                this.update(cx, |this, cx| {
                    this.record_step(step, line.as_ref(), outcome, &mut shown, cx)
                })?;
                applied += usize::from(step.completes_change);
            }
            Err(error) => {
                let description = changes
                    .get(step.change_index)
                    .map_or("A change", |(_, description)| description);
                failure = Some(format!(
                    "{description} failed: {error:#}. {applied} of {} changes were applied; the \
                     rest is still in the buffer.",
                    changes.len()
                ));
                break;
            }
        }
    }

    this.update_in(cx, |this, window, cx| {
        this.set_saving(false, cx);
        match &failure {
            None => this.reload_all(&shown, window, cx),
            Some(message) => {
                this.show_nearest(&shown, window, cx);
                this.toast(message.clone(), cx);
            }
        }
        this.update_status(cx);
    })?;
    Ok(match failure {
        Some(_) => SaveOutcome::NotApplied,
        None => SaveOutcome::Applied,
    })
}

async fn apply_step(
    project: &Entity<Project>,
    step: &Step,
    cx: &mut AsyncWindowContext,
) -> Result<Outcome> {
    // Creating over a file empties it, and the worktree doesn't know about excluded files.
    if let Some(target) = step.change.target() {
        let (lookup, shown_target) = project.update(cx, |project, cx| {
            let worktree = project
                .worktree_for_id(target.worktree_id, cx)
                .context("the worktree was removed")?;
            let abs_path = worktree.read(cx).absolutize(&target.path);
            let lookup = project
                .host_path_is_dir(&abs_path, cx)
                .context("the host can't be asked what exists")?;
            anyhow::Ok((lookup, abs_path))
        })?;
        if let Some(is_dir) = lookup.await? {
            let is_needed_folder =
                step.line.is_none() && matches!(step.change, Change::CreateFolder { .. });
            if is_dir && is_needed_folder {
                return Ok(Outcome::Done);
            }
            bail!("`{}` already exists", shown_target.display());
        }
    }

    let entry_id = |path: &ProjectPath, cx: &mut AsyncWindowContext| {
        project.read_with(cx, |project, cx| {
            project
                .entry_for_path(path, cx)
                .map(|entry| (entry.id, entry.is_dir()))
                .with_context(|| {
                    format!(
                        "`{}` no longer exists",
                        path.path.display(project.path_style(cx))
                    )
                })
        })
    };
    let outcome = |created: CreatedEntry| match created {
        CreatedEntry::Included(_) => Outcome::Done,
        CreatedEntry::Excluded { .. } => Outcome::Excluded,
    };

    match &step.change {
        Change::CreateFolder { path } | Change::CreateFile { path } => {
            let is_dir = matches!(step.change, Change::CreateFolder { .. });
            let creation = project.update(cx, |project, cx| {
                project.create_entry(path.clone(), is_dir, cx)
            });
            Ok(outcome(creation.await?))
        }
        Change::Copy { from, to, .. } => {
            let (entry, _) = entry_id(from, cx)?;
            let copy = project.update(cx, |project, cx| project.copy_entry(entry, to.clone(), cx));
            Ok(match copy.await? {
                Some(_) => Outcome::Done,
                None => Outcome::Excluded,
            })
        }
        Change::Move { from, to, .. } => {
            let (entry, _) = entry_id(from, cx)?;
            let rename = project.update(cx, |project, cx| {
                project.rename_entry(entry, to.clone(), cx)
            });
            Ok(outcome(rename.await?))
        }
        Change::Trash { path, is_dir, .. } => {
            let (entry, is_dir_now) = entry_id(path, cx)?;
            if is_dir_now != *is_dir {
                bail!("it was replaced on disk");
            }
            project
                .update(cx, |project, cx| project.trash_entry(entry, cx))
                .context("it no longer exists")?
                .await?;
            Ok(Outcome::Done)
        }
    }
}
