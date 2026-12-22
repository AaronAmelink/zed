use std::collections::HashSet;

use anyhow::{Context as _, Result, ensure};
use serde::{Serialize, Serializer, ser::SerializeMap as _};
use serde_json::value::RawValue;

use crate::{
    QuerySession, SqlDialect,
    cell_edit::SqlSource,
    sql::{ColumnFill, SqlClient, StoredColumn},
};

const ROWS_PER_INSERT: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Json,
    /// SQL `INSERT` statements.
    Inserts,
}

/// How the text of a column's cells is written as JSON.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum JsonColumn {
    Text,
    Number,
    Boolean,
    Json,
    /// MongoDB cells carry no type, so only documents and arrays are told apart from text.
    Embedded,
}

impl JsonColumn {
    fn for_type(dialect: SqlDialect, type_name: &str) -> Self {
        let type_name = type_name.to_ascii_lowercase();
        if type_name.ends_with("[]") {
            return JsonColumn::Text;
        }
        let base = type_name
            .split_once('(')
            .map_or(type_name.as_str(), |(base, _)| base)
            .trim();
        // SQLite accepts any type name, and goes by these fragments.
        let is_sqlite_number = dialect == SqlDialect::Sqlite
            && ["int", "real", "floa", "doub"]
                .iter()
                .any(|fragment| base.contains(fragment));
        match base {
            "boolean" | "bool" => JsonColumn::Boolean,
            "json" | "jsonb" => JsonColumn::Json,
            "smallint" | "integer" | "bigint" | "int" | "tinyint" | "mediumint" | "decimal"
            | "numeric" | "real" | "float" | "double" | "double precision" | "year" => {
                JsonColumn::Number
            }
            _ if is_sqlite_number => JsonColumn::Number,
            _ => JsonColumn::Text,
        }
    }

    fn value(self, text: &str) -> Result<Box<RawValue>> {
        let typed = match self {
            JsonColumn::Text => None,
            JsonColumn::Number => exact_number(text),
            JsonColumn::Boolean => match text {
                "t" | "true" | "1" => RawValue::from_string("true".into()).ok(),
                "f" | "false" | "0" => RawValue::from_string("false".into()).ok(),
                _ => None,
            },
            JsonColumn::Json => RawValue::from_string(text.to_string()).ok(),
            JsonColumn::Embedded => text
                .starts_with(['{', '['])
                .then(|| RawValue::from_string(text.to_string()).ok())
                .flatten(),
        };
        match typed {
            Some(value) => Ok(value),
            None => serde_json::value::to_raw_value(text).context("encoding a value as JSON"),
        }
    }
}

/// The number as JSON, unless a reader of the JSON could lose some of its digits.
fn exact_number(text: &str) -> Option<Box<RawValue>> {
    if !text.starts_with(|character: char| character == '-' || character.is_ascii_digit())
        || text.ends_with(char::is_whitespace)
    {
        return None;
    }
    let is_exact = if text.contains(['.', 'e', 'E']) {
        let number = text
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())?;
        significant_digits(text) == significant_digits(&format!("{number:e}"))
    } else {
        text.parse::<i64>().is_ok() || text.parse::<u64>().is_ok()
    };
    if !is_exact {
        return None;
    }
    RawValue::from_string(text.to_string()).ok()
}

/// The digits of a decimal number without surrounding zeros, and the power of ten they start at.
fn significant_digits(number: &str) -> Option<(String, i64)> {
    let number = number.trim_start_matches('-');
    let (mantissa, exponent) = match number.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
        None => (number, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let without_leading_zeros = digits.trim_start_matches('0');
    let leading_zeros = digits.len() - without_leading_zeros.len();
    let significant = without_leading_zeros.trim_end_matches('0');
    if significant.is_empty() {
        return Some((String::new(), 0));
    }
    let magnitude = exponent
        .checked_add(i64::try_from(whole.len()).ok()?)?
        .checked_sub(i64::try_from(leading_zeros).ok()?)?;
    Some((significant.to_string(), magnitude))
}

pub(crate) fn to_csv(columns: &[String], rows: &[Vec<Option<String>>]) -> Result<String> {
    if columns.is_empty() {
        return Ok(String::new());
    }
    let mut writer = csv::Writer::from_writer(Vec::new());
    writer.write_record(columns)?;
    for row in rows {
        writer.write_record(
            (0..columns.len()).map(|index| row.get(index).and_then(Option::as_deref).unwrap_or("")),
        )?;
    }
    let bytes = writer.into_inner().context("writing CSV")?;
    String::from_utf8(bytes).context("writing CSV")
}

/// An object whose fields keep the order of the result's columns.
struct JsonRow<'a>(Vec<(&'a str, Option<Box<RawValue>>)>);

