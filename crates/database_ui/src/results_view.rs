mod cell_input;
mod column_info;
mod editing;
mod exporting;
mod filtering;
mod follow_reference;
mod load_more;
mod mouse;
mod paste;
mod pinning;
mod referencing;
mod saving;
mod search;
mod staging;
mod value;
pub(crate) mod vim;

pub(crate) use self::search::submit_search;

use std::{cell::Cell, collections::BTreeSet, rc::Rc, sync::Arc, time::Duration};

use anyhow::{Result, ensure};
use database_client::{
    ColumnDetails, DatabaseClient, DatabaseKind, DocumentId, DuplicableColumns, MAX_QUERY_ROWS,
    Parameter, QueryOutput, QuerySession,
};
use editor::Editor;
use fs::Fs;
use gpui::{
    App, Context, Div, Entity, EntityId, EventEmitter, FocusHandle, Focusable, KeyContext, Render,
    SharedString, Subscription, Task, WeakEntity, Window,
};
use gpui_tokio::Tokio;
use project::Project;
use tabular_data_preview::{
    TableView,
    types::{LineNumber, TableCell, TableLikeContent},
};
use ui::{SpinnerLabel, Tooltip, prelude::*, table_row::TableRow};
use util::ResultExt as _;
use workspace::{
    Workspace,
    item::{Item, ItemBufferKind, ItemEvent, SaveOptions},
    searchable::SearchableItemHandle,
};

use crate::{
    CancelQuery, SaveChanges,
    connection_store::ConnectionId,
    error_message, is_open,
    query_view::QueryView,
    safeguards::{Safeguards, color_stripe, tab_icon},
    selection_totals::{SelectionTotals, selection_totals},
    staged_changes::{StagedChanges, Value},
};

const MAX_TOOLTIP_CHARACTERS: usize = 200;
/// Totals of more cells than this are worked out in the background.
const MAX_FOREGROUND_TOTAL_CELLS: usize = 10_000;

/// The server session of a query editor, which its result tabs edit cells in.
#[derive(Clone, Default)]
pub struct SharedSession {
    pub session: Arc<QuerySession>,
    is_busy: Rc<Cell<bool>>,
}

impl SharedSession {
    /// Cancelling stops whatever the session is running, so only one statement may use it at a time.
    pub fn claim(&self) -> Option<SessionClaim> {
        (!self.is_busy.replace(true)).then(|| SessionClaim(self.is_busy.clone()))
    }
}

/// Keeps a [`SharedSession`] to its holder until dropped.
pub struct SessionClaim(Rc<Cell<bool>>);

