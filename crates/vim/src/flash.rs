use editor::{
    Editor, HighlightKey, MultiBufferOffset, NavigationOverlayKey, NavigationOverlayLabel,
    NavigationTargetOverlay,
};
use gpui::{Context, Hsla, Window, actions};
use language::Point;
use multi_buffer::MultiBufferSnapshot;
use settings::Settings as _;
use theme::ActiveTheme as _;
use ui::px;

use crate::{
    Vim, VimSettings,
    motion::Motion,
    state::{FlashLabel, Operator},
};

actions!(
    vim,
    [
        /// Type a pattern, then press the label shown next to a visible match to jump to it.
        FlashJump,
        /// Like `FlashJump`, but only labels matches before the cursor.
        FlashJumpBackward,
        /// Removes the last character of the active flash pattern.
        FlashBackspace,
    ]
);

enum FlashNavigationOverlay {}

const FLASH_OVERLAY_KEY: NavigationOverlayKey =
    NavigationOverlayKey::unique::<FlashNavigationOverlay>();

// Home row first, matching flash.nvim's default label order.
const FLASH_LABEL_ALPHABET: &str = "asdfghjklqwertyuiopzxcvbnm";

pub(crate) enum FlashInput {
    Character(char),
    Backspace,
    Accept,
}

struct FlashMatch {
    range: std::ops::Range<MultiBufferOffset>,
    distance_from_cursor: usize,
}

pub fn register(editor: &mut Editor, cx: &mut Context<Vim>) {
    Vim::action(editor, cx, |vim, _: &FlashJump, window, cx| {
        vim.start_flash(false, window, cx);
    });
    Vim::action(editor, cx, |vim, _: &FlashJumpBackward, window, cx| {
        vim.start_flash(true, window, cx);
    });
    Vim::action(editor, cx, |vim, _: &FlashBackspace, window, cx| {
        vim.handle_flash_input(FlashInput::Backspace, window, cx);
    });
}

impl Vim {
    fn start_flash(&mut self, backward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.push_operator(
            Operator::Flash {
                backward,
                pattern: String::new(),
                labels: Vec::new(),
            },
            window,
            cx,
        );
    }

    pub(crate) fn handle_flash_input(
        &mut self,
        input: FlashInput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Operator::Flash {
            backward,
            mut pattern,
            labels,
        }) = self.active_operator()
        else {
            return;
        };

        match input {
            FlashInput::Accept => {
                match labels.first() {
                    Some(label) => self.finish_flash(label.target, window, cx),
                    None => self.clear_operator(window, cx),
                }
                return;
            }
            FlashInput::Character(character) => {
                if let Some(label) = labels.iter().find(|label| label.label == character) {
                    self.finish_flash(label.target, window, cx);
                    return;
                }
                pattern.push(character);
            }
            FlashInput::Backspace => {
                if pattern.pop().is_none() {
                    self.clear_operator(window, cx);
                    return;
                }
            }
        }

        let Some((match_count, labels)) = self.refresh_flash_ui(&pattern, backward, window, cx)
        else {
            self.clear_operator(window, cx);
            return;
        };
        if match_count == 0 && !pattern.is_empty() {
            self.clear_operator(window, cx);
            return;
        }

