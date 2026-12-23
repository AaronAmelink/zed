use std::{
    path::Path,
    str::FromStr as _,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use futures::TryStreamExt as _;
use sqlparser::dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlx::{
    Column as _, ConnectOptions as _, Decode, Either, Executor as _, MySql, MySqlConnection,
    PgConnection, Row as _, Sqlite, SqliteConnection, Statement as _, TypeInfo as _, ValueRef as _,
    mysql::{MySqlConnectOptions, MySqlRow},
    postgres::{PgConnectOptions, PgRow},
    query::Query,
    sqlite::{SqliteArguments, SqliteConnectOptions, SqliteRow},
};

use crate::{
    ConnectError, ConnectionConfig, DatabaseKind, ExplorerNode, MAX_RESULT_BYTES, NodeKind,
    QueryOutput, TableSchema, statement_risk::is_single_read,
};

const MAX_CATALOG_ROWS: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlDialect {
    Postgres,
    MySql,
    Sqlite,
}

impl SqlDialect {
    pub fn for_kind(kind: DatabaseKind) -> Option<Self> {
        match kind {
            DatabaseKind::Postgres => Some(SqlDialect::Postgres),
            DatabaseKind::MySql => Some(SqlDialect::MySql),
            DatabaseKind::Sqlite => Some(SqlDialect::Sqlite),
            DatabaseKind::Mongo | DatabaseKind::S3 => None,
        }
    }

    pub(crate) fn parser_dialect(self) -> &'static dyn Dialect {
        match self {
            SqlDialect::Postgres => &PostgreSqlDialect {},
            SqlDialect::MySql => &MySqlDialect {},
            SqlDialect::Sqlite => &SQLiteDialect {},
        }
    }

    pub(crate) fn quote_table(self, path: &[String]) -> String {
        path.iter()
            .map(|name| self.quote_identifier(name))
            .collect::<Vec<_>>()
            .join(".")
    }

    pub fn quote_identifier(self, name: &str) -> String {
        match self {
            SqlDialect::Postgres | SqlDialect::Sqlite => {
                format!("\"{}\"", name.replace('"', "\"\""))
            }
            SqlDialect::MySql => format!("`{}`", name.replace('`', "``")),
        }
    }

    /// Quotes `name` only if the server would otherwise misread it.
    pub fn identifier(self, name: &str) -> String {
        let is_plain = !name.starts_with(|character: char| character.is_ascii_digit())
            && name.chars().all(|character| {
                character == '_'
                    || character.is_ascii_digit()
                    || character.is_ascii_lowercase()
                    // PostgreSQL folds unquoted names to lowercase.
                    || (character.is_ascii_uppercase() && self != SqlDialect::Postgres)
            });
        if is_plain {
            name.to_string()
        } else {
            self.quote_identifier(name)
        }
    }

    pub(crate) fn quote_literal(self, text: &str) -> String {
        let text = text.replace('\'', "''");
        match self {
            SqlDialect::MySql => format!("'{}'", text.replace('\\', "\\\\")),
            // Reads the same whether or not `standard_conforming_strings` is on.
            SqlDialect::Postgres if text.contains('\\') => {
                format!("E'{}'", text.replace('\\', "\\\\"))
            }
            SqlDialect::Postgres | SqlDialect::Sqlite => format!("'{text}'"),
        }
    }

    /// Writes the displayed text of a value as a literal for a column of type `type_name`.
    pub(crate) fn value_literal(self, text: &str, type_name: &str) -> String {
        let type_name = type_name.to_ascii_lowercase();
        let is_type = |names: &[&str]| names.iter().any(|name| type_name.contains(name));
        if self != SqlDialect::Postgres
            && is_type(&["blob", "binary"])
            && let Some(digits) = text.strip_prefix("0x")
            && digits.len().is_multiple_of(2)
            && digits.bytes().all(|digit| digit.is_ascii_hexdigit())
        {
            return format!("x'{digits}'");
        }
        // MySQL may compare a number with a string as floats, which can match the wrong row.
        if self == SqlDialect::MySql
            && is_type(&["int", "decimal", "float", "double", "bit"])
            && text.parse::<f64>().is_ok()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || b"+-.eE".contains(&byte))
        {
            return text.to_string();
        }
        self.quote_literal(text)
    }

    pub(crate) fn names_match(self, left: &str, right: &str) -> bool {
        match self {
            SqlDialect::Postgres => left == right,
            SqlDialect::MySql | SqlDialect::Sqlite => left.eq_ignore_ascii_case(right),
        }
    }
}

