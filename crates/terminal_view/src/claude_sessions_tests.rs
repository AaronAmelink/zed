use super::*;
use cli::ClaudeToolInput;
use pretty_assertions::assert_eq;
use std::time::Duration;

const REAL_OUTPUT: &str = r#"[
  {"id":"a9f27b29","cwd":"/home/a/x","kind":"background","startedAt":1785594465780,"sessionId":"a9f2","name":"Deep dive","state":"blocked"},
  {"pid":3103,"cwd":"/home/a/zed","kind":"interactive","startedAt":1798000192156,"sessionId":"03f7","name":"Zed file slots","status":"busy"}
]
"#;

fn listed(session_id: &str, name: Option<&str>, cwd: &str, state: ClaudeState) -> ListedSession {
    ListedSession {
        session_id: session_id.into(),
        attach_id: None,
        cwd: Some(cwd.into()),
        kind: SessionKind::Interactive,
        started_at: None,
        name: name.map(Into::into),
        state,
        unknown_status: None,
    }
}

fn terminal(id: u64, name: Option<&str>, cwd: &str) -> ClaudeTerminal {
    ClaudeTerminal {
        id: EntityId::from(id),
        host: Host::Local,
        name: name.map(Into::into),
        title_only: false,
        cwd: Some(cwd.into()),
        roots: Vec::new(),
        attach_id: None,
        state: ClaudeState::Idle,
    }
}

fn listings(sessions: Vec<ListedSession>) -> BTreeMap<Host, Listing> {
    BTreeMap::from([(
        Host::Local,
        Listing {
            sessions,
            requested: Instant::now(),
        },
    )])
}

fn event(name: &str) -> ClaudeHookInput {
    ClaudeHookInput {
        hook_event_name: name.into(),
        session_id: Some("s".into()),
        cwd: Some("/repo".into()),
        ..ClaudeHookInput::default()
    }
}

fn tool_event(name: &str, tool: &str, id: &str, tool_input: ClaudeToolInput) -> ClaudeHookInput {
    ClaudeHookInput {
        tool_name: Some(tool.into()),
        tool_use_id: Some(id.into()),
        tool_input: Some(tool_input),
        ..event(name)
    }
}

fn record(log: &mut HookLog, input: &ClaudeHookInput) {
    log.record(input, Some(Host::Local), Instant::now(), 0);
}

fn only(log: &HookLog) -> ClaudeSession {
    let merged = merge(&BTreeMap::new(), log, &[]);
    assert_eq!(merged.len(), 1);
    merged[0].clone()
}

/// Each session with the number of the terminal it was joined with.
fn terminals_of(merged: &[ClaudeSession]) -> Vec<(String, Option<u64>)> {
    merged
        .iter()
        .map(|session| {
            let name = match &session.key {
                SessionKey::Session(_, session_id) => session_id.clone(),
                SessionKey::Terminal(_) => "terminal".into(),
            };
            let number = session
                .terminal
                .and_then(|id| (1..10).find(|number| EntityId::from(*number) == id));
            (name, number)
        })
        .collect()
}

#[test]
fn test_parses_real_output_after_noise() {
    let noisy = format!("[oh-my-zsh] update?\nwelcome [x]\n{REAL_OUTPUT}trailing\n");
    for output in [REAL_OUTPUT, noisy.as_str()] {
        let sessions = parse_agents_output(output).unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].attach_id.as_deref(), Some("a9f27b29"));
        assert_eq!(sessions[0].kind, SessionKind::Background);
        assert_eq!(sessions[0].state, ClaudeState::NeedsAttention);
        assert_eq!(sessions[1].kind, SessionKind::Interactive);
        assert_eq!(sessions[1].state, ClaudeState::Working);
        assert_eq!(sessions[1].started_at, Some(1798000192156));
    }
    assert_eq!(parse_agents_output("[]\n"), Some(Vec::new()));
    assert_eq!(parse_agents_output("command not found"), None);
    assert_eq!(parse_agents_output("[{\"sessionId\""), None);
}

