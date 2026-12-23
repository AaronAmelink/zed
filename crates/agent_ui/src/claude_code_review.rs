use crate::agent_diff::{AgentDiff, AgentDiffPane, ReviewSource};
use action_log::ActionLog;
use agent::{OpenLocation, OpenLocationsMeta};
use anyhow::{Context as _, Result};
use collections::HashMap;
use gpui::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Context, Entity, Global, Subscription, Task,
    WeakEntity,
};
use language::Buffer;
use project::{Project, ProjectItem as _, ProjectPath};
use std::path::{Path, PathBuf};
use text::Rope;
use ui::Color;
use util::{ResultExt as _, paths::PathStyle};
use workspace::{
    Workspace,
    pending_edits::{PendingEditIndicator, register_pending_edits_provider},
    statusline_segments::{
        SegmentTone, StatuslineSegment, StatuslineSegmentHandle, register_statusline_segment,
    },
};

const PENDING_EDITS_PROVIDER_ID: &str = "claude_code";

pub(crate) fn init(cx: &mut App) {
    register_pending_edits_provider(
        PENDING_EDITS_PROVIDER_ID,
        |project_path, cx| {
            let reviews = ClaudeCodeReviews::try_global(cx)?;
            reviews
                .read(cx)
                .has_pending_edits(project_path, cx)
                .then(|| PendingEditIndicator {
                    color: Color::Created,
                    tooltip: "Unreviewed Claude Code edits".into(),
                })
        },
        cx,
    );

    register_statusline_segment(
        |_, _, cx| {
            let workspace = cx.weak_entity();
            let segment = cx.new(|cx| ClaudeReviewSegment::new(workspace, cx));
            Some(StatuslineSegmentHandle::new(segment, |segment, cx| {
                segment.segment(cx)
            }))
        },
        cx,
    );
}

/// The state of a file before Claude Code's tool call rewrote it.
#[derive(Clone)]
pub(crate) enum Baseline {
    Existing(Rope),
    New,
}

struct ReviewEntry {
    workspace: WeakEntity<Workspace>,
    action_log: Entity<ActionLog>,
    baselines: HashMap<PathBuf, Baseline>,
    _subscription: Subscription,
}

/// One action log per workspace holding the edits Claude Code made there.
#[derive(Default)]
pub(crate) struct ClaudeCodeReviews {
    entries: Vec<ReviewEntry>,
}

struct GlobalClaudeCodeReviews(Entity<ClaudeCodeReviews>);

impl Global for GlobalClaudeCodeReviews {}

