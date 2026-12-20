use agent_ui::claude_code_review::{
    ClaudeHookPhase, LocationRequest, handle_hook, open_locations,
};
use anyhow::{Context as _, Result};
use cli::{BridgeRequest, BridgeResponse, ClaudeHookInput, RequestedLocation, SkippedLocation};
use gpui::{AnyWindowHandle, App, AsyncApp, Entity, Task};
use smol::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::unix::{UnixListener, UnixStream},
};
use std::{
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
};
use terminal::ClaudeBridgeEnvironment;
use util::ResultExt as _;
use workspace::{MultiWorkspace, Workspace};

const MAX_REQUEST_BYTES: u64 = 1 << 20;
const MAX_SOCKET_PATH_BYTES: usize = 100;

/// Starts the per-process socket that terminals reach through the bundled CLI
/// (`hook` and `open-locations`), and tells new terminals where to find it.
pub fn init(cx: &mut App) {
    let executable = match util::get_zed_cli_path() {
        Ok(executable) => executable,
        Err(error) => {
            log::warn!("Claude Code bridge disabled, no CLI binary: {error:#}");
            return;
        }
    };
    let socket = paths::temp_dir().join(format!("zed-claude-{}.sock", std::process::id()));
    if socket.as_os_str().len() > MAX_SOCKET_PATH_BYTES {
        log::warn!(
            "Claude Code bridge disabled, socket path is too long: {}",
            socket.display()
        );
        return;
    }
    let listener = match bind_socket(&socket) {
        Ok(listener) => listener,
        Err(error) => {
            log::warn!("Claude Code bridge disabled: {error:#}");
            return;
        }
    };

    terminal::set_claude_bridge_environment(
        ClaudeBridgeEnvironment {
            executable,
            socket: socket.clone(),
        },
        cx,
    );
    cx.on_app_quit({
        let socket = socket.clone();
        move |_| {
            std::fs::remove_file(&socket).log_err();
            async {}
        }
    })
    .detach();
    cx.spawn(async move |cx| accept_connections(listener, cx).await)
        .detach();
}

fn bind_socket(socket: &Path) -> Result<UnixListener> {
    if let Some(directory) = socket.parent() {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
    }
    if socket.exists() {
        std::fs::remove_file(socket)
            .with_context(|| format!("removing stale {}", socket.display()))?;
    }
    let listener = UnixListener::bind(socket)
        .with_context(|| format!("binding {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restricting {}", socket.display()))?;
    Ok(listener)
}

async fn accept_connections(listener: UnixListener, cx: &mut AsyncApp) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                cx.spawn(async move |cx| {
                    serve_connection(stream, cx).await.log_err();
                })
                .detach();
            }
            Err(error) => {
                log::error!("Claude Code bridge stopped accepting connections: {error}");
                break;
            }
        }
    }
}

async fn serve_connection(mut stream: UnixStream, cx: &mut AsyncApp) -> Result<()> {
    let mut line = String::new();
    BufReader::new(stream.clone().take(MAX_REQUEST_BYTES))
        .read_line(&mut line)
        .await
        .context("reading the request")?;

    let response = match serde_json::from_str::<BridgeRequest>(&line) {
        Ok(request) => cx.update(|cx| dispatch(request, cx)).await,
        Err(error) => BridgeResponse::failure(format!("invalid request: {error}")),
    };

    let mut payload = serde_json::to_vec(&response).context("serializing the response")?;
    payload.push(b'\n');
    stream
        .write_all(&payload)
        .await
        .context("writing the response")?;
    stream.flush().await.context("flushing the response")?;
    Ok(())
}

fn dispatch(request: BridgeRequest, cx: &mut App) -> Task<BridgeResponse> {
    match request {
        BridgeRequest::Hook { project_id, input } => dispatch_hook(project_id, input, cx),
        BridgeRequest::OpenLocations {
            project_id,
            cwd,
            title,
            locations,
        } => Task::ready(dispatch_open_locations(
            project_id, cwd, title, locations, cx,
        )),
    }
}

