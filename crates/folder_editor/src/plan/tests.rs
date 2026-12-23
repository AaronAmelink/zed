use std::collections::{BTreeMap, BTreeSet};

use rand::{Rng as _, SeedableRng as _, rngs::StdRng, seq::IndexedRandom as _};
use util::rel_path::rel_path;

use super::*;

const PROJECT: u64 = 1;

fn location(path: &str) -> ProjectPath {
    ProjectPath {
        worktree_id: WorktreeId::from_usize(1),
        path: rel_path(path).into(),
    }
}

fn joined(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_string()
    } else {
        format!("{folder}/{name}")
    }
}

fn is_inside(path: &str, folder: &str) -> bool {
    folder.is_empty()
        || path
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Files have content, folders don't.
#[derive(Clone)]
struct Disk {
    entries: BTreeMap<String, Option<String>>,
    case_sensitivity: CaseSensitivity,
}

impl Disk {
    /// Paths ending in "/" are folders, everything else is a file with its path as content.
    fn new(paths: &[&str]) -> Self {
        let mut entries = BTreeMap::from([(String::new(), None)]);
        for path in paths {
            match path.strip_suffix('/') {
                Some(folder) => entries.insert(folder.to_string(), None),
                None => entries.insert(path.to_string(), Some(path.to_string())),
            };
        }
        Self {
            entries,
            case_sensitivity: CaseSensitivity::Sensitive,
        }
    }

    fn find(&self, path: &str) -> Option<&str> {
        let folds = self.case_sensitivity == CaseSensitivity::Insensitive;
        self.entries
            .keys()
            .find(|existing| {
                *existing == path || folds && existing.to_lowercase() == path.to_lowercase()
            })
            .map(String::as_str)
    }

    fn subtree(&self, path: &str) -> Vec<(String, Option<String>)> {
        self.entries
            .iter()
            .filter(|(existing, _)| *existing == path || is_inside(existing, path))
            .map(|(existing, content)| (existing[path.len()..].to_string(), content.clone()))
            .collect()
    }

    fn take(&mut self, path: &str) -> Vec<(String, Option<String>)> {
        let found = self
            .find(path)
            .unwrap_or_else(|| panic!("`{path}` doesn't exist"))
            .to_string();
        let subtree = self.subtree(&found);
        for (suffix, _) in &subtree {
            self.entries.remove(&format!("{found}{suffix}"));
        }
        subtree
    }

    fn put(&mut self, path: &str, subtree: Vec<(String, Option<String>)>) {
        assert_eq!(self.find(path), None, "`{path}` would be overwritten");
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        let parent = self
            .find(parent)
            .unwrap_or_else(|| panic!("`{path}` has no parent folder"))
            .to_string();
        assert_eq!(
            self.entries[&parent], None,
            "the parent of `{path}` is a file"
        );
        for (suffix, content) in subtree {
            self.entries.insert(format!("{path}{suffix}"), content);
        }
    }

    /// Applies the steps like the file system would, and returns what was trashed.
    fn apply(&mut self, plan: &Plan) -> Vec<(String, Option<String>)> {
        let mut trash = Vec::new();
        for step in &plan.steps {
            let text = |path: &ProjectPath| path.path.as_unix_str().to_string();
            match &step.change {
                Change::CreateFolder { path } => self.put(&text(path), vec![(String::new(), None)]),
                Change::CreateFile { path } => {
                    self.put(&text(path), vec![(String::new(), Some(String::new()))])
                }
                Change::Copy { from, to, .. } => {
                    let found = self.find(&text(from)).expect("a source").to_string();
                    let subtree = self.subtree(&found);
                    self.put(&text(to), subtree);
                }
                Change::Move { from, to, .. } => {
                    let subtree = self.take(&text(from));
                    self.put(&text(to), subtree);
                }
                Change::Trash { path, .. } => trash.extend(self.take(&text(path))),
            }
        }
        trash
    }

    fn contents(&self) -> Vec<(&str, Option<&str>)> {
        self.entries
            .iter()
            .skip(1)
            .map(|(path, content)| (path.as_str(), content.as_deref()))
            .collect()
    }

    fn paths(&self) -> Vec<String> {
        self.entries
            .iter()
            .skip(1)
            .map(|(path, content)| match content {
                Some(_) => path.clone(),
                None => format!("{path}/"),
            })
            .collect()
    }
}

impl ProjectTree for Disk {
    fn is_dir(&self, path: &ProjectPath) -> Option<bool> {
        let found = self.find(path.path.as_unix_str())?;
        Some(self.entries[found].is_none())
    }

    fn case_sensitivity(&self, _: WorktreeId) -> CaseSensitivity {
        self.case_sensitivity
    }

    fn describe(&self, path: &ProjectPath) -> String {
        match path.path.as_unix_str() {
            "" => "root".to_string(),
            path => path.to_string(),
        }
    }
}

struct Folder {
    path: String,
    baseline: Vec<EntryId>,
    text: String,
}

struct Session {
    disk: Disk,
    registry: EntryRegistry,
    folders: Vec<Folder>,
    path_style: PathStyle,
}

impl Session {
    fn new(paths: &[&str]) -> Self {
        Self {
            disk: Disk::new(paths),
            registry: EntryRegistry::default(),
            folders: Vec::new(),
            path_style: PathStyle::Unix,
        }
    }

    fn id(&mut self, path: &str) -> EntryId {
        let is_dir = self.disk.entries[path].is_none();
        self.registry.id_for(PROJECT, location(path), is_dir, false)
    }

    fn marker(&mut self, path: &str) -> String {
        self.id(path).marker()
    }

    /// Sets the text of a folder. A line is the entry it was listed for and its new name, or an
    /// empty string and a typed line.
    fn edit(&mut self, folder: &str, lines: &[(&str, &str)]) {
        let text = lines
            .iter()
            .map(|(entry, name)| {
                if entry.is_empty() {
                    name.to_string()
                } else {
                    format!("{}{name}", self.marker(entry))
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.edit_text(folder, &text);
    }

    fn edit_text(&mut self, folder: &str, text: &str) {
        let children = self
            .disk
            .entries
            .keys()
            .filter(|path| {
                !path.is_empty() && path.rsplit_once('/').map_or("", |(parent, _)| parent) == folder
            })
            .cloned()
            .collect::<Vec<_>>();
        let baseline = children.iter().map(|child| self.id(child)).collect();
        self.folders.retain(|existing| existing.path != folder);
        self.folders.push(Folder {
            path: folder.to_string(),
            baseline,
            text: text.to_string(),
        });
    }

    fn plan(&self) -> Result<Plan, Vec<Problem>> {
        let folders = self
            .folders
            .iter()
            .map(|folder| FolderText {
                folder: location(&folder.path),
                baseline: &folder.baseline,
                text: &folder.text,
            })
            .collect::<Vec<_>>();
        build(
            &folders,
            &self.registry,
            PROJECT,
            &self.disk,
            self.path_style,
        )
    }

    fn changes(&self) -> Vec<String> {
        let plan = self.plan().expect("a plan");
        plan.changes
            .iter()
            .map(|change| change.description(|path| self.disk.describe(path)))
            .collect()
    }

    fn problems(&self) -> Vec<String> {
        self.plan()
            .expect_err("problems")
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    fn assert_problem(&self, expected: &str) {
        let problems = self.problems();
        assert!(
            problems.iter().any(|problem| problem.contains(expected)),
            "no problem contains {expected:?}: {problems:?}"
        );
    }

    /// The disk after applying the plan.
    fn applied(&self) -> Disk {
        let mut disk = self.disk.clone();
        disk.apply(&self.plan().expect("a plan"));
        disk
    }
}

#[test]
fn test_unchanged_and_blank_lines() {
    let mut session = Session::new(&["sub/", "a.rs", " spaced name "]);
    session.edit(
        "",
        &[
            ("sub", "sub"),
            ("", ""),
            ("a.rs", "a.rs"),
            ("", "   "),
            (" spaced name ", " spaced name "),
        ],
    );
    assert_eq!(session.plan(), Ok(Plan::default()));
    session.edit(
        "",
        &[
            ("sub", "sub/"),
            ("a.rs", "  a.rs  "),
            (" spaced name ", " spaced name "),
        ],
    );
    assert_eq!(session.plan(), Ok(Plan::default()));
}

#[test]
fn test_rename_move_and_trash() {
    let mut session = Session::new(&["sub/", "sub/b.rs", "old/", "old/x.rs", "a.rs", "c.rs"]);
    session.edit("", &[("sub", "sub/"), ("a.rs", "new/deeper/a.rs")]);
    session.edit("sub", &[("sub/b.rs", "../b.rs")]);
    assert_eq!(
        session.changes(),
        [
            "Move to trash c.rs",
            "Move to trash old/ and everything in it",
            "Create folder new/",
            "Create folder new/deeper/",
            "Move a.rs → new/deeper/a.rs",
            "Move sub/b.rs → b.rs",
        ]
    );
    assert_eq!(
        session.applied().paths(),
        ["b.rs", "new/", "new/deeper/", "new/deeper/a.rs", "sub/"]
    );
}

#[test]
fn test_new_entries() {
    let mut session = Session::new(&["sub/", "a.rs"]);
    session.edit(
        "",
        &[
            ("sub", "sub/"),
            ("a.rs", "a.rs"),
            ("", "  new file.rs  "),
            ("", "folder/"),
            ("", "a/b/c.rs"),
            ("", "a/b/d/"),
            ("", "sub/inner.rs"),
            ("", "./dotted.rs"),
        ],
    );
    assert_eq!(
        session.applied().paths(),
        [
            "a/",
            "a.rs",
            "a/b/",
            "a/b/c.rs",
            "a/b/d/",
            "dotted.rs",
            "folder/",
            "new file.rs",
            "sub/",
            "sub/inner.rs",
        ]
    );
    assert!(
        session
            .changes()
            .contains(&"Create folder a/b/".to_string())
    );
}

#[test]
fn test_invalid_names() {
    for (name, problem) in [
        ("", "has no name"),
        ("   ", "has no name"),
        (".", "is not a name"),
        ("..", "is not a name"),
        ("x/..", "is not a name"),
        ("../x", "leaves the project"),
        ("x//y", "empty folder name"),
        ("/x", "empty folder name"),
        ("x\0", "NUL"),
        ("b.rs/", "is a file, remove the trailing `/`"),
    ] {
        let mut session = Session::new(&["a.rs"]);
        session.edit("", &[("a.rs", name)]);
        session.assert_problem(problem);
        session.assert_problem("root/, line 1: ");
    }
}

#[test]
fn test_damaged_markers() {
    let mut session = Session::new(&["a.rs", "b.rs"]);
    let marker = session.marker("a.rs");
    for text in [
        format!("{}a.rs", marker.trim_end()),
        "/01 a.rs".to_string(),
        "/9999 a.rs".to_string(),
        "/etc".to_string(),
        "/".to_string(),
    ] {
        session.edit_text("", &format!("\n{text}"));
        session.assert_problem(
            "root/, line 2: the hidden marker of this entry is damaged. Undo the last edit.",
        );
    }

    let other_project = session
        .registry
        .id_for(PROJECT + 1, location("a.rs"), false, false);
    session.edit_text("", &format!("{}a.rs", other_project.marker()));
    session.assert_problem("damaged");
}

#[test]
fn test_copies() {
    let mut session = Session::new(&["sub/", "sub/b.rs", "a.rs"]);
    session.edit(
        "",
        &[("sub", "sub/"), ("a.rs", "copy.rs"), ("a.rs", "a.rs")],
    );
    assert_eq!(session.changes(), ["Copy a.rs → copy.rs"]);

    session.edit("", &[("sub", "sub/"), ("a.rs", "x.rs"), ("a.rs", "y.rs")]);
    assert_eq!(
        session.changes(),
        ["Copy a.rs → y.rs", "Rename a.rs → x.rs"]
    );
    assert_eq!(
        session.applied().paths(),
        ["sub/", "sub/b.rs", "x.rs", "y.rs"]
    );

    // An entry that was listed in another tab is left alone and copied.
    session.edit(
        "",
        &[("sub", "sub/"), ("a.rs", "a.rs"), ("sub/b.rs", "b.rs")],
    );
    assert_eq!(session.changes(), ["Copy sub/b.rs → b.rs"]);

    session.edit("", &[("sub", "sub/"), ("a.rs", "a.rs"), ("a.rs", "a.rs")]);
    session.assert_problem("root/, line 3: two results with the same path `a.rs`");

    session.edit("", &[("sub", "sub/"), ("a.rs", "a.rs"), ("sub", "other")]);
    assert_eq!(session.changes(), ["Copy sub/ → other/"]);
}

#[test]
fn test_duplicate_and_existing_targets() {
    let mut session = Session::new(&["a.rs", "b.rs", "sub/", "sub/c.rs"]);
    session.edit(
        "",
        &[
            ("a.rs", "a.rs"),
            ("b.rs", "b.rs"),
            ("sub", "sub"),
            ("", "a.rs"),
        ],
    );
    session.assert_problem("two results with the same path `a.rs`");

    session.edit("", &[("a.rs", "b.rs"), ("b.rs", "b.rs"), ("sub", "sub")]);
    session.assert_problem("two results with the same path `b.rs`");

    // `sub` isn't part of this text's edits, so its content is in the way.
    session.edit(
        "",
        &[("a.rs", "sub/c.rs"), ("b.rs", "b.rs"), ("sub", "sub")],
    );
    session.assert_problem("`sub/c.rs` already exists");

    session.edit(
        "",
        &[
            ("a.rs", "a.rs"),
            ("b.rs", "b.rs"),
            ("sub", "sub"),
            ("", "sub/"),
        ],
    );
    session.assert_problem("two results with the same path `sub`");

    // A file can move into a folder that takes its place.
    session.edit("", &[("a.rs", "a.rs"), ("b.rs", "b.rs/x"), ("sub", "sub")]);
    assert_eq!(
        session.applied().paths(),
        ["a.rs", "b.rs/", "b.rs/x", "sub/", "sub/c.rs"]
    );

    session.edit(
        "",
        &[
            ("a.rs", "a.rs"),
            ("b.rs", "b.rs"),
            ("sub", "sub"),
            ("", "a.rs/x"),
        ],
    );
    session.assert_problem("`a.rs` is a file");

    // Trashing what is in the way makes room.
    session.edit("", &[("a.rs", "b.rs"), ("sub", "sub")]);
    assert_eq!(
        session.changes(),
        ["Move to trash b.rs", "Rename a.rs → b.rs"]
    );
    session.applied();

    session.edit("", &[("a.rs", "a.rs"), ("sub", "sub"), ("", "b.rs/new.rs")]);
    assert_eq!(
        session.changes(),
        [
            "Move to trash b.rs",
            "Create folder b.rs/",
            "Create b.rs/new.rs"
        ]
    );
    session.applied();
}

#[test]
fn test_case_insensitive_targets() {
    let mut session = Session::new(&["a.rs", "B.rs"]);
    session.disk.case_sensitivity = CaseSensitivity::Insensitive;
    session.edit("", &[("a.rs", "b.rs"), ("B.rs", "B.rs")]);
    session.assert_problem("two results with the same path `b.rs`");

    session.edit(
        "",
        &[("a.rs", "a.rs"), ("B.rs", "B.rs"), ("", "New"), ("", "new")],
    );
    session.assert_problem("two results with the same path `new`");

    session.edit(
        "",
        &[
            ("a.rs", "a.rs"),
            ("B.rs", "B.rs"),
            ("", "Dir/x"),
            ("", "dir/y"),
        ],
    );
    assert_eq!(
        session.changes(),
        ["Create folder Dir/", "Create Dir/x", "Create dir/y"]
    );

    session.disk.case_sensitivity = CaseSensitivity::Sensitive;
    session.edit("", &[("a.rs", "b.rs"), ("B.rs", "B.rs")]);
    assert_eq!(session.changes(), ["Rename a.rs → b.rs"]);
}

#[test]
fn test_case_only_rename() {
    for (case_sensitivity, steps) in [
        (CaseSensitivity::Sensitive, 1),
        (CaseSensitivity::Insensitive, 2),
        (CaseSensitivity::Unknown, 2),
    ] {
        let mut session = Session::new(&["readme.md", "dir/", "dir/x"]);
        session.disk.case_sensitivity = case_sensitivity;
        session.edit("", &[("readme.md", "README.md"), ("dir", "Dir/")]);
        assert_eq!(
            session.changes(),
            ["Rename readme.md → README.md", "Rename dir/ → Dir/"]
        );
        assert_eq!(session.plan().unwrap().steps.len(), steps * 2);
        assert_eq!(session.applied().paths(), ["Dir/", "Dir/x", "README.md"]);
    }
}

#[test]
fn test_swaps_chains_and_cycles() {
    let mut session = Session::new(&["a", "b", "c"]);
    session.edit("", &[("a", "b"), ("b", "a"), ("c", "c")]);
    assert_eq!(session.changes().len(), 2);
    assert_eq!(session.plan().unwrap().steps.len(), 3);
    assert_eq!(
        session.applied().contents(),
        [("a", Some("b")), ("b", Some("a")), ("c", Some("c"))]
    );

    session.edit("", &[("a", "b"), ("b", "c"), ("c", "d")]);
    assert_eq!(session.plan().unwrap().steps.len(), 3);
    assert_eq!(
        session.applied().contents(),
        [("b", Some("a")), ("c", Some("b")), ("d", Some("c"))]
    );

    session.edit("", &[("a", "b"), ("b", "c"), ("c", "a")]);
    assert_eq!(session.plan().unwrap().steps.len(), 4);
    assert_eq!(
        session.applied().contents(),
        [("a", Some("c")), ("b", Some("a")), ("c", Some("b"))]
    );

    // The copy has to read `a` before it is renamed, and lands where `b` was.
    session.edit("", &[("a", "b"), ("b", "d"), ("a", "a"), ("c", "c")]);
    assert_eq!(
        session.applied().contents(),
        [
            ("a", Some("a")),
            ("b", Some("a")),
            ("c", Some("c")),
            ("d", Some("b"))
        ]
    );

    session.edit("", &[("a", "b"), ("b", "c"), ("b", "a"), ("c", "d")]);
    assert_eq!(
        session.applied().contents(),
        [
            ("a", Some("b")),
            ("b", Some("a")),
            ("c", Some("b")),
            ("d", Some("c"))
        ]
    );
}

#[test]
fn test_temporary_names_are_unused() {
    let mut session = Session::new(&["a", "b", ".zed-moving-1-a", ".zed-moving-1-b"]);
    session.edit(
        "",
        &[
            ("a", "b"),
            ("b", "a"),
            (".zed-moving-1-a", ".zed-moving-1-a"),
            (".zed-moving-1-b", ".zed-moving-1-b"),
        ],
    );
    assert_eq!(
        session.applied().contents(),
        [
            (".zed-moving-1-a", Some(".zed-moving-1-a")),
            (".zed-moving-1-b", Some(".zed-moving-1-b")),
            ("a", Some("b")),
            ("b", Some("a")),
        ]
    );
}

#[test]
fn test_swapping_folders_with_changes_inside() {
    let mut session = Session::new(&["a/", "a/one", "b/", "b/two"]);
    session.edit("", &[("a", "b/"), ("b", "a/")]);
    session.edit("a", &[("a/one", "uno"), ("", "new")]);
    session.edit("b", &[("b/two", "dos")]);
    assert_eq!(
        session.applied().paths(),
        ["a/", "a/dos", "b/", "b/new", "b/uno"]
    );

    session.folders.clear();
    session.edit("", &[("a", "b/"), ("b", "a/"), ("", "a/from-root")]);
    session.assert_problem("`a` is being replaced");
}

#[test]
fn test_paths_into_renamed_folders() {
    let mut session = Session::new(&["sub/", "other"]);
    session.edit("", &[("sub", "lib/"), ("other", "sub/other")]);
    assert_eq!(session.applied().paths(), ["lib/", "lib/other"]);

    session.edit("", &[("sub", "lib/"), ("other", "other"), ("", "lib/new")]);
    session.assert_problem("`lib` is the new name of `sub`");
}

#[test]
fn test_folder_moved_into_itself() {
    let mut session = Session::new(&["a/", "a/inner/", "b/"]);
    session.edit("", &[("a", "a/inner/a"), ("b", "b")]);
    session.assert_problem("`a` can't be moved or copied into itself");
    session.edit("", &[("a", "a"), ("b", "b"), ("a", "a/copy")]);
    session.assert_problem("`a` can't be moved or copied into itself");

    session.edit("", &[("a", "b/a"), ("b", "a/b")]);
    session.assert_problem("depend on each other");
}

#[test]
fn test_trashed_folders() {
    let mut session = Session::new(&["old/", "old/keep", "old/drop", "a"]);
    session.edit("", &[("a", "a"), ("old/keep", "keep")]);
    session.edit("old", &[("old/drop", "drop")]);
    assert_eq!(
        session.changes(),
        [
            "Move old/keep → keep",
            "Move to trash old/ and everything in it"
        ]
    );
    assert_eq!(session.applied().paths(), ["a", "keep"]);

    session.folders.clear();
    for name in ["old/a", "old/deeper/a"] {
        session.edit("", &[("a", name)]);
        session.assert_problem("`old` is being moved to trash, nothing can be put into it");
    }
    session.edit("", &[("a", "a"), ("", "old/new")]);
    session.assert_problem("`old` is being moved to trash");
    session.edit("", &[("a", "a"), ("", "old/"), ("", "old/new")]);
    session.assert_problem("`old` is being moved to trash");

    // A new folder can take the place of a trashed one.
    session.edit("", &[("a", "a"), ("", "old/")]);
    assert_eq!(session.applied().paths(), ["a", "old/"]);
}

#[test]
fn test_copy_and_trash_of_the_source() {
    let mut session = Session::new(&["sub/", "sub/a"]);
    session.edit("", &[("sub", "sub"), ("sub/a", "copy")]);
    session.edit("sub", &[]);
    // `sub/a` is listed in `sub`, so this is a move.
    assert_eq!(session.changes(), ["Move sub/a → copy"]);

    session.folders.clear();
    session.edit("", &[("sub/a", "copy")]);
    assert_eq!(
        session.changes(),
        [
            "Copy sub/a → copy",
            "Move to trash sub/ and everything in it"
        ]
    );
    assert_eq!(session.applied().contents(), [("copy", Some("sub/a"))]);
}

#[test]
fn test_missing_entries() {
    let mut session = Session::new(&["a", "b"]);
    session.edit("", &[("a", "a"), ("b", "c")]);
    session.disk.entries.remove("a");
    session.assert_problem("root/, line 1: this entry no longer exists on disk");

    // Deleting the line of something that is gone anyway does nothing.
    session.folders[0].text = format!(
        "{}c",
        session
            .registry
            .id_for(PROJECT, location("b"), false, false)
            .marker()
    );
    assert_eq!(session.changes(), ["Rename b → c"]);
}

#[test]
fn test_unicode_and_spaces() {
    let mut session = Session::new(&["héllo wörld", "日本/"]);
    session.edit(
        "",
        &[("héllo wörld", "héllo wörld"), ("日本", "日本/ärger 😀")],
    );
    session.assert_problem("can't be moved or copied into itself");
    session.edit("", &[("héllo wörld", "ärger 😀"), ("日本", " 本 日 ")]);
    assert_eq!(session.applied().paths(), ["ärger 😀", "本 日/"]);
}

#[test]
fn test_windows_names() {
    for name in [
        "a<b", "a>b", "a:b", "a\"b", "a|b", "a?b", "a*b", "a\\b", "a\tb", "name.", "dir /x", "CON",
        "nul.txt", "Com1", "LPT9.log", "aux/x",
    ] {
        let mut session = Session::new(&["file"]);
        session.path_style = PathStyle::Windows;
        session.edit("", &[("file", "file"), ("", name)]);
        assert!(session.plan().is_err(), "{name:?} was accepted");
        session.edit("", &[("file", name)]);
        assert!(
            session.plan().is_err(),
            "{name:?} was accepted as a new name"
        );
    }
    for name in ["console", "COM", "com10", "a.nul", ".hidden"] {
        let mut session = Session::new(&[]);
        session.path_style = PathStyle::Windows;
        session.edit("", &[("", name)]);
        assert!(session.plan().is_ok(), "{name:?} was rejected");
    }
    let mut session = Session::new(&[]);
    session.edit("", &[("", "a\\b:c?")]);
    assert_eq!(session.applied().paths(), ["a\\b:c?"]);
}

#[test]
fn test_trashing_a_link() {
    let mut session = Session::new(&["link/"]);
    session.edit_text("", "");
    session
        .registry
        .id_for(PROJECT, location("link"), true, true);
    assert_eq!(session.changes(), ["Move to trash link/ (only the link)"]);
}

const NAMES: [&str; 6] = ["a", "b", "c", "d", "e", "f"];

/// The entries of a random tree. Index 0 is the root.
#[derive(Clone)]
struct Node {
    parent: usize,
    name: String,
    path: String,
    content: Option<String>,
}

#[derive(Clone)]
enum Line {
    Entry { node: usize, name: String },
    New { name: String, is_dir: bool },
}

struct Scenario {
    nodes: Vec<Node>,
    /// The folders that are shown, by node, with their lines.
    folders: Vec<(usize, Vec<Line>)>,
}

impl Scenario {
    fn random(rng: &mut StdRng) -> Self {
        let mut nodes = vec![Node {
            parent: 0,
            name: String::new(),
            path: String::new(),
            content: None,
        }];
        for _ in 0..rng.random_range(2..10) {
            let folders = (0..nodes.len())
                .filter(|index| nodes[*index].content.is_none())
                .collect::<Vec<_>>();
            let parent = *folders.choose(rng).unwrap();
            let name = NAMES.choose(rng).unwrap().to_string();
            let path = joined(&nodes[parent].path, &name);
            if nodes.iter().any(|node| node.path == path) {
                continue;
            }
            let content = rng.random_bool(0.65).then(|| format!("content of {path}"));
            nodes.push(Node {
                parent,
                name,
                path,
                content,
            });
        }
        let folders = (0..nodes.len())
            .filter(|index| nodes[*index].content.is_none())
            .map(|folder| {
                let lines = (1..nodes.len())
                    .filter(|child| nodes[*child].parent == folder)
                    .map(|child| Line::Entry {
                        node: child,
                        name: nodes[child].name.clone(),
                    })
                    .collect();
                (folder, lines)
            })
            .collect();
        Self { nodes, folders }
    }

    fn random_name(rng: &mut StdRng) -> String {
        let name = NAMES.choose(rng).unwrap();
        match rng.random_range(0..10) {
            0 => format!("{}/{name}", NAMES.choose(rng).unwrap()),
            1 => format!("../{name}"),
            _ => name.to_string(),
        }
    }

    fn random_edit(&mut self, rng: &mut StdRng) {
        let lines = self
            .folders
            .iter()
            .enumerate()
            .flat_map(|(folder, (_, lines))| (0..lines.len()).map(move |line| (folder, line)))
            .collect::<Vec<_>>();
        let target = rng.random_range(0..self.folders.len());
        let Some(&(folder, line)) = lines.choose(rng) else {
            return;
        };
        match rng.random_range(0..7) {
            0 => {
                let new_name = Self::random_name(rng);
                match &mut self.folders[folder].1[line] {
                    Line::Entry { name, .. } | Line::New { name, .. } => *name = new_name,
                }
            }
            1 => {
                let moved = self.folders[folder].1.remove(line);
                self.folders[target].1.push(moved);
            }
            2 => {
                self.folders[folder].1.remove(line);
            }
            3 => {
                let mut copy = self.folders[folder].1[line].clone();
                if let Line::Entry { name, .. } = &mut copy {
                    *name = Self::random_name(rng);
                }
                self.folders[target].1.push(copy);
            }
            4 => {
                let added = Line::New {
                    name: Self::random_name(rng),
                    is_dir: rng.random_bool(0.3),
                };
                self.folders[target].1.push(added);
            }
            _ => {
                let other = rng.random_range(0..self.folders[folder].1.len());
                let name_of = |line: &Line| match line {
                    Line::Entry { name, .. } | Line::New { name, .. } => name.clone(),
                };
                let lines = &mut self.folders[folder].1;
                let (first, second) = (name_of(&lines[line]), name_of(&lines[other]));
                for (index, new_name) in [(line, second), (other, first)] {
                    match &mut lines[index] {
                        Line::Entry { name, .. } | Line::New { name, .. } => *name = new_name,
                    }
                }
            }
        }
    }

    fn session(&self) -> Session {
        let paths = self
            .nodes
            .iter()
            .skip(1)
            .map(|node| match node.content {
                Some(_) => node.path.clone(),
                None => format!("{}/", node.path),
            })
            .collect::<Vec<_>>();
        let mut session = Session::new(&paths.iter().map(String::as_str).collect::<Vec<_>>());
        for node in self.nodes.iter().skip(1) {
            session
                .disk
                .entries
                .entry(node.path.clone())
                .and_modify(|content| *content = node.content.clone());
        }
        for (folder, lines) in &self.folders {
            let lines = lines
                .iter()
                .map(|line| match line {
                    Line::Entry { node, name } => (self.nodes[*node].path.as_str(), name.clone()),
                    Line::New { name, is_dir } => {
                        ("", format!("{name}{}", if *is_dir { "/" } else { "" }))
                    }
                })
                .collect::<Vec<_>>();
            let lines = lines
                .iter()
                .map(|(entry, name)| (*entry, name.as_str()))
                .collect::<Vec<_>>();
            session.edit(&self.nodes[*folder].path, &lines);
        }
        session
    }

    /// What the disk should hold afterwards, worked out on the entries themselves: names typed
    /// in a folder go wherever that folder ends up.
    fn desired(&self) -> BTreeMap<String, Option<String>> {
        let mut nodes = self.nodes.clone();
        let original_child = |folder: usize, name: &str| {
            (1..self.nodes.len()).find(|child| {
                self.nodes[*child].parent == folder
                    && self.nodes[*child].name == name
                    && self.nodes[*child].content.is_none()
            })
        };
        let mut placements = Vec::new();
        for (folder, lines) in &self.folders {
            for line in lines {
                let name = match line {
                    Line::Entry { name, .. } | Line::New { name, .. } => name,
                };
                let mut parent = *folder;
                let mut components = name.split('/').collect::<Vec<_>>();
                let last = components.pop().unwrap().to_string();
                for component in components {
                    parent = match component {
                        ".." => self.nodes[parent].parent,
                        component => original_child(parent, component).unwrap_or_else(|| {
                            let existing = (self.nodes.len()..nodes.len()).find(|new| {
                                nodes[*new].parent == parent && nodes[*new].name == component
                            });
                            existing.unwrap_or_else(|| {
                                nodes.push(Node {
                                    parent,
                                    name: component.to_string(),
                                    path: String::new(),
                                    content: None,
                                });
                                nodes.len() - 1
                            })
                        }),
                    };
                }
                placements.push((line, parent, last));
            }
        }

        let mut present = BTreeSet::new();
        let mut kept = BTreeMap::new();
        for (index, (line, parent, name)) in placements.iter().enumerate() {
            if let Line::Entry { node, .. } = line {
                present.insert(*node);
                if self.nodes[*node].parent == *parent && self.nodes[*node].name == *name {
                    kept.entry(*node).or_insert(index);
                }
            }
        }

        let mut placed = BTreeSet::new();
        for (index, (line, parent, name)) in placements.into_iter().enumerate() {
            match line {
                Line::New { is_dir, .. } => {
                    let is_implied = *is_dir
                        && (self.nodes.len()..nodes.len())
                            .any(|new| nodes[new].parent == parent && nodes[new].name == name);
                    if !is_implied {
                        nodes.push(Node {
                            parent,
                            name,
                            path: String::new(),
                            content: (!is_dir).then(String::new),
                        });
                    }
                }
                Line::Entry { node, .. } => {
                    let is_original = match kept.get(node) {
                        Some(place) => *place == index,
                        None => placed.insert(*node),
                    };
                    if is_original {
                        nodes[*node].parent = parent;
                        nodes[*node].name = name;
                    } else {
                        self.copy_into(&mut nodes, *node, parent, &name);
                    }
                }
            }
        }

        let mut entries = BTreeMap::from([(String::new(), None)]);
        'nodes: for index in 1..nodes.len() {
            let mut names = Vec::new();
            let mut current = index;
            while current != 0 {
                if current < self.nodes.len() && !present.contains(&current) {
                    continue 'nodes;
                }
                names.push(nodes[current].name.as_str());
                current = nodes[current].parent;
                assert!(
                    names.len() <= nodes.len(),
                    "a folder ended up inside itself"
                );
            }
            names.reverse();
            let path = names.join("/");
            let previous = entries.insert(path.clone(), nodes[index].content.clone());
            assert!(
                previous.is_none() || previous == Some(None) && nodes[index].content.is_none(),
                "two entries ended up at {path}"
            );
        }
        entries
    }

    fn copy_into(&self, nodes: &mut Vec<Node>, source: usize, parent: usize, name: &str) {
        let copy = nodes.len();
        nodes.push(Node {
            parent,
            name: name.to_string(),
            path: String::new(),
            content: self.nodes[source].content.clone(),
        });
        for child in 1..self.nodes.len() {
            if self.nodes[child].parent == source {
                let name = self.nodes[child].name.clone();
                self.copy_into(nodes, child, copy, &name);
            }
        }
    }
}

#[test]
fn test_joined_lines() {
    let paths = ["a.rs", "b.rs", "sub/"];
    let mut session = Session::new(&paths);
    let (a, b, sub) = (
        session.marker("a.rs"),
        session.marker("b.rs"),
        session.marker("sub"),
    );
    let expected = "root/, line 1: two entries are on one line. Undo the last edit.";
    for line in [
        format!("{a}a.rs {b}b.rs"),
        format!("{a}a.rs{b}b.rs"),
        format!("{a}{b}b.rs"),
        format!("{sub}sub/{b}b.rs"),
        format!("{a}sub/{b}b.rs"),
        format!("typed {b}b.rs"),
        format!("typed{b}b.rs"),
        format!("  {b}b.rs"),
    ] {
        session.edit_text("", &line);
        assert_eq!(session.problems(), [expected], "{line:?}");
    }

    session.edit_text("", &format!("{a}a.rs\nnotes/9999 b\n{b}b.rs\n{sub}sub/"));
    assert_eq!(
        session.changes(),
        ["Create folder notes/", "Create notes/9999 b"]
    );
}

/// Appends one entry line to another line, as `J` or a deleted line break would.
fn join_lines(session: &mut Session, rng: &mut StdRng) -> bool {
    let mut lines = session
        .folders
        .iter()
        .map(|folder| {
            folder
                .text
                .split('\n')
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let positions = lines
        .iter()
        .enumerate()
        .flat_map(|(folder, lines)| (0..lines.len()).map(move |line| (folder, line)))
        .filter(|(folder, line)| !lines[*folder][*line].is_empty())
        .collect::<Vec<_>>();
    let entries = positions
        .iter()
        .copied()
        .filter(|(folder, line)| parse_marker(&lines[*folder][*line]).is_some())
        .collect::<Vec<_>>();
    let Some(&second) = entries.choose(rng) else {
        return false;
    };
    let others = positions
        .into_iter()
        .filter(|position| *position != second)
        .collect::<Vec<_>>();
    let Some(&first) = others.choose(rng) else {
        return false;
    };
    let appended = std::mem::take(&mut lines[second.0][second.1]);
    if rng.random_bool(0.5) {
        lines[first.0][first.1].push(' ');
    }
    lines[first.0][first.1].push_str(&appended);
    for (folder, lines) in session.folders.iter_mut().zip(lines) {
        folder.text = lines.join("\n");
    }
    true
}

#[test]
fn test_random_edits() {
    let mut joined = 0;
    let mut planned = 0;
    let mut broke_cycles = 0;
    for seed in 0..60_000 {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut scenario = Scenario::random(&mut rng);
        for _ in 0..rng.random_range(1..8) {
            scenario.random_edit(&mut rng);
        }
        let mut session = scenario.session();
        if seed % 5 == 0 && join_lines(&mut session, &mut rng) {
            joined += 1;
            let problems = session
                .plan()
                .expect_err("joined lines must not have a plan");
            assert!(
                problems
                    .iter()
                    .any(|problem| problem.message.starts_with("two entries are on one line")),
                "seed {seed}: {problems:?}"
            );
            continue;
        }
        let Ok(plan) = session.plan() else {
            continue;
        };
        planned += 1;
        broke_cycles += usize::from(plan.steps.len() > plan.changes.len());

        let mut disk = session.disk.clone();
        let applied = std::panic::catch_unwind(move || {
            let trash = disk.apply(&plan);
            (disk, trash)
        });
        let Ok((disk, trash)) = applied else {
            panic!("applying the plan of seed {seed} failed");
        };
        assert_eq!(disk.entries, scenario.desired(), "seed {seed}");
        for content in session.disk.entries.values().flatten() {
            let survives = disk
                .entries
                .values()
                .chain(trash.iter().map(|(_, content)| content))
                .any(|kept| kept.as_ref() == Some(content));
            assert!(survives, "seed {seed} lost {content:?}");
        }
    }
    assert!(joined > 5_000, "only {joined} scenarios had joined lines");
    assert!(planned > 15_000, "only {planned} scenarios had a plan");
    assert!(
        broke_cycles > 100,
        "only {broke_cycles} plans broke a cycle"
    );
}