impl ClaudeCodeReviews {
    pub(crate) fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<GlobalClaudeCodeReviews>() {
            return global.0.clone();
        }
        let entity = cx.new(|_| Self::default());
        cx.set_global(GlobalClaudeCodeReviews(entity.clone()));
        entity
    }

    fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalClaudeCodeReviews>()
            .map(|global| global.0.clone())
    }

    fn entry_mut(&mut self, workspace: &WeakEntity<Workspace>) -> Option<&mut ReviewEntry> {
        self.entries
            .iter_mut()
            .find(|entry| entry.workspace == *workspace)
    }

    fn action_log_for(&self, workspace: &WeakEntity<Workspace>) -> Option<Entity<ActionLog>> {
        self.entries
            .iter()
            .find(|entry| entry.workspace == *workspace)
            .map(|entry| entry.action_log.clone())
    }

    /// Returns the workspace's action log, and whether this call created it.
    fn ensure(&mut self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) -> (Entity<ActionLog>, bool) {
        self.entries
            .retain(|entry| entry.workspace.upgrade().is_some());
        let weak_workspace = workspace.downgrade();
        if let Some(action_log) = self.action_log_for(&weak_workspace) {
            return (action_log, false);
        }

        let project = workspace.read(cx).project().clone();
        let action_log = cx.new(|_| ActionLog::new(project));
        let subscription = cx.observe(&action_log, {
            let workspace = weak_workspace.clone();
            move |_, _, cx| {
                cx.notify();
                let workspace = workspace.clone();
                cx.defer(move |cx| {
                    workspace
                        .update(cx, |workspace, cx| workspace.notify_pending_edits_changed(cx))
                        .log_err();
                });
            }
        });
        self.entries.push(ReviewEntry {
            workspace: weak_workspace,
            action_log: action_log.clone(),
            baselines: HashMap::default(),
            _subscription: subscription,
        });
        (action_log, true)
    }

    fn has_pending_edits(&self, project_path: &ProjectPath, cx: &App) -> bool {
        self.entries.iter().any(|entry| {
            entry
                .action_log
                .read(cx)
                .changed_buffers(cx)
                .any(|(buffer, _)| buffer.read(cx).project_path(cx).as_ref() == Some(project_path))
        })
    }

    fn unreviewed_count(&self, workspace: &WeakEntity<Workspace>, cx: &App) -> usize {
        self.action_log_for(workspace)
            .map_or(0, |action_log| action_log.read(cx).changed_buffers(cx).count())
    }

    fn set_baseline(&mut self, workspace: &WeakEntity<Workspace>, path: PathBuf, baseline: Baseline) {
        if let Some(entry) = self.entry_mut(workspace) {
            entry.baselines.insert(path, baseline);
        }
    }

    fn take_baseline(&mut self, workspace: &WeakEntity<Workspace>, path: &Path) -> Option<Baseline> {
        self.entry_mut(workspace)?.baselines.remove(path)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeHookPhase {
    Pre,
    Post,
}

impl ClaudeHookPhase {
    pub fn from_event_name(name: &str) -> Option<Self> {
        match name {
            "PreToolUse" => Some(Self::Pre),
            "PostToolUse" => Some(Self::Post),
            _ => None,
        }
    }
}

/// Handles Claude Code's `PreToolUse` and `PostToolUse` hooks for a file edit.
/// The task finishes once the baseline or the edit is recorded, which is when
/// the hook may return.
pub fn handle_hook(
    workspace: Entity<Workspace>,
    window: AnyWindowHandle,
    phase: ClaudeHookPhase,
    abs_path: PathBuf,
    cx: &mut App,
) -> Task<Result<String>> {
    let project = workspace.read(cx).project().clone();
    let reviews = ClaudeCodeReviews::global(cx);
    let (action_log, is_new) = reviews.update(cx, |reviews, cx| reviews.ensure(&workspace, cx));
    if is_new {
        let weak_workspace = workspace.downgrade();
        let action_log = action_log.clone();
        window
            .update(cx, move |_, window, cx| {
                AgentDiff::set_claude_code_log(&weak_workspace, action_log, window, cx)
            })
            .log_err();
    }

    let weak_workspace = workspace.downgrade();
    cx.spawn(async move |cx| match phase {
        ClaudeHookPhase::Pre => {
            let baseline = record_baseline(&project, &action_log, &abs_path, cx).await?;
            let Some(baseline) = baseline else {
                return Ok(format!(
                    "{} has unsaved changes in Zed, so its edit is not tracked",
                    abs_path.display()
                ));
            };
            reviews.update(cx, |reviews, _| {
                reviews.set_baseline(&weak_workspace, abs_path.clone(), baseline)
            });
            Ok(format!("recorded the baseline of {}", abs_path.display()))
        }
        ClaudeHookPhase::Post => {
            let baseline = reviews.update(cx, |reviews, _| {
                reviews.take_baseline(&weak_workspace, &abs_path)
            });
            record_edit(&project, &action_log, &abs_path, baseline, cx).await
        }
    })
}

async fn open_project_buffer(
    project: &Entity<Project>,
    abs_path: &Path,
    cx: &mut AsyncApp,
) -> Result<Entity<Buffer>> {
    let open_task = project.update(cx, |project, cx| {
        let project_path = project.find_project_path(abs_path, cx)?;
        Some(project.open_buffer(project_path, cx))
    });
    open_task
        .with_context(|| format!("{} is outside the project", abs_path.display()))?
        .await
}

/// Reloads a clean buffer from disk through the project, which also works when
/// the file is on a remote machine.
async fn reload_buffer_from_disk(
    project: &Entity<Project>,
    buffer: &Entity<Buffer>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let reload = project.update(cx, |project, cx| {
        let mut buffers = collections::HashSet::default();
        buffers.insert(buffer.clone());
        project.reload_buffers(buffers, false, cx)
    });
    reload.await?;
    Ok(())
}

/// Takes the content Claude Code is about to edit as the baseline. Returns
/// `None` when the buffer has unsaved changes, because the file on disk is
/// then not what the user sees.
async fn record_baseline(
    project: &Entity<Project>,
    action_log: &Entity<ActionLog>,
    abs_path: &Path,
    cx: &mut AsyncApp,
) -> Result<Option<Baseline>> {
    let buffer = open_project_buffer(project, abs_path, cx).await?;
    let exists = buffer.read_with(cx, |buffer, _| {
        buffer
            .file()
            .is_some_and(|file| file.disk_state().exists())
    });
    if !exists {
        action_log.update(cx, |action_log, cx| {
            action_log.buffer_created(buffer.clone(), cx)
        });
        return Ok(Some(Baseline::New));
    }
    if buffer.read_with(cx, |buffer, _| buffer.is_dirty()) {
        return Ok(None);
    }

    reload_buffer_from_disk(project, &buffer, cx).await.log_err();
    let text = buffer.read_with(cx, |buffer, _| buffer.as_rope().clone());
    Ok(Some(Baseline::Existing(text)))
}

/// Brings the buffer in line with the file Claude Code wrote and records the
/// difference as an agent edit. The buffer is edited and reported to the
/// action log in one effect cycle so that the log does not attribute the
/// change to the user.
async fn record_edit(
    project: &Entity<Project>,
    action_log: &Entity<ActionLog>,
    abs_path: &Path,
    baseline: Option<Baseline>,
    cx: &mut AsyncApp,
) -> Result<String> {
    let Some(baseline) = baseline else {
        return Ok(format!(
            "no baseline for {}, so its edit is not tracked",
            abs_path.display()
        ));
    };
    let buffer = open_project_buffer(project, abs_path, cx).await?;
    if matches!(baseline, Baseline::Existing(_))
        && buffer.read_with(cx, |buffer, _| buffer.is_dirty())
    {
        return Ok(format!(
            "{} was edited in Zed during the tool call, so its edit is not tracked",
            abs_path.display()
        ));
    }

    let base_text = match baseline {
        Baseline::Existing(text) => Some(text),
        Baseline::New => None,
    };
    if project.read_with(cx, |project, _| project.is_local()) {
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        let new_text = fs
            .load(abs_path)
            .await
            .with_context(|| format!("could not read {}", abs_path.display()))?;
        let diff = buffer
            .read_with(cx, |buffer, cx| buffer.diff(new_text, cx))
            .await;
        cx.update(|cx| {
            buffer.update(cx, |buffer, cx| {
                buffer.apply_diff(diff, cx);
                let mtime = buffer.file().and_then(|file| file.disk_state().mtime());
                buffer.did_reload(buffer.version(), buffer.line_ending(), mtime, cx);
            });
            action_log.update(cx, |action_log, cx| {
                action_log.buffer_edited_from_disk(buffer.clone(), base_text, cx)
            });
        });
    } else {
        // The file lives on the remote machine, which this process cannot read
        // directly, so the project reloads the buffer through the remote server.
        reload_buffer_from_disk(project, &buffer, cx)
            .await
            .with_context(|| format!("could not reload {}", abs_path.display()))?;
        action_log.update(cx, |action_log, cx| {
            action_log.buffer_edited_from_disk(buffer.clone(), base_text, cx)
        });
    }
    Ok(format!("recorded the edit of {}", abs_path.display()))
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocationRequest {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
}

#[derive(Debug, Default, PartialEq)]
pub struct OpenOutcome {
    pub opened: Vec<String>,
    pub skipped: Vec<(String, String)>,
}

/// Resolves a path given to `open-locations`. Relative paths are tried against
/// the directory the command ran in, then against each worktree root.
pub fn resolve_location_path(
    raw: &str,
    cwd: &Path,
    worktree_roots: &[PathBuf],
    path_style: PathStyle,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let path = Path::new(raw);
    if path.has_root() {
        return exists(path).then(|| path.to_path_buf());
    }
    std::iter::once(cwd)
        .chain(worktree_roots.iter().map(PathBuf::as_path))
        .map(|root| path_style.join(root, path))
        .find(|candidate| exists(candidate))
}

/// Opens the requested locations as one multibuffer in the workspace, through
/// the same path as the native agent's `open_locations` tool.
pub fn open_locations(
    workspace: Entity<Workspace>,
    window: AnyWindowHandle,
    cwd: &Path,
    title: String,
    requested: Vec<LocationRequest>,
    cx: &mut App,
) -> OpenOutcome {
    let project = workspace.read(cx).project().clone();
    let path_style = project.read(cx).path_style(cx);
    let worktree_roots = project
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
        .collect::<Vec<_>>();
    let is_project_file = |path: &Path| {
        let project = project.read(cx);
        project
            .find_project_path(path, cx)
            .and_then(|project_path| project.entry_for_path(&project_path, cx))
            .is_some_and(|entry| entry.is_file())
    };

    let mut outcome = OpenOutcome::default();
    let mut locations = Vec::new();
    for request in requested {
        let label = format!("{}:{}-{}", request.path, request.start_line, request.end_line);
        match resolve_location_path(
            &request.path,
            cwd,
            &worktree_roots,
            path_style,
            &is_project_file,
        ) {
            Some(abs_path) => {
                locations.push(OpenLocation {
                    abs_path,
                    start_line: request.start_line,
                    end_line: request.end_line,
                    label: None,
                });
                outcome.opened.push(label);
            }
            None => outcome
                .skipped
                .push((label, "not a file in the project".to_string())),
        }
    }
    if locations.is_empty() {
        return outcome;
    }

    let weak_workspace = workspace.downgrade();
    let meta = OpenLocationsMeta { title, locations };
    let opened_window = window.update(cx, move |_, window, cx| {
        crate::open_locations::open_in_multibuffer(&weak_workspace, meta, window, cx)
    });
    if let Err(error) = opened_window {
        let reason = format!("the window is gone ({error})");
        outcome
            .skipped
            .extend(outcome.opened.drain(..).map(|label| (label, reason.clone())));
    }
    outcome
}

struct ClaudeReviewSegment {
    workspace: WeakEntity<Workspace>,
    _subscription: Subscription,
}

impl ClaudeReviewSegment {
    fn new(workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        let reviews = ClaudeCodeReviews::global(cx);
        let subscription = cx.observe(&reviews, |_, _, cx| cx.notify());
        Self {
            workspace,
            _subscription: subscription,
        }
    }

    fn segment(&self, cx: &App) -> Option<StatuslineSegment> {
        let reviews = ClaudeCodeReviews::try_global(cx)?;
        let count = reviews.read(cx).unreviewed_count(&self.workspace, cx);
        if count == 0 {
            return None;
        }
        let action_log = reviews.read(cx).action_log_for(&self.workspace)?;
        let workspace = self.workspace.clone();
        Some(
            StatuslineSegment::new(
                format!("Claude {count} to review"),
                SegmentTone::Attention,
            )
            .tooltip("Review Claude Code's edits")
            .on_click(move |window, cx| {
                AgentDiffPane::deploy_source(
                    ReviewSource::ClaudeCode(action_log.clone()),
                    workspace.clone(),
                    window,
                    cx,
                )
                .log_err();
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use action_log::DiffStats;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use language::Point;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    async fn open_buffer(
        project: &Entity<Project>,
        path: &str,
        cx: &mut TestAppContext,
    ) -> Entity<Buffer> {
        let project_path = project
            .read_with(cx, |project, cx| project.find_project_path(path, cx))
            .unwrap();
        project
            .update(cx, |project, cx| project.open_buffer(project_path, cx))
            .await
            .unwrap()
    }

    fn diff_stats(action_log: &Entity<ActionLog>, cx: &TestAppContext) -> DiffStats {
        cx.read(|cx| action_log.read(cx).diff_stats(cx))
    }

    #[test]
    fn test_hook_phase_from_event_name() {
        assert_eq!(
            ClaudeHookPhase::from_event_name("PreToolUse"),
            Some(ClaudeHookPhase::Pre)
        );
        assert_eq!(
            ClaudeHookPhase::from_event_name("PostToolUse"),
            Some(ClaudeHookPhase::Post)
        );
        assert_eq!(ClaudeHookPhase::from_event_name("Stop"), None);
    }

    #[test]
    fn test_resolve_location_path() {
        let existing = [PathBuf::from("/repo/src/a.rs"), PathBuf::from("/other/b.rs")];
        let exists = |path: &Path| existing.iter().any(|candidate| candidate == path);
        let roots = [PathBuf::from("/other"), PathBuf::from("/repo")];

        assert_eq!(
            resolve_location_path(
                "src/a.rs",
                Path::new("/repo"),
                &roots,
                PathStyle::Unix,
                &exists
            ),
            Some(PathBuf::from("/repo/src/a.rs"))
        );
        assert_eq!(
            resolve_location_path(
                "b.rs",
                Path::new("/repo/src"),
                &roots,
                PathStyle::Unix,
                &exists
            ),
            Some(PathBuf::from("/other/b.rs"))
        );
        assert_eq!(
            resolve_location_path(
                "/repo/src/a.rs",
                Path::new("/elsewhere"),
                &roots,
                PathStyle::Unix,
                &exists
            ),
            Some(PathBuf::from("/repo/src/a.rs"))
        );
        assert_eq!(
            resolve_location_path(
                "missing.rs",
                Path::new("/repo"),
                &roots,
                PathStyle::Unix,
                &exists
            ),
            None
        );
    }

    #[test]
    fn test_resolve_location_path_joins_with_the_project_path_style() {
        let expected = PathBuf::from(r"C:\repo\a.rs");
        assert_eq!(
            resolve_location_path(
                "a.rs",
                Path::new(r"C:\repo"),
                &[],
                PathStyle::Windows,
                &|path: &Path| path == expected,
            ),
            Some(expected.clone())
        );
    }

    #[gpui::test]
    async fn test_claude_edit_is_recorded_as_reviewable_change(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/dir"), json!({"file.txt": "one\ntwo\nthree\n"}))
            .await;
        let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let mut async_cx = cx.to_async();
        let file_path = Path::new(path!("/dir/file.txt"));

        let baseline = record_baseline(&project, &action_log, file_path, &mut async_cx)
            .await
            .unwrap();
        assert!(matches!(baseline, Some(Baseline::Existing(_))));
        cx.run_until_parked();
        assert_eq!(diff_stats(&action_log, cx), DiffStats::default());

        fs.insert_file(path!("/dir/file.txt"), b"one\nTWO\nthree\n".to_vec())
            .await;
        record_edit(&project, &action_log, file_path, baseline, &mut async_cx)
            .await
            .unwrap();
        cx.run_until_parked();

        assert_eq!(
            diff_stats(&action_log, cx),
            DiffStats {
                lines_added: 1,
                lines_removed: 1
            }
        );
        let buffer = open_buffer(&project, "dir/file.txt", cx).await;
        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.text()),
            "one\nTWO\nthree\n"
        );
        assert!(!buffer.read_with(cx, |buffer, _| buffer.is_dirty()));
    }

    #[gpui::test]
    async fn test_user_edits_after_claude_edit_are_not_attributed_to_claude(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/dir"), json!({"file.txt": "one\ntwo\nthree\n"}))
            .await;
        let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let mut async_cx = cx.to_async();
        let file_path = Path::new(path!("/dir/file.txt"));

        let baseline = record_baseline(&project, &action_log, file_path, &mut async_cx)
            .await
            .unwrap();
        fs.insert_file(path!("/dir/file.txt"), b"one\nTWO\nthree\n".to_vec())
            .await;
        record_edit(&project, &action_log, file_path, baseline, &mut async_cx)
            .await
            .unwrap();
        cx.run_until_parked();

        let buffer = open_buffer(&project, "dir/file.txt", cx).await;
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(Point::new(2, 0)..Point::new(2, 5), "THREE")], None, cx)
        });
        cx.run_until_parked();

        assert_eq!(
            diff_stats(&action_log, cx),
            DiffStats {
                lines_added: 1,
                lines_removed: 1
            }
        );
    }

    #[gpui::test]
    async fn test_user_edits_before_claude_edit_are_not_attributed_to_claude(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/dir"), json!({"file.txt": "one\ntwo\nthree\n"}))
            .await;
        let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let mut async_cx = cx.to_async();
        let file_path = Path::new(path!("/dir/file.txt"));

        let buffer = open_buffer(&project, "dir/file.txt", cx).await;
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(Point::new(0, 0)..Point::new(0, 3), "ONE")], None, cx)
        });
        project
            .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
            .await
            .unwrap();

        let baseline = record_baseline(&project, &action_log, file_path, &mut async_cx)
            .await
            .unwrap();
        fs.insert_file(path!("/dir/file.txt"), b"ONE\nTWO\nthree\n".to_vec())
            .await;
        record_edit(&project, &action_log, file_path, baseline, &mut async_cx)
            .await
            .unwrap();
        cx.run_until_parked();

        assert_eq!(
            diff_stats(&action_log, cx),
            DiffStats {
                lines_added: 1,
                lines_removed: 1
            }
        );
    }

    #[gpui::test]
    async fn test_claude_created_file_is_reviewable(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/dir"), json!({"file.txt": "one\n"}))
            .await;
        let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let mut async_cx = cx.to_async();
        let file_path = Path::new(path!("/dir/new.txt"));

        let baseline = record_baseline(&project, &action_log, file_path, &mut async_cx)
            .await
            .unwrap();
        assert!(matches!(baseline, Some(Baseline::New)));

        fs.insert_file(path!("/dir/new.txt"), b"a\nb\n".to_vec())
            .await;
        record_edit(&project, &action_log, file_path, baseline, &mut async_cx)
            .await
            .unwrap();
        cx.run_until_parked();

        let changed = cx.read(|cx| action_log.read(cx).changed_buffers(cx).count());
        assert_eq!(changed, 1);
        assert_eq!(diff_stats(&action_log, cx).lines_removed, 0);
        assert!(diff_stats(&action_log, cx).lines_added > 0);
    }
}
