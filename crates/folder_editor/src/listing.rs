//! Reads folders through the project's worktrees.

use anyhow::{Context as _, Result};
use gpui::{App, AsyncApp, BorrowAppContext as _, Entity};
use project::{Project, ProjectPath, WorktreeId};
use project_panel::project_panel_settings::ProjectPanelSettings;
use settings::Settings as _;
use util::{
    paths::{PathStyle, SortMode, compare_rel_paths_by},
    rel_path::RelPath,
};
use workspace::Workspace;
use worktree::{EntryKind, Worktree};

use crate::{
    plan::{CaseSensitivity, ProjectTree},
    registry::{EntryId, EntryRegistry},
};

pub struct ProjectFiles<'a> {
    pub project: &'a Project,
    pub cx: &'a App,
}

impl ProjectTree for ProjectFiles<'_> {
    fn is_dir(&self, path: &ProjectPath) -> Option<bool> {
        let worktree = self
            .project
            .worktree_for_id(path.worktree_id, self.cx)?
            .read(self.cx);
        if let Some(entry) = worktree.entry_for_path(&path.path) {
            return Some(entry.is_dir());
        }
        if self.case_sensitivity(path.worktree_id) != CaseSensitivity::Insensitive {
            return None;
        }
        is_dir_ignoring_case(worktree, &path.path)
    }

    fn case_sensitivity(&self, worktree: WorktreeId) -> CaseSensitivity {
        let local = self
            .project
            .worktree_for_id(worktree, self.cx)
            .and_then(|worktree| {
                let worktree = worktree.read(self.cx);
                Some(worktree.as_local()?.fs_is_case_sensitive())
            });
        match local {
            Some(true) => CaseSensitivity::Sensitive,
            Some(false) => CaseSensitivity::Insensitive,
            None if self.project.path_style(self.cx) == PathStyle::Windows => {
                CaseSensitivity::Insensitive
            }
            None => CaseSensitivity::Unknown,
        }
    }

    fn describe(&self, path: &ProjectPath) -> String {
        let path_style = self.project.path_style(self.cx);
        let relative = path.path.display(path_style);
        let root_name = self
            .project
            .worktree_for_id(path.worktree_id, self.cx)
            .map(|worktree| worktree.read(self.cx).root_name_str().to_string())
            .unwrap_or_default();
        if path.path.is_empty() {
            root_name
        } else if self.project.visible_worktrees(self.cx).count() > 1 {
            format!("{root_name}{}{relative}", path_style.primary_separator())
        } else {
            relative.into_owned()
        }
    }
}

fn is_dir_ignoring_case(worktree: &Worktree, path: &RelPath) -> Option<bool> {
    let mut found = worktree.root_entry()?;
    for component in path.components() {
        let wanted = component.to_lowercase();
        found = worktree.child_entries(&found.path).find(|child| {
            child
                .path
                .file_name()
                .is_some_and(|name| name.to_lowercase() == wanted)
        })?;
    }
    Some(found.is_dir())
}

pub struct Listing {
    pub text: String,
    pub entries: Vec<EntryId>,
    /// Entries that can't be shown on one line.
    pub hidden_names: usize,
}

/// Returns `None` if the folder doesn't exist. The folder has to be loaded.
pub fn read_listing(
    project: &Entity<Project>,
    folder: &ProjectPath,
    cx: &mut App,
) -> Option<Listing> {
    let sort_order = ProjectPanelSettings::get_global(cx).sort_order;
    let (mut children, hidden_names) = {
        let worktree = project
            .read(cx)
            .worktree_for_id(folder.worktree_id, cx)?
            .read(cx);
        let folder_entry = worktree
            .entry_for_path(&folder.path)
            .filter(|entry| entry.is_dir())?;
        let mut hidden_names = 0;
        let children = worktree
            .child_entries(&folder.path)
            .filter(|entry| {
                let has_line_break = entry.path.as_unix_str().contains(['\n', '\r']);
                hidden_names += usize::from(has_line_break);
                !has_line_break
            })
            .map(|entry| {
                let is_symlink =
                    entry.canonical_path.is_some() && folder_entry.canonical_path.is_none();
                (entry.path.clone(), entry.is_dir(), is_symlink)
            })
            .collect::<Vec<_>>();
        (children, hidden_names)
    };
    children.sort_by(|(left, left_is_dir, _), (right, right_is_dir, _)| {
        compare_rel_paths_by(
            (left, !left_is_dir),
            (right, !right_is_dir),
            SortMode::DirectoriesFirst,
            sort_order.into(),
        )
    });

    let project_id = project.entity_id().as_u64();
    let mut lines = Vec::with_capacity(children.len());
    let entries = cx.update_global::<EntryRegistry, _>(|registry, _| {
        children
            .into_iter()
            .map(|(path, is_dir, is_symlink)| {
                let name = path.file_name().unwrap_or_default();
                let slash = if is_dir { "/" } else { "" };
                let location = ProjectPath {
                    worktree_id: folder.worktree_id,
                    path: path.clone(),
                };
                let id = registry.id_for(project_id, location, is_dir, is_symlink);
                lines.push(format!("{}{name}{slash}", id.marker()));
                id
            })
            .collect()
    });
    Some(Listing {
        text: lines.join("\n"),
        entries,
        hidden_names,
    })
}

fn is_unscanned(kind: EntryKind) -> bool {
    matches!(kind, EntryKind::UnloadedDir | EntryKind::PendingDir)
}

pub fn is_loaded(project: &Entity<Project>, folder: &ProjectPath, cx: &App) -> bool {
    let project = project.read(cx);
    folder.path.ancestors().all(|ancestor| {
        let path = ProjectPath {
            worktree_id: folder.worktree_id,
            path: ancestor.into_arc(),
        };
        project
            .entry_for_path(&path, cx)
            .is_some_and(|entry| entry.is_dir() && !is_unscanned(entry.kind))
    })
}

/// Scans the folder and the folders above it, if the worktree skipped them so far.
pub async fn ensure_loaded(
    project: &Entity<Project>,
    folder: &ProjectPath,
    cx: &mut AsyncApp,
) -> Result<()> {
    let mut paths = folder
        .path
        .ancestors()
        .map(|ancestor| ProjectPath {
            worktree_id: folder.worktree_id,
            path: ancestor.into_arc(),
        })
        .collect::<Vec<_>>();
    paths.reverse();
    for path in paths {
        let expansion = project.update(cx, |project, cx| {
            let entry = project
                .entry_for_path(&path, cx)
                .filter(|entry| entry.is_dir())
                .with_context(|| {
                    format!(
                        "the folder `{}` no longer exists",
                        path.path.display(project.path_style(cx))
                    )
                })?;
            let entry_id = entry.id;
            anyhow::Ok(if is_unscanned(entry.kind) {
                project.expand_entry(path.worktree_id, entry_id, cx)
            } else {
                None
            })
        })?;
        if let Some(expansion) = expansion {
            expansion.await?;
        }
    }
    Ok(())
}

/// The first folder that a folder editor can show.
pub fn first_folder_root(workspace: &Workspace, cx: &App) -> Option<ProjectPath> {
    workspace
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .find_map(|worktree| {
            let worktree = worktree.read(cx);
            worktree.root_entry()?.is_dir().then(|| ProjectPath {
                worktree_id: worktree.id(),
                path: RelPath::empty_arc(),
            })
        })
}
