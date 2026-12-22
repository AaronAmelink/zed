use std::ops::ControlFlow;

use sqlparser::{
    ast::{Expr, FromTable, SetExpr, Statement, TableFactor, Visit as _, Visitor},
    parser::Parser,
    tokenizer::{Token, Tokenizer},
};

use crate::{DatabaseKind, SqlDialect, mongo, statements};

/// Functions that change something even when a `SELECT` calls them.
const WRITING_FUNCTIONS: &[&str] = &[
    "dblink_exec",
    "lo_create",
    "lo_import",
    "lo_unlink",
    "nextval",
    "pg_cancel_backend",
    "pg_terminate_backend",
    "set_config",
    "setval",
];

/// A short description of the first things in `statement` that could destroy a lot of data.
pub fn risky_operation(kind: DatabaseKind, statement: &str) -> Option<String> {
    let mut risks = match SqlDialect::for_kind(kind) {
        Some(dialect) => sql_risks(dialect, statement),
        None if kind == DatabaseKind::Mongo => mongo::risks(statement),
        None => Vec::new(),
    };
    risks.dedup();
    (!risks.is_empty()).then(|| risks.join("; "))
}

/// Whether `statement` may change something.
pub fn is_write(kind: DatabaseKind, statement: &str) -> bool {
    match SqlDialect::for_kind(kind) {
        Some(dialect) => {
            let split = statements::sql_statements(statement, dialect.parser_dialect());
            split.error.is_some()
                || split.ranges.into_iter().any(|range| {
                    !statement
                        .get(range)
                        .is_some_and(|text| certainly_reads(dialect, text))
                })
        }
        None if kind == DatabaseKind::Mongo => mongo::is_write(statement),
        None => true,
    }
}

/// Whether running `statement` again only reads, as loading more of its rows does.
pub fn can_rerun(kind: DatabaseKind, statement: &str) -> bool {
    match SqlDialect::for_kind(kind) {
        Some(dialect) => is_single_read(dialect, statement),
        None if kind == DatabaseKind::Mongo => mongo::can_rerun(statement),
        None => false,
    }
}

pub(crate) fn is_single_read(dialect: SqlDialect, sql: &str) -> bool {
    let split = statements::sql_statements(sql, dialect.parser_dialect());
    split.error.is_none()
        && matches!(split.ranges.as_slice(), [range]
            if sql.get(range.clone()).is_some_and(|text| certainly_reads(dialect, text)))
}

/// The unquoted words of `text` in upper case, or `None` if it can't be tokenized.
fn keywords(dialect: SqlDialect, text: &str) -> Option<Vec<String>> {
    let tokens = Tokenizer::new(dialect.parser_dialect(), text)
        .tokenize()
        .ok()?;
    Some(
        tokens
            .into_iter()
            .filter_map(|token| match token {
                Token::Word(word) if word.quote_style.is_none() => {
                    Some(word.value.to_ascii_uppercase())
                }
                _ => None,
            })
            .collect(),
    )
}

fn certainly_reads(dialect: SqlDialect, text: &str) -> bool {
    let is_show = keywords(dialect, text)
        .is_some_and(|words| words.first().is_some_and(|word| word == "SHOW"));
    if is_show {
        return true;
    }
    match Parser::parse_sql(dialect.parser_dialect(), text).as_deref() {
        Ok([statement @ Statement::Query(_)]) => statement.visit(&mut WriteFinder).is_continue(),
        _ => false,
    }
}

/// Stops at the first part of a query that does more than read.
struct WriteFinder;

impl Visitor for WriteFinder {
    type Break = ();

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<()> {
        match statement {
            Statement::Query(_) => ControlFlow::Continue(()),
            _ => ControlFlow::Break(()),
        }
    }

