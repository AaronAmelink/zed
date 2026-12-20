use std::time::Duration;

use editor::{Editor, EditorEvent};
use file_icons::FileIcons;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, Hsla, Render, Subscription, Task, Window,
    relative,
};
use language::Point;
use project::{Project, ProjectPath, git_store::GitStoreEvent};
use time::{OffsetDateTime, UtcOffset};
use workspace::{
    HideStatusItem, StatusItemView, Workspace,
    item::ItemHandle,
    statusline_segments::{
        SegmentTone, StatuslineSegment, StatuslineSegmentHandle, build_statusline_segments,
    },
    ui::{Tooltip, prelude::*},
};

use crate::mode_indicator::{ModeIndicator, ModeSegment};

// Powerline glyphs from the Nerd Font private use area, as lualine draws them.
const LEFT_SECTION_SEPARATOR: &str = "\u{e0b0}";
const RIGHT_SECTION_SEPARATOR: &str = "\u{e0b2}";
const BRANCH_GLYPH: &str = "\u{e0a0}";
const CLOCK_GLYPH: &str = "\u{f017}";

/// Creates the two halves of the lualine-style statusline: mode, branch and
/// file on the left; diagnostics, progress, location and clock on the right.
pub fn statusline_items(
    workspace: &Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> (Entity<StatuslineLeft>, Entity<StatuslineRight>) {
    let mode_indicator = cx.new(|cx| ModeIndicator::new(window, cx));
    let project = workspace.project().clone();
    let left = cx.new(|cx| StatuslineLeft::new(mode_indicator.clone(), project.clone(), cx));
    let segments = build_statusline_segments(workspace, window, cx);
    let right = cx.new(|cx| StatuslineRight::new(mode_indicator, project, segments, cx));
    (left, right)
}

struct Section {
    content: AnyElement,
    background: Hsla,
}

struct SectionColors {
    mode_foreground: Hsla,
    mode_background: Hsla,
    inner_background: Hsla,
    outer_background: Hsla,
}

impl SectionColors {
    fn new(mode: Option<&ModeSegment>, cx: &App) -> Self {
        let colors = cx.theme().colors();
        let (mode_foreground, mode_background) = match mode {
            Some(mode) if mode.background != gpui::transparent_black() => {
                (mode.foreground, mode.background)
            }
            _ => (colors.editor_background, colors.text_accent),
        };
        Self {
            mode_foreground,
            mode_background,
            inner_background: colors.element_active,
            outer_background: colors.status_bar_background,
        }
    }
}

fn mode_segment(mode_indicator: &Entity<ModeIndicator>, cx: &mut App) -> Option<ModeSegment> {
    mode_indicator.update(cx, |mode_indicator, cx| mode_indicator.mode_segment(cx))
}

fn section_label(text: impl Into<SharedString>, color: Hsla) -> Label {
    Label::new(text)
        .size(LabelSize::Small)
        .color(Color::Custom(color))
}

fn segment_color(tone: SegmentTone, cx: &App) -> Hsla {
    let colors = cx.theme().colors();
    let status_colors = cx.theme().status();
    match tone {
        SegmentTone::Dim => colors.text_muted,
        SegmentTone::Normal => colors.text,
        SegmentTone::Active => colors.text_accent,
        SegmentTone::Attention => status_colors.warning,
        SegmentTone::Error => status_colors.error,
    }
}

fn render_segment(index: usize, segment: StatuslineSegment, cx: &App) -> Section {
    let color = segment_color(segment.tone, cx);
    let StatuslineSegment {
        text,
        tooltip,
        on_click,
        ..
    } = segment;
    let content = h_flex()
        .id(("statusline-segment", index))
        .child(section_label(text, color))
        .when_some(on_click, |element, on_click| {
            element
                .cursor_pointer()
                .on_click(move |_, window, cx| on_click(window, cx))
        })
        .when_some(tooltip, |element, tooltip| {
            element.tooltip(Tooltip::text(tooltip))
        })
        .into_any_element();
    Section {
        content,
        background: cx.theme().colors().element_background,
    }
}

fn render_section(section: Section) -> AnyElement {
    h_flex()
        .h_full()
        .px_2()
        .gap_1()
        .bg(section.background)
        .child(section.content)
        .into_any_element()
}

/// A powerline triangle whose height matches the statusline, so neighboring
/// sections appear to point into each other.
fn render_separator(glyph: &'static str, foreground: Hsla, background: Hsla) -> AnyElement {
    div()
        .h_full()
        .flex()
        .items_center()
        .bg(background)
        .text_color(foreground)
        .text_size(ButtonSize::Default.rems())
        .line_height(relative(1.))
        .child(glyph)
        .into_any_element()
}

fn render_left_sections(sections: Vec<Section>, trailing_background: Hsla) -> AnyElement {
    let mut row = h_flex().h(ButtonSize::Default.rems());
    let mut sections = sections.into_iter().peekable();
    while let Some(section) = sections.next() {
        let next_background = sections
            .peek()
            .map_or(trailing_background, |next| next.background);
        let background = section.background;
        row = row.child(render_section(section)).child(render_separator(
            LEFT_SECTION_SEPARATOR,
            background,
            next_background,
        ));
    }
    row.into_any_element()
}

fn render_right_sections(sections: Vec<Section>, leading_background: Hsla) -> AnyElement {
    let mut row = h_flex().h(ButtonSize::Default.rems());
    let mut previous_background = leading_background;
    for section in sections {
        let background = section.background;
        row = row
            .child(render_separator(
                RIGHT_SECTION_SEPARATOR,
                background,
                previous_background,
            ))
            .child(render_section(section));
        previous_background = background;
    }
    row.into_any_element()
}

pub struct StatuslineLeft {
    mode_indicator: Entity<ModeIndicator>,
    project: Entity<Project>,
    active_file: Option<ProjectPath>,
    _subscriptions: Vec<Subscription>,
}

impl StatuslineLeft {
    fn new(
        mode_indicator: Entity<ModeIndicator>,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Self {
        let git_store = project.read(cx).git_store().clone();
        let subscriptions = vec![
            cx.observe(&mode_indicator, |_, _, cx| cx.notify()),
            cx.subscribe(&git_store, |_, _, event, cx| match event {
                GitStoreEvent::ActiveRepositoryChanged(_)
                | GitStoreEvent::RepositoryUpdated(_, _, true) => cx.notify(),
                _ => {}
            }),
        ];
        Self {
            mode_indicator,
            project,
            active_file: None,
            _subscriptions: subscriptions,
        }
    }

    fn branch_name(&self, cx: &App) -> Option<SharedString> {
        let repository = self.project.read(cx).active_repository(cx)?;
        let repository = repository.read(cx);
        let name = repository.branch.as_ref()?.name().to_string();
        Some(name.into())
    }
}

impl Render for StatuslineLeft {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = mode_segment(&self.mode_indicator, cx);
        let colors = SectionColors::new(mode.as_ref(), cx);
        let text_color = cx.theme().colors().text;
        let muted_color = cx.theme().colors().text_muted;

        let mut sections = Vec::new();
        let mut pending = None;
        if let Some(mode) = mode {
            pending = Some(mode.pending).filter(|pending| !pending.is_empty());
            if let Some(mode_label) = mode.mode {
                sections.push(Section {
                    content: section_label(mode_label.to_uppercase(), colors.mode_foreground)
                        .weight(FontWeight::BOLD)
                        .into_any_element(),
                    background: colors.mode_background,
                });
            }
        }
        if let Some(branch) = self.branch_name(cx) {
            sections.push(Section {
                content: section_label(format!("{BRANCH_GLYPH} {branch}"), colors.mode_background)
                    .into_any_element(),
                background: colors.inner_background,
            });
        }

        let file = self.active_file.as_ref().map(|project_path| {
            let path = project_path.path.as_std_path();
            let name = project_path.path.file_name().map_or_else(
                || project_path.path.as_unix_str().to_string(),
                str::to_string,
            );
            (FileIcons::get_icon(path, cx), name)
        });

        h_flex()
            .h(ButtonSize::Default.rems())
            .child(render_left_sections(sections, colors.outer_background))
            .when_some(file, |row, (icon, name)| {
                row.child(
                    h_flex()
                        .px_2()
                        .gap_1()
                        .children(icon.map(|icon| Icon::from_path(icon).size(IconSize::Small)))
                        .child(section_label(name, text_color)),
                )
            })
            .when_some(pending, |row, pending| {
                row.child(section_label(pending, muted_color))
            })
    }
}

impl StatusItemView for StatuslineLeft {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_file = active_pane_item.and_then(|item| item.project_path(cx));
        cx.notify();
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // Replaces the other status items rather than sitting alongside them.
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CursorLocation {
    line: u32,
    column: u32,
    line_count: u32,
}

impl CursorLocation {
    /// Mirrors lualine's `progress` component.
    fn progress(&self) -> String {
        if self.line == 1 {
            "Top".to_string()
        } else if self.line == self.line_count {
            "Bot".to_string()
        } else {
            format!("{}%", self.line * 100 / self.line_count.max(1))
        }
    }
}

pub struct StatuslineRight {
    mode_indicator: Entity<ModeIndicator>,
    project: Entity<Project>,
    active_file: Option<ProjectPath>,
    cursor: Option<CursorLocation>,
    segments: Vec<StatuslineSegmentHandle>,
    clock: SharedString,
    _observe_active_editor: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
    _clock_task: Task<()>,
}

impl StatuslineRight {
    fn new(
        mode_indicator: Entity<ModeIndicator>,
        project: Entity<Project>,
        segments: Vec<StatuslineSegmentHandle>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![
            cx.observe(&mode_indicator, |_, _, cx| cx.notify()),
            cx.subscribe(&project, |_, _, event, cx| {
                if let project::Event::DiagnosticsUpdated { .. } = event {
                    cx.notify();
                }
            }),
        ];
        let this = cx.weak_entity();
        for segment in &segments {
            let this = this.clone();
            subscriptions.push(segment.observe(
                move |cx| {
                    this.update(cx, |_, cx| cx.notify()).ok();
                },
                cx,
            ));
        }
        let clock_task = cx.spawn(async move |this, cx| {
            loop {
                let now = local_now();
                let until_next_minute = 60 - u64::from(now.second());
                cx.background_executor()
                    .timer(Duration::from_secs(until_next_minute))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        this.clock = format_clock(local_now());
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            mode_indicator,
            project,
            active_file: None,
            cursor: None,
            segments,
            clock: format_clock(local_now()),
            _observe_active_editor: None,
            _subscriptions: subscriptions,
            _clock_task: clock_task,
        }
    }

    fn update_cursor(&mut self, editor: &Entity<Editor>, cx: &mut Context<Self>) {
        let cursor = editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let buffer = snapshot.buffer_snapshot();
            let head = editor.selections.newest::<Point>(&snapshot).head();
            let line_start = Point::new(head.row, 0);
            let column = buffer
                .text_for_range(line_start..head)
                .flat_map(str::chars)
                .count() as u32;
            CursorLocation {
                line: head.row + 1,
                column: column + 1,
                line_count: buffer.max_point().row + 1,
            }
        });
        if self.cursor != Some(cursor) {
            self.cursor = Some(cursor);
            cx.notify();
        }
    }
}

fn local_now() -> OffsetDateTime {
    let offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    OffsetDateTime::now_utc().to_offset(offset)
}

fn format_clock(time: OffsetDateTime) -> SharedString {
    format!("{:02}:{:02}", time.hour(), time.minute()).into()
}

impl Render for StatuslineRight {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = mode_segment(&self.mode_indicator, cx);
        let colors = SectionColors::new(mode.as_ref(), cx);
        let status_colors = cx.theme().status();
        let (error_color, warning_color) = (status_colors.error, status_colors.warning);

        let diagnostics = self
            .active_file
            .as_ref()
            .map(|path| self.project.read(cx).diagnostic_summary_for_path(path, cx))
            .unwrap_or_default();

        let mut sections = Vec::new();
        for (index, segment) in self.segments.iter().enumerate() {
            if let Some(segment) = segment.segment(cx) {
                sections.push(render_segment(index, segment, cx));
            }
        }
        if let Some(cursor) = self.cursor {
            sections.push(Section {
                content: section_label(
                    format!("{}  {}:{}", cursor.progress(), cursor.line, cursor.column),
                    colors.mode_background,
                )
                .into_any_element(),
                background: colors.inner_background,
            });
        }
        sections.push(Section {
            content: section_label(
                format!("{CLOCK_GLYPH} {}", self.clock),
                colors.mode_foreground,
            )
            .into_any_element(),
            background: colors.mode_background,
        });

        h_flex()
            .h(ButtonSize::Default.rems())
            .gap_2()
            .when(diagnostics.error_count > 0, |row| {
                row.child(
                    h_flex()
                        .gap_0p5()
                        .child(
                            Icon::new(IconName::XCircle)
                                .size(IconSize::Small)
                                .color(Color::Error),
                        )
                        .child(section_label(
                            diagnostics.error_count.to_string(),
                            error_color,
                        )),
                )
            })
            .when(diagnostics.warning_count > 0, |row| {
                row.child(
                    h_flex()
                        .gap_0p5()
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Warning),
                        )
                        .child(section_label(
                            diagnostics.warning_count.to_string(),
                            warning_color,
                        )),
                )
            })
            .child(render_right_sections(sections, colors.outer_background))
    }
}

impl StatusItemView for StatuslineRight {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_file = active_pane_item.and_then(|item| item.project_path(cx));
        if let Some(editor) = active_pane_item.and_then(|item| item.act_as::<Editor>(cx)) {
            self._observe_active_editor =
                Some(
                    cx.subscribe_in(&editor, window, |this, editor, event, _, cx| match event {
                        EditorEvent::SelectionsChanged { .. } | EditorEvent::BufferEdited => {
                            this.update_cursor(editor, cx)
                        }
                        _ => {}
                    }),
                );
            self.update_cursor(&editor, cx);
        } else {
            self._observe_active_editor = None;
            self.cursor = None;
        }
        cx.notify();
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}
