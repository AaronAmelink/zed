use anyhow::{Context as _, Result, anyhow, bail, ensure};

use crate::{
    DatabaseKind, DocumentId, QuerySession, SqlDialect,
    cell_edit::{CellEdit, SqlSource},
    mongo,
    sql::{ColumnFill, SqlClient, SqlConnection, StoredColumn, server_error},
};

const SAVEPOINT: &str = "zed_row_changes";
const READ_BACK_SAVEPOINT: &str = "zed_read_back";

/// A change to one row of the table or collection behind a query result. `row` is the row as the
/// query returned it, which identifies the row to change. Values are by result column.
#[derive(Clone, Debug, PartialEq)]
pub enum RowChange {
    Update {
        row: Vec<Option<String>>,
        document_id: Option<DocumentId>,
        values: Vec<(usize, Option<String>)>,
    },
    /// Columns without a value get the database's default.
    Insert {
        values: Vec<(usize, Option<String>)>,
    },
    Delete {
        row: Vec<Option<String>>,
        document_id: Option<DocumentId>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum AppliedCell {
    /// The text of the cell as the server now has it. `None` is a database null.
    Stored(Option<String>),
    /// The query computes this column, so the server stores no value for it.
    Computed,
}

/// What one [`RowChange`] left behind.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppliedRow {
    /// The row in result column order. `None` for deleted rows, and for rows that were written
    /// but couldn't be read back.
    pub cells: Option<Vec<AppliedCell>>,
    pub document_id: Option<DocumentId>,
}

/// Checks whether rows can be inserted into and deleted from what a result came from. Whether a
/// row can be identified is only known once the server has been asked for the primary key.
pub fn ensure_rows_editable(kind: DatabaseKind, statement: &str, columns: &[String]) -> Result<()> {
    match SqlDialect::for_kind(kind) {
        Some(dialect) => {
            let source = SqlSource::parse(dialect, statement, columns)?;
            ensure!(
                source.columns.iter().any(Option::is_some),
                "every column of this result is computed by the query"
            );
        }
        None => {
            ensure!(kind == DatabaseKind::Mongo, "this result can't be edited");
            mongo::edit_source(statement)?;
        }
    }
    Ok(())
}

/// Which columns of a result matter when a new row is made from an existing one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DuplicableColumns {
    /// Result columns whose values a copy takes over.
    pub copied: Vec<usize>,
    /// Result columns of the primary key, which a copy needs new values for.
    pub key: Vec<usize>,
    /// Result columns that the database fills in itself.
    pub generated: Vec<usize>,
}

/// The order to apply changes in: deletes free up keys and unique values for updates, which in
/// turn free them up for inserts.
pub(crate) fn execution_order(changes: &[RowChange]) -> Vec<(usize, &RowChange)> {
    let mut ordered = changes.iter().enumerate().collect::<Vec<_>>();
    ordered.sort_by_key(|(_, change)| match change {
        RowChange::Delete { .. } => 0,
        RowChange::Update { .. } => 1,
        RowChange::Insert { .. } => 2,
    });
    ordered
}

/// An applied change that has yet to be read back.
struct Written {
    change_index: usize,
    /// Selects the row as it is after the change.
    condition: Option<String>,
    /// The result's columns as the insert returned them.
    returned: Option<Vec<Option<String>>>,
    is_deleted: bool,
}

/// The table behind a result, with what its catalog says about it.
struct EditedTable {
    dialect: SqlDialect,
    source: SqlSource,
    stored_columns: Vec<StoredColumn>,
}

struct Assignment<'table> {
    column: &'table StoredColumn,
    literal: String,
    is_given: bool,
}

#[derive(Debug, PartialEq)]
struct PlannedChange {
    change_index: usize,
    statement: String,
    kind: PlannedKind,
}

#[derive(Debug, PartialEq)]
enum PlannedKind {
    Delete {
        condition: String,
    },
    Update {
        condition: String,
        updated_condition: String,
    },
    Insert(InsertedKey),
}

/// How to find an inserted row again.
#[derive(Debug, PartialEq)]
enum InsertedKey {
    /// The statement returns the result's columns followed by these key columns.
    Returned(Vec<String>),
    Given(String),
    /// MySQL generates the value of `column`; the other key columns were given.
    LastInsertId {
        column: String,
        conditions: Vec<String>,
    },
    Unknown,
}

impl EditedTable {
    async fn load(
        connection: &mut SqlConnection,
        dialect: SqlDialect,
        statement: &str,
        columns: &[String],
    ) -> Result<Self> {
        let source = SqlSource::parse(dialect, statement, columns)?;
        let stored_columns = connection.stored_columns(dialect, &source.table).await?;
        Ok(Self {
            dialect,
            source,
            stored_columns,
        })
    }