pub(crate) enum SqlConnection {
    Postgres(PgConnection),
    MySql(MySqlConnection),
    Sqlite(SqliteConnection),
}

/// A server connection reserved for one query editor, so that session state such as an open
/// transaction carries over from one statement to the next.
#[derive(Default)]
pub struct QuerySession {
    connection: tokio::sync::Mutex<Option<(SqlConnection, u64)>>,
    /// The server's id for the connection while it runs a statement, or zero.
    running_backend_id: AtomicU64,
}

#[derive(Clone)]
enum SqlOptions {
    Postgres(PgConnectOptions),
    MySql(MySqlConnectOptions),
    Sqlite(SqliteConnectOptions),
}

#[derive(Clone)]
pub struct SqlClient {
    options: SqlOptions,
    pub(crate) read_only: bool,
}

macro_rules! prepared_column_names {
    ($connection:expr, $sql:expr) => {
        $connection
            .prepare($sql)
            .await?
            .columns()
            .iter()
            .map(|column| column.name().to_string())
            .collect()
    };
}

/// Collects the result of the last statement in `$sql` that returned rows.
macro_rules! collect_output {
    ($steps:expr, $max_rows:expr, $cell_text:path) => {{
        let mut output = QueryOutput::default();
        let mut result_bytes = 0;
        let mut statement_finished = false;
        let mut steps = $steps;
        while let Some(step) = steps.try_next().await? {
            match step {
                Either::Left(summary) => {
                    output.rows_affected = Some(summary.rows_affected());
                    statement_finished = true;
                }
                Either::Right(row) => {
                    if statement_finished {
                        output = QueryOutput::default();
                        result_bytes = 0;
                        statement_finished = false;
                    }
                    if output.columns.is_empty() {
                        output.columns = row
                            .columns()
                            .iter()
                            .map(|column| column.name().to_string())
                            .collect();
                    }
                    if output.rows.len() >= $max_rows || result_bytes >= MAX_RESULT_BYTES {
                        output.truncated = true;
                        break;
                    }
                    let cells = (0..row.columns().len())
                        .map(|index| $cell_text(&row, index))
                        .collect::<Result<Vec<_>, sqlx::Error>>()?;
                    result_bytes += cells.iter().flatten().map(String::len).sum::<usize>();
                    output.rows.push(cells);
                }
            }
        }
        drop(steps);
        Ok(output)
    }};
}

impl SqlConnection {
    pub(crate) async fn collect(
        &mut self,
        sql: &str,
        max_rows: usize,
    ) -> Result<QueryOutput, sqlx::Error> {
        match self {
            SqlConnection::Postgres(connection) => {
                collect_output!(
                    sqlx::raw_sql(sql).fetch_many(&mut *connection),
                    max_rows,
                    postgres_cell_text
                )
            }
            SqlConnection::MySql(connection) => {
                collect_output!(
                    sqlx::raw_sql(sql).fetch_many(&mut *connection),
                    max_rows,
                    mysql_cell_text
                )
            }
            SqlConnection::Sqlite(connection) => {
                collect_output!(
                    sqlx::raw_sql(sql).fetch_many(&mut *connection),
                    max_rows,
                    sqlite_cell_text
                )
            }
        }
    }

    /// The columns that `sql` returns, found without running it.
    async fn column_names(&mut self, sql: &str) -> Result<Vec<String>, sqlx::Error> {
        Ok(match self {
            SqlConnection::Postgres(connection) => prepared_column_names!(connection, sql),
            SqlConnection::MySql(connection) => prepared_column_names!(connection, sql),
            SqlConnection::Sqlite(connection) => prepared_column_names!(connection, sql),
        })
    }
}

pub(crate) async fn collect_sqlite<'query>(
    connection: &mut SqliteConnection,
    query: Query<'query, Sqlite, SqliteArguments<'query>>,
    max_rows: usize,
) -> Result<QueryOutput, sqlx::Error> {
    collect_output!(connection.fetch_many(query), max_rows, sqlite_cell_text)
}

// Unprepared statements make PostgreSQL and MySQL send every value as text, so types that
// sqlx can't decode still display exactly as the server formats them.
fn postgres_cell_text(row: &PgRow, index: usize) -> Result<Option<String>, sqlx::Error> {
    let value = row.try_get_raw(index)?;
    if value.is_null() {
        return Ok(None);
    }
    let text = value.as_str().map_err(sqlx::Error::Decode)?;
    Ok(Some(text.to_string()))
}

