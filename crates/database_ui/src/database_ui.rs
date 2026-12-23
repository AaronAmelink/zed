//! Browses databases and object stores, and runs queries against them.

mod cell_editor;
mod change_review;
mod choice_picker;
mod clipboard_text;
mod commands;
mod comparison;
mod comparison_view;
mod completions;
mod connection_form;
mod connection_store;
mod connections_file;
mod credentials;
mod database_panel;
mod database_settings;
mod export_format_picker;
mod history_picker;
mod parameter_modal;
mod password_prompt;
mod query_history;
mod query_view;
mod results_view;
mod safeguards;
mod selection_totals;
mod staged_changes;
mod structure_view;
mod value_viewer;

use gpui::{Action, App, EntityId, WeakEntity, actions};
use schemars::JsonSchema;
use serde::Deserialize;
use workspace::{Workspace, item::Item};

pub use credentials::DatabaseCredentialsProvider;
pub use database_panel::DatabasePanel;
pub use query_view::QueryView;

actions!(
    database,
    [
        /// Toggles focus on the database panel.
        ToggleFocus,
        /// Opens the file that lists your database connections.
        EditConnections,
        /// Opens a form that adds a database connection.
        AddConnection,
        /// Opens a form that edits the selected connection.
        EditConnection,
        /// Tries to connect with the settings in the connection form.
        TestConnection,
        /// Expands the selected entry in the database panel.
        ExpandSelectedEntry,
        /// Collapses the selected entry in the database panel, or selects its parent.
        CollapseSelectedEntry,
        /// Reloads the selected entry in the database panel, or a table's structure.
        Refresh,
        /// Closes the connection that the selected entry belongs to.
        Disconnect,
        /// Opens the first query tab of a connection.
        OpenQuery,
        /// Opens a new, empty query tab.
        NewQuery,
        /// Lists the saved query files of a connection, to open one.
        OpenSavedQuery,
        /// Searches the tables, views and collections of a connection, to open one.
        OpenTable,
        /// Saves the staged changes to the query results after a review.
        SaveChanges,
        /// Adds a condition to the query of the results, so that the server filters the rows.
        FilterRows,
        /// Shows how the server would run the statement at the cursor, without running it.
        ExplainQuery,
        /// Shows the full value of the focused cell.
        ViewCell,
        /// Runs the selected text, or the statement at the cursor.
        RunQuery,
        /// Stops the running query.
        CancelQuery,
        /// Starts or stops extending the selection in the query results.
        ToggleVisualMode,
        /// Starts or stops selecting whole rows of the query results.
        ToggleVisualLineMode,
        /// Moves the cursor to the opposite corner of the selection.
        SwapSelectionCorner,
        /// Forgets the typed count and leaves visual mode.
        ClearCount,
        /// Moves to the next cell, continuing on the next row.
        NextCell,
        /// Moves to the previous cell, continuing on the previous row.
        PreviousCell,
        /// Edits the first editable cell of the row.
        EditFirstCell,
        /// Edits the last editable cell of the row.
        EditLastCell,
        /// Types a new value for the first editable cell of the row.
        ReplaceRow,
        /// Sets the focused or selected cells to NULL, or back to the default in a new row.
        ClearCells,
        /// Stages a new row and edits its first cell.
        OpenRow,
        /// Adds to the number in the focused cell.
        IncrementCell,
        /// Subtracts from the number in the focused cell.
        DecrementCell,
        /// Makes the last change again at the cursor.
        RepeatLastChange,
        /// Stages the rows or cells on the clipboard.
        PasteCells,
        /// Searches the results for the value of the focused cell.
        SearchForCell,
        /// Copies the selected cells of the query results.
        CopyCells,
        /// Copies the selected rows of the query results.
        CopyRows,
        /// Edits the focused cell of the query results, with its value selected.
        EditCell,
        /// Edits the focused cell of the query results, with the cursor before its value.
        EditCellAtStart,
        /// Edits the focused cell of the query results, with the cursor after its value.
        EditCellAtEnd,
        /// Types a new value for the focused cell of the query results.
        ReplaceCell,
        /// Edits the focused cell of the query results in a window.
        EditCellInWindow,
        /// Runs the statement of the query results again.
        RefreshResults,
        /// Shows the query editor that the results came from.
        ShowQuery,
        /// Stages a new row at the bottom of the query results.
        NewRow,
        /// Stages a copy of the current row, without its primary key.
        DuplicateRow,
        /// Stages the deletion of the current or selected rows, or restores them.
        DeleteRows,
        /// Reverts the last unsaved change to the query results.
        UndoChange,
        /// Stages the last reverted change to the query results again.
        RedoChange,
        /// Throws away all unsaved changes to the query results.
        DiscardChanges,
        /// Opens the row that the focused cell's foreign key points to.
        FollowForeignKey,
        /// Runs the statement of a truncated result again for more rows.
        LoadMoreRows,
        /// Writes the rows of the query results to a file.
        ExportResults,
        /// Copies the rows of the query results as CSV, JSON or INSERT statements.
        CopyResultsAs,
        /// Searches the statements that were run on this connection.
        OpenQueryHistory,
        /// Stores a null in the cell that is being edited.
        SaveNull,
        /// Opens the rows of other tables that reference the focused row.
        ShowReferencingRows,
        /// Shows the columns, indexes, keys and definition of a table.
        ShowTableStructure,
        /// Moves to the next section of a table's structure.
        NextStructureSection,
        /// Moves to the previous section of a table's structure.
        PreviousStructureSection,
        /// Scrolls a table's structure down by a page.
        ScrollStructurePageDown,
        /// Scrolls a table's structure up by a page.
        ScrollStructurePageUp,
        /// Keeps the query results to compare others with, or lets go of them.
        PinResults,
        /// Opens the differences between the pinned results and these.
        CompareWithPinned,
        /// Shows or hides the rows of a comparison that didn't change.
        ToggleUnchangedRows,
    ]
);

