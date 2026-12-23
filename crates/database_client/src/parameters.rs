//! `:name` parameters of SQL statements, whose values are only ever sent as bound parameters.

use std::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Result, bail, ensure};
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};
use sqlx::Executor as _;

use crate::{
    DatabaseKind, QueryOutput, QuerySession, SqlDialect,
    sql::{SqlClient, SqlConnection},
    statements,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ParameterType {
    #[default]
    Text,
    Number,
    Boolean,
    Null,
}

impl ParameterType {
    pub const ALL: [ParameterType; 4] = [
        ParameterType::Text,
        ParameterType::Number,
        ParameterType::Boolean,
        ParameterType::Null,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ParameterType::Text => "Text",
            ParameterType::Number => "Number",
            ParameterType::Boolean => "Boolean",
            ParameterType::Null => "NULL",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParameterValue {
    Text(String),
    /// Kept as written, so that no digit is lost.
    Number(String),
    Boolean(bool),
    Null,
}

impl ParameterValue {
    pub fn parse(parameter_type: ParameterType, text: &str) -> Result<Self> {
        Ok(match parameter_type {
            ParameterType::Text => ParameterValue::Text(text.to_string()),
            ParameterType::Number => {
                let number = text.trim();
                let is_number = number.parse::<f64>().is_ok_and(f64::is_finite)
                    && number
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || b"+-.eE".contains(&byte));
                ensure!(is_number, "\"{text}\" is not a number");
                ParameterValue::Number(number.to_string())
            }
            ParameterType::Boolean => match text.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "yes" | "1" => ParameterValue::Boolean(true),
                "false" | "f" | "no" | "0" => ParameterValue::Boolean(false),
                _ => bail!("\"{text}\" is not true or false"),
            },
            ParameterType::Null => ParameterValue::Null,
        })
    }

    /// The value as a confirmation shows it, which is never part of a statement.
    pub fn display(&self) -> String {
        match self {
            ParameterValue::Text(text) => format!("{text:?}"),
            ParameterValue::Number(number) => number.clone(),
            ParameterValue::Boolean(boolean) => boolean.to_string(),
            ParameterValue::Null => "NULL".to_string(),
        }
    }

    fn text(&self) -> Option<String> {
        match self {
            ParameterValue::Text(text) | ParameterValue::Number(text) => Some(text.clone()),
            ParameterValue::Boolean(boolean) => Some(boolean.to_string()),
            ParameterValue::Null => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parameter {
    pub name: String,
    pub value: ParameterValue,
}

/// A statement rewritten to the placeholders of its database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParameterizedStatement {
    pub statement: String,
    /// Each name once, in the order they first appear.
    pub names: Vec<String>,
    /// The index into `names` of every `?`, in order. PostgreSQL numbers its placeholders by
    /// name instead.
    occurrences: Vec<usize>,
}

impl ParameterizedStatement {
    /// The values in the order of `names`.
    fn values<'values>(
        &self,
        parameters: &'values [Parameter],
    ) -> Result<Vec<&'values ParameterValue>> {
        self.names
            .iter()
            .map(|name| {
                parameters
                    .iter()
                    .find(|parameter| parameter.name == *name)
                    .map(|parameter| &parameter.value)
                    .ok_or_else(|| anyhow::anyhow!("there is no value for the parameter :{name}"))
            })
            .collect()
    }
}

enum Bracket {
    Parenthesis,
    ArrayConstructor,
    /// An index or slice of an array, whose first colon separates the bounds of a slice.
    Subscript {
        has_slice_colon: bool,
    },
}

fn is_parameter_name(name: &str) -> bool {
    name.starts_with(|character: char| character.is_alphabetic() || character == '_')
        && name
            .chars()
            .all(|character| character.is_alphanumeric() || character == '_')
}

/// The indices of the colon tokens that start a parameter, with the names.
fn parameter_tokens(dialect: SqlDialect, tokens: &[TokenWithSpan]) -> Vec<(usize, &str)> {
    let mut brackets: Vec<Bracket> = Vec::new();
    let mut previous: Option<&Token> = None;
    let mut found = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match &token.token {
            Token::Whitespace(_) => continue,
            Token::LParen => brackets.push(Bracket::Parenthesis),
            Token::LBracket if dialect == SqlDialect::Postgres => {
                let constructs_array = match previous {
                    Some(Token::Word(word)) => {
                        word.quote_style.is_none() && word.value.eq_ignore_ascii_case("array")
                    }
                    Some(Token::LBracket | Token::Comma) => {
                        matches!(brackets.last(), Some(Bracket::ArrayConstructor))
                    }
                    _ => false,
                };
                brackets.push(if constructs_array {
                    Bracket::ArrayConstructor
                } else {
                    Bracket::Subscript {
                        has_slice_colon: false,
                    }
                });
            }
            Token::RParen | Token::RBracket => {
                brackets.pop();
            }
            Token::Colon => {
                if let Some(Bracket::Subscript { has_slice_colon }) = brackets.last_mut()
                    && !*has_slice_colon
                {
                    *has_slice_colon = true;
                } else if let Some(Token::Word(word)) =
                    tokens.get(index + 1).map(|next| &next.token)
                    && word.quote_style.is_none()
                    && is_parameter_name(&word.value)
                {
                    found.push((index, word.value.as_str()));
                }
            }
            _ => {}
        }
        previous = Some(&token.token);
    }
    found
}

