//! The Claude Code sessions of everything that is open: collects what the
//! merge needs and asks `claude` for its sessions while a board shows them.

use crate::{
    claude_code::ClaudeCodeMonitor,
    claude_notifications::Alerts,
    claude_sessions::{
        ClaudeSession, HookLog, Host, ListedSession, Listing, clean_text, merge,
        parse_agents_output,
    },
};
use anyhow::{Context as _, Result, anyhow};
use cli::ClaudeHookInput;
use collections::{HashMap, HashSet};
use futures::{FutureExt as _, select_biased};
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, Global, Subscription, Task, WindowHandle,
};
use project::Project;
use remote::{Interactive, RemoteClient};
use std::{
    collections::BTreeMap,
    process::Output,
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use util::command::{Command, Stdio, new_command};
use workspace::{MultiWorkspace, Workspace};

const PAUSE_BETWEEN_POLLS: Duration = Duration::from_secs(3);
const POLL_TIMEOUT: Duration = Duration::from_secs(10);
/// Removing a session can include deleting its worktree.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(60);
/// What a POSIX shell exits with when it can't find the command.
const COMMAND_NOT_FOUND: i32 = 127;

pub(crate) fn init(cx: &mut App) {
    let monitor = ClaudeCodeMonitor::global(cx);
    let store = cx.new(|cx| ClaudeSessionStore {
        hooks: HookLog::default(),
        hosts: BTreeMap::default(),
        sessions: Vec::new(),
        host_names: BTreeMap::default(),
        alerts: Alerts::default(),
        visible_boards: HashSet::default(),
        pollers: BTreeMap::default(),
        list_sessions: Rc::new(run_agents_command),
        remove_session: Rc::new(run_remove_command),
        attaching: HashSet::default(),
        removing: HashSet::default(),
        last_updated: None,
        refresh_scheduled: false,
        _monitor_subscription: cx.observe(&monitor, |this: &mut ClaudeSessionStore, _, cx| {
            this.schedule_refresh(cx)
        }),
    });
    cx.set_global(GlobalClaudeSessionStore(store));
}

/// Records an event of a hook of Claude Code that ran in a terminal of the
/// project with the given id.
pub fn record_hook_event(project_id: Option<u64>, input: &ClaudeHookInput, cx: &mut App) {
    let Some(store) = ClaudeSessionStore::try_global(cx) else {
        return;
    };
    let host = open_workspaces(cx)
        .into_iter()
        .map(|(_, workspace)| workspace.read(cx).project().clone())
        .find(|project| project_id == Some(project.entity_id().as_u64()))
        .and_then(|project| host_of(project.read(cx), cx));
    let now_milliseconds = milliseconds_since_epoch();
    store.update(cx, |store, cx| {
        store
            .hooks
            .record(input, host, Instant::now(), now_milliseconds);
        store.schedule_refresh(cx);
        cx.notify();
    });
}

pub(crate) fn milliseconds_since_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// `None` for the projects of others, whose terminals are not ours to watch.
pub(crate) fn host_of(project: &Project, cx: &App) -> Option<Host> {
    if project.is_via_collab() {
        return None;
    }
    Some(
        project
            .remote_connection_options(cx)
            .map_or(Host::Local, |options| Host::Remote(options.host_key())),
    )
}

/// Every workspace of every window. A window that is being updated can't be
/// read, so this must not be called from within one.
pub(crate) fn open_workspaces(cx: &App) -> Vec<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .filter_map(|window| {
            let workspaces = window
                .read(cx)
                .ok()?
                .workspaces()
                .map(|workspace| (window, workspace.clone()))
                .collect::<Vec<_>>();
            Some(workspaces)
        })
        .flatten()
        .collect()
}

/// Where `claude` can be asked for its sessions.
pub(crate) struct PollTarget {
    pub host: Host,
    pub name: String,
    remote_client: Option<Entity<RemoteClient>>,
}

impl PollTarget {
    pub fn of_project(project: &Project, cx: &App) -> Option<Self> {
        Some(Self {
            host: host_of(project, cx)?,
            name: project
                .remote_connection_options(cx)
                .map_or_else(|| "this computer".into(), |options| options.display_name()),
            remote_client: project.remote_client(),
        })
    }
}

