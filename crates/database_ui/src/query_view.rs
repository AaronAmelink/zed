mod query_file;

use std::{
    any::TypeId,
    cell::RefCell,
    collections::BTreeSet,
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use database_client::{
    DatabaseClient, DatabaseKind, MAX_QUERY_ROWS, Parameter, ParameterizedStatement, QueryOutput,
    SqlDialect, TableSchema, explain_statement, parameterized_statement, statement_at,
};
use editor::{Editor, EditorEvent, SelectionEffects};
use futures::channel::oneshot;
use gpui::{
    Action as _, AnyEntity, App, Context, Entity, EntityId, EventEmitter, FocusHandle, Focusable,
    KeyContext, PromptLevel, Render, SharedString, Subscription, Task, WeakEntity, Window,
};
use gpui_tokio::Tokio;
use language::Buffer;
use multi_buffer::MultiBufferOffset;
use project::Project;
use settings::Settings as _;
use ui::{SpinnerLabel, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    Pane, SplitDirection, Workspace,
    item::{Item, ItemBufferKind, ItemEvent, SaveOptions},
    searchable::SearchableItemHandle,
};

use crate::{
    CancelQuery, ExplainQuery, NewQuery, OpenQueryHistory, RunQuery,
    completions::SchemaCompletionProvider,
    connection_store::{ConnectionId, ConnectionStore},
    database_settings::{DatabaseSettings, ResultsLocation},
    error_message,
    history_picker::HistoryPicker,
    is_open,
    parameter_modal::ParameterModal,
    query_history::{self, QueryHistoryDb, failed_outcome},
    results_view::{
        ResultsConnection, ResultsView, SessionClaim, SharedSession, access_label, summary,
    },
    safeguards::{Safeguards, color_stripe, confirmation_reason, tab_icon},
};

use self::query_file::QueryFile;
pub(crate) use self::query_file::SavedQuery;

/// Which of the query tabs of a connection to open.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryTab {
    /// The one with this number.
    Numbered(u32),
    /// The one that was active last, or else the first one.
    Recent,
    /// An empty one with the lowest free number.
    New,
}

/// What a statement is run for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Run,
    /// To show how the server would run it, which changes nothing.
    Explain,
}

enum Status {
    Idle,
    Running,
    Cancelling,
    Finished(SharedString),
    Failed(SharedString),
}

/// A query editor for one connection. Each run opens its rows in a [`ResultsView`].
pub struct QueryView {
    store: Entity<ConnectionStore>,
    workspace: WeakEntity<Workspace>,
    connection: ConnectionId,
    /// Tells the query tabs of one connection apart, starting at 1.
    number: u32,
    kind: DatabaseKind,
    read_only: bool,
    file: QueryFile,
    editor: Entity<Editor>,
    status: Status,
    session: SharedSession,
    session_claim: Option<SessionClaim>,
    /// The pane that results were last split off to, and in which direction.
    results_pane: Option<(SplitDirection, WeakEntity<Pane>)>,
    /// The tab that the running statement was started from, if it wasn't this one.
    run_origin: Option<EntityId>,
    results_tabs_opened: usize,
    /// What the running statement was started for.
    purpose: Purpose,
    client: Option<DatabaseClient>,
    /// The statement that the server is running, and since when.
    running_statement: Option<(String, Instant)>,
    query_task: Option<Task<()>>,
    tables: Rc<RefCell<Vec<TableSchema>>>,
    tables_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    _subscriptions: [Subscription; 3],
}

