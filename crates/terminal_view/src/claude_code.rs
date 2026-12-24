use crate::{
    TerminalView,
    claude_session_store::host_of,
    claude_sessions::{ClaudeTerminal, Host, clean_text},
    terminal_panel::TerminalPanel,
};
use gpui::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, EntityId, FocusHandle, Focusable,
    Global, Subscription, Task, WeakEntity, Window,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use task::SpawnInTerminal;
use terminal::{Event as TerminalEvent, TaskStatus, Terminal};
use util::ResultExt;
use workspace::{
    Workspace,
    statusline_segments::{
        SegmentTone, StatuslineSegment, StatuslineSegmentHandle, register_statusline_segment,
    },
};
use zed_actions::claude_code::InsertReference;

pub(crate) const CLAUDE_CODE_LABEL: &str = "Claude Code";
pub(crate) const CLAUDE_CODE_COMMAND: &str = "claude";
/// Prefix of the task id of a terminal running `claude attach`.
pub(crate) const ATTACH_TASK_PREFIX: &str = "claude-attach-";
const WORKING_WINDOW: Duration = Duration::from_millis(1500);

pub(crate) fn init(cx: &mut App) {
    ClaudeCodeMonitor::global(cx);

    cx.observe_new(
        |view: &mut TerminalView, window, cx: &mut Context<TerminalView>| {
            let Some(window) = window else {
                return;
            };
            let monitor = ClaudeCodeMonitor::global(cx);
            let entity = cx.entity();
            let terminal = view.terminal.clone();
            let focus_handle = view.focus_handle.clone();
            monitor.update(cx, |monitor, cx| {
                monitor.track(entity, terminal, focus_handle, window, cx)
            });
        },
    )
    .detach();

    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(insert_reference);
    })
    .detach();

    workspace::claude_code_target::set_claude_code_probe(
        |workspace, cx| find_claude_code_terminal(workspace, cx).is_some(),
        cx,
    );

    register_statusline_segment(
        |workspace, _, cx| {
            let workspace_handle = workspace.weak_handle();
            let segment = cx.new(|cx| ClaudeStatusSegment::new(workspace_handle, cx));
            Some(StatuslineSegmentHandle::new(segment, |segment, cx| {
                segment.segment(cx)
            }))
        },
        cx,
    );
}

/// Formats the text typed into Claude Code's input for a file or line range.
pub fn format_reference(path: &str, start_line: Option<u32>, end_line: Option<u32>) -> String {
    let path = path.replace('\\', "/");
    match (start_line, end_line) {
        (Some(start), Some(end)) => format!("@{path} (lines {start}-{end}) "),
        (Some(line), None) | (None, Some(line)) => format!("@{path} (lines {line}-{line}) "),
        (None, None) => format!("@{path} "),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Detection {
    /// Only the title says so, and a shell keeps it after Claude Code has exited:
    /// nothing may be submitted to such a terminal.
    TitleGlyph,
    ForegroundProcess,
    Task,
}

pub(crate) fn is_claude_code_command_word(word: &str) -> bool {
    let word = word.trim_matches(|character| character == '\'' || character == '"');
    Path::new(word)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            let name = [".exe", ".cmd", ".bat", ".ps1"]
                .iter()
                .find_map(|suffix| name.strip_suffix(suffix))
                .unwrap_or(&name);
            name == CLAUDE_CODE_COMMAND
        })
}

fn task_matches(task: &SpawnInTerminal) -> bool {
    task.label.eq_ignore_ascii_case(CLAUDE_CODE_LABEL)
        || task.full_label.eq_ignore_ascii_case(CLAUDE_CODE_LABEL)
        || task
            .command
            .as_deref()
            .is_some_and(is_claude_code_command_word)
        || task
            .command_label
            .split_whitespace()
            .any(is_claude_code_command_word)
}

/// Claude Code titles its terminal with a braille spinner while it works and
/// with a star glyph when idle, followed by the name of the session.
pub(crate) fn claude_code_title_name(title: &str) -> Option<&str> {
    let mut characters = title.chars();
    let has_glyph = matches!(
        characters.next(),
        Some('\u{2733}' | '\u{2800}'..='\u{28FF}')
    );
    let name = characters.as_str().trim();
    (has_glyph && !name.is_empty()).then_some(name)
}

