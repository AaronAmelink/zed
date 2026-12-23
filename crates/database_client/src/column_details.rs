//! What the catalog says about the columns of a result, for editing them.

use anyhow::{Context as _, Result};

use crate::{
    QuerySession, SqlDialect,
    cell_edit::SqlSource,
    sql::{SqlClient, SqlConnection},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDetails {
    pub type_name: String,
    pub is_nullable: bool,
    pub is_primary_key: bool,
    /// Every value the column accepts, if there is a fixed set of them.
    pub choices: Option<Vec<String>>,
}

struct CatalogColumn {
    name: String,
    details: ColumnDetails,
}

/// PostgreSQL results show booleans as `t` and `f`.
const POSTGRES_BOOLEANS: [&str; 2] = ["t", "f"];

fn catalog_statement(dialect: SqlDialect, table: &[String]) -> Result<String> {
    let name = table.last().context("the query names no table")?;
    let schema = match table {
        [schema, _] => Some(schema),
        _ => None,
    };
    // Every statement returns: name, type, "nullable", "key", and the type's values as far as
    // they are needed to tell the choices.
    Ok(match dialect {
        SqlDialect::Postgres => format!(
            "SELECT attname, format_type(atttypid, atttypmod), \
               CASE WHEN attnotnull THEN '' ELSE 'nullable' END, \
               CASE WHEN EXISTS (SELECT 1 FROM pg_index \
                 WHERE indrelid = attrelid AND indisprimary AND attnum = ANY(indkey)) \
                 THEN 'key' ELSE '' END, \
               CASE WHEN atttypid = 'boolean'::regtype THEN 'boolean' \
                 ELSE (SELECT json_agg(enumlabel ORDER BY enumsortorder)::text \
                   FROM pg_enum WHERE enumtypid = atttypid) END \
             FROM pg_attribute \
             WHERE attrelid = to_regclass({}) AND attnum > 0 AND NOT attisdropped",
            dialect.quote_literal(&dialect.quote_table(table))
        ),
        SqlDialect::MySql => format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, IF(IS_NULLABLE = 'YES', 'nullable', ''), \
               IF(COLUMN_KEY = 'PRI', 'key', ''), COLUMN_TYPE \
             FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}",
            schema.map_or_else(
                || "DATABASE()".to_string(),
                |schema| dialect.quote_literal(schema)
            ),
            dialect.quote_literal(name)
        ),
        SqlDialect::Sqlite => {
            let schema_argument = schema.map_or_else(String::new, |schema| {
                format!(", {}", dialect.quote_literal(schema))
            });
            format!(
                "SELECT name, type, CASE WHEN \"notnull\" = 0 THEN 'nullable' ELSE '' END, \
                   CASE WHEN pk > 0 THEN 'key' ELSE '' END, NULL \
                 FROM pragma_table_info({}{schema_argument})",
                dialect.quote_literal(name)
            )
        }
    })
}

fn choices(dialect: SqlDialect, values: &str) -> Option<Vec<String>> {
    match dialect {
        SqlDialect::Postgres if values == "boolean" => {
            Some(POSTGRES_BOOLEANS.map(str::to_string).to_vec())
        }
        SqlDialect::Postgres => serde_json::from_str(values)
            .context("reading the values of an enum")
            .map_err(|error| log::warn!("{error:#}"))
            .ok(),
        SqlDialect::MySql => mysql_enum_values(values),
        SqlDialect::Sqlite => None,
    }
}

/// Reads the values of a `COLUMN_TYPE` such as `enum('a','it''s')`. `None` for other types.
fn mysql_enum_values(column_type: &str) -> Option<Vec<String>> {
    let mut characters = column_type
        .strip_prefix("enum(")?
        .strip_suffix(')')?
        .chars()
        .peekable();
    let mut values = Vec::new();
    loop {
        if characters.next() != Some('\'') {
            return None;
        }
        let mut value = String::new();
        loop {
            match characters.next()? {
                '\'' if characters.next_if_eq(&'\'').is_some() => value.push('\''),
                '\'' => break,
                '\\' => value.push(characters.next()?),
                character => value.push(character),
            }
        }
        values.push(value);
        match characters.next() {
            Some(',') => {}
            None => return Some(values),
            Some(_) => return None,
        }
    }
}

async fn catalog_columns(
    connection: &mut SqlConnection,
    dialect: SqlDialect,
    table: &[String],
) -> Result<Vec<CatalogColumn>> {
    connection
        .catalog(&catalog_statement(dialect, table)?)
        .await?
        .into_iter()
        .map(|row| {
            let mut cells = row.into_iter();
            let name = cells.next().flatten().context("unnamed column")?;
            let type_name = cells.next().flatten().unwrap_or_default();
            let is_nullable = cells.next().flatten().as_deref() == Some("nullable");
            let is_primary_key = cells.next().flatten().as_deref() == Some("key");
            let choices = cells
                .next()
                .flatten()
                .and_then(|values| choices(dialect, &values));
            Ok(CatalogColumn {
                name,
                details: ColumnDetails {
                    type_name,
                    is_nullable,
                    is_primary_key,
                    choices,
                },
            })
        })
        .collect()
}