impl Drop for SessionClaim {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

pub struct ResultsConnection {
    pub id: ConnectionId,
    pub kind: DatabaseKind,
    pub read_only: bool,
    pub safeguards: Safeguards,
    pub session: SharedSession,
    pub client: DatabaseClient,
    /// Where exports are written, which is always the local machine.
    pub fs: Arc<dyn Fs>,
}

pub enum ResultsStatus {
    Idle,
    Working(&'static str),
    Cancelling,
    Finished(SharedString),
    Failed(SharedString),
}

/// The rows returned by one run of a statement.
pub struct ResultsView {
    title: SharedString,
    /// Its own id, which drawing its tab has no context to ask for.
    tab_id: EntityId,
    workspace: WeakEntity<Workspace>,
    /// The editor whose session these results belong to.
    query_view: WeakEntity<QueryView>,
    connection: ResultsConnection,
    pub(crate) table: Entity<TableView>,
    /// The statement that returned these results, which the editor may no longer contain.
    statement: String,
    /// The values of the statement's parameters, for running it again.
    parameters: Vec<Parameter>,
    /// The condition that the server filters the rows by, if any.
    filter: Option<filtering::RowFilter>,
    pub(crate) filter_input: Option<Entity<Editor>>,
    pub(crate) columns: Vec<String>,
    /// The rows as the database holds them. `table` shows them with the staged changes.
    pub(crate) rows: Vec<Vec<Option<SharedString>>>,
    document_ids: Vec<Option<DocumentId>>,
    pub(crate) staged: StagedChanges,
    /// The cells of `table` that show a staged value instead of the one in `rows`.
    shown_edits: BTreeSet<(usize, usize)>,
    summary: SharedString,
    truncated: bool,
    /// Set when the rows were cut off by their size, so that a higher row limit won't help.
    is_size_limited: bool,
    row_limit: usize,
    /// Set once a truncated result has cost a session its connection. Running the statement
    /// again in the shared session could then roll back a transaction that was opened since.
    needs_own_session: bool,
    pub(crate) status: ResultsStatus,
    /// The one operation that may be in progress.
    pub(crate) task: Option<Task<()>>,
    pub(crate) session_claim: Option<SessionClaim>,
    /// The session that a statement of `task` is running in, which cancelling stops.
    running_session: Option<Arc<QuerySession>>,
    pub(crate) mode: vim::Mode,
    /// The digits typed before the next command.
    pub(crate) pending_count: Option<usize>,
    last_change: Option<vim::Change>,
    /// What rows made from others take over, once the catalog has answered.
    duplicable: Option<DuplicableColumns>,
    focus_handle: FocusHandle,
    pub(crate) cell_input: Option<editing::ActiveCellInput>,
    context_menu: Option<mouse::OpenContextMenu>,
    /// One per column once the catalog has answered, and empty until then.
    pub(crate) column_details: Vec<Option<ColumnDetails>>,
    /// The result columns of the primary key, once the catalog has answered.
    pub(crate) primary_key: Vec<usize>,
    /// Set while more than one cell is selected.
    pub(crate) selection_totals: Option<SelectionTotals>,
    selection_totals_task: Option<Task<()>>,
    column_details_task: Option<Task<()>>,
    /// Whether the statement is one whose rows can be added and removed.
    pub(crate) has_editable_rows: bool,
    /// The table has no cell to select until it has sorted its rows in the background.
    initial_selection: Option<Subscription>,
    _subscriptions: [Subscription; 5],
}

impl ResultsView {
    pub fn new(
        title: SharedString,
        statement: String,
        parameters: Vec<Parameter>,
        output: QueryOutput,
        summary: SharedString,
        connection: ResultsConnection,
        query_view: WeakEntity<QueryView>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let is_size_limited = output.truncated && output.rows.len() < MAX_QUERY_ROWS;
        let rows = shared_rows(output.rows);
        let contents = table_contents(&output.columns, &rows);
        let table = cx.new(|cx| {
            let mut table = TableView::new(window, cx);
            table.enable_selection();
            table.set_custom_mouse_actions(true);
            table.fit_initial_column_widths();
            table.set_contents(contents, cx);
            table
        });
        let initial_selection = cx.observe(&table, |this, table, cx| {
            table.update(cx, |table, cx| table.ensure_selection(cx));
            if table.read(cx).focused_cell().is_some() {
                this.initial_selection = None;
            }
        });
        let focus_handle = cx.focus_handle();
        let subscriptions = [
            cx.subscribe_in(&table, window, Self::handle_table_event),
            cx.observe(&table, |this, _, cx| this.update_selection_totals(cx)),
            cx.observe_keystrokes(Self::drop_unused_count),
            cx.on_focus(&focus_handle, window, |this, window, cx| {
                this.table
                    .update(cx, |table, cx| table.ensure_selection(cx));
                this.table.focus_handle(cx).focus(window, cx);
            }),
            // Closing the window releases the tab without removing it from its pane.
            cx.on_release(|this, cx| this.cancel_on_release(cx)),
        ];
        let mut results = Self {
            title,
            tab_id: cx.entity_id(),
            workspace,
            query_view,
            connection,
            table,
            statement,
            parameters,
            filter: None,
            filter_input: None,
            columns: output.columns,
            staged: StagedChanges::new(rows.len()),
            rows,
            document_ids: output.document_ids,
            shown_edits: BTreeSet::new(),
            summary,
            truncated: output.truncated,
            is_size_limited,
            row_limit: MAX_QUERY_ROWS,
            needs_own_session: output.session_reset,
            status: ResultsStatus::Idle,
            task: None,
            session_claim: None,
            running_session: None,
            mode: vim::Mode::Normal,
            pending_count: None,
            last_change: None,
            duplicable: None,
            focus_handle,
            cell_input: None,
            context_menu: None,
            column_details: Vec::new(),
            primary_key: Vec::new(),
            selection_totals: None,
            selection_totals_task: None,
            column_details_task: None,
            has_editable_rows: false,
            initial_selection: Some(initial_selection),
            _subscriptions: subscriptions,
        };
        results.load_column_details(cx);
        results
    }

