use anyhow::{Context as _, Result, ensure};

use crate::{
    MAX_QUERY_ROWS, QuerySession, SqlDialect,
    cell_edit::SqlSource,
    sql::{SqlClient, SqlConnection, StoredColumn},
};

/// One column of a foreign key.
struct KeyPart {
    constraint: String,
    /// The table at the other end of the key from the one that was asked about.
    table: Vec<String>,
    column: String,
    referenced_column: String,
    on_update: String,
    on_delete: String,
}

#[derive(Debug, PartialEq)]
pub(crate) struct ForeignKey {
    constraint: String,
    /// The referenced table, or for a key that points here, the referencing one.
    pub table: Vec<String>,
    /// The columns of the referencing table.
    pub columns: Vec<String>,
    pub referenced_columns: Vec<String>,
    pub on_update: String,
    pub on_delete: String,
}

/// Which end of a foreign key the asked table is.
#[derive(Clone, Copy)]
pub(crate) enum KeyDirection {
    /// Keys of the table.
    Outgoing,
    /// Keys of any table that point at it.
    Incoming,
}

const POSTGRES_ACTION: &str = "CASE {} WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' \
    WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' ELSE 'SET DEFAULT' END";

/// Every statement returns: constraint, other schema, other table, referencing column,
/// referenced column, on update, on delete.
fn key_statement(dialect: SqlDialect, direction: KeyDirection, table: &[String]) -> Result<String> {
    let name = table.last().context("the query names no table")?;
    let schema = match table {
        [schema, _] => Some(schema),
        _ => None,
    };
    Ok(match dialect {
        SqlDialect::Postgres => {
            let (other_table, filter) = match direction {
                KeyDirection::Outgoing => (
                    "constraints.confrelid",
                    "constraints.conrelid = to_regclass({}) \
                     AND NOT EXISTS (SELECT 1 FROM pg_constraint AS parents \
                       WHERE parents.oid = constraints.conparentid \
                         AND parents.conrelid = constraints.conrelid)",
                ),
                KeyDirection::Incoming => (
                    "constraints.conrelid",
                    "constraints.confrelid = to_regclass({}) \
                     AND NOT EXISTS (SELECT 1 FROM pg_constraint AS parents \
                       WHERE parents.oid = constraints.conparentid \
                         AND parents.confrelid = constraints.confrelid)",
                ),
            };
            format!(
                "SELECT constraints.conname, namespaces.nspname, others.relname, local.attname, \
                   referenced.attname, {}, {} \
                 FROM pg_constraint AS constraints \
                 CROSS JOIN LATERAL unnest(constraints.conkey, constraints.confkey) \
                   WITH ORDINALITY AS pairs(local_number, referenced_number, position) \
                 JOIN pg_attribute AS local ON local.attrelid = constraints.conrelid \
                   AND local.attnum = pairs.local_number \
                 JOIN pg_attribute AS referenced ON referenced.attrelid = constraints.confrelid \
                   AND referenced.attnum = pairs.referenced_number \
                 JOIN pg_class AS others ON others.oid = {other_table} \
                 JOIN pg_namespace AS namespaces ON namespaces.oid = others.relnamespace \
                 WHERE constraints.contype = 'f' AND {} \
                 ORDER BY namespaces.nspname, others.relname, constraints.conname, pairs.position",
                POSTGRES_ACTION.replace("{}", "constraints.confupdtype"),
                POSTGRES_ACTION.replace("{}", "constraints.confdeltype"),
                filter.replace("{}", &dialect.quote_literal(&dialect.quote_table(table)))
            )
        }
        SqlDialect::MySql => {
            let schema = schema.map_or_else(
                || "DATABASE()".to_string(),
                |schema| dialect.quote_literal(schema),
            );
            let name = dialect.quote_literal(name);
            let (other, filter) = match direction {
                KeyDirection::Outgoing => (
                    "keys_used.REFERENCED_TABLE_SCHEMA, keys_used.REFERENCED_TABLE_NAME",
                    format!(
                        "keys_used.TABLE_SCHEMA = {schema} AND keys_used.TABLE_NAME = {name} \
                         AND keys_used.REFERENCED_TABLE_NAME IS NOT NULL"
                    ),
                ),
                KeyDirection::Incoming => (
                    "keys_used.TABLE_SCHEMA, keys_used.TABLE_NAME",
                    format!(
                        "keys_used.REFERENCED_TABLE_SCHEMA = {schema} \
                         AND keys_used.REFERENCED_TABLE_NAME = {name}"
                    ),
                ),
            };
            format!(
                "SELECT keys_used.CONSTRAINT_NAME, {other}, keys_used.COLUMN_NAME, \
                   keys_used.REFERENCED_COLUMN_NAME, rules.UPDATE_RULE, rules.DELETE_RULE \
                 FROM information_schema.KEY_COLUMN_USAGE AS keys_used \
                 JOIN information_schema.REFERENTIAL_CONSTRAINTS AS rules \
                   ON rules.CONSTRAINT_SCHEMA = keys_used.CONSTRAINT_SCHEMA \
                   AND rules.CONSTRAINT_NAME = keys_used.CONSTRAINT_NAME \
                   AND rules.TABLE_NAME = keys_used.TABLE_NAME \
                 WHERE {filter} \
                 ORDER BY keys_used.TABLE_SCHEMA, keys_used.TABLE_NAME, \
                   keys_used.CONSTRAINT_NAME, keys_used.ORDINAL_POSITION"
            )
        }
        SqlDialect::Sqlite => {
            let schema_argument = schema.map_or_else(String::new, |schema| {
                format!(", {}", dialect.quote_literal(schema))
            });
            let other_schema =
                schema.map_or_else(|| "NULL".to_string(), |name| dialect.quote_literal(name));
            // `to` is null when the key refers to the target's primary key.
            let referenced = format!(
                "coalesce(keys.\"to\", (SELECT name \
                 FROM pragma_table_info(keys.\"table\"{schema_argument}) \
                 WHERE pk = keys.seq + 1))"
            );
            match direction {
                KeyDirection::Outgoing => format!(
                    "SELECT keys.id, {other_schema}, keys.\"table\", keys.\"from\", {referenced}, \
                       keys.on_update, keys.on_delete \
                     FROM pragma_foreign_key_list({}{schema_argument}) AS keys \
                     ORDER BY keys.id, keys.seq",
                    dialect.quote_literal(name)
                ),
                KeyDirection::Incoming => {
                    let catalog = schema.map_or_else(
                        || "sqlite_master".to_string(),
                        |schema| format!("{}.sqlite_master", dialect.quote_identifier(schema)),
                    );
                    format!(
                        "SELECT tables.name || '.' || keys.id, {other_schema}, tables.name, \
                           keys.\"from\", {referenced}, keys.on_update, keys.on_delete \
                         FROM {catalog} AS tables \
                         JOIN pragma_foreign_key_list(tables.name{schema_argument}) AS keys \
                         WHERE tables.type = 'table' AND keys.\"table\" = {} COLLATE NOCASE \
                         ORDER BY tables.name, keys.id, keys.seq",
                        dialect.quote_literal(name)
                    )
                }
            }
        }
    })
}

