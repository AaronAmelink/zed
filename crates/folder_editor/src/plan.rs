//! Turns the edited text of folders into the file operations that make the disk match it.

#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, sync::Arc};

use collections::{HashMap, HashSet};
use project::{ProjectPath, WorktreeId};
use util::{paths::PathStyle, rel_path::RelPath};

use crate::registry::{EntryId, EntryRegistry, parse_marker};

const TEMPORARY_PREFIX: &str = ".zed-moving-";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseSensitivity {
    Sensitive,
    Insensitive,
    /// Remote hosts don't report it. Names are compared exactly, and renames that only change
    /// case go through a temporary name, which works either way.
    Unknown,
}

pub trait ProjectTree {
    /// Whether something exists at the path, as the file system sees it, and if it is a folder.
    fn is_dir(&self, path: &ProjectPath) -> Option<bool>;
    fn case_sensitivity(&self, worktree: WorktreeId) -> CaseSensitivity;
    /// The path as shown to the user.
    fn describe(&self, path: &ProjectPath) -> String;
}

pub struct FolderText<'a> {
    pub folder: ProjectPath,
    /// The entries the folder listed when it was loaded.
    pub baseline: &'a [EntryId],
    pub text: &'a str,
}

/// A line of one of the folders, both counting from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineRef {
    pub folder: usize,
    pub row: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    CreateFolder {
        path: ProjectPath,
    },
    CreateFile {
        path: ProjectPath,
    },
    Copy {
        from: ProjectPath,
        to: ProjectPath,
        is_dir: bool,
    },
    Move {
        from: ProjectPath,
        to: ProjectPath,
        is_dir: bool,
    },
    Trash {
        path: ProjectPath,
        is_dir: bool,
        is_symlink: bool,
    },
}

impl Change {
    pub fn source(&self) -> Option<&ProjectPath> {
        match self {
            Change::CreateFolder { .. } | Change::CreateFile { .. } => None,
            Change::Copy { from, .. } | Change::Move { from, .. } => Some(from),
            Change::Trash { path, .. } => Some(path),
        }
    }

    pub fn target(&self) -> Option<&ProjectPath> {
        match self {
            Change::CreateFolder { path } | Change::CreateFile { path } => Some(path),
            Change::Copy { to, .. } | Change::Move { to, .. } => Some(to),
            Change::Trash { .. } => None,
        }
    }

    fn is_dir(&self) -> bool {
        match self {
            Change::CreateFolder { .. } => true,
            Change::CreateFile { .. } => false,
            Change::Copy { is_dir, .. }
            | Change::Move { is_dir, .. }
            | Change::Trash { is_dir, .. } => *is_dir,
        }
    }

