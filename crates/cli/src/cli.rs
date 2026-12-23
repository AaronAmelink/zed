use std::path::PathBuf;

use anyhow::Result;
use collections::HashMap;
pub use ipc_channel::ipc;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct IpcHandshake {
    pub requests: ipc::IpcSender<CliRequest>,
    pub responses: ipc::IpcReceiver<CliResponse>,
}

/// Controls how CLI paths are opened — whether to reuse existing windows,
/// create new ones, or add to the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OpenBehavior {
    /// Consult the user's `cli_default_open_behavior` setting.
    #[default]
    Default,
    /// Always create a new window. No matching against existing worktrees.
    /// Corresponds to `zed -n`.
    AlwaysNew,
    /// Create a new window unless opening a subpath of an existing project.
    PreferNewWindow,
    /// Match broadly including subdirectories, and fall back to any existing
    /// window if no worktree matched. Corresponds to `zed -a`.
    Add,
    /// Open directories as a new workspace in the current Zed window's sidebar.
    /// Reuse existing windows for files in open worktrees.
    /// Corresponds to `zed -e`.
    ExistingWindow,
    /// New window for directories, reuse existing window for files in open
    /// worktrees. The classic pre-sidebar behavior.
    /// Corresponds to `zed --classic`.
    Classic,
    /// Replace the content of an existing window with a new workspace.
    /// Corresponds to `zed -r`.
    Reuse,
}

/// The setting-level enum for configuring default behavior. This only has
/// two values because the other modes are always explicitly requested via
/// CLI flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliBehaviorSetting {
    /// Open directories as a new workspace in the current Zed window's sidebar.
    ExistingWindow,
    /// Open paths in a new window unless they are subpaths of an existing project.
    NewWindow,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum CliRequest {
    Open {
        paths: Vec<String>,
        urls: Vec<String>,
        diff_paths: Vec<[String; 2]>,
        diff_all: bool,
        wsl: Option<String>,
        wait: bool,
        #[serde(default)]
        open_behavior: OpenBehavior,
        env: Option<HashMap<String, String>>,
        user_data_dir: Option<String>,
        dev_container: bool,
        #[serde(default)]
        cwd: Option<PathBuf>,
    },
    SetOpenBehavior {
        behavior: CliBehaviorSetting,
    },
    /// Print a diagnostic snapshot of the app's GPUI and platform state.
    DebugState,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum CliResponse {
    Ping,
    Stdout { message: String },
    Stderr { message: String },
    Exit { status: i32 },
    PromptOpenBehavior,
}

/// When Zed started not as an *.app but as a binary (e.g. local development),
/// there's a possibility to tell it to behave "regularly".
///
/// Note that in the main zed binary, this variable is unset after it's read for the first time,
/// therefore it should always be accessed through the `FORCE_CLI_MODE` static.
pub const FORCE_CLI_MODE_ENV_VAR_NAME: &str = "ZED_FORCE_CLI_MODE";

/// Abstracts the transport for sending CLI responses (Zed → CLI).
///
/// Production code uses `IpcSender<CliResponse>`. Tests can provide in-memory
/// implementations to avoid OS-level IPC.
pub trait CliResponseSink: Send + 'static {
    fn send(&self, response: CliResponse) -> Result<()>;
}

impl CliResponseSink for ipc::IpcSender<CliResponse> {
    fn send(&self, response: CliResponse) -> Result<()> {
        ipc::IpcSender::send(self, response).map_err(|error| anyhow::anyhow!("{error}"))
    }
}

/// Set in every local terminal to the executable that implements the Claude
/// Code `hook` and `open-locations` subcommands.
pub const CLAUDE_BRIDGE_EXECUTABLE_ENV_VAR_NAME: &str = "ZED_CUSTOM_CLAUDE";
/// Set in every local terminal to the `host:port` of the loopback listener of
/// the Zed process that spawned it.
pub const CLAUDE_BRIDGE_ADDRESS_ENV_VAR_NAME: &str = "ZED_CUSTOM_CLAUDE_ADDRESS";
/// Set in every local terminal to the secret that every bridge request must
/// carry.
pub const CLAUDE_BRIDGE_TOKEN_ENV_VAR_NAME: &str = "ZED_CUSTOM_CLAUDE_TOKEN";
/// Set in every local terminal to the id of the project that owns it.
pub const CLAUDE_BRIDGE_PROJECT_ENV_VAR_NAME: &str = "ZED_CUSTOM_CLAUDE_PROJECT";