fn detect(terminal: &Terminal) -> Option<Detection> {
    if let Some(task) = terminal.task() {
        // An ended task keeps its last title, but has nothing left to type into.
        if task.status != TaskStatus::Running {
            return None;
        }
        if task_matches(&task.spawned_task) {
            return Some(Detection::Task);
        }
    }
    if terminal.foreground_process_command_name().as_deref() == Some(CLAUDE_CODE_COMMAND) {
        return Some(Detection::ForegroundProcess);
    }
    claude_code_title_name(&terminal.breadcrumb_text).map(|_| Detection::TitleGlyph)
}

pub(crate) fn is_running_claude_code_task(terminal: &Terminal) -> bool {
    detect(terminal) == Some(Detection::Task)
}

/// Prefers task-spawned terminals over ones that merely run `claude`, then the
/// most recently focused.
fn pick_best<T>(candidates: impl Iterator<Item = (T, Detection, u64)>) -> Option<T> {
    candidates
        .max_by_key(|(_, detection, last_focused)| (*detection, *last_focused))
        .map(|(candidate, _, _)| candidate)
}

/// Finds the Claude Code terminal of a workspace, wherever it lives: a center
/// pane, the terminal panel or the floating overlay.
pub fn find_claude_code_terminal(workspace: &Workspace, cx: &App) -> Option<Entity<TerminalView>> {
    detect_claude_code_terminal(workspace, cx).map(|(view, _)| view)
}

pub(crate) fn detect_claude_code_terminal(
    workspace: &Workspace,
    cx: &App,
) -> Option<(Entity<TerminalView>, Detection)> {
    let monitor = ClaudeCodeMonitor::try_global(cx)?;
    monitor.read(cx).best_for(&workspace.weak_handle(), cx)
}

pub(crate) fn reveal_terminal(
    workspace: &mut Workspace,
    view: &Entity<TerminalView>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let panel_pane = workspace.panel::<TerminalPanel>(cx).and_then(|panel| {
        panel
            .read(cx)
            .panes()
            .into_iter()
            .find(|pane| pane.read(cx).index_for_item(view).is_some())
            .cloned()
    });
    if let Some(pane) = panel_pane {
        workspace.focus_panel::<TerminalPanel>(window, cx);
        if let Some(index) = pane.read(cx).index_for_item(view) {
            pane.update(cx, |pane, cx| {
                pane.activate_item(index, true, true, window, cx)
            });
        }
        return;
    }
    if !workspace.activate_item(view, true, true, window, cx) {
        window.focus(&view.focus_handle(cx), cx);
    }
}

/// Keeps pasted text from running anything by itself, with or without bracketed
/// paste: line breaks become spaces and other control characters are dropped.
pub(crate) fn without_control_characters(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .filter_map(|character| match character {
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}' => Some(' '),
            character => (!character.is_control()).then_some(character),
        })
        .collect()
}

pub(crate) fn type_into_terminal(view: &Entity<TerminalView>, text: &str, cx: &mut App) -> bool {
    view.update(cx, |view, cx| {
        if view.read_only {
            return false;
        }
        view.terminal
            .update(cx, |terminal, _| terminal.paste(text));
        true
    })
}