#[test]
fn test_parses_missing_unknown_and_hostile_fields() {
    let sessions = parse_agents_output(
        "[{\"sessionId\":\"a\"},{\"pid\":1},{\"sessionId\":\"b\",\"status\":\"compacting\",\"extra\":{}},\
         {\"sessionId\":\"c\",\"kind\":\"background\",\"state\":\"done\",\"id\":\"x; rm\",\"name\":\"a\\u001b[2J\\nb\"}]",
    )
    .unwrap();
    assert_eq!(sessions.len(), 3);
    assert_eq!(sessions[0].state, ClaudeState::Idle);
    assert_eq!(sessions[0].name, None);
    assert_eq!(sessions[1].state, ClaudeState::Idle);
    assert_eq!(sessions[1].unknown_status.as_deref(), Some("compacting"));
    assert_eq!(sessions[2].attach_id, None);
    assert_eq!(sessions[2].name.as_deref(), Some("a[2J b"));
    assert_eq!(
        clean_text(&"x".repeat(500)).unwrap().len(),
        MAX_TEXT_CHARACTERS
    );
}

#[test]
fn test_terminal_joins_the_only_session_of_its_name() {
    let sessions = vec![
        listed("a", Some("Fix"), "/elsewhere", ClaudeState::Idle),
        listed("b", Some("Other"), "/repo", ClaudeState::Idle),
    ];
    let merged = merge(
        &listings(sessions),
        &HookLog::default(),
        &[terminal(1, Some("Fix"), "/repo")],
    );
    assert_eq!(
        terminals_of(&merged),
        [("a".into(), Some(1)), ("b".into(), None)]
    );
}

#[test]
fn test_ambiguity_is_never_guessed() {
    let two_namesakes = vec![
        listed("a", Some("Fix"), "/x", ClaudeState::Idle),
        listed("b", Some("Fix"), "/y", ClaudeState::Idle),
    ];
    let merged = merge(
        &listings(two_namesakes),
        &HookLog::default(),
        &[terminal(1, Some("Fix"), "/z")],
    );
    assert_eq!(
        terminals_of(&merged),
        [
            ("a".into(), None),
            ("b".into(), None),
            ("terminal".into(), Some(1))
        ]
    );

    let two_terminals = [terminal(1, None, "/repo"), terminal(2, None, "/repo")];
    let one_session = vec![listed("a", None, "/repo", ClaudeState::Idle)];
    let merged = merge(&listings(one_session), &HookLog::default(), &two_terminals);
    assert_eq!(merged.len(), 3);
    assert_eq!(merged[0].terminal, None);

    let two_sessions = vec![
        listed("a", None, "/repo", ClaudeState::Idle),
        listed("b", None, "/repo", ClaudeState::Idle),
    ];
    let merged = merge(
        &listings(two_sessions),
        &HookLog::default(),
        &[terminal(1, None, "/repo")],
    );
    assert_eq!(merged.len(), 3);
}

#[test]
fn test_terminal_joins_by_directory_or_project_root() {
    let mut background = listed("bg", None, "/repo", ClaudeState::Idle);
    background.kind = SessionKind::Background;
    let mut in_root = terminal(1, None, "/repo/sub");
    in_root.roots = vec!["/repo/".into()];
    let sessions = vec![background, listed("a", None, "/repo", ClaudeState::Idle)];
    let merged = merge(&listings(sessions), &HookLog::default(), &[in_root]);
    assert_eq!(
        terminals_of(&merged),
        [("bg".into(), None), ("a".into(), Some(1))]
    );
}

#[test]
fn test_same_name_on_two_hosts() {
    let remote = Host::Remote("wsl:@Ubuntu".into());
    let mut both = listings(vec![listed("a", Some("Fix"), "/repo", ClaudeState::Idle)]);
    both.insert(
        remote.clone(),
        Listing {
            sessions: vec![listed("b", Some("Fix"), "/repo", ClaudeState::Idle)],
            requested: Instant::now(),
        },
    );
    let mut remote_terminal = terminal(2, Some("Fix"), "/repo");
    remote_terminal.host = remote;
    let merged = merge(
        &both,
        &HookLog::default(),
        &[terminal(1, Some("Fix"), "/repo"), remote_terminal],
    );
    assert_eq!(
        terminals_of(&merged),
        [("a".into(), Some(1)), ("b".into(), Some(2))]
    );
}