pub(crate) async fn foreign_keys(
    connection: &mut SqlConnection,
    dialect: SqlDialect,
    direction: KeyDirection,
    table: &[String],
) -> Result<Vec<ForeignKey>> {
    let parts = connection
        .catalog(&key_statement(dialect, direction, table)?)
        .await?
        .into_iter()
        .map(|row| {
            let mut cells = row.into_iter();
            let constraint = cells.next().flatten().context("unnamed foreign key")?;
            let schema = cells.next().flatten();
            let name = cells.next().flatten().context("unnamed table")?;
            let column = cells.next().flatten().context("unnamed column")?;
            let referenced_column = cells.next().flatten().with_context(|| {
                format!("can't tell which column a foreign key of {name} references")
            })?;
            Ok(KeyPart {
                constraint,
                table: schema.into_iter().chain([name]).collect(),
                column,
                referenced_column,
                on_update: cells.next().flatten().unwrap_or_default(),
                on_delete: cells.next().flatten().unwrap_or_default(),
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let mut keys: Vec<ForeignKey> = Vec::new();
    for part in parts {
        match keys.last_mut() {
            Some(key) if key.constraint == part.constraint && key.table == part.table => {
                key.columns.push(part.column);
                key.referenced_columns.push(part.referenced_column);
            }
            _ => keys.push(ForeignKey {
                constraint: part.constraint,
                table: part.table,
                columns: vec![part.column],
                referenced_columns: vec![part.referenced_column],
                on_update: part.on_update,
                on_delete: part.on_delete,
            }),
        }
    }
    Ok(keys)
}

/// The rows of one table that point at a row through one foreign key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    /// The referencing table, with its schema if it has one.
    pub table: String,
    pub columns: Vec<String>,
    /// Selects the referencing rows.
    pub statement: String,
    count_statement: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct References {
    /// The table that is referenced.
    pub table: String,
    pub references: Vec<Reference>,
}

impl SqlClient {
    pub async fn referenced_row(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
        row: &[Option<String>],
        column: usize,
    ) -> Result<Option<String>> {
        let dialect = self.dialect();
        let source = SqlSource::parse(dialect, statement, columns)?;
        let Some(Some(name)) = source.columns.get(column) else {
            return Ok(None);
        };
        let mut checkout = self.checkout(session).await?;
        let target =
            referenced_row_statement(&mut checkout.connection, dialect, &source, name, row).await;
        checkout.finish(target)
    }

    pub async fn referencing_rows(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
        row: &[Option<String>],
    ) -> Result<References> {
        let dialect = self.dialect();
        let source = SqlSource::parse(dialect, statement, columns)?;
        let mut checkout = self.checkout(session).await?;
        let references = references(&mut checkout.connection, dialect, &source, row).await;
        checkout.finish(references)
    }

    pub async fn count_references(&self, reference: &Reference) -> Result<usize> {
        let output = self.catalog_rows(&reference.count_statement).await?;
        output
            .rows
            .first()
            .and_then(|row| row.first()?.as_deref())
            .context("the server returned no count")?
            .parse()
            .context("reading the number of rows")
    }
}

/// Where a column of the table is among the columns of the result.
fn selected_index(dialect: SqlDialect, source: &SqlSource, column: &str) -> Option<usize> {
    source.columns.iter().position(|selected| {
        selected
            .as_ref()
            .is_some_and(|selected| dialect.names_match(selected, column))
    })
}

/// `column = value`, comparing as the type of `value_column` of the source table.
fn equals(
    dialect: SqlDialect,
    stored_columns: &[StoredColumn],
    column: &str,
    value_column: &str,
    value: &str,
) -> String {
    let type_name = stored_columns
        .iter()
        .find(|stored| dialect.names_match(&stored.name, value_column))
        .map_or("", |stored| stored.type_name.as_str());
    format!(
        "{} = {}",
        dialect.quote_identifier(column),
        dialect.value_literal(value, type_name)
    )
}

async fn referenced_row_statement(
    connection: &mut SqlConnection,
    dialect: SqlDialect,
    source: &SqlSource,
    name: &str,
    row: &[Option<String>],
) -> Result<Option<String>> {
    let keys = foreign_keys(connection, dialect, KeyDirection::Outgoing, &source.table).await?;
    let Some(key) = keys.into_iter().find(|key| {
        key.columns
            .iter()
            .any(|column| dialect.names_match(column, name))
    }) else {
        return Ok(None);
    };
    let stored_columns = connection.stored_columns(dialect, &source.table).await?;

    let mut conditions = Vec::new();
    for (column, referenced_column) in key.columns.iter().zip(&key.referenced_columns) {
        let index = selected_index(dialect, source, column).with_context(|| {
            format!("add the column {column} to the query to follow this foreign key")
        })?;
        let Some(Some(value)) = row.get(index) else {
            return Ok(None);
        };
        conditions.push(equals(
            dialect,
            &stored_columns,
            referenced_column,
            column,
            value,
        ));
    }
    Ok(Some(format!(
        "SELECT * FROM {} WHERE {};",
        dialect.quote_table(&key.table),
        conditions.join(" AND ")
    )))
}

async fn references(
    connection: &mut SqlConnection,
    dialect: SqlDialect,
    source: &SqlSource,
    row: &[Option<String>],
) -> Result<References> {
    let keys = foreign_keys(connection, dialect, KeyDirection::Incoming, &source.table).await?;
    let table = source.table.join(".");
    if keys.is_empty() {
        return Ok(References {
            table,
            references: Vec::new(),
        });
    }
    let stored_columns = connection.stored_columns(dialect, &source.table).await?;

    let mut references = Vec::new();
    for key in keys {
        let mut conditions = Vec::new();
        for (column, referenced_column) in key.columns.iter().zip(&key.referenced_columns) {
            let index = selected_index(dialect, source, referenced_column).with_context(|| {
                format!(
                    "add the column {referenced_column} to the query to find the rows \
                         that reference this one"
                )
            })?;
            if let Some(Some(value)) = row.get(index) {
                conditions.push(equals(
                    dialect,
                    &stored_columns,
                    column,
                    referenced_column,
                    value,
                ));
            }
        }
        // Nothing can reference a key that has a null in it.
        if conditions.len() != key.columns.len() {
            continue;
        }
        let quoted_table = dialect.quote_table(&key.table);
        let condition = conditions.join(" AND ");
        references.push(Reference {
            table: key.table.join("."),
            columns: key.columns,
            statement: format!("SELECT * FROM {quoted_table} WHERE {condition};"),
            count_statement: format!(
                "SELECT COUNT(*) FROM (SELECT 1 FROM {quoted_table} WHERE {condition} \
                 LIMIT {}) AS zed_limited;",
                MAX_QUERY_ROWS + 1
            ),
        });
    }
    ensure!(!references.is_empty(), "No rows can reference an empty key");
    Ok(References { table, references })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::tests::sqlite_client;

    #[tokio::test]
    async fn test_referenced_row() {
        let directory = tempfile::tempdir().unwrap();
        let client = sqlite_client(directory.path(), false).await.unwrap();
        let session = QuerySession::default();
        client
            .run(
                &session,
                "CREATE TABLE \"Teams\" (region TEXT, number INTEGER, PRIMARY KEY (region, number)); \
                 CREATE TABLE people (id INTEGER PRIMARY KEY, manager INTEGER REFERENCES people, \
                   region TEXT, team INTEGER, \
                   FOREIGN KEY (region, team) REFERENCES \"Teams\" (region, number));",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();
        let columns = ["id", "manager", "region", "team"].map(str::to_string);
        let row =
            [Some("2"), Some("1"), Some("eu"), Some("7")].map(|value| value.map(String::from));
        let follow = async |column: usize| {
            client
                .referenced_row(&session, "SELECT * FROM people", &columns, &row, column)
                .await
                .unwrap()
        };

        assert_eq!(
            follow(1).await.as_deref(),
            Some("SELECT * FROM \"people\" WHERE \"id\" = '1';")
        );
        assert_eq!(
            follow(3).await.as_deref(),
            Some("SELECT * FROM \"Teams\" WHERE \"region\" = 'eu' AND \"number\" = '7';")
        );
        assert_eq!(follow(0).await, None);

        let empty = [None, None, None, Some("7".to_string())];
        for column in [1, 3] {
            let target = client
                .referenced_row(&session, "SELECT * FROM people", &columns, &empty, column)
                .await
                .unwrap();
            assert_eq!(target, None);
        }

        let error = client
            .referenced_row(
                &session,
                "SELECT team FROM people",
                &columns[3..],
                &row[3..],
                0,
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("add the column region"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn test_referencing_rows() {
        let directory = tempfile::tempdir().unwrap();
        let client = sqlite_client(directory.path(), false).await.unwrap();
        let session = QuerySession::default();
        client
            .run(
                &session,
                "CREATE TABLE teams (region TEXT, number INTEGER, name TEXT, \
                   PRIMARY KEY (region, number)); \
                 CREATE TABLE people (id INTEGER PRIMARY KEY, manager INTEGER REFERENCES people, \
                   region TEXT, team INTEGER, \
                   FOREIGN KEY (region, team) REFERENCES Teams ON DELETE CASCADE); \
                 CREATE TABLE lonely (id INTEGER); \
                 INSERT INTO teams VALUES ('it''s \\', 7, 'x'); \
                 INSERT INTO people VALUES (1, NULL, 'it''s \\', 7), (2, 1, NULL, NULL), \
                   (3, 1, NULL, NULL);",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        let find = async |statement: &str, columns: &[&str], row: &[Option<&str>]| {
            let row = row
                .iter()
                .map(|value| value.map(str::to_string))
                .collect::<Vec<_>>();
            client
                .referencing_rows(&session, statement, &names(columns), &row)
                .await
        };

        let found = find(
            "SELECT * FROM teams",
            &["region", "number", "name"],
            &[Some(r"it's \"), Some("7"), None],
        )
        .await
        .unwrap();
        let [reference] = found.references.as_slice() else {
            panic!("{found:?}");
        };
        assert_eq!(reference.table, "people");
        assert_eq!(reference.columns, ["region", "team"]);
        assert_eq!(
            reference.statement,
            r#"SELECT * FROM "people" WHERE "region" = 'it''s \' AND "team" = '7';"#
        );
        assert_eq!(client.count_references(reference).await.unwrap(), 1);

        let found = find("SELECT * FROM people", &["id"], &[Some("1")])
            .await
            .unwrap();
        assert_eq!(found.references[0].columns, ["manager"]);
        assert_eq!(
            client.count_references(&found.references[0]).await.unwrap(),
            2
        );

        let found = find("SELECT * FROM lonely", &["id"], &[Some("1")])
            .await
            .unwrap();
        assert_eq!(found.table, "lonely");
        assert!(found.references.is_empty());

        let error = find("SELECT name FROM teams", &["name"], &[Some("x")])
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("add the column region"),
            "{error}"
        );
        let error = find("SELECT * FROM people", &["id"], &[None])
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "No rows can reference an empty key");

        let injection = find("SELECT * FROM people", &["id"], &[Some("1' OR '1'='1")])
            .await
            .unwrap();
        assert_eq!(
            client
                .count_references(&injection.references[0])
                .await
                .unwrap(),
            0
        );
    }

    #[test]
    fn test_key_statements_quote_names() {
        let table = ["app".to_string(), r"o'br\ien".to_string()];
        let statement = key_statement(SqlDialect::MySql, KeyDirection::Incoming, &table).unwrap();
        assert!(
            statement.contains(r"keys_used.REFERENCED_TABLE_NAME = 'o''br\\ien'"),
            "{statement}"
        );
        let statement =
            key_statement(SqlDialect::Postgres, KeyDirection::Incoming, &table).unwrap();
        assert!(
            statement.contains(r#"constraints.confrelid = to_regclass(E'"app"."o''br\\ien"')"#),
            "{statement}"
        );
        assert!(statement.contains("JOIN pg_class AS others ON others.oid = constraints.conrelid"));
        let statement = key_statement(SqlDialect::Sqlite, KeyDirection::Incoming, &table).unwrap();
        assert!(
            statement.contains(r#"FROM "app".sqlite_master AS tables"#),
            "{statement}"
        );
    }
}
