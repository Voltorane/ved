use std::{ops::Range, path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result, anyhow};
use buffer_diff::BufferDiff;
use collections::{HashMap, HashSet};
use editor::{
    Addon, Editor, EditorEvent, EditorSettings, HiddenDiffHunkRenderer, MultiBuffer,
    SelectionEffects, SplittableEditor,
    display_map::{
        BlockPlacement, BlockProperties, BlockStyle, CustomBlockId, DisplayRow, ToDisplayPoint as _,
    },
    multibuffer_context_lines,
    scroll::Autoscroll,
};
use git::status::{FileStatus, StatusCode, TrackedStatus};
use gpui::{
    AnyElement, App, AsyncWindowContext, Context, Entity, Focusable as _, MouseButton, PromptLevel,
    SharedString, Subscription, Task, WeakEntity, Window,
};
use language::{
    Buffer, BufferId, Capability, DiskState, LanguageRegistry, LineEnding, OffsetRangeExt as _,
    Point, ReplicaId, Rope, TextBuffer,
};
use multi_buffer::{
    Anchor, ExcerptBoundaryInfo, MultiBufferRow, MultiBufferSnapshot, PathKey, ToPoint as _,
};
use project::{Project, ProjectPath, WorktreeId};
use settings::Settings as _;
use ui::{ContextMenu, Tooltip, prelude::*};
use util::{ResultExt as _, paths::PathStyle, rel_path::RelPath};
use workspace::Workspace;

use crate::{
    AddComment, CancelComment, NextThread, OpenFile, PreviousThread, SubmitComment,
    SubmitSingleComment,
    github::{
        self, ChangedFile, CommentMode, DiffSide, FileChangeType, NewThreadLocation, PullRequest,
        ReviewComment, ReviewThread, ThreadSubject,
    },
    pr_diff::{self, PrDiff, PrFileDiff},
    pr_view::{PullRequestView, comment_mode_label, render_comment_header},
};