/// The subset of the JSON that Claude Code writes to a hook's stdin which the
/// bridge needs. Unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ClaudeHookInput {
    pub hook_event_name: String,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_input: Option<ClaudeToolInput>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub tool_use_id: Option<String>,
    #[serde(default, deserialize_with = "text_or_none")]
    pub message: Option<String>,
    #[serde(default, deserialize_with = "text_or_none")]
    pub notification_type: Option<String>,
    #[serde(default, deserialize_with = "text_or_none")]
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ClaudeToolInput {
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default, deserialize_with = "text_or_none")]
    pub command: Option<String>,
    #[serde(default, deserialize_with = "text_or_none")]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "text_or_none")]
    pub pattern: Option<String>,
    #[serde(default, deserialize_with = "text_or_none")]
    pub url: Option<String>,
    #[serde(default, deserialize_with = "text_or_none")]
    pub prompt: Option<String>,
}

/// Zed shows only the start of these texts, and a request has a size limit.
const MAX_HOOK_TEXT_CHARACTERS: usize = 500;

/// Other tools may use these names for values that are not text, which must
/// not make the whole event unreadable.
fn text_or_none<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(text) => {
            Some(text.chars().take(MAX_HOOK_TEXT_CHARACTERS).collect())
        }
        _ => None,
    })
}

impl ClaudeHookInput {
    pub fn parse(json: &str) -> Result<Self> {
        serde_json::from_str(json).map_err(|error| anyhow::anyhow!("invalid hook input: {error}"))
    }

