use std::{
    collections::{HashMap, hash_map::Entry},
    path::Path,
};

use anyhow::Result;
use db::kvp::KeyValueStore;
use gpui::{App, AppContext as _, Context, Entity, Global, Task};
use project::Project;
use util::{ResultExt as _, paths::PathStyle};

const NAMESPACE: &str = "file_slots";
pub(crate) const SLOT_COUNT: usize = 9;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ProjectKey {
    host: String,
    root: String,
}

impl ProjectKey {
    pub(crate) fn of(project: &Project, cx: &App) -> Option<Self> {
        let worktree = project.visible_worktrees(cx).next()?;
        Some(Self {
            host: project
                .remote_connection_options(cx)
                .map(|options| options.host_key())
                .unwrap_or_default(),
            root: worktree.read(cx).abs_path().to_string_lossy().into_owned(),
        })
    }

    fn encode(&self) -> Result<String> {
        Ok(serde_json::to_string(&(&self.host, &self.root))?)
    }
}

pub(crate) enum Pin {
    Added {
        number: usize,
        saved: Task<Result<()>>,
    },
    AlreadyPinned {
        number: usize,
    },
    Full,
}

pub(crate) struct GlobalFileSlots(Entity<FileSlots>);

impl Global for GlobalFileSlots {}

/// The pinned files of every project that has been used, shared by all windows.
#[derive(Default)]
pub(crate) struct FileSlots {
    lists: HashMap<ProjectKey, Vec<String>>,
}

impl FileSlots {
    pub(crate) fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<GlobalFileSlots>() {
            return global.0.clone();
        }
        let slots = cx.new(|_| Self::default());
        cx.set_global(GlobalFileSlots(slots.clone()));
        slots
    }

    /// Reads the project's list from the database, unless it has been read before.
    pub(crate) fn load(&mut self, key: &ProjectKey, cx: &App) -> Result<()> {
        if let Entry::Vacant(entry) = self.lists.entry(key.clone()) {
            let stored = KeyValueStore::global(cx)
                .scoped(NAMESPACE)
                .read(&key.encode()?)?;
            let mut paths: Vec<String> = stored
                .and_then(|value| serde_json::from_str(&value).log_err())
                .unwrap_or_default();
            paths.truncate(SLOT_COUNT);
            entry.insert(paths);
        }
        Ok(())
    }

    pub(crate) fn paths(&self, key: &ProjectKey) -> &[String] {
        self.lists.get(key).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn pin(&mut self, key: &ProjectKey, path: String, cx: &mut Context<Self>) -> Pin {
        let paths = self.lists.entry(key.clone()).or_default();
        if let Some(index) = paths.iter().position(|pinned| *pinned == path) {
            return Pin::AlreadyPinned { number: index + 1 };
        }
        if paths.len() >= SLOT_COUNT {
            return Pin::Full;
        }
        paths.push(path);
        Pin::Added {
            number: paths.len(),
            saved: self.save(key, cx),
        }
    }

    pub(crate) fn remove(
        &mut self,
        key: &ProjectKey,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        match self.lists.get_mut(key) {
            Some(paths) if index < paths.len() => {
                paths.remove(index);
                self.save(key, cx)
            }
            _ => Task::ready(Ok(())),
        }
    }

    pub(crate) fn swap(
        &mut self,
        key: &ProjectKey,
        first: usize,
        second: usize,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        match self.lists.get_mut(key) {
            Some(paths) if first < paths.len() && second < paths.len() => {
                paths.swap(first, second);
                self.save(key, cx)
            }
            _ => Task::ready(Ok(())),
        }
    }

    /// Keeps slots on files that were renamed or moved. `current` is the key of the project that
    /// did the renaming, whose root may be the thing that was renamed.
    pub(crate) fn follow_rename(
        &mut self,
        current: &ProjectKey,
        old: &Path,
        new: &Path,
        path_style: PathStyle,
        cx: &mut Context<Self>,
    ) -> Result<Task<Result<()>>> {
        // The worktree may or may not have taken on its new path by now.
        let old_root = path_after_rename(&current.root, new, old, path_style)
            .unwrap_or_else(|| current.root.clone());
        let new_root =
            path_after_rename(&old_root, old, new, path_style).unwrap_or_else(|| old_root.clone());
        let old_key = ProjectKey {
            host: current.host.clone(),
            root: old_root,
        };
        let new_key = ProjectKey {
            host: current.host.clone(),
            root: new_root,
        };
        self.load(&old_key, cx)?;

        let mut changed = false;
        let paths: Vec<String> = self
            .paths(&old_key)
            .iter()
            .map(|path| match path_after_rename(path, old, new, path_style) {
                Some(renamed) => {
                    changed = true;
                    renamed
                }
                None => path.clone(),
            })
            .collect();
        let moved = old_key != new_key;
        if paths.is_empty() || (!changed && !moved) {
            return Ok(Task::ready(Ok(())));
        }

        self.lists.insert(new_key.clone(), paths);
        let saved = self.save(&new_key, cx);
        if !moved {
            return Ok(saved);
        }
        self.lists.remove(&old_key);
        let store = KeyValueStore::global(cx);
        let old_key = old_key.encode()?;
        Ok(cx.spawn(async move |_, _| {
            saved.await?;
            store.scoped(NAMESPACE).delete(old_key).await
        }))
    }

    fn save(&self, key: &ProjectKey, cx: &mut Context<Self>) -> Task<Result<()>> {
        cx.notify();
        let store = KeyValueStore::global(cx);
        let encoded = key
            .encode()
            .and_then(|encoded_key| Ok((encoded_key, serde_json::to_string(self.paths(key))?)));
        cx.spawn(async move |_, _| {
            let (key, value) = encoded?;
            store.scoped(NAMESPACE).write(key, value).await
        })
    }
}

/// The new location of `path` if it is `old` or inside it.
pub(crate) fn path_after_rename(
    path: &str,
    old: &Path,
    new: &Path,
    path_style: PathStyle,
) -> Option<String> {
    let below = path_style.strip_prefix(path, old).ok()?;
    let renamed = if below.as_os_str().is_empty() {
        new.to_path_buf()
    } else {
        path_style.join(new, below)
    };
    Some(renamed.to_string_lossy().into_owned())
}
