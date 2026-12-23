//! What copied cells look like on the clipboard, and what clipboard text means when pasted.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClippedValue {
    /// A cell of a new row that has no value yet.
    Unset,
    Null,
    Text(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClippedShape {
    Cells,
    Rows,
}

/// Copied cells. Kept as metadata of the clipboard item, so that pasting here is exact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clipping {
    pub shape: ClippedShape,
    /// The names of the columns, which are unknown for text from elsewhere.
    pub columns: Vec<String>,
    pub rows: Vec<Vec<ClippedValue>>,
}

impl Clipping {
    /// The value, if there is only one.
    pub fn single_value(&self) -> Option<&ClippedValue> {
        match self.rows.as_slice() {
            [row] => match row.as_slice() {
                [value] => Some(value),
                _ => None,
            },
            _ => None,
        }
    }

    /// CSV without a header, in which NULL is an empty field and an empty string is `""`. A
    /// single value is left as it is.
    pub fn text(&self) -> Result<String> {
        if let Some(value) = self.single_value() {
            return Ok(match value {
                ClippedValue::Text(text) => text.clone(),
                ClippedValue::Null | ClippedValue::Unset => String::new(),
            });
        }
        let mut text = String::new();
        for row in &self.rows {
            let fields = row
                .iter()
                .map(|value| match value {
                    ClippedValue::Text(value) => csv_field(value),
                    ClippedValue::Null | ClippedValue::Unset => Ok(String::new()),
                })
                .collect::<Result<Vec<_>>>()?;
            text.push_str(&fields.join(","));
            text.push('\n');
        }
        Ok(text)
    }

    /// Reads text from elsewhere as TSV if it has tabs and as CSV otherwise. Text that is not
    /// more than one field of either is one value.
    pub fn from_external(text: &str) -> Self {
        let delimiter = if text.contains('\t') { '\t' } else { ',' };
        let rows = parse_delimited(text, delimiter)
            .filter(|rows| rows.iter().map(Vec::len).sum::<usize>() > 1)
            .unwrap_or_else(|| {
                let value = text.strip_suffix('\n').unwrap_or(text);
                let value = value.strip_suffix('\r').unwrap_or(value);
                vec![vec![if value.is_empty() {
                    ClippedValue::Null
                } else {
                    ClippedValue::Text(value.to_string())
                }]]
            });
        Self {
            shape: ClippedShape::Cells,
            columns: Vec::new(),
            rows,
        }
    }
}

fn csv_field(value: &str) -> Result<String> {
    let mut writer = csv::Writer::from_writer(Vec::new());
    writer.write_record([value])?;
    let mut field = writer
        .into_inner()
        .map_err(|error| anyhow!("writing CSV: {}", error.error()))?;
    // The line end of the record.
    field.pop();
    Ok(String::from_utf8(field)?)
}

/// An unquoted empty field is NULL, which the csv crate can't tell from `""`. `None` if a quote
/// is left open or is followed by more of its field.
fn parse_delimited(text: &str, delimiter: char) -> Option<Vec<Vec<ClippedValue>>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut is_quoted = false;
    let mut characters = text.chars().peekable();
    let finish_field = |field: &mut String, is_quoted: &mut bool| {
        let value = std::mem::take(field);
        if std::mem::take(is_quoted) || !value.is_empty() {
            ClippedValue::Text(value)
        } else {
            ClippedValue::Null
        }
    };
    while let Some(character) = characters.next() {
        match character {
            '"' if field.is_empty() && !is_quoted => {
                is_quoted = true;
                loop {
                    match characters.next()? {
                        '"' if characters.next_if_eq(&'"').is_some() => field.push('"'),
                        '"' => break,
                        quoted => field.push(quoted),
                    }
                }
                let is_at_end = characters
                    .peek()
                    .is_none_or(|&next| next == delimiter || next == '\r' || next == '\n');
                if !is_at_end {
                    return None;
                }
            }
            '\r' if characters.peek() == Some(&'\n') => {}
            '\n' => {
                row.push(finish_field(&mut field, &mut is_quoted));
                rows.push(std::mem::take(&mut row));
            }
            character if character == delimiter => {
                row.push(finish_field(&mut field, &mut is_quoted));
            }
            character => field.push(character),
        }
    }
    if !row.is_empty() || !field.is_empty() || is_quoted {
        row.push(finish_field(&mut field, &mut is_quoted));
        rows.push(row);
    }
    Some(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> ClippedValue {
        ClippedValue::Text(text.to_string())
    }

    fn cells(rows: Vec<Vec<ClippedValue>>) -> Clipping {
        Clipping {
            shape: ClippedShape::Cells,
            columns: Vec::new(),
            rows,
        }
    }

    #[test]
    fn test_csv_text() {
        let clipping = cells(vec![
            vec![
                text("a,b"),
                text("say \"hi\""),
                ClippedValue::Null,
                text(""),
            ],
            vec![
                text("two\nlines"),
                text("plain"),
                ClippedValue::Unset,
                text("x"),
            ],
        ]);
        let written = "\"a,b\",\"say \"\"hi\"\"\",,\"\"\n\"two\nlines\",plain,,x\n";
        assert_eq!(clipping.text().unwrap(), written);
        let read = Clipping::from_external(written);
        assert_eq!(read.rows[0], clipping.rows[0]);
        assert_eq!(read.rows[1][2], ClippedValue::Null);

        assert_eq!(
            cells(vec![vec![text("a,\"b\"")]]).text().unwrap(),
            "a,\"b\""
        );
        assert_eq!(cells(vec![vec![ClippedValue::Null]]).text().unwrap(), "");
    }

    #[test]
    fn test_text_from_elsewhere() {
        let read = |text: &str| Clipping::from_external(text).rows;
        assert_eq!(
            read("a\tb,c\t\r\n\"d\te\"\t\"\"\tf\r\n"),
            [
                vec![text("a"), text("b,c"), ClippedValue::Null],
                vec![text("d\te"), text(""), text("f")],
            ]
        );
        assert_eq!(
            read("a,b\nc,d"),
            [[text("a"), text("b")], [text("c"), text("d")]]
        );
        assert_eq!(read("word\n"), [[text("word")]]);
        assert_eq!(read("\"a,b\""), [[text("\"a,b\"")]]);
        assert_eq!(read("5\" nail, 3\" screw")[0].len(), 2);
        assert_eq!(read("\"open, quote"), [[text("\"open, quote")]]);
        assert_eq!(read(""), [[ClippedValue::Null]]);
    }
}
