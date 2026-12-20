use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use editor::{Editor, MultiBuffer};
use gpui::{
    App, AppContext as _, Context, Global, KeyBinding, KeystrokeEvent, Subscription, Task,
    TaskExt as _, Window,
};
use language::Capability;
use serde::{Deserialize, Serialize};
use settings::{KeybindSource, Settings};
use util::ResultExt as _;
use workspace::{Workspace, WorkspaceSettings, with_active_or_new_workspace};

const FLUSH_INTERVAL: Duration = Duration::from_secs(30);
const FILE_NAME: &str = "keybinding_usage.json";
const NO_ACTION_NAME: &str = "zed::NoAction";
const TEXT_INPUT_ACTION_NAMES: &[&str] = &["editor::HandleInput"];

/// Serializes read-merge-write cycles on the usage file, which can be
/// triggered from several background tasks (periodic flush, quit, reset).
static FILE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct EntryKey {
    keys: String,
    action: String,
    vim_mode: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EntryStats {
    count: u64,
    first_used: DateTime<Utc>,
    last_used: DateTime<Utc>,
}

#[derive(Serialize, Deserialize)]
struct FileEntry {
    keys: String,
    action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vim_mode: Option<String>,
    count: u64,
    first_used: DateTime<Utc>,
    last_used: DateTime<Utc>,
}

#[derive(Serialize, Deserialize)]
struct UsageFile {
    tracking_since: DateTime<Utc>,
    entries: Vec<FileEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct UsageData {
    tracking_since: DateTime<Utc>,
    entries: BTreeMap<EntryKey, EntryStats>,
}

impl UsageData {
    fn new(tracking_since: DateTime<Utc>) -> Self {
        Self {
            tracking_since,
            entries: BTreeMap::new(),
        }
    }

    fn record(&mut self, key: EntryKey, now: DateTime<Utc>) {
        self.entries
            .entry(key)
            .and_modify(|stats| {
                stats.count += 1;
                stats.last_used = stats.last_used.max(now);
            })
            .or_insert(EntryStats {
                count: 1,
                first_used: now,
                last_used: now,
            });
    }

    fn merge(&mut self, other: UsageData) {
        self.tracking_since = self.tracking_since.min(other.tracking_since);
        for (key, incoming) in other.entries {
            self.entries
                .entry(key)
                .and_modify(|stats| {
                    stats.count += incoming.count;
                    stats.first_used = stats.first_used.min(incoming.first_used);
                    stats.last_used = stats.last_used.max(incoming.last_used);
                })
                .or_insert(incoming);
        }
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn from_file(file: UsageFile) -> Self {
        let mut data = Self::new(file.tracking_since);
        for entry in file.entries {
            data.merge(UsageData {
                tracking_since: file.tracking_since,
                entries: BTreeMap::from([(
                    EntryKey {
                        keys: entry.keys,
                        action: entry.action,
                        vim_mode: entry.vim_mode,
                    },
                    EntryStats {
                        count: entry.count,
                        first_used: entry.first_used,
                        last_used: entry.last_used,
                    },
                )]),
            });
        }
        data
    }

    fn to_file(&self) -> UsageFile {
        UsageFile {
            tracking_since: self.tracking_since,
            entries: self
                .entries
                .iter()
                .map(|(key, stats)| FileEntry {
                    keys: key.keys.clone(),
                    action: key.action.clone(),
                    vim_mode: key.vim_mode.clone(),
                    count: stats.count,
                    first_used: stats.first_used,
                    last_used: stats.last_used,
                })
                .collect(),
        }
    }

    /// Usage per (keys, action) with the vim mode dimension summed away.
    fn totals(&self) -> BTreeMap<(&str, &str), EntryStats> {
        let mut totals: BTreeMap<(&str, &str), EntryStats> = BTreeMap::new();
        for (key, stats) in &self.entries {
            totals
                .entry((key.keys.as_str(), key.action.as_str()))
                .and_modify(|total| {
                    total.count += stats.count;
                    total.first_used = total.first_used.min(stats.first_used);
                    total.last_used = total.last_used.max(stats.last_used);
                })
                .or_insert_with(|| stats.clone());
        }
        totals
    }
}

fn read_usage_file(path: &Path) -> Result<Option<UsageData>> {
    match std::fs::read_to_string(path) {
        Ok(contents) => {
            let file: UsageFile = serde_json::from_str(&contents)
                .with_context(|| format!("parsing {}", path.display()))?;
            Ok(Some(UsageData::from_file(file)))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn merge_into_file(path: &Path, delta: &UsageData) -> Result<()> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut merged = match read_usage_file(path) {
        Ok(existing) => existing.unwrap_or_else(|| UsageData::new(delta.tracking_since)),
        Err(error) => {
            // Keep the unreadable file around instead of overwriting it.
            let backup = path.with_extension("json.corrupt");
            std::fs::rename(path, &backup).log_err();
            log::error!("keybinding usage file was unreadable, moved aside: {error:#}");
            UsageData::new(delta.tracking_since)
        }
    };
    merged.merge(delta.clone());

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let serialized = serde_json::to_string_pretty(&merged.to_file())?;
    let temporary_path = path.with_extension("json.tmp");
    std::fs::write(&temporary_path, serialized)
        .with_context(|| format!("writing {}", temporary_path.display()))?;
    std::fs::rename(&temporary_path, path)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

fn load_merged(path: &Path, delta: &UsageData) -> Result<UsageData> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut merged = read_usage_file(path)?.unwrap_or_else(|| UsageData::new(delta.tracking_since));
    merged.merge(delta.clone());
    Ok(merged)
}

struct KeybindingUsage {
    path: PathBuf,
    unflushed: UsageData,
    flush_task: Option<Task<()>>,
    /// The keystrokes of the binding currently being typed, including any
    /// pending prefix, as seen by the interceptor before GPUI resolves them.
    sequence_in_progress: Vec<String>,
    _subscriptions: Vec<Subscription>,
}

impl Global for KeybindingUsage {}

pub fn init(cx: &mut App) {
    init_with_path(paths::data_dir().join(FILE_NAME), cx);

    cx.on_action(|_: &zed_actions::OpenKeybindingUsage, cx| {
        with_active_or_new_workspace(cx, |workspace, window, cx| {
            open_report(workspace, window, cx);
        });
    });
    cx.on_action(|_: &zed_actions::ResetKeybindingUsage, cx| reset(cx));
}

fn init_with_path(path: PathBuf, cx: &mut App) {
    // GPUI reports a keystroke to observers only once it resolves to an action
    // and only with its last key, so the interceptor, which sees every
    // keystroke together with the pending prefix, supplies the full sequence.
    let interceptor = cx.intercept_keystrokes(|event, window, cx| {
        let os = cx.platform_info().os;
        let mut sequence: Vec<String> = window
            .pending_input_keystrokes()
            .unwrap_or_default()
            .iter()
            .map(|keystroke| keystroke.unparse(os))
            .collect();
        sequence.push(event.keystroke.unparse(os));
        if let Some(usage) = cx.has_global::<KeybindingUsage>().then(|| cx.global_mut::<KeybindingUsage>()) {
            usage.sequence_in_progress = sequence;
        }
    });
    let observer = cx.observe_keystrokes(|event, _window, cx| record_keystroke(event, cx));
    let quit = cx.on_app_quit(|cx| {
        let flush = flush(cx);
        async move { flush.await }
    });

    cx.set_global(KeybindingUsage {
        path,
        unflushed: UsageData::new(Utc::now()),
        flush_task: None,
        sequence_in_progress: Vec::new(),
        _subscriptions: vec![interceptor, observer, quit],
    });
}

fn tracking_enabled(cx: &App) -> bool {
    WorkspaceSettings::try_get(cx).is_none_or(|settings| settings.keybinding_usage_tracking)
}

fn record_keystroke(event: &KeystrokeEvent, cx: &mut App) {
    let sequence_in_progress = cx.has_global::<KeybindingUsage>()
        .then(|| cx.global_mut::<KeybindingUsage>())
        .map(|usage| std::mem::take(&mut usage.sequence_in_progress));
    let Some(sequence_in_progress) = sequence_in_progress else {
        return;
    };
    // Only keystrokes that GPUI resolved to an action are recorded, so text
    // typed into an editor, which never reaches this point as an action, is
    // never stored.
    let Some(action) = event.action.as_ref() else {
        return;
    };
    let action_name = action.name();
    if action_name == NO_ACTION_NAME || TEXT_INPUT_ACTION_NAMES.contains(&action_name) {
        return;
    }
    if !tracking_enabled(cx) {
        return;
    }

    let os = cx.platform_info().os;
    let last_keystroke = event.keystroke.unparse(os);
    // Replayed keystrokes (a pending prefix that did not complete a binding)
    // don't match the interceptor's sequence and are recorded on their own.
    let keys = if sequence_in_progress.last() == Some(&last_keystroke) {
        sequence_in_progress.join(" ")
    } else {
        last_keystroke
    };
    let vim_mode = event
        .context_stack
        .iter()
        .rev()
        .find_map(|context| context.get("vim_mode"))
        .map(|mode| mode.to_string());

    let key = EntryKey {
        keys,
        action: action_name.to_string(),
        vim_mode,
    };
    record(key, Utc::now(), cx);
}

fn record(key: EntryKey, now: DateTime<Utc>, cx: &mut App) {
    let needs_flush_task = {
        let usage = cx.global_mut::<KeybindingUsage>();
        usage.unflushed.record(key, now);
        usage.flush_task.is_none()
    };
    if needs_flush_task {
        let task = cx.spawn(async move |cx| {
            cx.background_executor().timer(FLUSH_INTERVAL).await;
            cx.update(|cx| {
                cx.global_mut::<KeybindingUsage>().flush_task = None;
                flush(cx).detach();
            });
        });
        cx.global_mut::<KeybindingUsage>().flush_task = Some(task);
    }
}

fn flush(cx: &mut App) -> Task<()> {
    let usage = cx.global_mut::<KeybindingUsage>();
    if usage.unflushed.is_empty() {
        return Task::ready(());
    }
    let fresh = UsageData::new(usage.unflushed.tracking_since);
    let delta = std::mem::replace(&mut usage.unflushed, fresh);
    let path = usage.path.clone();

    cx.spawn(async move |cx| {
        let failed_delta = cx
            .background_spawn(async move {
                match merge_into_file(&path, &delta) {
                    Ok(()) => None,
                    Err(error) => {
                        log::error!("failed to save keybinding usage: {error:#}");
                        Some(delta)
                    }
                }
            })
            .await;
        if let Some(delta) = failed_delta {
            cx.update(|cx| {
                if let Some(usage) = cx.has_global::<KeybindingUsage>().then(|| cx.global_mut::<KeybindingUsage>()) {
                    usage.unflushed.merge(delta);
                }
            });
        }
    })
}

fn reset(cx: &mut App) {
    let usage = cx.global_mut::<KeybindingUsage>();
    usage.unflushed = UsageData::new(Utc::now());
    usage.flush_task = None;
    let path = usage.path.clone();
    cx.background_spawn(async move {
        let _guard = FILE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("removing {}", path.display()))
            }
            _ => Ok(()),
        }
    })
    .detach_and_log_err(cx);
}

struct UserBinding {
    keys: String,
    action: String,
    context: Option<String>,
}

fn user_bindings(cx: &App) -> Vec<UserBinding> {
    let os = cx.platform_info().os;
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    keymap
        .bindings()
        .filter(|binding| is_user_binding(binding))
        .filter(|binding| binding.action().name() != NO_ACTION_NAME)
        .map(|binding| UserBinding {
            keys: binding
                .keystrokes()
                .iter()
                .map(|keystroke| keystroke.inner().unparse(os))
                .collect::<Vec<_>>()
                .join(" "),
            action: binding.action().name().to_string(),
            context: binding.predicate().map(|predicate| predicate.to_string()),
        })
        .collect()
}

fn is_user_binding(binding: &KeyBinding) -> bool {
    binding
        .meta()
        .is_some_and(|meta| KeybindSource::from_meta(meta) == KeybindSource::User)
}

fn never_used<'a>(data: &UsageData, bindings: &'a [UserBinding]) -> Vec<&'a UserBinding> {
    let used: BTreeSet<(&str, &str)> = data.totals().into_keys().collect();
    let mut seen = BTreeSet::new();
    let mut unused: Vec<&UserBinding> = bindings
        .iter()
        .filter(|binding| !used.contains(&(binding.keys.as_str(), binding.action.as_str())))
        .filter(|binding| {
            seen.insert((
                binding.keys.as_str(),
                binding.action.as_str(),
                binding.context.as_deref(),
            ))
        })
        .collect();
    unused.sort_by(|a, b| a.keys.cmp(&b.keys).then_with(|| a.action.cmp(&b.action)));
    unused
}