fn open_hosts(cx: &App) -> BTreeMap<Host, PollTarget> {
    open_workspaces(cx)
        .into_iter()
        .filter_map(|(_, workspace)| {
            PollTarget::of_project(workspace.read(cx).project().read(cx), cx)
        })
        .map(|target| (target.host.clone(), target))
        .collect()
}

#[derive(Debug)]
pub(crate) enum PollOutcome {
    Listed(Vec<ListedSession>),
    NotInstalled,
    Failed(String),
}

pub(crate) type ListSessions = Rc<dyn Fn(PollTarget, Duration, &mut App) -> Task<PollOutcome>>;

pub(crate) type RemoveSession = Rc<dyn Fn(PollTarget, String, &mut App) -> Task<Result<()>>>;

enum CommandError {
    NotInstalled,
    Failed(String),
}

/// The arguments must not need quoting, because a remote shell reads them.
fn claude_command(
    target: &PollTarget,
    arguments: &[&str],
    cx: &App,
) -> Result<Command, CommandError> {
    let Some(remote_client) = &target.remote_client else {
        let claude = which::which("claude").map_err(|_| CommandError::NotInstalled)?;
        let mut command = new_command(claude);
        command.args(arguments);
        return Ok(command);
    };
    let remote_client = remote_client.read(cx);
    let shell = remote_client
        .shell()
        .ok_or_else(|| CommandError::Failed("the remote shell is unknown".into()))?;
    let command_line = format!("claude {}", arguments.join(" "));
    // `claude` is usually only on the path of a login or interactive shell.
    let template = remote_client
        .build_command(
            Some(shell),
            &["-l", "-i", "-c", &command_line].map(String::from),
            &HashMap::default(),
            None,
            None,
            Interactive::No,
        )
        .map_err(|error| CommandError::Failed(format!("{error:#}")))?;
    let mut command = new_command(template.program);
    command.args(template.args).envs(template.env);
    Ok(command)
}

fn run_claude(
    target: &PollTarget,
    arguments: &[&str],
    timeout: Duration,
    cx: &mut App,
) -> Task<Result<Output, CommandError>> {
    let mut command = match claude_command(target, arguments, cx) {
        Ok(command) => command,
        Err(error) => return Task::ready(Err(error)),
    };
    command.stdin(Stdio::null()).kill_on_drop(true);
    let timer = cx.background_executor().timer(timeout);
    let subcommand = arguments.first().copied().unwrap_or_default().to_string();
    cx.background_spawn(async move {
        select_biased! {
            output = command.output().fuse() => {
                output.map_err(|error| CommandError::Failed(error.to_string()))
            }
            _ = timer.fuse() => {
                Err(CommandError::Failed(format!("claude {subcommand} timed out")))
            }
        }
    })
}

fn run_agents_command(target: PollTarget, timeout: Duration, cx: &mut App) -> Task<PollOutcome> {
    let listing = run_claude(&target, &["agents", "--json"], timeout, cx);
    cx.background_spawn(async move {
        match listing.await {
            Ok(output) => interpret_output(
                output.status.code(),
                &String::from_utf8_lossy(&output.stdout),
            ),
            Err(CommandError::NotInstalled) => PollOutcome::NotInstalled,
            Err(CommandError::Failed(reason)) => PollOutcome::Failed(reason),
        }
    })
}

/// `claude rm` also works on sessions that already exited, unlike
/// `claude stop`. It refuses to delete a worktree with unsaved work.
fn run_remove_command(target: PollTarget, attach_id: String, cx: &mut App) -> Task<Result<()>> {
    let removal = run_claude(&target, &["rm", &attach_id], REMOVE_TIMEOUT, cx);
    let host_name = target.name;
    cx.background_spawn(async move {
        match removal.await {
            Ok(output) => interpret_removal(
                output.status.code(),
                &String::from_utf8_lossy(&output.stderr),
            ),
            Err(CommandError::NotInstalled) => {
                Err(anyhow!("Claude Code was not found on {host_name}"))
            }
            Err(CommandError::Failed(reason)) => Err(anyhow!(reason)),
        }
    })
}

fn interpret_removal(exit_code: Option<i32>, error_output: &str) -> Result<()> {
    if exit_code == Some(0) {
        return Ok(());
    }
    Err(match (clean_text(error_output), exit_code) {
        (Some(reason), _) => anyhow!(reason),
        (None, Some(code)) => anyhow!("claude rm exited with code {code}"),
        (None, None) => anyhow!("claude rm was terminated"),
    })
}