impl SqlClient {
    pub async fn primary_key_columns(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
    ) -> Result<Vec<usize>> {
        let dialect = self.dialect();
        let source = SqlSource::parse(dialect, statement, columns)?;
        let mut checkout = self.checkout(session).await?;
        let catalog = catalog_columns(&mut checkout.connection, dialect, &source.table).await;
        let catalog = checkout.finish(catalog)?;
        let key = catalog
            .iter()
            .filter(|column| column.details.is_primary_key)
            .map(|column| {
                source.columns.iter().position(|selected| {
                    selected
                        .as_ref()
                        .is_some_and(|selected| dialect.names_match(&column.name, selected))
                })
            })
            .collect::<Option<Vec<_>>>();
        Ok(key.unwrap_or_default())
    }

    pub async fn column_details(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
    ) -> Result<Vec<Option<ColumnDetails>>> {
        let dialect = self.dialect();
        let source = SqlSource::parse(dialect, statement, columns)?;
        let mut checkout = self.checkout(session).await?;
        let catalog = catalog_columns(&mut checkout.connection, dialect, &source.table).await;
        let catalog = checkout.finish(catalog)?;
        Ok(source
            .columns
            .iter()
            .map(|selected| {
                let selected = selected.as_ref()?;
                catalog
                    .iter()
                    .find(|column| dialect.names_match(&column.name, selected))
                    .map(|column| column.details.clone())
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MAX_QUERY_ROWS, sql::tests::sqlite_client};

    fn table(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn test_parses_mysql_enums() {
        let values = |values: &[&str]| Some(table(values));
        assert_eq!(mysql_enum_values("enum('a')"), values(&["a"]));
        assert_eq!(
            mysql_enum_values(r"enum('a','it''s','b,c)','','d\\e')"),
            values(&["a", "it's", "b,c)", "", r"d\e"])
        );
        for other in [
            "set('a','b')",
            "varchar(10)",
            "tinyint(1)",
            "enum()",
            "enum('a'",
            "enum('a' 'b')",
            "enum('a',)",
        ] {
            assert_eq!(mysql_enum_values(other), None, "{other}");
        }
    }

    #[test]
    fn test_catalog_statements_quote_names() {
        let statement =
            catalog_statement(SqlDialect::Postgres, &table(&["app", "O'Brien\""])).unwrap();
        assert!(
            statement.contains(r#"to_regclass('"app"."O''Brien"""')"#),
            "{statement}"
        );
        assert!(statement.contains("ORDER BY enumsortorder"));

        let statement = catalog_statement(SqlDialect::MySql, &table(&["o'brien"])).unwrap();
        assert!(
            statement.ends_with("WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'o''brien'"),
            "{statement}"
        );
        let statement = catalog_statement(SqlDialect::MySql, &table(&["app", "users"])).unwrap();
        assert!(
            statement.ends_with("WHERE TABLE_SCHEMA = 'app' AND TABLE_NAME = 'users'"),
            "{statement}"
        );

        let statement =
            catalog_statement(SqlDialect::Sqlite, &table(&["main", "o'brien"])).unwrap();
        assert!(
            statement.ends_with("FROM pragma_table_info('o''brien', 'main')"),
            "{statement}"
        );
        assert!(catalog_statement(SqlDialect::Sqlite, &[]).is_err());
    }

    #[tokio::test]
    async fn test_sqlite_column_details() {
        let directory = tempfile::tempdir().unwrap();
        let client = sqlite_client(directory.path(), false).await.unwrap();
        let session = QuerySession::default();
        client
            .run(
                &session,
                "CREATE TABLE flags (id INTEGER PRIMARY KEY, done BOOLEAN NOT NULL, note TEXT)",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();

        let columns = table(&["ID", "done", "note", "shout"]);
        let details = client
            .column_details(
                &QuerySession::default(),
                "SELECT ID, done, note, upper(note) AS shout FROM flags",
                &columns,
            )
            .await
            .unwrap();
        let column = |type_name: &str, is_nullable, is_primary_key| {
            Some(ColumnDetails {
                type_name: type_name.to_string(),
                is_nullable,
                is_primary_key,
                choices: None,
            })
        };
        assert_eq!(
            details,
            [
                column("INTEGER", true, true),
                column("BOOLEAN", false, false),
                column("TEXT", true, false),
                None,
            ]
        );

        assert!(
            client
                .column_details(
                    &QuerySession::default(),
                    "SELECT * FROM flags, flags",
                    &columns,
                )
                .await
                .is_err()
        );
    }
}