impl Serialize for JsonRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, value) in &self.0 {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

/// Numbers repeated names, which would otherwise overwrite each other in a JSON object.
fn unique_names(columns: &[String]) -> Vec<String> {
    let mut taken = columns.iter().cloned().collect::<HashSet<_>>();
    let mut seen = HashSet::new();
    columns
        .iter()
        .map(|column| {
            if seen.insert(column) {
                return column.clone();
            }
            let mut number = 2;
            loop {
                let name = format!("{column}_{number}");
                if taken.insert(name.clone()) {
                    return name;
                }
                number += 1;
            }
        })
        .collect()
}

/// `kinds` is by column; columns beyond its end are written as text.
pub(crate) fn to_json(
    columns: &[String],
    kinds: &[JsonColumn],
    rows: &[Vec<Option<String>>],
) -> Result<String> {
    let names = unique_names(columns);
    let objects = rows
        .iter()
        .map(|row| {
            names
                .iter()
                .enumerate()
                .map(|(index, name)| {
                    let kind = kinds.get(index).copied().unwrap_or(JsonColumn::Text);
                    let value = row
                        .get(index)
                        .and_then(Option::as_deref)
                        .map(|text| kind.value(text))
                        .transpose()?;
                    Ok((name.as_str(), value))
                })
                .collect::<Result<Vec<_>>>()
                .map(JsonRow)
        })
        .collect::<Result<Vec<_>>>()?;
    serde_json::to_string_pretty(&objects).context("writing JSON")
}

fn find_column<'a>(
    dialect: SqlDialect,
    stored_columns: &'a [StoredColumn],
    name: &str,
) -> Option<&'a StoredColumn> {
    stored_columns
        .iter()
        .find(|column| dialect.names_match(&column.name, name))
}

