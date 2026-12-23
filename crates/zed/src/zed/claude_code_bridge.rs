use agent_ui::claude_code_review::{
    ClaudeHookPhase, LocationRequest, handle_hook, open_locations,
};
use anyhow::{Context as _, Result};
use cli::{
    BridgeMessage, BridgeMessageToken, BridgeRequest, BridgeResponse, ClaudeHookInput,
    RequestedLocation, SkippedLocation, tokens_match,
};
use gpui::{AnyWindowHandle, App, AsyncApp, Entity, Task};
use smol::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpListener, TcpStream},
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use terminal::ClaudeBridgeEnvironment;
use util::ResultExt as _;
use uuid::Uuid;
use workspace::{MultiWorkspace, Workspace};

const MAX_REQUEST_BYTES: u64 = 1 << 20;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Starts the per-process loopback listener that terminals reach through the
/// bundled CLI (`hook` and `open-locations`), and tells new terminals where to
/// find it and which token to present.
pub fn init(cx: &mut App) {
    let executable = match util::get_zed_cli_path() {
        Ok(executable) => executable,
        Err(error) => {
            log::warn!("Claude Code bridge disabled, no CLI binary: {error:#}");
            return;
        }
    };
    let (listener, address) = match bind_listener() {
        Ok(bound) => bound,
        Err(error) => {
            log::warn!("Claude Code bridge disabled: {error:#}");
            return;
        }
    };
    let token = generate_token();

    terminal::set_claude_bridge_environment(
        ClaudeBridgeEnvironment {
            executable: PathBuf::from(executable_for_environment(&executable)),
            address: address.to_string(),
            token: token.clone(),
        },
        cx,
    );
    cx.spawn(async move |cx| accept_connections(listener, token, cx).await)
        .detach();
}

/// Binds an OS-assigned port on the loopback interface only.
fn bind_listener() -> Result<(TcpListener, SocketAddr)> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .context("binding the loopback listener")?;
    let address = listener
        .local_addr()
        .context("reading the listener address")?;
    let listener = TcpListener::try_from(listener).context("registering the listener")?;
    Ok((listener, address))
}

/// 244 bits from the operating system's CSPRNG, as hex.
fn generate_token() -> String {
    format!(
        "{}{}",
        Uuid::new_v4().as_simple(),
        Uuid::new_v4().as_simple()
    )
}

/// The CLI path as terminals see it: without the `\\?\` prefix that
/// `canonicalize` adds on Windows, and with forward slashes there, which cmd,
/// PowerShell and Git Bash all accept when the path is quoted.
fn executable_for_environment(executable: &Path) -> String {
    let executable = util::paths::SanitizedPath::new(executable)
        .as_path()
        .to_string_lossy()
        .into_owned();
    if cfg!(windows) {
        executable.replace('\\', "/")
    } else {
        executable
    }
}

