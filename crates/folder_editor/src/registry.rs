use std::sync::Arc;

use collections::HashMap;
use project::ProjectPath;
use util::rel_path::RelPath;

const MARKER_DIGITS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntryId(u64);

impl EntryId {
    pub fn marker(self) -> String {
        format!("/{:0width$} ", self.0, width = MARKER_DIGITS)
    }
}

/// Returns the entry that a line starts with, and the length of its marker.
pub fn parse_marker(line: &str) -> Option<(EntryId, usize)> {
    let after_slash = line.strip_prefix('/')?;
    let digits = after_slash.bytes().take_while(u8::is_ascii_digit).count();
    if digits < MARKER_DIGITS || after_slash.as_bytes().get(digits) != Some(&b' ') {
        return None;
    }
    let id = after_slash.get(..digits)?.parse().ok()?;
    Some((EntryId(id), digits + 2))
}

pub struct RegisteredEntry {
    pub project: u64,
    /// `None` once the entry was trashed, or something else took its place.
    pub location: Option<ProjectPath>,
    pub is_dir: bool,
    pub is_symlink: bool,
}

/// Gives every file and folder that was listed an id that stays the same while the app runs.
#[derive(Default)]
pub struct EntryRegistry {
    entries: Vec<RegisteredEntry>,
    ids: HashMap<(u64, ProjectPath), EntryId>,
}

impl EntryRegistry {
    pub fn id_for(
        &mut self,
        project: u64,
        location: ProjectPath,
        is_dir: bool,
        is_symlink: bool,
    ) -> EntryId {
        let key = (project, location.clone());
        if let Some(id) = self.ids.get(&key).copied()
            && let Some(entry) = self.entry_mut(id)
            && entry.is_dir == is_dir
        {
            entry.is_symlink = is_symlink;
            return id;
        }
        self.entries.push(RegisteredEntry {
            project,
            location: Some(location),
            is_dir,
            is_symlink,
        });
        let id = EntryId(self.entries.len() as u64);
        self.ids.insert(key, id);
        id
    }

    pub fn get(&self, project: u64, id: EntryId) -> Option<&RegisteredEntry> {
        let index = usize::try_from(id.0.checked_sub(1)?).ok()?;
        self.entries
            .get(index)
            .filter(|entry| entry.project == project)
    }

    /// Follows a move of `from` and everything in it.
    pub fn moved(&mut self, project: u64, from: &ProjectPath, to: &ProjectPath) {
        self.retire(project, to);
        for (index, entry) in self.entries.iter_mut().enumerate() {
            if entry.project != project {
                continue;
            }
            let Some(location) = entry.location.as_mut() else {
                continue;
            };
            let Some(new_location) = relocated(location, from, to) else {
                continue;
            };
            self.ids.remove(&(project, location.clone()));
            self.ids
                .insert((project, new_location.clone()), EntryId(index as u64 + 1));
            *location = new_location;
        }
    }

    pub fn retire(&mut self, project: u64, path: &ProjectPath) {
        for entry in &mut self.entries {
            if entry.project == project
                && let Some(location) = &entry.location
                && is_at_or_below(location, path)
            {
                self.ids.remove(&(project, location.clone()));
                entry.location = None;
            }
        }
    }

    fn entry_mut(&mut self, id: EntryId) -> Option<&mut RegisteredEntry> {
        let index = usize::try_from(id.0.checked_sub(1)?).ok()?;
        self.entries.get_mut(index)
    }
}

pub fn is_at_or_below(location: &ProjectPath, ancestor: &ProjectPath) -> bool {
    location.worktree_id == ancestor.worktree_id && location.path.starts_with(&ancestor.path)
}

/// Where `location` ends up when `from` moves to `to`, if it is affected.
pub fn relocated(
    location: &ProjectPath,
    from: &ProjectPath,
    to: &ProjectPath,
) -> Option<ProjectPath> {
    if location.worktree_id != from.worktree_id {
        return None;
    }
    let below = location.path.strip_prefix(&from.path).ok()?;
    let path: Arc<RelPath> = if below.is_empty() {
        to.path.clone()
    } else {
        to.path.join(below).into_arc()
    };
    Some(ProjectPath {
        worktree_id: to.worktree_id,
        path,
    })
}