        self.pop_operator(window, cx);
        self.push_operator(
            Operator::Flash {
                backward,
                pattern,
                labels,
            },
            window,
            cx,
        );
    }

    fn finish_flash(
        &mut self,
        target: editor::Anchor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pop_operator(window, cx);
        self.clear_flash_ui(cx);
        self.motion(
            Motion::Jump {
                anchor: target,
                line: false,
            },
            window,
            cx,
        );
    }

    pub(crate) fn clear_flash_ui(&mut self, cx: &mut Context<Self>) {
        self.update_editor(cx, |_, editor, cx| {
            editor.clear_navigation_overlays(FLASH_OVERLAY_KEY, cx);
            editor.clear_background_highlights(HighlightKey::VimFlash, cx);
        });
    }

    fn refresh_flash_ui(
        &mut self,
        pattern: &str,
        backward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(usize, Vec<FlashLabel>)> {
        let case_sensitive = !VimSettings::get_global(cx).use_smartcase_find
            || pattern.chars().any(char::is_uppercase);
        let label_color = cx.theme().colors().vim_helix_jump_label_foreground;

        self.update_editor(cx, |_, editor, cx| {
            let snapshot = editor.snapshot(window, cx);
            let display_snapshot = &snapshot.display_snapshot;
            let buffer = display_snapshot.buffer_snapshot();
            let visible_range = Vim::visible_jump_range(editor, &snapshot, display_snapshot, cx);
            let visible_range = buffer.point_to_offset(visible_range.start)
                ..buffer.point_to_offset(visible_range.end);
            let cursor =
                buffer.point_to_offset(editor.selections.newest::<Point>(display_snapshot).head());

            let matches = find_flash_matches(
                buffer,
                visible_range,
                pattern,
                case_sensitive,
                cursor,
                backward,
            );
            let (labels, overlays) =
                assign_flash_labels(buffer, &matches, case_sensitive, label_color);

            let highlighted_ranges = matches
                .iter()
                .map(|flash_match| {
                    buffer.anchor_after(flash_match.range.start)
                        ..buffer.anchor_before(flash_match.range.end)
                })
                .collect::<Vec<_>>();
            editor.highlight_background(
                HighlightKey::VimFlash,
                &highlighted_ranges,
                |_, theme| theme.colors().search_match_background,
                cx,
            );
            editor.set_navigation_overlays(FLASH_OVERLAY_KEY, overlays, cx);

            (matches.len(), labels)
        })
    }
}

fn find_flash_matches(
    buffer: &MultiBufferSnapshot,
    visible_range: std::ops::Range<MultiBufferOffset>,
    pattern: &str,
    case_sensitive: bool,
    cursor: MultiBufferOffset,
    backward: bool,
) -> Vec<FlashMatch> {
    if pattern.is_empty() || visible_range.start >= visible_range.end {
        return Vec::new();
    }

    let visible_text = buffer
        .text_for_range(visible_range.clone())
        .collect::<String>();
    let mut matches = Vec::new();
    for (index, _) in visible_text.char_indices() {
        let start = visible_range.start + index;
        if start == cursor || (backward && start > cursor) {
            continue;
        }
        if let Some(length) = flash_match_length(&visible_text[index..], pattern, case_sensitive) {
            matches.push(FlashMatch {
                range: start..start + length,
                distance_from_cursor: start.0.abs_diff(cursor.0),
            });
        }
    }
    matches.sort_by_key(|flash_match| flash_match.distance_from_cursor);
    matches
}

fn flash_match_length(haystack: &str, pattern: &str, case_sensitive: bool) -> Option<usize> {
    let mut haystack_characters = haystack.char_indices();
    for pattern_character in pattern.chars() {
        let (_, haystack_character) = haystack_characters.next()?;
        let equal = if case_sensitive {
            haystack_character == pattern_character
        } else {
            haystack_character
                .to_lowercase()
                .eq(pattern_character.to_lowercase())
        };
        if !equal {
            return None;
        }
    }
    Some(
        haystack_characters
            .next()
            .map_or(haystack.len(), |(index, _)| index),
    )
}

/// Labels skip any character that could extend the pattern, so typing the
/// next pattern character never lands on a label by accident.
fn assign_flash_labels(
    buffer: &MultiBufferSnapshot,
    matches: &[FlashMatch],
    case_sensitive: bool,
    label_color: Hsla,
) -> (Vec<FlashLabel>, Vec<NavigationTargetOverlay>) {
    let following_characters = matches
        .iter()
        .filter_map(|flash_match| buffer.chars_at(flash_match.range.end).next())
        .collect::<Vec<_>>();
    let is_continuation = |label: char| {
        following_characters.iter().any(|following| {
            if case_sensitive {
                *following == label
            } else {
                following.to_lowercase().eq(label.to_lowercase())
            }
        })
    };

    let mut labels = Vec::new();
    let mut overlays = Vec::new();
    let available_labels = FLASH_LABEL_ALPHABET
        .chars()
        .filter(|label| !is_continuation(*label));
    for (flash_match, label) in matches.iter().zip(available_labels) {
        let target = buffer.anchor_after(flash_match.range.start);
        let label_position = buffer.anchor_after(flash_match.range.end);
        let covered_text_range = buffer
            .chars_at(flash_match.range.end)
            .next()
            .filter(|character| *character != '\n')
            .map(|character| {
                label_position..buffer.anchor_before(flash_match.range.end + character.len_utf8())
            });

        labels.push(FlashLabel { label, target });
        overlays.push(NavigationTargetOverlay {
            target_range: label_position..label_position,
            label: NavigationOverlayLabel {
                text: label.to_string().into(),
                text_color: label_color,
                x_offset: px(0.0),
                scale_factor: 1.0,
            },
            covered_text_range,
        });
    }
    (labels, overlays)
}