fn insert_reference(
    workspace: &mut Workspace,
    action: &InsertReference,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(view) = find_claude_code_terminal(workspace, cx) else {
        return;
    };
    let text = without_control_characters(&format_reference(
        &action.path,
        action.start_line,
        action.end_line,
    ));
    if type_into_terminal(&view, &text, cx) {
        reveal_terminal(workspace, &view, window, cx);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeState {
    Working,
    NeedsAttention,
    Idle,
}

/// Without a title from Claude Code, recent output counts as working.
fn derive_state(needs_attention: bool, title: &str, recent_output: bool) -> ClaudeState {
    if needs_attention {
        return ClaudeState::NeedsAttention;
    }
    match title.chars().next() {
        Some('\u{2800}'..='\u{28FF}') => ClaudeState::Working,
        Some('\u{2733}') => ClaudeState::Idle,
        _ if recent_output => ClaudeState::Working,
        _ => ClaudeState::Idle,
    }
}

fn describe(state: ClaudeState) -> (&'static str, SegmentTone) {
    match state {
        ClaudeState::Working => ("Claude working", SegmentTone::Active),
        ClaudeState::NeedsAttention => ("Claude needs you", SegmentTone::Attention),
        ClaudeState::Idle => ("Claude", SegmentTone::Dim),
    }
}

struct Session {
    view: WeakEntity<TerminalView>,
    last_focused: u64,
    needs_attention: bool,
    last_output: Option<Instant>,
    expiry: Task<()>,
    window: AnyWindowHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

/// Watches every terminal view in the app for the events that drive the
/// Claude Code status: bells, output, title changes and focus.
pub(crate) struct ClaudeCodeMonitor {
    sessions: Vec<Session>,
    focus_clock: u64,
}

struct GlobalClaudeCodeMonitor(Entity<ClaudeCodeMonitor>);

impl Global for GlobalClaudeCodeMonitor {}

impl ClaudeCodeMonitor {
    pub(crate) fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<GlobalClaudeCodeMonitor>() {
            return global.0.clone();
        }
        let monitor = cx.new(|_| Self {
            sessions: Vec::new(),
            focus_clock: 0,
        });
        cx.set_global(GlobalClaudeCodeMonitor(monitor.clone()));
        monitor
    }

    pub(crate) fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalClaudeCodeMonitor>()
            .map(|global| global.0.clone())
    }

    fn track(
        &mut self,
        view: Entity<TerminalView>,
        terminal: Entity<Terminal>,
        focus_handle: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sessions
            .retain(|session| session.view.upgrade().is_some());
        let view_id = view.entity_id();
        let terminal_subscription = cx.subscribe_in(&terminal, window, {
            let focus_handle = focus_handle.clone();
            move |this, _, event: &TerminalEvent, window, cx| {
                // In a window in the background nobody sees the terminal.
                let focused = window.is_window_active() && focus_handle.is_focused(window);
                this.handle_terminal_event(view_id, event, focused, cx);
            }
        });
        let focus_subscription =
            cx.on_focus(&focus_handle, window, move |this, _, cx| {
                this.handle_focus(view_id, cx);
            });
        let activation_subscription = cx.observe_window_activation(window, {
            let focus_handle = focus_handle.clone();
            move |this, window, cx| {
                if window.is_window_active() && focus_handle.is_focused(window) {
                    this.handle_focus(view_id, cx);
                } else {
                    cx.notify();
                }
            }
        });
        let release_subscription = cx.observe_release(&view, move |this, _, cx| {
            this.sessions
                .retain(|session| session.view.entity_id() != view_id);
            cx.notify();
        });
        self.sessions.push(Session {
            window: window.window_handle(),
            focus_handle: focus_handle.clone(),
            view: view.downgrade(),
            last_focused: 0,
            needs_attention: false,
            last_output: None,
            expiry: Task::ready(()),
            _subscriptions: vec![
                terminal_subscription,
                focus_subscription,
                activation_subscription,
                release_subscription,
            ],
        });
        cx.notify();
    }

    fn session_mut(&mut self, view_id: EntityId) -> Option<&mut Session> {
        self.sessions
            .iter_mut()
            .find(|session| session.view.entity_id() == view_id)
    }

    fn handle_terminal_event(
        &mut self,
        view_id: EntityId,
        event: &TerminalEvent,
        focused: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session_mut(view_id) else {
            return;
        };
        match event {
            TerminalEvent::Bell if !focused => {
                session.needs_attention = true;
                cx.notify();
            }
            TerminalEvent::Wakeup => {
                let was_working = session
                    .last_output
                    .is_some_and(|output| output.elapsed() < WORKING_WINDOW);
                session.last_output = Some(Instant::now());
                session.expiry = cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(WORKING_WINDOW).await;
                    this.update(cx, |_, cx| cx.notify()).ok();
                });
                if !was_working {
                    cx.notify();
                }
            }
            TerminalEvent::BreadcrumbsChanged | TerminalEvent::TitleChanged => cx.notify(),
            _ => {}
        }
    }

    fn handle_focus(&mut self, view_id: EntityId, cx: &mut Context<Self>) {
        self.focus_clock += 1;
        let clock = self.focus_clock;
        if let Some(session) = self.session_mut(view_id) {
            session.last_focused = clock;
            session.needs_attention = false;
        }
        cx.notify();
    }

    fn best_for(
        &self,
        workspace: &WeakEntity<Workspace>,
        cx: &App,
    ) -> Option<(Entity<TerminalView>, Detection)> {
        pick_best(self.sessions.iter().filter_map(|session| {
            let view = session.view.upgrade()?;
            let detection = {
                let view = view.read(cx);
                if view.workspace != *workspace {
                    return None;
                }
                detect(view.terminal.read(cx))?
            };
            Some(((view, detection), detection, session.last_focused))
        }))
    }

    pub(crate) fn terminals(&self, cx: &App) -> Vec<ClaudeTerminal> {
        self.sessions
            .iter()
            .filter_map(|session| {
                let view = session.view.upgrade()?;
                self.snapshot(&view, cx)
            })
            .collect()
    }

    fn snapshot(&self, view: &Entity<TerminalView>, cx: &App) -> Option<ClaudeTerminal> {
        let terminal_view = view.read(cx);
        let terminal = terminal_view.terminal.read(cx);
        let detection = detect(terminal)?;
        let project = terminal_view.project.upgrade()?;
        let project = project.read(cx);
        let host = host_of(project, cx)?;
        let task = terminal.task().map(|task| &task.spawned_task);
        let cwd = task.and_then(|task| task.cwd.clone()).or_else(|| {
            (host == Host::Local)
                .then(|| terminal.working_directory())
                .flatten()
        });
        Some(ClaudeTerminal {
            id: view.entity_id(),
            host,
            name: claude_code_title_name(&terminal.breadcrumb_text).and_then(clean_text),
            title_only: detection == Detection::TitleGlyph,
            cwd: cwd.map(|cwd| cwd.to_string_lossy().into_owned()),
            roots: project
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path().to_string_lossy().into_owned())
                .collect(),
            attach_id: task
                .and_then(|task| task.id.0.strip_prefix(ATTACH_TASK_PREFIX))
                .map(str::to_string),
            state: self.state_of(view, cx),
        })
    }

    pub(crate) fn view_in_window(
        &self,
        view_id: EntityId,
    ) -> Option<(Entity<TerminalView>, AnyWindowHandle)> {
        let session = self
            .sessions
            .iter()
            .find(|session| session.view.entity_id() == view_id)?;
        Some((session.view.upgrade()?, session.window))
    }

    /// The terminal that has the focus in the active window.
    pub(crate) fn focused_terminal(&self, cx: &mut App) -> Option<EntityId> {
        self.sessions
            .iter()
            .find(|session| {
                session
                    .window
                    .update(cx, |_, window, _| {
                        window.is_window_active() && session.focus_handle.is_focused(window)
                    })
                    .unwrap_or(false)
            })
            .map(|session| session.view.entity_id())
    }

    fn state_of(&self, view: &Entity<TerminalView>, cx: &App) -> ClaudeState {
        let Some(session) = self
            .sessions
            .iter()
            .find(|session| session.view.entity_id() == view.entity_id())
        else {
            return ClaudeState::Idle;
        };
        let recent_output = session
            .last_output
            .is_some_and(|output| output.elapsed() < WORKING_WINDOW);
        let title = &view.read(cx).terminal.read(cx).breadcrumb_text;
        derive_state(session.needs_attention, title, recent_output)
    }
}