async fn accept_connections(listener: TcpListener, token: String, cx: &mut AsyncApp) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let token = token.clone();
                cx.spawn(async move |cx| {
                    serve_connection(stream, &token, cx).await.log_err();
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

enum Authorized {
    Yes(BridgeRequest),
    No(BridgeResponse),
}

/// Checks the token before the request body is interpreted.
fn authorize(line: &str, expected_token: &str) -> Authorized {
    let provided = serde_json::from_str::<BridgeMessageToken>(line)
        .map(|message| message.token)
        .unwrap_or_default();
    if !tokens_match(expected_token, &provided) {
        return Authorized::No(BridgeResponse::failure("unauthorized"));
    }
    match serde_json::from_str::<BridgeMessage>(line) {
        Ok(message) => Authorized::Yes(message.request),
        Err(error) => Authorized::No(BridgeResponse::failure(format!(
            "invalid request: {error}"
        ))),
    }
}

async fn serve_connection(
    mut stream: TcpStream,
    expected_token: &str,
    cx: &mut AsyncApp,
) -> Result<()> {
    let mut line = String::new();
    let read = async {
        BufReader::new(stream.clone().take(MAX_REQUEST_BYTES))
            .read_line(&mut line)
            .await
            .context("reading the request")
    };
    let timeout = async {
        smol::Timer::after(REQUEST_READ_TIMEOUT).await;
        anyhow::bail!("timed out reading the request")
    };
    smol::future::or(read, timeout).await?;

    let response = match authorize(&line, expected_token) {
        Authorized::Yes(request) => cx.update(|cx| dispatch(request, cx)).await,
        Authorized::No(response) => response,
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
    terminal_view::claude_session_store::record_hook_event(project_id, &input, cx);
    let Some(phase) = ClaudeHookPhase::from_event_name(&input.hook_event_name) else {
        return Task::ready(BridgeResponse::success("recorded hook event"));
    };
    let Some(file_path) = input.file_path() else {
        return Task::ready(BridgeResponse::success("recorded hook event"));
    };
    let Some((window, workspace)) = find_workspace(project_id, input.cwd.as_deref(), cx) else {
        return Task::ready(BridgeResponse::failure(
            "no Zed workspace belongs to this terminal",
        ));
    };
    let project_is_local = workspace.read(cx).project().read(cx).is_local();
    let cwd = input
        .cwd
        .as_deref()
        .map(|cwd| terminal_path_to_project_path(cwd, project_is_local, cfg!(windows)));
    let file_path = terminal_path_to_project_path(file_path, project_is_local, cfg!(windows));
    let abs_path = hook_absolute_path(&file_path, cwd.as_deref());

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
    let Some((window, workspace)) =
        find_workspace(project_id, Some(&cwd.to_string_lossy()), cx)
    else {
        return BridgeResponse::failure("no Zed workspace belongs to this terminal");
    };
    let project_is_local = workspace.read(cx).project().read(cx).is_local();
    let cwd = terminal_path_to_project_path(&cwd.to_string_lossy(), project_is_local, cfg!(windows));
    let requested = locations
        .into_iter()
        .map(|location| LocationRequest {
            path: terminal_path_to_project_path(&location.path, project_is_local, cfg!(windows))
                .to_string_lossy()
                .into_owned(),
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

/// Terminals can report paths the project does not use itself. Claude Code in
/// WSL reports `/mnt/<drive>/...` for files that a local Windows project knows
/// as `<DRIVE>:/...`, and the Windows CLI reports the working directory of a
/// WSL shell as a `\\wsl.localhost\<distro>\...` path, which is `/...` to a
/// WSL remote project. Everything else is used as given.
fn terminal_path_to_project_path(
    raw: &str,
    project_is_local: bool,
    host_is_windows: bool,
) -> PathBuf {
    let translated = if !project_is_local {
        util::paths::wsl_unc_path_to_linux(raw)
    } else if host_is_windows {
        util::paths::wsl_mount_path_to_windows(raw)
    } else {
        None
    };
    PathBuf::from(translated.unwrap_or_else(|| raw.to_string()))
}

fn hook_absolute_path(file_path: &Path, cwd: Option<&Path>) -> PathBuf {
    match cwd {
        Some(cwd) if !file_path.has_root() && file_path.is_relative() => cwd.join(file_path),
        _ => file_path.to_path_buf(),
    }
}

/// Finds the workspace that owns the terminal, by the project id the terminal
/// was started with, or else by the worktree containing `cwd`.
fn find_workspace(
    project_id: Option<u64>,
    cwd: Option<&str>,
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
                    let project = project.read(cx);
                    let cwd = terminal_path_to_project_path(cwd, project.is_local(), cfg!(windows));
                    project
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
            hook_absolute_path(Path::new("/repo/src/lib.rs"), Some(Path::new("/repo"))),
            PathBuf::from("/repo/src/lib.rs")
        );
        assert_eq!(
            hook_absolute_path(Path::new("src/lib.rs"), Some(Path::new("/repo"))),
            PathBuf::from("/repo/src/lib.rs")
        );
        assert_eq!(
            hook_absolute_path(Path::new("src/lib.rs"), None),
            PathBuf::from("src/lib.rs")
        );
    }

    #[test]
    fn test_terminal_path_to_project_path() {
        assert_eq!(
            terminal_path_to_project_path("/mnt/c/Users/me/a.rs", true, true),
            PathBuf::from("C:/Users/me/a.rs")
        );
        assert_eq!(
            terminal_path_to_project_path("/mnt/D/work", true, true),
            PathBuf::from("D:/work")
        );
        assert_eq!(
            terminal_path_to_project_path("/mnt/c/Users/me/a.rs", true, false),
            PathBuf::from("/mnt/c/Users/me/a.rs")
        );
        assert_eq!(
            terminal_path_to_project_path("/home/me/a.rs", true, true),
            PathBuf::from("/home/me/a.rs")
        );
        assert_eq!(
            terminal_path_to_project_path("/mnt/c/Users/me/a.rs", false, true),
            PathBuf::from("/mnt/c/Users/me/a.rs")
        );
        assert_eq!(
            terminal_path_to_project_path(r"\\wsl.localhost\Ubuntu\home\me\proj", false, true),
            PathBuf::from("/home/me/proj")
        );
        assert_eq!(
            terminal_path_to_project_path("/home/me/proj/a.rs", false, true),
            PathBuf::from("/home/me/proj/a.rs")
        );
    }

    fn message_json(token: &str) -> String {
        serde_json::to_string(&BridgeMessage {
            token: token.to_string(),
            request: BridgeRequest::Hook {
                project_id: None,
                input: ClaudeHookInput::default(),
            },
        })
        .unwrap()
    }

    #[test]
    fn test_authorize_requires_matching_token() {
        assert!(matches!(
            authorize(&message_json("secret"), "secret"),
            Authorized::Yes(_)
        ));
        for line in [
            message_json("wrong"),
            message_json(""),
            r#"{"request":"hook","project_id":null,"input":{"hook_event_name":"Stop"}}"#.to_string(),
            "not json".to_string(),
        ] {
            match authorize(&line, "secret") {
                Authorized::No(response) => {
                    assert!(!response.ok);
                    assert_eq!(response.message, "unauthorized");
                }
                Authorized::Yes(_) => panic!("accepted {line:?}"),
            }
        }
    }

    #[test]
    fn test_generated_tokens_are_long_and_unique() {
        let first = generate_token();
        assert!(first.len() >= 32);
        assert_ne!(first, generate_token());
    }

    #[test]
    fn test_listener_binds_loopback() {
        let (_listener, address) = bind_listener().unwrap();
        assert!(address.ip().is_loopback());
        assert_ne!(address.port(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn test_executable_for_environment_on_windows() {
        assert_eq!(
            executable_for_environment(Path::new(r"\\?\C:\Users\me\AppData\Local\Zed\bin\zed.exe")),
            "C:/Users/me/AppData/Local/Zed/bin/zed.exe"
        );
    }
}