/// The leader prefix a key sequence is grouped under in the report, such as
/// `space g` for `space g h r`, or `]` for `] h`.
fn group_for(keys: &str) -> String {
    let mut parts = keys.split(' ');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(first), Some(second), Some(_)) if first == "space" => format!("{first} {second}"),
        (Some(first), Some(_), _) => first.to_string(),
        _ => "(single key)".to_string(),
    }
}

fn escape_cell(text: &str) -> String {
    text.replace('|', "\\|")
}

fn build_report(data: &UsageData, bindings: &[UserBinding], now: DateTime<Utc>) -> String {
    let totals = data.totals();
    let total_uses: u64 = totals.values().map(|stats| stats.count).sum();
    let days = (now - data.tracking_since).num_days();

    let mut report = String::new();
    writeln!(report, "# Keybinding usage\n").ok();
    writeln!(
        report,
        "Tracking since {} ({days} days). {total_uses} uses across {} distinct bindings.\n",
        data.tracking_since.format("%Y-%m-%d"),
        totals.len(),
    )
    .ok();

    let mut groups: BTreeMap<String, Vec<(&str, &str, &EntryStats)>> = BTreeMap::new();
    for ((keys, action), stats) in &totals {
        groups
            .entry(group_for(keys))
            .or_default()
            .push((keys, action, stats));
    }
    let mut groups: Vec<_> = groups
        .into_iter()
        .map(|(group, mut entries)| {
            entries.sort_by(|a, b| b.2.count.cmp(&a.2.count).then_with(|| a.0.cmp(b.0)));
            let group_total: u64 = entries.iter().map(|entry| entry.2.count).sum();
            (group, group_total, entries)
        })
        .collect();
    groups.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    writeln!(report, "## Used, by leader prefix\n").ok();
    if groups.is_empty() {
        writeln!(report, "Nothing recorded yet.\n").ok();
    }
    for (group, group_total, entries) in &groups {
        writeln!(report, "### `{group}` ({group_total} uses)\n").ok();
        writeln!(report, "| Keys | Action | Count | Last used |").ok();
        writeln!(report, "| --- | --- | ---: | --- |").ok();
        for (keys, action, stats) in entries {
            writeln!(
                report,
                "| `{}` | {} | {} | {} |",
                escape_cell(keys),
                escape_cell(action),
                stats.count,
                stats.last_used.format("%Y-%m-%d"),
            )
            .ok();
        }
        writeln!(report).ok();
    }

    writeln!(report, "## Never used\n").ok();
    writeln!(
        report,
        "Bindings from your user keymap with no recorded use since {}.\n",
        data.tracking_since.format("%Y-%m-%d"),
    )
    .ok();
    let unused = never_used(data, bindings);
    if unused.is_empty() {
        writeln!(report, "None.").ok();
    } else {
        writeln!(report, "| Keys | Action | Context |").ok();
        writeln!(report, "| --- | --- | --- |").ok();
        for binding in unused {
            writeln!(
                report,
                "| `{}` | {} | {} |",
                escape_cell(&binding.keys),
                escape_cell(&binding.action),
                escape_cell(binding.context.as_deref().unwrap_or("")),
            )
            .ok();
        }
    }
    report
}

