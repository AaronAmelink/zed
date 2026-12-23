use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use collections::HashMap;
use editor::{
    Bias, DisplayPoint, Editor, EditorSnapshot, GutterLabel, ToPoint as _, display_map::DisplayRow,
};
use gpui::App;
use language::{BufferId, Point};
use settings::Settings as _;
use text::ToPoint as _;

use crate::{VimSettings, state::VimGlobals};

/// Orders lowercase letters before uppercase ones.
type LetterOrder = (bool, char);

fn mark_letter(name: &str) -> Option<LetterOrder> {
    let mut characters = name.chars();
    match (characters.next(), characters.next()) {
        (Some(letter), None) if letter.is_ascii_alphabetic() => {
            Some((letter.is_ascii_uppercase(), letter))
        }
        _ => None,
    }
}

struct MarkedPosition {
    position: text::Anchor,
    character: text::Anchor,
    line_break: Option<text::Anchor>,
}

impl MarkedPosition {
    fn new(position: text::Anchor, snapshot: &text::BufferSnapshot) -> Self {
        let point: Point = position.to_point(snapshot);
        let line_break = if point.row < snapshot.max_point().row {
            Some(snapshot.anchor_after(Point::new(point.row, snapshot.line_len(point.row))))
        } else if point.row > 0 {
            Some(snapshot.anchor_before(Point::new(point.row, 0)))
        } else {
            None
        };
        Self {
            position,
            character: snapshot.anchor_after(point),
            line_break,
        }
    }

    /// An anchor outlives its text, so a deleted line is recognised by both the marked
    /// character and the line break being gone. Undoing the deletion restores both.
    fn line_was_deleted(&self, snapshot: &text::BufferSnapshot) -> bool {
        self.line_break
            .is_some_and(|line_break| !line_break.is_valid(snapshot))
            && (self.character.is_max() || !self.character.is_valid(snapshot))
    }
}

/// The lettered marks of each buffer, kept apart from the marks themselves so that drawing
/// the gutter only looks at the visible rows.
#[derive(Default)]
pub(crate) struct GutterMarks {
    buffers: HashMap<BufferId, BTreeMap<LetterOrder, Vec<MarkedPosition>>>,
}

impl GutterMarks {
    /// Returns whether the name is one that is shown in the gutter.
    pub(crate) fn set(
        &mut self,
        name: &str,
        snapshot: &text::BufferSnapshot,
        anchors: &[text::Anchor],
    ) -> bool {
        let Some(letter) = mark_letter(name) else {
            return false;
        };
        let positions = anchors
            .iter()
            .map(|anchor| MarkedPosition::new(*anchor, snapshot))
            .collect();
        self.buffers
            .entry(snapshot.remote_id())
            .or_default()
            .insert(letter, positions);
        true
    }

    pub(crate) fn remove(&mut self, name: &str, buffer_id: BufferId) -> bool {
        mark_letter(name).is_some_and(|letter| {
            self.buffers
                .get_mut(&buffer_id)
                .is_some_and(|marks| marks.remove(&letter).is_some())
        })
    }

    pub(crate) fn remove_everywhere(&mut self, name: &str) -> bool {
        let Some(letter) = mark_letter(name) else {
            return false;
        };
        let mut removed = false;
        for marks in self.buffers.values_mut() {
            removed |= marks.remove(&letter).is_some();
        }
        removed
    }

    pub(crate) fn remove_buffer(&mut self, buffer_id: BufferId) {
        self.buffers.remove(&buffer_id);
    }

    fn in_range<'a>(
        &'a self,
        snapshot: &'a text::BufferSnapshot,
        range: Range<text::Anchor>,
    ) -> impl Iterator<Item = (char, text::Anchor)> + 'a {
        self.buffers
            .get(&snapshot.remote_id())
            .into_iter()
            .flatten()
            .flat_map(move |(&(_, letter), positions)| {
                let first = positions
                    .partition_point(|marked| marked.position.cmp(&range.start, snapshot).is_lt());
                positions[first..]
                    .iter()
                    .take_while(move |marked| marked.position.cmp(&range.end, snapshot).is_le())
                    .filter(|marked| !marked.line_was_deleted(snapshot))
                    .map(move |marked| (letter, marked.position))
            })
    }
}

pub(crate) fn gutter_labels(
    editor: &Editor,
    snapshot: &EditorSnapshot,
    rows: Range<DisplayRow>,
    cx: &App,
) -> Vec<GutterLabel> {
    if !VimSettings::get_global(cx).show_marks_in_gutter {
        return Vec::new();
    }
    let Some(marks_state) = editor.workspace().and_then(|workspace| {
        cx.try_global::<VimGlobals>()?
            .marks
            .get(&workspace.entity_id())
    }) else {
        return Vec::new();
    };
    let gutter_marks = &marks_state.read(cx).gutter_marks;
    let buffer_snapshot = snapshot.buffer_snapshot();
    let start = snapshot.display_point_to_point(DisplayPoint::new(rows.start, 0), Bias::Left);
    let end = snapshot.display_point_to_point(DisplayPoint::new(rows.end, 0), Bias::Right);

    let mut marked_rows = Vec::new();
    for (buffer, range, _) in buffer_snapshot.range_to_buffer_ranges(start..end) {
        let visible = buffer.anchor_before(range.start)..buffer.anchor_after(range.end);
        for (letter, anchor) in gutter_marks.in_range(buffer, visible) {
            let Some(anchor) = buffer_snapshot.anchor_in_buffer(anchor) else {
                continue;
            };
            let row = anchor.to_point(&buffer_snapshot).row;
            let display_row = snapshot
                .point_to_display_point(Point::new(row, 0), Bias::Left)
                .row();
            let line_start = DisplayPoint::new(display_row, 0);
            // A line hidden inside a fold maps to the row of the fold's first line.
            if snapshot.display_point_to_point(line_start, Bias::Left).row == row {
                marked_rows.push((display_row, letter));
            }
        }
    }
    mark_labels(marked_rows)
}

fn mark_labels(marked_rows: impl IntoIterator<Item = (DisplayRow, char)>) -> Vec<GutterLabel> {
    let mut letters_by_row = BTreeMap::<DisplayRow, BTreeSet<LetterOrder>>::new();
    for (row, letter) in marked_rows {
        letters_by_row
            .entry(row)
            .or_default()
            .insert((letter.is_ascii_uppercase(), letter));
    }
    letters_by_row
        .into_iter()
        .filter_map(|(row, letters)| {
            let &(_, first) = letters.first()?;
            let (text, noun) = if letters.len() > 1 {
                (format!("{first}+"), "Marks")
            } else {
                (first.to_string(), "Mark")
            };
            let list = letters
                .iter()
                .map(|(_, letter)| letter.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            Some(GutterLabel {
                row,
                text: text.into(),
                tooltip: format!("{noun} {list}").into(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
