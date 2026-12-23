//! Edits the text of `databases.json`, keeping the user's comments and formatting.

use std::{
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use database_client::{ConnectionConfig, ConnectionsFile};
use serde_json::{Value, json};
use settings::{
    append_top_level_array_value_in_json_text, find_value_range_in_json_text,
    infer_json_indent_size, replace_top_level_array_value_in_json_text, replace_value_in_json_text,
};
use util::paths::PathExt as _;

use crate::connection_store::ConnectionId;

pub const INITIAL_CONNECTIONS: &str = r#"// Database connections.
//
// Supported urls:
//   postgres://user@host:5432/database
//   mysql://user@host:3306/database
//   mongodb://user@host:27017/database (or mongodb+srv://)
//   sqlite:path/to/file.db
//   s3://bucket/optional/prefix (or s3:// to list every bucket)
//
// Leave passwords out of the urls: you're asked once, and the password is kept in the
// system keychain. S3 uses your AWS credentials, with optional "profile", "region" and
// "endpoint" fields, or the access key named by "access_key_id", whose secret access key
// is also asked for once and kept in the system keychain.
//
// Connections are read-only unless they set "read_only": false. "confirm_writes": true
// asks before running writes, and "color" can be red, orange, yellow, green, blue or purple.
{
  // Shown in every project.
  "connections": [
    // { "name": "local", "url": "postgres://postgres@localhost/postgres" }
  ],
  // Shown only in the project at each path. SQLite paths are relative to it.
  "projects": {
    // "~/code/shop": [
    //   { "name": "dev", "url": "postgres://shop@localhost/shop", "read_only": false },
    //   { "name": "events", "url": "mongodb://localhost/events" }
    // ]
  }
}
"#;

const FIELDS: [&str; 9] = [
    "name",
    "url",
    "read_only",
    "access_key_id",
    "region",
    "endpoint",
    "profile",
    "color",
    "confirm_writes",
];

/// The directory that a key of the "projects" object stands for.
pub fn expand_project_key(key: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(key).into_owned())
}

/// One list of connections in the file: the global one, or the one under a project key.
#[derive(Clone, PartialEq)]
struct List {
    project_key: Option<String>,
}

impl List {
    fn path(&self) -> Vec<&str> {
        match &self.project_key {
            Some(key) => vec!["projects", key],
            None => vec!["connections"],
        }
    }

    fn connections<'a>(&self, file: &'a ConnectionsFile) -> &'a [ConnectionConfig] {
        match &self.project_key {
            Some(key) => file.projects.get(key).map_or(&[], Vec::as_slice),
            None => &file.connections,
        }
    }

    fn connections_mut<'a>(&self, file: &'a mut ConnectionsFile) -> &'a mut Vec<ConnectionConfig> {
        match &self.project_key {
            Some(key) => file.projects.entry(key.clone()).or_default(),
            None => &mut file.connections,
        }
    }

    fn position(&self, file: &ConnectionsFile, name: &str) -> Option<usize> {
        self.connections(file)
            .iter()
            .position(|connection| connection.name == name)
    }
}

/// The list that an existing connection is in.
fn list_of(file: &ConnectionsFile, id: &ConnectionId) -> Option<List> {
    let list = match &id.project {
        Some(project) => file
            .projects
            .keys()
            .map(|key| List {
                project_key: Some(key.clone()),
            })
            .find(|list| {
                list.project_key
                    .as_deref()
                    .is_some_and(|key| expand_project_key(key) == *project)
                    && list.position(file, &id.name).is_some()
            })?,
        None => List { project_key: None },
    };
    list.position(file, &id.name).map(|_| list)
}

/// The list that a connection is saved to. A connection that stays in its project keeps the
/// key it is already listed under.
fn destination_list(
    file: &ConnectionsFile,
    project: Option<&Path>,
    original: Option<&ConnectionId>,
) -> List {
    let Some(project) = project else {
        return List { project_key: None };
    };
    if let Some(original) = original
        && original.project.as_deref() == Some(project)
        && let Some(list) = list_of(file, original)
    {
        return list;
    }
    let existing_key = file
        .projects
        .keys()
        .find(|key| expand_project_key(key) == project);
    List {
        project_key: Some(match existing_key {
            Some(key) => key.clone(),
            None => project.compact().to_string_lossy().into_owned(),
        }),
    }
}