/// Adds a digit to the count of the next command in the query results.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema, Action)]
#[action(namespace = database)]
pub struct PushCount(pub usize);

/// Which rows a command covers, starting at the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RowMotion {
    Down,
    Up,
    Last,
    First,
}

/// Stages the deletion of the rows from the cursor to where the motion goes.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema, Action)]
#[action(namespace = database)]
pub struct DeleteRowsTo {
    pub motion: RowMotion,
}

/// Copies the rows from the cursor to where the motion goes.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema, Action)]
#[action(namespace = database)]
pub struct CopyRowsTo {
    pub motion: RowMotion,
}

pub fn init(cx: &mut App) {
    credentials::move_development_credentials(cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| commands::register(workspace))
        .detach();
}

/// Whether a tab is in one of the workspace's panes. A tab that was moved still is.
fn is_open<T: Item>(workspace: &WeakEntity<Workspace>, id: EntityId, cx: &App) -> bool {
    workspace.upgrade().is_some_and(|workspace| {
        workspace
            .read(cx)
            .items_of_type::<T>(cx)
            .any(|item| item.entity_id() == id)
    })
}

/// Joins an error with its causes, leaving out causes that the text before them already includes.
fn error_message(error: &anyhow::Error) -> String {
    let mut message = String::new();
    for cause in error.chain().map(|cause| cause.to_string()) {
        if message.is_empty() {
            message = cause;
        } else if !message.contains(&cause) {
            message = format!("{message}: {cause}");
        }
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_message_does_not_repeat_causes() {
        let error = anyhow::anyhow!("no such table: users")
            .context("database error: no such table: users")
            .context("could not connect to local");
        assert_eq!(
            error_message(&error),
            "could not connect to local: database error: no such table: users"
        );
    }
}