fn mysql_cell_text(row: &MySqlRow, index: usize) -> Result<Option<String>, sqlx::Error> {
    let value = row.try_get_raw(index)?;
    if value.is_null() {
        return Ok(None);
    }
    let bytes = <&[u8] as Decode<MySql>>::decode(value).map_err(sqlx::Error::Decode)?;
    Ok(Some(text_or_hex(bytes)))
}

fn sqlite_cell_text(row: &SqliteRow, index: usize) -> Result<Option<String>, sqlx::Error> {
    let value = row.try_get_raw(index)?;
    if value.is_null() {
        return Ok(None);
    }
    let storage_class = value.type_info().name().to_string();
    let text = match storage_class.as_str() {
        "INTEGER" => <i64 as Decode<Sqlite>>::decode(value).map(|number| number.to_string()),
        "REAL" => <f64 as Decode<Sqlite>>::decode(value).map(|number| number.to_string()),
        _ => <&[u8] as Decode<Sqlite>>::decode(value).map(text_or_hex),
    };
    text.map(Some).map_err(sqlx::Error::Decode)
}

fn text_or_hex(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes
            .iter()
            .fold(String::from("0x"), |hex, byte| hex + &format!("{byte:02x}")),
    }
}

fn connect_error(error: sqlx::Error) -> ConnectError {
    let is_authentication_error = error
        .as_database_error()
        .and_then(|error| error.code())
        .is_some_and(|code| matches!(code.as_ref(), "28P01" | "28000"));
    if is_authentication_error {
        ConnectError::Authentication(error.into())
    } else {
        ConnectError::Other(error.into())
    }
}

impl SqlClient {
    pub async fn connect(
        config: &ConnectionConfig,
        kind: DatabaseKind,
        password: Option<String>,
        base_directory: Option<Arc<Path>>,
    ) -> Result<Self, ConnectError> {
        let options = match kind {
            DatabaseKind::Postgres => {
                let mut options =
                    PgConnectOptions::from_str(&config.url).context("invalid PostgreSQL url")?;
                if let Some(password) = &password {
                    options = options.password(password);
                }
                SqlOptions::Postgres(options)
            }
            DatabaseKind::MySql => {
                // sqlx overrides these session settings by default, which would make queries
                // behave differently here than in other clients.
                let mut options = MySqlConnectOptions::from_str(&config.url)
                    .context("invalid MySQL url")?
                    .pipes_as_concat(false)
                    .no_engine_substitution(false)
                    .timezone(None::<String>);
                if let Some(password) = &password {
                    options = options.password(password);
                }
                SqlOptions::MySql(options)
            }
            DatabaseKind::Sqlite => {
                let mut options =
                    SqliteConnectOptions::from_str(&config.url).context("invalid SQLite url")?;
                if config.read_only {
                    options = options.read_only(true);
                }
                let is_in_memory =
                    config.url.contains(":memory:") || config.url.contains("mode=memory");
                if let Some(base_directory) = base_directory
                    && !is_in_memory
                {
                    let path = base_directory.join(options.get_filename());
                    options = options.filename(path);
                }
                SqlOptions::Sqlite(options)
            }
            DatabaseKind::Mongo | DatabaseKind::S3 => {
                return Err(anyhow!("{} is not a SQL database", kind.label()).into());
            }
        };
        let client = Self {
            options,
            read_only: config.read_only,
        };
        client.open_connection().await.map_err(connect_error)?;
        Ok(client)
    }

    pub(crate) fn dialect(&self) -> SqlDialect {
        match &self.options {
            SqlOptions::Postgres(_) => SqlDialect::Postgres,
            SqlOptions::MySql(_) => SqlDialect::MySql,
            SqlOptions::Sqlite(_) => SqlDialect::Sqlite,
        }
    }

    pub(crate) async fn open_connection(&self) -> Result<SqlConnection, sqlx::Error> {
        Ok(match &self.options {
            SqlOptions::Postgres(options) => {
                let mut connection = options.connect().await?;
                if self.read_only {
                    connection
                        .execute("SET default_transaction_read_only = on")
                        .await?;
                }
                SqlConnection::Postgres(connection)
            }
            SqlOptions::MySql(options) => {
                let mut connection = options.connect().await?;
                if self.read_only {
                    connection
                        .execute("SET SESSION TRANSACTION READ ONLY")
                        .await?;
                }
                SqlConnection::MySql(connection)
            }
            SqlOptions::Sqlite(options) => SqlConnection::Sqlite(options.connect().await?),
        })
    }