/// Whether another connection in the list that `project` stands for already has `name`.
pub fn is_name_taken(
    file: &ConnectionsFile,
    project: Option<&Path>,
    name: &str,
    original: Option<&ConnectionId>,
) -> bool {
    let list = destination_list(file, project, original);
    let is_original = original.is_some_and(|original| {
        original.name.as_ref() == name && list_of(file, original).as_ref() == Some(&list)
    });
    !is_original && list.position(file, name).is_some()
}

/// Returns `text` with `original` replaced by `replacement`: with only a replacement the
/// connection is added, and with only an original it is removed.
pub fn change_connection(
    text: &str,
    original: Option<&ConnectionId>,
    replacement: Option<(Option<&Path>, &ConnectionConfig)>,
) -> Result<String> {
    let uses_crlf = text.contains("\r\n");
    let mut text = if text.trim().is_empty() {
        INITIAL_CONNECTIONS.to_string()
    } else {
        text.replace("\r\n", "\n")
    };
    let mut file = ConnectionsFile::parse(&text)
        .context("databases.json has an error, fix it before changing connections here")?;
    let indent_size = infer_json_indent_size(&text);

    let source = original
        .map(|original| {
            list_of(&file, original)
                .and_then(|list| {
                    let index = list.position(&file, &original.name)?;
                    Some((list, index))
                })
                .with_context(|| {
                    format!(
                        "connection {:?} is no longer in databases.json",
                        original.name
                    )
                })
        })
        .transpose()?;
    let destination =
        replacement.map(|(project, config)| (destination_list(&file, project, original), config));
    if let Some((list, config)) = &destination {
        let replaced_index = source
            .as_ref()
            .and_then(|(source_list, index)| (source_list == list).then_some(*index));
        ensure!(
            list.position(&file, &config.name)
                .is_none_or(|index| Some(index) == replaced_index),
            "there is already a connection named {:?} in this list",
            config.name
        );
    }

    // The object as it is written, with the changed fields applied, so that the comments
    // inside it survive being moved to another list.
    let mut moved_object = None;
    if let Some((list, index)) = &source {
        let range = element_range(&text, &list.path(), *index, indent_size)?;
        let old_config = list.connections(&file).get(*index).cloned();
        let indent = line_indent(&text, range.start).to_string();
        let mut object = reindent(&text[range.clone()], &indent, "");
        if let (Some(old_config), Some((_, new_config))) = (&old_config, &destination) {
            update_fields(&mut object, old_config, new_config, indent_size)?;
        }

        match &destination {
            Some((destination_list, new_config)) if destination_list == list => {
                text.replace_range(range, &reindent(&object, "", &indent));
                if let Some(connection) = list.connections_mut(&mut file).get_mut(*index) {
                    *connection = (*new_config).clone();
                }
            }
            _ => {
                remove_element(&mut text, range);
                list.connections_mut(&mut file).remove(*index);
                moved_object = destination.as_ref().map(|_| object);
            }
        }
    }

    if let Some((list, config)) = &destination
        && source
            .as_ref()
            .is_none_or(|(source_list, _)| source_list != list)
    {
        create_list(&mut text, &file, list, indent_size)?;
        append_connection(&mut text, &list.path(), config, indent_size)?;
        let connections = list.connections_mut(&mut file);
        connections.push((*config).clone());
        if let Some(object) = moved_object {
            let range = element_range(&text, &list.path(), connections.len() - 1, indent_size)?;
            let indent = line_indent(&text, range.start).to_string();
            text.replace_range(range, &reindent(&object, "", &indent));
        }
    }

    ensure!(
        ConnectionsFile::parse(&text).is_ok_and(|edited| edited == file),
        "databases.json could not be edited safely, change it by hand"
    );
    Ok(if uses_crlf {
        text.replace('\n', "\r\n")
    } else {
        text
    })
}

fn value_range(text: &str, path: &[&str]) -> Result<Range<usize>> {
    find_value_range_in_json_text(text, path)
        .with_context(|| format!("could not find {} in databases.json", path.join(".")))
}

fn element_range(
    text: &str,
    list_path: &[&str],
    index: usize,
    indent_size: usize,
) -> Result<Range<usize>> {
    let array = value_range(text, list_path)?;
    let (range, _) = replace_top_level_array_value_in_json_text(
        &text[array.clone()],
        &[] as &[&str],
        Some(&Value::Null),
        None,
        index,
        indent_size,
    );
    Ok(array.start + range.start..array.start + range.end)
}