    fn name(&self) -> String {
        self.source.table.join(".")
    }

    fn quoted_name(&self) -> String {
        self.dialect.quote_table(&self.source.table)
    }

    fn column(&self, name: &str) -> Result<&StoredColumn> {
        self.stored_columns
            .iter()
            .find(|column| self.dialect.names_match(&column.name, name))
            .with_context(|| format!("{} has no column {name}", self.name()))
    }

    fn literal(&self, value: Option<&str>, column: &StoredColumn) -> String {
        match value {
            Some(text) => self.dialect.value_literal(text, &column.type_name),
            None => "NULL".to_string(),
        }
    }

    fn equals(&self, column: &str, literal: &str) -> String {
        format!("{} = {literal}", self.dialect.quote_identifier(column))
    }

    fn assignments(&self, values: &[(usize, Option<String>)]) -> Result<Vec<Assignment<'_>>> {
        let mut assignments: Vec<Assignment> = Vec::with_capacity(values.len());
        for (index, value) in values {
            let column = self.column(self.source.stored_column(*index)?)?;
            ensure!(
                assignments
                    .iter()
                    .all(|assignment| assignment.column.name != column.name),
                "the column {} is given two values",
                column.name
            );
            assignments.push(Assignment {
                column,
                literal: self.literal(value.as_deref(), column),
                is_given: value.is_some(),
            });
        }
        Ok(assignments)
    }

    fn key_columns(&self) -> impl Iterator<Item = &StoredColumn> {
        self.stored_columns.iter().filter(|column| column.is_key)
    }

    /// The key columns of an original row, with their values as literals.
    fn row_key(&self, row: &[Option<String>]) -> Result<Vec<(&StoredColumn, String)>> {
        let key = self
            .key_columns()
            .map(|key_column| {
                let index = self
                    .source
                    .columns
                    .iter()
                    .position(|name| {
                        name.as_ref()
                            .is_some_and(|name| self.dialect.names_match(name, &key_column.name))
                    })
                    .with_context(|| {
                        format!(
                            "add the primary key column {} to the query to edit its result",
                            key_column.name
                        )
                    })?;
                let value = row
                    .get(index)
                    .and_then(|value| value.as_deref())
                    .context("the primary key of this row is null")?;
                Ok((key_column, self.literal(Some(value), key_column)))
            })
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            !key.is_empty(),
            "{} has no primary key, so its rows can't be told apart",
            self.name()
        );
        Ok(key)
    }

    fn condition(&self, key: &[(&StoredColumn, String)]) -> String {
        key.iter()
            .map(|(column, literal)| self.equals(&column.name, literal))
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    /// The quoted columns of the table that the result shows.
    fn selected_columns(&self) -> Vec<String> {
        self.source
            .columns
            .iter()
            .flatten()
            .map(|name| self.dialect.quote_identifier(name))
            .collect()
    }

    fn cells(&self, values: Vec<Option<String>>) -> Vec<AppliedCell> {
        let mut values = values.into_iter();
        self.source
            .columns
            .iter()
            .map(|column| match column {
                Some(_) => AppliedCell::Stored(values.next().flatten()),
                None => AppliedCell::Computed,
            })
            .collect()
    }

    fn duplicable_columns(&self) -> Result<DuplicableColumns> {
        let mut columns = DuplicableColumns::default();
        for (index, name) in self.source.columns.iter().enumerate() {
            let Some(name) = name else { continue };
            let column = self.column(name)?;
            if column.fill != ColumnFill::Ordinary {
                columns.generated.push(index);
            }
            if column.is_key {
                columns.key.push(index);
            } else if column.fill == ColumnFill::Ordinary {
                columns.copied.push(index);
            }
        }
        Ok(columns)
    }

    fn plan(&self, changes: &[RowChange]) -> Result<Vec<PlannedChange>> {
        execution_order(changes)
            .into_iter()
            .map(|(change_index, change)| {
                let (statement, kind) = match change {
                    RowChange::Delete { row, .. } => self.plan_delete(row)?,
                    RowChange::Update { row, values, .. } => self.plan_update(row, values)?,
                    RowChange::Insert { values } => self.plan_insert(values)?,
                };
                Ok(PlannedChange {
                    change_index,
                    statement,
                    kind,
                })
            })
            .collect()
    }

    fn plan_delete(&self, row: &[Option<String>]) -> Result<(String, PlannedKind)> {
        let condition = self.condition(&self.row_key(row)?);
        let statement = format!("DELETE FROM {} WHERE {condition};", self.quoted_name());
        Ok((statement, PlannedKind::Delete { condition }))
    }

    fn plan_update(
        &self,
        row: &[Option<String>],
        values: &[(usize, Option<String>)],
    ) -> Result<(String, PlannedKind)> {
        let assignments = self.assignments(values)?;
        ensure!(!assignments.is_empty(), "there are no values to change");
        let mut key = self.row_key(row)?;
        let condition = self.condition(&key);
        for (key_column, literal) in &mut key {
            if let Some(assignment) = assignments
                .iter()
                .find(|assignment| assignment.column.name == key_column.name)
            {
                literal.clone_from(&assignment.literal);
            }
        }
        let new_values = assignments
            .iter()
            .map(|assignment| self.equals(&assignment.column.name, &assignment.literal))
            .collect::<Vec<_>>()
            .join(", ");
        let statement = format!(
            "UPDATE {} SET {new_values} WHERE {condition};",
            self.quoted_name()
        );
        let updated_condition = self.condition(&key);
        Ok((
            statement,
            PlannedKind::Update {
                condition,
                updated_condition,
            },
        ))
    }

    fn plan_insert(&self, values: &[(usize, Option<String>)]) -> Result<(String, PlannedKind)> {
        let assignments = self.assignments(values)?;
        let names = assignments
            .iter()
            .map(|assignment| self.dialect.quote_identifier(&assignment.column.name))
            .collect::<Vec<_>>()
            .join(", ");
        let literals = assignments
            .iter()
            .map(|assignment| assignment.literal.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let mut statement = format!("INSERT INTO {}", self.quoted_name());
        if assignments.is_empty() && self.dialect != SqlDialect::MySql {
            statement.push_str(" DEFAULT VALUES");
        } else {
            statement.push_str(&format!(" ({names}) VALUES ({literals})"));
        }

        let key = if self.dialect == SqlDialect::MySql {
            self.mysql_inserted_key(&assignments)
        } else {
            let key_names = self
                .key_columns()
                .map(|column| column.name.clone())
                .collect::<Vec<_>>();
            let returned = self
                .selected_columns()
                .into_iter()
                .chain(
                    key_names
                        .iter()
                        .map(|name| self.dialect.quote_identifier(name)),
                )
                .collect::<Vec<_>>()
                .join(", ");
            statement.push_str(&format!(" RETURNING {returned}"));
            InsertedKey::Returned(key_names)
        };
        statement.push(';');
        Ok((statement, PlannedKind::Insert(key)))
    }

    fn mysql_inserted_key(&self, assignments: &[Assignment]) -> InsertedKey {
        let mut conditions = Vec::new();
        let mut generated = None;
        for key_column in self.key_columns() {
            let is_auto_increment = key_column.fill == ColumnFill::AutoIncrement;
            let given = assignments.iter().find(|assignment| {
                assignment.column.name == key_column.name
                    && assignment.is_given
                    // MySQL replaces a zero with the next number.
                    && !(is_auto_increment && matches!(assignment.literal.as_str(), "0" | "'0'"))
            });
            match given {
                Some(assignment) => {
                    conditions.push(self.equals(&key_column.name, &assignment.literal))
                }
                None if is_auto_increment => generated = Some(key_column.name.clone()),
                None => return InsertedKey::Unknown,
            }
        }
        match generated {
            Some(column) => InsertedKey::LastInsertId { column, conditions },
            None if conditions.is_empty() => InsertedKey::Unknown,
            None => InsertedKey::Given(conditions.join(" AND ")),
        }
    }

    async fn write(
        &self,
        connection: &mut SqlConnection,
        planned: PlannedChange,
    ) -> Result<Written> {
        let PlannedChange {
            change_index,
            statement,
            kind,
        } = planned;
        let action = match &kind {
            PlannedKind::Delete { condition } => format!("deleting the row where {condition}"),
            PlannedKind::Update { condition, .. } => format!("updating the row where {condition}"),
            PlannedKind::Insert(_) => "inserting a row".to_string(),
        };
        let output = connection
            .collect(&statement, 2)
            .await
            .map_err(|error| anyhow!("{action} failed: {}", server_error(error)))?;
        let count = output.rows_affected.unwrap_or(0);

        let mut written = Written {
            change_index,
            condition: None,
            returned: None,
            is_deleted: false,
        };
        match kind {
            PlannedKind::Delete { condition } => {
                ensure_one_row(count, &condition)?;
                written.is_deleted = true;
            }
            PlannedKind::Update {
                condition,
                updated_condition,
            } => {
                ensure_one_row(count, &condition)?;
                written.condition = Some(updated_condition);
            }
            PlannedKind::Insert(key) => {
                ensure!(count == 1, "the database did not insert the row");
                match key {
                    InsertedKey::Returned(key_names) => {
                        if let Some(mut returned) = output.rows.into_iter().next() {
                            let selected_count = returned.len().saturating_sub(key_names.len());
                            let key_values = returned.split_off(selected_count);
                            written.condition = self.returned_condition(&key_names, key_values)?;
                            written.returned = Some(returned);
                        }
                    }
                    InsertedKey::Given(condition) => written.condition = Some(condition),
                    InsertedKey::LastInsertId {
                        column,
                        mut conditions,
                    } => {
                        let generated = connection
                            .collect("SELECT LAST_INSERT_ID()", 1)
                            .await
                            .ok()
                            .and_then(|output| {
                                output.rows.into_iter().next()?.into_iter().next()?
                            });
                        if let Some(value) = generated {
                            let column = self.column(&column)?;
                            let literal = self.literal(Some(&value), column);
                            conditions.push(self.equals(&column.name, &literal));
                            written.condition = Some(conditions.join(" AND "));
                        }
                    }
                    InsertedKey::Unknown => {}
                }
            }
        }
        Ok(written)
    }

    fn returned_condition(
        &self,
        key_names: &[String],
        key_values: Vec<Option<String>>,
    ) -> Result<Option<String>> {
        let mut conditions = Vec::with_capacity(key_names.len());
        for (name, value) in key_names.iter().zip(key_values) {
            let Some(value) = value else {
                return Ok(None);
            };
            let column = self.column(name)?;
            conditions.push(self.equals(&column.name, &self.literal(Some(&value), column)));
        }
        Ok((!conditions.is_empty()).then(|| conditions.join(" AND ")))
    }

    /// Runs inside the transaction of the changes. The savepoint keeps a failed read from
    /// aborting that transaction, so an error here means the transaction is unusable.
    async fn read_back(
        &self,
        connection: &mut SqlConnection,
        condition: &str,
    ) -> Result<Option<Vec<Option<String>>>> {
        let columns = self.selected_columns().join(", ");
        if columns.is_empty() {
            return Ok(None);
        }
        let select = format!(
            "SELECT {columns} FROM {} WHERE {condition}",
            self.quoted_name()
        );
        connection
            .execute(&format!("SAVEPOINT {READ_BACK_SAVEPOINT}"))
            .await?;
        let row = match connection.collect(&select, 1).await {
            Ok(output) => output.rows.into_iter().next(),
            Err(_) => {
                connection
                    .execute(&format!("ROLLBACK TO SAVEPOINT {READ_BACK_SAVEPOINT}"))
                    .await?;
                None
            }
        };
        connection
            .execute(&format!("RELEASE SAVEPOINT {READ_BACK_SAVEPOINT}"))
            .await?;
        Ok(row)
    }

    async fn write_all(
        &self,
        connection: &mut SqlConnection,
        planned: Vec<PlannedChange>,
    ) -> Result<Vec<AppliedRow>> {
        let mut written = Vec::with_capacity(planned.len());
        for change in planned {
            written.push(self.write(connection, change).await?);
        }
        // Reading only now shows what later changes and triggers did to earlier rows.
        written.sort_by_key(|written| written.change_index);
        let mut applied = Vec::with_capacity(written.len());
        for written in written {
            let mut values = None;
            if !written.is_deleted {
                if let Some(condition) = &written.condition {
                    values = self.read_back(connection, condition).await?;
                }
                values = values.or(written.returned);
            }
            applied.push(AppliedRow {
                cells: values.map(|values| self.cells(values)),
                document_id: None,
            });
        }
        Ok(applied)
    }
}

fn ensure_one_row(count: u64, condition: &str) -> Result<()> {
    match count {
        0 => bail!("the row where {condition} no longer exists, or its primary key has changed"),
        1 => Ok(()),
        count => bail!("{count} rows match {condition}, so none of them were changed"),
    }
}

/// Whether the changes got a transaction of their own or joined one that the user had open.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TransactionScope {
    OwnTransaction,
    Savepoint,
}