    async fn open_session(&self) -> Result<(SqlConnection, u64)> {
        let mut connection = self.open_connection().await?;
        let backend_id_query = match self.dialect() {
            SqlDialect::Postgres => "SELECT pg_backend_pid()",
            SqlDialect::MySql => "SELECT CONNECTION_ID()",
            SqlDialect::Sqlite => return Ok((connection, 0)),
        };
        let output = connection.collect(backend_id_query, 1).await?;
        let backend_id = first_cell(&output)
            .context("the server did not report a connection id")?
            .parse()
            .context("parsing the connection id")?;
        Ok((connection, backend_id))
    }

    pub(crate) async fn checkout<'session>(
        &self,
        session: &'session QuerySession,
    ) -> Result<Checkout<'session>> {
        let mut slot = session.connection.lock().await;
        let (connection, backend_id) = match slot.take() {
            Some(session) => session,
            None => self.open_session().await?,
        };
        session
            .running_backend_id
            .store(backend_id, Ordering::SeqCst);
        Ok(Checkout {
            slot,
            running_backend_id: &session.running_backend_id,
            connection,
            backend_id,
        })
    }

    pub async fn run(
        &self,
        session: &QuerySession,
        sql: &str,
        max_rows: usize,
    ) -> Result<QueryOutput> {
        let mut checkout = self.checkout(session).await?;
        let outcome = checkout.connection.collect(sql, max_rows).await;
        self.finish_run(checkout, outcome, sql).await
    }

    /// Hands the session's connection back, or closes it if `outcome` leaves it unusable.
    pub(crate) async fn finish_run(
        &self,
        mut checkout: Checkout<'_>,
        outcome: Result<QueryOutput, sqlx::Error>,
        sql: &str,
    ) -> Result<QueryOutput> {
        match outcome {
            Ok(mut output) => {
                // Only rows carry column names, so an empty result comes without them.
                if output.columns.is_empty() && is_single_read(self.dialect(), sql) {
                    match checkout.connection.column_names(sql).await {
                        Ok(columns) => output.columns = columns,
                        Err(error) => {
                            log::warn!("could not read the columns of an empty result: {error}");
                        }
                    }
                }
                // The server keeps sending rows until its connection closes.
                if output.truncated && self.dialect() != SqlDialect::Sqlite {
                    output.session_reset = true;
                    checkout.close();
                } else {
                    checkout.check_in();
                }
                Ok(output)
            }
            Err(error @ sqlx::Error::Database(_)) => {
                checkout.check_in();
                Err(error.into())
            }
            Err(error) => {
                checkout.close();
                Err(anyhow!(error)
                    .context("the session was closed; running a statement again opens a new one"))
            }
        }
    }

    pub async fn cancel(&self, session: &QuerySession) -> Result<()> {
        let backend_id = session.running_backend_id.swap(0, Ordering::SeqCst);
        if backend_id == 0 {
            return Ok(());
        }
        let sql = match self.dialect() {
            SqlDialect::Postgres => format!("SELECT pg_cancel_backend({backend_id})"),
            SqlDialect::MySql => format!("KILL QUERY {backend_id}"),
            SqlDialect::Sqlite => return Ok(()),
        };
        self.open_connection().await?.collect(&sql, 1).await?;
        Ok(())
    }

    pub(crate) async fn catalog_rows(&self, sql: &str) -> Result<QueryOutput> {
        let mut connection = self.open_connection().await?;
        Ok(connection.collect(sql, MAX_CATALOG_ROWS).await?)
    }

    pub async fn children(&self, path: &[String]) -> Result<Vec<ExplorerNode>> {
        let dialect = self.dialect();
        let output = match (dialect, path) {
            (SqlDialect::Postgres, []) => {
                self.catalog_rows(
                    "SELECT nspname, 'schema', NULL FROM pg_namespace \
                     WHERE nspname !~ '^pg_(toast|temp)' ORDER BY nspname",
                )
                .await?
            }
            (SqlDialect::Postgres, [schema]) => {
                self.catalog_rows(&format!(
                    "SELECT relname, CASE WHEN relkind IN ('v', 'm') THEN 'view' ELSE 'table' END, NULL \
                     FROM pg_class JOIN pg_namespace ON pg_namespace.oid = relnamespace \
                     WHERE relkind IN ('r', 'p', 'v', 'm', 'f') AND nspname = {} ORDER BY relname",
                    dialect.quote_literal(schema)
                ))
                .await?
            }
            (SqlDialect::Postgres, [schema, table]) => {
                self.catalog_rows(&format!(
                    "SELECT attname, 'column', format_type(atttypid, atttypmod) \
                     FROM pg_attribute JOIN pg_class ON pg_class.oid = attrelid \
                     JOIN pg_namespace ON pg_namespace.oid = relnamespace \
                     WHERE attnum > 0 AND NOT attisdropped AND nspname = {} AND relname = {} \
                     ORDER BY attnum",
                    dialect.quote_literal(schema),
                    dialect.quote_literal(table)
                ))
                .await?
            }
            (SqlDialect::MySql, []) => {
                self.catalog_rows(
                    "SELECT SCHEMA_NAME, 'schema', NULL FROM information_schema.SCHEMATA \
                     ORDER BY SCHEMA_NAME",
                )
                .await?
            }
            (SqlDialect::MySql, [schema]) => {
                self.catalog_rows(&format!(
                    "SELECT TABLE_NAME, IF(TABLE_TYPE LIKE '%VIEW', 'view', 'table'), NULL \
                     FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} ORDER BY TABLE_NAME",
                    dialect.quote_literal(schema)
                ))
                .await?
            }
            (SqlDialect::MySql, [schema, table]) => {
                self.catalog_rows(&format!(
                    "SELECT COLUMN_NAME, 'column', COLUMN_TYPE FROM information_schema.COLUMNS \
                     WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION",
                    dialect.quote_literal(schema),
                    dialect.quote_literal(table)
                ))
                .await?
            }
            (SqlDialect::Sqlite, []) => {
                self.catalog_rows(
                    "SELECT name, type, NULL FROM sqlite_master \
                     WHERE type IN ('table', 'view') ORDER BY name",
                )
                .await?
            }
            (SqlDialect::Sqlite, [table]) => {
                self.catalog_rows(&format!(
                    "SELECT name, 'column', type FROM pragma_table_info({})",
                    dialect.quote_literal(table)
                ))
                .await?
            }
            _ => bail!("{} has no children", path.join("/")),
        };

        let truncated = output.truncated;
        let mut nodes = output
            .rows
            .into_iter()
            .map(|row| {
                let mut cells = row.into_iter();
                let name = cells.next().flatten().context("unnamed catalog entry")?;
                let kind = match cells.next().flatten().as_deref() {
                    Some("schema") => NodeKind::Schema,
                    Some("view") => NodeKind::View,
                    Some("column") => NodeKind::Column,
                    _ => NodeKind::Table,
                };
                Ok(ExplorerNode::new(name, kind).with_detail(cells.next().flatten()))
            })
            .collect::<Result<Vec<_>>>()?;
        if truncated {
            nodes.push(ExplorerNode::new(
                format!("Only the first {MAX_CATALOG_ROWS} entries are shown"),
                NodeKind::Notice,
            ));
        }
        Ok(nodes)
    }

    pub async fn table_schemas(&self) -> Result<Vec<TableSchema>> {
        let output = self
            .catalog_rows(match self.dialect() {
                SqlDialect::Postgres => {
                    "SELECT table_schema, table_name, column_name FROM information_schema.columns \
                     WHERE table_schema NOT IN ('pg_catalog', 'information_schema') \
                     ORDER BY table_schema, table_name, ordinal_position"
                }
                SqlDialect::MySql => {
                    "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS \
                     WHERE TABLE_SCHEMA NOT IN \
                     ('mysql', 'sys', 'information_schema', 'performance_schema') \
                     ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION"
                }
                SqlDialect::Sqlite => {
                    "SELECT NULL, tables.name, columns.name FROM sqlite_master AS tables \
                     JOIN pragma_table_info(tables.name) AS columns \
                     WHERE tables.type IN ('table', 'view') ORDER BY tables.name, columns.cid"
                }
            })
            .await?;

        let mut tables: Vec<TableSchema> = Vec::new();
        for row in output.rows {
            let [schema, Some(name), Some(column)] = row.as_slice() else {
                continue;
            };
            match tables.last_mut() {
                Some(table) if table.name == *name && table.schema == *schema => {
                    table.columns.push(column.clone());
                }
                _ => tables.push(TableSchema {
                    schema: schema.clone(),
                    name: name.clone(),
                    columns: vec![column.clone()],
                }),
            }
        }
        Ok(tables)
    }
}

