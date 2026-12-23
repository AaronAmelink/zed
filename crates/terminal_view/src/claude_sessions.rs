//! What is known about running Claude Code sessions, and how the three sources
//! of it are merged: `claude agents --json`, terminals, and hook events.

use crate::claude_code::{ClaudeState, without_control_characters};
use cli::ClaudeHookInput;
use gpui::EntityId;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    time::Instant,
};

const MAX_TEXT_CHARACTERS: usize = 200;
const MAX_HOOK_SESSIONS: usize = 200;
const MAX_PENDING_TOOLS: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Host {
    Local,
    /// `RemoteConnectionOptions::host_key`.
    Remote(String),
}

/// Text from hooks and from `claude` is untrusted.
pub(crate) fn clean_text(text: &str) -> Option<String> {
    let cleaned = without_control_characters(text)
        .trim()
        .chars()
        .take(MAX_TEXT_CHARACTERS)
        .collect::<String>();
    (!cleaned.is_empty()).then_some(cleaned)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionKind {
    Interactive,
    Background,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListedSession {
    pub session_id: String,
    /// The id `claude attach` takes.
    pub attach_id: Option<String>,
    pub cwd: Option<String>,
    pub kind: SessionKind,
    pub started_at: Option<u64>,
    pub name: Option<String>,
    pub state: ClaudeState,
    pub unknown_status: Option<String>,
}

/// Reads the output of `claude agents --json`, which shell startup files may
/// have preceded with output of their own.
pub(crate) fn parse_agents_output(output: &str) -> Option<Vec<ListedSession>> {
    let mut line_start = 0;
    for line in output.split_inclusive('\n') {
        if line.starts_with('[') {
            let entries = serde_json::Deserializer::from_str(&output[line_start..])
                .into_iter::<Vec<serde_json::Map<String, Value>>>()
                .next();
            if let Some(Ok(entries)) = entries {
                return Some(entries.iter().filter_map(listed_session).collect());
            }
        }
        line_start += line.len();
    }
    None
}

fn listed_session(entry: &serde_json::Map<String, Value>) -> Option<ListedSession> {
    let text = |key: &str| entry.get(key).and_then(Value::as_str).and_then(clean_text);
    let kind = match text("kind").as_deref() {
        Some("background") => SessionKind::Background,
        _ => SessionKind::Interactive,
    };
    let status = text("status");
    let (state, unknown_status) = match kind {
        SessionKind::Interactive => match status.as_deref() {
            Some("busy") => (ClaudeState::Working, None),
            Some("waiting") => (ClaudeState::NeedsAttention, None),
            Some("idle") | None => (ClaudeState::Idle, None),
            Some(_) => (ClaudeState::Idle, status),
        },
        SessionKind::Background => {
            let state = text("state").or(status);
            match state.as_deref() {
                Some("blocked") => (ClaudeState::NeedsAttention, None),
                Some("working" | "running" | "busy") => (ClaudeState::Working, None),
                Some("idle") | None => (ClaudeState::Idle, None),
                Some(_) => (ClaudeState::Idle, state),
            }
        }
    };
    Some(ListedSession {
        session_id: text("sessionId")?,
        attach_id: text("id").filter(|id| is_safe_argument(id)),
        cwd: text("cwd"),
        kind,
        started_at: entry.get("startedAt").and_then(Value::as_u64),
        name: text("name"),
        state,
        unknown_status,
    })
}

/// Whether an id can be an argument of a command that runs in a shell.
fn is_safe_argument(argument: &str) -> bool {
    !argument.starts_with('-')
        && argument
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_".contains(character))
}

#[derive(Clone, Debug)]
struct PendingTool {
    tool_use_id: Option<String>,
    name: String,
    description: String,
}

#[derive(Clone, Debug)]
pub(crate) struct HookSession {
    pub host: Option<Host>,
    pub cwd: Option<String>,
    pub last_event: Instant,
    pub first_seen: u64,
    working: bool,
    pending_tools: Vec<PendingTool>,
    notification: Option<String>,
    prompt: Option<String>,
    ended: bool,
}

/// The hook events received so far, by session. Receiving an event twice has
/// the same effect as receiving it once.
#[derive(Default)]
pub(crate) struct HookLog {
    sessions: HashMap<String, HookSession>,
    /// The zed-custom plugin only sends edits, so these events show that the
    /// user added hooks of their own.
    pub has_reported_turns: bool,
}

impl HookLog {
    pub fn record(
        &mut self,
        input: &ClaudeHookInput,
        host: Option<Host>,
        now: Instant,
        now_milliseconds: u64,
    ) {
        let event = input.hook_event_name.as_str();
        if matches!(event, "Notification" | "UserPromptSubmit" | "Stop") {
            self.has_reported_turns = true;
        }
        let Some(session_id) = input.session_id.as_deref().and_then(clean_text) else {
            return;
        };
        if !self.sessions.contains_key(&session_id) && self.sessions.len() >= MAX_HOOK_SESSIONS {
            let oldest = self
                .sessions
                .iter()
                .min_by_key(|(_, session)| session.last_event)
                .map(|(session_id, _)| session_id.clone());
            if let Some(oldest) = oldest {
                self.sessions.remove(&oldest);
            }
        }
        let session = self
            .sessions
            .entry(session_id)
            .or_insert_with(|| HookSession {
                host: None,
                cwd: None,
                last_event: now,
                first_seen: now_milliseconds,
                working: false,
                pending_tools: Vec::new(),
                notification: None,
                prompt: None,
                ended: false,
            });
        session.last_event = now;
        session.ended = false;
        session.host = host.or(session.host.take());
        session.cwd = input
            .cwd
            .as_deref()
            .and_then(clean_text)
            .or(session.cwd.take());
        session.notification = None;

        let tool_name = input.tool_name.as_deref().and_then(clean_text);
        let tool_use_id = input.tool_use_id.as_deref().and_then(clean_text);
        match event {
            "SessionStart" | "Stop" => {
                session.working = false;
                session.pending_tools.clear();
            }
            "SessionEnd" => session.ended = true,
            "UserPromptSubmit" => {
                session.working = true;
                session.pending_tools.clear();
                session.prompt = input.prompt.as_deref().and_then(clean_text);
            }
            "PreToolUse" => {
                session.working = true;
                if let Some(name) = tool_name {
                    let description = describe_tool(&name, input, session.cwd.as_deref());
                    session
                        .pending_tools
                        .retain(|tool| tool_use_id.is_none() || tool.tool_use_id != tool_use_id);
                    session.pending_tools.push(PendingTool {
                        tool_use_id,
                        name,
                        description,
                    });
                    if session.pending_tools.len() > MAX_PENDING_TOOLS {
                        session.pending_tools.remove(0);
                    }
                }
            }
            "PostToolUse" => {
                session.working = true;
                match tool_use_id {
                    Some(tool_use_id) => session
                        .pending_tools
                        .retain(|tool| tool.tool_use_id.as_ref() != Some(&tool_use_id)),
                    None => session
                        .pending_tools
                        .retain(|tool| Some(&tool.name) != tool_name.as_ref()),
                }
            }
            "Notification" => {
                // These report something that finished, not something to answer.
                let informational = matches!(
                    input.notification_type.as_deref(),
                    Some(
                        "auth_success"
                            | "elicitation_complete"
                            | "elicitation_response"
                            | "agent_completed"
                    )
                );
                if !informational {
                    session.notification = Some(
                        input
                            .message
                            .as_deref()
                            .and_then(clean_text)
                            .unwrap_or_else(|| WAITING_FOR_YOU.to_string()),
                    );
                }
            }
            _ => {}
        }
    }

    pub fn forget(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
    }

    /// Forgets the sessions of a host that a listing no longer contains,
    /// unless they reported something after the listing was requested.
    pub fn prune_unlisted(&mut self, host: &Host, listed: &[ListedSession], requested: Instant) {
        self.sessions.retain(|session_id, session| {
            session.host.as_ref() != Some(host)
                || session.last_event >= requested
                || listed.iter().any(|listed| &listed.session_id == session_id)
        });
    }
}

const WAITING_FOR_YOU: &str = "Waiting for you";

fn describe_tool(name: &str, input: &ClaudeHookInput, cwd: Option<&str>) -> String {
    let tool_input = input.tool_input.clone().unwrap_or_default();
    let detail = match name {
        "Bash" => tool_input.description.or(tool_input.command),
        "Edit" | "Write" | "MultiEdit" | "Read" | "NotebookEdit" => tool_input
            .file_path
            .map(|path| relative_to(&path, cwd).to_string()),
        "Grep" | "Glob" => tool_input.pattern,
        "WebFetch" => tool_input.url,
        "Task" | "Agent" => tool_input.description.or(tool_input.prompt),
        _ => None,
    };
    let described = match detail.as_deref().and_then(clean_text) {
        Some(detail) => format!("{name}: {detail}"),
        None => name.to_string(),
    };
    clean_text(&described).unwrap_or_default()
}

fn relative_to<'a>(path: &'a str, directory: Option<&str>) -> &'a str {
    directory
        .and_then(|directory| path.strip_prefix(without_trailing_separator(directory)))
        .and_then(|rest| rest.strip_prefix(['/', '\\']))
        .unwrap_or(path)
}

