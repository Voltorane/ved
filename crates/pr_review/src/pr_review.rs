mod github;
mod picker;
mod pr_diff;
mod pr_view;
mod review_threads;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use anyhow::{Context as _, Result, bail};
use git::{GitHostingProviderRegistry, parse_git_remote_url};
use gpui::{App, AppContext as _, Context, Entity, Window, actions};
use project::git_store::Repository;
use std::{path::Path, sync::Arc};
use workspace::{Workspace, notifications::NotifyTaskExt as _};

pub use github::{DiffSide, GithubRepo, PullRequest};
pub use pr_diff::{PrDiff, PrFileDiff};
pub use pr_view::PullRequestView;

actions!(
    pr_review,
    [
        /// Lists open pull requests of the current repository and opens one for review.
        OpenPullRequest,
        /// Opens the pull request of the checked out branch for review.
        OpenCurrentBranchPullRequest,
        /// Reloads the pull request, its comments and its diff.
        Refresh,
        /// Opens the panel for submitting the pending review.
        SubmitReview,
        /// Starts a review comment on the selected lines.
        AddComment,
        /// Submits the focused comment as part of the pending review.
        SubmitComment,
        /// Submits the focused comment immediately, outside of the pending review.
        SubmitSingleComment,
        /// Discards the focused comment draft.
        CancelComment,
        /// Checks out the pull request branch locally.
        CheckoutPullRequest,
        /// Checks out the pull request into a new git worktree and opens it.
        CheckoutPullRequestInWorktree,
        /// Opens the pull request on GitHub.
        OpenInBrowser,
        /// Shows the pull request description and conversation.
        ShowConversation,
        /// Shows the changed files of the pull request.
        ShowFiles,
        /// Moves to the next comment thread in the diff.
        NextThread,
        /// Moves to the previous comment thread in the diff.
        PreviousThread,
        /// Opens the file under the cursor from the working tree.
        OpenFile,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &OpenPullRequest, window, cx| {
            picker::open(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &OpenCurrentBranchPullRequest, window, cx| {
            open_current_branch_pull_request(workspace, window, cx);
        });
    })
    .detach();
}

/// The local git repository a review runs against.
#[derive(Clone)]
pub(crate) struct LocalRepository {
    pub(crate) repository: Entity<Repository>,
    pub(crate) work_dir: Arc<Path>,
}

pub(crate) fn active_local_repository(workspace: &Workspace, cx: &App) -> Result<LocalRepository> {
    let project = workspace.project().read(cx);
    if !project.is_local() {
        bail!("Pull request reviews are only available for local projects");
    }
    let repository = project
        .active_repository(cx)
        .context("Open a project inside a git repository to review pull requests")?;
    let work_dir = repository.read(cx).work_directory_abs_path.clone();
    Ok(LocalRepository {
        repository,
        work_dir,
    })
}

/// GitHub repositories reachable through the remotes of `work_dir`, `upstream` and `origin` first.
pub(crate) async fn github_repos(
    work_dir: &Path,
    registry: Arc<GitHostingProviderRegistry>,
) -> Result<Vec<GithubRepo>> {
    let mut remotes = pr_diff::remote_urls(work_dir).await?;
    remotes.sort_by_key(|(name, _)| match name.as_str() {
        "upstream" => 0,
        "origin" => 1,
        _ => 2,
    });
    let mut repos: Vec<GithubRepo> = Vec::new();
    for (remote, url) in remotes {
        let Some((provider, parsed)) = parse_git_remote_url(registry.clone(), &url) else {
            continue;
        };
        if provider.name() != "GitHub" {
            continue;
        }
        let repo = GithubRepo {
            owner: parsed.owner.to_string(),
            name: parsed.repo.to_string(),
            remote,
        };
        if !repos
            .iter()
            .any(|known| known.owner == repo.owner && known.name == repo.name)
        {
            repos.push(repo);
        }
    }
    if repos.is_empty() {
        bail!("No GitHub remote found in {}", work_dir.display());
    }
    Ok(repos)
}

pub(crate) fn open_pull_request(
    workspace: &mut Workspace,
    local: LocalRepository,
    repo: GithubRepo,
    number: u64,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let existing = workspace
        .active_pane()
        .read(cx)
        .items()
        .filter_map(|item| item.downcast::<PullRequestView>())
        .find(|view| view.read(cx).is_for(&repo, number));
    if let Some(existing) = existing {
        workspace.activate_item(&existing, true, true, window, cx);
        return;
    }
    let workspace_handle = cx.entity();
    let project = workspace.project().clone();
    let view = cx.new(|cx| {
        let mut view =
            PullRequestView::new(repo, number, local, project, workspace_handle, window, cx);
        view.refresh(window, cx);
        view
    });
    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
}

fn open_current_branch_pull_request(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let local = match active_local_repository(workspace, cx) {
        Ok(local) => local,
        Err(error) => {
            workspace.show_error(error, cx);
            return;
        }
    };
    let (branch, remote_branch, tracking_remote, head_sha) = {
        let repository = local.repository.read(cx);
        let branch = repository.branch.as_ref();
        let upstream = branch.and_then(|branch| branch.upstream.as_ref());
        (
            branch.map(|branch| branch.name().to_string()),
            upstream.and_then(|upstream| upstream.branch_name().map(str::to_string)),
            upstream.and_then(|upstream| upstream.remote_name().map(str::to_string)),
            repository
                .head_commit
                .as_ref()
                .map(|commit| commit.sha.to_string()),
        )
    };
    let registry = GitHostingProviderRegistry::default_global(cx);
    cx.spawn_in(window, async move |workspace, cx| {
        let branch = branch.context("The repository has no checked out branch")?;
        let head_branch = remote_branch.unwrap_or_else(|| branch.clone());
        let repos = github_repos(&local.work_dir, registry).await?;
        // `gh pr list --head` matches the branch name in every fork, so only accept a pull
        // request at our exact commit or one coming from the fork we push to.
        let head_owner = tracking_remote
            .as_deref()
            .and_then(|remote| repos.iter().find(|repo| repo.remote == remote))
            .or_else(|| repos.iter().find(|repo| repo.remote == "origin"))
            .map(|repo| repo.owner.clone());
        let mut errors = Vec::new();
        for repo in &repos {
            let candidates = match github::pull_requests_for_branch(repo, &head_branch).await {
                Ok(candidates) => candidates,
                Err(error) => {
                    errors.push(error);
                    continue;
                }
            };
            let matching = candidates
                .iter()
                .find(|candidate| head_sha.as_deref() == Some(candidate.head_ref_oid.as_str()))
                .or_else(|| {
                    candidates.iter().find(|candidate| {
                        head_owner.is_some() && candidate.head_owner == head_owner
                    })
                });
            if let Some(candidate) = matching {
                let number = candidate.number;
                let repo = repo.clone();
                workspace.update_in(cx, |workspace, window, cx| {
                    open_pull_request(workspace, local, repo, number, window, cx);
                })?;
                return Ok(());
            }
        }
        if let Some(error) = errors.into_iter().next() {
            return Err(error);
        }
        bail!("No open pull request found for branch {head_branch}")
    })
    .detach_and_notify_err(workspace.weak_handle(), window, cx);
}