    fn pre_visit_query(&mut self, query: &sqlparser::ast::Query) -> ControlFlow<()> {
        if query.locks.is_empty() && !selects_into(&query.body) {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    }

    fn pre_visit_expr(&mut self, expression: &Expr) -> ControlFlow<()> {
        let writes = match expression {
            Expr::Function(function) => function
                .name
                .0
                .last()
                .and_then(|part| part.as_ident())
                .is_some_and(|name| {
                    WRITING_FUNCTIONS
                        .iter()
                        .any(|writing| name.value.eq_ignore_ascii_case(writing))
                }),
            _ => false,
        };
        if writes {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

fn selects_into(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => select.into.is_some(),
        SetExpr::SetOperation { left, right, .. } => selects_into(left) || selects_into(right),
        _ => false,
    }
}

fn sql_risks(dialect: SqlDialect, text: &str) -> Vec<String> {
    let split = statements::sql_statements(text, dialect.parser_dialect());
    let read_end = split.ranges.last().map_or(0, |range| range.end);
    let mut risks = Vec::new();
    for statement in split.ranges.into_iter().filter_map(|range| text.get(range)) {
        match Parser::parse_sql(dialect.parser_dialect(), statement) {
            Ok(parsed) => {
                let mut finder = RiskFinder { risks: Vec::new() };
                for parsed_statement in &parsed {
                    // `RiskFinder` never breaks.
                    let ControlFlow::Continue(()) = parsed_statement.visit(&mut finder);
                }
                risks.append(&mut finder.risks);
            }
            Err(_) => {
                let words = keywords(dialect, statement).unwrap_or_default();
                risks.extend(keyword_risks(&words));
            }
        }
    }
    if split.error.is_some() {
        let words = text
            .get(read_end..)
            .unwrap_or(text)
            .split(|character: char| !character.is_ascii_alphabetic())
            .map(str::to_ascii_uppercase)
            .collect::<Vec<_>>();
        risks.extend(keyword_risks(&words));
    }
    risks
}

/// For text that can't be parsed, where a needless warning is better than none.
fn keyword_risks(words: &[String]) -> Vec<String> {
    let has = |keyword: &str| words.iter().any(|word| word == keyword);
    let mut risks = Vec::new();
    for keyword in ["DELETE", "UPDATE"] {
        if has(keyword) && !has("WHERE") {
            risks.push(format!("{keyword} without WHERE"));
        }
    }
    for keyword in ["TRUNCATE", "DROP"] {
        if has(keyword) {
            risks.push(keyword.to_string());
        }
    }
    risks
}

struct RiskFinder {
    risks: Vec<String>,
}

impl Visitor for RiskFinder {
    type Break = std::convert::Infallible;

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<Self::Break> {
        match statement {
            Statement::Delete(delete) if delete.selection.is_none() => {
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) =
                    &delete.from;
                let table = match (delete.tables.first(), from.first()) {
                    (Some(table), _) => table.to_string(),
                    (None, Some(from)) => table_name(&from.relation),
                    (None, None) => "a table".to_string(),
                };
                self.risks.push(format!("DELETE without WHERE on {table}"));
            }
            Statement::Update(update) if update.selection.is_none() => {
                let table = table_name(&update.table.relation);
                self.risks.push(format!("UPDATE without WHERE on {table}"));
            }
            Statement::Truncate(truncate) => {
                let tables = truncate
                    .table_names
                    .iter()
                    .map(|target| target.name.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                self.risks.push(format!("TRUNCATE {tables}"));
            }
            Statement::AlterTable(alter) => {
                for operation in &alter.operations {
                    let operation = operation.to_string();
                    if operation.starts_with("DROP ") {
                        self.risks
                            .push(format!("ALTER TABLE {} {operation}", alter.name));
                    }
                }
            }
            _ => {
                let text = statement.to_string();
                if text.starts_with("DROP ") {
                    self.risks.push(text);
                }
            }
        }
        ControlFlow::Continue(())
    }
}

fn table_name(table: &TableFactor) -> String {
    match table {
        TableFactor::Table { name, .. } => name.to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DatabaseKind::{Mongo, MySql, Postgres, Sqlite};

    #[test]
    fn test_risky_sql() {
        for (kind, statement, expected) in [
            (
                Postgres,
                "DELETE FROM users",
                "DELETE without WHERE on users",
            ),
            (
                Postgres,
                "SELECT 1; UPDATE app.users SET a = 1",
                "UPDATE without WHERE on app.users",
            ),
            (
                Postgres,
                "WITH gone AS (DELETE FROM users RETURNING *) SELECT * FROM gone",
                "DELETE without WHERE on users",
            ),
            (Postgres, "TRUNCATE a, b", "TRUNCATE a, b"),
            (Sqlite, "DROP TABLE users", "DROP TABLE users"),
            (
                Postgres,
                "ALTER TABLE users DROP COLUMN a",
                "ALTER TABLE users DROP COLUMN a",
            ),
            (
                MySql,
                "DELETE FROM users ?? garbage",
                "DELETE without WHERE",
            ),
            (Postgres, "DROP TABLE a; SELECT 'open", "DROP TABLE a"),
            (Postgres, "DELETE FROM a WHERE b = 'open", ""),
            (Postgres, "DELETE FROM users WHERE id = 1", ""),
            (Postgres, "UPDATE users SET a = 1 WHERE id = 1", ""),
            (Postgres, "SELECT 'DROP TABLE users'", ""),
            (
                Postgres,
                "CREATE TABLE a (b int REFERENCES c ON DELETE CASCADE)",
                "",
            ),
            (Postgres, "SELECT * FROM a FOR UPDATE", ""),
        ] {
            assert_eq!(
                risky_operation(kind, statement).unwrap_or_default(),
                expected,
                "{statement}"
            );
        }
        assert!(risky_operation(Postgres, "DELETE FROM a; SELECT 'open").is_some());
    }

    #[test]
    fn test_reads_and_writes() {
        for (kind, statement, reads) in [
            (Postgres, "SELECT count(*) FROM a;", true),
            (Postgres, "WITH b AS (SELECT 1) SELECT * FROM b", true),
            (Postgres, "SELECT 1 UNION SELECT 2", true),
            (Sqlite, "VALUES (1), (2)", true),
            (MySql, "SHOW FULL PROCESSLIST", true),
            (Postgres, "SELECT * INTO copy FROM a", false),
            (Postgres, "SELECT * FROM a FOR UPDATE", false),
            (
                Postgres,
                "SELECT * FROM (SELECT * FROM a FOR SHARE) AS b",
                false,
            ),
            (Postgres, "SELECT nextval('s')", false),
            (
                Postgres,
                "WITH b AS (DELETE FROM a RETURNING *) SELECT * FROM b",
                false,
            ),
            (Postgres, "EXPLAIN ANALYZE DELETE FROM a", false),
            (Postgres, "INSERT INTO a VALUES (1)", false),
            (Postgres, "BEGIN", false),
            (Postgres, "nonsense", false),
            (Postgres, "SELECT 'open", false),
        ] {
            assert_eq!(is_write(kind, statement), !reads, "{statement}");
            assert_eq!(can_rerun(kind, statement), reads, "{statement}");
        }
        assert!(!is_write(Postgres, "SELECT 1; SELECT 2"));
        assert!(!can_rerun(Postgres, "SELECT 1; SELECT 2"));
        assert!(!can_rerun(Postgres, ""));
    }

    #[test]
    fn test_mongo_commands() {
        for (statement, risk) in [
            (
                r#"{ "delete": "users", "deletes": [{ "q": {}, "limit": 0 }] }"#,
                "delete of every document in users",
            ),
            (
                r#"{ "delete": "users", "deletes": [{ "q": {}, "limit": 1 }] }"#,
                "",
            ),
            (
                r#"{ "update": "users", "updates": [{ "q": {}, "u": {}, "multi": true }] }"#,
                "update of every document in users",
            ),
            (
                r#"{ "update": "users", "updates": [{ "q": {}, "u": {} }] }"#,
                "",
            ),
            (r#"{ "drop": "users" }"#, "drop of the collection users"),
            (r#"{ "dropDatabase": 1 }"#, "drop of the database"),
            (
                r#"{ "drop": "users", "#,
                "a command that can't be read mentions drop",
            ),
        ] {
            assert_eq!(
                risky_operation(Mongo, statement).unwrap_or_default(),
                risk,
                "{statement}"
            );
        }
        assert!(can_rerun(Mongo, r#"{ "find": "users" }"#));
        assert!(!can_rerun(
            Mongo,
            r#"{ "aggregate": "users", "pipeline": [{ "$merge": "copy" }] }"#
        ));
        assert!(!can_rerun(Mongo, r#"{ "find": "a" } { "find": "b" }"#));
        assert!(!is_write(Mongo, r#"{ "count": "users" }"#));
        assert!(is_write(Mongo, r#"{ "drop": "users" }"#));
    }
}
