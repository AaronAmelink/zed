//! Keeps the markers that identify entries folded away behind an icon, and the cursor out of
//! them.

use std::{any::TypeId, ops::Range, path::Path, sync::Arc};

use collections::HashSet;
use editor::{
    Editor, MultiBufferOffset, SelectionEffects, ToOffset as _,
    display_map::{Crease, FoldPlaceholder, ToDisplayPoint as _},
};
use file_icons::FileIcons;
use gpui::{App, Context, Entity, IntoElement as _, SharedString, Window};
use language::Point;
use multi_buffer::{MultiBufferRow, MultiBufferSnapshot};
use ui::prelude::*;

use crate::registry::{EntryId, EntryRegistry, parse_marker};

struct EntryMarkerFold;

pub fn marker_length(buffer: &MultiBufferSnapshot, row: u32) -> Option<u32> {
    let line = line_text(buffer, row);
    parse_marker(&line).map(|(_, length)| length as u32)
}

pub fn line_text(buffer: &MultiBufferSnapshot, row: u32) -> String {
    let end = Point::new(row, buffer.line_len(MultiBufferRow(row)));
    buffer.text_for_range(Point::new(row, 0)..end).collect()
}

/// Folds every marker that isn't folded, and unfolds what is left of damaged ones.
pub fn sync_folds(
    editor: &mut Editor,
    project: u64,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let snapshot = editor.display_snapshot(cx);
    let buffer = snapshot.buffer_snapshot();

    let mut markers = Vec::new();
    let mut line_start = 0;
    for line in buffer.text().split('\n') {
        if let Some((id, length)) = parse_marker(line) {
            let range = MultiBufferOffset(line_start)..MultiBufferOffset(line_start + length);
            markers.push((range, id));
        }
        line_start += line.len() + 1;
    }

    let folded = snapshot
        .folds_in_range(MultiBufferOffset(0)..buffer.len())
        .filter(|fold| fold.placeholder.type_tag == Some(TypeId::of::<EntryMarkerFold>()))
        .map(|fold| fold.range.start.to_offset(buffer)..fold.range.end.to_offset(buffer))
        // Folds whose text was deleted show nothing, and can't be removed either.
        .filter(|range| !range.is_empty())
        .collect::<Vec<Range<MultiBufferOffset>>>();
    let wanted = markers
        .iter()
        .map(|(range, _)| (range.start, range.end))
        .collect::<HashSet<_>>();
    let damaged = folded
        .iter()
        .filter(|range| !wanted.contains(&(range.start, range.end)))
        .cloned()
        .collect::<Vec<_>>();
    let folded = folded
        .iter()
        .filter(|range| !damaged.contains(range))
        .map(|range| (range.start, range.end))
        .collect::<HashSet<_>>();
    if damaged.is_empty() && folded.len() == markers.len() {
        return;
    }

    let creases = markers
        .into_iter()
        .filter(|(range, _)| !damaged.is_empty() || !folded.contains(&(range.start, range.end)))
        .map(|(range, id)| Crease::simple(range, placeholder(project, id, cx)))
        .collect::<Vec<_>>();
    if !damaged.is_empty() {
        // Unfolding also takes neighbouring folds with it, so all markers are folded again.
        editor.unfold_ranges(&damaged, true, false, cx);
    }
    editor.fold_creases(creases, false, window, cx);
}