    pub fn description(&self, describe: impl Fn(&ProjectPath) -> String) -> String {
        let name = |path: &ProjectPath, is_dir: bool| {
            let mut name = describe(path);
            if is_dir {
                name.push('/');
            }
            name
        };
        match self {
            Change::CreateFolder { path } => format!("Create folder {}", name(path, true)),
            Change::CreateFile { path } => format!("Create {}", name(path, false)),
            Change::Copy { from, to, is_dir } => {
                format!("Copy {} → {}", name(from, *is_dir), name(to, *is_dir))
            }
            Change::Move { from, to, is_dir } => {
                let same_folder =
                    from.worktree_id == to.worktree_id && from.path.parent() == to.path.parent();
                let verb = if same_folder { "Rename" } else { "Move" };
                format!("{verb} {} → {}", name(from, *is_dir), name(to, *is_dir))
            }
            Change::Trash {
                path,
                is_dir,
                is_symlink,
            } => {
                let suffix = match (is_dir, is_symlink) {
                    (true, true) => " (only the link)",
                    (true, false) => " and everything in it",
                    (false, _) => "",
                };
                format!("Move to trash {}{suffix}", name(path, *is_dir))
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub change: Change,
    /// The line that asked for this step, if a single one did.
    pub line: Option<LineRef>,
    /// The entry of `Plan::changes` that this step belongs to.
    pub change_index: usize,
    /// False for the first half of a move that goes through a temporary name.
    pub completes_change: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// What to do on disk, in an order in which nothing gets in the way of a later step.
    pub steps: Vec<Step>,
    /// What the user asked for, without temporary names.
    pub changes: Vec<Change>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub folder: String,
    /// Counts from 1.
    pub line: Option<u32>,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => write!(formatter, "{}, line {line}: {}", self.folder, self.message),
            None => write!(formatter, "{}: {}", self.folder, self.message),
        }
    }
}

pub fn build(
    folders: &[FolderText],
    registry: &EntryRegistry,
    project: u64,
    tree: &dyn ProjectTree,
    path_style: PathStyle,
) -> Result<Plan, Vec<Problem>> {
    let mut planner = Planner {
        folders,
        registry,
        project,
        tree,
        path_style,
        operations: Vec::new(),
        staying: Vec::new(),
        problems: Vec::new(),
    };
    planner.read_lines();
    planner.trash_missing_entries();
    planner.check_targets();
    if !planner.problems.is_empty() {
        return Err(planner.problems);
    }
    planner.order()
}

#[derive(Clone)]
struct Operation {
    change: Change,
    line: Option<LineRef>,
    /// The folder to name in a problem with this operation.
    folder: usize,
    /// The operation this one is a half of, when it was split to break a cycle.
    split_from: Option<usize>,
    is_first_half: bool,
}

struct Occurrence {
    line: LineRef,
    id: EntryId,
    source: ProjectPath,
    target: ProjectPath,
    is_dir: bool,
}

/// A path as compared by the file system it is on.
type Key = (WorktreeId, String);

struct Planner<'a> {
    folders: &'a [FolderText<'a>],
    registry: &'a EntryRegistry,
    project: u64,
    tree: &'a dyn ProjectTree,
    path_style: PathStyle,
    operations: Vec<Operation>,
    /// Entries that keep their path.
    staying: Vec<(ProjectPath, LineRef)>,
    problems: Vec<Problem>,
}

