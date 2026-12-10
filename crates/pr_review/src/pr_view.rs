use std::{
    any::{Any, TypeId},
    future::Future,
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context as _, Result, bail};
use collections::{HashMap, HashSet};
use editor::{DiffStyleControls, Editor, EditorEvent, MultiBuffer, SplittableEditor};
use gpui::{
    Anchor, AnyElement, AnyEntity, App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle,
    Focusable, PromptLevel, ScrollHandle, SharedString, Subscription, Task, WeakEntity, Window,
};
use language::{Capability, LanguageRegistry};
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use project::{Project, project_settings::ProjectSettings};
use settings::Settings as _;
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use time_format::TimestampFormat;
use ui::{
    Avatar, CommonAnimationExt as _, ContextMenu, Divider, PopoverMenu, Tooltip,
    WithScrollbar as _, prelude::*,
};
use util::paths::PathExt as _;
use workspace::{
    AppState, ItemNavHistory, Workspace,
    item::{Item, ItemEvent},
    notifications::NotificationId,
    searchable::SearchableItemHandle,
};

use crate::{
    CheckoutPullRequest, CheckoutPullRequestInWorktree, LocalRepository, OpenInBrowser, Refresh,
    ShowConversation, ShowFiles, SubmitReview,
    github::{
        self, Actor, CheckStatus, CommentMode, DiffSide, GithubRepo, IssueComment, MergeMethod,
        Mergeable, PullRequest, PullRequestState, Review, ReviewDecision, ReviewEvent, ReviewState,
        author_login,
    },
    pr_diff,
    review_threads::{ComposerTarget, ThreadsState},
};

/// A pull request being checked out into a linked worktree of its repository.
struct PullRequestWorktree {
    local: LocalRepository,
    repo: GithubRepo,
    pull_request: Arc<PullRequest>,
    path: PathBuf,
    app_state: Arc<AppState>,
    source_workspace: WeakEntity<Workspace>,
}

impl PullRequestWorktree {
    async fn open(self, cx: &mut gpui::AsyncWindowContext) -> Result<()> {
        let pull_request = &self.pull_request;
        let number = pull_request.number;
        // An existing worktree is reused: `gh pr checkout` below moves it to the latest commit.
        if !self.app_state.fs.is_dir(&self.path).await {
            pr_diff::ensure_commits(
                &self.local.work_dir,
                &self.repo,
                number,
                &pull_request.base_ref_name,
                &pull_request.base_ref_oid,
                &pull_request.head_ref_oid,
            )
            .await?;
            self.local
                .repository
                .update(cx, |repository, _| {
                    repository.create_worktree_detached(
                        self.path.clone(),
                        pull_request.head_ref_oid.clone(),
                    )
                })
                .await
                .context("worktree creation was canceled")?
                .with_context(|| {
                    format!("failed to create a worktree at {}", self.path.display())
                })?;
        }
        // Without a branch the worktree stays at the pull request's commit, which is still fine
        // for reviewing, e.g. when the branch is checked out in another worktree.
        let branch_error = github::checkout_pull_request(&self.repo, number, &self.path)
            .await
            .err();

        // Switching like the sidebar does keeps the workspace's other folders, so the worktree
        // joins the same project group, and carries over the trust of its folders.
        let switch = self
            .source_workspace
            .update_in(cx, |workspace, window, cx| {
                git_ui_core::worktree_service::switch_worktree_workspace(
                    workspace,
                    &zed_actions::SwitchWorktree {
                        path: self.path.clone(),
                        display_name: format!("pr-{number}"),
                    },
                    window,
                    None,
                    cx,
                )
            })?;
        let workspace = switch.await?;
        let local = self.worktree_repository(&workspace, cx).await?;

        let path = self.path.compact();
        let message = match &branch_error {
            None => format!("Checked out pull request #{number} in {}", path.display()),
            Some(error) => format!(
                "Opened pull request #{number} at its commit in {}, without its branch: {error:#}",
                path.display()
            ),
        };
        let repo = self.repo.clone();
        workspace.update_in(cx, |workspace, window, cx| {
            crate::open_pull_request(workspace, local, repo, number, window, cx);
            workspace.show_toast(
                workspace::Toast::new(NotificationId::unique::<PullRequestWorktree>(), message)
                    .autohide(),
                cx,
            );
        })?;
        Ok(())
    }

    async fn worktree_repository(
        &self,
        workspace: &Entity<Workspace>,
        cx: &mut gpui::AsyncWindowContext,
    ) -> Result<LocalRepository> {
        let target = self.app_state.fs.canonicalize(&self.path).await?;
        let repositories = cx.update(|_, cx| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .repositories(cx)
                .values()
                .map(|repository| {
                    let work_dir = repository.read(cx).work_directory_abs_path.clone();
                    (repository.clone(), work_dir)
                })
                .collect::<Vec<_>>()
        })?;
        for (repository, work_dir) in repositories {
            let matches = *work_dir == *self.path
                || self.app_state.fs.canonicalize(&work_dir).await.ok() == Some(target.clone());
            if matches {
                return Ok(LocalRepository {
                    repository,
                    work_dir,
                });
            }
        }
        bail!(
            "{} was opened, but Zed didn't find its git repository",
            self.path.display()
        )
    }
}

pub(crate) fn format_relative_time(timestamp: &str) -> String {
    let Ok(timestamp) = OffsetDateTime::parse(timestamp, &Rfc3339) else {
        return timestamp.to_string();
    };
    time_format::format_localized_timestamp(
        timestamp,
        OffsetDateTime::now_utc(),
        UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC),
        TimestampFormat::Relative,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
    Conversation,
    Files,
}