impl TransactionScope {
    fn commit_statement(self) -> String {
        match self {
            TransactionScope::OwnTransaction => "COMMIT".to_string(),
            TransactionScope::Savepoint => format!("RELEASE SAVEPOINT {SAVEPOINT}"),
        }
    }

    fn rollback_statements(self) -> Vec<String> {
        match self {
            TransactionScope::OwnTransaction => vec!["ROLLBACK".to_string()],
            TransactionScope::Savepoint => vec![
                format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}"),
                format!("RELEASE SAVEPOINT {SAVEPOINT}"),
            ],
        }
    }
}

impl SqlConnection {
    async fn execute(&mut self, sql: &str) -> Result<(), sqlx::Error> {
        self.collect(sql, 1).await?;
        Ok(())
    }

    async fn begin_changes(&mut self, dialect: SqlDialect) -> Result<TransactionScope> {
        let savepoint = format!("SAVEPOINT {SAVEPOINT}");
        match dialect {
            SqlDialect::Postgres => match self.execute(&savepoint).await {
                Ok(()) => Ok(TransactionScope::Savepoint),
                // "SAVEPOINT can only be used in transaction blocks"
                Err(error)
                    if error
                        .as_database_error()
                        .and_then(|error| error.code())
                        .is_some_and(|code| code == "25P01") =>
                {
                    self.execute("BEGIN").await?;
                    Ok(TransactionScope::OwnTransaction)
                }
                Err(error) => Err(server_error(error)),
            },
            // Outside a transaction MySQL accepts a savepoint and then forgets it.
            SqlDialect::MySql => {
                self.execute(&savepoint).await?;
                match self
                    .execute(&format!("RELEASE SAVEPOINT {SAVEPOINT}"))
                    .await
                {
                    Ok(()) => {
                        self.execute(&savepoint).await?;
                        Ok(TransactionScope::Savepoint)
                    }
                    Err(error)
                        if error
                            .as_database_error()
                            .and_then(|error| {
                                error.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
                            })
                            .is_some_and(|error| error.number() == 1305) =>
                    {
                        self.execute("START TRANSACTION").await?;
                        Ok(TransactionScope::OwnTransaction)
                    }
                    Err(error) => Err(error.into()),
                }
            }
            // Releasing the outermost savepoint commits, so one statement covers both cases.
            SqlDialect::Sqlite => {
                self.execute(&savepoint).await?;
                Ok(TransactionScope::Savepoint)
            }
        }
    }