impl Planner<'_> {
    fn key(&self, path: &ProjectPath) -> Key {
        let text = path.path.as_unix_str();
        let text = match self.tree.case_sensitivity(path.worktree_id) {
            CaseSensitivity::Insensitive => text.to_lowercase(),
            CaseSensitivity::Sensitive | CaseSensitivity::Unknown => text.to_string(),
        };
        (path.worktree_id, text)
    }

    /// The keys of the folders that contain `path`, outermost first, without the worktree root.
    fn ancestors(&self, path: &ProjectPath) -> Vec<(ProjectPath, Key)> {
        let mut ancestors = path
            .path
            .ancestors()
            .skip(1)
            .filter(|ancestor| !ancestor.is_empty())
            .map(|ancestor| {
                let ancestor = ProjectPath {
                    worktree_id: path.worktree_id,
                    path: ancestor.into_arc(),
                };
                let key = self.key(&ancestor);
                (ancestor, key)
            })
            .collect::<Vec<_>>();
        ancestors.reverse();
        ancestors
    }

    fn folder_name(&self, folder: usize) -> String {
        match self.folders.get(folder) {
            Some(folder) => format!("{}/", self.tree.describe(&folder.folder)),
            None => String::new(),
        }
    }

    fn report(&mut self, folder: usize, line: Option<LineRef>, message: impl Into<String>) {
        let problem = Problem {
            folder: self.folder_name(folder),
            line: line.map(|line| line.row + 1),
            message: message.into(),
        };
        self.problems.push(problem);
    }

    fn report_line(&mut self, line: LineRef, message: impl Into<String>) {
        self.report(line.folder, Some(line), message);
    }

    fn read_lines(&mut self) {
        let mut occurrences = Vec::new();
        let mut created = Vec::new();
        for (folder, folder_text) in self.folders.iter().enumerate() {
            for (row, line) in folder_text.text.split('\n').enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let line_ref = LineRef {
                    folder,
                    row: row as u32,
                };
                let after_marker = parse_marker(line)
                    .and_then(|(_, length)| line.get(length..))
                    .unwrap_or(line);
                if self.has_entry_marker(after_marker) {
                    self.report_line(line_ref, "two entries are on one line. Undo the last edit.");
                    continue;
                }
                if line.starts_with('/') {
                    if let Some(occurrence) = self.read_entry(line_ref, line) {
                        occurrences.push(occurrence);
                    }
                } else if let Some(operation) = self.read_new_entry(line_ref, line) {
                    created.push(operation);
                }
            }
        }
        self.assign_entries(occurrences);
        self.operations.extend(created);
        self.operations
            .sort_by_key(|operation| operation.line.map(|line| (line.folder, line.row)));
    }

    fn has_entry_marker(&self, name: &str) -> bool {
        name.match_indices('/').any(|(start, _)| {
            name.get(start..)
                .and_then(parse_marker)
                .is_some_and(|(id, _)| self.registry.get(self.project, id).is_some())
        })
    }

    fn read_entry(&mut self, line: LineRef, text: &str) -> Option<Occurrence> {
        let registry = self.registry;
        let parsed = parse_marker(text).and_then(|(id, length)| {
            let entry = registry.get(self.project, id)?;
            Some((id, entry, text.get(length..)?))
        });
        let Some((id, entry, name)) = parsed else {
            self.report_line(
                line,
                "the hidden marker of this entry is damaged. Undo the last edit.",
            );
            return None;
        };
        let source = entry
            .location
            .clone()
            .filter(|source| self.tree.is_dir(source) == Some(entry.is_dir));
        let Some(source) = source else {
            self.report_line(line, "this entry no longer exists on disk");
            return None;
        };
        let is_dir = entry.is_dir;
        let target = self.target_of(line, &source, name, is_dir)?;
        Some(Occurrence {
            line,
            id,
            source,
            target,
            is_dir,
        })
    }

    fn target_of(
        &mut self,
        line: LineRef,
        source: &ProjectPath,
        name: &str,
        is_dir: bool,
    ) -> Option<ProjectPath> {
        let folder = self.folders.get(line.folder)?.folder.clone();
        let current_name = source.path.file_name()?;
        let is_unchanged =
            name == current_name || (is_dir && name.strip_suffix('/') == Some(current_name));
        if is_unchanged {
            let file_name = RelPath::from_unix_str(current_name).ok()?;
            return Some(ProjectPath {
                worktree_id: folder.worktree_id,
                path: folder.path.join(file_name).into_arc(),
            });
        }
        let name = name.trim();
        if name.is_empty() {
            self.report_line(line, "the entry has no name");
            return None;
        }
        let without_slash = name.strip_suffix('/');
        if without_slash.is_some() && !is_dir {
            self.report_line(
                line,
                format!("`{current_name}` is a file, remove the trailing `/`"),
            );
            return None;
        }
        self.resolve(line, &folder, without_slash.unwrap_or(name))
    }

    fn read_new_entry(&mut self, line: LineRef, text: &str) -> Option<Operation> {
        let folder = self.folders.get(line.folder)?.folder.clone();
        let name = text.trim();
        let without_slash = name.strip_suffix('/');
        let path = self.resolve(line, &folder, without_slash.unwrap_or(name))?;
        Some(Operation {
            change: if without_slash.is_some() {
                Change::CreateFolder { path }
            } else {
                Change::CreateFile { path }
            },
            line: Some(line),
            folder: line.folder,
            split_from: None,
            is_first_half: false,
        })
    }

    fn resolve(&mut self, line: LineRef, folder: &ProjectPath, name: &str) -> Option<ProjectPath> {
        match resolve_name(&folder.path, name, self.path_style) {
            Ok(path) => Some(ProjectPath {
                worktree_id: folder.worktree_id,
                path,
            }),
            Err(message) => {
                self.report_line(line, message);
                None
            }
        }
    }

    /// Decides for every listed entry whether it stays, moves or is copied.
    fn assign_entries(&mut self, occurrences: Vec<Occurrence>) {
        let listed = self
            .folders
            .iter()
            .flat_map(|folder| folder.baseline.iter().copied())
            .collect::<HashSet<_>>();
        let mut kept_in_place = HashMap::default();
        for (index, occurrence) in occurrences.iter().enumerate() {
            if listed.contains(&occurrence.id) && occurrence.source == occurrence.target {
                kept_in_place.entry(occurrence.id).or_insert(index);
            }
        }
        let mut moved = HashSet::default();
        for (index, occurrence) in occurrences.into_iter().enumerate() {
            let Occurrence {
                line,
                id,
                source,
                target,
                is_dir,
            } = occurrence;
            let change = match kept_in_place.get(&id) {
                Some(kept) if *kept == index => {
                    self.staying.push((target, line));
                    continue;
                }
                None if listed.contains(&id) && moved.insert(id) => Change::Move {
                    from: source,
                    to: target,
                    is_dir,
                },
                _ => Change::Copy {
                    from: source,
                    to: target,
                    is_dir,
                },
            };
            self.operations.push(Operation {
                change,
                line: Some(line),
                folder: line.folder,
                split_from: None,
                is_first_half: false,
            });
        }
    }

    fn trash_missing_entries(&mut self) {
        let mut present = self
            .folders
            .iter()
            .flat_map(|folder| folder.text.split('\n'))
            .filter_map(|line| parse_marker(line).map(|(id, _)| id))
            .collect::<HashSet<_>>();
        let mut trashed = Vec::new();
        for (folder, folder_text) in self.folders.iter().enumerate() {
            for id in folder_text.baseline {
                if !present.insert(*id) {
                    continue;
                }
                let Some(entry) = self.registry.get(self.project, *id) else {
                    continue;
                };
                let Some(path) = entry.location.clone() else {
                    continue;
                };
                match self.tree.is_dir(&path) {
                    None => {}
                    Some(is_dir) if is_dir == entry.is_dir => trashed.push(Operation {
                        change: Change::Trash {
                            path,
                            is_dir,
                            is_symlink: entry.is_symlink,
                        },
                        line: None,
                        folder,
                        split_from: None,
                        is_first_half: false,
                    }),
                    Some(_) => {
                        let message = format!(
                            "`{}` was replaced on disk, discard the changes",
                            self.tree.describe(&path)
                        );
                        self.report(folder, None, message);
                    }
                }
            }
        }
        trashed.append(&mut self.operations);
        self.operations = trashed;
    }

    /// Reports targets that can't be written, and adds the folders that have to be created first.
    fn check_targets(&mut self) {
        let mut vacated = HashSet::default();
        let mut trashed_folders = HashSet::default();
        let mut moved_folders = HashSet::default();
        let mut provided_folders = HashSet::default();
        for operation in &self.operations {
            let change = &operation.change;
            if let Change::Move { from, .. } | Change::Trash { path: from, .. } = change {
                vacated.insert(self.key(from));
                if change.is_dir() {
                    match change {
                        Change::Move { .. } => moved_folders.insert(self.key(from)),
                        _ => trashed_folders.insert(self.key(from)),
                    };
                }
            }
            if change.is_dir()
                && let Some(target) = change.target()
            {
                provided_folders.insert(self.key(target));
            }
        }

        // What is at each path afterwards, and the folder it was copied or moved from.
        let mut results: HashMap<Key, (bool, Option<ProjectPath>)> = HashMap::default();
        for (path, line) in std::mem::take(&mut self.staying) {
            let is_dir = self.tree.is_dir(&path) == Some(true);
            if results.insert(self.key(&path), (is_dir, None)).is_some() {
                self.report_duplicate(line.folder, Some(line), &path);
            }
        }
        for index in 0..self.operations.len() {
            let Some(operation) = self.operations.get(index).cloned() else {
                continue;
            };
            let Some(target) = operation.change.target() else {
                continue;
            };
            let key = self.key(target);
            let is_dir = operation.change.is_dir();
            let origin = operation.change.source().cloned();
            if results.insert(key.clone(), (is_dir, origin)).is_some() {
                self.report_duplicate(operation.folder, operation.line, target);
            } else if self.tree.is_dir(target).is_some() && !vacated.contains(&key) {
                let message = format!("`{}` already exists", self.tree.describe(target));
                self.report(operation.folder, operation.line, message);
            }
            if is_dir
                && let Some(source) = operation.change.source()
                && self
                    .ancestors(target)
                    .iter()
                    .any(|(_, ancestor)| *ancestor == self.key(source))
            {
                let message = format!(
                    "`{}` can't be moved or copied into itself",
                    self.tree.describe(source)
                );
                self.report(operation.folder, operation.line, message);
            }
        }

        let mut implicit = Vec::new();
        for index in 0..self.operations.len() {
            let Some(operation) = self.operations.get(index).cloned() else {
                continue;
            };
            let Some(target) = operation.change.target() else {
                continue;
            };
            let line_folder = self
                .folders
                .get(operation.folder)
                .map(|folder| folder.folder.clone());
            for (ancestor, key) in self.ancestors(target) {
                if trashed_folders.contains(&key) {
                    let message = format!(
                        "`{}` is being moved to trash, nothing can be put into it",
                        self.tree.describe(&ancestor)
                    );
                    self.report(operation.folder, operation.line, message);
                    break;
                }
                let is_line_inside = line_folder.as_ref().is_some_and(|folder| {
                    folder.worktree_id == ancestor.worktree_id
                        && folder.path.starts_with(&ancestor.path)
                });
                if !is_line_inside
                    && moved_folders.contains(&key)
                    && provided_folders.contains(&key)
                {
                    let message = format!(
                        "`{}` is being replaced, so it is unclear which folder is meant. \
                         Save that first.",
                        self.tree.describe(&ancestor)
                    );
                    self.report(operation.folder, operation.line, message);
                    break;
                }
                match self.tree.is_dir(&ancestor) {
                    Some(true) => continue,
                    Some(false) if !vacated.contains(&key) => {
                        let message = format!("`{}` is a file", self.tree.describe(&ancestor));
                        self.report(operation.folder, operation.line, message);
                        break;
                    }
                    _ => {}
                }
                match results.get(&key) {
                    None => {
                        results.insert(key, (true, None));
                        implicit.push((
                            index,
                            Operation {
                                change: Change::CreateFolder { path: ancestor },
                                line: None,
                                folder: operation.folder,
                                split_from: None,
                                is_first_half: false,
                            },
                        ));
                    }
                    Some((true, None)) => {}
                    Some((true, Some(origin))) => {
                        let message = format!(
                            "`{}` is the new name of `{}`, use the old name or save first",
                            self.tree.describe(&ancestor),
                            self.tree.describe(origin)
                        );
                        self.report(operation.folder, operation.line, message);
                        break;
                    }
                    Some((false, _)) => {
                        self.report_duplicate(operation.folder, operation.line, &ancestor);
                        break;
                    }
                }
            }
        }
        // Listed right before the first operation that needs each of them.
        let mut implicit = implicit.into_iter().peekable();
        for (index, operation) in std::mem::take(&mut self.operations).into_iter().enumerate() {
            while let Some((_, folder)) = implicit.next_if(|(before, _)| *before == index) {
                self.operations.push(folder);
            }
            self.operations.push(operation);
        }
    }

    fn report_duplicate(&mut self, folder: usize, line: Option<LineRef>, path: &ProjectPath) {
        let message = format!(
            "two results with the same path `{}`",
            self.tree.describe(path)
        );
        self.report(folder, line, message);
    }

    fn order(mut self) -> Result<Plan, Vec<Problem>> {
        let logical = self.operations.clone();
        let case_only = (0..self.operations.len())
            .filter(|index| {
                self.operations.get(*index).is_some_and(|operation| {
                    matches!(&operation.change, Change::Move { from, to, .. }
                        if from != to
                            && from.worktree_id == to.worktree_id
                            && from.path.as_unix_str().to_lowercase()
                                == to.path.as_unix_str().to_lowercase()
                            && self.tree.case_sensitivity(from.worktree_id)
                                != CaseSensitivity::Sensitive)
                })
            })
            .collect::<Vec<_>>();
        for index in case_only {
            self.split(index);
        }

        let order = loop {
            let predecessors = self.dependencies();
            match topological_order(&predecessors) {
                Ok(order) => break order,
                Err(cycle) => {
                    let splittable = cycle.iter().find(|edge| {
                        edge.vacates
                            && self.operations.get(edge.before).is_some_and(|operation| {
                                matches!(operation.change, Change::Move { .. })
                                    && operation.split_from.is_none()
                            })
                    });
                    match splittable {
                        Some(edge) => self.split(edge.before),
                        None => {
                            if let Some(operation) = cycle
                                .first()
                                .and_then(|edge| self.operations.get(edge.before))
                                .cloned()
                            {
                                self.report(
                                    operation.folder,
                                    operation.line,
                                    "these changes depend on each other and can't be applied \
                                     together",
                                );
                            }
                            return Err(self.problems);
                        }
                    }
                }
            }
        };

        let mut plan = Plan::default();
        let mut change_indices = HashMap::default();
        for index in &order {
            let Some(operation) = self.operations.get(*index) else {
                continue;
            };
            if operation.is_first_half {
                continue;
            }
            let original = operation.split_from.unwrap_or(*index);
            if let Some(logical) = logical.get(original) {
                change_indices.insert(original, plan.changes.len());
                plan.changes.push(logical.change.clone());
            }
        }
        for index in order {
            let Some(operation) = self.operations.get(index) else {
                continue;
            };
            let original = operation.split_from.unwrap_or(index);
            let Some(change_index) = change_indices.get(&original).copied() else {
                continue;
            };
            plan.steps.push(Step {
                change: operation.change.clone(),
                line: operation.line,
                change_index,
                completes_change: !operation.is_first_half,
            });
        }
        Ok(plan)
    }

    /// Turns a move into a move to a temporary name, followed by the move to its target.
    fn split(&mut self, index: usize) {
        let Some(mut second) = self.operations.get(index).cloned() else {
            return;
        };
        let Change::Move { from, to, is_dir } = second.change.clone() else {
            return;
        };
        let temporary = self.temporary_path(&from);
        second.change = Change::Move {
            from: temporary.clone(),
            to,
            is_dir,
        };
        second.split_from = Some(index);
        if let Some(first) = self.operations.get_mut(index) {
            first.change = Change::Move {
                from,
                to: temporary,
                is_dir,
            };
            first.line = None;
            first.split_from = Some(index);
            first.is_first_half = true;
            self.operations.push(second);
        }
    }

    fn temporary_path(&self, source: &ProjectPath) -> ProjectPath {
        let parent = source.path.parent().unwrap_or(RelPath::empty());
        let name = source.path.file_name().unwrap_or_default();
        let taken = self
            .operations
            .iter()
            .filter_map(|operation| operation.change.target())
            .map(|target| self.key(target))
            .collect::<HashSet<_>>();
        let mut number = 1;
        loop {
            let temporary_name = format!("{TEMPORARY_PREFIX}{number}-{name}");
            if let Ok(temporary_name) = RelPath::from_unix_str(&temporary_name) {
                let temporary = ProjectPath {
                    worktree_id: source.worktree_id,
                    path: parent.join(temporary_name).into_arc(),
                };
                if self.tree.is_dir(&temporary).is_none() && !taken.contains(&self.key(&temporary))
                {
                    return temporary;
                }
            }
            number += 1;
        }
    }

    /// For every operation, the operations that have to run before it.
    fn dependencies(&self) -> Vec<Vec<Dependency>> {
        let mut vacating = HashMap::default();
        let mut removing_folders = HashMap::default();
        let mut copied_folders: HashMap<Key, Vec<usize>> = HashMap::default();
        let mut new_folders = HashMap::default();
        for (index, operation) in self.operations.iter().enumerate() {
            match &operation.change {
                Change::Move { from, is_dir, .. }
                | Change::Trash {
                    path: from, is_dir, ..
                } => {
                    vacating.insert(self.key(from), index);
                    if *is_dir {
                        removing_folders.insert(self.key(from), index);
                    }
                }
                Change::Copy { from, is_dir, .. } => {
                    if *is_dir {
                        copied_folders
                            .entry(self.key(from))
                            .or_default()
                            .push(index);
                    }
                }
                Change::CreateFolder { path } => {
                    if self.tree.is_dir(path) != Some(true) {
                        new_folders.insert(self.key(path), index);
                    }
                }
                Change::CreateFile { .. } => {}
            }
        }

        let mut predecessors = vec![Vec::new(); self.operations.len()];
        let mut add = |before: usize, after: usize, vacates: bool| {
            if before != after
                && let Some(list) = predecessors.get_mut(after)
            {
                list.push(Dependency { before, vacates });
            }
        };
        for (index, operation) in self.operations.iter().enumerate() {
            if operation.split_from.is_some() && !operation.is_first_half {
                if let Some(first) = operation.split_from {
                    add(first, index, false);
                }
            }
            let change = &operation.change;
            if let Some(target) = change.target() {
                // A temporary name is only vacated by the second half of its own move.
                if !operation.is_first_half
                    && let Some(vacator) = vacating.get(&self.key(target))
                {
                    add(*vacator, index, true);
                }
                for (_, ancestor) in self.ancestors(target) {
                    if let Some(creator) = new_folders.get(&ancestor) {
                        add(*creator, index, false);
                    }
                }
            }
            if let Change::Copy { from, .. } = change
                && let Some(vacator) = vacating.get(&self.key(from))
            {
                add(index, *vacator, false);
            }
            for path in change.source().into_iter().chain(change.target()) {
                for (_, ancestor) in self.ancestors(path) {
                    if let Some(remover) = removing_folders.get(&ancestor) {
                        add(index, *remover, false);
                    }
                    for copy in copied_folders.get(&ancestor).into_iter().flatten() {
                        add(*copy, index, false);
                    }
                }
            }
        }
        predecessors
    }
}