    /// The query editor that these results came from.
    pub(crate) fn query_view_id(&self) -> EntityId {
        self.query_view.entity_id()
    }

    pub(crate) fn connection_id(&self) -> &ConnectionId {
        &self.connection.id
    }

    /// The statement that returns the rows as they are filtered now.
    fn statement(&self) -> &str {
        self.filter
            .as_ref()
            .map_or(&self.statement, |filter| &filter.statement)
    }

    fn update_selection_totals(&mut self, cx: &mut Context<Self>) {
        let cells = self.table.read(cx).selected_cells();
        if cells.len() < 2 {
            self.selection_totals_task = None;
            if self.selection_totals.take().is_some() {
                cx.notify();
            }
            return;
        }
        let values = cells
            .into_iter()
            .map(|(row, column)| self.shown_value(row, column))
            .collect::<Vec<_>>();
        if values.len() <= MAX_FOREGROUND_TOTAL_CELLS {
            self.selection_totals_task = None;
            self.selection_totals = Some(selection_totals(&values));
            cx.notify();
            return;
        }
        // Those of the previous selection would be wrong meanwhile.
        self.selection_totals = None;
        let totals = cx.background_spawn(async move { selection_totals(&values) });
        self.selection_totals_task = Some(cx.spawn(async move |this, cx| {
            let totals = totals.await;
            this.update(cx, |this, cx| {
                this.selection_totals = Some(totals);
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    /// Like [`Self::current_value`], without copying the text of an unchanged cell.
    fn shown_value(&self, row: usize, column: usize) -> Option<SharedString> {
        match self.staged.value(row, column) {
            Some(value) => value.clone().map(SharedString::from),
            None => self.rows.get(row)?.get(column)?.clone(),
        }
    }

    fn save_changes(&mut self, _: &SaveChanges, window: &mut Window, cx: &mut Context<Self>) {
        // Only panes wait for the outcome, which the status bar shows as well.
        drop(self.begin_save(window, cx));
    }

    fn report(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.status = ResultsStatus::Finished(message.into());
        cx.notify();
    }

    fn report_error(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        self.status = ResultsStatus::Failed(error_message(error).into());
        cx.notify();
    }

    /// Takes the session for a statement that runs in `session`.
    fn claim_session(
        &mut self,
        session: Arc<QuerySession>,
        activity: &'static str,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(claim) = self.connection.session.claim() else {
            anyhow::bail!("another statement is running in this session");
        };
        self.session_claim = Some(claim);
        self.running_session = Some(session);
        self.status = ResultsStatus::Working(activity);
        cx.notify();
        Ok(())
    }

    fn release_session(&mut self, cx: &mut Context<Self>) {
        self.session_claim = None;
        self.running_session = None;
        cx.notify();
    }

    /// Returns whether another operation is in progress, and says so.
    fn is_occupied(&mut self, cx: &mut Context<Self>) -> bool {
        let is_occupied = self.task.is_some();
        if is_occupied {
            cx.notify();
        }
        is_occupied
    }

    /// Editing is pointless without the editor, which is the only way to commit a transaction
    /// that its session has open.
    fn ensure_query_editor_open(&self, cx: &App) -> Result<()> {
        ensure!(
            is_open::<QueryView>(&self.workspace, self.query_view.entity_id(), cx),
            "the query editor of these results was closed; run the query again"
        );
        Ok(())
    }

    fn ensure_writable(&self, cx: &App) -> Result<()> {
        self.ensure_query_editor_open(cx)?;
        ensure!(
            !self.connection.read_only,
            "this connection is read-only; set \"read_only\": false in databases.json to edit cells"
        );
        Ok(())
    }

    /// The value of a cell with the staged changes. `None` for unset cells of new rows.
    fn current_value(&self, row: usize, column: usize) -> Option<Value> {
        self.staged.value(row, column).cloned().or_else(|| {
            let cell = self.rows.get(row)?.get(column)?;
            Some(cell.as_ref().map(|text| text.to_string()))
        })
    }

    fn current_row(&self, row: usize) -> Vec<Value> {
        (0..self.columns.len())
            .map(|column| self.current_value(row, column).flatten())
            .collect()
    }

    fn original_row(&self, row: usize) -> Vec<Value> {
        self.rows.get(row).map_or_else(Vec::new, |cells| {
            cells
                .iter()
                .map(|cell| cell.as_ref().map(|text| text.to_string()))
                .collect()
        })
    }

    fn cancel_query(&mut self, _: &CancelQuery, _: &mut Window, cx: &mut Context<Self>) {
        self.stop_statement(cx);
    }

    fn stop_statement(&mut self, cx: &mut Context<Self>) {
        if matches!(self.status, ResultsStatus::Cancelling) {
            return;
        }
        let Some(session) = self.running_session.clone() else {
            return;
        };
        self.status = ResultsStatus::Cancelling;
        cx.notify();
        let client = self.connection.client.clone();
        let cancellation = Tokio::spawn_result(cx, async move { client.cancel(&session).await });
        // Replacing the task drops the operation. The session stays claimed until the server has
        // responded, so that the cancellation can't reach a statement started right after it.
        self.task = Some(cx.spawn(async move |this, cx| {
            let cancelled = cancellation.await;
            this.update(cx, |this, cx| {
                this.task = None;
                this.release_session(cx);
                match cancelled {
                    Ok(()) => this.report("Cancelled", cx),
                    Err(error) => this.report_error(
                        &error.context("the statement may still be running on the server"),
                        cx,
                    ),
                }
            })
            .log_err();
        }));
    }

    fn cancel_on_release(&mut self, cx: &mut App) {
        if let Some(session) = self.running_session.take() {
            let client = self.connection.client.clone();
            Tokio::spawn_result(cx, async move { client.cancel(&session).await })
                .detach_and_log_err(cx);
        }
    }

    pub(crate) fn register_actions(element: Div, view: &Entity<Self>, window: &mut Window) -> Div {
        element
            .on_action(window.listener_for(view, Self::cancel_query))
            .on_action(window.listener_for(view, Self::toggle_visual_mode))
            .on_action(window.listener_for(view, Self::toggle_visual_line_mode))
            .on_action(window.listener_for(view, Self::swap_selection_corner))
            .on_action(window.listener_for(view, Self::push_count))
            .on_action(window.listener_for(view, Self::clear_count))
            .on_action(window.listener_for(view, Self::next_cell))
            .on_action(window.listener_for(view, Self::previous_cell))
            .on_action(window.listener_for(view, Self::edit_first_cell))
            .on_action(window.listener_for(view, Self::edit_last_cell))
            .on_action(window.listener_for(view, Self::replace_row))
            .on_action(window.listener_for(view, Self::clear_cells))
            .on_action(window.listener_for(view, Self::open_row))
            .on_action(window.listener_for(view, Self::increment_cell))
            .on_action(window.listener_for(view, Self::decrement_cell))
            .on_action(window.listener_for(view, Self::repeat_last_change))
            .on_action(window.listener_for(view, Self::copy_rows_to))
            .on_action(window.listener_for(view, Self::delete_rows_to))
            .on_action(window.listener_for(view, Self::paste))
            .on_action(window.listener_for(view, Self::search_for_cell))
            .on_action(window.listener_for(view, Self::copy_cells))
            .on_action(window.listener_for(view, Self::copy_rows))
            .on_action(window.listener_for(view, Self::edit_cell))
            .on_action(window.listener_for(view, Self::edit_cell_at_start))
            .on_action(window.listener_for(view, Self::edit_cell_at_end))
            .on_action(window.listener_for(view, Self::replace_cell))
            .on_action(window.listener_for(view, Self::edit_cell_in_window))
            .on_action(window.listener_for(view, Self::set_null))
            .on_action(window.listener_for(view, Self::refresh_results))
            .on_action(window.listener_for(view, Self::show_query))
            .on_action(window.listener_for(view, Self::new_row))
            .on_action(window.listener_for(view, Self::duplicate_row))
            .on_action(window.listener_for(view, Self::delete_rows))
            .on_action(window.listener_for(view, Self::undo_change))
            .on_action(window.listener_for(view, Self::redo_change))
            .on_action(window.listener_for(view, Self::discard_changes))
            .on_action(window.listener_for(view, Self::follow_foreign_key))
            .on_action(window.listener_for(view, Self::load_more))
            .on_action(window.listener_for(view, Self::export_results))
            .on_action(window.listener_for(view, Self::copy_results_as))
            .on_action(window.listener_for(view, Self::save_changes))
            .on_action(window.listener_for(view, Self::filter_rows))
            .on_action(window.listener_for(view, Self::view_cell))
            .on_action(window.listener_for(view, Self::show_referencing_rows))
            .on_action(window.listener_for(view, Self::show_table_structure))
            .on_action(window.listener_for(view, Self::pin_results))
            .on_action(window.listener_for(view, Self::compare_with_pinned))
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_working = self.session_claim.is_some();
        let message = match &self.status {
            ResultsStatus::Idle | ResultsStatus::Failed(_) => None,
            ResultsStatus::Working(activity) => Some((*activity).into()),
            ResultsStatus::Cancelling => Some("Cancelling…".into()),
            ResultsStatus::Finished(message) => Some(message.clone()),
        };
        let change_count = self.staged.change_count();
        let mode_name = match self.mode {
            vim::Mode::Normal => None,
            vim::Mode::Visual => Some("VISUAL"),
            vim::Mode::VisualLine => Some("V-LINE"),
        };
        h_flex()
            .flex_none()
            .w_full()
            .justify_between()
            .gap_2()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().toolbar_background)
            .child(
                h_flex()
                    .gap_2()
                    .children(color_stripe(self.connection.safeguards.color, cx))
                    .when_some(mode_name, |this, mode_name| {
                        this.child(Label::new(mode_name).size(LabelSize::Small))
                    })
                    .when_some(self.pending_count, |this, count| {
                        this.child(
                            Label::new(count.to_string())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .child(Label::new(self.summary.clone()).size(LabelSize::Small))
                    .when(change_count > 0, |this| {
                        this.child(
                            Label::new(unsaved_changes(change_count))
                                .size(LabelSize::Small)
                                .color(Color::Modified),
                        )
                    })
                    .when_some(self.selection_totals.clone(), |this, totals| {
                        this.child(
                            div()
                                .id("selection-totals")
                                .tooltip(Tooltip::text(totals.tooltip))
                                .child(
                                    Label::new(totals.label)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                    })
                    .when(is_working, |this| this.child(SpinnerLabel::new()))
                    .when_some(message, |this, message: SharedString| {
                        this.child(Label::new(message).size(LabelSize::Small))
                    })
                    .when(matches!(self.status, ResultsStatus::Failed(_)), |this| {
                        this.child(
                            Label::new("Failed")
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(self.can_load_more(), |this| {
                        this.child(
                            Button::new("load-more", "Load more")
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.load_more(&crate::LoadMoreRows, window, cx);
                                })),
                        )
                    })
                    .child(
                        Label::new(self.connection.kind.label())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(access_label(self.connection.read_only))
                    .when(is_working, |this| {
                        this.child(
                            Button::new("cancel-statement", "Cancel")
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cancel_query(&CancelQuery, window, cx);
                                })),
                        )
                    }),
            )
    }
}

fn unsaved_changes(count: usize) -> String {
    let noun = if count == 1 { "change" } else { "changes" };
    format!("{count} unsaved {noun}")
}

pub fn access_label(read_only: bool) -> Label {
    let (text, color) = if read_only {
        ("Read-only", Color::Muted)
    } else {
        ("Writable", Color::Warning)
    };
    Label::new(text).size(LabelSize::Small).color(color)
}

pub fn summary(output: &QueryOutput, elapsed: Duration, row_limit: usize) -> String {
    let milliseconds = elapsed.as_millis();
    if output.truncated {
        let limit = if output.rows.len() == row_limit {
            format!("First {row_limit} rows")
        } else {
            format!("First {} rows (size limit)", output.rows.len())
        };
        let reset = if output.session_reset {
            "; session reset, open transactions were rolled back"
        } else {
            ""
        };
        return format!("{limit} in {milliseconds} ms{reset}");
    }
    let count = if output.columns.is_empty() {
        output.rows_affected.unwrap_or(0)
    } else {
        output.rows.len() as u64
    };
    let noun = if count == 1 { "row" } else { "rows" };
    let verb = if output.columns.is_empty() && count > 0 {
        " affected"
    } else {
        ""
    };
    format!("{count} {noun}{verb} in {milliseconds} ms")
}

fn shared_rows(rows: Vec<Vec<Option<String>>>) -> Vec<Vec<Option<SharedString>>> {
    rows.into_iter()
        .map(|cells| {
            cells
                .into_iter()
                .map(|text| text.map(SharedString::from))
                .collect()
        })
        .collect()
}

fn cell_text(cell: &Option<SharedString>) -> SharedString {
    cell.clone().unwrap_or_else(|| "NULL".into())
}

fn table_rows(rows: &[Vec<Option<SharedString>>], columns: usize) -> Vec<TableRow<TableCell>> {
    rows.iter()
        .map(|cells| {
            let cells = cells
                .iter()
                .map(|cell| TableCell::Generated(cell_text(cell)))
                .collect();
            TableRow::from_vec(cells, columns)
        })
        .collect()
}

fn table_contents(columns: &[String], rows: &[Vec<Option<SharedString>>]) -> TableLikeContent {
    TableLikeContent {
        number_of_cols: columns.len(),
        headers: TableRow::from_vec(
            columns
                .iter()
                .map(|name| TableCell::Generated(name.clone().into()))
                .collect(),
            columns.len(),
        ),
        rows: table_rows(rows, columns.len()),
        line_numbers: (1..=rows.len()).map(LineNumber::Line).collect(),
    }
}

impl Render for ResultsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut key_context = KeyContext::default();
        key_context.add("DatabaseResults");
        key_context.set(
            "results_mode",
            match self.mode {
                vim::Mode::Normal => "normal",
                vim::Mode::Visual => "visual",
                vim::Mode::VisualLine => "visual_line",
            },
        );
        if self.pending_count.is_some() {
            key_context.add("count");
        }
        if self.session_claim.is_some() {
            key_context.add("running");
        }

        Self::register_actions(v_flex(), &cx.entity(), window)
            .key_context(key_context)
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .capture_action(cx.listener(Self::move_by_count))
            .capture_action(cx.listener(Self::extend_by_count))
            .on_action(cx.listener(Self::save_action))
            .child(self.render_toolbar(cx))
            .children(self.render_filter_bar(cx))
            .child(div().flex_1().min_h_0().child(self.table.clone()))
            .when(self.can_add_rows(cx), |this| {
                this.child(self.render_new_row_line(cx))
            })
            .child(self.render_status_bar(cx))
            .children(self.render_context_menu())
            .when_some(
                match &self.status {
                    ResultsStatus::Failed(message) => Some(message.clone()),
                    _ => None,
                },
                |this, message| {
                    this.child(
                        div()
                            .id("results-error")
                            .flex_none()
                            .max_h(rems(10.))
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

impl Focusable for ResultsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ItemEvent> for ResultsView {}

impl Item for ResultsView {
    type Event = ItemEvent;

    fn to_item_events(event: &ItemEvent, f: &mut dyn FnMut(ItemEvent)) {
        f(*event);
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.title.clone()
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        let icon = match self.tab_id {
            id if self.is_pinned(id, cx) => IconName::Pin,
            _ => IconName::Table,
        };
        Some(tab_icon(icon, self.connection.safeguards.color, cx))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let single_line = self
            .statement
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let statement = util::truncate_and_trailoff(&single_line, MAX_TOOLTIP_CHARACTERS);
        Some(if self.is_pinned(self.tab_id, cx) {
            format!("Pinned for comparison: {statement}").into()
        } else {
            statement.into()
        })
    }

    fn on_removed(&self, cx: &mut Context<Self>) {
        // Panes also remove tabs that only move elsewhere, which are added again right away.
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            this.update(cx, |this, cx| {
                if !is_open::<Self>(&this.workspace, cx.entity_id(), cx) {
                    this.stop_statement(cx);
                }
            })
            .log_err();
        });
    }

    fn is_dirty(&self, _: &App) -> bool {
        !self.staged.is_empty()
    }

    fn as_searchable(
        &self,
        handle: &Entity<Self>,
        _: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(handle.clone()))
    }

    fn can_save(&self, _: &App) -> bool {
        true
    }

    // Panes only ask before closing unsaved items that are the sole view of what they hold.
    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn save(
        &mut self,
        _: SaveOptions,
        _: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.begin_save(window, cx)
    }

    fn reload(
        &mut self,
        _: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.discard_staged(cx);
        Task::ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_summary() {
        let output = |rows: usize| QueryOutput {
            columns: vec!["id".into()],
            rows: (0..rows).map(|row| vec![Some(row.to_string())]).collect(),
            ..QueryOutput::default()
        };
        let elapsed = Duration::from_millis(12);
        assert_eq!(
            summary(&output(1), elapsed, MAX_QUERY_ROWS),
            "1 row in 12 ms"
        );
        assert_eq!(
            summary(&QueryOutput::default(), elapsed, MAX_QUERY_ROWS),
            "0 rows in 12 ms"
        );
        let update = QueryOutput {
            rows_affected: Some(3),
            ..QueryOutput::default()
        };
        assert_eq!(
            summary(&update, elapsed, MAX_QUERY_ROWS),
            "3 rows affected in 12 ms"
        );
        let truncated = QueryOutput {
            truncated: true,
            session_reset: true,
            ..output(MAX_QUERY_ROWS)
        };
        assert_eq!(
            summary(&truncated, elapsed, MAX_QUERY_ROWS),
            "First 1000 rows in 12 ms; session reset, open transactions were rolled back"
        );
    }

    #[test]
    fn test_session_can_only_be_claimed_once_at_a_time() {
        let session = SharedSession::default();
        let claim = session.claim();
        assert!(claim.is_some());
        assert!(session.claim().is_none());
        assert!(session.claim().is_none());
        drop(claim);
        assert!(session.claim().is_some());
    }
}
