use anyhow::{Context as _, Result, bail, ensure};
use mongodb::bson::Bson;
use sqlparser::{
    ast::{Expr, GroupByExpr, Ident, SelectItem, SetExpr, Statement, TableFactor},
    parser::Parser,
};

use crate::{DatabaseKind, SqlDialect, mongo};

/// The `_id` of a MongoDB document with its original type, which the displayed text lacks.
#[derive(Clone, Debug, PartialEq)]
pub struct DocumentId(pub(crate) Bson);

/// A new value for one cell of a query result.
pub struct CellEdit {
    /// The statement that returned the result.
    pub statement: String,
    pub columns: Vec<String>,
    /// The row as it was returned, which identifies the row to change.
    pub row: Vec<Option<String>>,
    pub document_id: Option<DocumentId>,
    pub column: usize,
    /// `None` stores a null.
    pub value: Option<String>,
}

/// Checks whether a result column maps directly to stored data. Whether the row can be identified
/// is only known once the server has been asked for the table's primary key.
pub fn ensure_editable(
    kind: DatabaseKind,
    statement: &str,
    columns: &[String],
    column: usize,
) -> Result<()> {
    match SqlDialect::for_kind(kind) {
        Some(dialect) => {
            SqlSource::parse(dialect, statement, columns)?.stored_column(column)?;
        }
        None => {
            ensure!(kind == DatabaseKind::Mongo, "this result can't be edited");
            mongo::edit_source(statement)?;
            mongo::editable_field(columns, column)?;
        }
    }
    Ok(())
}

/// The path of the table or collection that a result came from.
pub fn source_table(
    kind: DatabaseKind,
    statement: &str,
    columns: &[String],
) -> Result<Vec<String>> {
    match SqlDialect::for_kind(kind) {
        Some(dialect) => Ok(SqlSource::parse(dialect, statement, columns)
            .context("can't tell which table this result comes from")?
            .table),
        None => {
            ensure!(kind == DatabaseKind::Mongo, "this result has no table");
            let (database, collection) = mongo::edit_source(statement)?;
            Ok(database.into_iter().chain([collection]).collect())
        }
    }
}

/// The table behind a result, and the table column behind each result column.
#[derive(Debug, PartialEq)]
pub(crate) struct SqlSource {
    pub table: Vec<String>,
    /// `None` for computed columns.
    pub columns: Vec<Option<String>>,
}

impl SqlSource {
    pub fn parse(dialect: SqlDialect, sql: &str, result_columns: &[String]) -> Result<Self> {
        const SINGLE_TABLE: &str =
            "only the result of a plain SELECT from a single table can be edited";

        let statements = Parser::parse_sql(dialect.parser_dialect(), sql)
            .context("can't tell which table this result comes from")?;
        let [Statement::Query(query)] = statements.as_slice() else {
            bail!(SINGLE_TABLE);
        };
        let SetExpr::Select(select) = query.body.as_ref() else {
            bail!(SINGLE_TABLE);
        };
        let is_grouped = !matches!(
            &select.group_by,
            GroupByExpr::Expressions(expressions, modifiers)
                if expressions.is_empty() && modifiers.is_empty()
        );
        ensure!(
            query.with.is_none()
                && select.distinct.is_none()
                && select.having.is_none()
                && !is_grouped,
            SINGLE_TABLE
        );
        let [from] = select.from.as_slice() else {
            bail!(SINGLE_TABLE);
        };
        let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = &from.relation
        else {
            bail!(SINGLE_TABLE);
        };
        ensure!(
            from.joins.is_empty() && alias.as_ref().is_none_or(|alias| alias.columns.is_empty()),
            SINGLE_TABLE
        );
        let table = name
            .0
            .iter()
            .map(|part| Some(stored_name(dialect, part.as_ident()?)))
            .collect::<Option<Vec<_>>>()
            .context(SINGLE_TABLE)?;

        let columns = match select.projection.as_slice() {
            [SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)] => {
                result_columns.iter().cloned().map(Some).collect::<Vec<_>>()
            }
            items => items
                .iter()
                .map(|item| match item {
                    SelectItem::UnnamedExpr(expression)
                    | SelectItem::ExprWithAlias {
                        expr: expression, ..
                    } => Ok(match expression {
                        Expr::Identifier(name) => Some(stored_name(dialect, name)),
                        Expr::CompoundIdentifier(names) => {
                            names.last().map(|name| stored_name(dialect, name))
                        }
                        _ => None,
                    }),
                    _ => bail!("select either * or named columns to edit the result"),
                })
                .collect::<Result<Vec<_>>>()?,
        };
        ensure!(
            columns.len() == result_columns.len(),
            "can't tell which columns this result comes from"
        );
        Ok(Self { table, columns })
    }

    pub fn stored_column(&self, column: usize) -> Result<&str> {
        self.columns
            .get(column)
            .context("no such column")?
            .as_deref()
            .context("this column is computed by the query")
    }
}

fn stored_name(dialect: SqlDialect, name: &Ident) -> String {
    if dialect == SqlDialect::Postgres && name.quote_style.is_none() {
        name.value.to_lowercase()
    } else {
        name.value.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(sql: &str, columns: &[&str]) -> Result<SqlSource> {
        let columns = columns
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>();
        SqlSource::parse(SqlDialect::Postgres, sql, &columns)
    }

    #[test]
    fn test_finds_source_columns() {
        let source = parse(
            "SELECT u.ID, \"Name\" AS label, upper(email) FROM App.\"Users\" u WHERE id > 1 LIMIT 5;",
            &["id", "label", "upper"],
        )
        .unwrap();
        assert_eq!(source.table, ["app", "Users"]);
        assert_eq!(source.stored_column(0).unwrap(), "id");
        assert_eq!(source.stored_column(1).unwrap(), "Name");
        assert!(source.stored_column(2).is_err());

        let source = parse("SELECT * FROM users", &["id", "Name"]).unwrap();
        assert_eq!(source.stored_column(1).unwrap(), "Name");
    }

    #[test]
    fn test_rejects_results_without_a_single_source_row() {
        for sql in [
            "SELECT * FROM users JOIN orders ON true",
            "SELECT * FROM users, orders",
            "SELECT DISTINCT id FROM users",
            "SELECT id FROM users GROUP BY id",
            "SELECT id FROM users UNION SELECT id FROM orders",
            "WITH users AS (SELECT 1 AS id) SELECT id FROM users",
            "SELECT id FROM (SELECT 1 AS id) AS users",
            "SELECT id FROM users AS renamed(id)",
            "SELECT * FROM generate_series(1, 2)",
            "SELECT id FROM users; SELECT id FROM orders",
            "UPDATE users SET id = 1 RETURNING id",
        ] {
            assert!(parse(sql, &["id"]).is_err(), "{sql}");
        }
    }
}