/// A session's connection while it is in use. Dropping it closes the connection, so that a
/// cancelled operation never leaves a half-read result or a half-applied change behind.
pub(crate) struct Checkout<'session> {
    slot: tokio::sync::MutexGuard<'session, Option<(SqlConnection, u64)>>,
    running_backend_id: &'session AtomicU64,
    pub connection: SqlConnection,
    backend_id: u64,
}

impl Checkout<'_> {
    pub fn check_in(mut self) {
        self.running_backend_id.store(0, Ordering::SeqCst);
        *self.slot = Some((self.connection, self.backend_id));
    }

    pub fn close(self) {
        self.running_backend_id.store(0, Ordering::SeqCst);
    }

    /// Keeps the connection unless `outcome` shows that it can no longer be used.
    pub fn finish<T>(self, outcome: Result<T>) -> Result<T> {
        let is_broken = outcome.as_ref().err().is_some_and(|error| {
            error
                .downcast_ref::<sqlx::Error>()
                .is_some_and(|error| !matches!(error, sqlx::Error::Database(_)))
        });
        if is_broken {
            self.close();
        } else {
            self.check_in();
        }
        outcome
    }
}

pub(crate) fn server_error(error: sqlx::Error) -> anyhow::Error {
    let in_failed_transaction = error
        .as_database_error()
        .and_then(|error| error.code())
        .is_some_and(|code| code == "25P02");
    if in_failed_transaction {
        anyhow!("the open transaction has failed; roll it back first")
    } else {
        error.into()
    }
}