fn without_trailing_separator(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() { path } else { trimmed }
}

pub(crate) fn same_directory(first: &str, second: &str) -> bool {
    without_trailing_separator(first) == without_trailing_separator(second)
}

pub(crate) fn is_within(path: &str, directory: &str) -> bool {
    let directory = without_trailing_separator(directory);
    without_trailing_separator(path)
        .strip_prefix(directory)
        .is_some_and(|rest| {
            rest.is_empty() || rest.starts_with(['/', '\\']) || directory.ends_with(['/', '\\'])
        })
}

/// A terminal that may be running Claude Code.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeTerminal {
    pub id: EntityId,
    pub host: Host,
    /// The title without Claude Code's glyph.
    pub name: Option<String>,
    /// Only the title says that Claude Code runs here.
    pub title_only: bool,
    pub cwd: Option<String>,
    pub roots: Vec<String>,
    /// Set when Zed started this terminal with `claude attach`.
    pub attach_id: Option<String>,
    pub state: ClaudeState,
}

impl ClaudeTerminal {
    fn runs_in(&self, directory: &str) -> bool {
        self.cwd
            .iter()
            .chain(&self.roots)
            .any(|own| same_directory(own, directory))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Listing {
    pub sessions: Vec<ListedSession>,
    pub requested: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SessionKey {
    Session(Host, String),
    Terminal(EntityId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeSession {
    pub key: SessionKey,
    pub host: Host,
    pub name: String,
    pub state: ClaudeState,
    pub doing: String,
    pub folder: Option<String>,
    pub background: bool,
    pub attach_id: Option<String>,
    pub started_at: Option<u64>,
    pub terminal: Option<EntityId>,
}

/// A session as `claude` or its hooks know it, before a terminal is found.
struct Known<'a> {
    host: Host,
    session_id: &'a str,
    listed: Option<(&'a ListedSession, Instant)>,
    hook: Option<&'a HookSession>,
    terminal: Option<usize>,
}

impl Known<'_> {
    fn name(&self) -> Option<&str> {
        self.listed.and_then(|(listed, _)| listed.name.as_deref())
    }

    fn cwd(&self) -> Option<&str> {
        self.listed
            .and_then(|(listed, _)| listed.cwd.as_deref())
            .or_else(|| self.hook.and_then(|hook| hook.cwd.as_deref()))
    }

    fn kind(&self) -> SessionKind {
        self.listed
            .map_or(SessionKind::Interactive, |(listed, _)| listed.kind)
    }
}

pub(crate) fn merge(
    listings: &BTreeMap<Host, Listing>,
    hooks: &HookLog,
    terminals: &[ClaudeTerminal],
) -> Vec<ClaudeSession> {
    let mut known = Vec::new();
    for (host, listing) in listings {
        for listed in &listing.sessions {
            let hook = hooks.sessions.get(&listed.session_id);
            if hook.is_some_and(|hook| hook.ended) {
                continue;
            }
            known.push(Known {
                host: host.clone(),
                session_id: &listed.session_id,
                listed: Some((listed, listing.requested)),
                hook,
                terminal: None,
            });
        }
    }
    let mut unlisted = hooks
        .sessions
        .iter()
        .filter(|(session_id, hook)| {
            !hook.ended
                && !known
                    .iter()
                    .any(|known| known.session_id == session_id.as_str())
        })
        .filter_map(|(session_id, hook)| {
            Some(Known {
                host: hook.host.clone()?,
                session_id,
                listed: None,
                hook: Some(hook),
                terminal: None,
            })
        })
        .collect::<Vec<_>>();
    unlisted.sort_by(|first, second| first.session_id.cmp(second.session_id));
    known.append(&mut unlisted);

    // A title alone counts only if there is a session it could belong to.
    let counts = terminals
        .iter()
        .map(|terminal| {
            !terminal.title_only
                || known.iter().any(|known| {
                    known.host == terminal.host
                        && match known.name() {
                            Some(name) => terminal.name.as_deref() == Some(name),
                            // Hooks don't tell the name of a session.
                            None => known.cwd().is_some_and(|cwd| terminal.runs_in(cwd)),
                        }
                })
        })
        .collect::<Vec<_>>();
    let mut taken = vec![false; terminals.len()];
    let counted = |index: usize, taken: &[bool]| counts[index] && !taken[index];

    for session in &mut known {
        let Some((listed, _)) = session.listed else {
            continue;
        };
        let attached = terminals.iter().enumerate().find(|(index, terminal)| {
            !taken[*index]
                && terminal.host == session.host
                && terminal.attach_id.is_some()
                && terminal.attach_id == listed.attach_id
        });
        if let Some((index, _)) = attached {
            session.terminal = Some(index);
            taken[index] = true;
        }
    }

    for session_index in 0..known.len() {
        let session = &known[session_index];
        if session.terminal.is_some() {
            continue;
        }
        let Some(name) = session.name() else {
            continue;
        };
        let namesakes = known
            .iter()
            .filter(|other| other.host == session.host && other.name() == Some(name))
            .count();
        let mut matching = terminals.iter().enumerate().filter(|(index, terminal)| {
            counted(*index, &taken)
                && terminal.host == session.host
                && terminal.name.as_deref() == Some(name)
        });
        if namesakes == 1
            && let Some((index, _)) = matching.next()
            && matching.next().is_none()
        {
            known[session_index].terminal = Some(index);
            taken[index] = true;
        }
    }

    let could_run = |session: &Known, terminal: &ClaudeTerminal| {
        session.terminal.is_none()
            && session.kind() == SessionKind::Interactive
            && session.host == terminal.host
            && session.cwd().is_some_and(|cwd| terminal.runs_in(cwd))
    };
    let by_directory = terminals
        .iter()
        .enumerate()
        .filter(|(index, _)| counted(*index, &taken))
        .filter_map(|(index, terminal)| {
            let mut candidates = known
                .iter()
                .enumerate()
                .filter(|(_, session)| could_run(session, terminal));
            let (session_index, session) = candidates.next()?;
            if candidates.next().is_some() {
                return None;
            }
            let rivals = terminals
                .iter()
                .enumerate()
                .filter(|(other, terminal)| counted(*other, &taken) && could_run(session, terminal))
                .count();
            (rivals == 1).then_some((session_index, index))
        })
        .collect::<Vec<_>>();
    for (session_index, index) in by_directory {
        known[session_index].terminal = Some(index);
        taken[index] = true;
    }

    let mut merged = known
        .iter()
        .map(|session| {
            let terminal = session.terminal.map(|index| &terminals[index]);
            merged_session(session, terminal)
        })
        .collect::<Vec<_>>();
    merged.extend(
        terminals
            .iter()
            .enumerate()
            .filter(|(index, _)| counted(*index, &taken))
            .map(|(_, terminal)| terminal_session(terminal)),
    );
    merged
}

fn folder_name(path: &str) -> Option<&str> {
    path.rsplit(['/', '\\']).find(|part| !part.is_empty())
}

fn merged_session(session: &Known, terminal: Option<&ClaudeTerminal>) -> ClaudeSession {
    let listed = session.listed.map(|(listed, _)| listed);
    // A hook event after the listing was requested is newer than its status.
    let listed_state = session
        .listed
        .filter(|(_, requested)| session.hook.is_none_or(|hook| hook.last_event < *requested))
        .map(|(listed, _)| listed.state);
    let notification = session.hook.and_then(|hook| hook.notification.clone());
    let terminal_state = terminal.map(|terminal| terminal.state);
    let state = if listed_state == Some(ClaudeState::NeedsAttention)
        || notification.is_some()
        || terminal_state == Some(ClaudeState::NeedsAttention)
    {
        ClaudeState::NeedsAttention
    } else if listed_state == Some(ClaudeState::Working)
        || session.hook.is_some_and(|hook| hook.working)
        || terminal_state == Some(ClaudeState::Working)
    {
        ClaudeState::Working
    } else {
        ClaudeState::Idle
    };
    let prompt = session.hook.and_then(|hook| hook.prompt.clone());
    let doing = match state {
        ClaudeState::NeedsAttention => notification.unwrap_or_else(|| WAITING_FOR_YOU.into()),
        ClaudeState::Working => session
            .hook
            .and_then(|hook| hook.pending_tools.last())
            .map(|tool| tool.description.clone())
            .or_else(|| prompt.map(|prompt| format!("\"{prompt}\"")))
            .unwrap_or_else(|| "Working".into()),
        ClaudeState::Idle => listed
            .and_then(|listed| listed.unknown_status.clone())
            .or(prompt)
            .unwrap_or_else(|| "Idle".into()),
    };
    let folder = session
        .cwd()
        .map(str::to_string)
        .or_else(|| terminal.and_then(terminal_folder));
    let name = session
        .name()
        .map(str::to_string)
        .or_else(|| terminal.and_then(|terminal| terminal.name.clone()))
        .or_else(|| folder.as_deref().and_then(folder_name).map(str::to_string))
        .unwrap_or_else(|| "Claude Code".into());
    ClaudeSession {
        key: SessionKey::Session(session.host.clone(), session.session_id.to_string()),
        host: session.host.clone(),
        name,
        state,
        doing,
        folder,
        background: session.kind() == SessionKind::Background,
        attach_id: listed.and_then(|listed| listed.attach_id.clone()),
        started_at: listed
            .and_then(|listed| listed.started_at)
            .or_else(|| session.hook.map(|hook| hook.first_seen)),
        terminal: terminal.map(|terminal| terminal.id),
    }
}

fn terminal_folder(terminal: &ClaudeTerminal) -> Option<String> {
    terminal
        .cwd
        .clone()
        .or_else(|| terminal.roots.first().cloned())
}

fn terminal_session(terminal: &ClaudeTerminal) -> ClaudeSession {
    let folder = terminal_folder(terminal);
    let doing = match terminal.state {
        ClaudeState::NeedsAttention => WAITING_FOR_YOU,
        ClaudeState::Working => "Working",
        ClaudeState::Idle => "Idle",
    };
    ClaudeSession {
        key: SessionKey::Terminal(terminal.id),
        host: terminal.host.clone(),
        name: terminal
            .name
            .clone()
            .or_else(|| folder.as_deref().and_then(folder_name).map(str::to_string))
            .unwrap_or_else(|| "Claude Code".into()),
        state: terminal.state,
        doing: doing.into(),
        folder,
        background: false,
        attach_id: terminal.attach_id.clone(),
        started_at: None,
        terminal: Some(terminal.id),
    }
}

/// Whether a listing confirms that the session a terminal is titled after is
/// alive there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Liveness {
    Alive,
    Exited,
    Unknown,
}

/// `namesakes` is the number of terminals of the host titled `name`: with more
/// than one, the title doesn't tell which of them the session runs in.
pub(crate) fn liveness(
    sessions: &[ListedSession],
    name: &str,
    directories: &[String],
    namesakes: usize,
) -> Liveness {
    let mut named = sessions.iter().filter(|session| {
        session.kind == SessionKind::Interactive && session.name.as_deref() == Some(name)
    });
    let Some(session) = named.next() else {
        return Liveness::Exited;
    };
    let runs_here = session.cwd.as_deref().is_some_and(|cwd| {
        directories
            .iter()
            .any(|directory| is_within(cwd, directory))
    });
    if runs_here && named.next().is_none() && namesakes == 1 {
        Liveness::Alive
    } else {
        Liveness::Unknown
    }
}

#[cfg(test)]
#[path = "claude_sessions_tests.rs"]
mod tests;
