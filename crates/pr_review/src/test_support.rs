//! Fixture data and helpers for driving [`PullRequestView`] in tests without `gh` or `git`.

use gpui::{App, AppContext as _, Context, Entity, Focusable as _, Window};
use language::Point;
use project::Project;
use project::git_store::Repository;
use std::{path::Path, sync::Arc};
use workspace::Workspace;

use crate::{
    LocalRepository, PullRequestView,
    github::{
        Actor, ChangedFile, Check, CheckStatus, DiffSide, FileChangeType, GithubRepo, IssueComment,
        Mergeable, PullRequest, PullRequestState, Review, ReviewComment, ReviewState, ReviewThread,
        ThreadSubject,
    },
    pr_diff::{PrDiff, PrFileDiff},
    pr_view::Tab,
    review_threads::{CommentKind, DiffState, visible_rows},
};

fn comment(id: &str, body: &str, pending: bool) -> ReviewComment {
    ReviewComment {
        id: id.into(),
        author: Some(Actor {
            login: "reviewer".into(),
            avatar_url: None,
        }),
        body: body.into(),
        created_at: "2026-12-01T10:00:00Z".into(),
        url: String::new(),
        is_pending: pending,
        viewer_can_update: true,
        viewer_can_delete: true,
    }
}

fn thread(id: &str, path: &str, side: DiffSide, line: Option<u32>, outdated: bool) -> ReviewThread {
    ReviewThread {
        id: id.into(),
        path: path.into(),
        is_resolved: false,
        is_outdated: outdated,
        line,
        start_line: None,
        original_line: line.or(Some(1)),
        diff_side: side,
        subject: ThreadSubject::Line,
        viewer_can_resolve: true,
        viewer_can_unresolve: false,
        viewer_can_reply: true,
        comments: vec![comment(
            &format!("{id}-c1"),
            &format!("Comment on {path}"),
            false,
        )],
    }
}

fn changed(path: &str, change_type: FileChangeType) -> ChangedFile {
    ChangedFile {
        path: path.into(),
        additions: 1,
        deletions: 1,
        change_type,
        viewed: false,
    }
}

