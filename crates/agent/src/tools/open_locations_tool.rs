use std::collections::BTreeSet;
use std::fmt::Write;
use std::path::PathBuf;
use std::sync::Arc;

use crate::{AgentTool, ToolCallEventStream, ToolInput};
use agent_client_protocol::v2::schema as acp;
use gpui::{App, Entity, SharedString, Task};
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Key under which the validated locations are attached to the tool call metadata so the UI can
/// open them in a multibuffer once the tool call completes.
pub const OPEN_LOCATIONS_META_KEY: &str = "open_locations";

/// Opens a list of code locations in the editor as a single multibuffer of excerpts, so the user can jump through them.
///
/// Use this when the user asks you to find, locate, or list places in the code (usages, call sites, definitions, matches of a pattern, and so on). First find the locations with grep, find_references, or similar, then call this tool with the results. Do not repeat the full list in your reply afterwards; summarize briefly instead.
///
/// Invalid locations are reported individually and do not prevent the valid ones from opening.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct OpenLocationsToolInput {
    /// A short title for the results, shown as the multibuffer tab title (e.g. "Callers of fetch_user").
    pub title: String,
    /// The locations to open.
    pub locations: Vec<LocationInput>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct LocationInput {
    /// The path of the file, relative to a project root (e.g. "crates/editor/src/editor.rs") or absolute.
    pub path: String,
    /// The 1-based first line of the excerpt.
    pub start_line: u32,
    /// The 1-based last line of the excerpt, inclusive. Defaults to `start_line`.
    #[serde(default)]
    pub end_line: Option<u32>,
    /// An optional short note about why this location matters.
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenLocationsMeta {
    pub title: String,
    pub locations: Vec<OpenLocation>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenLocation {
    pub abs_path: PathBuf,
    /// 1-based, inclusive.
    pub start_line: u32,
    /// 1-based, inclusive.
    pub end_line: u32,
    pub label: Option<String>,
}

impl OpenLocationsMeta {
    pub fn from_meta(meta: &Option<acp::Meta>) -> Option<Self> {
        let value = meta.as_ref()?.get(OPEN_LOCATIONS_META_KEY)?;
        serde_json::from_value(value.clone()).ok()
    }

    fn to_meta(&self) -> Option<acp::Meta> {
        let value = serde_json::to_value(self).ok()?;
        let mut meta = acp::Meta::new();
        meta.insert(OPEN_LOCATIONS_META_KEY.to_string(), value);
        Some(meta)
    }
}

pub struct OpenLocationsTool {
    project: Entity<Project>,
}

impl OpenLocationsTool {
    pub fn new(project: Entity<Project>) -> Self {
        Self { project }
    }
}

impl AgentTool for OpenLocationsTool {
    type Input = OpenLocationsToolInput;
    type Output = String;

    const NAME: &'static str = "open_locations";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Search
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        match input {
            Ok(input) => format!("Open locations: {}", input.title).into(),
            Err(_) => "Open locations".into(),
        }
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<String, String>> {
        let project = self.project.clone();
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|error| format!("Failed to receive tool input: {error}"))?;

            let mut opened = Vec::new();
            let mut problems = Vec::new();

            for requested in &input.locations {
                let end_line = requested.end_line.unwrap_or(requested.start_line);
                if requested.start_line == 0 || end_line < requested.start_line {
                    problems.push(format!(
                        "{}: invalid line range {}-{} (lines are 1-based and end_line must be >= start_line)",
                        requested.path, requested.start_line, end_line
                    ));
                    continue;
                }

                let open_task = project.update(cx, |project, cx| {
                    let project_path = project.find_project_path(&requested.path, cx)?;
                    let abs_path = project.absolute_path(&project_path, cx)?;
                    Some((abs_path, project.open_buffer(project_path, cx)))
                });
                let Some((abs_path, open_task)) = open_task else {
                    problems.push(format!("{}: path not found in project", requested.path));
                    continue;
                };
                let buffer = match open_task.await {
                    Ok(buffer) => buffer,
                    Err(error) => {
                        problems.push(format!("{}: could not open file ({error})", requested.path));
                        continue;
                    }
                };

                let line_count = buffer.read_with(cx, |buffer, _| buffer.max_point().row + 1);
                if requested.start_line > line_count {
                    problems.push(format!(
                        "{}: start_line {} is past the end of the file ({} lines)",
                        requested.path, requested.start_line, line_count
                    ));
                    continue;
                }

                opened.push(OpenLocation {
                    abs_path,
                    start_line: requested.start_line,
                    end_line: end_line.min(line_count),
                    label: requested.label.clone(),
                });
            }

            let file_count = opened
                .iter()
                .map(|location| &location.abs_path)
                .collect::<BTreeSet<_>>()
                .len();

            if opened.is_empty() {
                let mut message = String::from("No locations were opened.");
                for problem in &problems {
                    write!(message, "\n- {problem}").ok();
                }
                return Err(message);
            }

            let summary = format!(
                "Opened {} {} in {} {}",
                opened.len(),
                if opened.len() == 1 { "location" } else { "locations" },
                file_count,
                if file_count == 1 { "file" } else { "files" },
            );

            let content = opened
                .iter()
                .map(|location| {
                    let mut line = format!(
                        "{}:{}-{}",
                        location.abs_path.display(),
                        location.start_line,
                        location.end_line
                    );
                    if let Some(label) = &location.label {
                        write!(line, " {label}").ok();
                    }
                    acp::ToolCallContent::from(line)
                })
                .collect::<Vec<_>>();
            let meta = OpenLocationsMeta {
                title: input.title.clone(),
                locations: opened,
            }
            .to_meta();
            let title = format!("{summary}: {}", input.title);
            event_stream.update_fields(|update| {
                let update = update.title(title).content(content);
                match meta {
                    Some(meta) => update.meta(meta),
                    None => update,
                }
            });

            let mut output = summary;
            if !problems.is_empty() {
                write!(output, ". Skipped {} invalid:", problems.len()).ok();
                for problem in &problems {
                    write!(output, "\n- {problem}").ok();
                }
            }
            Ok(output)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    async fn run_tool(
        input: serde_json::Value,
        cx: &mut TestAppContext,
    ) -> (Result<String, String>, Option<OpenLocationsMeta>) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "a.rs": "one\ntwo\nthree\nfour\n",
                "b.rs": "alpha\nbeta\n",
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
        let tool = Arc::new(OpenLocationsTool::new(project));
        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let result = cx
            .update(|cx| tool.run(ToolInput::resolved(input), event_stream, cx))
            .await;
        let meta = if result.is_ok() {
            let update = receiver.expect_update_fields().await;
            OpenLocationsMeta::from_meta(&update.meta.clone().take())
        } else {
            None
        };
        (result, meta)
    }

    #[gpui::test]
    async fn test_valid_locations_produce_excerpts(cx: &mut TestAppContext) {
        let (result, meta) = run_tool(
            json!({
                "title": "Things",
                "locations": [
                    { "path": "root/a.rs", "start_line": 2, "end_line": 3, "label": "mid" },
                    { "path": "root/a.rs", "start_line": 1 },
                    { "path": "root/b.rs", "start_line": 2, "end_line": 50 },
                ]
            }),
            cx,
        )
        .await;
        assert_eq!(result.unwrap(), "Opened 3 locations in 2 files");
        let meta = meta.expect("meta attached");
        assert_eq!(meta.title, "Things");
        let lines = meta
            .locations
            .iter()
            .map(|location| (location.start_line, location.end_line))
            .collect::<Vec<_>>();
        assert_eq!(lines, vec![(2, 3), (1, 1), (2, 3)]);
        assert_eq!(meta.locations[0].label.as_deref(), Some("mid"));
        assert!(meta.locations[0].abs_path.ends_with("a.rs"));
    }

    #[gpui::test]
    async fn test_bad_locations_are_reported_individually(cx: &mut TestAppContext) {
        let (result, meta) = run_tool(
            json!({
                "title": "Mixed",
                "locations": [
                    { "path": "root/a.rs", "start_line": 1 },
                    { "path": "root/missing.rs", "start_line": 1 },
                    { "path": "root/a.rs", "start_line": 99 },
                    { "path": "root/a.rs", "start_line": 3, "end_line": 2 },
                ]
            }),
            cx,
        )
        .await;
        let output = result.unwrap();
        assert!(output.starts_with("Opened 1 location in 1 file. Skipped 3 invalid:"));
        assert!(output.contains("root/missing.rs: path not found"));
        assert!(output.contains("start_line 99 is past the end"));
        assert!(output.contains("invalid line range"));
        assert_eq!(meta.expect("meta attached").locations.len(), 1);
    }

    #[gpui::test]
    async fn test_all_invalid_is_an_error(cx: &mut TestAppContext) {
        let (result, _) = run_tool(
            json!({
                "title": "None",
                "locations": [{ "path": "nope.rs", "start_line": 1 }]
            }),
            cx,
        )
        .await;
        assert!(result.unwrap_err().starts_with("No locations were opened."));
    }
}