impl QueryView {
    /// Opens a query editor of a connection, or activates it if it's already open.
    pub(crate) fn open(
        store: Entity<ConnectionStore>,
        connection: ConnectionId,
        tab: QueryTab,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<Result<Entity<Self>>> {
        let existing_view = match tab {
            QueryTab::Numbered(number) => Self::numbered(workspace, &connection, number, cx),
            QueryTab::Recent => Self::most_recent(workspace, &connection, cx),
            QueryTab::New => None,
        };
        if let Some(view) = existing_view {
            workspace.activate_item(&view, true, true, window, cx);
            return Task::ready(Ok(view));
        }

        let Some(config) = store
            .read(cx)
            .connection(&connection)
            .map(|connection| connection.config.clone())
        else {
            return Task::ready(Err(anyhow::anyhow!(
                "connection {:?} is no longer in databases.json",
                connection.name
            )));
        };
        let kind = match config.kind() {
            Ok(DatabaseKind::S3) => {
                return Task::ready(Err(anyhow::anyhow!("S3 connections can only be browsed")));
            }
            Ok(kind) => kind,
            Err(error) => return Task::ready(Err(error)),
        };
        let project = workspace.project().read(cx);
        let fs = project.fs().clone();
        let languages = project.languages().clone();

        cx.spawn_in(window, async move |workspace, cx| {
            let language_name = if kind == DatabaseKind::Mongo {
                "JSONC"
            } else {
                "SQL"
            };
            // SQL highlighting comes from an extension that may not be installed.
            let language = languages.language_for_name(language_name).await.ok();
            loop {
                let (file, number, text) = match tab {
                    QueryTab::Numbered(number) => {
                        let file = QueryFile::new(fs.clone(), &connection, kind, number);
                        let text = file.load().await?;
                        (file, number, text)
                    }
                    QueryTab::Recent => {
                        let file = QueryFile::new(fs.clone(), &connection, kind, 1);
                        let text = file.load().await?;
                        (file, 1, text)
                    }
                    QueryTab::New => {
                        let open_numbers = workspace.read_with(cx, |workspace, cx| {
                            Self::open_numbers(workspace, &connection, cx)
                        })?;
                        let (file, number) =
                            QueryFile::unused(fs.clone(), &connection, kind, &open_numbers).await?;
                        (file, number, String::new())
                    }
                };
                let view = workspace.update_in(cx, |workspace, window, cx| {
                    // The number may have been taken while the file was being read.
                    if let Some(view) = Self::numbered(workspace, &connection, number, cx) {
                        if tab == QueryTab::New {
                            return None;
                        }
                        workspace.activate_item(&view, true, true, window, cx);
                        return Some(view);
                    }
                    let buffer = cx.new(|cx| {
                        let mut buffer = Buffer::local(text, cx);
                        buffer.set_language_registry(languages.clone());
                        buffer.set_language(language.clone(), cx);
                        buffer
                    });
                    let weak_workspace = workspace.weak_handle();
                    let view = cx.new(|cx| {
                        Self::new(
                            store.clone(),
                            weak_workspace,
                            connection.clone(),
                            number,
                            kind,
                            config.read_only,
                            file,
                            buffer,
                            window,
                            cx,
                        )
                    });
                    workspace.add_item_to_active_pane(
                        Box::new(view.clone()),
                        None,
                        true,
                        window,
                        cx,
                    );
                    Some(view)
                })?;
                if let Some(view) = view {
                    return Ok(view);
                }
            }
        })
    }

    fn of_connection<'a>(
        workspace: &'a Workspace,
        connection: &'a ConnectionId,
        cx: &'a App,
    ) -> impl Iterator<Item = Entity<Self>> + 'a {
        workspace
            .items_of_type::<Self>(cx)
            .filter(move |view| view.read(cx).connection == *connection)
    }

    fn numbered(
        workspace: &Workspace,
        connection: &ConnectionId,
        number: u32,
        cx: &App,
    ) -> Option<Entity<Self>> {
        Self::of_connection(workspace, connection, cx).find(|view| view.read(cx).number == number)
    }

    fn open_numbers(workspace: &Workspace, connection: &ConnectionId, cx: &App) -> BTreeSet<u32> {
        Self::of_connection(workspace, connection, cx)
            .map(|view| view.read(cx).number)
            .collect()
    }

    fn most_recent(
        workspace: &Workspace,
        connection: &ConnectionId,
        cx: &App,
    ) -> Option<Entity<Self>> {
        Self::of_connection(workspace, connection, cx).max_by_key(|view| {
            workspace
                .panes()
                .iter()
                .flat_map(|pane| pane.read(cx).activation_history())
                .filter(|entry| entry.entity_id == view.entity_id())
                .map(|entry| entry.timestamp)
                .max()
        })
    }

    pub(crate) fn connection_id(&self) -> &ConnectionId {
        &self.connection
    }

    pub(crate) fn title(&self) -> SharedString {
        if self.number == 1 {
            self.connection.name.clone()
        } else {
            format!("{} {}", self.connection.name, self.number).into()
        }
    }

    /// The saved query files of a connection.
    pub(crate) fn saved_queries(
        workspace: &Workspace,
        connection: &ConnectionId,
        kind: DatabaseKind,
        cx: &App,
    ) -> Task<Result<Vec<SavedQuery>>> {
        let fs = workspace.project().read(cx).fs().clone();
        let file = QueryFile::new(fs, connection, kind, 1);
        let connection = connection.clone();
        cx.background_spawn(async move { file.saved_siblings(&connection).await })
    }

    pub(crate) fn register_actions(element: Div, view: &Entity<Self>, window: &mut Window) -> Div {
        element
            .on_action(window.listener_for(view, Self::run_query))
            .on_action(window.listener_for(view, Self::explain_query))
            .on_action(window.listener_for(view, Self::cancel_query))
    }

    fn new(
        store: Entity<ConnectionStore>,
        workspace: WeakEntity<Workspace>,
        connection: ConnectionId,
        number: u32,
        kind: DatabaseKind,
        read_only: bool,
        file: QueryFile,
        buffer: Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tables = Rc::new(RefCell::new(Vec::new()));
        let editor = cx.new(|cx| {
            let mut editor = Editor::for_buffer(buffer, None, window, cx);
            editor.set_completion_provider(Some(Rc::new(SchemaCompletionProvider {
                tables: tables.clone(),
                dialect: SqlDialect::for_kind(kind),
            })));
            editor.set_placeholder_text(
                if kind == DatabaseKind::Mongo {
                    "{ \"find\": \"collection\", \"filter\": {} }"
                } else {
                    "SELECT …"
                },
                window,
                cx,
            );
            editor
        });
        let focus_handle = cx.focus_handle();
        let subscriptions = [
            cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| {
                cx.emit(event.clone());
            }),
            cx.on_focus(&focus_handle, window, |this, window, cx| {
                this.editor.focus_handle(cx).focus(window, cx);
            }),
            // Closing the window releases the tab without removing it from its pane.
            cx.on_release(|this, cx| this.cancel_on_release(cx)),
        ];
        Self {
            store,
            workspace,
            connection,
            number,
            kind,
            read_only,
            file,
            editor,
            status: Status::Idle,
            session: SharedSession::default(),
            session_claim: None,
            results_pane: None,
            run_origin: None,
            results_tabs_opened: 0,
            purpose: Purpose::Run,
            client: None,
            running_statement: None,
            query_task: None,
            tables,
            tables_task: None,
            focus_handle,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn run_statement(
        &mut self,
        statement: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            let text = editor.text(cx);
            let offset = match text.find(statement) {
                Some(offset) => offset,
                None => {
                    let separator = if text.is_empty() || text.ends_with('\n') {
                        ""
                    } else {
                        "\n"
                    };
                    let end = MultiBufferOffset(text.len());
                    editor.edit([(end..end, format!("{separator}{statement}\n"))], cx);
                    text.len() + separator.len()
                }
            };
            let cursor = MultiBufferOffset(offset);
            editor.change_selections(SelectionEffects::default(), window, cx, |selections| {
                selections.select_ranges([cursor..cursor]);
            });
        });
        self.run(statement.to_string(), window, cx);
    }

    fn run_query(&mut self, _: &RunQuery, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(statement) = self.statement_to_run(cx) {
            self.run(statement, window, cx);
        }
    }

    fn explain_query(&mut self, _: &ExplainQuery, window: &mut Window, cx: &mut Context<Self>) {
        let Some(statement) = self.statement_to_run(cx) else {
            return;
        };
        match explain_statement(self.kind, &statement) {
            Ok(statement) => {
                self.start(cx.entity_id(), statement, Purpose::Explain, window, cx);
            }
            Err(error) => self.report_unstarted(Status::Failed(error_message(&error).into()), cx),
        }
    }

    fn statement_to_run(&mut self, cx: &mut Context<Self>) -> Option<String> {
        match self.statement_at_cursor(cx) {
            Ok(Some(statement)) => return Some(statement),
            Ok(None) => {
                self.report_unstarted(Status::Finished("No statement at the cursor".into()), cx)
            }
            Err(error) => self.report_unstarted(Status::Failed(error_message(&error).into()), cx),
        }
        None
    }

    /// Says why nothing was started, unless the status is that of a running statement.
    fn report_unstarted(&mut self, status: Status, cx: &mut Context<Self>) {
        if self.query_task.is_none() {
            self.status = status;
            cx.notify();
        }
    }

    fn statement_at_cursor(&self, cx: &mut Context<Self>) -> Result<Option<String>> {
        let kind = self.kind;
        self.editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let selection = editor.selections.newest::<MultiBufferOffset>(&snapshot);
            let text = editor.text(cx);
            let range = if selection.is_empty() {
                statement_at(&text, selection.head().0, kind)?
            } else {
                Some(selection.start.0..selection.end.0)
            };
            Ok(range
                .and_then(|range| text.get(range))
                .filter(|statement| !statement.trim().is_empty())
                .map(str::to_string))
        })
    }

    pub(crate) fn run(&mut self, statement: String, window: &mut Window, cx: &mut Context<Self>) {
        self.run_from(cx.entity_id(), statement, window, cx);
    }

    /// Like [`Self::run`], for a statement that the user started from the tab `origin`.
    pub(crate) fn run_from(
        &mut self,
        origin: EntityId,
        statement: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start(origin, statement, Purpose::Run, window, cx);
    }

    fn start(
        &mut self,
        origin: EntityId,
        statement: String,
        purpose: Purpose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.query_task.is_some() {
            return;
        }
        let parameterized = parameterized_statement(self.kind, &statement).and_then(|found| {
            anyhow::ensure!(
                found.is_none() || purpose == Purpose::Run,
                "statements with parameters can't be explained"
            );
            Ok(found)
        });
        let parameterized = match parameterized {
            Ok(parameterized) => parameterized,
            Err(error) => {
                self.report_unstarted(Status::Failed(error_message(&error).into()), cx);
                return;
            }
        };
        let Some(claim) = self.session.claim() else {
            self.status =
                Status::Finished("Wait until the results are done with the session".into());
            cx.notify();
            return;
        };
        self.session_claim = Some(claim);
        self.run_origin = Some(origin);
        self.purpose = purpose;
        self.status = Status::Running;
        cx.notify();

        // Without parameters there are no values to wait for before asking.
        let early_answer = match &parameterized {
            Some(_) => None,
            None => self.confirmation(&statement, None, &[], window, cx),
        };
        let store = self.store.clone();
        let connection = self.connection.clone();
        let workspace = self.workspace.clone();
        let session = self.session.session.clone();
        self.query_task = Some(cx.spawn_in(window, async move |this, cx| {
            let (parameters, answer) = match &parameterized {
                Some(parameterized) => {
                    let names = parameterized.names.clone();
                    let parameters =
                        ParameterModal::ask(&workspace, connection.clone(), names, cx).await;
                    let answer = match &parameters {
                        Some(parameters) => {
                            let answer = this.update_in(cx, |this, window, cx| {
                                this.confirmation(
                                    &statement,
                                    Some(parameterized),
                                    parameters,
                                    window,
                                    cx,
                                )
                            });
                            match answer {
                                Ok(answer) => answer,
                                Err(error) => {
                                    log::debug!("the query editor closed before the run: {error}");
                                    return;
                                }
                            }
                        }
                        None => None,
                    };
                    (parameters, answer)
                }
                None => (Some(Vec::new()), early_answer),
            };
            let is_confirmed = match answer {
                Some(answer) => answer.await == Ok(1),
                None => true,
            };
            let Some(parameters) = parameters.filter(|_| is_confirmed) else {
                this.update(cx, |this, cx| {
                    this.query_task = None;
                    this.session_claim = None;
                    this.status = Status::Finished("Not run".into());
                    cx.notify();
                })
                .log_err();
                return;
            };
            let client = cx.update(|window, cx| {
                ConnectionStore::client(&store, &connection, workspace, window, cx)
            });
            let client = match client {
                Ok(client) => client.await,
                Err(error) => Err(error),
            };
            let query = statement.clone();
            let result = match client {
                Ok(client) => {
                    this.update(cx, |this, cx| {
                        this.set_client(client.clone(), cx);
                        this.running_statement = Some((query.clone(), Instant::now()));
                    })
                    .log_err();
                    let started_at = Instant::now();
                    let parameters = parameters.clone();
                    Tokio::spawn_result(cx, async move {
                        client
                            .run_with_parameters(&session, &query, &parameters, MAX_QUERY_ROWS)
                            .await
                    })
                    .await
                    .map(|output| (output, started_at.elapsed()))
                }
                Err(error) => Err(error),
            };
            this.update_in(cx, |this, window, cx| {
                this.query_task = None;
                this.session_claim = None;
                let outcome = match &result {
                    Ok((output, elapsed)) => summary(output, *elapsed, MAX_QUERY_ROWS),
                    Err(error) => failed_outcome(error, &parameters),
                };
                this.record_history(outcome, cx);
                this.show_result(statement, parameters, result, window, cx);
            })
            .log_err();
        }));
    }

    /// Asks whether to go ahead, if the statement that the server will get calls for that.
    fn confirmation(
        &self,
        statement: &str,
        parameterized: Option<&ParameterizedStatement>,
        parameters: &[Parameter],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<oneshot::Receiver<usize>> {
        // Explaining never runs the statement, so there is nothing to confirm.
        if self.purpose == Purpose::Explain {
            return None;
        }
        let sent = parameterized.map_or(statement, |parameterized| &parameterized.statement);
        let mut reason = confirmation_reason(
            self.kind,
            self.read_only,
            self.safeguards(cx).confirm_writes,
            sent,
        )?;
        if parameterized.is_some() {
            reason = format!("{reason}\n\n{sent}\n");
            for parameter in parameters {
                reason.push_str(&format!(
                    "\n:{} = {}",
                    parameter.name,
                    parameter.value.display()
                ));
            }
        }
        Some(window.prompt(
            PromptLevel::Warning,
            &format!("Run this statement on {}?", self.connection.name),
            Some(&reason),
            &["Cancel", "Run"],
            cx,
        ))
    }

    fn record_history(&mut self, outcome: String, cx: &App) {
        if let Some((statement, started_at)) = self.running_statement.take() {
            query_history::record(
                self.connection.clone(),
                statement,
                started_at.elapsed(),
                outcome,
                cx,
            );
        }
    }

    /// Read from the file each time, so that protecting a connection takes effect at once.
    fn safeguards(&self, cx: &App) -> Safeguards {
        self.store
            .read(cx)
            .connection(&self.connection)
            .map_or_else(Safeguards::default, |connection| Safeguards {
                color: connection.config.color,
                confirm_writes: connection.config.confirm_writes,
            })
    }

    pub(crate) fn open_history(
        &mut self,
        _: &OpenQueryHistory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = match QueryHistoryDb::global(cx).statements(&self.connection) {
            Ok(entries) => entries,
            Err(error) => {
                self.status = Status::Failed(error_message(&error).into());
                cx.notify();
                return;
            }
        };
        let query_view = cx.weak_entity();
        let workspace = self.workspace.clone();
        // The workspace may be dispatching this action, so open the modal afterwards.
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        HistoryPicker::new(entries, query_view, window, cx)
                    });
                })
                .log_err();
        });
    }

    /// Adds a statement at the end of the editor and selects it, without running it.
    pub(crate) fn insert_statement(
        &mut self,
        statement: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            let length = editor.text(cx).len();
            let separator = if length == 0 || editor.text(cx).ends_with('\n') {
                ""
            } else {
                "\n"
            };
            let end = MultiBufferOffset(length);
            editor.edit([(end..end, format!("{separator}{statement}"))], cx);
            let start = MultiBufferOffset(length + separator.len());
            let selected = start..MultiBufferOffset(start.0 + statement.len());
            editor.change_selections(SelectionEffects::default(), window, cx, |selections| {
                selections.select_ranges([selected]);
            });
        });
        self.editor.focus_handle(cx).focus(window, cx);
    }

    fn set_client(&mut self, client: DatabaseClient, cx: &mut Context<Self>) {
        self.client = Some(client.clone());
        if self.tables_task.is_some() {
            return;
        }
        let tables = Tokio::spawn_result(cx, async move { client.table_schemas().await });
        self.tables_task = Some(cx.spawn(async move |this, cx| {
            if let Some(tables) = tables.await.context("loading table names").log_err() {
                this.update(cx, |this, _| *this.tables.borrow_mut() = tables)
                    .log_err();
            }
        }));
    }

    fn show_result(
        &mut self,
        statement: String,
        parameters: Vec<Parameter>,
        result: Result<(QueryOutput, Duration)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok((output, elapsed)) => {
                let summary = SharedString::from(summary(&output, elapsed, MAX_QUERY_ROWS));
                self.status = Status::Finished(summary.clone());
                if output.columns.is_empty() && self.purpose == Purpose::Explain {
                    self.status = Status::Finished("The server returned no plan".into());
                } else if !output.columns.is_empty()
                    && let Err(error) =
                        self.open_results(statement, parameters, output, summary, window, cx)
                {
                    self.status = Status::Failed(error_message(&error).into());
                }
            }
            Err(error) => self.status = Status::Failed(error_message(&error).into()),
        }
        cx.notify();
    }

    /// Adds a tab with the rows of one run where the settings say.
    fn open_results(
        &mut self,
        statement: String,
        parameters: Vec<Parameter>,
        output: QueryOutput,
        summary: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let workspace = self
            .workspace
            .upgrade()
            .context("can't show the results: the workspace was closed")?;
        let query_pane = workspace
            .read(cx)
            .pane_for_item_id(cx.entity_id())
            .context("can't show the results: the query editor was closed")?;
        let connection = ResultsConnection {
            id: self.connection.clone(),
            kind: self.kind,
            read_only: self.read_only,
            safeguards: self.safeguards(cx),
            fs: self.file.fs.clone(),
            session: self.session.clone(),
            client: self
                .client
                .clone()
                .context("can't show the results: not connected")?,
        };
        let title = match self.purpose {
            Purpose::Run => {
                self.results_tabs_opened += 1;
                format!("{} results {}", self.title(), self.results_tabs_opened)
            }
            Purpose::Explain => format!("{} plan", self.title()),
        };
        let weak_workspace = self.workspace.clone();
        let query_view = cx.weak_entity();
        let results_view = cx.new(|cx| {
            ResultsView::new(
                title.into(),
                statement,
                parameters,
                output,
                summary,
                connection,
                query_view,
                weak_workspace,
                window,
                cx,
            )
        });
        match DatabaseSettings::get_global(cx).results_location {
            ResultsLocation::NewTab => {
                let query_view_id = cx.entity_id();
                let origin = self.run_origin.take().unwrap_or(query_view_id);
                // Adding to the query's own pane reads this view, so this update has to end first.
                window.defer(cx, move |window, cx| {
                    add_results_tab(query_pane, results_view, query_view_id, origin, window, cx);
                });
            }
            ResultsLocation::SplitDown => self.add_results_split(
                SplitDirection::Down,
                workspace,
                query_pane,
                results_view,
                window,
                cx,
            ),
            ResultsLocation::SplitRight => self.add_results_split(
                SplitDirection::Right,
                workspace,
                query_pane,
                results_view,
                window,
                cx,
            ),
        }
        Ok(())
    }

    /// Adds the results to a pane next to the query, without moving focus.
    fn add_results_split(
        &mut self,
        direction: SplitDirection,
        workspace: Entity<Workspace>,
        query_pane: Entity<Pane>,
        results_view: Entity<ResultsView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous_pane = self
            .results_pane
            .as_ref()
            .filter(|(previous_direction, _)| *previous_direction == direction)
            .and_then(|(_, pane)| pane.upgrade());
        let results_pane = workspace.update(cx, |workspace, cx| {
            let focused = window.focused(cx);
            let open_pane = previous_pane
                .filter(|pane| *pane != query_pane && workspace.panes().contains(pane));
            // A tab that replaces the focused one has to take over its focus.
            let takes_focus = open_pane
                .as_ref()
                .is_some_and(|pane| pane.read(cx).has_focus(window, cx));
            let pane = open_pane
                .unwrap_or_else(|| workspace.split_pane(query_pane, direction, window, cx));
            let destination_index = pane.read(cx).items_len();
            workspace.add_item(
                pane.clone(),
                Box::new(results_view),
                Some(destination_index),
                false,
                takes_focus,
                window,
                cx,
            );
            // Splitting a pane focuses it.
            if !takes_focus && let Some(focused) = focused {
                window.focus(&focused, cx);
            }
            pane
        });
        self.results_pane = Some((direction, results_pane.downgrade()));
    }

    fn cancel_query(&mut self, _: &CancelQuery, _: &mut Window, cx: &mut Context<Self>) {
        self.stop_query(cx);
    }

    fn stop_query(&mut self, cx: &mut Context<Self>) {
        if self.query_task.is_none() || matches!(self.status, Status::Cancelling) {
            return;
        }
        let Some(client) = self.client.clone() else {
            // Still connecting, so there's nothing on the server to stop.
            self.query_task = None;
            self.session_claim = None;
            self.status = Status::Finished("Cancelled".into());
            cx.notify();
            return;
        };
        self.status = Status::Cancelling;
        self.record_history("cancelled".into(), cx);
        cx.notify();
        let session = self.session.session.clone();
        let cancellation = Tokio::spawn_result(cx, async move { client.cancel(&session).await });
        // Replacing the task drops the query. Holding this one until the server has responded
        // keeps the cancellation from reaching a query that is started right after it.
        self.query_task = Some(cx.spawn(async move |this, cx| {
            let result = cancellation.await;
            this.update(cx, |this, cx| {
                this.query_task = None;
                this.session_claim = None;
                this.status = match result {
                    Ok(()) => Status::Finished("Cancelled".into()),
                    Err(error) => Status::Failed(
                        format!(
                            "The query may still be running on the server: {}",
                            error_message(&error)
                        )
                        .into(),
                    ),
                };
                cx.notify();
            })
            .log_err();
        }));
    }

    fn cancel_on_release(&mut self, cx: &mut App) {
        if self.query_task.is_some()
            && let Some(client) = self.client.clone()
        {
            self.record_history("cancelled".into(), cx);
            let session = self.session.session.clone();
            Tokio::spawn_result(cx, async move { client.cancel(&session).await })
                .detach_and_log_err(cx);
        }
    }

    fn buffer(&self, cx: &App) -> Option<Entity<Buffer>> {
        self.editor.read(cx).buffer().read(cx).as_singleton()
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_running = matches!(self.status, Status::Running | Status::Cancelling);
        h_flex()
            .flex_none()
            .w_full()
            .justify_between()
            .gap_2()
            .px_2()
            .py_1()
            .border_y_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().toolbar_background)
            .child(
                h_flex()
                    .gap_2()
                    .children(color_stripe(self.safeguards(cx).color, cx))
                    .when(is_running, |this| this.child(SpinnerLabel::new()))
                    .map(|this| match &self.status {
                        Status::Idle => this,
                        Status::Running => {
                            this.child(Label::new("Running…").size(LabelSize::Small))
                        }
                        Status::Cancelling => {
                            this.child(Label::new("Cancelling…").size(LabelSize::Small))
                        }
                        Status::Finished(message) => {
                            this.child(Label::new(message.clone()).size(LabelSize::Small))
                        }
                        Status::Failed(_) => this.child(
                            Label::new("Failed")
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        ),
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        IconButton::new("new-query", IconName::SquarePlus)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("New Query"))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(NewQuery.boxed_clone(), cx);
                            }),
                    )
                    .child(
                        Label::new(self.kind.label())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(access_label(self.read_only))
                    .when(!is_running, |this| {
                        this.child(
                            Button::new("explain-query", "Explain")
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.explain_query(&ExplainQuery, window, cx);
                                })),
                        )
                    })
                    .child(if is_running {
                        Button::new("cancel-query", "Cancel")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_query(&CancelQuery, window, cx);
                            }))
                    } else {
                        Button::new("run-query", "Run")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.run_query(&RunQuery, window, cx);
                            }))
                    }),
            )
    }
}

