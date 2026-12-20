use acp_thread::{AcpThread, AcpThreadEvent, AgentThreadEntry, ToolCallStatus};
use agent::{OpenLocationsMeta, OpenLocationsTool};
use agent::AgentTool as _;
use agent_client_protocol::v2::schema as acp_v2;
use collections::HashSet;
use editor::{Editor, MultibufferSelectionMode};
use gpui::{App, Entity, Global, WeakEntity, Window};
use language::Buffer;
use text::Point;
use util::ResultExt as _;
use workspace::Workspace;

#[derive(Default)]
struct RunningOpenLocationsCalls(HashSet<acp_v2::ToolCallId>);

impl Global for RunningOpenLocationsCalls {}

/// Opens the locations from an `open_locations` tool call as a multibuffer once it completes.
/// Only calls observed while still running are opened, so reloading a stored thread does not
/// reopen old results.
pub(crate) fn handle_thread_event(
    workspace: &WeakEntity<Workspace>,
    thread: &Entity<AcpThread>,
    event: &AcpThreadEvent,
    window: &mut Window,
    cx: &mut App,
) {
    let index = match event {
        AcpThreadEvent::NewEntry => match thread.read(cx).entries().len().checked_sub(1) {
            Some(index) => index,
            None => return,
        },
        AcpThreadEvent::EntryUpdated(index) => *index,
        _ => return,
    };

    let Some(AgentThreadEntry::ToolCall(tool_call)) = thread.read(cx).entries().get(index) else {
        return;
    };
    if tool_call.tool_name.as_deref() != Some(OpenLocationsTool::NAME) {
        return;
    }
    let call_id = tool_call.id.clone();
    let status = tool_call.status();
    let meta = OpenLocationsMeta::from_meta(&tool_call.meta);

    if !cx.has_global::<RunningOpenLocationsCalls>() {
        cx.set_global(RunningOpenLocationsCalls::default());
    }
    let running = &mut cx.global_mut::<RunningOpenLocationsCalls>().0;
    match status {
        ToolCallStatus::Pending | ToolCallStatus::InProgress => {
            running.insert(call_id);
        }
        ToolCallStatus::Completed => {
            if running.remove(&call_id)
                && let Some(meta) = meta
            {
                open_in_multibuffer(workspace, meta, window, cx);
            }
        }
        _ => {
            running.remove(&call_id);
        }
    }
}

pub(crate) fn open_in_multibuffer(
    workspace: &WeakEntity<Workspace>,
    meta: OpenLocationsMeta,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    let project = workspace.read(cx).project().clone();

    let buffer_tasks = meta
        .locations
        .iter()
        .map(|location| {
            project.update(cx, |project, cx| {
                let project_path = project.find_project_path(&location.abs_path, cx)?;
                Some(project.open_buffer(project_path, cx))
            })
        })
        .collect::<Vec<_>>();

    window
        .spawn(cx, async move |cx| {
            let mut locations: std::collections::HashMap<Entity<Buffer>, Vec<std::ops::Range<Point>>> =
                std::collections::HashMap::default();
            for (location, task) in meta.locations.iter().zip(buffer_tasks) {
                let Some(task) = task else { continue };
                let Some(buffer) = task.await.log_err() else {
                    continue;
                };
                let max_row = buffer.read_with(cx, |buffer, _| buffer.max_point().row);
                let start_row = location.start_line.saturating_sub(1).min(max_row);
                let end_row = location.end_line.saturating_sub(1).clamp(start_row, max_row);
                let end_column = buffer.read_with(cx, |buffer, _| buffer.line_len(end_row));
                locations
                    .entry(buffer)
                    .or_default()
                    .push(Point::new(start_row, 0)..Point::new(end_row, end_column));
            }
            if locations.is_empty() {
                return;
            }
            workspace
                .update_in(cx, |workspace, window, cx| {
                    Editor::open_locations_in_multibuffer(
                        workspace,
                        locations,
                        meta.title,
                        false,
                        false,
                        MultibufferSelectionMode::First,
                        window,
                        cx,
                    );
                })
                .log_err();
        })
        .detach();
}
