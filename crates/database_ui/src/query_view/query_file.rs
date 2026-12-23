//! Where the text of a query editor is kept.

use std::{
    collections::BTreeSet,
    ffi::OsStr,
    path::{Component, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::{Context as _, Result};
use database_client::DatabaseKind;
use fs::Fs;
use futures::StreamExt as _;
use language::Rope;

use crate::connection_store::ConnectionId;

/// The file behind one query tab.
///
/// This is always on the local machine, unlike the files of a remote project.
#[derive(Clone)]
pub(super) struct QueryFile {
    pub(super) fs: Arc<dyn Fs>,
    pub(super) path: PathBuf,
}

/// A query file that holds text.
pub(crate) struct SavedQuery {
    pub number: u32,
    pub first_line: String,
    pub modified: Option<SystemTime>,
}

fn extension(kind: DatabaseKind) -> &'static str {
    if kind == DatabaseKind::Mongo {
        "jsonc"
    } else {
        "sql"
    }
}

/// The number of the query tab whose file is called `file_name`, if it belongs to the connection.
fn number_of(file_name: &str, connection: &str, extension: &str) -> Option<u32> {
    let rest = file_name
        .strip_prefix(connection)?
        .strip_suffix(extension)?
        .strip_suffix('.')?;
    if rest.is_empty() {
        return Some(1);
    }
    let digits = rest.strip_prefix('.')?;
    let number = digits.parse().ok()?;
    (number > 1 && !digits.starts_with(['0', '+'])).then_some(number)
}

impl QueryFile {
    pub(super) fn new(
        fs: Arc<dyn Fs>,
        connection: &ConnectionId,
        kind: DatabaseKind,
        number: u32,
    ) -> Self {
        let mut path = paths::data_dir().join("database_queries");
        match &connection.project {
            Some(project) => {
                path.push("projects");
                path.extend(
                    project
                        .components()
                        .filter_map(|component| match component {
                            Component::Normal(name) => Some(file_name_for(name)),
                            Component::Prefix(prefix) => Some(file_name_for(prefix.as_os_str())),
                            Component::RootDir | Component::CurDir | Component::ParentDir => None,
                        }),
                );
            }
            None => path.push("global"),
        }
        let name = file_name_for(OsStr::new(connection.name.as_ref()));
        let extension = extension(kind);
        // Escaped names contain no ".", so numbered files can't collide with other connections.
        path.push(if number == 1 {
            format!("{name}.{extension}")
        } else {
            format!("{name}.{number}.{extension}")
        });
        Self { fs, path }
    }

    /// The first file that holds no query and whose number no open tab has.
    pub(super) async fn unused(
        fs: Arc<dyn Fs>,
        connection: &ConnectionId,
        kind: DatabaseKind,
        open_numbers: &BTreeSet<u32>,
    ) -> Result<(Self, u32)> {
        let mut number = 1;
        loop {
            if !open_numbers.contains(&number) {
                let file = Self::new(fs.clone(), connection, kind, number);
                let is_free = !file.fs.is_file(&file.path).await
                    || (number == 1 && file.load().await?.trim().is_empty());
                if is_free {
                    return Ok((file, number));
                }
            }
            number += 1;
        }
    }

    /// The files of all query tabs of `connection` that hold text, by number.
    pub(super) async fn saved_siblings(
        &self,
        connection: &ConnectionId,
    ) -> Result<Vec<SavedQuery>> {
        let directory = self.path.parent().context("query file has no directory")?;
        if !self.fs.is_dir(directory).await {
            return Ok(Vec::new());
        }
        let name = file_name_for(OsStr::new(connection.name.as_ref()));
        let extension = self
            .path
            .extension()
            .and_then(OsStr::to_str)
            .context("query file has no extension")?;
        let mut entries = self.fs.read_dir(directory).await?;
        let mut saved = Vec::new();
        while let Some(path) = entries.next().await {
            let path = path?;
            let Some(number) = path
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|file_name| number_of(file_name, &name, extension))
            else {
                continue;
            };
            let text = self
                .fs
                .load(&path)
                .await
                .with_context(|| format!("reading {}", path.display()))?;
            let Some(first_line) = text.lines().map(str::trim).find(|line| !line.is_empty()) else {
                continue;
            };
            let modified = self
                .fs
                .metadata(&path)
                .await?
                .map(|metadata| metadata.mtime.timestamp_for_user());
            saved.push(SavedQuery {
                number,
                first_line: first_line.to_string(),
                modified,
            });
        }
        saved.sort_by_key(|query| query.number);
        Ok(saved)
    }

    pub(super) async fn load(&self) -> Result<String> {
        if self.fs.is_file(&self.path).await {
            self.fs.load(&self.path).await
        } else {
            Ok(String::new())
        }
    }

    pub(super) async fn save(&self, text: &Rope, line_ending: language::LineEnding) -> Result<()> {
        let directory = self.path.parent().context("query file has no directory")?;
        self.fs.create_dir(directory).await?;
        self.fs.save(&self.path, text, line_ending).await
    }
}

/// Escapes characters that some file systems reject, without letting two names collide.
pub(super) fn file_name_for(name: &OsStr) -> String {
    name.to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || character == '-' || character == '_' {
                character.to_string()
            } else {
                format!("%{:x}", character as u32)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_number_of_query_file() {
        for (file_name, expected) in [
            ("local.sql", Some(1)),
            ("local.2.sql", Some(2)),
            ("local.13.sql", Some(13)),
            ("local.1.sql", None),
            ("local.02.sql", None),
            ("local.x.sql", None),
            ("local2.sql", None),
            ("local.jsonc", None),
            ("other.sql", None),
        ] {
            assert_eq!(
                number_of(file_name, "local", "sql"),
                expected,
                "{file_name}"
            );
        }
    }
}