impl Render for QueryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut key_context = KeyContext::default();
        key_context.add("DatabaseQuery");
        if self.query_task.is_some() {
            key_context.add("running");
        }
        Self::register_actions(v_flex(), &cx.entity(), window)
            .key_context(key_context)
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .on_action(cx.listener(Self::open_history))
            .child(div().flex_1().min_h_0().child(self.editor.clone()))
            .child(self.render_status_bar(cx))
            .when_some(
                match &self.status {
                    Status::Failed(message) => Some(message.clone()),
                    _ => None,
                },
                |this, message| {
                    this.child(
                        div()
                            .id("query-error")
                            .flex_none()
                            .max_h(rems(16.))
                            .overflow_y_scroll()
                            .p_2()
                            .font_buffer(cx)
                            .text_color(cx.theme().status().error)
                            .child(message),
                    )
                },
            )
    }
}

impl Focusable for QueryView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<EditorEvent> for QueryView {}

impl Item for QueryView {
    type Event = EditorEvent;

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f);
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.title()
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        Some(tab_icon(IconName::Server, self.safeguards(cx).color, cx))
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(match &self.connection.project {
            Some(project) => format!("{} ({})", self.title(), project.display()).into(),
            None => self.title(),
        })
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        _: &'a App,
    ) -> Option<AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.editor.clone().into())
        } else {
            None
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }

    // Panes use the buffer to tell whether closing this item would lose unsaved text.
    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
    ) {
        self.editor.read(cx).for_each_project_item(cx, f);
    }

    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.editor.read(cx).is_dirty(cx)
    }

    fn can_save(&self, _: &App) -> bool {
        true
    }

    fn on_removed(&self, cx: &mut Context<Self>) {
        // Panes also remove tabs that only move elsewhere, which are added again right away.
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            this.update(cx, |this, cx| {
                if !is_open::<Self>(&this.workspace, cx.entity_id(), cx) {
                    this.stop_query(cx);
                }
            })
            .log_err();
        });
    }

    fn save(
        &mut self,
        _: SaveOptions,
        _: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(buffer) = self.buffer(cx) else {
            return Task::ready(Ok(()));
        };
        let file = self.file.clone();
        let (text, line_ending, version) = buffer.read_with(cx, |buffer, _| {
            (
                buffer.as_rope().clone(),
                buffer.line_ending(),
                buffer.version(),
            )
        });
        cx.spawn(async move |_, cx| {
            file.save(&text, line_ending)
                .await
                .with_context(|| format!("saving {}", file.path.display()))?;
            buffer.update(cx, |buffer, cx| buffer.did_save(version, None, cx));
            Ok(())
        })
    }

    fn reload(
        &mut self,
        _: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(buffer) = self.buffer(cx) else {
            return Task::ready(Ok(()));
        };
        let file = self.file.clone();
        cx.spawn(async move |_, cx| {
            let text = file.load().await?;
            buffer.update(cx, |buffer, cx| {
                buffer.set_text(text, cx);
                buffer.did_save(buffer.version(), None, cx);
            });
            Ok(())
        })
    }
}