fn line_indent(text: &str, offset: usize) -> &str {
    let line_start = text[..offset].rfind('\n').map_or(0, |newline| newline + 1);
    let line = &text[line_start..];
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// Moves every line after the first from the indentation `from` to the indentation `to`.
fn reindent(text: &str, from: &str, to: &str) -> String {
    let mut lines = text.split('\n');
    let mut reindented = lines.next().unwrap_or_default().to_string();
    for line in lines {
        reindented.push('\n');
        if !line.is_empty() {
            reindented.push_str(to);
            reindented.push_str(line.strip_prefix(from).unwrap_or_else(|| line.trim_start()));
        }
    }
    reindented
}

fn update_fields(
    object: &mut String,
    old_config: &ConnectionConfig,
    new_config: &ConnectionConfig,
    indent_size: usize,
) -> Result<()> {
    let old = serde_json::to_value(old_config)?;
    let new = serde_json::to_value(new_config)?;
    for field in FIELDS {
        if old.get(field) != new.get(field) {
            let (range, replacement) =
                replace_value_in_json_text(object, &[field], indent_size, new.get(field), None);
            object.replace_range(range, &replacement);
        }
    }
    Ok(())
}

fn create_list(
    text: &mut String,
    file: &ConnectionsFile,
    list: &List,
    indent_size: usize,
) -> Result<()> {
    let has_connections = find_value_range_in_json_text(text, &["connections"]).is_some();
    let has_projects = find_value_range_in_json_text(text, &["projects"]).is_some();
    match &list.project_key {
        None if !has_connections => insert_member(
            text,
            &[],
            "connections",
            &json!([]),
            has_projects,
            indent_size,
        ),
        None => Ok(()),
        Some(key) => {
            if !has_projects {
                insert_member(
                    text,
                    &[],
                    "projects",
                    &json!({}),
                    has_connections,
                    indent_size,
                )?;
            }
            if file.projects.contains_key(key) {
                return Ok(());
            }
            insert_member(
                text,
                &["projects"],
                key,
                &json!([]),
                !file.projects.is_empty(),
                indent_size,
            )
        }
    }
}

/// Adds a member at the start of an object, above any comments that are in it.
fn insert_member(
    text: &mut String,
    object_path: &[&str],
    key: &str,
    value: &Value,
    has_members: bool,
    indent_size: usize,
) -> Result<()> {
    let range = value_range(text, object_path)?;
    ensure!(
        text[range.clone()].starts_with('{'),
        "databases.json does not have the expected structure"
    );
    let closing_indent = line_indent(text, range.start).to_string();
    let after_brace = range.start + 1;
    let separator = if has_members { "," } else { "" };
    let mut member = format!(
        "\n{closing_indent}{}{}: {value}{separator}",
        " ".repeat(indent_size),
        serde_json::to_string(key)?,
    );
    if !text[after_brace..].starts_with('\n') {
        member.push('\n');
        member.push_str(&closing_indent);
    }
    text.insert_str(after_brace, &member);
    Ok(())
}

fn append_connection(
    text: &mut String,
    list_path: &[&str],
    config: &ConnectionConfig,
    indent_size: usize,
) -> Result<()> {
    let array = value_range(text, list_path)?;
    // The array helper indents relative to the first column.
    let indent = line_indent(text, array.start).to_string();
    let mut array_text = reindent(&text[array.clone()], &indent, "");
    let (range, replacement) = append_top_level_array_value_in_json_text(
        &array_text,
        &serde_json::to_value(config)?,
        indent_size,
    );
    array_text.replace_range(range, &replacement);
    text.replace_range(array, &reindent(&array_text, "", &indent));
    Ok(())
}

/// Removes an array element and its comma, leaving the comments around it.
fn remove_element(text: &mut String, range: Range<usize>) {
    let Range { mut start, mut end } = range;
    let following = skip_comments(&text[end..]);
    if following.starts_with(',') {
        let comma = text.len() - following.len();
        if text[end..comma].trim().is_empty() {
            end = comma + 1;
        } else {
            text.remove(comma);
        }
    } else {
        let preceding = text[..start].trim_end();
        let is_in_comment = preceding
            .rsplit('\n')
            .next()
            .is_some_and(|line| line.trim_start().starts_with("//"));
        if preceding.ends_with(',') && !is_in_comment {
            start = preceding.len() - 1;
        }
    }

    let line_start = text[..start].rfind('\n').map_or(0, |newline| newline + 1);
    let line_end = text[end..]
        .find('\n')
        .map_or(text.len(), |newline| end + newline + 1);
    if text[line_start..start].trim().is_empty() && text[end..line_end].trim().is_empty() {
        start = line_start;
        end = line_end;
    } else {
        end = text.len() - text[end..].trim_start_matches([' ', '\t']).len();
    }
    text.replace_range(start..end, "");
}

fn skip_comments(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        let after_comment = if let Some(comment) = text.strip_prefix("//") {
            comment.find('\n').map(|end| &comment[end..])
        } else if let Some(comment) = text.strip_prefix("/*") {
            comment.find("*/").map(|end| &comment[end + 2..])
        } else {
            None
        };
        match after_comment {
            Some(rest) => text = rest,
            None => return text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use database_client::ConnectionColor;

    fn config(name: &str) -> ConnectionConfig {
        ConnectionConfig {
            name: name.into(),
            url: format!("sqlite:{name}.db"),
            read_only: true,
            region: None,
            endpoint: None,
            profile: None,
            access_key_id: None,
            color: None,
            confirm_writes: false,
        }
    }

    fn id(project: Option<&str>, name: &str) -> ConnectionId {
        ConnectionId {
            project: project.map(PathBuf::from),
            name: name.to_string().into(),
        }
    }

    fn add(text: &str, project: Option<&str>, name: &str) -> String {
        change_connection(text, None, Some((project.map(Path::new), &config(name)))).unwrap()
    }

    fn remove(text: &str, project: Option<&str>, name: &str) -> String {
        change_connection(text, Some(&id(project, name)), None).unwrap()
    }

    fn names(text: &str, key: Option<&str>) -> Vec<String> {
        let file = ConnectionsFile::parse(text).unwrap();
        List {
            project_key: key.map(String::from),
        }
        .connections(&file)
        .iter()
        .map(|connection| connection.name.clone())
        .collect()
    }

    const THREE: &str = r#"{
  "connections": [
    // about a
    { "name": "a", "url": "sqlite:a.db" },
    // about b
    { "name": "b", "url": "sqlite:b.db" }, // trailing b
    // about c
    { "name": "c", "url": "sqlite:c.db" }
  ]
}
"#;

    #[test]
    fn test_adds_to_empty_and_missing_files() {
        for text in ["", "  \n"] {
            let added = add(text, None, "a");
            assert!(added.starts_with("// Database connections."));
            assert!(added.contains("// { \"name\": \"local\""));
            assert!(
                added.contains(
                    "    {\n      \"name\": \"a\",\n      \"url\": \"sqlite:a.db\"\n    }\n  ],"
                ),
                "{added}"
            );
            assert_eq!(names(&added, None), ["a"]);
        }

        let added = add(INITIAL_CONNECTIONS, Some("/code/shop"), "a");
        assert!(added.contains("// \"~/code/shop\": ["));
        assert!(
            added.contains("  \"projects\": {\n    \"/code/shop\": [\n      {\n        \"name\""),
            "{added}"
        );
        assert_eq!(names(&added, Some("/code/shop")), ["a"]);
    }

    #[test]
    fn test_creates_missing_keys() {
        for text in [
            "{}",
            "{\n}\n",
            r#"{ "connections": [] }"#,
            r#"{ "projects": {} }"#,
            r#"{ "projects": { "/other": [] } }"#,
        ] {
            let added = add(&add(text, None, "a"), Some("/code/shop"), "b");
            assert_eq!(names(&added, None), ["a"], "{added}");
            assert_eq!(names(&added, Some("/code/shop")), ["b"], "{added}");
        }
    }

    #[test]
    fn test_appends_after_trailing_commas_and_comments() {
        for text in [
            "{\n  \"connections\": [\n    { \"name\": \"a\", \"url\": \"sqlite:a.db\" },\n  ]\n}\n",
            "{\n  \"connections\": [\n    { \"name\": \"a\", \"url\": \"sqlite:a.db\" } // about a\n  ]\n}\n",
            r#"{ "connections": [{ "name": "a", "url": "sqlite:a.db" }] }"#,
        ] {
            let added = add(text, None, "b");
            assert_eq!(names(&added, None), ["a", "b"], "{added}");
        }
    }

    #[test]
    fn test_removes_elements_and_keeps_comments() {
        for (removed, remaining) in [("a", ["b", "c"]), ("b", ["a", "c"]), ("c", ["a", "b"])] {
            let edited = remove(THREE, None, removed);
            assert_eq!(names(&edited, None), remaining, "{edited}");
            for comment in ["// about a", "// about b", "// trailing b", "// about c"] {
                assert!(edited.contains(comment), "{removed}: {edited}");
            }
        }
        assert_eq!(
            remove(THREE, None, "a"),
            THREE.replace("    { \"name\": \"a\", \"url\": \"sqlite:a.db\" },\n", "")
        );

        let emptied = remove(&remove(&remove(THREE, None, "a"), None, "c"), None, "b");
        assert!(names(&emptied, None).is_empty(), "{emptied}");
        assert!(emptied.contains("// about b"));
        assert_eq!(names(&add(&emptied, None, "d"), None), ["d"]);

        let one_line = r#"{ "connections": [{ "name": "a", "url": "sqlite:a.db" }, ] }"#;
        assert!(names(&remove(one_line, None, "a"), None).is_empty());
    }

    #[test]
    fn test_edits_in_place() {
        let text = r#"{
  "connections": [
    {
      "name": "a", // the name
      "url": "sqlite:a.db",
      "read_only": true,
      "profile": "work"
    },
    { "name": "b", "url": "sqlite:b.db" }
  ]
}
"#;
        let mut edited_config = config("renamed");
        edited_config.url = "sqlite:a.db".into();
        edited_config.color = Some(ConnectionColor::Red);
        let edited =
            change_connection(text, Some(&id(None, "a")), Some((None, &edited_config))).unwrap();

        assert!(
            edited.contains("\"name\": \"renamed\", // the name"),
            "{edited}"
        );
        assert!(edited.contains("\"read_only\": true"));
        assert!(edited.contains("\"color\": \"red\""));
        assert!(!edited.contains("profile"));
        assert_eq!(names(&edited, None), ["renamed", "b"]);

        let mut writable = config("b");
        writable.read_only = false;
        let edited =
            change_connection(text, Some(&id(None, "b")), Some((None, &writable))).unwrap();
        assert!(!ConnectionsFile::parse(&edited).unwrap().connections[1].read_only);
        assert!(edited.contains("// the name"));
    }

    #[test]
    fn test_moves_between_lists() {
        let text = "{\n  \"connections\": [\n    {\n      \"name\": \"a\", // the name\n      \"url\": \"sqlite:a.db\"\n    }\n  ]\n}\n";
        let moved = change_connection(
            text,
            Some(&id(None, "a")),
            Some((Some(Path::new("/code/shop")), &config("a"))),
        )
        .unwrap();
        assert!(names(&moved, None).is_empty(), "{moved}");
        assert_eq!(names(&moved, Some("/code/shop")), ["a"]);
        assert!(moved.contains("// the name"));

        let back = change_connection(
            &moved,
            Some(&id(Some("/code/shop"), "a")),
            Some((None, &config("a"))),
        )
        .unwrap();
        assert_eq!(names(&back, None), ["a"]);
        assert!(names(&back, Some("/code/shop")).is_empty());
        assert!(back.contains("// the name"));
    }

    #[test]
    fn test_reuses_project_keys() {
        let project = util::paths::home_dir().join("code/shop");
        let project = project.to_str().unwrap();
        let text = r#"{ "projects": { "~/code/shop/": [] } }"#;
        let added = add(text, Some(project), "a");
        assert_eq!(names(&added, Some("~/code/shop/")), ["a"]);

        let added = add("", Some(project), "a");
        assert_eq!(names(&added, Some("~/code/shop")), ["a"], "{added}");

        // A connection listed under a parent directory stays there.
        let parent = r#"{ "projects": { "/code": [{ "name": "a", "url": "sqlite:a.db" }] } }"#;
        let edited = change_connection(
            parent,
            Some(&id(Some("/code"), "a")),
            Some((Some(Path::new("/code")), &config("renamed"))),
        )
        .unwrap();
        assert_eq!(names(&edited, Some("/code")), ["renamed"]);
    }

    #[test]
    fn test_keeps_crlf_line_endings() {
        let edited = add(&THREE.replace('\n', "\r\n"), None, "d");
        assert_eq!(edited.matches('\n').count(), edited.matches("\r\n").count());
    }

    #[test]
    fn test_refuses_invalid_changes() {
        let error = |text, original: Option<&ConnectionId>, name| {
            change_connection(text, original, Some((None, &config(name))))
                .unwrap_err()
                .to_string()
        };
        assert!(error("{ \"connections\": [", None, "a").contains("has an error"));
        assert!(error(THREE, None, "a").contains("already"));
        assert!(error(THREE, Some(&id(None, "a")), "b").contains("already"));
        assert!(error(THREE, Some(&id(None, "z")), "z").contains("no longer"));
        assert!(!is_name_taken(
            &ConnectionsFile::parse(THREE).unwrap(),
            None,
            "a",
            Some(&id(None, "a"))
        ));
    }
}