#[cfg(test)]
mod test {
    use gpui::KeyBinding;

    use super::{FlashJump, FlashJumpBackward};
    use crate::{state::Mode, test::VimTestContext};

    fn bind_flash(cx: &mut VimTestContext) {
        cx.update(|_, cx| {
            cx.bind_keys([
                KeyBinding::new(
                    "s",
                    FlashJump,
                    Some("vim_mode == normal || vim_mode == visual"),
                ),
                KeyBinding::new("S", FlashJumpBackward, Some("vim_mode == normal")),
                KeyBinding::new("z", FlashJump, Some("vim_mode == operator")),
            ])
        });
    }

    #[gpui::test]
    async fn test_flash_jumps_to_labeled_match(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        bind_flash(&mut cx);
        cx.set_state("ˇfoo bar foo baz", Mode::Normal);

        // The match under the cursor is skipped, and `o` can't be a label
        // because it continues the pattern, so the first label is `a`.
        cx.simulate_keystrokes("s f o a");

        cx.assert_state("foo bar ˇfoo baz", Mode::Normal);
        assert_eq!(cx.active_operator(), None);
    }

    #[gpui::test]
    async fn test_flash_labels_nearest_match_first(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        bind_flash(&mut cx);
        cx.set_state("ba xˇx bc bd", Mode::Normal);

        // `a`, `c` and `d` continue the pattern, so the labels are `s` for the
        // nearest match ("bc") and `f` for the next nearest ("ba").
        cx.simulate_keystrokes("s b f");

        cx.assert_state("ˇba xx bc bd", Mode::Normal);
    }

    #[gpui::test]
    async fn test_flash_enter_jumps_to_nearest_match(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        bind_flash(&mut cx);
        cx.set_state("ˇone two three two", Mode::Normal);

        cx.simulate_keystrokes("s t w enter");

        cx.assert_state("one ˇtwo three two", Mode::Normal);
        assert_eq!(cx.active_operator(), None);
    }

    #[gpui::test]
    async fn test_flash_cancels_on_escape(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        bind_flash(&mut cx);
        cx.set_state("ˇfoo bar foo", Mode::Normal);

        cx.simulate_keystrokes("s f escape");

        cx.assert_state("ˇfoo bar foo", Mode::Normal);
        assert_eq!(cx.active_operator(), None);
    }

    #[gpui::test]
    async fn test_flash_cancels_when_nothing_matches(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        bind_flash(&mut cx);
        cx.set_state("ˇfoo bar foo", Mode::Normal);

        cx.simulate_keystrokes("s q");

        cx.assert_state("ˇfoo bar foo", Mode::Normal);
        assert_eq!(cx.active_operator(), None);
    }

    #[gpui::test]
    async fn test_flash_backspace_shortens_pattern(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        bind_flash(&mut cx);
        cx.set_state("ˇfoo bar baz", Mode::Normal);

        cx.simulate_keystrokes("s b a z backspace backspace");
        cx.simulate_keystrokes("enter");

        cx.assert_state("foo ˇbar baz", Mode::Normal);
    }

    #[gpui::test]
    async fn test_flash_backward_only_labels_earlier_matches(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        bind_flash(&mut cx);
        cx.set_state("foo bar ˇfoo foo", Mode::Normal);

        cx.simulate_keystrokes("shift-s f o a");

        cx.assert_state("ˇfoo bar foo foo", Mode::Normal);
    }

    #[gpui::test]
    async fn test_flash_as_operator_motion(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        bind_flash(&mut cx);
        cx.set_state("ˇfoo bar baz", Mode::Normal);

        // `bar` is nearest so it gets the first free label, `s`.
        cx.simulate_keystrokes("d z b s");

        cx.assert_state("ˇbar baz", Mode::Normal);
    }

    #[gpui::test]
    async fn test_flash_extends_visual_selection(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        bind_flash(&mut cx);
        cx.set_state("ˇfoo bar baz", Mode::Normal);

        cx.simulate_keystrokes("v s b s");

        cx.assert_state("«foo bˇ»ar baz", Mode::Visual);
    }
}