/// Adds the results after the query and its earlier results, and shows them unless the user has
/// moved on since starting the statement from the tab `origin`.
fn add_results_tab(
    query_pane: Entity<Pane>,
    results_view: Entity<ResultsView>,
    query_view_id: EntityId,
    origin: EntityId,
    window: &mut Window,
    cx: &mut App,
) {
    query_pane.update(cx, |pane, cx| {
        let previously_active = pane.active_item().map(|item| item.boxed_clone());
        let is_waiting = previously_active
            .as_ref()
            .is_some_and(|item| item.item_id() == origin)
            && pane.has_focus(window, cx);
        let destination_index = pane
            .items()
            .enumerate()
            .filter(|(_, item)| {
                item.item_id() == query_view_id
                    || item
                        .downcast::<ResultsView>()
                        .is_some_and(|results| results.read(cx).query_view_id() == query_view_id)
            })
            .map(|(index, _)| index + 1)
            .last()
            .unwrap_or_else(|| pane.items_len());
        pane.add_item_inner(
            Box::new(results_view),
            is_waiting,
            is_waiting,
            is_waiting,
            Some(destination_index),
            window,
            cx,
        );
        // A tab added without being activated shifts the active index past the tabs after it.
        if !is_waiting
            && let Some(active) = previously_active
            && let Some(index) = pane.index_for_item(active.as_ref())
            && index != pane.active_item_index()
        {
            pane.activate_item(index, false, false, window, cx);
        }
    });
}

#[cfg(test)]
mod tests;