fn interpret_output(exit_code: Option<i32>, output: &str) -> PollOutcome {
    if let Some(sessions) = parse_agents_output(output) {
        return PollOutcome::Listed(sessions);
    }
    match exit_code {
        Some(COMMAND_NOT_FOUND) => PollOutcome::NotInstalled,
        Some(0) => PollOutcome::Failed("claude agents printed no session list".into()),
        Some(code) => PollOutcome::Failed(format!("claude agents exited with code {code}")),
        None => PollOutcome::Failed("claude agents was terminated".into()),
    }
}

#[derive(Default)]
struct HostState {
    listing: Option<Listing>,
    problem: Option<String>,
}

pub(crate) struct ClaudeSessionStore {
    hooks: HookLog,
    hosts: BTreeMap<Host, HostState>,
    sessions: Vec<ClaudeSession>,
    host_names: BTreeMap<Host, String>,
    alerts: Alerts,
    visible_boards: HashSet<EntityId>,
    pollers: BTreeMap<Host, Task<()>>,
    pub list_sessions: ListSessions,
    pub remove_session: RemoveSession,
    /// The sessions a `claude attach` terminal is being started for.
    pub attaching: HashSet<String>,
    /// The background sessions that are being removed.
    removing: HashSet<(Host, String)>,
    last_updated: Option<Instant>,
    refresh_scheduled: bool,
    _monitor_subscription: Subscription,
}

struct GlobalClaudeSessionStore(Entity<ClaudeSessionStore>);

impl Global for GlobalClaudeSessionStore {}

