//! Connects to databases and object stores and runs queries against them.
//!
//! Futures returned from this crate must be polled on a Tokio runtime.

mod cell_edit;
mod column_details;
mod connection_config;
mod explain;
mod export;
mod filter;
mod foreign_keys;
mod mongo;
mod object_store;
mod parameters;
mod row_changes;
mod sql;
mod statement_risk;
mod statements;
mod table_structure;

use std::{fmt, path::Path, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail};

pub use cell_edit::{CellEdit, DocumentId, ensure_editable, source_table};
pub use column_details::ColumnDetails;
pub use connection_config::{
    ConnectionColor, ConnectionConfig, ConnectionsFile, DatabaseKind, take_url_password,
    validate_url,
};
pub use explain::explain_statement;
pub use export::ExportFormat;
pub use filter::{ensure_filterable, filtered_statement};
pub use foreign_keys::{Reference, References};
pub use object_store::object_url;
pub use parameters::{
    Parameter, ParameterType, ParameterValue, ParameterizedStatement, parameterized_statement,
};
pub use row_changes::{
    AppliedCell, AppliedRow, DuplicableColumns, RowChange, ensure_rows_editable,
};
pub use sql::{QuerySession, SqlDialect};
pub use statement_risk::{can_rerun, is_write, risky_operation};
pub use statements::statement_at;
pub use table_structure::{Definition, StructureRow, StructureSection, TableStructure};

use mongo::MongoClient;
use object_store::ObjectStoreClient;
use sql::SqlClient;