struct ClaudeStatusSegment {
    workspace: WeakEntity<Workspace>,
    _subscription: Subscription,
}

impl ClaudeStatusSegment {
    fn new(workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        let monitor = ClaudeCodeMonitor::global(cx);
        let subscription = cx.observe(&monitor, |_, _, cx| cx.notify());
        Self {
            workspace,
            _subscription: subscription,
        }
    }

    fn segment(&self, cx: &App) -> Option<StatuslineSegment> {
        let monitor = ClaudeCodeMonitor::try_global(cx)?;
        let monitor = monitor.read(cx);
        let (view, _) = monitor.best_for(&self.workspace, cx)?;
        let (text, tone) = describe(monitor.state_of(&view, cx));
        let workspace = self.workspace.clone();
        // The status line keeps this until it is drawn again, and then looks the
        // terminal up anew: a strong handle would keep a closed terminal alive.
        let view = view.downgrade();
        Some(
            StatuslineSegment::new(text, tone)
                .tooltip("Focus the Claude Code terminal")
                .on_click(move |window, cx| {
                    let Some(view) = view.upgrade() else {
                        return;
                    };
                    workspace
                        .update(cx, |workspace, cx| {
                            reveal_terminal(workspace, &view, window, cx)
                        })
                        .log_err();
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{add_display_only_terminal, init_test_with_window};
    use gpui::{TestAppContext, VisualTestContext};
    use workspace::SaveIntent;

    #[test]
    fn test_format_reference() {
        assert_eq!(format_reference("src/main.rs", None, None), "@src/main.rs ");
        assert_eq!(
            format_reference("src/main.rs", Some(7), Some(7)),
            "@src/main.rs (lines 7-7) "
        );
        assert_eq!(
            format_reference("crates/vim/src/vim.rs", Some(3), Some(12)),
            "@crates/vim/src/vim.rs (lines 3-12) "
        );
        assert_eq!(
            format_reference("a.rs", Some(4), None),
            "@a.rs (lines 4-4) "
        );
    }

    #[test]
    fn test_task_matches_label_or_command() {
        assert!(task_matches(&SpawnInTerminal {
            label: "Claude Code".into(),
            ..Default::default()
        }));
        assert!(task_matches(&SpawnInTerminal {
            label: "other".into(),
            command: Some("claude".into()),
            ..Default::default()
        }));
        assert!(task_matches(&SpawnInTerminal {
            label: "other".into(),
            command_label: "/bin/zsh -i -c 'claude'".into(),
            ..Default::default()
        }));
        assert!(!task_matches(&SpawnInTerminal {
            label: "cargo run".into(),
            command: Some("cargo".into()),
            command_label: "cargo run".into(),
            ..Default::default()
        }));
    }

    #[test]
    fn test_format_reference_uses_forward_slashes() {
        assert_eq!(
            format_reference("src\\lib.rs", Some(1), Some(2)),
            "@src/lib.rs (lines 1-2) "
        );
    }

    #[test]
    fn test_command_word_ignores_exe_suffix_and_case() {
        assert!(is_claude_code_command_word("claude"));
        assert!(is_claude_code_command_word("Claude.EXE"));
        assert!(is_claude_code_command_word("\"claude.cmd\""));
        assert!(is_claude_code_command_word("/usr/local/bin/claude"));
        assert!(!is_claude_code_command_word("claudette.exe"));
    }

    #[test]
    fn test_pick_best_prefers_task_then_recent_focus() {
        let candidates = vec![
            ("foreground-recent", Detection::ForegroundProcess, 9),
            ("task-old", Detection::Task, 1),
            ("task-recent", Detection::Task, 5),
        ];
        assert_eq!(pick_best(candidates.into_iter()), Some("task-recent"));

        let foreground_only = vec![
            ("older", Detection::ForegroundProcess, 2),
            ("newer", Detection::ForegroundProcess, 3),
        ];
        assert_eq!(pick_best(foreground_only.into_iter()), Some("newer"));
        assert_eq!(pick_best(Vec::<(&str, Detection, u64)>::new().into_iter()), None);
    }

    #[test]
    fn test_claude_code_title() {
        assert_eq!(
            claude_code_title_name("\u{2733} Fix the tests"),
            Some("Fix the tests")
        );
        assert_eq!(
            claude_code_title_name("\u{2802} Fix the tests"),
            Some("Fix the tests")
        );
        assert_eq!(claude_code_title_name("\u{2733}"), None);
        assert_eq!(claude_code_title_name("\u{2802}  "), None);
        assert_eq!(claude_code_title_name("Fix the tests \u{2733}"), None);
        assert_eq!(claude_code_title_name(""), None);
    }

    #[gpui::test]
    async fn test_finds_terminal_by_claude_code_title(cx: &mut TestAppContext) {
        cx.update(init);
        let (project, workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, view) =
            add_display_only_terminal(&project, window_handle, false, false, cx);
        let found = |cx: &mut TestAppContext| {
            cx.read(|cx| find_claude_code_terminal(workspace.read(cx), cx))
        };
        assert_eq!(found(cx), None);

        terminal.update(cx, |terminal, _| {
            terminal.breadcrumb_text = "\u{2733} Fix the tests".into();
        });
        assert_eq!(found(cx), Some(view.clone()));
        let detected = cx.read(|cx| detect_claude_code_terminal(workspace.read(cx), cx));
        assert_eq!(detected, Some((view, Detection::TitleGlyph)));
    }

    #[test]
    fn test_without_control_characters() {
        assert_eq!(
            without_control_characters("a\r\nb\nc\rd\u{2028}e\tf\u{1b}[201~g\u{3}\u{7f}\u{9b} ü"),
            "a b c d ef[201~g ü"
        );
    }

    #[test]
    fn test_derive_state() {
        assert_eq!(derive_state(true, "\u{2802} work", true), ClaudeState::NeedsAttention);
        assert_eq!(derive_state(false, "\u{2802} work", false), ClaudeState::Working);
        assert_eq!(derive_state(false, "\u{2733} done", true), ClaudeState::Idle);
        assert_eq!(derive_state(false, "", true), ClaudeState::Working);
        assert_eq!(derive_state(false, "", false), ClaudeState::Idle);
    }

    #[gpui::test]
    async fn test_bell_needs_attention_until_focused(cx: &mut TestAppContext) {
        cx.update(init);
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (pane, terminal, view) =
            add_display_only_terminal(&project, window_handle, false, false, cx);
        // A focused terminal ignores the bell, so another one takes its place.
        add_display_only_terminal(&project, window_handle, true, false, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        cx.run_until_parked();
        let monitor = cx.update(|_, cx| ClaudeCodeMonitor::global(cx));
        let state = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| monitor.read(cx).state_of(&view, cx))
        };

        assert_eq!(state(&mut cx), ClaudeState::Idle);

        terminal.update(&mut cx, |_, cx| cx.emit(TerminalEvent::Bell));
        cx.run_until_parked();
        assert_eq!(state(&mut cx), ClaudeState::NeedsAttention);

        cx.update(|window, cx| {
            pane.update(cx, |pane, cx| pane.activate_item(0, true, true, window, cx))
        });
        cx.run_until_parked();
        assert_eq!(state(&mut cx), ClaudeState::Idle);
    }

    #[gpui::test]
    async fn test_status_segment_does_not_keep_a_closed_terminal(cx: &mut TestAppContext) {
        cx.update(init);
        let (project, workspace, window_handle) = init_test_with_window(cx).await;
        let (pane, terminal, view) =
            add_display_only_terminal(&project, window_handle, false, false, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        terminal.update(&mut cx, |terminal, _| {
            terminal.breadcrumb_text = "\u{2733} Fix the tests".into();
        });
        let status = cx.update(|_, cx| {
            let workspace = workspace.downgrade();
            cx.new(|cx| ClaudeStatusSegment::new(workspace, cx))
        });
        let drawn_segment = cx.read(|cx| status.read(cx).segment(cx));
        assert!(drawn_segment.is_some());

        let view_id = view.entity_id();
        let terminal = terminal.downgrade();
        drop(view);
        cx.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                pane.close_item_by_id(view_id, SaveIntent::Close, window, cx)
            })
        })
        .await
        .unwrap();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        assert!(terminal.upgrade().is_none());
        assert!(cx.read(|cx| status.read(cx).segment(cx)).is_none());
        drop(drawn_segment);
    }

    #[gpui::test]
    async fn test_type_into_terminal_writes_reference_without_enter(cx: &mut TestAppContext) {
        cx.update(init);
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;
        let (_pane, terminal, view) =
            add_display_only_terminal(&project, window_handle, false, false, cx);
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);

        let text = format_reference("src/lib.rs", Some(2), Some(4));
        let typed = cx.update(|_, cx| type_into_terminal(&view, &text, cx));
        assert!(typed);
        let input = terminal.update(&mut cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input, vec![b"@src/lib.rs (lines 2-4) ".to_vec()]);
    }
}