/// Rewrites the `:name` parameters of `sql`. `None` if it has none, as for MongoDB.
pub fn parameterized_statement(
    kind: DatabaseKind,
    sql: &str,
) -> Result<Option<ParameterizedStatement>> {
    let Some(dialect) = SqlDialect::for_kind(kind) else {
        return Ok(None);
    };
    // Text that can't be tokenized is left for the server to reject.
    let Ok(tokens) = Tokenizer::new(dialect.parser_dialect(), sql)
        .with_unescape(false)
        .tokenize_with_location()
    else {
        return Ok(None);
    };
    let found = parameter_tokens(dialect, &tokens);
    if found.is_empty() {
        return Ok(None);
    }
    let has_native_placeholder = tokens.iter().any(|token| match &token.token {
        Token::Placeholder(_) => true,
        Token::AtSign => dialect == SqlDialect::Sqlite,
        _ => false,
    });
    ensure!(
        !has_native_placeholder,
        "a statement can't mix :name parameters with other placeholders"
    );
    ensure!(
        statements::sql_statements(sql, dialect.parser_dialect())
            .ranges
            .len()
            == 1,
        "run a statement with parameters on its own"
    );

    let line_starts = statements::line_starts(sql);
    let mut names: Vec<String> = Vec::new();
    let mut occurrences = Vec::new();
    let mut replacements: Vec<(Range<usize>, String)> = Vec::new();
    for (index, name) in found {
        let (Some(colon), Some(word)) = (tokens.get(index), tokens.get(index + 1)) else {
            continue;
        };
        let start = statements::byte_offset(sql, &line_starts, colon.span.start);
        let end = statements::byte_offset(sql, &line_starts, word.span.end);
        let name_index = names
            .iter()
            .position(|known| known == name)
            .unwrap_or_else(|| {
                names.push(name.to_string());
                names.len() - 1
            });
        occurrences.push(name_index);
        let placeholder = match dialect {
            SqlDialect::Postgres => format!("${}", name_index + 1),
            SqlDialect::MySql | SqlDialect::Sqlite => "?".to_string(),
        };
        // A placeholder right after a word would be read as part of it.
        let joins_word = sql
            .get(..start)
            .and_then(|before| before.chars().next_back())
            .is_some_and(|character| character.is_alphanumeric() || "_$".contains(character));
        let separator = if joins_word { " " } else { "" };
        replacements.push((start..end, format!("{separator}{placeholder}")));
    }
    let mut statement = sql.to_string();
    for (range, placeholder) in replacements.into_iter().rev() {
        statement.replace_range(range, &placeholder);
    }
    Ok(Some(ParameterizedStatement {
        statement,
        names,
        occurrences,
    }))
}

/// Tells the statements that are prepared on one PostgreSQL session apart.
static PREPARED_STATEMENTS: AtomicU64 = AtomicU64::new(0);

