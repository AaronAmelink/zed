use std::ops::Range;

use anyhow::{Result, anyhow};
use serde::de::IgnoredAny;
use sqlparser::{
    dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
    tokenizer::{Location, Token, Tokenizer},
};

use crate::DatabaseKind;

/// Finds the statement at the cursor. Returns `None` when the cursor isn't on a line that
/// a statement occupies, so that a stray keypress never runs a neighbouring statement.
pub fn statement_at(text: &str, cursor: usize, kind: DatabaseKind) -> Result<Option<Range<usize>>> {
    let dialect: &dyn Dialect = match kind {
        DatabaseKind::Postgres => &PostgreSqlDialect {},
        DatabaseKind::MySql => &MySqlDialect {},
        DatabaseKind::Sqlite => &SQLiteDialect {},
        DatabaseKind::Mongo => return locate(text, cursor, mongo_commands(text)),
        DatabaseKind::S3 => return Ok(None),
    };
    locate(text, cursor, sql_statements(text, dialect))
}

pub(crate) struct Statements {
    pub ranges: Vec<Range<usize>>,
    /// Why nothing after the last range could be read.
    pub error: Option<anyhow::Error>,
}

fn locate(text: &str, cursor: usize, statements: Statements) -> Result<Option<Range<usize>>> {
    let Statements { ranges, error } = statements;
    let containing = ranges.iter().find(|range| range.contains(&cursor));
    let on_same_line = || {
        ranges.iter().rev().find(|range| {
            let line_start = text[..range.start].rfind('\n').map_or(0, |index| index + 1);
            let line_end = text[range.end..]
                .find('\n')
                .map_or(text.len(), |index| range.end + index);
            (line_start..=line_end).contains(&cursor)
        })
    };
    if let Some(range) = containing.or_else(on_same_line) {
        return Ok(Some(range.clone()));
    }
    match error {
        Some(error) if ranges.last().is_none_or(|range| cursor > range.end) => Err(error),
        _ => Ok(None),
    }
}

pub(crate) fn sql_statements(text: &str, dialect: &dyn Dialect) -> Statements {
    let mut tokens = Vec::new();
    let error = Tokenizer::new(dialect, text)
        .tokenize_with_location_into_buf(&mut tokens)
        .err()
        .map(|error| anyhow!(error));

    let line_starts = line_starts(text);
    let mut ranges = Vec::new();
    let mut start = None;
    let mut end = 0;
    for token in &tokens {
        match token.token {
            Token::Whitespace(_) | Token::EOF => {}
            Token::SemiColon => {
                if let Some(start) = start.take() {
                    ranges.push(start..byte_offset(text, &line_starts, token.span.end));
                }
            }
            _ => {
                start.get_or_insert_with(|| byte_offset(text, &line_starts, token.span.start));
                end = byte_offset(text, &line_starts, token.span.end);
            }
        }
    }
    if let Some(start) = start
        && error.is_none()
    {
        ranges.push(start..end);
    }
    Statements { ranges, error }
}

pub(crate) fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(index, _)| index + 1))
        .collect()
}

pub(crate) fn byte_offset(text: &str, line_starts: &[usize], location: Location) -> usize {
    let line = (location.line as usize).saturating_sub(1);
    let column = (location.column as usize).saturating_sub(1);
    let Some(&line_start) = line_starts.get(line) else {
        return text.len();
    };
    text[line_start..]
        .char_indices()
        .nth(column)
        .map_or(text.len(), |(index, _)| line_start + index)
}

pub(crate) fn mongo_commands(text: &str) -> Statements {
    let mut commands = serde_json_lenient::Deserializer::from_str(text).into_iter::<IgnoredAny>();
    let mut ranges = Vec::new();
    let mut previous_end = 0;
    loop {
        match commands.next() {
            Some(Ok(_)) => {
                let end = commands.byte_offset();
                let gap = &text[previous_end..end];
                let start = previous_end + (gap.len() - gap.trim_start().len());
                ranges.push(start..end);
                previous_end = end;
            }
            Some(Err(error)) => {
                return Statements {
                    ranges,
                    error: Some(anyhow!(error)),
                };
            }
            None => {
                return Statements {
                    ranges,
                    error: None,
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn assert_statement(kind: DatabaseKind, marked_text: &str, expected: Option<&str>) {
        let cursor = marked_text.find('ˇ').expect("missing cursor marker");
        let text = marked_text.replace('ˇ', "");
        let range = statement_at(&text, cursor, kind).unwrap();
        assert_eq!(range.map(|range| &text[range]), expected, "{marked_text}");
    }

    #[test]
    fn test_sql_statement_at_cursor() {
        use DatabaseKind::{MySql, Postgres};

        assert_statement(Postgres, "SELECT 1;\nSELˇECT 2;", Some("SELECT 2;"));
        assert_statement(Postgres, "SELECT 1; SELˇECT 2", Some("SELECT 2"));
        assert_statement(Postgres, "SELECT 1;ˇ\nSELECT 2;", Some("SELECT 1;"));
        assert_statement(Postgres, "ˇ  SELECT 1;", Some("SELECT 1;"));
        assert_statement(Postgres, "SELECT 1;\nˇ\nDELETE FROM users;", None);
        assert_statement(Postgres, "SELECT 'a;ˇb';", Some("SELECT 'a;b';"));
        assert_statement(
            Postgres,
            "SELECT 'é';\nSELECT\n  'ü;' -- no; split\n  ˇ, 2;",
            Some("SELECT\n  'ü;' -- no; split\n  , 2;"),
        );
        assert_statement(
            Postgres,
            "DO $body$ BEGIN PERFORM 1; ˇEND $body$;",
            Some("DO $body$ BEGIN PERFORM 1; END $body$;"),
        );
        assert_statement(MySql, r"SELECT 'it\'s;ˇ';", Some(r"SELECT 'it\'s;';"));
    }

    #[test]
    fn test_unterminated_sql_only_affects_later_statements() {
        let text = "SELECT 1;\nSELECT 'oops";
        assert_eq!(
            statement_at(text, 2, DatabaseKind::Postgres).unwrap(),
            Some(0..9)
        );
        assert!(statement_at(text, 15, DatabaseKind::Postgres).is_err());
    }

    #[test]
    fn test_mongo_command_at_cursor() {
        let text = "{ \"find\": \"users\" }\n\n{\n  \"count\": \"} orders\"ˇ\n}\n";
        assert_statement(
            DatabaseKind::Mongo,
            text,
            Some("{\n  \"count\": \"} orders\"\n}"),
        );
        assert_statement(
            DatabaseKind::Mongo,
            "{ \"find\": \"users\" }\nˇ\n{ \"count\": \"orders\" }",
            None,
        );
        assert!(statement_at("{ \"find\": ", 3, DatabaseKind::Mongo).is_err());
    }
}
