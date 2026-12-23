use std::collections::HashSet;

use collections::HashMap;
use gpui::{
    AnyElement, App, InteractiveElement as _, IntoElement as _, ParentElement as _, Pixels,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use multi_buffer::MultiBufferRow;
use theme::ActiveTheme as _;
use ui::Tooltip;

use super::{EditorElement, Gutter, LineNumberLayout, SplitSide};
use crate::{DisplayPoint, display_map::DisplayRow};

/// A short text shown in the gutter slot that bookmarks, breakpoints and run buttons use.
#[derive(Clone, Debug, PartialEq)]
pub struct GutterLabel {
    pub row: DisplayRow,
    pub text: SharedString,
    pub tooltip: SharedString,
}

impl EditorElement {
    /// Returns the rows that ended up with a label, so that nothing else is drawn over them.
    pub(super) fn layout_gutter_labels(
        &self,
        gutter: &Gutter<'_>,
        line_numbers: &HashMap<MultiBufferRow, LineNumberLayout>,
        is_slot_taken: impl Fn(DisplayRow) -> bool,
        window: &mut Window,
        cx: &mut App,
    ) -> (Vec<AnyElement>, HashSet<DisplayRow>) {
        let mut elements = Vec::new();
        let mut labelled_rows = HashSet::new();
        if self.split_side == Some(SplitSide::Left) {
            return (elements, labelled_rows);
        }

        let editor = self.editor.read(cx);
        let labels = editor
            .addons
            .values()
            .flat_map(|addon| {
                addon.gutter_labels(editor, gutter.snapshot, gutter.range.clone(), cx)
            })
            .collect::<Vec<_>>();

        for label in labels {
            if is_slot_taken(label.row) {
                continue;
            }
            let buffer_row = MultiBufferRow(
                DisplayPoint::new(label.row, 0)
                    .to_point(gutter.snapshot)
                    .row,
            );
            let line_number_width = line_numbers
                .get(&buffer_row)
                .and_then(|layout| layout.segments.first())
                .map_or(Pixels::ZERO, |segment| segment.shaped_line.width);
            let slot_start = EditorElement::gutter_strip_width(gutter.line_height, cx)
                + gutter
                    .dimensions
                    .git_blame_entries_width
                    .unwrap_or_default()
                + px(2.);
            let available_width = gutter.dimensions.width
                - gutter.dimensions.right_padding
                - line_number_width
                - slot_start;

            let color = cx.theme().colors().text_accent;
            let first_character = label.text.chars().take(1).collect::<String>().into();
            let Some(text) =
                [label.text, first_character]
                    .into_iter()
                    .find(|text: &SharedString| {
                        self.shape_line_number(text.clone(), color, window).width <= available_width
                    })
            else {
                continue;
            };

            let row = label.row;
            let tooltip = label.tooltip;
            let element = self.editor.update(cx, |_, cx| {
                gutter.layout_item(
                    row,
                    |_, window| {
                        let selector = text.clone();
                        div()
                            .id(("gutter label", row.0 as usize))
                            .debug_selector(move || format!("gutter-label-{selector}"))
                            .font(self.style.text.font())
                            .text_size(self.style.text.font_size.to_pixels(window.rem_size()))
                            .line_height(gutter.line_height)
                            .text_color(color)
                            .child(text.clone())
                            .tooltip(Tooltip::text(tooltip.clone()))
                            .into_any_element()
                    },
                    window,
                    cx,
                )
            });
            if let Some(element) = element {
                elements.push(element);
                labelled_rows.insert(row);
            }
        }

        (elements, labelled_rows)
    }
}