impl ClaudeSessionStore {
    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalClaudeSessionStore>()
            .map(|global| global.0.clone())
    }

    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalClaudeSessionStore>().0.clone()
    }

    pub fn sessions(&self) -> &[ClaudeSession] {
        &self.sessions
    }

    /// What to call a host of an open project.
    pub fn host_name(&self, host: &Host) -> Option<&str> {
        self.host_names.get(host).map(String::as_str)
    }

    pub fn problems(&self) -> impl Iterator<Item = &str> {
        self.hosts
            .values()
            .filter_map(|state| state.problem.as_deref())
    }

    pub fn last_updated(&self) -> Option<Instant> {
        self.last_updated
    }

    pub fn has_reported_turns(&self) -> bool {
        self.hooks.has_reported_turns
    }

    /// Deferred, so that no window is being updated while they are read.
    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        if self.refresh_scheduled {
            return;
        }
        self.refresh_scheduled = true;
        let store = cx.entity();
        cx.defer(move |cx| store.update(cx, |store, cx| store.refresh(None, cx)));
    }

    /// The sessions of a host that was just listed for the first time may have
    /// been waiting for long, which is not worth a notification.
    fn refresh(&mut self, first_listed: Option<&Host>, cx: &mut Context<Self>) {
        self.refresh_scheduled = false;
        let Some(monitor) = ClaudeCodeMonitor::try_global(cx) else {
            return;
        };
        let open_hosts = open_hosts(cx);
        self.host_names = open_hosts
            .values()
            .map(|target| (target.host.clone(), target.name.clone()))
            .collect();
        self.hosts.retain(|host, _| open_hosts.contains_key(host));
        let listings = self
            .hosts
            .iter()
            .filter_map(|(host, state)| Some((host.clone(), state.listing.clone()?)))
            .collect();
        let terminals = monitor.read(cx).terminals(cx);
        let mut sessions = merge(&listings, &self.hooks, &terminals);
        sessions.retain(|session| open_hosts.contains_key(&session.host));
        let focused = monitor.update(cx, |monitor, cx| monitor.focused_terminal(cx));
        self.alerts.update(
            &sessions,
            focused,
            |session| session.terminal.is_none() && Some(&session.host) == first_listed,
            cx,
        );
        if sessions != self.sessions {
            self.sessions = sessions;
            cx.notify();
        }
    }

    /// Sessions are only listed while some board is visible.
    pub fn set_board_visible(&mut self, board: EntityId, visible: bool, cx: &mut Context<Self>) {
        let was_polling = !self.visible_boards.is_empty();
        if visible {
            self.visible_boards.insert(board);
        } else {
            self.visible_boards.remove(&board);
        }
        if self.visible_boards.is_empty() {
            self.pollers.clear();
        } else if !was_polling {
            self.start_pollers(cx);
        }
    }

    pub fn poll_now(&mut self, cx: &mut Context<Self>) {
        self.pollers.clear();
        self.start_pollers(cx);
    }

    pub fn is_removing(&self, session: &ClaudeSession) -> bool {
        session.attach_id.as_ref().is_some_and(|attach_id| {
            self.removing
                .contains(&(session.host.clone(), attach_id.clone()))
        })
    }

    /// Reads the open windows, so none may be being updated.
    pub fn remove_background_session(
        &mut self,
        host: &Host,
        attach_id: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let removed = (host.clone(), attach_id.clone());
        if self.removing.contains(&removed) {
            return Task::ready(Ok(()));
        }
        let Some(target) = open_hosts(cx).remove(host) else {
            return Task::ready(Err(anyhow!("no open project is on its host")));
        };
        self.removing.insert(removed.clone());
        cx.notify();
        let removal = (self.remove_session.clone())(target, attach_id, cx);
        cx.spawn(async move |store, cx| {
            let outcome = removal.await;
            store
                .update(cx, |store, cx| {
                    store.removing.remove(&removed);
                    if outcome.is_ok() {
                        let (host, attach_id) = &removed;
                        store.drop_listed(host, attach_id, cx);
                    }
                    cx.notify();
                })
                .context("the session list is gone")?;
            outcome
        })
    }

    /// Takes a removed session off the list without waiting for the next poll.
    fn drop_listed(&mut self, host: &Host, attach_id: &str, cx: &mut Context<Self>) {
        if let Some(listing) = self
            .hosts
            .get_mut(host)
            .and_then(|state| state.listing.as_mut())
        {
            let hooks = &mut self.hooks;
            listing.sessions.retain(|session| {
                let is_removed = session.attach_id.as_deref() == Some(attach_id);
                if is_removed {
                    hooks.forget(&session.session_id);
                }
                !is_removed
            });
        }
        self.schedule_refresh(cx);
        // A listing that was requested before the removal may still have it.
        self.poll_now(cx);
    }

    fn start_pollers(&mut self, cx: &mut Context<Self>) {
        if self.visible_boards.is_empty() {
            return;
        }
        for host in open_hosts(cx).into_keys() {
            self.pollers
                .entry(host.clone())
                .or_insert_with(|| Self::poll_host(host, cx));
        }
    }

    fn poll_host(host: Host, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |store, cx| {
            loop {
                let started = store.update(cx, |store, cx| {
                    let target = open_hosts(cx).remove(&host)?;
                    let name = target.name.clone();
                    let listing = (store.list_sessions.clone())(target, POLL_TIMEOUT, cx);
                    Some((name, Instant::now(), listing))
                });
                let Ok(Some((name, requested, listing))) = started else {
                    break;
                };
                let outcome = listing.await;
                let applied = store.update(cx, |store, cx| {
                    store.apply_outcome(&host, &name, outcome, requested, cx)
                });
                if applied.is_err() {
                    return;
                }
                cx.background_executor().timer(PAUSE_BETWEEN_POLLS).await;
            }
            // The host is gone; its store may be too, along with the app.
            store
                .update(cx, |store, _| store.pollers.remove(&host))
                .ok();
        })
    }

    fn apply_outcome(
        &mut self,
        host: &Host,
        host_name: &str,
        outcome: PollOutcome,
        requested: Instant,
        cx: &mut Context<Self>,
    ) {
        let state = self.hosts.entry(host.clone()).or_default();
        let mut first_listed = None;
        match outcome {
            PollOutcome::Listed(sessions) => {
                if state.listing.is_none() {
                    first_listed = Some(host);
                }
                self.hooks.prune_unlisted(host, &sessions, requested);
                state.listing = Some(Listing {
                    sessions,
                    requested,
                });
                state.problem = None;
            }
            PollOutcome::NotInstalled => {
                state.listing = None;
                state.problem = Some(format!("Claude Code was not found on {host_name}"));
            }
            PollOutcome::Failed(reason) => {
                state.problem = Some(format!("{host_name}: {reason}"));
            }
        }
        self.last_updated = Some(Instant::now());
        self.refresh(first_listed, cx);
        self.start_pollers(cx);
        cx.notify();
    }
}

#[cfg(test)]
#[path = "claude_session_store_tests.rs"]
pub(crate) mod tests;