#[derive(Clone, Copy)]
struct Dependency {
    before: usize,
    /// Whether `before` frees the path that the dependent operation writes.
    vacates: bool,
}

/// Returns the operations in an order that respects the dependencies, or the dependencies that
/// form a cycle.
fn topological_order(predecessors: &[Vec<Dependency>]) -> Result<Vec<usize>, Vec<Dependency>> {
    let mut successors = vec![Vec::new(); predecessors.len()];
    let mut waiting = predecessors.iter().map(Vec::len).collect::<Vec<_>>();
    for (after, dependencies) in predecessors.iter().enumerate() {
        for dependency in dependencies {
            if let Some(list) = successors.get_mut(dependency.before) {
                list.push(after);
            }
        }
    }
    let mut ready = waiting
        .iter()
        .enumerate()
        .filter(|(_, count)| **count == 0)
        .map(|(index, _)| index)
        .collect::<BTreeSet<_>>();
    let mut order = Vec::with_capacity(predecessors.len());
    while let Some(index) = ready.pop_first() {
        order.push(index);
        for successor in successors.get(index).into_iter().flatten() {
            if let Some(count) = waiting.get_mut(*successor) {
                *count -= 1;
                if *count == 0 {
                    ready.insert(*successor);
                }
            }
        }
    }
    let Some(start) = waiting.iter().position(|count| *count > 0) else {
        return Ok(order);
    };

    // Every operation that is still waiting has a predecessor that is waiting too, so walking
    // backwards has to come around.
    let mut walked = Vec::new();
    let mut visited = HashMap::default();
    let mut current = start;
    while !visited.contains_key(&current) {
        visited.insert(current, walked.len());
        let dependency = predecessors.get(current).and_then(|dependencies| {
            dependencies.iter().find(|dependency| {
                waiting
                    .get(dependency.before)
                    .is_some_and(|count| *count > 0)
            })
        });
        let Some(dependency) = dependency else {
            break;
        };
        walked.push(*dependency);
        current = dependency.before;
    }
    let cycle_start = visited.get(&current).copied().unwrap_or_default();
    Err(walked.split_off(cycle_start.min(walked.len())))
}