/// Rows kept from a single query. Reading stops once a result exceeds this.
pub const MAX_QUERY_ROWS: usize = 1_000;
const MAX_RESULT_BYTES: usize = 64 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SYSTEM_SCHEMAS: &[&str] = &[
    "information_schema",
    "mysql",
    "performance_schema",
    "pg_catalog",
    "sys",
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryOutput {
    pub columns: Vec<String>,
    /// Cell text by row and column. `None` is a database null.
    pub rows: Vec<Vec<Option<String>>>,
    /// The id of the document behind each row. Empty for SQL databases.
    pub document_ids: Vec<Option<DocumentId>>,
    pub rows_affected: Option<u64>,
    pub truncated: bool,
    /// The server session was closed to stop an oversized result, which rolls back any
    /// transaction that was open in it.
    pub session_reset: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Schema,
    Table,
    View,
    Column,
    Collection,
    Bucket,
    Folder,
    Object,
    Notice,
}

impl NodeKind {
    pub fn is_expandable(self) -> bool {
        match self {
            NodeKind::Schema
            | NodeKind::Table
            | NodeKind::View
            | NodeKind::Bucket
            | NodeKind::Folder => true,
            NodeKind::Column | NodeKind::Collection | NodeKind::Object | NodeKind::Notice => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExplorerNode {
    pub name: String,
    pub detail: Option<String>,
    pub kind: NodeKind,
}

impl ExplorerNode {
    fn new(name: impl Into<String>, kind: NodeKind) -> Self {
        Self {
            name: name.into(),
            detail: None,
            kind,
        }
    }

    fn with_detail(mut self, detail: Option<String>) -> Self {
        self.detail = detail;
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableSchema {
    pub schema: Option<String>,
    pub name: String,
    pub columns: Vec<String>,
}

pub struct ObjectPreview {
    pub text: String,
    pub truncated: bool,
}

#[derive(Debug)]
pub enum ConnectError {
    Authentication(anyhow::Error),
    Other(anyhow::Error),
}

impl ConnectError {
    pub fn into_inner(self) -> anyhow::Error {
        match self {
            ConnectError::Authentication(error) | ConnectError::Other(error) => error,
        }
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::Authentication(error) | ConnectError::Other(error) => {
                write!(formatter, "{error:#}")
            }
        }
    }
}

impl From<anyhow::Error> for ConnectError {
    fn from(error: anyhow::Error) -> Self {
        ConnectError::Other(error)
    }
}

#[derive(Clone)]
pub struct DatabaseClient {
    kind: DatabaseKind,
    backend: Backend,
}

#[derive(Clone)]
enum Backend {
    Sql(SqlClient),
    Mongo(MongoClient),
    ObjectStore(ObjectStoreClient),
}

impl DatabaseClient {
    /// Connects and checks that the server accepts the credentials.
    ///
    /// For S3, `password` is the secret access key. Relative SQLite paths are resolved against
    /// `base_directory`.
    pub async fn connect(
        config: ConnectionConfig,
        password: Option<String>,
        base_directory: Option<Arc<Path>>,
    ) -> Result<Self, ConnectError> {
        let kind = config.kind()?;
        let connect = async {
            Ok::<_, ConnectError>(match kind {
                DatabaseKind::Postgres | DatabaseKind::MySql | DatabaseKind::Sqlite => {
                    Backend::Sql(SqlClient::connect(&config, kind, password, base_directory).await?)
                }
                DatabaseKind::Mongo => {
                    Backend::Mongo(MongoClient::connect(&config, password).await?)
                }
                DatabaseKind::S3 => {
                    Backend::ObjectStore(ObjectStoreClient::connect(&config, password).await?)
                }
            })
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
            Ok(backend) => backend.map(|backend| Self { kind, backend }),
            Err(_) => Err(ConnectError::Other(anyhow::anyhow!(
                "timed out after {} seconds",
                CONNECT_TIMEOUT.as_secs()
            ))),
        }
    }

    pub fn kind(&self) -> DatabaseKind {
        self.kind
    }

    /// Lists what is directly inside `path`, where each element is the name of an ancestor node.
    pub async fn children(&self, path: &[String]) -> Result<Vec<ExplorerNode>> {
        match &self.backend {
            Backend::Sql(client) => client.children(path).await,
            Backend::Mongo(client) => client.children(path).await,
            Backend::ObjectStore(client) => client.children(path).await,
        }
    }

    pub async fn run(&self, session: &QuerySession, statement: &str) -> Result<QueryOutput> {
        self.run_with_limit(session, statement, MAX_QUERY_ROWS)
            .await
    }

    /// Like [`Self::run`], keeping up to `max_rows` rows.
    pub async fn run_with_limit(
        &self,
        session: &QuerySession,
        statement: &str,
        max_rows: usize,
    ) -> Result<QueryOutput> {
        match &self.backend {
            Backend::Sql(client) => client.run(session, statement, max_rows).await,
            Backend::Mongo(client) => client.run(statement, max_rows).await,
            Backend::ObjectStore(_) => bail!("S3 connections can only be browsed"),
        }
    }

    /// Like [`Self::run_with_limit`], binding the values of the statement's `:name` parameters.
    pub async fn run_with_parameters(
        &self,
        session: &QuerySession,
        statement: &str,
        parameters: &[Parameter],
        max_rows: usize,
    ) -> Result<QueryOutput> {
        match (
            &self.backend,
            parameterized_statement(self.kind, statement)?,
        ) {
            (Backend::Sql(client), Some(parameterized)) => {
                client
                    .run_parameterized(session, &parameterized, parameters, max_rows)
                    .await
            }
            _ => self.run_with_limit(session, statement, max_rows).await,
        }
    }

    /// The result columns that make up the primary key of the table behind a result, or none if
    /// the result doesn't have the whole key.
    pub async fn primary_key_columns(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
    ) -> Result<Vec<usize>> {
        match &self.backend {
            Backend::Sql(client) => {
                client
                    .primary_key_columns(session, statement, columns)
                    .await
            }
            Backend::Mongo(_) => Ok(columns
                .iter()
                .position(|column| column == "_id")
                .into_iter()
                .collect()),
            Backend::ObjectStore(_) => bail!("S3 connections can only be browsed"),
        }
    }

    /// The foreign keys that point at the table behind a result, with queries for the rows that
    /// reference `row`.
    pub async fn referencing_rows(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
        row: &[Option<String>],
    ) -> Result<References> {
        match &self.backend {
            Backend::Sql(client) => {
                client
                    .referencing_rows(session, statement, columns, row)
                    .await
            }
            Backend::Mongo(_) => bail!("MongoDB has no foreign keys"),
            Backend::ObjectStore(_) => bail!("S3 connections can only be browsed"),
        }
    }

    /// How many rows reference a row, counting no further than one past the row limit.
    pub async fn count_references(&self, reference: &Reference) -> Result<usize> {
        match &self.backend {
            Backend::Sql(client) => client.count_references(reference).await,
            Backend::Mongo(_) => bail!("MongoDB has no foreign keys"),
            Backend::ObjectStore(_) => bail!("S3 connections can only be browsed"),
        }
    }

    /// Describes the table, view or collection at `path`.
    pub async fn table_structure(&self, path: &[String]) -> Result<TableStructure> {
        match &self.backend {
            Backend::Sql(client) => client.table_structure(path).await,
            Backend::Mongo(client) => client.table_structure(path).await,
            Backend::ObjectStore(_) => bail!("S3 connections have no tables"),
        }
    }

    /// The catalog's description of each result column, or `None` for a column that isn't a plain
    /// column of the one table behind the result.
    pub async fn column_details(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
    ) -> Result<Vec<Option<ColumnDetails>>> {
        match &self.backend {
            Backend::Sql(client) => client.column_details(session, statement, columns).await,
            Backend::Mongo(_) => Ok(vec![None; columns.len()]),
            Backend::ObjectStore(_) => bail!("S3 connections can only be browsed"),
        }
    }

    pub async fn duplicable_columns(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
    ) -> Result<DuplicableColumns> {
        match &self.backend {
            Backend::Sql(client) => client.duplicable_columns(session, statement, columns).await,
            Backend::Mongo(_) => {
                let (key, copied): (Vec<_>, _) = (0..columns.len())
                    .partition(|&index| columns.get(index).is_some_and(|name| name == "_id"));
                Ok(DuplicableColumns {
                    copied,
                    generated: key.clone(),
                    key,
                })
            }
            Backend::ObjectStore(_) => bail!("S3 connections can only be browsed"),
        }
    }

    /// The statements, or for MongoDB the commands, that [`Self::apply_changes`] would execute,
    /// in the order it would execute them.
    pub async fn change_statements(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
        changes: &[RowChange],
    ) -> Result<Vec<String>> {
        match &self.backend {
            Backend::Sql(client) => {
                client
                    .change_statements(session, statement, columns, changes)
                    .await
            }
            Backend::Mongo(client) => client.change_statements(statement, columns, changes).await,
            Backend::ObjectStore(_) => bail!("S3 connections can only be browsed"),
        }
    }

    /// Applies changes to the table or collection that a result came from, returning one entry
    /// per change in the order given. They are applied all or none, except by MongoDB servers
    /// that have no replica set.
    pub async fn apply_changes(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
        changes: &[RowChange],
    ) -> Result<Vec<AppliedRow>> {
        match &self.backend {
            Backend::Sql(client) => {
                client
                    .apply_changes(session, statement, columns, changes)
                    .await
            }
            Backend::Mongo(client) => client.apply_changes(statement, columns, changes).await,
            Backend::ObjectStore(_) => bail!("S3 connections can only be browsed"),
        }
    }

    /// A query for the row that a cell's foreign key points to. `None` if the column has no
    /// foreign key or the value is null.
    pub async fn referenced_row(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
        row: &[Option<String>],
        column: usize,
    ) -> Result<Option<String>> {
        match &self.backend {
            Backend::Sql(client) => {
                client
                    .referenced_row(session, statement, columns, row, column)
                    .await
            }
            Backend::Mongo(_) => bail!("MongoDB has no foreign keys"),
            Backend::ObjectStore(_) => bail!("S3 connections can only be browsed"),
        }
    }

    /// Writes rows of a result as text in `format`.
    pub async fn export(
        &self,
        session: &QuerySession,
        format: ExportFormat,
        statement: &str,
        columns: &[String],
        rows: &[Vec<Option<String>>],
    ) -> Result<String> {
        match (format, &self.backend) {
            (ExportFormat::Csv, _) => export::to_csv(columns, rows),
            (ExportFormat::Json, Backend::Sql(client)) => {
                client.export_json(session, statement, columns, rows).await
            }
            (ExportFormat::Json, Backend::Mongo(_)) => export::to_json(
                columns,
                &vec![export::JsonColumn::Embedded; columns.len()],
                rows,
            ),
            (ExportFormat::Json, Backend::ObjectStore(_)) => export::to_json(columns, &[], rows),
            (ExportFormat::Inserts, Backend::Sql(client)) => {
                client
                    .export_inserts(session, statement, columns, rows)
                    .await
            }
            (ExportFormat::Inserts, Backend::Mongo(_) | Backend::ObjectStore(_)) => {
                bail!("only SQL databases can export inserts")
            }
        }
    }

    /// Stores a new value in the table or collection that a result came from, and returns the
    /// text of the cell as the server now has it.
    pub async fn update_cell(
        &self,
        session: &QuerySession,
        edit: &CellEdit,
    ) -> Result<Option<String>> {
        match &self.backend {
            Backend::Sql(client) => client.update_cell(session, edit).await,
            Backend::Mongo(client) => client.update_cell(edit).await,
            Backend::ObjectStore(_) => bail!("S3 connections can only be browsed"),
        }
    }

    /// Asks the server to stop whatever `session` is running.
    ///
    /// Dropping the future returned by [`Self::run`] only stops the client from waiting.
    pub async fn cancel(&self, session: &QuerySession) -> Result<()> {
        match &self.backend {
            Backend::Sql(client) => tokio::time::timeout(CONNECT_TIMEOUT, client.cancel(session))
                .await
                .context("the server did not respond to the cancellation")?,
            Backend::Mongo(_) | Backend::ObjectStore(_) => Ok(()),
        }
    }

    pub async fn table_schemas(&self) -> Result<Vec<TableSchema>> {
        match &self.backend {
            Backend::Sql(client) => client.table_schemas().await,
            Backend::Mongo(client) => client.table_schemas().await,
            Backend::ObjectStore(_) => Ok(Vec::new()),
        }
    }

    /// The path of every table, view and collection, leaving out those of the server itself.
    pub async fn table_paths(&self) -> Result<Vec<Vec<String>>> {
        if matches!(self.backend, Backend::ObjectStore(_)) {
            bail!("S3 connections have no tables");
        }
        let mut paths = Vec::new();
        for node in self.children(&[]).await? {
            match node.kind {
                NodeKind::Schema
                    if SYSTEM_SCHEMAS
                        .iter()
                        .any(|system| node.name.eq_ignore_ascii_case(system)) => {}
                NodeKind::Schema => {
                    let schema = vec![node.name];
                    for child in self.children(&schema).await? {
                        if child.kind != NodeKind::Notice {
                            paths.push([schema.as_slice(), &[child.name]].concat());
                        }
                    }
                }
                NodeKind::Table | NodeKind::View | NodeKind::Collection => {
                    paths.push(vec![node.name]);
                }
                _ => {}
            }
        }
        Ok(paths)
    }

    pub async fn read_object(&self, path: &[String]) -> Result<ObjectPreview> {
        match &self.backend {
            Backend::ObjectStore(client) => client.read_object(path).await,
            Backend::Sql(_) | Backend::Mongo(_) => bail!("this connection has no objects to open"),
        }
    }
}

/// A statement that shows the first rows of the table or collection at `path`.
pub fn preview_statement(kind: DatabaseKind, path: &[String]) -> Result<String> {
    const PREVIEW_ROWS: usize = 100;

    match SqlDialect::for_kind(kind) {
        Some(dialect) => {
            let table = path
                .iter()
                .map(|name| dialect.quote_identifier(name))
                .collect::<Vec<_>>()
                .join(".");
            Ok(format!("SELECT * FROM {table} LIMIT {PREVIEW_ROWS};"))
        }
        None => {
            let [database, collection] = path else {
                bail!("{} has no preview", path.join("/"));
            };
            let database = serde_json::to_string(database).context("encoding database name")?;
            let collection =
                serde_json::to_string(collection).context("encoding collection name")?;
            Ok(format!(
                "{{ \"$db\": {database}, \"find\": {collection}, \"filter\": {{}}, \"limit\": {PREVIEW_ROWS} }}"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn test_preview_statement_quotes_names() {
        assert_eq!(
            preview_statement(DatabaseKind::Postgres, &path(&["public", "Odd\"Name"])).unwrap(),
            "SELECT * FROM \"public\".\"Odd\"\"Name\" LIMIT 100;"
        );
        assert_eq!(
            preview_statement(DatabaseKind::MySql, &path(&["app", "users"])).unwrap(),
            "SELECT * FROM `app`.`users` LIMIT 100;"
        );
        assert_eq!(
            preview_statement(DatabaseKind::Mongo, &path(&["app", "users"])).unwrap(),
            r#"{ "$db": "app", "find": "users", "filter": {}, "limit": 100 }"#
        );
        assert!(preview_statement(DatabaseKind::Mongo, &path(&["app"])).is_err());
    }
}
