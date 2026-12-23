//! What the catalog says about one table, view or collection.

use anyhow::{Context as _, Result, ensure};
use sqlparser::{
    ast::Statement,
    dialect::SQLiteDialect,
    parser::Parser,
    tokenizer::{Token, TokenWithSpan, Tokenizer},
};

use crate::{
    SqlDialect,
    foreign_keys::{ForeignKey, KeyDirection, foreign_keys},
    sql::{SqlClient, SqlConnection},
    statements,
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TableStructure {
    pub sections: Vec<StructureSection>,
    pub definition: Option<Result<Definition, String>>,
    /// Said above the sections.
    pub note: Option<&'static str>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StructureSection {
    pub title: &'static str,
    pub headers: &'static [&'static str],
    pub rows: Result<Vec<StructureRow>, String>,
}

impl StructureSection {
    pub(crate) fn new(
        title: &'static str,
        headers: &'static [&'static str],
        rows: Result<Vec<StructureRow>>,
    ) -> Self {
        Self {
            title,
            headers,
            rows: rows.map_err(|error| format!("{error:#}")),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StructureRow {
    pub cells: Vec<String>,
    /// The table at the other end of a foreign key.
    pub target: Option<Vec<String>>,
}

impl StructureRow {
    pub(crate) fn new(cells: Vec<String>) -> Self {
        Self {
            cells,
            target: None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Definition {
    pub heading: &'static str,
    /// What the text leaves out.
    pub omissions: Option<&'static str>,
    pub text: String,
}

pub(crate) const COLUMN_HEADERS: &[&str] = &[
    "Name",
    "Type",
    "Nullable",
    "Default",
    "Primary key",
    "Generated",
];
pub(crate) const INDEX_HEADERS: &[&str] = &[
    "Name",
    "Columns or expression",
    "Unique",
    "Method",
    "Partial condition",
];
const FOREIGN_KEY_HEADERS: &[&str] = &["Columns", "References", "On update", "On delete"];
const REFERENCED_BY_HEADERS: &[&str] = &["Referencing", "Columns", "On update", "On delete"];
const CONSTRAINT_HEADERS: &[&str] = &["Name", "Kind", "Definition"];

const POSTGRES_TABLE_OMISSIONS: &str = "Leaves out triggers, row security policies, partitioning \
    and inheritance, collations, storage parameters, tablespaces, comments, ownership and grants.";
const POSTGRES_VIEW_OMISSIONS: &str =
    "Leaves out triggers, view options, comments, ownership and grants.";

fn foreign_key_row(direction: KeyDirection, key: ForeignKey) -> StructureRow {
    let table = key.table.join(".");
    let columns = key.columns.join(", ");
    let referenced = key.referenced_columns.join(", ");
    let (first, second) = match direction {
        KeyDirection::Outgoing => (columns, format!("{table}({referenced})")),
        KeyDirection::Incoming => (format!("{table}({columns})"), referenced),
    };
    StructureRow {
        cells: vec![first, second, key.on_update, key.on_delete],
        target: Some(key.table),
    }
}

/// The literals that identify a table in the catalog of its database.
struct CatalogName {
    /// For PostgreSQL, the argument of `to_regclass`.
    regclass: String,
    schema: String,
    name: String,
    /// The second argument of SQLite's table functions, if the path names a database.
    schema_argument: String,
}

impl CatalogName {
    fn new(dialect: SqlDialect, table: &[String]) -> Result<Self> {
        let name = table.last().context("no table was named")?;
        let schema = match table {
            [schema, _] => Some(dialect.quote_literal(schema)),
            _ => None,
        };
        Ok(Self {
            regclass: dialect.quote_literal(&dialect.quote_table(table)),
            schema_argument: schema
                .as_ref()
                .map_or_else(String::new, |schema| format!(", {schema}")),
            schema: schema.unwrap_or_else(|| "DATABASE()".to_string()),
            name: dialect.quote_literal(name),
        })
    }
}

/// Every statement returns the cells of [`COLUMN_HEADERS`].
fn columns_statement(dialect: SqlDialect, table: &[String]) -> Result<String> {
    let CatalogName {
        regclass,
        schema,
        name,
        schema_argument,
    } = CatalogName::new(dialect, table)?;
    Ok(match dialect {
        SqlDialect::Postgres => format!(
            "SELECT attname, format_type(atttypid, atttypmod), \
               CASE WHEN attnotnull THEN 'no' ELSE 'yes' END, \
               CASE WHEN attgenerated = '' THEN pg_get_expr(adbin, adrelid) END, \
               CASE WHEN EXISTS (SELECT 1 FROM pg_index WHERE indrelid = attrelid \
                 AND indisprimary AND attnum = ANY(indkey)) THEN 'yes' ELSE '' END, \
               CASE WHEN attidentity = 'a' THEN 'identity (always)' \
                 WHEN attidentity = 'd' THEN 'identity (by default)' \
                 WHEN attgenerated <> '' THEN pg_get_expr(adbin, adrelid) ELSE '' END \
             FROM pg_attribute \
             LEFT JOIN pg_attrdef ON adrelid = attrelid AND adnum = attnum \
             WHERE attrelid = to_regclass({regclass}) AND attnum > 0 AND NOT attisdropped \
             ORDER BY attnum"
        ),
        SqlDialect::MySql => format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, IF(IS_NULLABLE = 'YES', 'yes', 'no'), \
               COLUMN_DEFAULT, IF(COLUMN_KEY = 'PRI', 'yes', ''), \
               CASE WHEN EXTRA LIKE '%VIRTUAL GENERATED%' OR EXTRA LIKE '%STORED GENERATED%' \
                 THEN GENERATION_EXPRESSION \
                 WHEN EXTRA LIKE '%auto_increment%' THEN 'auto_increment' ELSE '' END \
             FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {name} ORDER BY ORDINAL_POSITION"
        ),
        SqlDialect::Sqlite => format!(
            "SELECT name, type, CASE WHEN \"notnull\" = 0 THEN 'yes' ELSE 'no' END, dflt_value, \
               CASE WHEN pk > 0 THEN 'yes' ELSE '' END, \
               CASE hidden WHEN 2 THEN 'virtual' WHEN 3 THEN 'stored' ELSE '' END \
             FROM pragma_table_xinfo({name}{schema_argument}) WHERE hidden <> 1 ORDER BY cid"
        ),
    })
}

/// Returns the cells of [`INDEX_HEADERS`], and for SQLite the statement that made the index.
/// MariaDB and old MySQL don't know index expressions.
fn indexes_statement(
    dialect: SqlDialect,
    table: &[String],
    has_expressions: bool,
) -> Result<String> {
    let CatalogName {
        regclass,
        schema,
        name,
        schema_argument,
    } = CatalogName::new(dialect, table)?;
    Ok(match dialect {
        SqlDialect::Postgres => format!(
            "SELECT indexes.relname, \
               (SELECT string_agg(pg_get_indexdef(indexrelid, position, true), ', ' \
                 ORDER BY position) \
                 FROM generate_series(1, indnkeyatts::int) AS position), \
               CASE WHEN indisunique THEN 'yes' ELSE 'no' END, amname, \
               pg_get_expr(indpred, indrelid) \
             FROM pg_index \
             JOIN pg_class AS indexes ON indexes.oid = indexrelid \
             JOIN pg_am ON pg_am.oid = indexes.relam \
             WHERE indrelid = to_regclass({regclass}) ORDER BY indexes.relname"
        ),
        SqlDialect::MySql => {
            let part = if has_expressions {
                "COALESCE(COLUMN_NAME, EXPRESSION)"
            } else {
                "COLUMN_NAME"
            };
            format!(
                "SELECT INDEX_NAME, \
                   GROUP_CONCAT({part} ORDER BY SEQ_IN_INDEX SEPARATOR ', '), \
                   IF(MAX(NON_UNIQUE) = 0, 'yes', 'no'), MAX(INDEX_TYPE), '' \
                 FROM information_schema.STATISTICS \
                 WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {name} \
                 GROUP BY INDEX_NAME ORDER BY INDEX_NAME"
            )
        }
        SqlDialect::Sqlite => {
            let catalog = match table {
                [schema, _] => format!("{}.sqlite_master", dialect.quote_identifier(schema)),
                _ => "sqlite_master".to_string(),
            };
            format!(
                "SELECT indexes.name, \
                   (SELECT group_concat(coalesce(name, '<expression>'), ', ') \
                     FROM pragma_index_info(indexes.name{schema_argument})), \
                   CASE WHEN indexes.\"unique\" THEN 'yes' ELSE 'no' END, 'btree', '', \
                   (SELECT sql FROM {catalog} WHERE type = 'index' AND name = indexes.name) \
                 FROM pragma_index_list({name}{schema_argument}) AS indexes ORDER BY indexes.name"
            )
        }
    })
}

/// Returns the cells of [`CONSTRAINT_HEADERS`]. SQLite only lists unique constraints here.
fn constraints_statement(dialect: SqlDialect, table: &[String]) -> Result<String> {
    let CatalogName {
        regclass,
        schema,
        name,
        schema_argument,
    } = CatalogName::new(dialect, table)?;
    Ok(match dialect {
        SqlDialect::Postgres => format!(
            "SELECT conname, CASE contype WHEN 'c' THEN 'check' WHEN 'u' THEN 'unique' \
               ELSE 'exclusion' END, pg_get_constraintdef(oid) \
             FROM pg_constraint \
             WHERE conrelid = to_regclass({regclass}) AND contype IN ('c', 'u', 'x') \
             ORDER BY conname"
        ),
        SqlDialect::MySql => format!(
            "SELECT listed.CONSTRAINT_NAME, LOWER(listed.CONSTRAINT_TYPE), \
               IF(listed.CONSTRAINT_TYPE = 'CHECK', \
                 (SELECT MAX(CHECK_CLAUSE) FROM information_schema.CHECK_CONSTRAINTS AS checks \
                   WHERE checks.CONSTRAINT_SCHEMA = listed.CONSTRAINT_SCHEMA \
                     AND checks.CONSTRAINT_NAME = listed.CONSTRAINT_NAME), \
                 (SELECT GROUP_CONCAT(COLUMN_NAME ORDER BY ORDINAL_POSITION SEPARATOR ', ') \
                   FROM information_schema.KEY_COLUMN_USAGE AS parts \
                   WHERE parts.CONSTRAINT_SCHEMA = listed.CONSTRAINT_SCHEMA \
                     AND parts.CONSTRAINT_NAME = listed.CONSTRAINT_NAME \
                     AND parts.TABLE_NAME = listed.TABLE_NAME)) \
             FROM information_schema.TABLE_CONSTRAINTS AS listed \
             WHERE listed.TABLE_SCHEMA = {schema} AND listed.TABLE_NAME = {name} \
               AND listed.CONSTRAINT_TYPE IN ('CHECK', 'UNIQUE') \
             ORDER BY listed.CONSTRAINT_NAME"
        ),
        SqlDialect::Sqlite => format!(
            "SELECT indexes.name, 'unique', \
               (SELECT group_concat(name, ', ') \
                 FROM pragma_index_info(indexes.name{schema_argument})) \
             FROM pragma_index_list({name}{schema_argument}) AS indexes \
             WHERE indexes.origin = 'u' ORDER BY indexes.name"
        ),
    })
}

/// The statements that made a SQLite table or view, its indexes and its triggers.
fn sqlite_definition_statement(table: &[String]) -> Result<String> {
    let dialect = SqlDialect::Sqlite;
    let CatalogName { name, .. } = CatalogName::new(dialect, table)?;
    let catalog = match table {
        [schema, _] => format!("{}.sqlite_master", dialect.quote_identifier(schema)),
        _ => "sqlite_master".to_string(),
    };
    Ok(format!(
        "SELECT sql, type FROM {catalog} \
         WHERE tbl_name = {name} COLLATE NOCASE AND sql IS NOT NULL \
         ORDER BY CASE type WHEN 'index' THEN 1 WHEN 'trigger' THEN 2 ELSE 0 END, name"
    ))
}

/// The columns, constraints and other indexes of a PostgreSQL table, for its definition.
fn postgres_definition_statements(table: &[String]) -> Result<[String; 3]> {
    let CatalogName { regclass, .. } = CatalogName::new(SqlDialect::Postgres, table)?;
    Ok([
        format!(
            "SELECT quote_ident(attname), format_type(atttypid, atttypmod), \
               CASE WHEN attnotnull THEN 'NOT NULL' ELSE '' END, pg_get_expr(adbin, adrelid), \
               attidentity, attgenerated \
             FROM pg_attribute \
             LEFT JOIN pg_attrdef ON adrelid = attrelid AND adnum = attnum \
             WHERE attrelid = to_regclass({regclass}) AND attnum > 0 AND NOT attisdropped \
             ORDER BY attnum"
        ),
        format!(
            "SELECT quote_ident(conname), pg_get_constraintdef(oid) FROM pg_constraint \
             WHERE conrelid = to_regclass({regclass}) AND contype IN ('p', 'u', 'f', 'c', 'x') \
             ORDER BY contype <> 'p', conname"
        ),
        format!(
            "SELECT pg_get_indexdef(indexrelid) FROM pg_index \
             WHERE indrelid = to_regclass({regclass}) AND NOT EXISTS ( \
               SELECT 1 FROM pg_constraint \
               WHERE conindid = indexrelid AND conrelid = indrelid) \
             ORDER BY 1"
        ),
    ])
}

type CatalogRows = Vec<Vec<Option<String>>>;

fn cell(row: &[Option<String>], index: usize) -> &str {
    row.get(index)
        .and_then(|cell| cell.as_deref())
        .unwrap_or_default()
}

fn assemble_postgres_table(
    name: &str,
    columns: &CatalogRows,
    constraints: &CatalogRows,
    indexes: &CatalogRows,
) -> String {
    let columns = columns.iter().map(|row| {
        let mut line = format!("    {} {}", cell(row, 0), cell(row, 1));
        let expression = cell(row, 3);
        match (cell(row, 4), cell(row, 5)) {
            ("a", _) => line.push_str(" GENERATED ALWAYS AS IDENTITY"),
            ("d", _) => line.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
            (_, "s") => line.push_str(&format!(" GENERATED ALWAYS AS ({expression}) STORED")),
            (_, "v") => line.push_str(&format!(" GENERATED ALWAYS AS ({expression}) VIRTUAL")),
            _ if !expression.is_empty() => line.push_str(&format!(" DEFAULT {expression}")),
            _ => {}
        }
        if !cell(row, 2).is_empty() {
            line.push_str(" NOT NULL");
        }
        line
    });
    let constraints = constraints
        .iter()
        .map(|row| format!("    CONSTRAINT {} {}", cell(row, 0), cell(row, 1)));
    let body = columns.chain(constraints).collect::<Vec<_>>().join(",\n");
    let mut definition = format!("CREATE TABLE {name} (\n{body}\n);\n");
    for row in indexes {
        definition.push_str(&format!("\n{};", cell(row, 0)));
    }
    definition
}

async fn postgres_definition(
    connection: &mut SqlConnection,
    table: &[String],
) -> Result<Definition> {
    let dialect = SqlDialect::Postgres;
    let CatalogName { regclass, .. } = CatalogName::new(dialect, table)?;
    let name = dialect.quote_table(table);
    let kind = connection
        .catalog(&format!(
            "SELECT relkind FROM pg_class WHERE oid = to_regclass({regclass})"
        ))
        .await?;
    let kind = kind.first().context("the table no longer exists")?;
    let heading = "Reconstructed definition";
    let view = match cell(kind, 0) {
        "v" => Some("VIEW"),
        "m" => Some("MATERIALIZED VIEW"),
        _ => None,
    };
    if let Some(view) = view {
        let rows = connection
            .catalog(&format!(
                "SELECT pg_get_viewdef(to_regclass({regclass}), true)"
            ))
            .await?;
        let body = rows.first().map_or("", |row| cell(row, 0));
        return Ok(Definition {
            heading,
            omissions: Some(POSTGRES_VIEW_OMISSIONS),
            text: format!("CREATE {view} {name} AS\n{body}"),
        });
    }
    let [columns, constraints, indexes] = postgres_definition_statements(table)?;
    let columns = connection.catalog(&columns).await?;
    let constraints = connection.catalog(&constraints).await?;
    let indexes = connection.catalog(&indexes).await?;
    Ok(Definition {
        heading,
        omissions: Some(POSTGRES_TABLE_OMISSIONS),
        text: assemble_postgres_table(&name, &columns, &constraints, &indexes),
    })
}

async fn definition(
    connection: &mut SqlConnection,
    dialect: SqlDialect,
    table: &[String],
) -> Result<Definition> {
    let text = match dialect {
        SqlDialect::Postgres => return postgres_definition(connection, table).await,
        SqlDialect::MySql => {
            let rows = connection
                .catalog(&format!("SHOW CREATE TABLE {}", dialect.quote_table(table)))
                .await?;
            // The statement is the second column, for tables and views alike.
            rows.first()
                .and_then(|row| row.get(1).cloned().flatten())
                .context("the server returned no definition")?
        }
        SqlDialect::Sqlite => {
            let rows = connection
                .catalog(&sqlite_definition_statement(table)?)
                .await?;
            ensure!(!rows.is_empty(), "the table no longer exists");
            rows.iter()
                .map(|row| format!("{};", cell(row, 0)))
                .collect::<Vec<_>>()
                .join("\n\n")
        }
    };
    Ok(Definition {
        heading: "Definition",
        omissions: None,
        text,
    })
}

/// The text of the columns and the condition of a `CREATE INDEX` statement.
fn sqlite_index_parts(statement: &str) -> Option<(String, String)> {
    let statements = Parser::parse_sql(&SQLiteDialect {}, statement).ok()?;
    let [Statement::CreateIndex(index)] = statements.as_slice() else {
        return None;
    };
    let columns = index
        .columns
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let condition = index
        .predicate
        .as_ref()
        .map_or_else(String::new, ToString::to_string);
    Some((columns, condition))
}

/// The `CHECK` constraints of a SQLite `CREATE TABLE` statement, which no catalog table lists.
fn sqlite_checks(statement: &str) -> Result<Vec<StructureRow>> {
    let tokens = Tokenizer::new(&SQLiteDialect {}, statement)
        .with_unescape(false)
        .tokenize_with_location()
        .context("the definition can't be read")?;
    let tokens = tokens
        .iter()
        .filter(|token| !matches!(token.token, Token::Whitespace(_)))
        .collect::<Vec<_>>();
    let is_word = |token: &TokenWithSpan, keyword: &str| {
        matches!(&token.token, Token::Word(word)
            if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(keyword))
    };
    let line_starts = statements::line_starts(statement);
    let mut checks = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let opening = tokens.get(index + 1);
        if !is_word(token, "check") || !opening.is_some_and(|next| next.token == Token::LParen) {
            continue;
        }
        let mut depth = 0usize;
        let closing = tokens.iter().skip(index + 1).find(|token| {
            match token.token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0
        });
        let (Some(opening), Some(closing)) = (opening, closing) else {
            continue;
        };
        let start = statements::byte_offset(statement, &line_starts, opening.span.start);
        let end = statements::byte_offset(statement, &line_starts, closing.span.end);
        let name = index
            .checked_sub(2)
            .and_then(|before| tokens.get(before..index))
            .and_then(|before| match before {
                [keyword, name] if is_word(keyword, "constraint") => Some(name.token.to_string()),
                _ => None,
            })
            .unwrap_or_default();
        let condition = statement.get(start..end).unwrap_or_default();
        checks.push(StructureRow::new(vec![
            name,
            "check".to_string(),
            format!("CHECK {condition}"),
        ]));
    }
    Ok(checks)
}

fn text_rows(rows: CatalogRows, width: usize) -> Vec<StructureRow> {
    rows.into_iter()
        .map(|row| {
            StructureRow::new(
                (0..width)
                    .map(|index| cell(&row, index).to_string())
                    .collect(),
            )
        })
        .collect()
}

async fn columns(
    connection: &mut SqlConnection,
    dialect: SqlDialect,
    table: &[String],
) -> Result<Vec<StructureRow>> {
    let rows = connection
        .catalog(&columns_statement(dialect, table)?)
        .await?;
    ensure!(!rows.is_empty(), "the table no longer exists");
    Ok(text_rows(rows, COLUMN_HEADERS.len()))
}

async fn indexes(
    connection: &mut SqlConnection,
    dialect: SqlDialect,
    table: &[String],
) -> Result<Vec<StructureRow>> {
    let mut rows = connection
        .catalog(&indexes_statement(dialect, table, true)?)
        .await;
    if rows.is_err() && dialect == SqlDialect::MySql {
        rows = connection
            .catalog(&indexes_statement(dialect, table, false)?)
            .await;
    }
    let mut rows = rows?;
    if dialect == SqlDialect::Sqlite {
        for row in &mut rows {
            if let Some((columns, condition)) = sqlite_index_parts(cell(row, 5))
                && let [_, shown_columns, _, _, shown_condition, _] = row.as_mut_slice()
            {
                *shown_columns = Some(columns);
                *shown_condition = Some(condition);
            }
        }
    }
    Ok(text_rows(rows, INDEX_HEADERS.len()))
}

async fn keys(
    connection: &mut SqlConnection,
    dialect: SqlDialect,
    direction: KeyDirection,
    table: &[String],
) -> Result<Vec<StructureRow>> {
    Ok(foreign_keys(connection, dialect, direction, table)
        .await?
        .into_iter()
        .map(|key| foreign_key_row(direction, key))
        .collect())
}

async fn constraints(
    connection: &mut SqlConnection,
    dialect: SqlDialect,
    table: &[String],
) -> Result<Vec<StructureRow>> {
    let rows = connection
        .catalog(&constraints_statement(dialect, table)?)
        .await?;
    let mut rows = text_rows(rows, CONSTRAINT_HEADERS.len());
    if dialect == SqlDialect::Sqlite {
        for statement in connection
            .catalog(&sqlite_definition_statement(table)?)
            .await?
        {
            if cell(&statement, 1) == "table" {
                rows.extend(sqlite_checks(cell(&statement, 0))?);
            }
        }
    }
    Ok(rows)
}

impl SqlClient {
    /// A section whose query fails shows the error, and leaves the others as they are.
    pub async fn table_structure(&self, table: &[String]) -> Result<TableStructure> {
        let dialect = self.dialect();
        let mut connection = self.open_connection().await?;
        let connection = &mut connection;
        let sections = vec![
            StructureSection::new(
                "Columns",
                COLUMN_HEADERS,
                columns(connection, dialect, table).await,
            ),
            StructureSection::new(
                "Indexes",
                INDEX_HEADERS,
                indexes(connection, dialect, table).await,
            ),
            StructureSection::new(
                "Foreign Keys",
                FOREIGN_KEY_HEADERS,
                keys(connection, dialect, KeyDirection::Outgoing, table).await,
            ),
            StructureSection::new(
                "Referenced By",
                REFERENCED_BY_HEADERS,
                keys(connection, dialect, KeyDirection::Incoming, table).await,
            ),
            StructureSection::new(
                "Constraints",
                CONSTRAINT_HEADERS,
                constraints(connection, dialect, table).await,
            ),
        ];
        let definition = definition(connection, dialect, table)
            .await
            .map_err(|error| format!("{error:#}"));
        Ok(TableStructure {
            sections,
            definition: Some(definition),
            note: None,
        })
    }
}

#[cfg(test)]
mod tests;