fn open_report(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    if !cx.has_global::<KeybindingUsage>() {
        return;
    }
    let (path, delta) = {
        let usage = cx.global::<KeybindingUsage>();
        (usage.path.clone(), usage.unflushed.clone())
    };
    let bindings = user_bindings(cx);
    let load = cx
        .background_executor()
        .spawn(async move { load_merged(&path, &delta) });
    let language = workspace.app_state().languages.language_for_name("Markdown");

    cx.spawn_in(window, async move |workspace, cx| {
        let data = load.await?;
        let language = language.await.log_err();
        let report = build_report(&data, &bindings, Utc::now());
        let title = "Keybinding Usage";

        let project = workspace.update(cx, |workspace, _| workspace.project().clone())?;
        let buffer = project
            .update(cx, |project, cx| project.create_buffer(language, false, cx))
            .await?;
        buffer.update(cx, |buffer, cx| {
            buffer.set_text(report, cx);
            buffer.set_capability(Capability::ReadOnly, cx);
        });
        let multibuffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx).with_title(title.into()));
        workspace.update_in(cx, |workspace, window, cx| {
            let editor = cx.new(|cx| {
                let mut editor =
                    Editor::for_multibuffer(multibuffer, Some(project.clone()), window, cx);
                editor.set_read_only(true);
                editor.set_should_serialize(false, cx);
                editor.set_breadcrumb_header(title.into());
                editor
            });
            workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
        })
    })
    .detach_and_log_err(cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        FocusHandle, Focusable, InteractiveElement as _, IntoElement, Render, TestAppContext,
        actions, div,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "zed-keybinding-usage-{name}-{}",
                std::process::id()
            ));
            std::fs::remove_dir_all(&path).ok();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).log_err();
        }
    }

    actions!(keybinding_usage_test, [Alpha, Beta]);

    struct TestView {
        focus_handle: FocusHandle,
    }

    impl Focusable for TestView {
        fn focus_handle(&self, _cx: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }

    impl Render for TestView {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .track_focus(&self.focus_handle)
                .on_action(cx.listener(|_, _: &Alpha, _, _| {}))
                .on_action(cx.listener(|_, _: &Beta, _, _| {}))
        }
    }

    fn timestamp(day: u32) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(&format!("2026-01-{day:02}T00:00:00Z"))
            .map(|time| time.with_timezone(&Utc))
            .unwrap_or_default()
    }

    fn key(keys: &str, action: &str) -> EntryKey {
        EntryKey {
            keys: keys.to_string(),
            action: action.to_string(),
            vim_mode: None,
        }
    }

    fn setup_view(cx: &mut TestAppContext, directory: &TempDir) -> gpui::AnyWindowHandle {
        let path = directory.path().join(FILE_NAME);
        cx.update(|cx| {
            init_with_path(path, cx);
            cx.bind_keys([
                KeyBinding::new("space g h", Alpha, None),
                KeyBinding::new("x", Beta, None),
            ]);
        });
        let window = cx.add_window(|_, cx| TestView {
            focus_handle: cx.focus_handle(),
        });
        window
            .update(cx, |view, window, cx| window.focus(&view.focus_handle, cx))
            .ok();
        window.into()
    }

    fn unflushed(cx: &mut TestAppContext) -> UsageData {
        cx.update(|cx| cx.global::<KeybindingUsage>().unflushed.clone())
    }

    #[gpui::test]
    fn test_multi_key_sequence_recorded_as_one_entry(cx: &mut TestAppContext) {
        let directory = TempDir::new("sequence");
        let window = setup_view(cx, &directory);
        let mut visual = gpui::VisualTestContext::from_window(window, cx);

        visual.simulate_keystrokes("space g h");
        visual.simulate_keystrokes("x");
        visual.simulate_keystrokes("x");

        let data = unflushed(cx);
        let entries: Vec<_> = data
            .entries
            .iter()
            .map(|(key, stats)| (key.keys.as_str(), key.action.as_str(), stats.count))
            .collect();
        assert_eq!(
            entries,
            vec![
                ("space g h", "keybinding_usage_test::Alpha", 1),
                ("x", "keybinding_usage_test::Beta", 2),
            ]
        );
    }

    #[gpui::test]
    fn test_keystrokes_without_action_are_not_recorded(cx: &mut TestAppContext) {
        let directory = TempDir::new("noaction");
        let window = setup_view(cx, &directory);
        let mut visual = gpui::VisualTestContext::from_window(window, cx);

        visual.simulate_keystrokes("a b c space");

        assert!(unflushed(cx).is_empty());
    }

    #[test]
    fn test_flush_merges_with_existing_file() {
        let directory = TempDir::new("merge");
        let path = directory.path().join(FILE_NAME);

        let mut first = UsageData::new(timestamp(5));
        first.record(key("g d", "editor::GoToDefinition"), timestamp(5));
        first.record(key("g d", "editor::GoToDefinition"), timestamp(6));
        merge_into_file(&path, &first).expect("first write");

        let mut second = UsageData::new(timestamp(10));
        second.record(key("g d", "editor::GoToDefinition"), timestamp(10));
        second.record(key("] h", "editor::GoToNextHunk"), timestamp(10));
        merge_into_file(&path, &second).expect("second write");

        let merged = read_usage_file(&path)
            .expect("readable")
            .expect("file exists");
        assert_eq!(merged.tracking_since, timestamp(5));
        let definition = &merged.entries[&key("g d", "editor::GoToDefinition")];
        assert_eq!(definition.count, 3);
        assert_eq!(definition.first_used, timestamp(5));
        assert_eq!(definition.last_used, timestamp(10));
        assert_eq!(merged.entries[&key("] h", "editor::GoToNextHunk")].count, 1);
    }

    #[test]
    fn test_never_used_lists_only_unrecorded_user_bindings() {
        let mut data = UsageData::new(timestamp(1));
        data.record(key("space g h", "git::Restore"), timestamp(2));
        let bindings = vec![
            UserBinding {
                keys: "space g h".into(),
                action: "git::Restore".into(),
                context: Some("Editor".into()),
            },
            UserBinding {
                keys: "space s r".into(),
                action: "search::ToggleReplace".into(),
                context: None,
            },
            UserBinding {
                keys: "g r".into(),
                action: "editor::FindAllReferences".into(),
                context: None,
            },
        ];

        let unused = never_used(&data, &bindings);
        let unused_keys: Vec<_> = unused.iter().map(|binding| binding.keys.as_str()).collect();
        assert_eq!(unused_keys, vec!["g r", "space s r"]);

        let report = build_report(&data, &bindings, timestamp(11));
        assert!(report.contains("### `space g` (1 uses)"));
        assert!(report.contains("## Never used"));
        assert!(report.contains("`space s r`"));
    }

    #[gpui::test]
    fn test_group_for_leader_prefix(_cx: &mut TestAppContext) {
        assert_eq!(group_for("space g h r"), "space g");
        assert_eq!(group_for("space w"), "space");
        assert_eq!(group_for("] h"), "]");
        assert_eq!(group_for("g d"), "g");
        assert_eq!(group_for("ctrl-s"), "(single key)");
    }
}
