use anyhow::{Context as _, Result};

use crate::{
    QuerySession, SqlDialect,
    cell_edit::SqlSource,
    sql::{SqlClient, SqlConnection},
};

/// One column of a foreign key.
struct KeyPart {
    constraint: String,
    column: String,
    target_table: Vec<String>,
    target_column: String,
}

async fn foreign_key_parts(
    connection: &mut SqlConnection,
    dialect: SqlDialect,
    table: &[String],
) -> Result<Vec<KeyPart>> {
    let name = table.last().context("the query names no table")?;
    let schema = match table {
        [schema, _] => Some(schema),
        _ => None,
    };
    // Every query returns: constraint, column, target schema, target table, target column.
    let sql = match dialect {
        SqlDialect::Postgres => format!(
            "SELECT constraints.conname, local.attname, namespaces.nspname, targets.relname, \
               referenced.attname \
             FROM pg_constraint AS constraints \
             CROSS JOIN LATERAL unnest(constraints.conkey, constraints.confkey) \
               WITH ORDINALITY AS pairs(local_number, referenced_number, position) \
             JOIN pg_attribute AS local ON local.attrelid = constraints.conrelid \
               AND local.attnum = pairs.local_number \
             JOIN pg_attribute AS referenced ON referenced.attrelid = constraints.confrelid \
               AND referenced.attnum = pairs.referenced_number \
             JOIN pg_class AS targets ON targets.oid = constraints.confrelid \
             JOIN pg_namespace AS namespaces ON namespaces.oid = targets.relnamespace \
             WHERE constraints.contype = 'f' AND constraints.conrelid = to_regclass({}) \
               AND NOT EXISTS (SELECT 1 FROM pg_constraint AS parents \
                 WHERE parents.oid = constraints.conparentid \
                   AND parents.conrelid = constraints.conrelid) \
             ORDER BY constraints.conname, pairs.position",
            dialect.quote_literal(&dialect.quote_table(table))
        ),
        SqlDialect::MySql => format!(
            "SELECT CONSTRAINT_NAME, COLUMN_NAME, REFERENCED_TABLE_SCHEMA, REFERENCED_TABLE_NAME, \
               REFERENCED_COLUMN_NAME \
             FROM information_schema.KEY_COLUMN_USAGE \
             WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY CONSTRAINT_NAME, ORDINAL_POSITION",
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
            let target_schema =
                schema.map_or_else(|| "NULL".to_string(), |name| dialect.quote_literal(name));
            // `to` is null when the key refers to the target's primary key.
            format!(
                "SELECT keys.id, keys.\"from\", {target_schema}, keys.\"table\", \
                   coalesce(keys.\"to\", (SELECT name \
                     FROM pragma_table_info(keys.\"table\"{schema_argument}) \
                     WHERE pk = keys.seq + 1)) \
                 FROM pragma_foreign_key_list({}{schema_argument}) AS keys \
                 ORDER BY keys.id, keys.seq",
                dialect.quote_literal(name)
            )
        }
    };
    connection
        .catalog(&sql)
        .await?
        .into_iter()
        .map(|row| {
            let mut cells = row.into_iter();
            let constraint = cells.next().flatten().context("unnamed foreign key")?;
            let column = cells.next().flatten().context("unnamed column")?;
            let target_schema = cells.next().flatten();
            let target_name = cells.next().flatten().context("unnamed table")?;
            let target_column = cells.next().flatten().with_context(|| {
                format!("can't tell which column of {target_name} is referenced")
            })?;
            Ok(KeyPart {
                constraint,
                column,
                target_table: target_schema.into_iter().chain([target_name]).collect(),
                target_column,
            })
        })
        .collect()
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
}

async fn referenced_row_statement(
    connection: &mut SqlConnection,
    dialect: SqlDialect,
    source: &SqlSource,
    name: &str,
    row: &[Option<String>],
) -> Result<Option<String>> {
    let parts = foreign_key_parts(connection, dialect, &source.table).await?;
    let Some(constraint) = parts
        .iter()
        .find(|part| dialect.names_match(&part.column, name))
        .map(|part| &part.constraint)
    else {
        return Ok(None);
    };
    let stored_columns = connection.stored_columns(dialect, &source.table).await?;

    let mut conditions = Vec::new();
    let mut target_table = Vec::new();
    for part in parts.iter().filter(|part| &part.constraint == constraint) {
        let index = source
            .columns
            .iter()
            .position(|selected| {
                selected
                    .as_ref()
                    .is_some_and(|selected| dialect.names_match(selected, &part.column))
            })
            .with_context(|| {
                format!(
                    "add the column {} to the query to follow this foreign key",
                    part.column
                )
            })?;
        let Some(Some(value)) = row.get(index) else {
            return Ok(None);
        };
        let type_name = stored_columns
            .iter()
            .find(|stored| dialect.names_match(&stored.name, &part.column))
            .map_or("", |stored| stored.type_name.as_str());
        conditions.push(format!(
            "{} = {}",
            dialect.quote_identifier(&part.target_column),
            dialect.value_literal(value, type_name)
        ));
        target_table.clone_from(&part.target_table);
    }
    Ok(Some(format!(
        "SELECT * FROM {} WHERE {};",
        dialect.quote_table(&target_table),
        conditions.join(" AND ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MAX_QUERY_ROWS, sql::tests::sqlite_client};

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
}