    async fn roll_back(&mut self, scope: TransactionScope) -> Result<(), sqlx::Error> {
        for statement in scope.rollback_statements() {
            self.execute(&statement).await?;
        }
        Ok(())
    }
}

impl SqlClient {
    pub async fn duplicable_columns(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
    ) -> Result<DuplicableColumns> {
        let mut checkout = self.checkout(session).await?;
        let duplicable = async {
            EditedTable::load(&mut checkout.connection, self.dialect(), statement, columns)
                .await?
                .duplicable_columns()
        }
        .await;
        checkout.finish(duplicable)
    }

    pub async fn change_statements(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
        changes: &[RowChange],
    ) -> Result<Vec<String>> {
        let mut checkout = self.checkout(session).await?;
        let statements = async {
            let table =
                EditedTable::load(&mut checkout.connection, self.dialect(), statement, columns)
                    .await?;
            let planned = table.plan(changes)?;
            Ok(planned.into_iter().map(|change| change.statement).collect())
        }
        .await;
        checkout.finish(statements)
    }

    /// Runs in the session of the query, so that the changes join a transaction that is open
    /// there. Either all of them are applied or none.
    pub async fn apply_changes(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
        changes: &[RowChange],
    ) -> Result<Vec<AppliedRow>> {
        ensure!(!self.read_only, "this connection is read-only");
        if changes.is_empty() {
            return Ok(Vec::new());
        }
        let dialect = self.dialect();
        let mut checkout = self.checkout(session).await?;
        let prepared = async {
            let table =
                EditedTable::load(&mut checkout.connection, dialect, statement, columns).await?;
            let planned = table.plan(changes)?;
            let scope = checkout.connection.begin_changes(dialect).await?;
            Ok((table, planned, scope))
        }
        .await;
        let (table, planned, scope) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return checkout.finish(Err(error)),
        };