/// GitHub shows three lines of context around each hunk; comments can only target lines in it.
const GITHUB_CONTEXT_LINES: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ComposerTarget {
    Conversation,
    NewThread(usize),
    Reply(String),
    EditReviewComment(String),
    EditIssueComment(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommentKind {
    Review,
    Issue,
}

pub(crate) struct LoadedFile {
    pub(crate) path: String,
    pub(crate) buffer_id: BufferId,
    pub(crate) base_buffer_id: BufferId,
    pub(crate) status: FileStatus,
    pub(crate) is_binary: bool,
    old_line_count: u32,
    new_line_count: u32,
    /// The new side has content that the working tree does not match, so it shows the PR's
    /// blob and code navigation is unavailable.
    differs_from_working_tree: bool,
}

impl LoadedFile {
    /// GitHub rejects comments on binary files, on the new side of deleted files, and on the
    /// empty row editors show after a file's final newline.
    fn accepts_comment(&self, side: DiffSide, line: u32) -> bool {
        let line_count = match side {
            DiffSide::Left => self.old_line_count,
            DiffSide::Right => self.new_line_count,
        };
        !self.is_binary
            && !(side == DiffSide::Right && self.status.is_deleted())
            && line <= line_count
    }
}

/// The number of lines git counts in a text: a final newline ends the last line rather than
/// starting a new one.
fn git_line_count(snapshot: &language::BufferSnapshot) -> u32 {
    let max_point = snapshot.max_point();
    if max_point.column > 0 {
        max_point.row + 1
    } else {
        max_point.row
    }
}

struct Draft {
    id: usize,
    /// Which diff editor shows the draft: the left one only while the diff is split.
    editor_side: DiffSide,
    block_id: CustomBlockId,
    location: NewThreadLocation,
    editor: Entity<Editor>,
}

/// The left editor of a side-by-side diff, set up for commenting.
pub(crate) struct LhsEditor {
    pub(crate) editor: Entity<Editor>,
    _subscription: Subscription,
}

/// Rows of the diff editors, keyed by `(path, side, line)`. While the diff is split, left lines
/// are only looked up in the left editor and right lines in the right one.
struct DiffRows {
    right: (MultiBufferSnapshot, HashMap<(String, DiffSide, u32), u32>),
    left: Option<(MultiBufferSnapshot, HashMap<(String, DiffSide, u32), u32>)>,
}

impl DiffRows {
    fn find(&self, path: &str, side: DiffSide, line: u32) -> Option<(DiffSide, Anchor)> {
        let key = (path.to_string(), side, line);
        let (editor_side, (snapshot, rows)) = match (&self.left, side) {
            (Some(left), DiffSide::Left) => (DiffSide::Left, left),
            _ => (DiffSide::Right, &self.right),
        };
        let row = *rows.get(&key)?;
        let anchor = snapshot.anchor_after(Point::new(row, snapshot.line_len(MultiBufferRow(row))));
        Some((editor_side, anchor))
    }
}

#[derive(Default)]
pub(crate) enum DiffState {
    #[default]
    NotLoaded,
    Loading,
    Loaded,
    Failed(SharedString),
}

#[derive(Default)]
pub(crate) struct ThreadsState {
    pub(crate) files: Vec<LoadedFile>,
    /// The `(base, head)` commits the diff was built for.
    loaded_commits: Option<(String, String)>,
    pub(crate) diff_state: DiffState,
    diff_task: Option<Task<()>>,
    thread_blocks: HashMap<String, (DiffSide, CustomBlockId)>,
    /// Threads shown inline in the diff, with the diff editor showing each.
    placed: Vec<(DiffSide, Anchor, String)>,
    drafts: Vec<Draft>,
    next_draft_id: usize,
    reply_editors: HashMap<String, Entity<Editor>>,
    edit_editors: HashMap<String, Entity<Editor>>,
    expanded_resolved: HashSet<String>,
    viewed_overrides: HashMap<String, bool>,
}

impl ThreadsState {
    /// Whether the thread is shown inline in the files tab. While a new diff loads or after it
    /// failed, no thread is, so the conversation tab lists them all.
    pub(crate) fn is_placed(&self, thread_id: &str) -> bool {
        matches!(self.diff_state, DiffState::Loaded) && self.thread_blocks.contains_key(thread_id)
    }

    /// Makes the next pull request update rebuild the diff even if its commits are unchanged,
    /// e.g. after a checkout changed which files match the working tree.
    pub(crate) fn invalidate_diff(&mut self) {
        self.loaded_commits = None;
    }

    pub(crate) fn files_differing_from_working_tree(&self) -> usize {
        self.files
            .iter()
            .filter(|file| file.differs_from_working_tree)
            .count()
    }

    pub(crate) fn edit_editor(&self, comment_id: &str) -> Option<Entity<Editor>> {
        self.edit_editors.get(comment_id).cloned()
    }

    pub(crate) fn is_viewed(&self, file: &ChangedFile) -> bool {
        self.viewed_overrides
            .get(&file.path)
            .copied()
            .unwrap_or(file.viewed)
    }

    /// Drops composers of threads and comments that no longer exist.
    pub(crate) fn retain_live(&mut self, pull_request: &PullRequest) {
        let thread_ids = pull_request
            .threads
            .iter()
            .map(|thread| thread.id.as_str())
            .collect::<HashSet<_>>();
        let comment_ids = pull_request
            .threads
            .iter()
            .flat_map(|thread| &thread.comments)
            .map(|comment| comment.id.as_str())
            .chain(
                pull_request
                    .comments
                    .iter()
                    .map(|comment| comment.id.as_str()),
            )
            .collect::<HashSet<_>>();
        self.reply_editors
            .retain(|thread_id, _| thread_ids.contains(thread_id.as_str()));
        self.expanded_resolved
            .retain(|thread_id| thread_ids.contains(thread_id.as_str()));
        self.edit_editors
            .retain(|comment_id, _| comment_ids.contains(comment_id.as_str()));
        for file in &pull_request.files {
            if self.viewed_overrides.get(&file.path) == Some(&file.viewed) {
                self.viewed_overrides.remove(&file.path);
            }
        }
    }

    fn file_for_buffer(&self, buffer_id: BufferId) -> Option<(&LoadedFile, DiffSide)> {
        self.files.iter().find_map(|file| {
            if file.buffer_id == buffer_id {
                Some((file, DiffSide::Right))
            } else if file.base_buffer_id == buffer_id {
                Some((file, DiffSide::Left))
            } else {
                None
            }
        })
    }
}

/// Describes which file, side and 1-based line a multibuffer row shows.
pub(crate) fn location_for_row(
    state: &ThreadsState,
    snapshot: &MultiBufferSnapshot,
    row: u32,
) -> Option<(String, DiffSide, u32)> {
    let info = snapshot.row_infos(MultiBufferRow(row)).next()?;
    let buffer_id = info.buffer_id?;
    let buffer_row = info.buffer_row?;
    let (file, side) = state.file_for_buffer(buffer_id)?;
    let side = if info.diff_status.is_some_and(|status| status.is_deleted()) {
        DiffSide::Left
    } else {
        side
    };
    let line = buffer_row + 1;
    file.accepts_comment(side, line)
        .then(|| (file.path.clone(), side, line))
}

/// Maps `(path, side, line)` of every visible diff row to its multibuffer row.
pub(crate) fn visible_rows(
    state: &ThreadsState,
    snapshot: &MultiBufferSnapshot,
) -> HashMap<(String, DiffSide, u32), u32> {
    let mut rows = HashMap::default();
    // Old line minus new line for the current file; every hunk is part of an excerpt, so
    // counting the deleted and added rows seen so far gives the offset at unchanged lines.
    let mut current_path: Option<&str> = None;
    let mut old_minus_new: i64 = 0;
    for (row, info) in snapshot.row_infos(MultiBufferRow(0)).enumerate() {
        let (Some(buffer_id), Some(buffer_row)) = (info.buffer_id, info.buffer_row) else {
            continue;
        };
        let Some((file, side)) = state.file_for_buffer(buffer_id) else {
            continue;
        };
        if current_path != Some(file.path.as_str()) {
            current_path = Some(file.path.as_str());
            old_minus_new = 0;
        }
        let line = buffer_row + 1;
        let row = row as u32;
        match info.diff_status {
            Some(status) if status.is_deleted() => {
                old_minus_new += 1;
                if file.accepts_comment(DiffSide::Left, line) {
                    rows.entry((file.path.clone(), DiffSide::Left, line))
                        .or_insert(row);
                }
            }
            Some(_) => {
                old_minus_new -= 1;
                if file.accepts_comment(side, line) {
                    rows.entry((file.path.clone(), side, line)).or_insert(row);
                }
            }
            None => {
                if file.accepts_comment(side, line) {
                    rows.entry((file.path.clone(), side, line)).or_insert(row);
                }
                let old_line = i64::from(line) + old_minus_new;
                if side == DiffSide::Right
                    && let Ok(old_line) = u32::try_from(old_line)
                    && file.accepts_comment(DiffSide::Left, old_line)
                {
                    rows.entry((file.path.clone(), DiffSide::Left, old_line))
                        .or_insert(row);
                }
            }
        }
    }
    rows
}

fn location_from_rows(
    start: (String, DiffSide, u32),
    end: (String, DiffSide, u32),
) -> Result<NewThreadLocation> {
    anyhow::ensure!(
        start.0 == end.0,
        "A comment can only span lines of a single file"
    );
    let start_point = (start.2, start.1);
    let same_line = start.1 == end.1 && start.2 == end.2;
    Ok(NewThreadLocation {
        path: end.0,
        line: end.2,
        side: end.1,
        start: (!same_line).then_some(start_point),
    })
}

struct PrBlob {
    path: Arc<RelPath>,
    worktree_id: WorktreeId,
    is_deleted: bool,
}

impl language::File for PrBlob {
    fn as_local(&self) -> Option<&dyn language::LocalFile> {
        None
    }

    fn disk_state(&self) -> DiskState {
        DiskState::Historic {
            was_deleted: self.is_deleted,
        }
    }

    fn path_style(&self, _: &App) -> PathStyle {
        PathStyle::Unix
    }

    fn path(&self) -> &Arc<RelPath> {
        &self.path
    }

    fn full_path(&self, _: &App) -> PathBuf {
        self.path.as_std_path().to_path_buf()
    }

    fn file_name<'a>(&'a self, _: &'a App) -> &'a str {
        self.path.file_name().unwrap_or(self.path.as_unix_str())
    }

    fn worktree_id(&self, _: &App) -> WorktreeId {
        self.worktree_id
    }

    fn to_proto(&self, _: &App) -> language::proto::File {
        language::proto::File {
            worktree_id: self.worktree_id.to_proto(),
            entry_id: None,
            path: self.path.as_unix_str().to_string(),
            mtime: None,
            is_deleted: self.is_deleted,
            is_historic: true,
            is_private: false,
        }
    }

    fn is_private(&self) -> bool {
        false
    }

    fn can_open(&self) -> bool {
        false
    }
}

fn file_path_key(path: &str) -> Option<PathKey> {
    let path = RelPath::from_unix_str(path).log_err()?;
    Some(PathKey::with_sort_prefix(0, path.into_arc()))
}

struct BuiltFile {
    path: String,
    buffer: Entity<Buffer>,
    diff: Entity<BufferDiff>,
    status: FileStatus,
    is_binary: bool,
    differs_from_working_tree: bool,
}

/// Opens the project buffer for `path` if the working tree has exactly the pull request's new
/// content, so the diff gets the project's language servers. Clean buffers are reloaded first,
/// since a checkout may have just changed the file on disk.
async fn matching_working_tree_buffer(
    project: &Entity<Project>,
    repository: &Entity<project::git_store::Repository>,
    path: &RelPath,
    new_text: &str,
    cx: &mut AsyncWindowContext,
) -> Option<Entity<Buffer>> {
    let project_path = cx
        .update(|_, cx| {
            repository
                .read(cx)
                .repo_path_to_project_path(&git::repository::RepoPath::from_rel_path(path), cx)
        })
        .ok()??;
    let exists = cx
        .update(|_, cx| project.read(cx).entry_for_path(&project_path, cx).is_some())
        .ok()?;
    if !exists {
        return None;
    }
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(project_path, cx))
        .await
        .log_err()?;
    let mut expected = new_text.to_string();
    LineEnding::normalize(&mut expected);
    let matches = |buffer: &Entity<Buffer>, cx: &mut AsyncWindowContext| {
        cx.update(|_, cx| buffer.read(cx).text() == expected)
            .unwrap_or(false)
    };
    if matches(&buffer, cx) {
        return Some(buffer);
    }
    let reload = cx
        .update(|_, cx| {
            buffer.update(cx, |buffer, cx| {
                (!buffer.is_dirty()).then(|| buffer.reload(cx))
            })
        })
        .ok()??;
    reload.await.ok()?;
    matches(&buffer, cx).then_some(buffer)
}

async fn build_buffer(
    mut text: String,
    file: Arc<dyn language::File>,
    language_registry: &Arc<LanguageRegistry>,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<Buffer>> {
    let line_ending = LineEnding::detect(&text);
    LineEnding::normalize(&mut text);
    let text = Rope::from(text);
    let language =
        cx.update(|_, cx| language_registry.language_for_file(&file, Some(&text), cx))?;
    let language = match language {
        Some(language) => language_registry
            .load_language(language)
            .await
            .ok()
            .and_then(|language| language.log_err()),
        None => None,
    };
    Ok(cx.new(|cx| {
        let buffer = TextBuffer::new_normalized(
            ReplicaId::LOCAL,
            cx.entity_id().as_non_zero_u64().into(),
            line_ending,
            text,
        );
        let mut buffer = Buffer::build(buffer, Some(file), Capability::ReadWrite, cx);
        buffer.set_language_registry(language_registry.clone());
        buffer.set_language_async(language, cx);
        buffer
    }))
}

async fn build_buffer_diff(
    old_text: Option<String>,
    buffer: &Entity<Buffer>,
    language_registry: &Arc<LanguageRegistry>,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<BufferDiff>> {
    let old_text = old_text.map(|mut text| {
        LineEnding::normalize(&mut text);
        text
    });
    let language = cx.update(|_, cx| buffer.read(cx).language().cloned())?;
    let snapshot = cx.update(|_, cx| buffer.read(cx).snapshot())?;
    let diff = cx.new(|cx| {
        BufferDiff::new(
            &snapshot.text,
            language,
            Some(language_registry.clone()),
            cx,
        )
    });
    diff.update(cx, |diff, cx| {
        diff.set_base_text(
            old_text.map(|text| Arc::from(text.as_str())),
            snapshot.text.clone(),
            cx,
        )
    })
    .await;
    Ok(diff)
}

fn file_status(file: &PrFileDiff, change: Option<FileChangeType>) -> FileStatus {
    let code = match change {
        Some(FileChangeType::Added) => StatusCode::Added,
        Some(FileChangeType::Deleted) => StatusCode::Deleted,
        Some(FileChangeType::Renamed) => StatusCode::Renamed,
        Some(FileChangeType::Copied) => StatusCode::Copied,
        _ if file.old_text.is_none() && !file.is_binary => StatusCode::Added,
        _ if file.new_text.is_none() && !file.is_binary => StatusCode::Deleted,
        _ => StatusCode::Modified,
    };
    FileStatus::Tracked(TrackedStatus {
        index_status: code,
        worktree_status: StatusCode::Unmodified,
    })
}

struct PrDiffAddon {
    view: WeakEntity<PullRequestView>,
}

impl Addon for PrDiffAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn override_status_for_buffer_id(&self, buffer_id: BufferId, cx: &App) -> Option<FileStatus> {
        let view = self.view.upgrade()?;
        let view = view.read(cx);
        view.threads
            .files
            .iter()
            .find(|file| file.buffer_id == buffer_id || file.base_buffer_id == buffer_id)
            .map(|file| file.status)
    }

    fn render_buffer_header_controls(
        &self,
        _: &ExcerptBoundaryInfo,
        buffer: &language::BufferSnapshot,
        _: &Window,
        cx: &App,
    ) -> Option<AnyElement> {
        let view_entity = self.view.upgrade()?;
        let view = view_entity.read(cx);
        let buffer_id = buffer.remote_id();
        let path = view
            .threads
            .files
            .iter()
            .find(|file| file.buffer_id == buffer_id)?
            .path
            .clone();
        let pull_request = view.pull_request.as_ref()?;
        let changed_file = pull_request.files.iter().find(|file| file.path == path)?;
        let viewed = view.threads.is_viewed(changed_file);
        let thread_count = pull_request
            .threads
            .iter()
            .filter(|thread| thread.path == path)
            .count();
        let weak_view = self.view.clone();
        Some(
            h_flex()
                .gap_2()
                .flex_none()
                .when(thread_count > 0, |this| {
                    this.child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                Icon::new(IconName::Chat)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new(thread_count.to_string())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                })
                .child(
                    ui::Checkbox::new(
                        SharedString::from(format!("pr-viewed-{path}")),
                        viewed.into(),
                    )
                    .label("Viewed")
                    .label_size(LabelSize::Small)
                    .on_click(move |state, window, cx| {
                        let viewed = *state == ToggleState::Selected;
                        let path = path.clone();
                        weak_view
                            .update(cx, |view, cx| {
                                view.set_file_viewed(path, viewed, window, cx)
                            })
                            .ok();
                    }),
                )
                .into_any_element(),
        )
    }
}

pub(crate) fn new_diff_editor(
    multibuffer: Entity<MultiBuffer>,
    project: Entity<Project>,
    workspace: Entity<Workspace>,
    view: WeakEntity<PullRequestView>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<SplittableEditor> {
    cx.new(|cx| {
        let splittable = SplittableEditor::new(
            EditorSettings::get_global(cx).diff_view_style,
            multibuffer,
            project,
            workspace,
            window,
            cx,
        );
        splittable.set_diff_hunk_renderer(Some(Arc::new(HiddenDiffHunkRenderer)), cx);
        splittable.rhs_editor().update(cx, |editor, cx| {
            editor.set_show_bookmarks(false, cx);
            editor.set_show_breakpoints(false, cx);
            editor.set_show_runnables(false, cx);
            editor.set_show_code_actions(false, cx);
            configure_comment_editor(editor, view, cx);
        });
        splittable
    })
}

/// Lets an editor of the diff start review comments from its gutter and context menu.
fn configure_comment_editor(
    editor: &mut Editor,
    view: WeakEntity<PullRequestView>,
    cx: &mut Context<Editor>,
) {
    editor.set_external_diff_review(true, cx);
    editor.register_addon(PrDiffAddon { view: view.clone() });
    editor.set_custom_context_menu(move |_, _, window, cx| {
        let view = view.clone();
        Some(ContextMenu::build(window, cx, move |menu, _, _| {
            let add_view = view.clone();
            let open_view = view;
            menu.entry(
                "Add Comment on Selection",
                Some(Box::new(AddComment)),
                move |window, cx| {
                    add_view
                        .update(cx, |view, cx| {
                            view.add_comment_action(&AddComment, window, cx)
                        })
                        .ok();
                },
            )
            .entry(
                "Open File in Working Tree",
                Some(Box::new(OpenFile)),
                move |window, cx| {
                    open_view
                        .update(cx, |view, cx| view.open_file(&OpenFile, window, cx))
                        .ok();
                },
            )
            .separator()
            .action(
                "Add to Agent Thread",
                Box::new(zed_actions::agent::AddSelectionToThread),
            )
            .action("Copy", Box::new(editor::actions::Copy))
        }))
    });
}

pub(crate) fn new_composer(placeholder: &str, window: &mut Window, cx: &mut App) -> Entity<Editor> {
    let placeholder = placeholder.to_string();
    cx.new(|cx| {
        let mut editor = Editor::auto_height(2, 16, window, cx);
        editor.set_placeholder_text(&placeholder, window, cx);
        editor.set_soft_wrap_mode(language::language_settings::SoftWrap::EditorWidth, cx);
        editor.set_show_gutter(false, cx);
        editor
    })
}

impl PullRequestView {
    pub(crate) fn on_pull_request_changed(
        &mut self,
        pull_request: Arc<PullRequest>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let commits = (
            pull_request.base_ref_oid.clone(),
            pull_request.head_ref_oid.clone(),
        );
        let same_commits = self.threads.loaded_commits.as_ref() == Some(&commits);
        if same_commits && matches!(self.threads.diff_state, DiffState::Loaded) {
            self.sync_thread_blocks(cx);
            return;
        }
        if same_commits && matches!(self.threads.diff_state, DiffState::Loading) {
            return;
        }
        self.load_diff(pull_request, window, cx);
    }

    fn load_diff(
        &mut self,
        pull_request: Arc<PullRequest>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let work_dir = self.local.work_dir.clone();
        let repo = self.repo.clone();
        let load = {
            let pull_request = pull_request.clone();
            cx.background_spawn(async move {
                pr_diff::load_pr_diff(
                    &work_dir,
                    &repo,
                    pull_request.number,
                    &pull_request.base_ref_name,
                    &pull_request.base_ref_oid,
                    &pull_request.head_ref_oid,
                )
                .await
            })
        };
        self.build_diff(pull_request, load, window, cx);
    }

    fn build_diff(
        &mut self,
        pull_request: Arc<PullRequest>,
        load: Task<Result<PrDiff>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.threads.diff_state = DiffState::Loading;
        self.threads.loaded_commits = Some((
            pull_request.base_ref_oid.clone(),
            pull_request.head_ref_oid.clone(),
        ));
        let worktree_id = {
            let project = self.project.read(cx);
            project
                .find_worktree(&self.local.work_dir, cx)
                .map(|(worktree, _)| worktree.read(cx).id())
                .or_else(|| {
                    project
                        .worktrees(cx)
                        .next()
                        .map(|worktree| worktree.read(cx).id())
                })
        };
        let language_registry = self.language_registry.clone();
        let project = self.project.clone();
        let repository = self.local.repository.clone();
        self.threads.diff_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let diff = load.await?;
                let worktree_id = worktree_id.context("project has no worktrees")?;
                let mut loaded = Vec::new();
                for file in diff.files {
                    let path = RelPath::from_unix_str(&file.path)?.into_arc();
                    let change = pull_request
                        .files
                        .iter()
                        .find(|changed| changed.path == file.path)
                        .map(|changed| changed.change_type);
                    let status = file_status(&file, change);
                    let working_tree_buffer = match (&file.new_text, file.is_binary) {
                        (Some(new_text), false) => {
                            matching_working_tree_buffer(&project, &repository, &path, new_text, cx)
                                .await
                        }
                        _ => None,
                    };
                    let differs_from_working_tree =
                        file.new_text.is_some() && !file.is_binary && working_tree_buffer.is_none();
                    let buffer = match working_tree_buffer {
                        Some(buffer) => buffer,
                        None => {
                            let blob = Arc::new(PrBlob {
                                path,
                                worktree_id,
                                is_deleted: file.new_text.is_none() && !file.is_binary,
                            }) as Arc<dyn language::File>;
                            let new_text = if file.is_binary {
                                "(binary file not shown)".to_string()
                            } else {
                                file.new_text.clone().unwrap_or_default()
                            };
                            build_buffer(new_text, blob, &language_registry, cx).await?
                        }
                    };
                    let old_text = if file.is_binary {
                        Some("(binary file not shown)".to_string())
                    } else {
                        file.old_text.clone()
                    };
                    let diff = build_buffer_diff(old_text, &buffer, &language_registry, cx).await?;
                    loaded.push(BuiltFile {
                        path: file.path,
                        buffer,
                        diff,
                        status,
                        is_binary: file.is_binary,
                        differs_from_working_tree,
                    });
                }
                anyhow::Ok(loaded)
            }
            .await;
            this.update(cx, |this, cx| match result {
                Ok(loaded) => this.set_diff(loaded, cx),
                Err(error) => {
                    log::error!("failed to load pull request diff: {error:#}");
                    this.threads.diff_state = DiffState::Failed(error.to_string().into());
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_test_data(
        &mut self,
        pull_request: PullRequest,
        diff: PrDiff,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.threads.loaded_commits = Some((
            pull_request.base_ref_oid.clone(),
            pull_request.head_ref_oid.clone(),
        ));
        self.threads.diff_state = DiffState::Loading;
        self.set_pull_request(pull_request, window, cx);
        if let Some(pull_request) = self.pull_request.clone() {
            self.build_diff(pull_request, Task::ready(Ok(diff)), window, cx);
        }
    }

    fn set_diff(&mut self, loaded: Vec<BuiltFile>, cx: &mut Context<Self>) {
        let drafts = std::mem::take(&mut self.threads.drafts);
        self.remove_blocks(
            drafts
                .iter()
                .map(|draft| (draft.editor_side, draft.block_id)),
            cx,
        );
        self.remove_all_blocks(cx);
        let old_paths = self
            .threads
            .files
            .drain(..)
            .map(|file| file.path)
            .collect::<Vec<_>>();
        self.splittable.update(cx, |splittable, cx| {
            for path in old_paths {
                if let Some(path_key) = file_path_key(&path) {
                    splittable.remove_excerpts_for_path(path_key, cx);
                }
            }
        });

        let Some(pull_request) = self.pull_request.clone() else {
            return;
        };
        let context_lines = multibuffer_context_lines(cx).max(GITHUB_CONTEXT_LINES);
        let mut to_fold = Vec::new();
        for BuiltFile {
            path,
            buffer,
            diff,
            status,
            is_binary,
            differs_from_working_tree,
        } in loaded
        {
            let snapshot = buffer.read(cx).snapshot();
            let diff_snapshot = diff.read(cx).snapshot(cx);
            let mut ranges = diff_snapshot
                .hunks(&snapshot)
                .map(|hunk| hunk.buffer_range.to_point(&snapshot))
                .collect::<Vec<_>>();
            for thread in &pull_request.threads {
                if thread.path != path
                    || !thread.is_on_diff()
                    || thread.diff_side != DiffSide::Right
                {
                    continue;
                }
                let Some(line) = thread.line else { continue };
                let row = line.saturating_sub(1).min(snapshot.max_point().row);
                let start_row = thread
                    .start_line
                    .map(|line| line.saturating_sub(1).min(row))
                    .unwrap_or(row);
                ranges.push(Point::new(start_row, 0)..Point::new(row, snapshot.line_len(row)));
            }
            if ranges.is_empty() {
                ranges.push(Point::zero()..snapshot.max_point());
            }
            ranges.sort_by_key(|range| range.start);

            let base_text = diff.read(cx).base_text(cx);
            let base_buffer_id = base_text.remote_id();
            let old_line_count = git_line_count(&base_text);
            let new_line_count = git_line_count(&snapshot);
            let buffer_id = snapshot.remote_id();
            let Some(path_key) = file_path_key(&path) else {
                continue;
            };
            self.splittable.update(cx, |splittable, cx| {
                splittable.update_excerpts_for_path(
                    path_key,
                    buffer.clone(),
                    ranges,
                    context_lines,
                    diff,
                    cx,
                );
            });
            if pull_request
                .files
                .iter()
                .any(|file| file.path == path && self.threads.is_viewed(file))
            {
                to_fold.push(buffer_id);
            }
            self.threads.files.push(LoadedFile {
                path,
                buffer_id,
                base_buffer_id,
                status,
                is_binary,
                old_line_count,
                new_line_count,
                differs_from_working_tree,
            });
        }
        if !to_fold.is_empty() {
            self.diff_editor.update(cx, |editor, cx| {
                for buffer_id in to_fold {
                    editor.fold_buffer(buffer_id, cx);
                }
            });
        }
        self.threads.diff_state = DiffState::Loaded;
        self.sync_thread_blocks(cx);
        self.restore_drafts(drafts, cx);
        cx.notify();
    }

    fn remove_all_blocks(&mut self, cx: &mut Context<Self>) {
        let mut blocks = self
            .threads
            .thread_blocks
            .drain()
            .map(|(_, block)| block)
            .collect::<Vec<_>>();
        blocks.extend(
            self.threads
                .drafts
                .drain(..)
                .map(|draft| (draft.editor_side, draft.block_id)),
        );
        self.threads.placed.clear();
        self.remove_blocks(blocks, cx);
    }

    fn remove_blocks(
        &self,
        blocks: impl IntoIterator<Item = (DiffSide, CustomBlockId)>,
        cx: &mut Context<Self>,
    ) {
        let mut right = HashSet::default();
        let mut left = HashSet::default();
        for (side, block_id) in blocks {
            match side {
                DiffSide::Right => right.insert(block_id),
                DiffSide::Left => left.insert(block_id),
            };
        }
        if !right.is_empty() {
            self.diff_editor
                .update(cx, |editor, cx| editor.remove_blocks(right, None, cx));
        }
        if !left.is_empty()
            && let Some(lhs) = &self.lhs
        {
            lhs.editor
                .update(cx, |editor, cx| editor.remove_blocks(left, None, cx));
        }
    }

    /// The diff editor showing `side`'s rows of threads and drafts: the left editor exists only
    /// while the diff is split.
    fn editor_for(&self, editor_side: DiffSide) -> Option<&Entity<Editor>> {
        match editor_side {
            DiffSide::Right => Some(&self.diff_editor),
            DiffSide::Left => self.lhs.as_ref().map(|lhs| &lhs.editor),
        }
    }

    fn snapshot_for(&self, editor_side: DiffSide, cx: &App) -> Option<MultiBufferSnapshot> {
        let editor = self.editor_for(editor_side)?;
        Some(editor.read(cx).buffer().read(cx).snapshot(cx))
    }

    /// The editor the user last worked in, which is the left one only while the diff is split.
    fn focused_editor_side(&self, cx: &App) -> DiffSide {
        match &self.lhs {
            Some(lhs) if self.splittable.read(cx).focused_editor() == &lhs.editor => DiffSide::Left,
            _ => DiffSide::Right,
        }
    }

    fn diff_rows(&self, cx: &App) -> DiffRows {
        let right_snapshot = self.multibuffer.read(cx).snapshot(cx);
        let mut right_rows = visible_rows(&self.threads, &right_snapshot);
        let left = self.snapshot_for(DiffSide::Left, cx).map(|snapshot| {
            let mut rows = visible_rows(&self.threads, &snapshot);
            rows.retain(|(_, side, _), _| *side == DiffSide::Left);
            (snapshot, rows)
        });
        if left.is_some() {
            right_rows.retain(|(_, side, _), _| *side == DiffSide::Right);
        }
        DiffRows {
            right: (right_snapshot, right_rows),
            left,
        }
    }

    pub(crate) fn notify_diff_editors(&self, cx: &mut Context<Self>) {
        self.diff_editor.update(cx, |_, cx| cx.notify());
        if let Some(lhs) = &self.lhs {
            lhs.editor.update(cx, |_, cx| cx.notify());
        }
    }

    /// Follows the diff being split or unsplit: sets the new left editor up for commenting and
    /// moves threads and drafts to the editor that now shows their lines.
    pub(crate) fn sync_lhs_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lhs_editor = self.splittable.read(cx).lhs_editor().cloned();
        if lhs_editor.as_ref().map(|editor| editor.entity_id())
            == self.lhs.as_ref().map(|lhs| lhs.editor.entity_id())
        {
            return;
        }
        let drafts = std::mem::take(&mut self.threads.drafts);
        self.remove_blocks(
            drafts
                .iter()
                .map(|draft| (draft.editor_side, draft.block_id)),
            cx,
        );
        self.remove_all_blocks(cx);
        self.lhs = lhs_editor.map(|editor| {
            let view = cx.weak_entity();
            editor.update(cx, |editor, cx| configure_comment_editor(editor, view, cx));
            let subscription = cx.subscribe_in(
                &editor,
                window,
                |this, _, event: &EditorEvent, window, cx| {
                    if let EditorEvent::DiffReviewRequested { range } = event {
                        this.start_draft(range.clone(), DiffSide::Left, window, cx);
                    }
                },
            );
            LhsEditor {
                editor,
                _subscription: subscription,
            }
        });
        self.sync_thread_blocks(cx);
        self.restore_drafts(drafts, cx);
        cx.notify();
    }

    /// Re-creates the inline thread blocks from the current pull request data.
    pub(crate) fn sync_thread_blocks(&mut self, cx: &mut Context<Self>) {
        let Some(pull_request) = self.pull_request.clone() else {
            return;
        };
        if !matches!(self.threads.diff_state, DiffState::Loaded) {
            return;
        }
        let old_blocks = self
            .threads
            .thread_blocks
            .drain()
            .map(|(_, block)| block)
            .collect::<Vec<_>>();
        self.remove_blocks(old_blocks, cx);
        self.threads.placed.clear();

        let rows = self.diff_rows(cx);
        let mut placements = Vec::new();
        for thread in &pull_request.threads {
            if !thread.is_on_diff() {
                continue;
            }
            let Some(line) = thread.line else { continue };
            if let Some((editor_side, anchor)) = rows.find(&thread.path, thread.diff_side, line) {
                placements.push((editor_side, anchor, thread.id.clone()));
            }
        }

        for editor_side in [DiffSide::Right, DiffSide::Left] {
            let side_placements = placements
                .iter()
                .filter(|(side, _, _)| *side == editor_side)
                .collect::<Vec<_>>();
            if side_placements.is_empty() {
                continue;
            }
            let Some(editor) = self.editor_for(editor_side).cloned() else {
                continue;
            };
            let blocks = side_placements
                .iter()
                .map(|(_, anchor, thread_id)| self.thread_block(*anchor, thread_id.clone(), cx))
                .collect::<Vec<_>>();
            let block_ids = editor.update(cx, |editor, cx| editor.insert_blocks(blocks, None, cx));
            for ((_, anchor, thread_id), block_id) in side_placements.into_iter().zip(block_ids) {
                self.threads
                    .thread_blocks
                    .insert(thread_id.clone(), (editor_side, block_id));
                self.threads
                    .placed
                    .push((editor_side, *anchor, thread_id.clone()));
            }
        }
        cx.notify();
    }

    fn thread_block(
        &self,
        anchor: Anchor,
        thread_id: String,
        cx: &mut Context<Self>,
    ) -> BlockProperties<Anchor> {
        let view = cx.weak_entity();
        BlockProperties {
            placement: BlockPlacement::Below(anchor),
            height: Some(1),
            style: BlockStyle::Sticky,
            render: Arc::new(move |cx| {
                let gutter_width = cx.margins.gutter.full_width();
                let element = view.upgrade().and_then(|entity| {
                    let this = entity.read(cx);
                    let pull_request = this.pull_request.clone()?;
                    let thread = pull_request
                        .threads
                        .iter()
                        .find(|thread| thread.id == thread_id)?;
                    Some(render_thread_card(
                        this,
                        thread,
                        false,
                        view.clone(),
                        cx.window,
                        cx.app,
                    ))
                });
                block_container(
                    gutter_width,
                    element.unwrap_or_else(|| div().into_any_element()),
                )
            }),
            priority: 0,
        }
    }

    pub(crate) fn render_files(&self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match &self.threads.diff_state {
            DiffState::NotLoaded | DiffState::Loading => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(Label::new("Loading changes…").color(Color::Muted))
                .into_any_element(),
            DiffState::Failed(error) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .p_4()
                .child(Label::new("Failed to load the diff").color(Color::Error))
                .child(
                    Label::new(error.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Button::new("pr-review-retry-diff", "Retry").on_click(cx.listener(
                        |this, _, window, cx| {
                            if let Some(pull_request) = this.pull_request.clone() {
                                this.load_diff(pull_request, window, cx);
                            }
                        },
                    )),
                )
                .into_any_element(),
            DiffState::Loaded => {
                let unplaced = self.pull_request.as_ref().map_or(0, |pull_request| {
                    pull_request
                        .threads
                        .iter()
                        .filter(|thread| !self.threads.is_placed(&thread.id))
                        .count()
                });
                let differing = self.threads.files_differing_from_working_tree();
                v_flex()
                    .size_full()
                    .when(differing > 0, |this| {
                        this.child(
                            h_flex()
                                .px_3()
                                .py_1()
                                .gap_2()
                                .border_b_1()
                                .border_color(cx.theme().colors().border_variant)
                                .child(
                                    Icon::new(IconName::Info)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(
                                    Label::new(if differing == 1 {
                                        "Code navigation is off in 1 file that differs from your checkout".to_string()
                                    } else {
                                        format!("Code navigation is off in {differing} files that differ from your checkout")
                                    })
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                )
                                .child(div().flex_1())
                                .child(
                                    Button::new("pr-review-banner-checkout", "Checkout")
                                        .label_size(LabelSize::Small)
                                        .disabled(self.busy.is_some())
                                        .tooltip(Tooltip::text(
                                            "Check out this pull request in the current repository",
                                        ))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.checkout(&crate::CheckoutPullRequest, window, cx)
                                        })),
                                )
                                .child(
                                    Button::new(
                                        "pr-review-banner-worktree",
                                        "Check Out in New Worktree",
                                    )
                                    .label_size(LabelSize::Small)
                                    .disabled(self.busy.is_some())
                                    .tooltip(Tooltip::text(
                                        "Check out this pull request in a separate worktree and open it",
                                    ))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.checkout_in_worktree(
                                            &crate::CheckoutPullRequestInWorktree,
                                            window,
                                            cx,
                                        )
                                    })),
                                ),
                        )
                    })
                    .when(unplaced > 0, |this| {
                        this.child(
                            h_flex()
                                .px_3()
                                .py_1()
                                .gap_2()
                                .border_b_1()
                                .border_color(cx.theme().colors().border_variant)
                                .child(
                                    Icon::new(IconName::Info)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(
                                    Label::new(format!(
                                        "{unplaced} outdated or file-level threads are listed in Conversation"
                                    ))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                ),
                        )
                    })
                    .child(div().flex_1().min_h_0().child(self.splittable.clone()))
                    .into_any_element()
            }
        }
    }

    pub(crate) fn start_draft(
        &mut self,
        range: Range<Anchor>,
        editor_side: DiffSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(snapshot) = self.snapshot_for(editor_side, cx) else {
            return;
        };
        let start_row = range.start.to_point(&snapshot).row;
        let end_row = range.end.to_point(&snapshot).row;
        let location = location_for_row(&self.threads, &snapshot, start_row)
            .zip(location_for_row(&self.threads, &snapshot, end_row))
            .context("Comments can only be added to lines of the diff")
            .and_then(|(start, end)| location_from_rows(start, end));
        let location = match location {
            Ok(location) => location,
            Err(error) => {
                self.show_error(error, cx);
                return;
            }
        };
        if let Some(existing) = self
            .threads
            .drafts
            .iter()
            .find(|draft| draft.location == location)
        {
            window.focus(&existing.editor.focus_handle(cx), cx);
            return;
        }

        let editor = new_composer("Leave a comment", window, cx);
        let draft_id = self.threads.next_draft_id;
        self.threads.next_draft_id += 1;
        let Some(block_id) = self.insert_draft_block(draft_id, editor_side, end_row, true, cx)
        else {
            return;
        };
        window.focus(&editor.focus_handle(cx), cx);
        self.threads.drafts.push(Draft {
            id: draft_id,
            editor_side,
            block_id,
            location,
            editor,
        });
        cx.notify();
    }

    fn insert_draft_block(
        &mut self,
        draft_id: usize,
        editor_side: DiffSide,
        end_row: u32,
        autoscroll: bool,
        cx: &mut Context<Self>,
    ) -> Option<CustomBlockId> {
        let snapshot = self.snapshot_for(editor_side, cx)?;
        let anchor = snapshot.anchor_after(Point::new(
            end_row,
            snapshot.line_len(MultiBufferRow(end_row)),
        ));
        self.insert_draft_block_at(draft_id, editor_side, anchor, autoscroll, cx)
    }

    fn insert_draft_block_at(
        &mut self,
        draft_id: usize,
        editor_side: DiffSide,
        anchor: Anchor,
        autoscroll: bool,
        cx: &mut Context<Self>,
    ) -> Option<CustomBlockId> {
        let editor = self.editor_for(editor_side)?.clone();
        let view = cx.weak_entity();
        let block = BlockProperties {
            placement: BlockPlacement::Below(anchor),
            height: Some(1),
            style: BlockStyle::Sticky,
            render: Arc::new(move |cx| {
                let gutter_width = cx.margins.gutter.full_width();
                let element = view.upgrade().and_then(|entity| {
                    let this = entity.read(cx);
                    let draft = this
                        .threads
                        .drafts
                        .iter()
                        .find(|draft| draft.id == draft_id)?;
                    Some(render_draft_card(this, draft, view.clone(), cx.app))
                });
                block_container(
                    gutter_width,
                    element.unwrap_or_else(|| div().into_any_element()),
                )
            }),
            priority: 1,
        };
        editor.update(cx, |editor, cx| {
            editor
                .insert_blocks([block], autoscroll.then(Autoscroll::fit), cx)
                .into_iter()
                .next()
        })
    }

    /// Puts drafts back after the diff was rebuilt, reporting those whose lines are gone so
    /// their text is not lost silently.
    fn restore_drafts(&mut self, drafts: Vec<Draft>, cx: &mut Context<Self>) {
        if drafts.is_empty() {
            return;
        }
        let rows = self.diff_rows(cx);
        let mut lost = Vec::new();
        for draft in drafts {
            let location = &draft.location;
            let end = rows.find(&location.path, location.side, location.line);
            let start_visible = location
                .start
                .is_none_or(|(line, side)| rows.find(&location.path, side, line).is_some());
            let placed = match end {
                Some((editor_side, anchor)) if start_visible => self
                    .insert_draft_block_at(draft.id, editor_side, anchor, false, cx)
                    .map(|block_id| (editor_side, block_id)),
                _ => None,
            };
            match placed {
                Some((editor_side, block_id)) => self.threads.drafts.push(Draft {
                    editor_side,
                    block_id,
                    ..draft
                }),
                None => {
                    let text = draft.editor.read(cx).text(cx);
                    if !text.trim().is_empty() {
                        lost.push(format!("{}:{}\n{}", location.path, location.line, text));
                    }
                }
            }
        }
        if !lost.is_empty() {
            self.show_error(
                anyhow!(
                    "The pull request changed and these draft comments no longer match its \
                     diff:\n\n{}",
                    lost.join("\n\n")
                ),
                cx,
            );
        }
    }

    pub(crate) fn add_comment_action(
        &mut self,
        _: &AddComment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.threads.diff_state, DiffState::Loaded) {
            return;
        }
        self.tab = crate::pr_view::Tab::Files;
        let editor_side = self.focused_editor_side(cx);
        let Some(editor) = self.editor_for(editor_side).cloned() else {
            return;
        };
        let range = editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let selection = editor
                .selections
                .newest::<Point>(&editor.display_snapshot(cx));
            let range = selection.range();
            let end_row = if range.end.column == 0 && range.end.row > range.start.row {
                range.end.row - 1
            } else {
                range.end.row
            };
            snapshot.anchor_after(Point::new(range.start.row, 0))
                ..snapshot.anchor_before(Point::new(end_row, 0))
        });
        self.start_draft(range, editor_side, window, cx);
    }

    fn jump_to_thread(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.threads.placed.is_empty() {
            return;
        }
        self.tab = crate::pr_view::Tab::Files;
        // Both editors of a split diff keep matching lines on the same display row, so display
        // rows order threads across them.
        let display_row = |editor: &Entity<Editor>, anchor: Anchor, cx: &mut Context<Self>| {
            editor.update(cx, |editor, cx| {
                anchor.to_display_point(&editor.display_snapshot(cx)).row()
            })
        };
        let cursor_side = self.focused_editor_side(cx);
        let Some(cursor_editor) = self.editor_for(cursor_side).cloned() else {
            return;
        };
        let cursor = cursor_editor.read(cx).selections.newest_anchor().head();
        let cursor_row = display_row(&cursor_editor, cursor, cx);
        let mut targets: Vec<(DisplayRow, DiffSide, Anchor)> = Vec::new();
        for (editor_side, anchor, _) in self.threads.placed.clone() {
            if let Some(editor) = self.editor_for(editor_side).cloned() {
                targets.push((display_row(&editor, anchor, cx), editor_side, anchor));
            }
        }
        targets.sort_by_key(|(row, _, _)| *row);
        let target = if forward {
            targets
                .iter()
                .find(|(row, _, _)| *row > cursor_row)
                .or_else(|| targets.first())
        } else {
            targets
                .iter()
                .rev()
                .find(|(row, _, _)| *row < cursor_row)
                .or_else(|| targets.last())
        };
        let Some(&(_, editor_side, anchor)) = target else {
            return;
        };
        let Some(editor) = self.editor_for(editor_side).cloned() else {
            return;
        };
        editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let row = anchor.to_point(&snapshot).row;
            let target = snapshot.anchor_before(Point::new(row, 0));
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()),
                window,
                cx,
                |selections| selections.select_anchor_ranges([target..target]),
            );
        });
        window.focus(&editor.focus_handle(cx), cx);
        cx.notify();
    }

    pub(crate) fn next_thread(
        &mut self,
        _: &NextThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.jump_to_thread(true, window, cx);
    }

    pub(crate) fn previous_thread(
        &mut self,
        _: &PreviousThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.jump_to_thread(false, window, cx);
    }

    pub(crate) fn open_file(&mut self, _: &OpenFile, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor_for(self.focused_editor_side(cx)).cloned() else {
            return;
        };
        let target = editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let head = editor
                .selections
                .newest::<Point>(&editor.display_snapshot(cx))
                .head();
            location_for_row(&self.threads, &snapshot, head.row)
        });
        let Some((path, side, line)) = target else {
            return;
        };
        let Ok(rel_path) = RelPath::from_unix_str(&path) else {
            return;
        };
        let Some(project_path) = self
            .local
            .repository
            .read(cx)
            .repo_path_to_project_path(&git::repository::RepoPath::from_rel_path(rel_path), cx)
        else {
            self.show_error(anyhow::anyhow!("{path} is not part of the project"), cx);
            return;
        };
        let row = if side == DiffSide::Right {
            line.saturating_sub(1)
        } else {
            0
        };
        open_project_path(self.workspace.clone(), project_path, row, window, cx);
    }

    pub(crate) fn set_file_viewed(
        &mut self,
        path: String,
        viewed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pull_request) = self.pull_request.clone() else {
            return;
        };
        self.threads.viewed_overrides.insert(path.clone(), viewed);
        self.fold_file(&path, viewed, cx);
        cx.notify();
        let pull_request_id = pull_request.id.clone();
        let task_path = path.clone();
        let task = cx.background_spawn(async move {
            github::set_file_viewed(&pull_request_id, &task_path, viewed).await
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Err(error) = task.await {
                this.update(cx, |this, cx| {
                    this.threads.viewed_overrides.remove(&path);
                    this.fold_file(&path, !viewed, cx);
                    this.show_error(error, cx);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn fold_file(&mut self, path: &str, folded: bool, cx: &mut Context<Self>) {
        let Some(buffer_id) = self
            .threads
            .files
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.buffer_id)
        else {
            return;
        };
        self.diff_editor.update(cx, |editor, cx| {
            if folded {
                editor.fold_buffer(buffer_id, cx);
            } else {
                editor.unfold_buffer(buffer_id, cx);
            }
        });
    }

    pub(crate) fn open_reply(
        &mut self,
        thread_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self
            .threads
            .reply_editors
            .entry(thread_id.to_string())
            .or_insert_with(|| new_composer("Reply…", window, cx))
            .clone();
        window.focus(&editor.focus_handle(cx), cx);
        cx.notify();
    }

    pub(crate) fn start_edit(
        &mut self,
        comment_id: &str,
        kind: CommentKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pull_request) = self.pull_request.clone() else {
            return;
        };
        let body = match kind {
            CommentKind::Review => pull_request
                .threads
                .iter()
                .flat_map(|thread| &thread.comments)
                .find(|comment| comment.id == comment_id)
                .map(|comment| comment.body.clone()),
            CommentKind::Issue => pull_request
                .comments
                .iter()
                .find(|comment| comment.id == comment_id)
                .map(|comment| comment.body.clone()),
        };
        let Some(body) = body else {
            return;
        };
        let editor = new_composer("Edit comment", window, cx);
        editor.update(cx, |editor, cx| editor.set_text(body, window, cx));
        window.focus(&editor.focus_handle(cx), cx);
        self.threads
            .edit_editors
            .insert(comment_id.to_string(), editor);
        cx.notify();
    }

    pub(crate) fn delete_comment(
        &mut self,
        comment_id: &str,
        kind: CommentKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let comment_id = comment_id.to_string();
        self.run_mutation(
            "Deleting comment…",
            window,
            cx,
            move |_| async move {
                match kind {
                    CommentKind::Review => github::delete_review_comment(&comment_id).await,
                    CommentKind::Issue => github::delete_issue_comment(&comment_id).await,
                }
            },
            |_, _, _| {},
        );
    }

    pub(crate) fn set_thread_resolved(
        &mut self,
        thread_id: &str,
        resolved: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread_id = thread_id.to_string();
        self.run_mutation(
            if resolved {
                "Resolving…"
            } else {
                "Unresolving…"
            },
            window,
            cx,
            {
                let thread_id = thread_id.clone();
                move |_| async move { github::set_thread_resolved(&thread_id, resolved).await }
            },
            move |this, _, _| {
                if resolved {
                    this.threads.expanded_resolved.remove(&thread_id);
                } else {
                    this.threads.expanded_resolved.insert(thread_id);
                }
            },
        );
    }

    pub(crate) fn toggle_resolved_expanded(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        if !self.threads.expanded_resolved.remove(thread_id) {
            self.threads.expanded_resolved.insert(thread_id.to_string());
        }
        self.notify_diff_editors(cx);
        cx.notify();
    }

    pub(crate) fn cancel_composer(
        &mut self,
        target: &ComposerTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            ComposerTarget::Conversation => {
                self.conversation_composer
                    .update(cx, |editor, cx| editor.clear(window, cx));
            }
            ComposerTarget::NewThread(draft_id) => {
                if let Some(index) = self
                    .threads
                    .drafts
                    .iter()
                    .position(|draft| draft.id == *draft_id)
                {
                    let draft = self.threads.drafts.remove(index);
                    self.remove_blocks([(draft.editor_side, draft.block_id)], cx);
                    let editor = self
                        .editor_for(draft.editor_side)
                        .unwrap_or(&self.diff_editor);
                    window.focus(&editor.focus_handle(cx), cx);
                } else {
                    window.focus(&self.diff_editor.focus_handle(cx), cx);
                }
            }
            ComposerTarget::Reply(thread_id) => {
                self.threads.reply_editors.remove(thread_id);
            }
            ComposerTarget::EditReviewComment(comment_id)
            | ComposerTarget::EditIssueComment(comment_id) => {
                self.threads.edit_editors.remove(comment_id);
            }
        }
        self.notify_diff_editors(cx);
        cx.notify();
    }

    pub(crate) fn submit_composer(
        &mut self,
        target: &ComposerTarget,
        mode: CommentMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = match target {
            ComposerTarget::Conversation => Some(self.conversation_composer.clone()),
            ComposerTarget::NewThread(draft_id) => self
                .threads
                .drafts
                .iter()
                .find(|draft| draft.id == *draft_id)
                .map(|draft| draft.editor.clone()),
            ComposerTarget::Reply(thread_id) => self.threads.reply_editors.get(thread_id).cloned(),
            ComposerTarget::EditReviewComment(comment_id)
            | ComposerTarget::EditIssueComment(comment_id) => {
                self.threads.edit_editors.get(comment_id).cloned()
            }
        };
        let Some(editor) = editor else {
            return;
        };
        let body = editor.read(cx).text(cx).trim().to_string();
        if body.is_empty() {
            return;
        }
        let finished_target = target.clone();
        let on_success = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            this.cancel_composer(&finished_target, window, cx);
        };
        match target.clone() {
            ComposerTarget::Conversation => self.submit_conversation_comment(window, cx),
            ComposerTarget::NewThread(draft_id) => {
                let Some(location) = self
                    .threads
                    .drafts
                    .iter()
                    .find(|draft| draft.id == draft_id)
                    .map(|draft| draft.location.clone())
                else {
                    return;
                };
                self.run_mutation(
                    match mode {
                        CommentMode::Single => "Commenting…",
                        CommentMode::Review => "Adding review comment…",
                    },
                    window,
                    cx,
                    move |pull_request| async move {
                        github::add_review_thread(&pull_request, &location, &body, mode).await
                    },
                    on_success,
                );
            }
            ComposerTarget::Reply(thread_id) => {
                self.run_mutation(
                    "Replying…",
                    window,
                    cx,
                    move |pull_request| async move {
                        github::reply_to_thread(&pull_request, &thread_id, &body, mode).await
                    },
                    on_success,
                );
            }
            ComposerTarget::EditReviewComment(comment_id) => {
                self.run_mutation(
                    "Updating comment…",
                    window,
                    cx,
                    move |_| async move { github::update_review_comment(&comment_id, &body).await },
                    on_success,
                );
            }
            ComposerTarget::EditIssueComment(comment_id) => {
                self.run_mutation(
                    "Updating comment…",
                    window,
                    cx,
                    move |_| async move { github::update_issue_comment(&comment_id, &body).await },
                    on_success,
                );
            }
        }
    }
}