#[test]
fn test_attached_terminal_joins_its_background_session() {
    let mut background = listed("bg", Some("Dive"), "/repo", ClaudeState::Idle);
    background.kind = SessionKind::Background;
    background.attach_id = Some("abc".into());
    let mut attached = terminal(1, None, "/other");
    attached.attach_id = Some("abc".into());
    let merged = merge(
        &listings(vec![background]),
        &HookLog::default(),
        &[attached],
    );
    assert_eq!(terminals_of(&merged), [("bg".into(), Some(1))]);
}

#[test]
fn test_title_alone_needs_a_session() {
    let mut titled = terminal(1, Some("Fix"), "/repo");
    titled.title_only = true;
    let merged = merge(&BTreeMap::new(), &HookLog::default(), &[titled.clone()]);
    assert_eq!(merged, Vec::new());

    let elsewhere = vec![listed("a", Some("Other"), "/repo", ClaudeState::Idle)];
    let merged = merge(&listings(elsewhere), &HookLog::default(), &[titled.clone()]);
    assert_eq!(terminals_of(&merged), [("a".into(), None)]);

    let matching = vec![listed("a", Some("Fix"), "/x", ClaudeState::Idle)];
    let merged = merge(&listings(matching), &HookLog::default(), &[titled.clone()]);
    assert_eq!(terminals_of(&merged), [("a".into(), Some(1))]);

    let mut log = HookLog::default();
    record(&mut log, &event("Stop"));
    let merged = merge(&BTreeMap::new(), &log, &[titled]);
    assert_eq!(terminals_of(&merged), [("s".into(), Some(1))]);
}

#[test]
fn test_state_priority() {
    let state = |listed_state, hook: Option<&str>, terminal_state| {
        let listings = listings(vec![listed("s", None, "/repo", listed_state)]);
        let mut log = HookLog::default();
        if let Some(hook) = hook {
            let before = Instant::now() - Duration::from_secs(60);
            log.record(&event(hook), Some(Host::Local), before, 0);
        }
        let mut terminal = terminal(1, None, "/repo");
        terminal.state = terminal_state;
        merge(&listings, &log, &[terminal])[0].state
    };
    use ClaudeState::{Idle, NeedsAttention, Working};
    assert_eq!(state(NeedsAttention, None, Working), NeedsAttention);
    assert_eq!(
        state(Working, Some("Notification"), Working),
        NeedsAttention
    );
    assert_eq!(state(Working, None, NeedsAttention), NeedsAttention);
    assert_eq!(state(Working, None, Idle), Working);
    assert_eq!(state(Idle, Some("UserPromptSubmit"), Idle), Working);
    assert_eq!(state(Idle, None, Working), Working);
    assert_eq!(state(Idle, Some("Stop"), Idle), Idle);
}

#[test]
fn test_newer_hook_event_overrides_an_old_listing() {
    let listings = listings(vec![listed(
        "s",
        None,
        "/repo",
        ClaudeState::NeedsAttention,
    )]);
    let mut log = HookLog::default();
    log.record(
        &event("PostToolUse"),
        Some(Host::Local),
        Instant::now() + Duration::from_secs(1),
        0,
    );
    assert_eq!(merge(&listings, &log, &[])[0].state, ClaudeState::Working);
}