/// The navigation history entry of the conversation tab. The files tab uses the diff editor's.
struct ConversationNavigation;

pub(crate) enum LoadState {
    Loading,
    Loaded,
    Failed(SharedString),
}

struct CachedMarkdown {
    source: String,
    markdown: Entity<Markdown>,
}

pub struct PullRequestView {
    pub(crate) repo: GithubRepo,
    pub(crate) number: u64,
    pub(crate) local: LocalRepository,
    pub(crate) project: Entity<Project>,
    pub(crate) workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    pub(crate) pull_request: Option<Arc<PullRequest>>,
    load_state: LoadState,
    refreshing: bool,
    pub(crate) busy: Option<SharedString>,
    pub(crate) tab: Tab,
    pub(crate) language_registry: Arc<LanguageRegistry>,
    markdown: HashMap<String, CachedMarkdown>,
    pub(crate) multibuffer: Entity<MultiBuffer>,
    /// Shows the diff unified or side by side, following the `diff_view_style` setting.
    pub(crate) splittable: Entity<SplittableEditor>,
    /// The splittable editor's right (or only) editor, which never changes.
    pub(crate) diff_editor: Entity<Editor>,
    /// The left editor while the diff is shown side by side.
    pub(crate) lhs: Option<crate::review_threads::LhsEditor>,
    nav_history: Option<ItemNavHistory>,
    pub(crate) threads: ThreadsState,
    pub(crate) conversation_composer: Entity<Editor>,
    pub(crate) review_body: Entity<Editor>,
    review_panel_open: bool,
    review_event: ReviewEvent,
    conversation_scroll: ScrollHandle,
    refresh_task: Task<()>,
    mutation_task: Option<Task<()>>,
    /// Set when a mutation succeeded: `busy` stays set until the refresh that follows lands, so
    /// the next action sees GitHub's new state (for example the pending review it just created).
    clear_busy_after_refresh: bool,
    _subscriptions: Vec<Subscription>,
}