fn placeholder(project: u64, id: EntryId, cx: &App) -> FoldPlaceholder {
    let icon = entry_icon(project, id, cx);
    FoldPlaceholder {
        render: Arc::new(move |_, _, _| {
            h_flex()
                .pr_1()
                .child(
                    Icon::from_path(icon.clone())
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element()
        }),
        constrain_width: false,
        merge_adjacent: false,
        type_tag: Some(TypeId::of::<EntryMarkerFold>()),
        collapsed_text: None,
    }
}

fn entry_icon(project: u64, id: EntryId, cx: &App) -> SharedString {
    let entry = cx.global::<EntryRegistry>().get(project, id);
    let is_dir = entry.is_some_and(|entry| entry.is_dir);
    let path = entry
        .and_then(|entry| entry.location.as_ref())
        .map(|location| Path::new(location.path.as_unix_str()))
        .unwrap_or(Path::new(""));
    let themed = if is_dir {
        FileIcons::get_folder_icon(false, path, cx)
    } else {
        FileIcons::get_icon(path, cx)
    };
    themed.unwrap_or_else(|| {
        if is_dir {
            IconName::Folder.path().into()
        } else {
            IconName::File.path().into()
        }
    })
}

#[derive(Clone, Copy, PartialEq)]
pub enum EmptiedLines {
    /// A line without a name after the marker lets the user type a new one.
    Restore,
    /// Deleting everything on a line is how an entry is removed.
    Leave,
}

/// Puts back what was deleted from the marker at the start of a line since `before`, as part of
/// the same undo step.
pub fn restore_markers(
    editor: &Entity<Editor>,
    before: &text::BufferSnapshot,
    emptied_lines: EmptiedLines,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
        return;
    };
    let restored = {
        let buffer = buffer.read(cx);
        // Undoing may take a marker away again, and must be allowed to.
        if buffer.peek_redo_stack().is_some() {
            return;
        }
        let after = buffer.text_snapshot();
        after
            .edits_since::<Point>(&before.version)
            .filter_map(|edit| {
                let is_deletion_within_a_line =
                    edit.new.start == edit.new.end && edit.old.start.row == edit.old.end.row;
                if !is_deletion_within_a_line {
                    return None;
                }
                let row = edit.old.start.row;
                let line = before
                    .text_for_range(Point::new(row, 0)..Point::new(row, before.line_len(row)))
                    .collect::<String>();
                let (_, length) = parse_marker(&line)?;
                let start = edit.old.start.column as usize;
                let end = length.min(edit.old.end.column as usize);
                let removed = line.get(start..end).filter(|removed| !removed.is_empty())?;
                let new_row = edit.new.start.row;
                if emptied_lines == EmptiedLines::Leave && after.line_len(new_row) == 0 {
                    return None;
                }
                Some((edit.new.start..edit.new.start, removed.to_string()))
            })
            .collect::<Vec<_>>()
    };
    if restored.is_empty() {
        return;
    }
    buffer.update(cx, |buffer, cx| {
        let deletion = buffer.peek_undo_stack().map(|entry| entry.transaction_id());
        buffer.start_transaction();
        buffer.edit(restored, None, cx);
        let restoration = buffer.end_transaction(cx);
        if let (Some(restoration), Some(deletion)) = (restoration, deletion)
            && restoration != deletion
        {
            buffer.merge_transactions(restoration, deletion);
        }
    });
    editor.update(cx, |editor, cx| {
        keep_cursor_after_marker(editor, window, cx)
    });
}

/// Moves empty cursors that are on or before a marker to just after it.
pub fn keep_cursor_after_marker(
    editor: &mut Editor,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let is_visual = editor
        .key_context(window, cx)
        .get("vim_mode")
        .is_some_and(|mode| mode.as_ref() == "visual");
    if is_visual {
        return;
    }
    let snapshot = editor.display_snapshot(cx);
    let is_inside_marker = editor
        .selections
        .all::<Point>(&snapshot)
        .iter()
        .any(|selection| {
            selection.is_empty()
                && marker_length(snapshot.buffer_snapshot(), selection.head().row)
                    .is_some_and(|length| selection.head().column < length)
        });
    if !is_inside_marker {
        return;
    }
    editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
        selections.move_with(&mut |map, selection| {
            if !selection.is_empty() {
                return;
            }
            let point = selection.head().to_point(map);
            if let Some(length) = marker_length(map.buffer_snapshot(), point.row)
                && point.column < length
            {
                let after_marker = Point::new(point.row, length).to_display_point(map);
                selection.collapse_to(after_marker, selection.goal);
            }
        });
    });
}