// sqlx asks PostgreSQL and MySQL for binary results to bound queries, which would show values
// differently than the server formats them, and can't send text for PostgreSQL to convert to the
// type that a parameter needs. So the values are bound to session variables, and the statement is
// prepared and executed in the text protocol, reading them from there.
impl SqlConnection {
    async fn collect_bound(
        &mut self,
        parameterized: &ParameterizedStatement,
        values: &[&ParameterValue],
        max_rows: usize,
    ) -> Result<QueryOutput, sqlx::Error> {
        match self {
            SqlConnection::Postgres(_) => {
                self.collect_bound_postgres(&parameterized.statement, values, max_rows)
                    .await
            }
            SqlConnection::MySql(_) => {
                self.collect_bound_mysql(parameterized, values, max_rows)
                    .await
            }
            SqlConnection::Sqlite(connection) => {
                let mut query = sqlx::query(&parameterized.statement).persistent(false);
                for value in parameterized
                    .occurrences
                    .iter()
                    .filter_map(|&index| values.get(index))
                {
                    query = match value {
                        ParameterValue::Text(text) => query.bind(text.clone()),
                        ParameterValue::Number(number) => match number.parse::<i64>() {
                            Ok(integer) => query.bind(integer),
                            Err(_) => query.bind(number.parse::<f64>().ok()),
                        },
                        ParameterValue::Boolean(boolean) => query.bind(*boolean),
                        ParameterValue::Null => query.bind(None::<String>),
                    };
                }
                crate::sql::collect_sqlite(connection, query, max_rows).await
            }
        }
    }

    async fn collect_bound_postgres(
        &mut self,
        statement: &str,
        values: &[&ParameterValue],
        max_rows: usize,
    ) -> Result<QueryOutput, sqlx::Error> {
        let name = format!(
            "zed_parameters_{}",
            PREPARED_STATEMENTS.fetch_add(1, Ordering::Relaxed)
        );
        self.collect(&format!("PREPARE {name} AS {statement}"), 1)
            .await?;
        let settings = (1..=values.len())
            .map(|number| format!("zed.parameter_{number}"))
            .collect::<Vec<_>>();
        let outcome = self
            .execute_postgres(&name, &settings, values, max_rows)
            .await;
        // The rest of a truncated result is discarded with the session.
        if !outcome.as_ref().is_ok_and(|output| output.truncated) {
            let mut cleanup = format!("DEALLOCATE {name}");
            for setting in &settings {
                cleanup.push_str(&format!("; SELECT set_config('{setting}', '', false)"));
            }
            // Fails in a transaction that the statement has broken, which forgets the settings.
            if let Err(error) = self.collect(&cleanup, 1).await {
                log::debug!("could not clean up after a statement with parameters: {error}");
            }
        }
        outcome
    }

    async fn execute_postgres(
        &mut self,
        name: &str,
        settings: &[String],
        values: &[&ParameterValue],
        max_rows: usize,
    ) -> Result<QueryOutput, sqlx::Error> {
        // The server's guess for each parameter, from where the statement uses it.
        let types = self
            .collect(&postgres_types_statement(name), values.len())
            .await?;
        let mut arguments = Vec::with_capacity(values.len());
        for ((setting, value), row) in settings.iter().zip(values).zip(types.rows) {
            let type_name = row.into_iter().next().flatten().unwrap_or_default();
            let argument = match value.text() {
                Some(text) => {
                    if let SqlConnection::Postgres(connection) = self {
                        let query = sqlx::query("SELECT set_config($1, $2, false)")
                            .bind(setting)
                            .bind(text);
                        connection.execute(query).await?;
                    }
                    format!("CAST(current_setting('{setting}') AS {type_name})")
                }
                None => format!("CAST(NULL AS {type_name})"),
            };
            arguments.push(argument);
        }
        self.collect(
            &format!("EXECUTE {name} ({})", arguments.join(", ")),
            max_rows,
        )
        .await
    }