/// Resolves a typed name against the folder it was typed in.
fn resolve_name(
    folder: &RelPath,
    name: &str,
    path_style: PathStyle,
) -> Result<Arc<RelPath>, String> {
    if matches!(name.rsplit('/').next(), Some("." | "..")) {
        return Err(format!("`{name}` is not a name"));
    }
    let mut components = folder.components().collect::<Vec<_>>();
    for component in name.split('/') {
        match component {
            "" => return Err(format!("`{name}` has an empty folder name")),
            "." => {}
            ".." => {
                if components.pop().is_none() {
                    return Err(format!("`{name}` leaves the project"));
                }
            }
            component => {
                if let Some(reason) = invalid_name_reason(component, path_style) {
                    return Err(format!("`{component}` {reason}"));
                }
                components.push(component);
            }
        }
    }
    if components.is_empty() {
        return Err(format!("`{name}` is not a name"));
    }
    RelPath::from_unix_str(&components.join("/"))
        .map(RelPath::into_arc)
        .map_err(|error| error.to_string())
}

fn invalid_name_reason(component: &str, path_style: PathStyle) -> Option<&'static str> {
    if component.contains('\0') {
        return Some("contains a NUL character");
    }
    if path_style != PathStyle::Windows {
        return None;
    }
    if component.chars().any(|character| {
        character.is_control()
            || matches!(character, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\')
    }) {
        return Some("contains a character that Windows doesn't allow");
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return Some("ends with a dot or a space, which Windows doesn't allow");
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let is_device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|number| {
                let mut digits = number.chars();
                matches!(digits.next(), Some('0'..='9' | '¹' | '²' | '³'))
                    && digits.next().is_none()
            });
    is_device.then_some("is a reserved name on Windows")
}