        let outcome = match table.write_all(&mut checkout.connection, planned).await {
            Ok(applied) => match checkout.connection.execute(&scope.commit_statement()).await {
                Ok(()) => {
                    checkout.check_in();
                    return Ok(applied);
                }
                Err(error @ sqlx::Error::Database(_)) => {
                    anyhow!("committing the changes failed: {error}")
                }
                Err(error) => {
                    checkout.close();
                    return Err(anyhow!(
                        "the connection was lost while committing, so check whether the changes \
                         were applied: {error}"
                    ));
                }
            },
            Err(error) => error,
        };

        // A failed commit may have ended the transaction already, which makes rolling back a
        // harmless no-op for PostgreSQL and MySQL.
        match checkout.connection.roll_back(scope).await {
            Ok(()) => {
                checkout.check_in();
                Err(outcome)
            }
            Err(_) => {
                checkout.close();
                Err(anyhow!(
                    "{outcome}; the session was closed, which rolls back any open transaction"
                ))
            }
        }
    }

    pub async fn update_cell(
        &self,
        session: &QuerySession,
        edit: &CellEdit,
    ) -> Result<Option<String>> {
        let change = RowChange::Update {
            row: edit.row.clone(),
            document_id: None,
            values: vec![(edit.column, edit.value.clone())],
        };
        let applied = self
            .apply_changes(session, &edit.statement, &edit.columns, &[change])
            .await?;
        Ok(updated_cell(applied, edit))
    }
}