fn dispatch_hook(
    project_id: Option<u64>,
    input: ClaudeHookInput,
    cx: &mut App,
) -> Task<BridgeResponse> {
    let Some(phase) = ClaudeHookPhase::from_event_name(&input.hook_event_name) else {
        return Task::ready(BridgeResponse::success("ignored hook event"));
    };
    let Some(file_path) = input.file_path() else {
        return Task::ready(BridgeResponse::success("hook input has no file path"));
    };
    let abs_path = hook_absolute_path(file_path, input.cwd.as_deref());
    let Some((window, workspace)) =
        find_workspace(project_id, input.cwd.as_deref().map(Path::new), cx)
    else {
        return Task::ready(BridgeResponse::failure(
            "no Zed workspace belongs to this terminal",
        ));
    };

    let task = handle_hook(workspace, window, phase, abs_path, cx);
    cx.spawn(async move |_| match task.await {
        Ok(message) => BridgeResponse::success(message),
        Err(error) => BridgeResponse::failure(format!("{error:#}")),
    })
}

fn dispatch_open_locations(
    project_id: Option<u64>,
    cwd: PathBuf,
    title: String,
    locations: Vec<RequestedLocation>,
    cx: &mut App,
) -> BridgeResponse {
    let Some((window, workspace)) = find_workspace(project_id, Some(&cwd), cx) else {
        return BridgeResponse::failure("no Zed workspace belongs to this terminal");
    };
    let requested = locations
        .into_iter()
        .map(|location| LocationRequest {
            path: location.path,
            start_line: location.start_line,
            end_line: location.end_line,
        })
        .collect();
    let outcome = open_locations(workspace, window, &cwd, title.clone(), requested, cx);

    let message = if outcome.opened.is_empty() {
        "No locations could be opened".to_string()
    } else {
        format!("Opened {} location(s) in Zed: {title}", outcome.opened.len())
    };
    BridgeResponse {
        ok: !outcome.opened.is_empty(),
        message,
        opened: outcome.opened,
        skipped: outcome
            .skipped
            .into_iter()
            .map(|(location, reason)| SkippedLocation { location, reason })
            .collect(),
    }
}

fn hook_absolute_path(file_path: &str, cwd: Option<&str>) -> PathBuf {
    let path = Path::new(file_path);
    match cwd {
        Some(cwd) if path.is_relative() => Path::new(cwd).join(path),
        _ => path.to_path_buf(),
    }
}

/// Finds the workspace that owns the terminal, by the project id the terminal
/// was started with, or else by the worktree containing `cwd`.
fn find_workspace(
    project_id: Option<u64>,
    cwd: Option<&Path>,
    cx: &App,
) -> Option<(AnyWindowHandle, Entity<Workspace>)> {
    let mut matching_cwd = None;
    for window in cx.windows() {
        let Some(handle) = window.downcast::<MultiWorkspace>() else {
            continue;
        };
        let Ok(multi_workspace) = handle.read(cx) else {
            continue;
        };
        for workspace in multi_workspace.workspaces() {
            let project = workspace.read(cx).project();
            if project_id == Some(project.entity_id().as_u64()) {
                return Some((window, workspace.clone()));
            }
            if matching_cwd.is_none()
                && cwd.is_some_and(|cwd| {
                    project
                        .read(cx)
                        .visible_worktrees(cx)
                        .any(|worktree| cwd.starts_with(worktree.read(cx).abs_path()))
                })
            {
                matching_cwd = Some((window, workspace.clone()));
            }
        }
    }
    matching_cwd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hook_absolute_path() {
        assert_eq!(
            hook_absolute_path("/repo/src/lib.rs", Some("/repo")),
            PathBuf::from("/repo/src/lib.rs")
        );
        assert_eq!(
            hook_absolute_path("src/lib.rs", Some("/repo")),
            PathBuf::from("/repo/src/lib.rs")
        );
        assert_eq!(
            hook_absolute_path("src/lib.rs", None),
            PathBuf::from("src/lib.rs")
        );
    }
}