fn open_project_path(
    workspace: WeakEntity<Workspace>,
    project_path: ProjectPath,
    row: u32,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    let open = workspace.update(cx, |workspace, cx| {
        workspace.open_path(project_path, None, true, window, cx)
    });
    window
        .spawn(cx, async move |cx| {
            let item = open.await?;
            if let Some(editor) = item.downcast::<Editor>() {
                editor.update_in(cx, |editor, window, cx| {
                    let point = Point::new(row, 0);
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()),
                        window,
                        cx,
                        |selections| selections.select_ranges([point..point]),
                    );
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

fn block_container(gutter_width: Pixels, element: AnyElement) -> AnyElement {
    div()
        .w_full()
        .pl(gutter_width)
        .pr_4()
        .py_1()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(element)
        .into_any_element()
}

fn element_id(prefix: &str, id: &str) -> SharedString {
    SharedString::from(format!("{prefix}-{id}"))
}

pub(crate) fn render_comment_actions(
    comment_id: &str,
    can_update: bool,
    can_delete: bool,
    kind: CommentKind,
    view: WeakEntity<PullRequestView>,
    editing: bool,
) -> impl IntoElement {
    h_flex()
        .gap_0p5()
        .when(can_update && !editing, |this| {
            let view = view.clone();
            let comment_id = comment_id.to_string();
            this.child(
                IconButton::new(element_id("pr-edit", &comment_id), IconName::Pencil)
                    .icon_size(IconSize::XSmall)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text("Edit"))
                    .on_click(move |_, window, cx| {
                        view.update(cx, |view, cx| {
                            view.start_edit(&comment_id, kind, window, cx)
                        })
                        .ok();
                    }),
            )
        })
        .when(can_delete && !editing, |this| {
            let comment_id = comment_id.to_string();
            this.child(
                IconButton::new(element_id("pr-delete", &comment_id), IconName::Trash)
                    .icon_size(IconSize::XSmall)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text("Delete"))
                    .on_click(move |_, window, cx| {
                        let answer = window.prompt(
                            PromptLevel::Warning,
                            "Delete this comment?",
                            None,
                            &["Delete", "Cancel"],
                            cx,
                        );
                        let view = view.clone();
                        let comment_id = comment_id.clone();
                        window
                            .spawn(cx, async move |cx| {
                                if answer.await != Ok(0) {
                                    return;
                                }
                                view.update_in(cx, |view, window, cx| {
                                    view.delete_comment(&comment_id, kind, window, cx)
                                })
                                .ok();
                            })
                            .detach();
                    }),
            )
        })
}

fn render_review_comment(
    view: &PullRequestView,
    comment: &ReviewComment,
    handle: WeakEntity<PullRequestView>,
    window: &Window,
    cx: &App,
) -> AnyElement {
    let editing = view.threads.edit_editor(&comment.id);
    let actions = h_flex()
        .gap_1()
        .when(comment.is_pending, |this| {
            this.child(
                Label::new("Pending")
                    .size(LabelSize::XSmall)
                    .color(Color::Warning),
            )
        })
        .child(render_comment_actions(
            &comment.id,
            comment.viewer_can_update,
            comment.viewer_can_delete,
            CommentKind::Review,
            handle.clone(),
            editing.is_some(),
        ));
    v_flex()
        .gap_1()
        .child(render_comment_header(
            &comment.author,
            &comment.created_at,
            Some(actions.into_any_element()),
            cx,
        ))
        .child(match editing {
            Some(editor) => render_composer(
                &editor,
                ComposerTarget::EditReviewComment(comment.id.clone()),
                "Update Comment",
                None,
                true,
                handle,
                view.busy.is_some(),
                cx,
            )
            .into_any_element(),
            None => div()
                .pl(px(26.))
                .child(view.render_markdown(&comment.id, window, cx))
                .into_any_element(),
        })
        .into_any_element()
}

pub(crate) fn render_thread_card(
    view: &PullRequestView,
    thread: &ReviewThread,
    show_location: bool,
    handle: WeakEntity<PullRequestView>,
    window: &Window,
    cx: &App,
) -> AnyElement {
    let colors = cx.theme().colors();
    let collapsed = thread.is_resolved && !view.threads.expanded_resolved.contains(&thread.id);
    let busy = view.busy.is_some();
    let has_pending_review = view
        .pull_request
        .as_ref()
        .is_some_and(|pull_request| pull_request.pending_review().is_some());

    let location = show_location.then(|| {
        let line = thread
            .display_line()
            .map(|line| format!(":{line}"))
            .unwrap_or_default();
        h_flex()
            .gap_1()
            .child(
                Icon::new(IconName::File)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            )
            .child(
                Label::new(format!("{}{line}", thread.path))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .when(thread.is_outdated, |this| {
                this.child(
                    Label::new("Outdated")
                        .size(LabelSize::XSmall)
                        .color(Color::Warning),
                )
            })
            .when(thread.subject == ThreadSubject::File, |this| {
                this.child(
                    Label::new("File comment")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
            })
    });

    let resolved_header = thread.is_resolved.then(|| {
        let thread_id = thread.id.clone();
        let handle = handle.clone();
        let first = thread.comments.first();
        let summary = first
            .map(|comment| {
                let first_line = comment.body.lines().next().unwrap_or_default();
                format!(
                    "{}: {}",
                    github::author_login(&comment.author),
                    util::truncate_and_trailoff(first_line, 80)
                )
            })
            .unwrap_or_default();
        h_flex()
            .id(element_id("pr-resolved", &thread.id))
            .gap_1()
            .cursor_pointer()
            .on_click(move |_, _, cx| {
                handle
                    .update(cx, |view, cx| view.toggle_resolved_expanded(&thread_id, cx))
                    .ok();
            })
            .child(
                Icon::new(if collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .size(IconSize::Small)
                .color(Color::Muted),
            )
            .child(
                Label::new("Resolved")
                    .size(LabelSize::Small)
                    .color(Color::Success),
            )
            .when(collapsed, |this| {
                this.child(
                    Label::new(summary)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
            })
    });

    let footer = (!collapsed).then(|| {
        let reply_editor = view.threads.reply_editors.get(&thread.id).cloned();
        match reply_editor {
            Some(editor) => render_composer(
                &editor,
                ComposerTarget::Reply(thread.id.clone()),
                comment_mode_label(CommentMode::Review, has_pending_review),
                (!has_pending_review).then(|| comment_mode_label(CommentMode::Single, false)),
                true,
                handle.clone(),
                busy,
                cx,
            )
            .into_any_element(),
            None => {
                let reply_thread_id = thread.id.clone();
                let resolve_thread_id = thread.id.clone();
                let reply_handle = handle.clone();
                let resolve_handle = handle.clone();
                let can_toggle = if thread.is_resolved {
                    thread.viewer_can_unresolve
                } else {
                    thread.viewer_can_resolve
                };
                h_flex()
                    .gap_1()
                    .when(thread.viewer_can_reply, |this| {
                        this.child(
                            h_flex()
                                .id(element_id("pr-reply", &thread.id))
                                .flex_1()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .border_1()
                                .border_color(colors.border_variant)
                                .bg(colors.editor_background)
                                .cursor_text()
                                .child(
                                    Label::new("Reply…")
                                        .size(LabelSize::Small)
                                        .color(Color::Placeholder),
                                )
                                .on_click(move |_, window, cx| {
                                    reply_handle
                                        .update(cx, |view, cx| {
                                            view.open_reply(&reply_thread_id, window, cx)
                                        })
                                        .ok();
                                }),
                        )
                    })
                    .when(can_toggle, |this| {
                        let resolved = thread.is_resolved;
                        this.child(
                            Button::new(
                                element_id("pr-resolve", &thread.id),
                                if resolved {
                                    "Unresolve"
                                } else {
                                    "Resolve Conversation"
                                },
                            )
                            .label_size(LabelSize::Small)
                            .disabled(busy)
                            .on_click(move |_, window, cx| {
                                resolve_handle
                                    .update(cx, |view, cx| {
                                        view.set_thread_resolved(
                                            &resolve_thread_id,
                                            !resolved,
                                            window,
                                            cx,
                                        )
                                    })
                                    .ok();
                            }),
                        )
                    })
                    .into_any_element()
            }
        }
    });

    v_flex()
        .id(element_id("pr-thread", &thread.id))
        .w_full()
        .max_w(rems(56.))
        .p_2()
        .gap_2()
        .rounded_md()
        .border_1()
        .border_color(if thread.is_pending() {
            colors.border_focused
        } else {
            colors.border
        })
        .bg(colors.surface_background)
        .children(location)
        .children(resolved_header)
        .when(!collapsed, |this| {
            this.children(
                thread.comments.iter().map(|comment| {
                    render_review_comment(view, comment, handle.clone(), window, cx)
                }),
            )
        })
        .children(footer)
        .into_any_element()
}

fn render_draft_card(
    view: &PullRequestView,
    draft: &Draft,
    handle: WeakEntity<PullRequestView>,
    cx: &App,
) -> AnyElement {
    let colors = cx.theme().colors();
    let has_pending_review = view
        .pull_request
        .as_ref()
        .is_some_and(|pull_request| pull_request.pending_review().is_some());
    let side = |side: DiffSide| match side {
        DiffSide::Left => "old",
        DiffSide::Right => "new",
    };
    let label = match draft.location.start {
        Some((start, start_side)) => format!(
            "Comment on lines {}{}–{}{} ({} → {})",
            if start_side == DiffSide::Left {
                "L"
            } else {
                "R"
            },
            start,
            if draft.location.side == DiffSide::Left {
                "L"
            } else {
                "R"
            },
            draft.location.line,
            side(start_side),
            side(draft.location.side)
        ),
        None => format!(
            "Comment on line {}{} ({} file)",
            if draft.location.side == DiffSide::Left {
                "L"
            } else {
                "R"
            },
            draft.location.line,
            side(draft.location.side)
        ),
    };
    v_flex()
        .w_full()
        .max_w(rems(56.))
        .p_2()
        .gap_2()
        .rounded_md()
        .border_1()
        .border_color(colors.border_focused)
        .bg(colors.surface_background)
        .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
        .child(render_composer(
            &draft.editor,
            ComposerTarget::NewThread(draft.id),
            comment_mode_label(CommentMode::Review, has_pending_review),
            (!has_pending_review).then(|| comment_mode_label(CommentMode::Single, false)),
            true,
            handle,
            view.busy.is_some(),
            cx,
        ))
        .into_any_element()
}

/// A comment editor with its buttons. The primary button adds to the pending review (or
/// submits the conversation comment / edit); the secondary one posts immediately.
pub(crate) fn render_composer(
    editor: &Entity<Editor>,
    target: ComposerTarget,
    primary_label: &'static str,
    secondary_label: Option<&'static str>,
    show_cancel: bool,
    view: WeakEntity<PullRequestView>,
    busy: bool,
    cx: &App,
) -> impl IntoElement {
    let colors = cx.theme().colors();
    let focus_handle = editor.focus_handle(cx);
    let id_suffix = match &target {
        ComposerTarget::Conversation => "conversation".to_string(),
        ComposerTarget::NewThread(id) => format!("draft-{id}"),
        ComposerTarget::Reply(id) => format!("reply-{id}"),
        ComposerTarget::EditReviewComment(id) | ComposerTarget::EditIssueComment(id) => {
            format!("edit-{id}")
        }
    };
    let has_secondary = secondary_label.is_some();
    let primary_mode = match target {
        ComposerTarget::NewThread(_) | ComposerTarget::Reply(_) => CommentMode::Review,
        ComposerTarget::Conversation
        | ComposerTarget::EditReviewComment(_)
        | ComposerTarget::EditIssueComment(_) => CommentMode::Single,
    };

    let submit = {
        let view = view.clone();
        let target = target.clone();
        move |mode: CommentMode, window: &mut Window, cx: &mut App| {
            view.update(cx, |view, cx| {
                view.submit_composer(&target, mode, window, cx)
            })
            .ok();
        }
    };
    let cancel = {
        move |window: &mut Window, cx: &mut App| {
            view.update(cx, |view, cx| view.cancel_composer(&target, window, cx))
                .ok();
        }
    };

    v_flex()
        .key_context("PrReviewComposer")
        .on_action({
            let submit = submit.clone();
            move |_: &SubmitComment, window, cx| submit(primary_mode, window, cx)
        })
        .on_action({
            let submit = submit.clone();
            move |_: &SubmitSingleComment, window, cx| {
                submit(
                    if has_secondary {
                        CommentMode::Single
                    } else {
                        primary_mode
                    },
                    window,
                    cx,
                )
            }
        })
        .on_action({
            let cancel = cancel.clone();
            move |_: &CancelComment, window, cx| cancel(window, cx)
        })
        .w_full()
        .gap_1()
        .child(
            div()
                .px_2()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(colors.border_variant)
                .bg(colors.editor_background)
                .child(editor.clone()),
        )
        .child(
            h_flex()
                .gap_1()
                .justify_end()
                .when(show_cancel, |this| {
                    let cancel = cancel.clone();
                    this.child(
                        Button::new(element_id("pr-cancel", &id_suffix), "Cancel")
                            .label_size(LabelSize::Small)
                            .on_click(move |_, window, cx| cancel(window, cx)),
                    )
                })
                .when_some(secondary_label, |this, label| {
                    let submit = submit.clone();
                    this.child(
                        Button::new(element_id("pr-secondary", &id_suffix), label)
                            .label_size(LabelSize::Small)
                            .disabled(busy)
                            .key_binding(
                                ui::KeyBinding::for_action_in(
                                    &SubmitSingleComment,
                                    &focus_handle,
                                    cx,
                                )
                                .map(|binding| binding.size(rems_from_px(12_f32))),
                            )
                            .on_click(move |_, window, cx| submit(CommentMode::Single, window, cx)),
                    )
                })
                .child({
                    let submit = submit.clone();
                    Button::new(element_id("pr-primary", &id_suffix), primary_label)
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Filled)
                        .disabled(busy)
                        .key_binding(
                            ui::KeyBinding::for_action_in(&SubmitComment, &focus_handle, cx)
                                .map(|binding| binding.size(rems_from_px(12_f32))),
                        )
                        .on_click(move |_, window, cx| submit(primary_mode, window, cx))
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalRepository, pr_view::Tab, test_support::fixture};
    use gpui::{TestAppContext, VisualTestContext};
    use project::FakeFs;
    use serde_json::json;
    use settings::{DiffViewStyle, SettingsStore};
    use std::path::Path;
    use util::path;
    use workspace::MultiWorkspace;

    fn init_test(cx: &mut TestAppContext) {
        init_test_with_style(DiffViewStyle::Unified, cx);
    }

    fn init_test_with_style(style: DiffViewStyle, cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(style);
                });
            });
        });
    }

    async fn open_fixture(
        cx: &mut TestAppContext,
    ) -> (Entity<PullRequestView>, &mut VisualTestContext) {
        let (pull_request, diff) = fixture();
        open_view(pull_request, diff, cx).await
    }

    async fn open_view(
        pull_request: PullRequest,
        diff: PrDiff,
        cx: &mut TestAppContext,
    ) -> (Entity<PullRequestView>, &mut VisualTestContext) {
        open_view_with_working_tree(pull_request, diff, "one\n2\nthree\nfour\nfive\n", cx).await
    }

    async fn open_view_with_working_tree<'a>(
        pull_request: PullRequest,
        diff: PrDiff,
        lib_rs: &str,
        cx: &'a mut TestAppContext,
    ) -> (Entity<PullRequestView>, &'a mut VisualTestContext) {
        init_test(cx);
        open_initialized_view(pull_request, diff, lib_rs, cx).await
    }

    async fn open_split_fixture(
        cx: &mut TestAppContext,
    ) -> (Entity<PullRequestView>, &mut VisualTestContext) {
        init_test_with_style(DiffViewStyle::Split, cx);
        let (pull_request, diff) = fixture();
        open_initialized_view(pull_request, diff, "one\n2\nthree\nfour\nfive\n", cx).await
    }

    async fn open_initialized_view<'a>(
        pull_request: PullRequest,
        diff: PrDiff,
        lib_rs: &str,
        cx: &'a mut TestAppContext,
    ) -> (Entity<PullRequestView>, &'a mut VisualTestContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".git": {}, "src": { "lib.rs": lib_rs } }),
        )
        .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_handle = cx.entity();
            let local = LocalRepository {
                repository,
                work_dir: Path::new(path!("/project")).into(),
            };
            let repo = pull_request.repo.clone();
            let view = cx.new(|cx| {
                let mut view = PullRequestView::new(
                    repo,
                    7,
                    local,
                    project.clone(),
                    workspace_handle,
                    window,
                    cx,
                );
                view.set_test_data(pull_request, diff, window, cx);
                view
            });
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        cx.run_until_parked();
        (view, cx)
    }

    fn lib_rs_disk_state(view: &PullRequestView, cx: &App) -> DiskState {
        let file = view
            .threads
            .files
            .iter()
            .find(|file| file.path == "src/lib.rs")
            .expect("src/lib.rs in diff");
        let buffer = view
            .multibuffer
            .read(cx)
            .buffer(file.buffer_id)
            .expect("buffer");
        buffer.read(cx).file().expect("file").disk_state()
    }

    fn block_side(view: &PullRequestView, thread_id: &str) -> Option<DiffSide> {
        view.threads
            .thread_blocks
            .get(thread_id)
            .map(|(side, _)| *side)
    }

    #[gpui::test]
    async fn test_going_back_after_jumping_out_returns_to_the_pull_request(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = open_fixture(cx).await;
        view.update_in(cx, |view, window, cx| view.set_tab(Tab::Files, window, cx));
        cx.run_until_parked();
        let selected_row = view.update_in(cx, |view, window, cx| {
            let snapshot = view.multibuffer.read(cx).snapshot(cx);
            let row = visible_rows(&view.threads, &snapshot)
                [&("src/lib.rs".to_string(), DiffSide::Right, 4)];
            view.diff_editor.update(cx, |editor, cx| {
                editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                    selections.select_ranges([Point::new(row, 0)..Point::new(row, 0)])
                });
            });
            row
        });
        let workspace = view.read_with(cx, |view, _| view.workspace.upgrade().unwrap());
        let lib_rs = workspace.read_with(cx, |workspace, cx| {
            let worktree = workspace.project().read(cx).worktrees(cx).next().unwrap();
            ProjectPath {
                worktree_id: worktree.read(cx).id(),
                path: RelPath::from_unix_str("src/lib.rs").unwrap().into_arc(),
            }
        });

        jump_away_and_back(&workspace, &view, &lib_rs, cx).await;
        view.read_with(cx, |view, cx| {
            assert!(view.tab == Tab::Files);
            let snapshot = view.multibuffer.read(cx).snapshot(cx);
            let head = view.diff_editor.read(cx).selections.newest_anchor().head();
            assert_eq!(head.to_point(&snapshot).row, selected_row);
        });

        view.update_in(cx, |view, window, cx| {
            view.set_tab(Tab::Conversation, window, cx)
        });
        jump_away_and_back(&workspace, &view, &lib_rs, cx).await;
        view.read_with(cx, |view, _| assert!(view.tab == Tab::Conversation));
    }

    /// The editor that workspace actions, like adding the selection to an agent thread, find
    /// through the active item, and whether it has focus, which those actions also check.
    fn active_editor(
        view: &Entity<PullRequestView>,
        cx: &mut VisualTestContext,
    ) -> Option<(Entity<Editor>, bool)> {
        let workspace = view.read_with(cx, |view, _| view.workspace.upgrade().unwrap());
        cx.update(|window, cx| {
            let editor = workspace.read(cx).active_item(cx)?.act_as::<Editor>(cx)?;
            let focused = editor.focus_handle(cx).is_focused(window);
            Some((editor, focused))
        })
    }

    #[gpui::test]
    async fn test_workspace_finds_the_focused_diff_editor(cx: &mut TestAppContext) {
        let (view, cx) = open_split_fixture(cx).await;
        assert!(
            active_editor(&view, cx).is_none(),
            "the conversation tab has no editor"
        );

        view.update_in(cx, |view, window, cx| view.set_tab(Tab::Files, window, cx));
        cx.run_until_parked();
        let (editor, focused) = active_editor(&view, cx).unwrap();
        assert_eq!(
            editor.entity_id(),
            view.read_with(cx, |view, _| view.diff_editor.entity_id())
        );
        assert!(focused);

        let lhs = view.read_with(cx, |view, _| view.lhs.as_ref().unwrap().editor.clone());
        cx.update(|window, cx| window.focus(&lhs.focus_handle(cx), cx));
        cx.run_until_parked();
        let (editor, focused) = active_editor(&view, cx).unwrap();
        assert_eq!(editor.entity_id(), lhs.entity_id());
        assert!(focused);
    }

    #[gpui::test]
    async fn test_find_searches_the_diff(cx: &mut TestAppContext) {
        let (view, cx) = open_fixture(cx).await;
        view.update_in(cx, |view, window, cx| view.set_tab(Tab::Files, window, cx));
        cx.run_until_parked();
        let workspace = view.read_with(cx, |view, _| view.workspace.upgrade().unwrap());
        let searchable = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item(cx)?.to_searchable_item_handle(cx)
            })
            .expect("the pull request should be searchable");
        let query = Arc::new(
            project::search::SearchQuery::text(
                "three",
                false,
                false,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )
            .unwrap(),
        );
        let matches = cx
            .update(|window, cx| searchable.find_matches(query, window, cx))
            .await;
        // `three` is an unchanged line of src/lib.rs, shown once in the unified diff.
        assert_eq!(matches.len(), 1);
    }

    /// Opens `path` in the workspace, as a jump to a definition would, then goes back.
    async fn jump_away_and_back(
        workspace: &Entity<Workspace>,
        view: &Entity<PullRequestView>,
        path: &ProjectPath,
        cx: &mut VisualTestContext,
    ) {
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(path.clone(), None, true, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let left = workspace.read_with(cx, |workspace, cx| {
            workspace.active_item_as::<PullRequestView>(cx).is_none()
        });
        assert!(left, "the jump should leave the pull request");
        workspace
            .update_in(cx, |workspace, window, cx| {
                let pane = workspace.active_pane().downgrade();
                workspace.go_back(pane, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let active = workspace.read_with(cx, |workspace, cx| {
            workspace.active_item_as::<PullRequestView>(cx)
        });
        assert_eq!(
            active.map(|active| active.entity_id()),
            Some(view.entity_id()),
            "going back should return to the pull request"
        );
    }

    #[gpui::test]
    async fn test_split_diff_shows_left_threads_and_drafts_in_left_editor(cx: &mut TestAppContext) {
        let (view, cx) = open_split_fixture(cx).await;
        view.update_in(cx, |view, window, cx| view.set_tab(Tab::Files, window, cx));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert!(view.lhs.is_some(), "the diff should be split");
            assert_eq!(block_side(view, "T_left"), Some(DiffSide::Left));
            assert_eq!(block_side(view, "T_right"), Some(DiffSide::Right));
            assert!(view.threads.is_placed("T_resolved"));
            assert!(view.threads.is_placed("T_pending"));
        });

        view.update_in(cx, |view, window, cx| {
            let snapshot = view.snapshot_for(DiffSide::Left, cx).unwrap();
            let rows = visible_rows(&view.threads, &snapshot);
            let row = rows[&("docs/old.md".to_string(), DiffSide::Left, 1)];
            let anchor = snapshot.anchor_after(Point::new(row, 0));
            view.start_draft(anchor..anchor, DiffSide::Left, window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let draft = &view.threads.drafts[0];
            assert_eq!(draft.editor_side, DiffSide::Left);
            assert_eq!(draft.location.path, "docs/old.md");
            assert_eq!(draft.location.side, DiffSide::Left);
            assert_eq!(draft.location.line, 1);
        });

        view.update_in(cx, |view, window, cx| {
            view.splittable.update(cx, |splittable, cx| {
                splittable.toggle_split(&editor::ToggleSplitDiff, window, cx)
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.lhs.is_none(), "the diff should be unified");
            assert_eq!(block_side(view, "T_left"), Some(DiffSide::Right));
            assert_eq!(block_side(view, "T_right"), Some(DiffSide::Right));
            let draft = &view.threads.drafts[0];
            assert_eq!(draft.editor_side, DiffSide::Right);
            assert_eq!(draft.location.side, DiffSide::Left);
        });
    }

    #[gpui::test]
    async fn test_diff_uses_working_tree_files_that_match(cx: &mut TestAppContext) {
        let (view, cx) = open_fixture(cx).await;
        view.read_with(cx, |view, cx| {
            assert!(matches!(view.threads.diff_state, DiffState::Loaded));
            assert!(matches!(
                lib_rs_disk_state(view, cx),
                DiskState::Present { .. }
            ));
            assert_eq!(view.threads.files_differing_from_working_tree(), 0);
        });
    }

    #[gpui::test]
    async fn test_diff_keeps_the_blob_when_working_tree_differs(cx: &mut TestAppContext) {
        let (pull_request, diff) = fixture();
        let (view, cx) =
            open_view_with_working_tree(pull_request, diff, "one\ntwo\nthree\n", cx).await;
        view.read_with(cx, |view, cx| {
            assert!(matches!(view.threads.diff_state, DiffState::Loaded));
            assert!(matches!(
                lib_rs_disk_state(view, cx),
                DiskState::Historic { .. }
            ));
            assert_eq!(view.threads.files_differing_from_working_tree(), 1);
            assert!(view.threads.is_placed("T_right"));
        });
    }

    #[gpui::test]
    async fn test_threads_render_on_their_diff_lines(cx: &mut TestAppContext) {
        let (view, cx) = open_fixture(cx).await;
        cx.update(|window, cx| window.draw(cx).clear(cx));

        view.update_in(cx, |view, window, cx| view.set_tab(Tab::Files, window, cx));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        view.read_with(cx, |view, cx| {
            assert!(matches!(view.threads.diff_state, DiffState::Loaded));
            assert_eq!(view.threads.files.len(), 2);
            assert!(view.threads.is_placed("T_right"));
            assert!(view.threads.is_placed("T_left"));
            assert!(view.threads.is_placed("T_resolved"));
            assert!(view.threads.is_placed("T_pending"));
            assert!(!view.threads.is_placed("T_outdated"));

            let snapshot = view.multibuffer.read(cx).snapshot(cx);
            let pull_request = view.pull_request.clone().unwrap();
            for (_, anchor, thread_id) in &view.threads.placed {
                let thread = pull_request
                    .threads
                    .iter()
                    .find(|thread| &thread.id == thread_id)
                    .unwrap();
                let row = anchor.to_point(&snapshot).row;
                assert_eq!(
                    location_for_row(&view.threads, &snapshot, row),
                    Some((thread.path.clone(), thread.diff_side, thread.line.unwrap())),
                    "thread {thread_id} is placed on the wrong row"
                );
            }
        });

        let block_heights = view.update(cx, |view, cx| {
            view.diff_editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                snapshot
                    .blocks_in_range(
                        editor::display_map::DisplayRow(0)
                            ..editor::display_map::DisplayRow(snapshot.max_point().row().0 + 1),
                    )
                    .filter_map(|(_, block)| match block {
                        editor::display_map::Block::Custom(block) => block.height,
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
        });
        assert_eq!(block_heights.len(), 4, "one block per placed thread");
        assert!(
            block_heights.iter().all(|height| *height > 1),
            "thread blocks should grow to fit their content, got {block_heights:?}"
        );
    }

    #[gpui::test]
    async fn test_drafts_target_the_picked_lines(cx: &mut TestAppContext) {
        let (view, cx) = open_fixture(cx).await;
        view.update_in(cx, |view, window, cx| view.set_tab(Tab::Files, window, cx));
        cx.run_until_parked();

        let (deleted_row, added_row, context_row) = view.read_with(cx, |view, cx| {
            let snapshot = view.multibuffer.read(cx).snapshot(cx);
            let rows = visible_rows(&view.threads, &snapshot);
            (
                rows[&("docs/old.md".to_string(), DiffSide::Left, 3)],
                rows[&("src/lib.rs".to_string(), DiffSide::Right, 2)],
                rows[&("src/lib.rs".to_string(), DiffSide::Right, 4)],
            )
        });

        let range_for = |view: &PullRequestView, start: u32, end: u32, cx: &App| {
            let snapshot = view.multibuffer.read(cx).snapshot(cx);
            snapshot.anchor_after(Point::new(start, 0))..snapshot.anchor_before(Point::new(end, 0))
        };

        view.update_in(cx, |view, window, cx| {
            let range = range_for(view, deleted_row, deleted_row, cx);
            view.start_draft(range, DiffSide::Right, window, cx);
            let range = range_for(view, added_row, context_row, cx);
            view.start_draft(range, DiffSide::Right, window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        view.read_with(cx, |view, _| {
            let locations = view
                .threads
                .drafts
                .iter()
                .map(|draft| draft.location.clone())
                .collect::<Vec<_>>();
            assert_eq!(
                locations,
                vec![
                    NewThreadLocation {
                        path: "docs/old.md".into(),
                        line: 3,
                        side: DiffSide::Left,
                        start: None,
                    },
                    NewThreadLocation {
                        path: "src/lib.rs".into(),
                        line: 4,
                        side: DiffSide::Right,
                        start: Some((2, DiffSide::Right)),
                    },
                ]
            );
        });

        view.update_in(cx, |view, window, cx| {
            view.cancel_composer(&ComposerTarget::NewThread(0), window, cx);
        });
        view.read_with(cx, |view, _| assert_eq!(view.threads.drafts.len(), 1));
    }

    #[gpui::test]
    async fn test_conversation_lists_unplaced_threads(cx: &mut TestAppContext) {
        let (view, cx) = open_fixture(cx).await;
        view.update_in(cx, |view, window, cx| {
            view.set_tab(Tab::Files, window, cx);
            view.set_tab(Tab::Conversation, window, cx);
            view.open_reply("T_outdated", window, cx);
            view.start_edit("T_outdated-c1", CommentKind::Review, window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.read_with(cx, |view, _| {
            assert!(view.threads.reply_editors.contains_key("T_outdated"));
            assert!(view.threads.edit_editors.contains_key("T_outdated-c1"));
        });
    }

    #[test]
    fn test_location_from_rows() {
        let single = location_from_rows(
            ("a.rs".into(), DiffSide::Right, 4),
            ("a.rs".into(), DiffSide::Right, 4),
        )
        .unwrap();
        assert_eq!(
            single,
            NewThreadLocation {
                path: "a.rs".into(),
                line: 4,
                side: DiffSide::Right,
                start: None,
            }
        );

        let multi = location_from_rows(
            ("a.rs".into(), DiffSide::Left, 2),
            ("a.rs".into(), DiffSide::Right, 5),
        )
        .unwrap();
        assert_eq!(multi.start, Some((2, DiffSide::Left)));
        assert_eq!(multi.line, 5);
        assert_eq!(multi.side, DiffSide::Right);

        assert!(
            location_from_rows(
                ("a.rs".into(), DiffSide::Right, 1),
                ("b.rs".into(), DiffSide::Right, 1),
            )
            .is_err()
        );
    }

    fn row_of(view: &PullRequestView, path: &str, side: DiffSide, line: u32, cx: &App) -> u32 {
        let snapshot = view.multibuffer.read(cx).snapshot(cx);
        visible_rows(&view.threads, &snapshot)[&(path.to_string(), side, line)]
    }

    #[gpui::test]
    async fn test_left_side_threads_on_unchanged_lines_are_placed(cx: &mut TestAppContext) {
        let (mut pull_request, mut diff) = fixture();
        diff.files[1].new_text = Some("zero\none\ntwo\nthree\nfour\n".into());
        pull_request.threads = vec![ReviewThread {
            id: "T_context".into(),
            path: "src/lib.rs".into(),
            is_resolved: false,
            is_outdated: false,
            line: Some(2),
            start_line: None,
            original_line: Some(2),
            diff_side: DiffSide::Left,
            subject: ThreadSubject::Line,
            viewer_can_resolve: true,
            viewer_can_unresolve: false,
            viewer_can_reply: true,
            comments: Vec::new(),
        }];
        let (view, cx) = open_view(pull_request, diff, cx).await;
        view.update_in(cx, |view, window, cx| view.set_tab(Tab::Files, window, cx));
        cx.run_until_parked();

        view.read_with(cx, |view, cx| {
            assert!(view.threads.is_placed("T_context"));
            let snapshot = view.multibuffer.read(cx).snapshot(cx);
            let (_, anchor, _) = &view.threads.placed[0];
            assert_eq!(
                location_for_row(&view.threads, &snapshot, anchor.to_point(&snapshot).row),
                Some(("src/lib.rs".to_string(), DiffSide::Right, 3)),
                "old line 2 (`two`) is new line 3 after one line was added above it"
            );

            let deleted_file_rows = snapshot
                .row_infos(MultiBufferRow(0))
                .enumerate()
                .filter(|(_, info)| {
                    info.buffer_id
                        .and_then(|buffer_id| view.threads.file_for_buffer(buffer_id))
                        .is_some_and(|(file, _)| file.path == "docs/old.md")
                })
                .map(|(row, _)| location_for_row(&view.threads, &snapshot, row as u32))
                .collect::<Vec<_>>();
            assert!(
                deleted_file_rows
                    .iter()
                    .flatten()
                    .all(|(_, side, _)| *side == DiffSide::Left),
                "the new side of a deleted file cannot be commented on: {deleted_file_rows:?}"
            );
        });
    }

    #[gpui::test]
    async fn test_add_comment_ignores_selection_ending_at_line_start(cx: &mut TestAppContext) {
        let (view, cx) = open_fixture(cx).await;
        view.update_in(cx, |view, window, cx| view.set_tab(Tab::Files, window, cx));
        cx.run_until_parked();

        view.update_in(cx, |view, window, cx| {
            let row = row_of(view, "src/lib.rs", DiffSide::Right, 3, cx);
            view.diff_editor.update(cx, |editor, cx| {
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([Point::new(row, 0)..Point::new(row + 1, 0)])
                });
            });
            view.add_comment_action(&AddComment, window, cx);
        });
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.threads
                    .drafts
                    .iter()
                    .map(|draft| draft.location.clone())
                    .collect::<Vec<_>>(),
                vec![NewThreadLocation {
                    path: "src/lib.rs".into(),
                    line: 3,
                    side: DiffSide::Right,
                    start: None,
                }]
            );
        });
    }

    #[gpui::test]
    async fn test_drafts_survive_a_new_head(cx: &mut TestAppContext) {
        let (view, cx) = open_fixture(cx).await;
        view.update_in(cx, |view, window, cx| view.set_tab(Tab::Files, window, cx));
        cx.run_until_parked();

        view.update_in(cx, |view, window, cx| {
            let snapshot = view.multibuffer.read(cx).snapshot(cx);
            for line in [4, 5] {
                let row = row_of(view, "src/lib.rs", DiffSide::Right, line, cx);
                let range = snapshot.anchor_after(Point::new(row, 0))
                    ..snapshot.anchor_before(Point::new(row, 0));
                view.start_draft(range, DiffSide::Right, window, cx);
            }
            for (draft, text) in view.threads.drafts.iter().zip(["kept", "dropped"]) {
                draft
                    .editor
                    .update(cx, |editor, cx| editor.set_text(text, window, cx));
            }
        });

        let (mut pull_request, mut diff) = fixture();
        pull_request.head_ref_oid = "head-2".into();
        diff.files[1].new_text = Some("one\n2\nthree\nfour\n".into());
        view.update_in(cx, |view, window, cx| {
            view.set_test_data(pull_request, diff, window, cx)
        });
        cx.run_until_parked();

        view.read_with(cx, |view, cx| {
            let drafts = view
                .threads
                .drafts
                .iter()
                .map(|draft| (draft.location.line, draft.editor.read(cx).text(cx)))
                .collect::<Vec<_>>();
            assert_eq!(drafts, vec![(4, "kept".to_string())]);
        });
    }
}