/// What the database itself puts into a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColumnFill {
    Ordinary,
    /// Computed from other columns, so it can't be written.
    Generated,
    /// A PostgreSQL `GENERATED ALWAYS AS IDENTITY` column.
    IdentityAlways,
    /// A MySQL `AUTO_INCREMENT` column.
    AutoIncrement,
}

#[derive(Debug)]
pub(crate) struct StoredColumn {
    pub name: String,
    pub type_name: String,
    pub is_key: bool,
    pub fill: ColumnFill,
}

impl SqlConnection {
    pub(crate) async fn catalog(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let output = self
            .collect(sql, MAX_CATALOG_ROWS)
            .await
            .map_err(server_error)?;
        ensure!(!output.truncated, "the table's catalog entry is too large");
        Ok(output.rows)
    }

    pub(crate) async fn stored_columns(
        &mut self,
        dialect: SqlDialect,
        table: &[String],
    ) -> Result<Vec<StoredColumn>> {
        let sql = match (dialect, table) {
            (SqlDialect::Postgres, _) => format!(
                "SELECT attname, format_type(atttypid, NULL), CASE WHEN EXISTS ( \
                   SELECT 1 FROM pg_index \
                   WHERE indrelid = attrelid AND indisprimary AND attnum = ANY(indkey) \
                 ) THEN 'key' ELSE '' END, \
                 CASE WHEN attgenerated <> '' THEN 'generated' \
                   WHEN attidentity = 'a' THEN 'identity' ELSE '' END \
                 FROM pg_attribute \
                 WHERE attrelid = to_regclass({}) AND attnum > 0 AND NOT attisdropped",
                dialect.quote_literal(&dialect.quote_table(table))
            ),
            (SqlDialect::MySql, [.., name]) => {
                let schema = match table {
                    [schema, _] => dialect.quote_literal(schema),
                    _ => "DATABASE()".to_string(),
                };
                format!(
                    "SELECT COLUMN_NAME, DATA_TYPE, IF(COLUMN_KEY = 'PRI', 'key', ''), \
                     CASE WHEN EXTRA LIKE '%VIRTUAL GENERATED%' \
                       OR EXTRA LIKE '%STORED GENERATED%' THEN 'generated' \
                       WHEN EXTRA LIKE '%auto_increment%' THEN 'auto' ELSE '' END \
                     FROM information_schema.COLUMNS \
                     WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {}",
                    dialect.quote_literal(name)
                )
            }
            (SqlDialect::Sqlite, [.., name]) => {
                let schema = match table {
                    [schema, _] => format!(", {}", dialect.quote_literal(schema)),
                    _ => String::new(),
                };
                format!(
                    "SELECT name, type, CASE WHEN pk > 0 THEN 'key' ELSE '' END, \
                     CASE WHEN hidden IN (2, 3) THEN 'generated' ELSE '' END \
                     FROM pragma_table_xinfo({}{schema}) WHERE hidden <> 1",
                    dialect.quote_literal(name)
                )
            }
            (SqlDialect::MySql | SqlDialect::Sqlite, []) => bail!("the query names no table"),
        };
        self.catalog(&sql)
            .await?
            .into_iter()
            .map(|row| {
                let mut cells = row.into_iter();
                Ok(StoredColumn {
                    name: cells.next().flatten().context("unnamed column")?,
                    type_name: cells.next().flatten().unwrap_or_default(),
                    is_key: cells.next().flatten().as_deref() == Some("key"),
                    fill: match cells.next().flatten().as_deref() {
                        Some("generated") => ColumnFill::Generated,
                        Some("identity") => ColumnFill::IdentityAlways,
                        Some("auto") => ColumnFill::AutoIncrement,
                        _ => ColumnFill::Ordinary,
                    },
                })
            })
            .collect()
    }
}