    async fn collect_bound_mysql(
        &mut self,
        parameterized: &ParameterizedStatement,
        values: &[&ParameterValue],
        max_rows: usize,
    ) -> Result<QueryOutput, sqlx::Error> {
        let variables = (1..=parameterized.occurrences.len())
            .map(|number| format!("@zed_parameter_{number}"))
            .collect::<Vec<_>>();
        if let SqlConnection::MySql(connection) = self {
            let text = sqlx::query("SET @zed_statement = ?").bind(&parameterized.statement);
            connection.execute(text).await?;
            let bound = parameterized
                .occurrences
                .iter()
                .filter_map(|&index| values.get(index));
            for (variable, value) in variables.iter().zip(bound) {
                let (expression, value) = mysql_assignment(value);
                let sql = format!("SET {variable} = {expression}");
                let query = sqlx::query(&sql).persistent(false);
                let query = match value {
                    MySqlValue::Text(text) => query.bind(text),
                    MySqlValue::Signed(number) => query.bind(number),
                    MySqlValue::Unsigned(number) => query.bind(number),
                    MySqlValue::Float(number) => query.bind(number),
                };
                connection.execute(query).await?;
            }
        }
        self.collect("PREPARE zed_parameters FROM @zed_statement", 1)
            .await?;
        let outcome = self
            .collect(
                &format!("EXECUTE zed_parameters USING {}", variables.join(", ")),
                max_rows,
            )
            .await;
        if !outcome.as_ref().is_ok_and(|output| output.truncated) {
            let cleared = variables
                .iter()
                .map(|variable| format!(", {variable} = NULL"))
                .collect::<String>();
            self.collect("DEALLOCATE PREPARE zed_parameters", 1).await?;
            self.collect(&format!("SET @zed_statement = NULL{cleared}"), 1)
                .await?;
        }
        outcome
    }
}

fn postgres_types_statement(name: &str) -> String {
    // A type modifier of -1 keeps `character` from meaning `character(1)`.
    format!(
        "SELECT format_type(types.type_id::oid, -1) FROM pg_prepared_statements, \
         unnest(parameter_types) WITH ORDINALITY AS types(type_id, position) \
         WHERE name = '{name}' ORDER BY position"
    )
}

#[derive(Debug, PartialEq)]
enum MySqlValue {
    Text(Option<String>),
    Signed(i64),
    Unsigned(u64),
    Float(f64),
}

/// The expression that keeps the type and the digits of a value in a user variable.
fn mysql_assignment(value: &ParameterValue) -> (String, MySqlValue) {
    let plain = || "?".to_string();
    match value {
        ParameterValue::Text(text) => (plain(), MySqlValue::Text(Some(text.clone()))),
        ParameterValue::Null => (plain(), MySqlValue::Text(None)),
        ParameterValue::Boolean(boolean) => (plain(), MySqlValue::Signed(i64::from(*boolean))),
        ParameterValue::Number(number) => {
            if let Ok(integer) = number.parse::<i64>() {
                (plain(), MySqlValue::Signed(integer))
            } else if let Ok(integer) = number.parse::<u64>() {
                (plain(), MySqlValue::Unsigned(integer))
            } else if number.contains(['e', 'E'])
                && let Ok(float) = number.parse::<f64>()
            {
                (plain(), MySqlValue::Float(float))
            } else {
                let scale = number
                    .split_once('.')
                    .map_or(0, |(_, fraction)| fraction.len().min(30));
                (
                    format!("CAST(? AS DECIMAL(65, {scale}))"),
                    MySqlValue::Text(Some(number.clone())),
                )
            }
        }
    }
}

impl SqlClient {
    pub(crate) async fn run_parameterized(
        &self,
        session: &QuerySession,
        parameterized: &ParameterizedStatement,
        parameters: &[Parameter],
        max_rows: usize,
    ) -> Result<QueryOutput> {
        let values = parameterized.values(parameters)?;
        let mut checkout = self.checkout(session).await?;
        let outcome = checkout
            .connection
            .collect_bound(parameterized, &values, max_rows)
            .await;
        self.finish_run(checkout, outcome, &parameterized.statement)
            .await
    }
}

#[cfg(test)]
mod tests;