/// The edit went through, so failing to read it back must not look like a failed edit.
pub(crate) fn updated_cell(applied: Vec<AppliedRow>, edit: &CellEdit) -> Option<String> {
    let cell = applied
        .into_iter()
        .next()
        .and_then(|row| row.cells?.into_iter().nth(edit.column));
    match cell {
        Some(AppliedCell::Stored(value)) => value,
        Some(AppliedCell::Computed) | None => edit.value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{MAX_QUERY_ROWS, sql::tests::sqlite_client};

    fn text(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    fn stored(values: &[Option<&str>]) -> Option<Vec<AppliedCell>> {
        Some(
            values
                .iter()
                .map(|value| AppliedCell::Stored(value.map(str::to_string)))
                .collect(),
        )
    }

    fn update(row: &[&str], values: &[(usize, &str)]) -> RowChange {
        RowChange::Update {
            row: row.iter().map(|value| text(value)).collect(),
            document_id: None,
            values: values
                .iter()
                .map(|(column, value)| (*column, text(value)))
                .collect(),
        }
    }

    fn insert(values: &[(usize, &str)]) -> RowChange {
        RowChange::Insert {
            values: values
                .iter()
                .map(|(column, value)| (*column, text(value)))
                .collect(),
        }
    }

    fn delete(row: &[&str]) -> RowChange {
        RowChange::Delete {
            row: row.iter().map(|value| text(value)).collect(),
            document_id: None,
        }
    }

    const SELECT: &str = "SELECT id, name, status FROM items";

    async fn client_with_items(directory: &Path) -> (SqlClient, QuerySession) {
        let client = sqlite_client(directory, false).await.unwrap();
        let session = QuerySession::default();
        client
            .run(
                &session,
                "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT UNIQUE, \
                   status TEXT NOT NULL DEFAULT 'new'); \
                 INSERT INTO items VALUES (1, 'one', 'old'), (2, 'two', 'old');",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();
        (client, session)
    }

    #[tokio::test]
    async fn test_duplicable_columns() {
        let directory = tempfile::tempdir().unwrap();
        let (client, session) = client_with_items(directory.path()).await;
        let columns = ["name", "upper(name)", "id"].map(str::to_string);
        let duplicable = client
            .duplicable_columns(
                &session,
                "SELECT name, upper(name), id FROM items",
                &columns,
            )
            .await
            .unwrap();
        assert_eq!(
            duplicable,
            DuplicableColumns {
                copied: vec![0],
                key: vec![2],
                // SQLite numbers this key itself but doesn't declare it as generated.
                generated: Vec::new(),
            }
        );
    }

    async fn names(client: &SqlClient, session: &QuerySession) -> Vec<String> {
        client
            .run(
                session,
                "SELECT name FROM items ORDER BY id",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap()
            .rows
            .into_iter()
            .flatten()
            .flatten()
            .collect()
    }

    async fn apply(
        client: &SqlClient,
        session: &QuerySession,
        changes: &[RowChange],
    ) -> Result<Vec<AppliedRow>> {
        let columns = ["id", "name", "status"].map(str::to_string);
        client
            .apply_changes(session, SELECT, &columns, changes)
            .await
    }

    #[tokio::test]
    async fn test_apply_changes_returns_stored_rows_in_the_given_order() {
        let directory = tempfile::tempdir().unwrap();
        let (client, session) = client_with_items(directory.path()).await;

        // The insert and the update take names that the delete and the update give up.
        let applied = apply(
            &client,
            &session,
            &[
                insert(&[(1, "two")]),
                update(&["2", "two", "old"], &[(1, "one")]),
                delete(&["1", "one", "old"]),
                RowChange::Insert { values: Vec::new() },
            ],
        )
        .await
        .unwrap();

        assert_eq!(
            applied.into_iter().map(|row| row.cells).collect::<Vec<_>>(),
            [
                stored(&[Some("3"), Some("two"), Some("new")]),
                stored(&[Some("2"), Some("one"), Some("old")]),
                None,
                stored(&[Some("4"), None, Some("new")]),
            ]
        );
        assert_eq!(names(&client, &session).await, ["one", "two"]);
    }

    #[tokio::test]
    async fn test_failed_change_rolls_back_all_changes() {
        let directory = tempfile::tempdir().unwrap();
        let (client, session) = client_with_items(directory.path()).await;

        for (failing, expected) in [
            (delete(&["9", "nine", "old"]), "\"id\" = '9'"),
            (
                update(&["9", "nine", "old"], &[(1, "x")]),
                "no longer exists",
            ),
            (insert(&[(1, "two")]), "UNIQUE"),
        ] {
            let error = apply(
                &client,
                &session,
                &[
                    insert(&[(1, "three")]),
                    update(&["1", "one", "old"], &[(1, "changed")]),
                    failing,
                ],
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert_eq!(names(&client, &session).await, ["one", "two"]);
        }
    }

    #[tokio::test]
    async fn test_changes_join_the_open_transaction() {
        let directory = tempfile::tempdir().unwrap();
        let (client, session) = client_with_items(directory.path()).await;
        let run = async |sql: &str| client.run(&session, sql, MAX_QUERY_ROWS).await.unwrap();

        run("BEGIN").await;
        run("UPDATE items SET name = 'mine' WHERE id = 1").await;
        apply(&client, &session, &[insert(&[(1, "three")])])
            .await
            .unwrap();
        apply(
            &client,
            &session,
            &[insert(&[(1, "four")]), insert(&[(1, "two")])],
        )
        .await
        .unwrap_err();
        assert_eq!(names(&client, &session).await, ["mine", "two", "three"]);

        run("ROLLBACK").await;
        assert_eq!(names(&client, &session).await, ["one", "two"]);
    }

    #[tokio::test]
    async fn test_failed_commit_rolls_back() {
        let directory = tempfile::tempdir().unwrap();
        let client = sqlite_client(directory.path(), false).await.unwrap();
        let session = QuerySession::default();
        client
            .run(
                &session,
                "CREATE TABLE parents (id INTEGER PRIMARY KEY); \
                 CREATE TABLE children (id INTEGER PRIMARY KEY, parent INTEGER \
                   REFERENCES parents (id) DEFERRABLE INITIALLY DEFERRED);",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();
        let columns = ["id", "parent"].map(str::to_string);
        let select = "SELECT * FROM children";

        let error = client
            .apply_changes(&session, select, &columns, &[insert(&[(1, "7")])])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("FOREIGN KEY"), "{error}");
        let output = client.run(&session, select, MAX_QUERY_ROWS).await.unwrap();
        assert!(output.rows.is_empty());
        client
            .run(&session, "BEGIN; ROLLBACK", MAX_QUERY_ROWS)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_composite_keys_quoting_and_computed_columns() {
        let directory = tempfile::tempdir().unwrap();
        let client = sqlite_client(directory.path(), false).await.unwrap();
        let session = QuerySession::default();
        client
            .run(
                &session,
                "CREATE TABLE \"odd \"\"table\" (\"Tenant's\" TEXT, id INTEGER, name TEXT, \
                   PRIMARY KEY (\"Tenant's\", id)); \
                 INSERT INTO \"odd \"\"table\" VALUES ('a', 1, 'Ada'), ('b', 1, 'Bob');",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();
        let select = "SELECT \"Tenant's\", id, name, upper(name) FROM \"odd \"\"table\"";
        let columns = ["Tenant's", "id", "name", "upper(name)"].map(str::to_string);

        let applied = client
            .apply_changes(
                &session,
                select,
                &columns,
                &[
                    update(&["b", "1", "Bob", "BOB"], &[(1, "2"), (2, "'; --")]),
                    insert(&[(0, "c"), (1, "5"), (2, "Cy")]),
                ],
            )
            .await
            .unwrap();
        let cells = applied
            .into_iter()
            .map(|row| row.cells.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            cells[0],
            [
                AppliedCell::Stored(text("b")),
                AppliedCell::Stored(text("2")),
                AppliedCell::Stored(text("'; --")),
                AppliedCell::Computed,
            ]
        );
        assert_eq!(cells[1][2], AppliedCell::Stored(text("Cy")));

        let error = client
            .apply_changes(
                &session,
                select,
                &columns,
                &[update(&["a", "1", "Ada", "ADA"], &[(3, "x")])],
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("computed"), "{error}");
    }

    #[tokio::test]
    async fn test_read_only_connection_rejects_changes() {
        let directory = tempfile::tempdir().unwrap();
        client_with_items(directory.path()).await;
        let client = sqlite_client(directory.path(), true).await.unwrap();
        let session = QuerySession::default();

        let error = apply(&client, &session, &[delete(&["1", "one", "old"])])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("read-only"), "{error}");
    }

    #[test]
    fn test_futures_can_move_between_threads() {
        fn assert_send<T: Send>(_: T) {}
        fn check(client: &crate::DatabaseClient, session: &QuerySession) {
            assert_send(client.run_with_limit(session, "", 1));
            assert_send(client.change_statements(session, "", &[], &[]));
            assert_send(client.apply_changes(session, "", &[], &[]));
            assert_send(client.referenced_row(session, "", &[], &[], 0));
            assert_send(client.export(session, crate::ExportFormat::Csv, "", &[], &[]));
        }
        let _check: fn(&crate::DatabaseClient, &QuerySession) = check;
    }

    #[test]
    fn test_ensure_rows_editable() {
        let columns = ["id".to_string()];
        assert!(ensure_rows_editable(DatabaseKind::Sqlite, "SELECT id FROM a", &columns).is_ok());
        assert!(ensure_rows_editable(DatabaseKind::Sqlite, "SELECT 1 FROM a", &columns).is_err());
        assert!(ensure_rows_editable(DatabaseKind::Mongo, r#"{ "find": "a" }"#, &columns).is_ok());
        assert!(ensure_rows_editable(DatabaseKind::S3, "", &columns).is_err());
    }

    fn column(name: &str, type_name: &str, is_key: bool, fill: ColumnFill) -> StoredColumn {
        StoredColumn {
            name: name.to_string(),
            type_name: type_name.to_string(),
            is_key,
            fill,
        }
    }

    fn planned_statements(dialect: SqlDialect, changes: &[RowChange]) -> Vec<PlannedChange> {
        let columns = ["id", "Name", "total"].map(str::to_string);
        let source = SqlSource::parse(dialect, "SELECT * FROM shop.orders", &columns).unwrap();
        let id_fill = if dialect == SqlDialect::MySql {
            ColumnFill::AutoIncrement
        } else {
            ColumnFill::Ordinary
        };
        let table = EditedTable {
            dialect,
            source,
            stored_columns: vec![
                column("id", "bigint", true, id_fill),
                column("Name", "text", false, ColumnFill::Ordinary),
                column("total", "decimal", false, ColumnFill::Ordinary),
            ],
        };
        table.plan(changes).unwrap()
    }

    #[test]
    fn test_postgres_statements() {
        let planned = planned_statements(
            SqlDialect::Postgres,
            &[
                insert(&[(1, r"O'Brien \")]),
                RowChange::Insert { values: Vec::new() },
                update(&["1", "a", "2"], &[(0, "4")]),
                delete(&["3", "b", "2"]),
            ],
        );
        assert_eq!(
            planned
                .iter()
                .map(|change| change.statement.as_str())
                .collect::<Vec<_>>(),
            [
                r#"DELETE FROM "shop"."orders" WHERE "id" = '3';"#,
                r#"UPDATE "shop"."orders" SET "id" = '4' WHERE "id" = '1';"#,
                r#"INSERT INTO "shop"."orders" ("Name") VALUES (E'O''Brien \\') RETURNING "id", "Name", "total", "id";"#,
                r#"INSERT INTO "shop"."orders" DEFAULT VALUES RETURNING "id", "Name", "total", "id";"#,
            ]
        );
        assert_eq!(
            planned[1].kind,
            PlannedKind::Update {
                condition: r#""id" = '1'"#.to_string(),
                updated_condition: r#""id" = '4'"#.to_string(),
            }
        );
    }

    #[test]
    fn test_mysql_statements() {
        let planned = planned_statements(
            SqlDialect::MySql,
            &[
                insert(&[(1, "x"), (2, "1.50")]),
                insert(&[(0, "0")]),
                insert(&[(0, "8")]),
                RowChange::Insert { values: Vec::new() },
                RowChange::Update {
                    row: vec![text("1"), None, None],
                    document_id: None,
                    values: vec![(1, None)],
                },
            ],
        );
        assert_eq!(
            planned
                .iter()
                .map(|change| change.statement.as_str())
                .collect::<Vec<_>>(),
            [
                "UPDATE `shop`.`orders` SET `Name` = NULL WHERE `id` = 1;",
                "INSERT INTO `shop`.`orders` (`Name`, `total`) VALUES ('x', 1.50);",
                "INSERT INTO `shop`.`orders` (`id`) VALUES (0);",
                "INSERT INTO `shop`.`orders` (`id`) VALUES (8);",
                "INSERT INTO `shop`.`orders` () VALUES ();",
            ]
        );
        let generated = PlannedKind::Insert(InsertedKey::LastInsertId {
            column: "id".to_string(),
            conditions: Vec::new(),
        });
        assert_eq!(planned[1].kind, generated);
        assert_eq!(planned[2].kind, generated);
        assert_eq!(
            planned[3].kind,
            PlannedKind::Insert(InsertedKey::Given("`id` = 8".to_string()))
        );
    }
}