#[test]
fn test_doing_texts() {
    let mut log = HookLog::default();
    let prompt = ClaudeHookInput {
        prompt: Some("fix\nit".into()),
        ..event("UserPromptSubmit")
    };
    record(&mut log, &prompt);
    assert_eq!(only(&log).doing, "\"fix it\"");

    let bash = ClaudeToolInput {
        command: Some("cargo test".into()),
        description: Some("Run tests".into()),
        ..ClaudeToolInput::default()
    };
    let command_only = ClaudeToolInput {
        command: Some("ls".into()),
        ..ClaudeToolInput::default()
    };
    let edit = ClaudeToolInput {
        file_path: Some("/repo/src/a.rs".into()),
        ..ClaudeToolInput::default()
    };
    for (tool, tool_input, expected) in [
        ("Bash", bash, "Bash: Run tests"),
        ("Bash", command_only, "Bash: ls"),
        ("Edit", edit.clone(), "Edit: src/a.rs"),
        ("Read", edit, "Read: src/a.rs"),
        ("mcp__x__y", ClaudeToolInput::default(), "mcp__x__y"),
    ] {
        let before = tool_event("PreToolUse", tool, expected, tool_input);
        record(&mut log, &before);
        record(&mut log, &before);
        assert_eq!(only(&log).doing, expected);
        let after = tool_event("PostToolUse", tool, expected, ClaudeToolInput::default());
        record(&mut log, &after);
        record(&mut log, &after);
        assert_eq!(only(&log).doing, "\"fix it\"");
    }

    let waiting = ClaudeHookInput {
        message: Some("Claude needs your permission to use Bash".into()),
        notification_type: Some("permission_prompt".into()),
        ..event("Notification")
    };
    record(&mut log, &waiting);
    assert_eq!(only(&log).state, ClaudeState::NeedsAttention);
    assert_eq!(only(&log).doing, "Claude needs your permission to use Bash");
    record(&mut log, &event("Notification"));
    assert_eq!(only(&log).doing, "Waiting for you");

    record(&mut log, &event("Stop"));
    assert_eq!(only(&log).state, ClaudeState::Idle);
    assert_eq!(only(&log).doing, "fix it");
    assert_eq!(only(&log).name, "repo");

    let informational = ClaudeHookInput {
        notification_type: Some("auth_success".into()),
        ..event("Notification")
    };
    record(&mut log, &informational);
    assert_eq!(only(&log).state, ClaudeState::Idle);
}

#[test]
fn test_ended_and_unlisted_sessions_disappear() {
    let listings = listings(vec![listed("s", None, "/repo", ClaudeState::Idle)]);
    let mut log = HookLog::default();
    record(&mut log, &event("SessionEnd"));
    assert_eq!(merge(&listings, &log, &[]), Vec::new());

    let mut log = HookLog::default();
    record(&mut log, &event("Stop"));
    assert!(log.has_reported_turns);
    log.prune_unlisted(&Host::Local, &[], Instant::now() - Duration::from_secs(60));
    assert_eq!(merge(&BTreeMap::new(), &log, &[]).len(), 1);
    log.prune_unlisted(&Host::Local, &[], Instant::now() + Duration::from_secs(1));
    assert_eq!(merge(&BTreeMap::new(), &log, &[]), Vec::new());

    let mut log = HookLog::default();
    log.record(&event("PreToolUse"), None, Instant::now(), 0);
    assert!(!log.has_reported_turns);
    assert_eq!(merge(&BTreeMap::new(), &log, &[]), Vec::new());
}

#[test]
fn test_liveness() {
    let sessions = vec![listed("a", Some("Fix"), "/repo/sub", ClaudeState::Idle)];
    let root = ["/repo".to_string()];
    let elsewhere = ["/rep".to_string()];
    assert_eq!(liveness(&sessions, "Fix", &root, 1), Liveness::Alive);
    assert_eq!(liveness(&sessions, "Gone", &root, 1), Liveness::Exited);
    assert_eq!(liveness(&sessions, "Fix", &elsewhere, 1), Liveness::Unknown);
    assert_eq!(liveness(&sessions, "Fix", &root, 2), Liveness::Unknown);
    let twice = vec![sessions[0].clone(), sessions[0].clone()];
    assert_eq!(liveness(&twice, "Fix", &root, 1), Liveness::Unknown);
    let mut background = sessions[0].clone();
    background.kind = SessionKind::Background;
    assert_eq!(liveness(&[background], "Fix", &root, 1), Liveness::Exited);
}
