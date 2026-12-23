use std::{cell::RefCell, rc::Rc};

use anyhow::Result;
use collections::HashSet;
use database_client::{SqlDialect, TableSchema};
use editor::{CompletionContext, CompletionProvider, Editor};
use gpui::{Context, Entity, Task, Window};
use language::{Anchor, Buffer, CodeLabel, ToOffset as _};
use project::{Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource};

const SQL_KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "JOIN",
    "LEFT JOIN",
    "INNER JOIN",
    "ON",
    "AND",
    "OR",
    "NOT",
    "IN",
    "IS NULL",
    "IS NOT NULL",
    "LIKE",
    "BETWEEN",
    "EXISTS",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "DISTINCT",
    "AS",
    "UNION",
    "WITH",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "INSERT INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE FROM",
    "RETURNING",
    "CREATE TABLE",
    "ALTER TABLE",
    "DROP TABLE",
    "EXPLAIN",
];
const MAX_QUALIFIER_LENGTH: usize = 128;

pub struct SchemaCompletionProvider {
    pub tables: Rc<RefCell<Vec<TableSchema>>>,
    /// `None` for databases that aren't queried with SQL.
    pub dialect: Option<SqlDialect>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Suggestion {
    name: String,
    detail: Option<String>,
    is_keyword: bool,
}

fn is_word_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Suggests names for the word that follows `text_before_word`.
fn suggestions(
    tables: &[TableSchema],
    text_before_word: &str,
    include_keywords: bool,
) -> Vec<Suggestion> {
    let column = |table: &TableSchema, name: &String| Suggestion {
        name: name.clone(),
        detail: (!table.name.is_empty()).then(|| table.name.clone()),
        is_keyword: false,
    };
    let table_name = |table: &TableSchema| Suggestion {
        name: table.name.clone(),
        detail: table.schema.clone(),
        is_keyword: false,
    };

    let mut suggestions = Vec::new();
    if let Some(text_before_dot) = text_before_word.strip_suffix('.') {
        let text_before_dot = text_before_dot.trim_end_matches(['"', '`']);
        let qualifier_start = text_before_dot
            .rfind(|character: char| !is_word_character(character))
            .map_or(0, |index| {
                index
                    + text_before_dot[index..]
                        .chars()
                        .next()
                        .map_or(0, char::len_utf8)
            });
        let qualifier = &text_before_dot[qualifier_start..];
        for table in tables {
            if table
                .schema
                .as_ref()
                .is_some_and(|schema| schema.eq_ignore_ascii_case(qualifier))
            {
                suggestions.push(table_name(table));
            }
            if table.name.eq_ignore_ascii_case(qualifier) {
                suggestions.extend(table.columns.iter().map(|name| column(table, name)));
            }
        }
        if suggestions.is_empty() {
            // The qualifier is probably a table alias.
            for table in tables {
                suggestions.extend(table.columns.iter().map(|name| column(table, name)));
            }
        }
    } else {
        for table in tables {
            // Columns that are suggested on their own belong to a table without a name.
            if !table.name.is_empty() {
                suggestions.push(table_name(table));
            }
            suggestions.extend(table.columns.iter().map(|name| column(table, name)));
        }
        let mut schemas = HashSet::default();
        for schema in tables.iter().filter_map(|table| table.schema.as_ref()) {
            if schemas.insert(schema) {
                suggestions.push(Suggestion {
                    name: schema.clone(),
                    detail: Some("schema".into()),
                    is_keyword: false,
                });
            }
        }
        if include_keywords {
            suggestions.extend(SQL_KEYWORDS.iter().map(|keyword| Suggestion {
                name: keyword.to_string(),
                detail: None,
                is_keyword: true,
            }));
        }
    }
    suggestions
}

impl CompletionProvider for SchemaCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: Anchor,
        _: CompletionContext,
        _: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<Result<Vec<CompletionResponse>>> {
        let snapshot = buffer.read(cx).text_snapshot();
        let position = buffer_position.to_offset(&snapshot);
        let word_length = snapshot
            .reversed_chars_at(position)
            .take_while(|character| is_word_character(*character))
            .map(char::len_utf8)
            .sum::<usize>();
        let word_start = position - word_length;
        let mut text_before_word = snapshot
            .reversed_chars_at(word_start)
            .take(MAX_QUALIFIER_LENGTH)
            .take_while(|character| !character.is_whitespace())
            .collect::<Vec<_>>();
        text_before_word.reverse();
        let text_before_word = text_before_word.into_iter().collect::<String>();

        let replace_range = snapshot.anchor_before(word_start)..snapshot.anchor_after(position);
        let completions = suggestions(
            &self.tables.borrow(),
            &text_before_word,
            self.dialect.is_some(),
        )
        .into_iter()
        .map(|suggestion| {
            let new_text = match self.dialect {
                Some(dialect) if !suggestion.is_keyword => dialect.identifier(&suggestion.name),
                _ => suggestion.name.clone(),
            };
            let label = match &suggestion.detail {
                Some(detail) => format!("{} {detail}", suggestion.name),
                None => suggestion.name.clone(),
            };
            Completion {
                replace_range: replace_range.clone(),
                new_text,
                label: CodeLabel::plain(label, Some(&suggestion.name)),
                documentation: None,
                source: CompletionSource::Custom,
                icon_path: None,
                icon_color: None,
                match_start: None,
                snippet_deduplication_key: None,
                insert_text_mode: None,
                confirm: None,
                group: None,
            }
        })
        .collect();
        Task::ready(Ok(vec![CompletionResponse {
            completions,
            display_options: CompletionDisplayOptions::default(),
            is_incomplete: false,
        }]))
    }

    fn is_completion_trigger(
        &self,
        _: &Entity<Buffer>,
        _: Anchor,
        text: &str,
        trigger_in_words: bool,
        _: &mut Context<Editor>,
    ) -> bool {
        text == "." || (trigger_in_words && text.chars().any(is_word_character))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text_before_word: &str) -> Vec<String> {
        let table = |schema: &str, name: &str, columns: &[&str]| TableSchema {
            schema: Some(schema.into()),
            name: name.into(),
            columns: columns.iter().map(|column| column.to_string()).collect(),
        };
        let tables = [
            table("public", "users", &["id", "email"]),
            table("public", "orders", &["id", "total"]),
            table("audit", "events", &["at"]),
        ];
        suggestions(&tables, text_before_word, false)
            .into_iter()
            .map(|suggestion| suggestion.name)
            .collect()
    }

    #[test]
    fn test_columns_of_a_nameless_table_are_suggested_alone() {
        let tables = [TableSchema {
            columns: vec!["id".into(), "email".into()],
            ..TableSchema::default()
        }];
        let suggested = suggestions(&tables, "", false)
            .into_iter()
            .map(|suggestion| (suggestion.name, suggestion.detail))
            .collect::<Vec<_>>();
        assert_eq!(suggested, [("id".into(), None), ("email".into(), None)]);
    }

    #[test]
    fn test_suggestions_follow_the_qualifier() {
        assert_eq!(names("users."), ["id", "email"]);
        assert_eq!(names("public.\"users\"."), ["id", "email"]);
        assert_eq!(names("(audit."), ["events"]);
        assert_eq!(names("alias."), ["id", "email", "id", "total", "at"]);

        let unqualified = names("");
        for name in ["users", "email", "events", "audit"] {
            assert!(unqualified.contains(&name.to_string()), "{name}");
        }
    }
}