pub fn fixture() -> (PullRequest, PrDiff) {
    let pull_request = PullRequest {
        repo: GithubRepo {
            owner: "octo".into(),
            name: "demo".into(),
            remote: "origin".into(),
        },
        id: "PR_1".into(),
        number: 7,
        title: "Switch parser to numeric tokens".into(),
        body: "Switches the parser to **numeric** tokens.\n\n- updates `src/lib.rs`\n- removes the outdated `docs/old.md`".into(),
        url: "https://github.com/octo/demo/pull/7".into(),
        state: PullRequestState::Open,
        is_draft: false,
        created_at: "2026-12-01T09:00:00Z".into(),
        author: Some(Actor {
            login: "author".into(),
            avatar_url: None,
        }),
        base_ref_name: "main".into(),
        head_ref_name: "feature".into(),
        base_ref_oid: "base".into(),
        head_ref_oid: "head".into(),
        head_repository: None,
        mergeable: Mergeable::Mergeable,
        review_decision: None,
        additions: 3,
        deletions: 4,
        changed_files: 2,
        viewer_login: "reviewer".into(),
        checks: vec![
            Check {
                name: "clippy".into(),
                status: CheckStatus::Success,
                url: None,
            },
            Check {
                name: "tests (macos)".into(),
                status: CheckStatus::Pending,
                url: None,
            },
        ],
        requested_reviewers: vec!["reviewer".into()],
        comments: vec![IssueComment {
            id: "IC1".into(),
            author: Some(Actor {
                login: "reviewer".into(),
                avatar_url: None,
            }),
            body: "Thanks! Could you also update the changelog?".into(),
            created_at: "2026-12-01T09:30:00Z".into(),
            url: String::new(),
            viewer_can_update: true,
            viewer_can_delete: true,
        }],
        reviews: vec![
            Review {
                id: "R_pending".into(),
                author: Some(Actor {
                    login: "reviewer".into(),
                    avatar_url: None,
                }),
                body: String::new(),
                state: ReviewState::Pending,
                submitted_at: None,
                created_at: "2026-12-01T11:00:00Z".into(),
                url: String::new(),
            },
            Review {
            id: "R1".into(),
            author: Some(Actor {
                login: "reviewer".into(),
                avatar_url: None,
            }),
            body: "Looks fine".into(),
            state: ReviewState::Commented,
            submitted_at: Some("2026-12-01T10:00:00Z".into()),
            created_at: "2026-12-01T10:00:00Z".into(),
            url: String::new(),
            },
        ],
        threads: vec![
            ReviewThread {
                comments: vec![
                    comment(
                        "T_right-c1",
                        "Why `2` instead of `two`? This reads like a typo.",
                        false,
                    ),
                    ReviewComment {
                        author: Some(Actor {
                            login: "author".into(),
                            avatar_url: None,
                        }),
                        ..comment(
                            "T_right-c2",
                            "Intentional: the parser now expects digits.",
                            false,
                        )
                    },
                ],
                ..thread("T_right", "src/lib.rs", DiffSide::Right, Some(2), false)
            },
            thread("T_left", "docs/old.md", DiffSide::Left, Some(2), false),
            thread("T_outdated", "src/lib.rs", DiffSide::Right, None, true),
            ReviewThread {
                is_resolved: true,
                viewer_can_resolve: false,
                viewer_can_unresolve: true,
                ..thread("T_resolved", "src/lib.rs", DiffSide::Right, Some(5), false)
            },
            ReviewThread {
                comments: vec![comment(
                    "T_pending-c1",
                    "Should this be configurable?",
                    true,
                )],
                ..thread("T_pending", "src/lib.rs", DiffSide::Right, Some(4), false)
            },
        ],
        files: vec![
            changed("docs/old.md", FileChangeType::Deleted),
            changed("src/lib.rs", FileChangeType::Modified),
        ],
    };
    let diff = PrDiff {
        merge_base: "base".into(),
        head: "head".into(),
        files: vec![
            PrFileDiff {
                path: "docs/old.md".into(),
                old_path: None,
                old_text: Some("a\nb\nc\n".into()),
                new_text: None,
                is_binary: false,
            },
            PrFileDiff {
                path: "src/lib.rs".into(),
                old_path: None,
                old_text: Some("one\ntwo\nthree\nfour\n".into()),
                new_text: Some("one\n2\nthree\nfour\nfive\n".into()),
                is_binary: false,
            },
        ],
    };
    (pull_request, diff)
}