fn insert_statements(
    dialect: SqlDialect,
    source: &SqlSource,
    stored_columns: &[StoredColumn],
    rows: &[Vec<Option<String>>],
) -> Result<String> {
    let mut included: Vec<(usize, &StoredColumn)> = Vec::new();
    for (index, name) in source.columns.iter().enumerate() {
        let Some(name) = name else { continue };
        let column = find_column(dialect, stored_columns, name)
            .with_context(|| format!("{} has no column {name}", source.table.join(".")))?;
        if column.fill != ColumnFill::Generated
            && included.iter().all(|(_, other)| other.name != column.name)
        {
            included.push((index, column));
        }
    }
    ensure!(
        !included.is_empty(),
        "the result has no columns that can be inserted"
    );

    let names = included
        .iter()
        .map(|(_, column)| dialect.quote_identifier(&column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let overriding = if included
        .iter()
        .any(|(_, column)| column.fill == ColumnFill::IdentityAlways)
    {
        " OVERRIDING SYSTEM VALUE"
    } else {
        ""
    };
    let header = format!(
        "INSERT INTO {} ({names}){overriding} VALUES",
        dialect.quote_table(&source.table)
    );

    let statements = rows.chunks(ROWS_PER_INSERT).map(|chunk| {
        let tuples = chunk
            .iter()
            .map(|row| {
                let values = included
                    .iter()
                    .map(
                        |(index, column)| match row.get(*index).and_then(Option::as_deref) {
                            Some(text) => dialect.value_literal(text, &column.type_name),
                            None => "NULL".to_string(),
                        },
                    )
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("  ({values})")
            })
            .collect::<Vec<_>>()
            .join(",\n");
        format!("{header}\n{tuples};\n")
    });
    Ok(statements.collect())
}

impl SqlClient {
    async fn source_columns(
        &self,
        session: &QuerySession,
        source: &SqlSource,
    ) -> Result<Vec<StoredColumn>> {
        let mut checkout = self.checkout(session).await?;
        let stored_columns = checkout
            .connection
            .stored_columns(self.dialect(), &source.table)
            .await;
        checkout.finish(stored_columns)
    }

    /// Column types are only known for results that come from a single table.
    pub async fn export_json(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
        rows: &[Vec<Option<String>>],
    ) -> Result<String> {
        let dialect = self.dialect();
        let kinds = match SqlSource::parse(dialect, statement, columns) {
            Ok(source) => {
                let stored_columns = self.source_columns(session, &source).await?;
                source
                    .columns
                    .iter()
                    .map(|name| {
                        name.as_ref()
                            .and_then(|name| find_column(dialect, &stored_columns, name))
                            .map_or(JsonColumn::Text, |column| {
                                JsonColumn::for_type(dialect, &column.type_name)
                            })
                    })
                    .collect()
            }
            Err(_) => Vec::new(),
        };
        to_json(columns, &kinds, rows)
    }

    pub async fn export_inserts(
        &self,
        session: &QuerySession,
        statement: &str,
        columns: &[String],
        rows: &[Vec<Option<String>>],
    ) -> Result<String> {
        let dialect = self.dialect();
        let source = SqlSource::parse(dialect, statement, columns)
            .context("only rows from a single table can be exported as inserts")?;
        let stored_columns = self.source_columns(session, &source).await?;
        insert_statements(dialect, &source, &stored_columns, rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MAX_QUERY_ROWS, sql::tests::sqlite_client};

    fn row(values: &[Option<&str>]) -> Vec<Option<String>> {
        values
            .iter()
            .map(|value| value.map(str::to_string))
            .collect()
    }

    fn columns(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn test_csv() {
        let rows = [
            row(&[Some("a,\"b\"\nc"), None]),
            row(&[Some(""), Some("2")]),
        ];
        assert_eq!(
            to_csv(&columns(&["x", "y"]), &rows).unwrap(),
            "x,y\n\"a,\"\"b\"\"\nc\",\n,2\n"
        );
    }

    #[test]
    fn test_json_keeps_every_digit() {
        for (text, is_number) in [
            ("1", true),
            ("-9223372036854775808", true),
            ("18446744073709551615", true),
            ("18446744073709551616", false),
            ("1.50", true),
            ("0.30000000000000004", true),
            ("1e-7", true),
            ("0.1234567890123456789", false),
            ("12345678901234567890.5", false),
            ("007", false),
            ("NaN", false),
            ("1 ", false),
        ] {
            assert_eq!(exact_number(text).is_some(), is_number, "{text}");
        }
    }

    #[test]
    fn test_json_types_and_repeated_names() {
        let json = to_json(
            &columns(&["a", "a", "a_2", "flag", "doc"]),
            &[
                JsonColumn::Number,
                JsonColumn::Text,
                JsonColumn::Number,
                JsonColumn::Boolean,
                JsonColumn::Json,
            ],
            &[row(&[
                Some("1"),
                Some("1"),
                None,
                Some("t"),
                Some(r#"{"big": 123456789012345678901234567890}"#),
            ])],
        )
        .unwrap();
        assert_eq!(
            json,
            "[\n  {\n    \"a\": 1,\n    \"a_3\": \"1\",\n    \"a_2\": null,\n    \"flag\": true,\n    \"doc\": {\"big\": 123456789012345678901234567890}\n  }\n]"
        );

        let json = to_json(
            &columns(&["nested", "text"]),
            &[JsonColumn::Embedded, JsonColumn::Embedded],
            &[row(&[Some(r#"[1,{"a":2}]"#), Some("{not json")])],
        )
        .unwrap();
        assert_eq!(
            json,
            "[\n  {\n    \"nested\": [1,{\"a\":2}],\n    \"text\": \"{not json\"\n  }\n]"
        );
    }

    #[test]
    fn test_column_types() {
        use SqlDialect::{MySql, Postgres, Sqlite};
        for (dialect, type_name, kind) in [
            (Postgres, "double precision", JsonColumn::Number),
            (Postgres, "integer[]", JsonColumn::Text),
            (Postgres, "interval", JsonColumn::Text),
            (Postgres, "jsonb", JsonColumn::Json),
            (MySql, "tinyint", JsonColumn::Number),
            (Sqlite, "UNSIGNED BIG INT", JsonColumn::Number),
            (Sqlite, "DECIMAL(10,2)", JsonColumn::Number),
            (Sqlite, "BOOLEAN", JsonColumn::Boolean),
            (Sqlite, "VARCHAR(20)", JsonColumn::Text),
        ] {
            assert_eq!(
                JsonColumn::for_type(dialect, type_name),
                kind,
                "{type_name}"
            );
        }
    }

    #[test]
    fn test_insert_statements_for_server_dialects() {
        let source = SqlSource {
            table: columns(&["shop", "Orders"]),
            columns: vec![
                Some("id".into()),
                Some("body".into()),
                Some("double".into()),
            ],
        };
        let column = |name: &str, type_name: &str, fill| StoredColumn {
            name: name.into(),
            type_name: type_name.into(),
            is_key: false,
            fill,
        };
        let stored_columns = [
            column("id", "int", ColumnFill::IdentityAlways),
            column("body", "blob", ColumnFill::Ordinary),
            column("double", "int", ColumnFill::Generated),
        ];
        let rows = [row(&[Some("1"), Some("0xff"), Some("2")])];
        assert_eq!(
            insert_statements(SqlDialect::Postgres, &source, &stored_columns, &rows).unwrap(),
            "INSERT INTO \"shop\".\"Orders\" (\"id\", \"body\") OVERRIDING SYSTEM VALUE VALUES\n  ('1', '0xff');\n"
        );
        let stored_columns = [
            column("id", "int", ColumnFill::AutoIncrement),
            column("body", "blob", ColumnFill::Ordinary),
            column("double", "int", ColumnFill::Generated),
        ];
        assert_eq!(
            insert_statements(SqlDialect::MySql, &source, &stored_columns, &rows).unwrap(),
            "INSERT INTO `shop`.`Orders` (`id`, `body`) VALUES\n  (1, x'ff');\n"
        );
    }

    #[tokio::test]
    async fn test_sqlite_export_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let client = sqlite_client(directory.path(), false).await.unwrap();
        let session = QuerySession::default();
        client
            .run(
                &session,
                "CREATE TABLE source (id INTEGER, note TEXT, image BLOB, ok BOOLEAN, \
                   twice INTEGER GENERATED ALWAYS AS (id * 2)); \
                 WITH RECURSIVE numbers(n) AS \
                   (SELECT 1 UNION ALL SELECT n + 1 FROM numbers WHERE n < 150) \
                 INSERT INTO source (id, note, image, ok) \
                   SELECT n, 'it''s; ' || n, x'ff00', n = 1 FROM numbers;",
                MAX_QUERY_ROWS,
            )
            .await
            .unwrap();
        let select = "SELECT * FROM source";
        let output = client.run(&session, select, MAX_QUERY_ROWS).await.unwrap();

        let json = client
            .export_json(&session, select, &output.columns, &output.rows[..1])
            .await
            .unwrap();
        assert!(json.contains("\"id\": 1,"), "{json}");
        assert!(json.contains("\"ok\": true"), "{json}");
        assert!(json.contains("\"twice\": 2"), "{json}");

        let inserts = client
            .export_inserts(&session, select, &output.columns, &output.rows)
            .await
            .unwrap();
        assert_eq!(inserts.matches("INSERT INTO").count(), 2);
        client
            .run(&session, "DELETE FROM source", MAX_QUERY_ROWS)
            .await
            .unwrap();
        client
            .run(&session, &inserts, MAX_QUERY_ROWS)
            .await
            .unwrap();
        let restored = client.run(&session, select, MAX_QUERY_ROWS).await.unwrap();
        assert_eq!(restored.rows, output.rows);
    }
}