impl PullRequestView {
    pub(crate) fn new(
        repo: GithubRepo,
        number: u64,
        local: LocalRepository,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let language_registry = project.read(cx).languages().clone();
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::new(Capability::ReadOnly);
            multibuffer.set_all_diff_hunks_expanded(cx);
            multibuffer
        });
        let splittable = crate::review_threads::new_diff_editor(
            multibuffer.clone(),
            project.clone(),
            workspace.clone(),
            cx.weak_entity(),
            window,
            cx,
        );
        let diff_editor = splittable.read(cx).rhs_editor().clone();
        let diff_subscription = cx.subscribe_in(
            &diff_editor,
            window,
            |this, _, event: &EditorEvent, window, cx| {
                if let EditorEvent::DiffReviewRequested { range } = event {
                    this.start_draft(range.clone(), DiffSide::Right, window, cx);
                }
            },
        );
        let split_observation = cx.observe_in(&splittable, window, |this, _, window, cx| {
            this.sync_lhs_editor(window, cx);
        });
        let conversation_composer =
            crate::review_threads::new_composer("Leave a comment", window, cx);
        let review_body = crate::review_threads::new_composer(
            "Summarize your review (optional for comments)",
            window,
            cx,
        );

        Self {
            repo,
            number,
            local,
            project,
            workspace: workspace.downgrade(),
            focus_handle: cx.focus_handle(),
            pull_request: None,
            load_state: LoadState::Loading,
            refreshing: false,
            busy: None,
            tab: Tab::Conversation,
            language_registry,
            markdown: HashMap::default(),
            multibuffer,
            splittable,
            diff_editor,
            lhs: None,
            nav_history: None,
            threads: ThreadsState::default(),
            conversation_composer,
            review_body,
            review_panel_open: false,
            review_event: ReviewEvent::Comment,
            conversation_scroll: ScrollHandle::new(),
            refresh_task: Task::ready(()),
            mutation_task: None,
            clear_busy_after_refresh: false,
            _subscriptions: vec![diff_subscription, split_observation],
        }
    }

    pub fn is_for(&self, repo: &GithubRepo, number: u64) -> bool {
        self.number == number && self.repo.owner == repo.owner && self.repo.name == repo.name
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn is_refreshing(&self) -> bool {
        self.refreshing
    }

    pub fn pull_request(&self) -> Option<&Arc<PullRequest>> {
        self.pull_request.as_ref()
    }

    pub(crate) fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let repo = self.repo.clone();
        let number = self.number;
        self.refreshing = true;
        cx.notify();
        let load =
            cx.background_spawn(async move { github::load_pull_request(&repo, number).await });
        self.refresh_task = cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            this.update_in(cx, |this, window, cx| {
                this.refreshing = false;
                if std::mem::take(&mut this.clear_busy_after_refresh) {
                    this.busy = None;
                }
                match result {
                    Ok(pull_request) => this.set_pull_request(pull_request, window, cx),
                    Err(error) => {
                        if this.pull_request.is_none() {
                            this.load_state = LoadState::Failed(error.to_string().into());
                        } else {
                            this.show_error(error, cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        });
    }

    pub(crate) fn set_pull_request(
        &mut self,
        pull_request: PullRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut sources: Vec<(String, String)> =
            vec![("description".into(), pull_request.body.clone())];
        sources.extend(
            pull_request
                .comments
                .iter()
                .map(|comment| (comment.id.clone(), comment.body.clone())),
        );
        sources.extend(
            pull_request
                .reviews
                .iter()
                .map(|review| (review.id.clone(), review.body.clone())),
        );
        sources.extend(
            pull_request
                .threads
                .iter()
                .flat_map(|thread| &thread.comments)
                .map(|comment| (comment.id.clone(), comment.body.clone())),
        );
        let live_keys = sources
            .iter()
            .map(|(key, _)| key.clone())
            .collect::<HashSet<_>>();
        self.markdown.retain(|key, _| live_keys.contains(key));
        for (key, source) in sources {
            if self
                .markdown
                .get(&key)
                .is_some_and(|cached| cached.source == source)
            {
                continue;
            }
            let language_registry = self.language_registry.clone();
            let markdown = cx
                .new(|cx| Markdown::new(source.clone().into(), Some(language_registry), None, cx));
            self.markdown
                .insert(key, CachedMarkdown { source, markdown });
        }

        let pull_request = Arc::new(pull_request);
        self.pull_request = Some(pull_request.clone());
        self.load_state = LoadState::Loaded;
        self.threads.retain_live(&pull_request);
        cx.emit(ItemEvent::UpdateTab);
        self.on_pull_request_changed(pull_request, window, cx);
        cx.notify();
    }

    pub(crate) fn markdown(&self, key: &str) -> Option<Entity<Markdown>> {
        self.markdown.get(key).map(|cached| cached.markdown.clone())
    }

    pub(crate) fn show_error(&self, error: anyhow::Error, cx: &mut App) {
        log::error!("pull request review: {error:#}");
        self.workspace
            .update(cx, |workspace, cx| workspace.show_error(error, cx))
            .ok();
    }

    /// Runs a GitHub mutation, then reloads the pull request. Only one mutation runs at a time.
    pub(crate) fn run_mutation<F>(
        &mut self,
        label: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        mutation: impl FnOnce(Arc<PullRequest>) -> F,
        on_success: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        let Some(pull_request) = self.pull_request.clone() else {
            return;
        };
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(SharedString::from(label.to_string()));
        cx.notify();
        let task = cx.background_spawn(mutation(pull_request));
        self.mutation_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(()) => {
                        on_success(this, window, cx);
                        this.clear_busy_after_refresh = true;
                        this.refresh(window, cx);
                    }
                    Err(error) => {
                        this.busy = None;
                        this.show_error(error, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn open_in_browser(&mut self, _: &OpenInBrowser, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(pull_request) = &self.pull_request {
            cx.open_url(&pull_request.url);
        }
    }

    fn refresh_action(&mut self, _: &Refresh, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh(window, cx);
    }

    fn show_conversation(&mut self, _: &ShowConversation, _: &mut Window, cx: &mut Context<Self>) {
        self.tab = Tab::Conversation;
        cx.notify();
    }

    fn show_files(&mut self, _: &ShowFiles, window: &mut Window, cx: &mut Context<Self>) {
        self.set_tab(Tab::Files, window, cx);
    }

    pub(crate) fn set_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        if tab == Tab::Files {
            window.focus(&self.diff_editor.focus_handle(cx), cx);
        }
        cx.notify();
    }

    pub(crate) fn checkout(
        &mut self,
        _: &CheckoutPullRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let repo = self.repo.clone();
        let number = self.number;
        let work_dir = self.local.work_dir.clone();
        self.run_mutation(
            "Checking out…",
            window,
            cx,
            move |_| async move { github::checkout_pull_request(&repo, number, &work_dir).await },
            |this, _, cx| {
                this.threads.invalidate_diff();
                let message = format!("Checked out pull request #{}", this.number);
                this.workspace
                    .update(cx, |workspace, cx| {
                        workspace.show_toast(
                            workspace::Toast::new(
                                workspace::notifications::NotificationId::unique::<Self>(),
                                message,
                            )
                            .autohide(),
                            cx,
                        );
                    })
                    .ok();
            },
        );
    }

    /// Checks the pull request out into its own linked worktree, next to the repository, and
    /// opens it with this pull request, so code navigation works in every file of the diff.
    pub(crate) fn checkout_in_worktree(
        &mut self,
        _: &CheckoutPullRequestInWorktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pull_request) = self.pull_request.clone() else {
            return;
        };
        if self.busy.is_some() {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let worktree_directory = &ProjectSettings::get_global(cx).git.worktree_directory;
        let worktree_path = match self
            .local
            .repository
            .read(cx)
            .path_for_new_linked_worktree(&format!("pr-{}", self.number), worktree_directory)
        {
            Ok(path) => path,
            Err(error) => {
                self.show_error(error, cx);
                return;
            }
        };
        let worktree = PullRequestWorktree {
            local: self.local.clone(),
            repo: self.repo.clone(),
            pull_request,
            path: worktree_path,
            app_state: workspace.read(cx).app_state().clone(),
            source_workspace: self.workspace.clone(),
        };
        self.busy = Some("Creating worktree…".into());
        cx.notify();
        self.mutation_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = worktree.open(cx).await;
            this.update(cx, |this, cx| {
                this.busy = None;
                if let Err(error) = result {
                    this.show_error(error, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn toggle_review_panel(
        &mut self,
        _: &SubmitReview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.review_panel_open = !self.review_panel_open;
        if self.review_panel_open {
            window.focus(&self.review_body.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn submit_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let event = self.review_event;
        let body = self.review_body.read(cx).text(cx).trim().to_string();
        if event == ReviewEvent::RequestChanges && body.is_empty() {
            self.show_error(
                anyhow::anyhow!("Explain the requested changes in the review summary"),
                cx,
            );
            return;
        }
        let label = match event {
            ReviewEvent::Comment => "Submitting review…",
            ReviewEvent::Approve => "Approving…",
            ReviewEvent::RequestChanges => "Requesting changes…",
        };
        self.run_mutation(
            label,
            window,
            cx,
            move |pull_request| async move {
                github::submit_review(&pull_request, event, &body).await
            },
            |this, window, cx| {
                this.review_panel_open = false;
                this.review_body
                    .update(cx, |editor, cx| editor.clear(window, cx));
            },
        );
    }

    fn discard_pending_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(review_id) = self
            .pull_request
            .as_ref()
            .and_then(|pull_request| pull_request.pending_review())
            .map(|review| review.id.clone())
        else {
            return;
        };
        self.run_mutation(
            "Discarding review…",
            window,
            cx,
            move |_| async move { github::discard_pending_review(&review_id).await },
            |this, _, cx| {
                this.review_panel_open = false;
                cx.notify();
            },
        );
    }

    fn merge(&mut self, method: MergeMethod, window: &mut Window, cx: &mut Context<Self>) {
        self.run_mutation(
            "Merging…",
            window,
            cx,
            move |pull_request| async move {
                github::merge_pull_request(&pull_request, method).await
            },
            |_, _, _| {},
        );
    }

    fn set_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.run_mutation(
            if open { "Reopening…" } else { "Closing…" },
            window,
            cx,
            move |pull_request| async move {
                github::set_pull_request_open(&pull_request.id, open).await
            },
            |_, _, _| {},
        );
    }

    fn mark_ready(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_mutation(
            "Marking ready…",
            window,
            cx,
            move |pull_request| async move { github::mark_ready_for_review(&pull_request.id).await },
            |_, _, _| {},
        );
    }

    pub(crate) fn submit_conversation_comment(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let body = self
            .conversation_composer
            .read(cx)
            .text(cx)
            .trim()
            .to_string();
        if body.is_empty() {
            return;
        }
        self.run_mutation(
            "Commenting…",
            window,
            cx,
            move |pull_request| async move { github::add_issue_comment(&pull_request, &body).await },
            |this, window, cx| {
                this.conversation_composer
                    .update(cx, |editor, cx| editor.clear(window, cx));
            },
        );
    }

    fn render_state_chip(pull_request: &PullRequest, cx: &App) -> impl IntoElement {
        let (label, color, icon) = match (pull_request.state, pull_request.is_draft) {
            (PullRequestState::Merged, _) => ("Merged", Color::Accent, IconName::PullRequest),
            (PullRequestState::Closed, _) => ("Closed", Color::Error, IconName::XCircle),
            (PullRequestState::Open, true) => ("Draft", Color::Muted, IconName::GitBranch),
            (PullRequestState::Open, false) => ("Open", Color::Success, IconName::GitBranch),
        };
        h_flex()
            .gap_1()
            .px_1p5()
            .py_0p5()
            .rounded_md()
            .border_1()
            .border_color(color.color(cx))
            .child(Icon::new(icon).size(IconSize::Small).color(color))
            .child(Label::new(label).size(LabelSize::Small).color(color))
    }

    fn render_header(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let focus_handle = self.focus_handle.clone();
        let busy = self.busy.clone();
        let is_busy = busy.is_some();

        let Some(pull_request) = self.pull_request.clone() else {
            return v_flex()
                .p_3()
                .gap_1()
                .border_b_1()
                .border_color(colors.border_variant)
                .child(
                    Label::new(format!("{} #{}", self.repo.full_name(), self.number))
                        .size(LabelSize::Large),
                )
                .into_any_element();
        };

        let pending_count = pull_request.pending_comment_count();
        let has_pending_review = pull_request.pending_review().is_some();
        let review_label: SharedString = if pending_count > 0 {
            format!("Finish Review ({pending_count})").into()
        } else if has_pending_review {
            "Finish Review".into()
        } else {
            "Review".into()
        };

        let checks = pull_request.checks_summary().map(|status| {
            let (icon, color, label) = match status {
                CheckStatus::Success => (IconName::Check, Color::Success, "Checks passed"),
                CheckStatus::Pending => {
                    (IconName::CountdownTimer, Color::Warning, "Checks running")
                }
                CheckStatus::Failure => (IconName::XCircle, Color::Error, "Checks failing"),
                CheckStatus::Neutral => (IconName::Check, Color::Muted, "Checks"),
            };
            h_flex()
                .gap_1()
                .child(Icon::new(icon).size(IconSize::Small).color(color))
                .child(Label::new(label).size(LabelSize::Small).color(color))
        });

        let decision = pull_request.review_decision.map(|decision| match decision {
            ReviewDecision::Approved => ("Approved", Color::Success),
            ReviewDecision::ChangesRequested => ("Changes requested", Color::Error),
            ReviewDecision::ReviewRequired => ("Review required", Color::Warning),
        });

        let conflicts = pull_request.state == PullRequestState::Open
            && pull_request.mergeable == Mergeable::Conflicting;

        let meta = h_flex()
            .gap_2()
            .flex_wrap()
            .child(render_actor_avatar(&pull_request.author, px(16.)))
            .child(
                Label::new(format!(
                    "{} wants to merge {} into {}",
                    author_login(&pull_request.author),
                    pull_request.head_ref_name,
                    pull_request.base_ref_name
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .child(
                Label::new(format!(
                    "{} files · +{} −{}",
                    pull_request.changed_files, pull_request.additions, pull_request.deletions
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .children(checks)
            .when_some(decision, |this, (label, color)| {
                this.child(Label::new(label).size(LabelSize::Small).color(color))
            })
            .when(conflicts, |this| {
                this.child(
                    Label::new("Merge conflicts")
                        .size(LabelSize::Small)
                        .color(Color::Error),
                )
            });

        let view = cx.weak_entity();
        let more_menu = {
            let pull_request = pull_request.clone();
            PopoverMenu::new("pr-review-more")
                .trigger(
                    IconButton::new("pr-review-more-trigger", IconName::Ellipsis)
                        .icon_size(IconSize::Small)
                        .disabled(is_busy),
                )
                .anchor(Anchor::TopRight)
                .menu(move |window, cx| {
                    let pull_request = pull_request.clone();
                    let view = view.clone();
                    Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                        let is_open = pull_request.state == PullRequestState::Open;
                        if is_open && !pull_request.is_draft {
                            for (label, method) in [
                                ("Squash and Merge", MergeMethod::Squash),
                                ("Create a Merge Commit", MergeMethod::Merge),
                                ("Rebase and Merge", MergeMethod::Rebase),
                            ] {
                                let view = view.clone();
                                menu = menu.entry(label, None, move |window, cx| {
                                    view.update(cx, |this, cx| this.merge(method, window, cx))
                                        .ok();
                                });
                            }
                            menu = menu.separator();
                        }
                        if is_open && pull_request.is_draft {
                            let view = view.clone();
                            menu = menu.entry("Mark Ready for Review", None, move |window, cx| {
                                view.update(cx, |this, cx| this.mark_ready(window, cx)).ok();
                            });
                        }
                        if pull_request.state != PullRequestState::Merged {
                            let view = view.clone();
                            menu = menu.entry(
                                if is_open {
                                    "Close Pull Request"
                                } else {
                                    "Reopen Pull Request"
                                },
                                None,
                                move |window, cx| {
                                    view.update(cx, |this, cx| this.set_open(!is_open, window, cx))
                                        .ok();
                                },
                            );
                        }
                        if is_open {
                            let view = view.clone();
                            menu = menu
                                .entry(
                                    "Check Out in New Worktree",
                                    Some(Box::new(CheckoutPullRequestInWorktree)),
                                    move |window, cx| {
                                        view.update(cx, |this, cx| {
                                            this.checkout_in_worktree(
                                                &CheckoutPullRequestInWorktree,
                                                window,
                                                cx,
                                            )
                                        })
                                        .ok();
                                    },
                                )
                                .separator();
                        }
                        let url = pull_request.url.clone();
                        menu = menu.entry("Copy Link", None, move |_, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                        });
                        let branch = pull_request.head_ref_name.clone();
                        menu.entry("Copy Branch Name", None, move |_, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(branch.clone()));
                        })
                    }))
                })
        };

        let actions = h_flex()
            .gap_1()
            .flex_none()
            .when_some(busy, |this, busy| {
                this.child(
                    h_flex()
                        .gap_1()
                        .mr_1()
                        .child(
                            Icon::new(IconName::ArrowCircle)
                                .size(IconSize::Small)
                                .color(Color::Muted)
                                .with_rotate_animation(2),
                        )
                        .child(Label::new(busy).size(LabelSize::Small).color(Color::Muted)),
                )
            })
            .child(
                IconButton::new("pr-review-refresh", IconName::RotateCw)
                    .icon_size(IconSize::Small)
                    .disabled(self.refreshing)
                    .tooltip({
                        let focus_handle = focus_handle.clone();
                        move |_, cx| Tooltip::for_action_in("Refresh", &Refresh, &focus_handle, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
            )
            .child(
                IconButton::new("pr-review-open-browser", IconName::ArrowUpRight)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Open on GitHub"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_in_browser(&OpenInBrowser, window, cx)
                    })),
            )
            .child(
                Button::new("pr-review-checkout", "Checkout")
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(IconName::GitBranch).size(IconSize::Small))
                    .disabled(is_busy || pull_request.state == PullRequestState::Merged)
                    .tooltip(Tooltip::text("Check out the pull request branch with gh"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.checkout(&CheckoutPullRequest, window, cx)
                    })),
            )
            .child(more_menu)
            .child(
                Button::new("pr-review-submit", review_label)
                    .label_size(LabelSize::Small)
                    .style(ButtonStyle::Filled)
                    .toggle_state(self.review_panel_open)
                    .disabled(pull_request.state != PullRequestState::Open)
                    .tooltip({
                        move |_, cx| {
                            Tooltip::for_action_in(
                                "Submit Review",
                                &SubmitReview,
                                &focus_handle,
                                cx,
                            )
                        }
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_review_panel(&SubmitReview, window, cx)
                    })),
            );

        let thread_count = pull_request.threads.len();
        let unresolved = pull_request
            .threads
            .iter()
            .filter(|thread| !thread.is_resolved)
            .count();
        let conversation_count = pull_request.comments.len()
            + pull_request
                .reviews
                .iter()
                .filter(|review| review.state != ReviewState::Pending)
                .count();
        let viewed = pull_request
            .files
            .iter()
            .filter(|file| self.threads.is_viewed(file))
            .count();

        let tabs = h_flex()
            .gap_1()
            .child(
                Button::new(
                    "pr-review-tab-conversation",
                    format!("Conversation ({conversation_count})"),
                )
                .label_size(LabelSize::Small)
                .toggle_state(self.tab == Tab::Conversation)
                .on_click(
                    cx.listener(|this, _, window, cx| this.set_tab(Tab::Conversation, window, cx)),
                ),
            )
            .child(
                Button::new(
                    "pr-review-tab-files",
                    format!("Files Changed ({})", pull_request.changed_files),
                )
                .label_size(LabelSize::Small)
                .toggle_state(self.tab == Tab::Files)
                .on_click(cx.listener(|this, _, window, cx| this.set_tab(Tab::Files, window, cx))),
            )
            .child(div().flex_1())
            .when(thread_count > 0, |this| {
                this.child(
                    Label::new(format!("{unresolved} of {thread_count} threads unresolved"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when(
                self.tab == Tab::Files && !pull_request.files.is_empty(),
                |this| {
                    this.child(
                        Label::new(format!("{viewed} / {} viewed", pull_request.files.len()))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(DiffStyleControls::new(self.splittable.clone()))
                },
            );

        v_flex()
            .px_3()
            .pt_2()
            .pb_1()
            .gap_1p5()
            .border_b_1()
            .border_color(colors.border_variant)
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .child(Self::render_state_chip(&pull_request, cx))
                            .child(
                                Label::new(pull_request.title.clone())
                                    .size(LabelSize::Large)
                                    .truncate(),
                            )
                            .child(
                                Label::new(format!("#{}", pull_request.number))
                                    .size(LabelSize::Large)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(actions),
            )
            .child(meta)
            .when(self.review_panel_open, |this| {
                this.child(self.render_review_panel(&pull_request, window, cx))
            })
            .child(tabs)
            .into_any_element()
    }

    fn render_review_panel(
        &self,
        pull_request: &PullRequest,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let pending_count = pull_request.pending_comment_count();
        let is_author = pull_request.viewer_is_author();
        let busy = self.busy.is_some();

        let option =
            |id: &'static str, event: ReviewEvent, label: &'static str, hint: &'static str| {
                let selected = self.review_event == event;
                let disabled = is_author && event != ReviewEvent::Comment;
                h_flex()
                    .id(id)
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .when(!disabled, |this| {
                        this.cursor_pointer()
                            .hover(|style| style.bg(colors.ghost_element_hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.review_event = event;
                                cx.notify();
                            }))
                    })
                    .child(
                        Icon::new(if selected {
                            IconName::Check
                        } else {
                            IconName::Circle
                        })
                        .size(IconSize::Small)
                        .color(if disabled {
                            Color::Disabled
                        } else if selected {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                    )
                    .child(
                        v_flex()
                            .child(Label::new(label).size(LabelSize::Small).color(if disabled {
                                Color::Disabled
                            } else {
                                Color::Default
                            }))
                            .child(
                                Label::new(if disabled {
                                    "Not available for your own pull request"
                                } else {
                                    hint
                                })
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                            ),
                    )
            };

        v_flex()
            .key_context("PrReviewComposer")
            .on_action(cx.listener(|this, _: &crate::SubmitComment, window, cx| {
                this.submit_review(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &crate::SubmitSingleComment, window, cx| {
                    this.submit_review(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &crate::CancelComment, _, cx| {
                this.review_panel_open = false;
                cx.notify();
            }))
            .p_2()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .bg(colors.surface_background)
            .child(
                h_flex()
                    .justify_between()
                    .child(Label::new("Finish your review").size(LabelSize::Small))
                    .child(
                        Label::new(match pending_count {
                            0 => "No pending comments".to_string(),
                            1 => "1 pending comment".to_string(),
                            count => format!("{count} pending comments"),
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
            )
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(colors.border_variant)
                    .bg(colors.editor_background)
                    .child(self.review_body.clone()),
            )
            .child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .child(option(
                        "pr-review-event-comment",
                        ReviewEvent::Comment,
                        "Comment",
                        "General feedback without explicit approval",
                    ))
                    .child(option(
                        "pr-review-event-approve",
                        ReviewEvent::Approve,
                        "Approve",
                        "Approve merging these changes",
                    ))
                    .child(option(
                        "pr-review-event-request-changes",
                        ReviewEvent::RequestChanges,
                        "Request Changes",
                        "Feedback that must be addressed before merging",
                    )),
            )
            .child(
                h_flex()
                    .gap_1()
                    .justify_end()
                    .when(pull_request.pending_review().is_some(), |this| {
                        this.child(
                            Button::new("pr-review-discard", "Discard Pending Review")
                                .label_size(LabelSize::Small)
                                .color(Color::Error)
                                .disabled(busy)
                                .on_click(cx.listener(|_, _, window, cx| {
                                    let answer = window.prompt(
                                        PromptLevel::Warning,
                                        "Discard your pending review?",
                                        Some("All pending comments will be deleted."),
                                        &["Discard", "Cancel"],
                                        cx,
                                    );
                                    cx.spawn_in(window, async move |this, cx| {
                                        if answer.await != Ok(0) {
                                            return;
                                        }
                                        this.update_in(cx, |this, window, cx| {
                                            this.discard_pending_review(window, cx)
                                        })
                                        .ok();
                                    })
                                    .detach();
                                })),
                        )
                    })
                    .child(
                        Button::new("pr-review-cancel-review", "Cancel")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.review_panel_open = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pr-review-submit-review", "Submit Review")
                            .label_size(LabelSize::Small)
                            .style(ButtonStyle::Filled)
                            .disabled(busy)
                            .key_binding(
                                ui::KeyBinding::for_action_in(
                                    &crate::SubmitComment,
                                    &self.review_body.focus_handle(cx),
                                    cx,
                                )
                                .map(|binding| binding.size(rems_from_px(12_f32))),
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.submit_review(window, cx)),
                            ),
                    ),
            )
    }

    fn render_conversation(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(pull_request) = self.pull_request.clone() else {
            return div().into_any_element();
        };
        let border_variant = cx.theme().colors().border_variant;
        let view = cx.weak_entity();

        let description = v_flex()
            .p_3()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(border_variant)
            .child(render_comment_header(
                &pull_request.author,
                &pull_request.created_at,
                None,
                cx,
            ))
            .child(if pull_request.body.trim().is_empty() {
                Label::new("No description provided.")
                    .color(Color::Muted)
                    .size(LabelSize::Small)
                    .into_any_element()
            } else {
                self.render_markdown("description", window, cx)
            });

        let mut timeline: Vec<(String, AnyElement)> = Vec::new();
        for comment in &pull_request.comments {
            timeline.push((
                comment.created_at.clone(),
                self.render_issue_comment(comment, window, cx),
            ));
        }
        for review in &pull_request.reviews {
            if review.state == ReviewState::Pending {
                continue;
            }
            timeline.push((
                review
                    .submitted_at
                    .clone()
                    .unwrap_or_else(|| review.created_at.clone()),
                self.render_review(review, window, cx),
            ));
        }
        for thread in &pull_request.threads {
            if self.threads.is_placed(&thread.id) {
                continue;
            }
            let created_at = thread
                .comments
                .first()
                .map(|comment| comment.created_at.clone())
                .unwrap_or_default();
            timeline.push((
                created_at,
                crate::review_threads::render_thread_card(
                    self,
                    thread,
                    true,
                    view.clone(),
                    window,
                    cx,
                ),
            ));
        }
        timeline.sort_by(|a, b| a.0.cmp(&b.0));

        let inline_threads = pull_request
            .threads
            .iter()
            .filter(|thread| self.threads.is_placed(&thread.id))
            .count();

        let reviewers = (!pull_request.requested_reviewers.is_empty()).then(|| {
            Label::new(format!(
                "Review requested from {}",
                pull_request.requested_reviewers.join(", ")
            ))
            .size(LabelSize::Small)
            .color(Color::Muted)
        });

        let checks = (!pull_request.checks.is_empty()).then(|| {
            v_flex()
                .p_2()
                .gap_0p5()
                .rounded_md()
                .border_1()
                .border_color(border_variant)
                .child(Label::new("Checks").size(LabelSize::Small))
                .children(pull_request.checks.iter().enumerate().map(|(ix, check)| {
                    let (icon, color) = match check.status {
                        CheckStatus::Success => (IconName::Check, Color::Success),
                        CheckStatus::Pending => (IconName::CountdownTimer, Color::Warning),
                        CheckStatus::Failure => (IconName::XCircle, Color::Error),
                        CheckStatus::Neutral => (IconName::Dash, Color::Muted),
                    };
                    let url = check.url.clone();
                    h_flex()
                        .id(("pr-check", ix))
                        .gap_1()
                        .when_some(url, |this, url| {
                            this.cursor_pointer()
                                .on_click(move |_, _, cx| cx.open_url(&url))
                        })
                        .child(Icon::new(icon).size(IconSize::XSmall).color(color))
                        .child(Label::new(check.name.clone()).size(LabelSize::Small))
                }))
        });

        let composer = crate::review_threads::render_composer(
            &self.conversation_composer,
            ComposerTarget::Conversation,
            "Comment",
            None,
            false,
            view,
            self.busy.is_some(),
            cx,
        );

        v_flex()
            .id("pr-review-conversation")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.conversation_scroll)
            .child(
                v_flex()
                    .p_3()
                    .gap_3()
                    .max_w(rems(60.))
                    .child(description)
                    .children(reviewers)
                    .children(checks)
                    .when(inline_threads > 0, |this| {
                        this.child(
                            Button::new(
                                "pr-review-inline-threads",
                                format!("{inline_threads} review threads are shown inline in Files Changed"),
                            )
                            .label_size(LabelSize::Small)
                            .start_icon(Icon::new(IconName::FileDiff).size(IconSize::Small))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_tab(Tab::Files, window, cx)
                            })),
                        )
                    })
                    .children(timeline.into_iter().map(|(_, element)| element))
                    .child(Divider::horizontal())
                    .child(composer),
            )
            .vertical_scrollbar_for(&self.conversation_scroll, window, cx)
            .into_any_element()
    }

    pub(crate) fn render_markdown(&self, key: &str, window: &Window, cx: &App) -> AnyElement {
        match self.markdown(key) {
            Some(markdown) => MarkdownElement::new(
                markdown,
                MarkdownStyle::themed(MarkdownFont::Editor, window, cx),
            )
            .into_any_element(),
            None => div().into_any_element(),
        }
    }

    fn render_issue_comment(
        &self,
        comment: &IssueComment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors();
        let editing = self.threads.edit_editor(&comment.id);
        let view = cx.weak_entity();
        let actions = crate::review_threads::render_comment_actions(
            &comment.id,
            comment.viewer_can_update,
            comment.viewer_can_delete,
            crate::review_threads::CommentKind::Issue,
            view.clone(),
            editing.is_some(),
        );
        v_flex()
            .p_3()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(colors.border_variant)
            .child(render_comment_header(
                &comment.author,
                &comment.created_at,
                Some(actions.into_any_element()),
                cx,
            ))
            .child(match editing {
                Some(editor) => crate::review_threads::render_composer(
                    &editor,
                    ComposerTarget::EditIssueComment(comment.id.clone()),
                    "Update Comment",
                    None,
                    false,
                    view,
                    self.busy.is_some(),
                    cx,
                )
                .into_any_element(),
                None => self.render_markdown(&comment.id, window, cx),
            })
            .into_any_element()
    }

    fn render_review(
        &self,
        review: &Review,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors();
        let (verb, color, icon) = match review.state {
            ReviewState::Approved => ("approved these changes", Color::Success, IconName::Check),
            ReviewState::ChangesRequested => ("requested changes", Color::Error, IconName::XCircle),
            ReviewState::Dismissed => ("left a dismissed review", Color::Muted, IconName::Dash),
            ReviewState::Commented | ReviewState::Pending => {
                ("reviewed", Color::Muted, IconName::Eye)
            }
        };
        let has_body = !review.body.trim().is_empty();
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(icon).size(IconSize::Small).color(color))
                    .child(render_actor_avatar(&review.author, px(16.)))
                    .child(
                        Label::new(format!("{} {verb}", author_login(&review.author)))
                            .size(LabelSize::Small),
                    )
                    .child(
                        Label::new(format_relative_time(
                            review.submitted_at.as_deref().unwrap_or(&review.created_at),
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
            )
            .when(has_body, |this| {
                this.child(
                    div()
                        .p_3()
                        .rounded_md()
                        .border_1()
                        .border_color(colors.border_variant)
                        .child(self.render_markdown(&review.id, window, cx)),
                )
            })
            .into_any_element()
    }
}

pub(crate) fn render_actor_avatar(actor: &Option<Actor>, size: Pixels) -> AnyElement {
    match actor.as_ref().and_then(|actor| actor.avatar_url.clone()) {
        Some(url) => Avatar::new(url).size(size).into_any_element(),
        None => Icon::new(IconName::Person)
            .size(IconSize::Small)
            .color(Color::Muted)
            .into_any_element(),
    }
}

pub(crate) fn render_comment_header(
    author: &Option<Actor>,
    created_at: &str,
    trailing: Option<AnyElement>,
    _cx: &App,
) -> impl IntoElement {
    h_flex()
        .gap_2()
        .justify_between()
        .child(
            h_flex()
                .gap_2()
                .child(render_actor_avatar(author, px(18.)))
                .child(Label::new(author_login(author).to_string()).size(LabelSize::Small))
                .child(
                    Label::new(format_relative_time(created_at))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
        )
        .children(trailing)
}

impl EventEmitter<ItemEvent> for PullRequestView {}

impl Focusable for PullRequestView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.tab == Tab::Files {
            self.diff_editor.focus_handle(cx)
        } else {
            self.focus_handle.clone()
        }
    }
}

impl Item for PullRequestView {
    type Event = ItemEvent;

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::GitBranch).color(Color::Muted))
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        match &self.pull_request {
            Some(pull_request) => format!(
                "#{} {}",
                pull_request.number,
                util::truncate_and_trailoff(&pull_request.title, 30)
            )
            .into(),
            None => format!("#{}", self.number).into(),
        }
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(match &self.pull_request {
            Some(pull_request) => format!(
                "{} #{}: {}",
                self.repo.full_name(),
                pull_request.number,
                pull_request.title
            )
            .into(),
            None => format!("{} #{}", self.repo.full_name(), self.number).into(),
        })
    }

    fn to_item_events(event: &ItemEvent, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }

    /// Exposes the diff editor the user works in, so editor actions of the workspace, like
    /// adding the selection to an agent thread, apply to it. The conversation tab shows none.
    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if self.tab != Tab::Files {
            None
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.splittable.read(cx).focused_editor().clone().into())
        } else if type_id == TypeId::of::<SplittableEditor>() {
            Some(self.splittable.clone().into())
        } else {
            None
        }
    }

    /// The pane picks this up when the view becomes active, not on tab switches, so the diff is
    /// searchable from either tab; find is only bound inside its editors anyway.
    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.splittable.clone()))
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Only the right editor joins the history: the left one shows old file versions, which
        // have no code navigation to jump from.
        self.diff_editor.update(cx, |editor, _| {
            editor.set_nav_history(Some(nav_history.clone()))
        });
        self.nav_history = Some(nav_history);
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.tab {
            Tab::Files => self
                .diff_editor
                .update(cx, |editor, cx| editor.deactivated(window, cx)),
            Tab::Conversation => {
                if let Some(nav_history) = self.nav_history.as_mut() {
                    nav_history.push(Some(ConversationNavigation), None, cx);
                }
            }
        }
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let tab = if data.downcast_ref::<ConversationNavigation>().is_some() {
            Tab::Conversation
        } else {
            Tab::Files
        };
        let switched_tab = self.tab != tab;
        if switched_tab {
            self.set_tab(tab, window, cx);
        }
        let moved = tab == Tab::Files
            && self
                .diff_editor
                .update(cx, |editor, cx| editor.navigate(data, window, cx));
        switched_tab || moved
    }
}

impl Render for PullRequestView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let background = cx.theme().colors().editor_background;
        let body = match &self.load_state {
            LoadState::Loading => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(Label::new("Loading pull request…").color(Color::Muted))
                .into_any_element(),
            LoadState::Failed(error) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .p_4()
                .child(Label::new("Failed to load pull request").color(Color::Error))
                .child(
                    Label::new(error.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Button::new("pr-review-retry", "Retry").on_click(cx.listener(
                        |this, _, window, cx| {
                            this.load_state = LoadState::Loading;
                            this.refresh(window, cx);
                        },
                    )),
                )
                .into_any_element(),
            LoadState::Loaded => match self.tab {
                Tab::Conversation => self.render_conversation(window, cx),
                Tab::Files => self.render_files(window, cx),
            },
        };

        v_flex()
            .key_context("PullRequestView")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::refresh_action))
            .on_action(cx.listener(Self::open_in_browser))
            .on_action(cx.listener(Self::show_conversation))
            .on_action(cx.listener(Self::show_files))
            .on_action(cx.listener(Self::checkout))
            .on_action(cx.listener(Self::checkout_in_worktree))
            .on_action(cx.listener(Self::toggle_review_panel))
            .on_action(cx.listener(Self::add_comment_action))
            .on_action(cx.listener(Self::next_thread))
            .on_action(cx.listener(Self::previous_thread))
            .on_action(cx.listener(Self::open_file))
            .size_full()
            .bg(background)
            .child(self.render_header(window, cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}

pub(crate) fn comment_mode_label(mode: CommentMode, has_pending_review: bool) -> &'static str {
    match mode {
        CommentMode::Single => "Add Single Comment",
        CommentMode::Review if has_pending_review => "Add Review Comment",
        CommentMode::Review => "Start a Review",
    }
}