/// Creates a pull request view showing [`fixture`].
pub fn new_fixture_view(
    project: Entity<Project>,
    repository: Entity<Repository>,
    work_dir: &Path,
    workspace: Entity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<PullRequestView> {
    let (pull_request, diff) = fixture();
    let local = LocalRepository {
        repository,
        work_dir: Arc::from(work_dir),
    };
    cx.new(|cx| {
        let mut view = PullRequestView::new(
            pull_request.repo.clone(),
            pull_request.number,
            local,
            project,
            workspace,
            window,
            cx,
        );
        view.set_test_data(pull_request, diff, window, cx);
        view
    })
}

pub fn show_files(
    view: &mut PullRequestView,
    window: &mut Window,
    cx: &mut Context<PullRequestView>,
) {
    view.set_tab(Tab::Files, window, cx);
}

/// Opens a comment draft on the last line of the diff and a reply on the first inline thread.
pub fn start_composing(
    view: &mut PullRequestView,
    window: &mut Window,
    cx: &mut Context<PullRequestView>,
) {
    let snapshot = view.multibuffer.read(cx).snapshot(cx);
    let row = snapshot.max_point().row.saturating_sub(1);
    let range =
        snapshot.anchor_after(Point::new(row, 0))..snapshot.anchor_before(Point::new(row, 0));
    view.start_draft(range, crate::github::DiffSide::Right, window, cx);
    view.open_reply("T_right", window, cx);
}

/// The picker's state: `None` while it is closed or still loading, otherwise the number of
/// matches or the load error.
pub fn picker_state(workspace: &Workspace, cx: &App) -> Option<Result<usize, String>> {
    use picker::PickerDelegate as _;
    let modal = workspace.active_modal::<crate::picker::PullRequestPicker>(cx)?;
    let picker = modal.read(cx).picker.read(cx);
    match &picker.delegate.state {
        crate::picker::LoadState::Loading => None,
        crate::picker::LoadState::Loaded => Some(Ok(picker.delegate.match_count())),
        crate::picker::LoadState::Failed(error) => Some(Err(error.to_string())),
    }
}

/// How many of the diff's files show the pull request's blob rather than the working tree, out
/// of all files.
pub fn files_differing_from_working_tree(view: &PullRequestView) -> (usize, usize) {
    (
        view.threads.files_differing_from_working_tree(),
        view.threads.files.len(),
    )
}

/// Whether the view has loaded its pull request and diff and has no request in flight.
pub fn is_idle(view: &PullRequestView) -> bool {
    view.pull_request.is_some()
        && !view.is_refreshing()
        && view.busy.is_none()
        && matches!(
            view.threads.diff_state,
            DiffState::Loaded | DiffState::Failed(_)
        )
}

pub fn diff_error(view: &PullRequestView) -> Option<String> {
    match &view.threads.diff_state {
        DiffState::Failed(error) => Some(error.to_string()),
        _ => None,
    }
}

/// The first added line of the diff, as `(path, line)`.
pub fn first_added_line(view: &PullRequestView, cx: &App) -> Option<(String, u32)> {
    let snapshot = view.multibuffer.read(cx).snapshot(cx);
    let mut rows = visible_rows(&view.threads, &snapshot)
        .into_iter()
        .filter(|((_, side, _), _)| *side == DiffSide::Right)
        .filter(|(_, row)| {
            snapshot
                .row_infos(multi_buffer::MultiBufferRow(*row))
                .next()
                .and_then(|info| info.diff_status)
                .is_some_and(|status| !status.is_deleted())
        })
        .collect::<Vec<_>>();
    rows.sort_by_key(|(_, row)| *row);
    rows.into_iter()
        .next()
        .map(|((path, _, line), _)| (path, line))
}

/// Moves the diff editor's cursor to a line, returning false when the line is not visible.
pub fn select_line(
    view: &mut PullRequestView,
    path: &str,
    side: DiffSide,
    line: u32,
    window: &mut Window,
    cx: &mut Context<PullRequestView>,
) -> bool {
    let snapshot = view.multibuffer.read(cx).snapshot(cx);
    let Some(row) = visible_rows(&view.threads, &snapshot)
        .get(&(path.to_string(), side, line))
        .copied()
    else {
        return false;
    };
    view.diff_editor.update(cx, |editor, cx| {
        editor.change_selections(Default::default(), window, cx, |selections| {
            selections.select_ranges([Point::new(row, 0)..Point::new(row, 0)])
        });
    });
    window.focus(&view.diff_editor.focus_handle(cx), cx);
    true
}

pub fn open_reply(
    view: &mut PullRequestView,
    thread_id: &str,
    window: &mut Window,
    cx: &mut Context<PullRequestView>,
) {
    view.open_reply(thread_id, window, cx);
}

pub fn set_thread_resolved(
    view: &mut PullRequestView,
    thread_id: &str,
    resolved: bool,
    window: &mut Window,
    cx: &mut Context<PullRequestView>,
) {
    view.set_thread_resolved(thread_id, resolved, window, cx);
}

pub fn delete_review_comment(
    view: &mut PullRequestView,
    comment_id: &str,
    window: &mut Window,
    cx: &mut Context<PullRequestView>,
) {
    view.delete_comment(comment_id, CommentKind::Review, window, cx);
}

pub fn picker_is_open(workspace: &Workspace, cx: &App) -> bool {
    workspace
        .active_modal::<crate::picker::PullRequestPicker>(cx)
        .is_some()
}