    pub fn file_path(&self) -> Option<&str> {
        self.tool_input.as_ref()?.file_path.as_deref()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestedLocation {
    pub path: String,
    /// 1-based.
    pub start_line: u32,
    /// 1-based, inclusive.
    pub end_line: u32,
}

impl RequestedLocation {
    /// Parses `path`, `path:LINE` and `path:START-END`. The suffix is taken
    /// from the right and must be numeric, so a Windows drive letter such as
    /// `C:\repo\a.rs` is never mistaken for a line suffix.
    pub fn parse(argument: &str) -> Result<Self> {
        let (path, start_line, end_line) = match argument.rsplit_once(':') {
            Some((path, range)) if !path.is_empty() => match parse_line_range(range) {
                Some((start_line, end_line)) => (path, start_line, end_line),
                None => (argument, 1, 1),
            },
            _ => (argument, 1, 1),
        };
        anyhow::ensure!(!path.is_empty(), "empty location");
        anyhow::ensure!(
            start_line >= 1 && end_line >= start_line,
            "invalid line range in {argument:?}: lines are 1-based and the end must not precede the start"
        );
        Ok(Self {
            path: path.to_string(),
            start_line,
            end_line,
        })
    }
}

fn parse_line_range(range: &str) -> Option<(u32, u32)> {
    match range.split_once('-') {
        Some((start, end)) => Some((start.parse().ok()?, end.parse().ok()?)),
        None => {
            let line = range.parse().ok()?;
            Some((line, line))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum BridgeRequest {
    Hook {
        project_id: Option<u64>,
        input: ClaudeHookInput,
    },
    OpenLocations {
        project_id: Option<u64>,
        cwd: PathBuf,
        title: String,
        locations: Vec<RequestedLocation>,
    },
}

/// What the client sends on the wire: the request plus the shared secret.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BridgeMessage {
    pub token: String,
    #[serde(flatten)]
    pub request: BridgeRequest,
}

/// The part of a message that is read before anything else is trusted.
#[derive(Debug, Deserialize)]
pub struct BridgeMessageToken {
    #[serde(default)]
    pub token: String,
}

/// Compares two secrets without stopping at the first difference.
pub fn tokens_match(expected: &str, provided: &str) -> bool {
    let expected = expected.as_bytes();
    let provided = provided.as_bytes();
    let mut difference = (expected.len() ^ provided.len()) as u64;
    for index in 0..expected.len() {
        let provided_byte = provided.get(index).copied().unwrap_or(0);
        difference |= u64::from(expected[index] ^ provided_byte);
    }
    difference == 0
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SkippedLocation {
    pub location: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BridgeResponse {
    pub ok: bool,
    pub message: String,
    #[serde(default)]
    pub opened: Vec<String>,
    #[serde(default)]
    pub skipped: Vec<SkippedLocation>,
}

impl BridgeResponse {
    pub fn success(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            ..Self::default()
        }
    }

    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod claude_bridge_tests {
    use super::*;

    #[test]
    fn test_parse_hook_input() {
        let input = ClaudeHookInput::parse(
            r#"{"session_id":"s1","hook_event_name":"PreToolUse","tool_name":"Edit",
                "tool_input":{"file_path":"/repo/src/lib.rs","old_string":"a","new_string":"b"},
                "cwd":"/repo","tool_use_id":"toolu_1","transcript_path":"/x"}"#,
        )
        .unwrap();
        assert_eq!(input.hook_event_name, "PreToolUse");
        assert_eq!(input.tool_name.as_deref(), Some("Edit"));
        assert_eq!(input.file_path(), Some("/repo/src/lib.rs"));
        assert_eq!(input.cwd.as_deref(), Some("/repo"));
        assert_eq!(input.tool_use_id.as_deref(), Some("toolu_1"));

        let without_path = ClaudeHookInput::parse(r#"{"hook_event_name":"PostToolUse"}"#).unwrap();
        assert_eq!(without_path.file_path(), None);

        assert!(ClaudeHookInput::parse("not json").is_err());
        assert!(ClaudeHookInput::parse(r#"{"tool_name":"Edit"}"#).is_err());
    }

    #[test]
    fn test_parse_hook_input_texts() {
        let long = "x".repeat(2000);
        let input = ClaudeHookInput::parse(&format!(
            r#"{{"hook_event_name":"Notification","message":"{long}","notification_type":"idle_prompt",
                "prompt":"hi","tool_input":{{"command":["a"],"url":"u","pattern":"p",
                "description":"d","prompt":7}}}}"#
        ))
        .unwrap();
        assert_eq!(input.message.map(|message| message.len()), Some(500));
        assert_eq!(input.notification_type.as_deref(), Some("idle_prompt"));
        assert_eq!(input.prompt.as_deref(), Some("hi"));
        let tool_input = input.tool_input.unwrap();
        assert_eq!(tool_input.command, None);
        assert_eq!(tool_input.prompt, None);
        assert_eq!(tool_input.url.as_deref(), Some("u"));
        assert_eq!(tool_input.pattern.as_deref(), Some("p"));
        assert_eq!(tool_input.description.as_deref(), Some("d"));
    }

    #[test]
    fn test_parse_requested_location() {
        let location = |path: &str, start_line, end_line| RequestedLocation {
            path: path.to_string(),
            start_line,
            end_line,
        };
        assert_eq!(
            RequestedLocation::parse("a/b.rs:10-42").unwrap(),
            location("a/b.rs", 10, 42)
        );
        assert_eq!(
            RequestedLocation::parse("b.rs:7").unwrap(),
            location("b.rs", 7, 7)
        );
        assert_eq!(
            RequestedLocation::parse("b.rs").unwrap(),
            location("b.rs", 1, 1)
        );
        assert_eq!(
            RequestedLocation::parse("C:\\repo\\b.rs:3").unwrap(),
            location("C:\\repo\\b.rs", 3, 3)
        );
        assert_eq!(
            RequestedLocation::parse("C:\\repo\\a.rs:10-20").unwrap(),
            location("C:\\repo\\a.rs", 10, 20)
        );
        assert_eq!(
            RequestedLocation::parse("C:/repo/a.rs:10").unwrap(),
            location("C:/repo/a.rs", 10, 10)
        );
        assert_eq!(
            RequestedLocation::parse("C:\\repo\\a.rs").unwrap(),
            location("C:\\repo\\a.rs", 1, 1)
        );
        assert_eq!(
            RequestedLocation::parse("C:/repo/a.rs").unwrap(),
            location("C:/repo/a.rs", 1, 1)
        );
        assert!(RequestedLocation::parse("b.rs:0").is_err());
        assert!(RequestedLocation::parse("b.rs:9-3").is_err());
        assert!(RequestedLocation::parse("").is_err());
    }

    #[test]
    fn test_tokens_match() {
        assert!(tokens_match("secret", "secret"));
        assert!(!tokens_match("secret", "secreT"));
        assert!(!tokens_match("secret", "secre"));
        assert!(!tokens_match("secret", "secret2"));
        assert!(!tokens_match("secret", ""));
    }

    #[test]
    fn test_bridge_message_carries_token() {
        let message = BridgeMessage {
            token: "abc".into(),
            request: BridgeRequest::Hook {
                project_id: None,
                input: ClaudeHookInput::default(),
            },
        };
        let json = serde_json::to_string(&message).unwrap();
        let token: BridgeMessageToken = serde_json::from_str(&json).unwrap();
        assert_eq!(token.token, "abc");
        assert_eq!(serde_json::from_str::<BridgeMessage>(&json).unwrap(), message);

        let without_token: BridgeMessageToken = serde_json::from_str(r#"{"request":"hook"}"#).unwrap();
        assert!(!tokens_match("abc", &without_token.token));
    }

    #[test]
    fn test_bridge_request_round_trip() {
        let request = BridgeRequest::OpenLocations {
            project_id: Some(4),
            cwd: PathBuf::from("/repo"),
            title: "Callers".into(),
            locations: vec![RequestedLocation::parse("a.rs:1-2").unwrap()],
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(serde_json::from_str::<BridgeRequest>(&json).unwrap(), request);
    }
}