fn first_cell(output: &QueryOutput) -> Option<&str> {
    output.rows.first()?.first()?.as_deref()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{CellEdit, MAX_QUERY_ROWS};

    pub(crate) async fn sqlite_client(
        directory: &Path,
        read_only: bool,
    ) -> Result<SqlClient, ConnectError> {
        let config = ConnectionConfig {
            name: "test".into(),
            url: if read_only {
                "sqlite:test.db".into()
            } else {
                "sqlite:test.db?mode=rwc".into()
            },
            read_only,
            region: None,
            endpoint: None,
            profile: None,
            access_key_id: None,
            color: None,
            confirm_writes: false,
        };
        SqlClient::connect(
            &config,
            DatabaseKind::Sqlite,
            None,
            Some(Arc::from(directory)),
        )
        .await
    }

    #[tokio::test]
    async fn test_sqlite_queries_and_catalog() {
        let directory = tempfile::tempdir().unwrap();
        let client = sqlite_client(directory.path(), false).await.unwrap();
        let session = QuerySession::default();

        let output = client
            .run(
                &session,
                "CREATE TABLE users (id INTEGER, name TEXT, score REAL, avatar BLOB); \
                 INSERT INTO users VALUES (1, 'Ada', 1.5, x'ff00'), (2, NULL, NULL, NULL);",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();
        assert_eq!(output.rows_affected, Some(2));

        let output = client
            .run(&session, "SELECT * FROM users ORDER BY id", MAX_QUERY_ROWS)
            .await
            .unwrap();
        assert_eq!(output.columns, ["id", "name", "score", "avatar"]);
        assert_eq!(
            output.rows,
            [
                vec![
                    Some("1".to_string()),
                    Some("Ada".to_string()),
                    Some("1.5".to_string()),
                    Some("0xff00".to_string()),
                ],
                vec![Some("2".to_string()), None, None, None],
            ]
        );

        let empty = client
            .run(
                &session,
                "SELECT id, name AS label FROM users WHERE id = 3;",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();
        assert_eq!(empty.columns, ["id", "label"]);
        assert!(empty.rows.is_empty());
        let unmatched_update = client
            .run(
                &session,
                "UPDATE users SET id = 4 WHERE id = 3 RETURNING id",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();
        assert!(unmatched_update.columns.is_empty());

        let tables = client.children(&[]).await.unwrap();
        assert_eq!(tables, [ExplorerNode::new("users", NodeKind::Table)]);
        let columns = client.children(&["users".to_string()]).await.unwrap();
        assert_eq!(columns.len(), 4);
        assert_eq!(columns[1].detail.as_deref(), Some("TEXT"));

        let schemas = client.table_schemas().await.unwrap();
        assert_eq!(schemas.len(), 1);
        assert_eq!(schemas[0].columns, ["id", "name", "score", "avatar"]);
    }

    #[tokio::test]
    async fn test_session_keeps_transaction_open_between_statements() {
        let directory = tempfile::tempdir().unwrap();
        let client = sqlite_client(directory.path(), false).await.unwrap();
        let session = QuerySession::default();
        for sql in [
            "CREATE TABLE items (id INTEGER)",
            "BEGIN",
            "INSERT INTO items VALUES (1)",
            "ROLLBACK",
        ] {
            client.run(&session, sql, MAX_QUERY_ROWS).await.unwrap();
        }
        let output = client
            .run(&session, "SELECT count(*) FROM items", MAX_QUERY_ROWS)
            .await
            .unwrap();
        assert_eq!(first_cell(&output), Some("0"));
    }

    #[tokio::test]
    async fn test_read_only_connection_rejects_writes() {
        let directory = tempfile::tempdir().unwrap();
        let writable = sqlite_client(directory.path(), false).await.unwrap();
        writable
            .run(
                &QuerySession::default(),
                "CREATE TABLE items (id INTEGER)",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();

        let client = sqlite_client(directory.path(), true).await.unwrap();
        let session = QuerySession::default();
        let error = client
            .run(&session, "INSERT INTO items VALUES (1)", MAX_QUERY_ROWS)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("readonly"), "{error}");
        assert!(
            client
                .run(&session, "SELECT * FROM items", MAX_QUERY_ROWS)
                .await
                .is_ok()
        );
    }

    async fn edit_first_row(
        client: &SqlClient,
        session: &QuerySession,
        statement: &str,
        column: usize,
        value: Option<&str>,
    ) -> Result<Option<String>> {
        let output = client.run(session, statement, MAX_QUERY_ROWS).await?;
        let edit = CellEdit {
            statement: statement.to_string(),
            columns: output.columns,
            row: output.rows.into_iter().next().context("no rows")?,
            document_id: None,
            column,
            value: value.map(str::to_string),
        };
        client.update_cell(session, &edit).await
    }

    #[tokio::test]
    async fn test_update_cell() {
        let directory = tempfile::tempdir().unwrap();
        let client = sqlite_client(directory.path(), false).await.unwrap();
        let session = QuerySession::default();
        client
            .run(
                &session,
                "CREATE TABLE \"odd \"\"table\" (tenant TEXT, id INTEGER, name TEXT, image BLOB, \
                   PRIMARY KEY (tenant, id)); \
                 INSERT INTO \"odd \"\"table\" VALUES ('a', 1, 'Ada', x'ff'), ('b', 1, 'Bob', x'ff'); \
                 CREATE TABLE keyless (name TEXT); \
                 INSERT INTO keyless VALUES ('x');", MAX_QUERY_ROWS)
            .await
            .unwrap();
        let select = "SELECT * FROM \"odd \"\"table\" ORDER BY tenant";

        let text = |text: &str| Some(text.to_string());
        for (column, value, stored) in [
            (2, Some("O'Brien \\"), text("O'Brien \\")),
            (2, None, None),
            (3, Some("0xfe00"), text("0xfe00")),
            // SQLite converts the text to the type of the column.
            (1, Some("007"), text("7")),
        ] {
            assert_eq!(
                edit_first_row(&client, &session, select, column, value)
                    .await
                    .unwrap(),
                stored
            );
        }
        let output = client.run(&session, select, MAX_QUERY_ROWS).await.unwrap();
        assert_eq!(
            output.rows,
            [
                vec![text("a"), text("7"), None, text("0xfe00")],
                vec![text("b"), text("1"), text("Bob"), text("0xff")],
            ]
        );

        client.run(&session, "BEGIN", MAX_QUERY_ROWS).await.unwrap();
        edit_first_row(&client, &session, select, 2, Some("undone"))
            .await
            .unwrap();
        client
            .run(&session, "ROLLBACK", MAX_QUERY_ROWS)
            .await
            .unwrap();
        let output = client.run(&session, select, MAX_QUERY_ROWS).await.unwrap();
        assert_eq!(output.rows[0][2], None);

        for (statement, column, expected) in [
            ("SELECT * FROM keyless", 0, "no primary key"),
            (
                "SELECT tenant, name FROM \"odd \"\"table\"",
                1,
                "add the primary key column id",
            ),
        ] {
            let error = edit_first_row(&client, &session, statement, column, Some("y"))
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }

        let client = sqlite_client(directory.path(), true).await.unwrap();
        let session = QuerySession::default();
        let error = edit_first_row(&client, &session, select, 2, Some("y"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("read-only"), "{error}");
    }

    #[tokio::test]
    async fn test_large_results_are_truncated() {
        let directory = tempfile::tempdir().unwrap();
        let client = sqlite_client(directory.path(), false).await.unwrap();
        let output = client
            .run(
                &QuerySession::default(),
                "WITH RECURSIVE numbers(n) AS \
                 (SELECT 1 UNION ALL SELECT n + 1 FROM numbers WHERE n < 5000) \
                 SELECT n FROM numbers",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();
        assert_eq!(output.rows.len(), MAX_QUERY_ROWS);
        assert!(output.truncated);
    }

    #[test]
    fn test_identifiers_are_quoted_when_needed() {
        assert_eq!(SqlDialect::Postgres.identifier("user_id"), "user_id");
        assert_eq!(SqlDialect::Postgres.identifier("userId"), "\"userId\"");
        assert_eq!(SqlDialect::MySql.identifier("userId"), "userId");
        assert_eq!(SqlDialect::MySql.identifier("2nd"), "`2nd`");
        assert_eq!(SqlDialect::MySql.quote_literal(r"a'\"), r"'a''\\'");
        assert_eq!(SqlDialect::Postgres.quote_literal(r"a'\"), r"E'a''\\'");
        assert_eq!(SqlDialect::MySql.value_literal("5", "bigint"), "5");
        assert_eq!(SqlDialect::MySql.value_literal("5", "varchar"), "'5'");
        assert_eq!(
            SqlDialect::MySql.value_literal("5 OR 1", "bigint"),
            "'5 OR 1'"
        );
        assert_eq!(SqlDialect::MySql.value_literal("0xff", "blob"), "x'ff'");
    }
}
