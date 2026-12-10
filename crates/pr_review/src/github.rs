use anyhow::{Context as _, Result, anyhow, bail};
use futures::future;
use futures_lite::AsyncWriteExt as _;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::path::Path;
use util::command::{Stdio, new_command};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GithubRepo {
    pub owner: String,
    pub name: String,
    /// The git remote of the local repository that points at this GitHub repository.
    pub remote: String,
}

impl GithubRepo {
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Actor {
    pub login: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

pub fn author_login(author: &Option<Actor>) -> &str {
    author
        .as_ref()
        .map_or("ghost", |actor| actor.login.as_str())
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PullRequestState {
    Open,
    Closed,
    Merged,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Mergeable {
    Mergeable,
    Conflicting,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewState {
    Pending,
    Commented,
    Approved,
    ChangesRequested,
    Dismissed,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DiffSide {
    Left,
    Right,
}

impl DiffSide {
    fn as_graphql(self) -> &'static str {
        match self {
            DiffSide::Left => "LEFT",
            DiffSide::Right => "RIGHT",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ThreadSubject {
    Line,
    File,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewEvent {
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewEvent {
    fn as_graphql(self) -> &'static str {
        match self {
            ReviewEvent::Comment => "COMMENT",
            ReviewEvent::Approve => "APPROVE",
            ReviewEvent::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    fn as_graphql(self) -> &'static str {
        match self {
            MergeMethod::Merge => "MERGE",
            MergeMethod::Squash => "SQUASH",
            MergeMethod::Rebase => "REBASE",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    Pending,
    Success,
    Failure,
    Neutral,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub name: String,
    pub status: CheckStatus,
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PullRequestListItem {
    pub repo: GithubRepo,
    pub number: u64,
    pub title: String,
    pub url: String,
    pub author: Option<Actor>,
    pub head_ref_name: String,
    pub base_ref_name: String,
    pub is_draft: bool,
    pub review_decision: Option<ReviewDecision>,
    pub updated_at: String,
    pub additions: u64,
    pub deletions: u64,
    pub review_requested_from_viewer: bool,
    pub viewer_is_author: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IssueComment {
    pub id: String,
    pub author: Option<Actor>,
    pub body: String,
    pub created_at: String,
    pub url: String,
    pub viewer_can_update: bool,
    pub viewer_can_delete: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    pub id: String,
    pub author: Option<Actor>,
    pub body: String,
    pub state: ReviewState,
    pub submitted_at: Option<String>,
    pub created_at: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReviewComment {
    pub id: String,
    pub author: Option<Actor>,
    pub body: String,
    pub created_at: String,
    pub url: String,
    pub is_pending: bool,
    pub viewer_can_update: bool,
    pub viewer_can_delete: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReviewThread {
    pub id: String,
    pub path: String,
    pub is_resolved: bool,
    pub is_outdated: bool,
    /// The last line of the commented range in the current diff, absent once outdated.
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    pub original_line: Option<u32>,
    pub diff_side: DiffSide,
    pub subject: ThreadSubject,
    pub viewer_can_resolve: bool,
    pub viewer_can_unresolve: bool,
    pub viewer_can_reply: bool,
    pub comments: Vec<ReviewComment>,
}

impl ReviewThread {
    pub fn is_pending(&self) -> bool {
        self.comments
            .first()
            .is_some_and(|comment| comment.is_pending)
    }

    /// Whether the thread is anchored to a line that is still part of the diff.
    pub fn is_on_diff(&self) -> bool {
        self.subject == ThreadSubject::Line && !self.is_outdated && self.line.is_some()
    }

    pub fn display_line(&self) -> Option<u32> {
        self.line.or(self.original_line)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FileChangeType {
    Added,
    Deleted,
    Renamed,
    Copied,
    Modified,
    Changed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChangedFile {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
    pub change_type: FileChangeType,
    pub viewed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PullRequest {
    pub repo: GithubRepo,
    pub id: String,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub url: String,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub created_at: String,
    pub author: Option<Actor>,
    pub base_ref_name: String,
    pub head_ref_name: String,
    pub base_ref_oid: String,
    pub head_ref_oid: String,
    pub head_repository: Option<String>,
    pub mergeable: Mergeable,
    pub review_decision: Option<ReviewDecision>,
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
    pub viewer_login: String,
    pub checks: Vec<Check>,
    pub requested_reviewers: Vec<String>,
    pub comments: Vec<IssueComment>,
    pub reviews: Vec<Review>,
    pub threads: Vec<ReviewThread>,
    pub files: Vec<ChangedFile>,
}

impl PullRequest {
    pub fn pending_review(&self) -> Option<&Review> {
        self.reviews.iter().find(|review| {
            review.state == ReviewState::Pending
                && author_login(&review.author) == self.viewer_login
        })
    }

    pub fn pending_comment_count(&self) -> usize {
        self.threads
            .iter()
            .flat_map(|thread| &thread.comments)
            .filter(|comment| comment.is_pending)
            .count()
    }

    pub fn viewer_is_author(&self) -> bool {
        author_login(&self.author) == self.viewer_login
    }

    pub fn checks_summary(&self) -> Option<CheckStatus> {
        if self.checks.is_empty() {
            return None;
        }
        if self
            .checks
            .iter()
            .any(|check| check.status == CheckStatus::Failure)
        {
            Some(CheckStatus::Failure)
        } else if self
            .checks
            .iter()
            .any(|check| check.status == CheckStatus::Pending)
        {
            Some(CheckStatus::Pending)
        } else {
            Some(CheckStatus::Success)
        }
    }
}

/// Where a new review comment goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentMode {
    /// Posted immediately, visible to everyone.
    Single,
    /// Added to the viewer's pending review, which is created when needed.
    Review,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewThreadLocation {
    pub path: String,
    pub line: u32,
    pub side: DiffSide,
    /// Present for comments spanning several lines.
    pub start: Option<(u32, DiffSide)>,
}

pub fn not_installed_message() -> &'static str {
    "GitHub CLI (`gh`) is required for pull request reviews. Install it and run `gh auth login`."
}

async fn run_gh(args: &[&str], stdin: Option<Vec<u8>>, cwd: Option<&Path>) -> Result<Vec<u8>> {
    let mut command = new_command("gh");
    command
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bail!(not_installed_message())
        }
        Err(error) => return Err(error).context("failed to run gh"),
    };
    let input = child.stdin.take();
    let write = async move {
        if let (Some(mut input), Some(bytes)) = (input, stdin) {
            input.write_all(&bytes).await?;
            input.flush().await?;
        }
        std::io::Result::Ok(())
    };
    let (write_result, output) = future::join(write, child.output()).await;
    let output = output.context("failed to wait for gh")?;
    if let Err(error) = write_result {
        log::warn!("failed to write gh stdin: {error}");
    }
    if output.status.success() {
        return Ok(output.stdout);
    }
    if let Some(message) = graphql_error_message(&output.stdout) {
        bail!(message);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim().trim_start_matches("gh: ");
    if stderr.is_empty() {
        bail!("gh {} failed with {}", args.join(" "), output.status);
    }
    bail!("{stderr}")
}

fn graphql_error_message(stdout: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(stdout).ok()?;
    let errors = value.get("errors")?.as_array()?;
    let messages = errors
        .iter()
        .filter_map(|error| error.get("message")?.as_str())
        .collect::<Vec<_>>();
    (!messages.is_empty()).then(|| messages.join("\n"))
}

async fn graphql<T: DeserializeOwned>(query: &str, variables: Value) -> Result<T> {
    let body = serde_json::to_vec(&json!({ "query": query, "variables": variables }))?;
    let stdout = run_gh(&["api", "graphql", "--input", "-"], Some(body), None).await?;
    parse_graphql_response(&stdout)
}

fn parse_graphql_response<T: DeserializeOwned>(stdout: &[u8]) -> Result<T> {
    if let Some(message) = graphql_error_message(stdout) {
        bail!(message);
    }
    #[derive(Deserialize)]
    struct Response<T> {
        data: T,
    }
    let response: Response<T> =
        serde_json::from_slice(stdout).context("failed to parse GitHub response")?;
    Ok(response.data)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    nodes: Vec<Option<T>>,
    #[serde(default)]
    page_info: Option<PageInfo>,
}

impl<T> Connection<T> {
    fn into_nodes(self) -> Vec<T> {
        self.nodes.into_iter().flatten().collect()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReviewRequest {
    requested_reviewer: Option<RawReviewer>,
}

#[derive(Deserialize)]
struct RawReviewer {
    login: Option<String>,
    name: Option<String>,
}

impl RawReviewRequest {
    fn reviewer_name(self) -> Option<String> {
        let reviewer = self.requested_reviewer?;
        reviewer.login.or(reviewer.name)
    }
}

const LIST_QUERY: &str = r#"
query($owner: String!, $name: String!) {
  viewer { login }
  repository(owner: $owner, name: $name) {
    pullRequests(states: OPEN, first: 100, orderBy: {field: UPDATED_AT, direction: DESC}) {
      nodes {
        number title url isDraft updatedAt headRefName baseRefName additions deletions reviewDecision
        author { login avatarUrl }
        reviewRequests(first: 20) { nodes { requestedReviewer { ... on User { login } ... on Team { name } } } }
      }
    }
  }
}
"#;

pub async fn list_pull_requests(repo: &GithubRepo) -> Result<Vec<PullRequestListItem>> {
    let stdout = run_gh(
        &["api", "graphql", "--input", "-"],
        Some(serde_json::to_vec(&json!({
            "query": LIST_QUERY,
            "variables": { "owner": repo.owner, "name": repo.name },
        }))?),
        None,
    )
    .await?;
    parse_pull_request_list(repo, &stdout)
}

fn parse_pull_request_list(repo: &GithubRepo, stdout: &[u8]) -> Result<Vec<PullRequestListItem>> {
    #[derive(Deserialize)]
    struct Data {
        viewer: Actor,
        repository: Option<RawRepository>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RawRepository {
        pull_requests: Connection<RawListItem>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RawListItem {
        number: u64,
        title: String,
        url: String,
        is_draft: bool,
        updated_at: String,
        head_ref_name: String,
        base_ref_name: String,
        additions: u64,
        deletions: u64,
        review_decision: Option<ReviewDecision>,
        author: Option<Actor>,
        review_requests: Connection<RawReviewRequest>,
    }

    let data: Data = parse_graphql_response(stdout)?;
    let repository = data
        .repository
        .with_context(|| format!("repository {} not found", repo.full_name()))?;
    let viewer = data.viewer.login;
    Ok(repository
        .pull_requests
        .into_nodes()
        .into_iter()
        .map(|item| {
            let requested = item
                .review_requests
                .into_nodes()
                .into_iter()
                .filter_map(RawReviewRequest::reviewer_name)
                .any(|reviewer| reviewer == viewer);
            PullRequestListItem {
                repo: repo.clone(),
                number: item.number,
                title: item.title,
                url: item.url,
                viewer_is_author: author_login(&item.author) == viewer,
                author: item.author,
                head_ref_name: item.head_ref_name,
                base_ref_name: item.base_ref_name,
                is_draft: item.is_draft,
                review_decision: item.review_decision,
                updated_at: item.updated_at,
                additions: item.additions,
                deletions: item.deletions,
                review_requested_from_viewer: requested,
            }
        })
        .collect())
}

/// Finds the open pull request whose head is `branch`.
/// An open pull request whose head branch has a given name, in any fork.
#[derive(Clone, Debug, PartialEq)]
pub struct BranchPullRequest {
    pub number: u64,
    pub head_ref_oid: String,
    pub head_owner: Option<String>,
}

pub async fn pull_requests_for_branch(
    repo: &GithubRepo,
    branch: &str,
) -> Result<Vec<BranchPullRequest>> {
    let stdout = run_gh(
        &[
            "pr",
            "list",
            "--repo",
            &repo.full_name(),
            "--head",
            branch,
            "--state",
            "open",
            "--limit",
            "50",
            "--json",
            "number,headRefOid,headRepositoryOwner",
        ],
        None,
        None,
    )
    .await?;
    parse_branch_pull_requests(&stdout)
}

fn parse_branch_pull_requests(stdout: &[u8]) -> Result<Vec<BranchPullRequest>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Item {
        number: u64,
        head_ref_oid: String,
        head_repository_owner: Option<Owner>,
    }
    #[derive(Deserialize)]
    struct Owner {
        login: String,
    }
    let items: Vec<Item> = serde_json::from_slice(stdout).context("failed to parse gh output")?;
    Ok(items
        .into_iter()
        .map(|item| BranchPullRequest {
            number: item.number,
            head_ref_oid: item.head_ref_oid,
            head_owner: item.head_repository_owner.map(|owner| owner.login),
        })
        .collect())
}

const THREAD_FIELDS: &str = r#"
fragment ThreadFields on PullRequestReviewThread {
  id isResolved isOutdated path line originalLine startLine diffSide subjectType
  viewerCanResolve viewerCanUnresolve viewerCanReply
  comments(first: 100) {
    nodes { id author { login avatarUrl } body createdAt url state viewerCanUpdate viewerCanDelete }
  }
}
"#;

const DETAIL_QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!) {
  viewer { login }
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      id number title body url state isDraft createdAt
      author { login avatarUrl }
      baseRefName headRefName baseRefOid headRefOid
      headRepository { nameWithOwner }
      mergeable reviewDecision additions deletions changedFiles
      reviewRequests(first: 20) { nodes { requestedReviewer { ... on User { login } ... on Team { name } } } }
      commits(last: 1) { nodes { commit { statusCheckRollup { contexts(first: 100) { nodes {
        __typename
        ... on CheckRun { name status conclusion detailsUrl }
        ... on StatusContext { context state targetUrl }
      } } } } } }
      comments(first: 100) { pageInfo { hasNextPage endCursor } nodes { id author { login avatarUrl } body createdAt url viewerCanUpdate viewerCanDelete } }
      reviews(first: 100) { pageInfo { hasNextPage endCursor } nodes { id author { login avatarUrl } body state submittedAt createdAt url } }
      reviewThreads(first: 100) { pageInfo { hasNextPage endCursor } nodes { ...ThreadFields } }
      files(first: 100) { pageInfo { hasNextPage endCursor } nodes { path additions deletions changeType viewerViewedState } }
    }
  }
}
"#;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawThread {
    id: String,
    is_resolved: bool,
    is_outdated: bool,
    path: String,
    line: Option<u32>,
    original_line: Option<u32>,
    start_line: Option<u32>,
    diff_side: DiffSide,
    subject_type: Option<ThreadSubject>,
    viewer_can_resolve: bool,
    viewer_can_unresolve: bool,
    viewer_can_reply: bool,
    comments: Connection<RawReviewComment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReviewComment {
    id: String,
    author: Option<Actor>,
    body: String,
    created_at: String,
    url: String,
    state: String,
    viewer_can_update: bool,
    viewer_can_delete: bool,
}

impl From<RawThread> for ReviewThread {
    fn from(thread: RawThread) -> Self {
        ReviewThread {
            id: thread.id,
            path: thread.path,
            is_resolved: thread.is_resolved,
            is_outdated: thread.is_outdated,
            line: thread.line,
            start_line: thread.start_line,
            original_line: thread.original_line,
            diff_side: thread.diff_side,
            subject: thread.subject_type.unwrap_or(ThreadSubject::Line),
            viewer_can_resolve: thread.viewer_can_resolve,
            viewer_can_unresolve: thread.viewer_can_unresolve,
            viewer_can_reply: thread.viewer_can_reply,
            comments: thread
                .comments
                .into_nodes()
                .into_iter()
                .map(|comment| ReviewComment {
                    is_pending: comment.state == "PENDING",
                    id: comment.id,
                    author: comment.author,
                    body: comment.body,
                    created_at: comment.created_at,
                    url: comment.url,
                    viewer_can_update: comment.viewer_can_update,
                    viewer_can_delete: comment.viewer_can_delete,
                })
                .collect(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFile {
    path: String,
    additions: u64,
    deletions: u64,
    change_type: FileChangeType,
    viewer_viewed_state: Option<String>,
}

impl From<RawFile> for ChangedFile {
    fn from(file: RawFile) -> Self {
        ChangedFile {
            path: file.path,
            additions: file.additions,
            deletions: file.deletions,
            change_type: file.change_type,
            viewed: file.viewer_viewed_state.as_deref() == Some("VIEWED"),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPullRequest {
    id: String,
    number: u64,
    title: String,
    body: String,
    url: String,
    state: PullRequestState,
    is_draft: bool,
    created_at: String,
    author: Option<Actor>,
    base_ref_name: String,
    head_ref_name: String,
    base_ref_oid: String,
    head_ref_oid: String,
    head_repository: Option<RawNameWithOwner>,
    mergeable: Mergeable,
    review_decision: Option<ReviewDecision>,
    additions: u64,
    deletions: u64,
    changed_files: u64,
    review_requests: Connection<RawReviewRequest>,
    commits: Connection<RawCommitNode>,
    comments: Connection<IssueComment>,
    reviews: Connection<Review>,
    review_threads: Connection<RawThread>,
    files: Option<Connection<RawFile>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNameWithOwner {
    name_with_owner: String,
}

#[derive(Deserialize)]
struct RawCommitNode {
    commit: RawCommit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCommit {
    status_check_rollup: Option<RawRollup>,
}

#[derive(Deserialize)]
struct RawRollup {
    contexts: Connection<RawCheckContext>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum RawCheckContext {
    CheckRun {
        name: String,
        status: String,
        conclusion: Option<String>,
        #[serde(rename = "detailsUrl")]
        details_url: Option<String>,
    },
    StatusContext {
        context: String,
        state: String,
        #[serde(rename = "targetUrl")]
        target_url: Option<String>,
    },
}

impl From<RawCheckContext> for Check {
    fn from(context: RawCheckContext) -> Self {
        match context {
            RawCheckContext::CheckRun {
                name,
                status,
                conclusion,
                details_url,
            } => {
                let status = if status != "COMPLETED" {
                    CheckStatus::Pending
                } else {
                    match conclusion.as_deref() {
                        Some("SUCCESS") => CheckStatus::Success,
                        Some("NEUTRAL") | Some("SKIPPED") | Some("STALE") => CheckStatus::Neutral,
                        _ => CheckStatus::Failure,
                    }
                };
                Check {
                    name,
                    status,
                    url: details_url,
                }
            }
            RawCheckContext::StatusContext {
                context,
                state,
                target_url,
            } => Check {
                name: context,
                status: match state.as_str() {
                    "SUCCESS" => CheckStatus::Success,
                    "PENDING" | "EXPECTED" => CheckStatus::Pending,
                    _ => CheckStatus::Failure,
                },
                url: target_url,
            },
        }
    }
}

#[derive(Deserialize)]
struct DetailData {
    viewer: Actor,
    repository: Option<DetailRepository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DetailRepository {
    pull_request: Option<RawPullRequest>,
}

/// Which paginated connection of a pull request to load more of.
#[derive(Clone, Copy)]
enum PagedField {
    Comments,
    Reviews,
    Threads,
    Files,
}

impl PagedField {
    fn query(self) -> String {
        let (field, nodes, fragment) = match self {
            PagedField::Comments => (
                "comments",
                "id author { login avatarUrl } body createdAt url viewerCanUpdate viewerCanDelete",
                "",
            ),
            PagedField::Reviews => (
                "reviews",
                "id author { login avatarUrl } body state submittedAt createdAt url",
                "",
            ),
            PagedField::Threads => ("reviewThreads", "...ThreadFields", THREAD_FIELDS),
            PagedField::Files => (
                "files",
                "path additions deletions changeType viewerViewedState",
                "",
            ),
        };
        format!(
            "query($owner: String!, $name: String!, $number: Int!, $after: String) {{
  repository(owner: $owner, name: $name) {{ pullRequest(number: $number) {{
    {field}(first: 100, after: $after) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ {nodes} }} }}
  }} }}
}}
{fragment}"
        )
    }

    fn key(self) -> &'static str {
        match self {
            PagedField::Comments => "comments",
            PagedField::Reviews => "reviews",
            PagedField::Threads => "reviewThreads",
            PagedField::Files => "files",
        }
    }
}

async fn load_remaining_pages<T: DeserializeOwned>(
    repo: &GithubRepo,
    number: u64,
    field: PagedField,
    page_info: Option<PageInfo>,
) -> Result<Vec<T>> {
    let mut nodes = Vec::new();
    let mut page_info = page_info;
    let query = field.query();
    while let Some(PageInfo {
        has_next_page: true,
        end_cursor: Some(cursor),
    }) = page_info
    {
        let data: Value = graphql(
            &query,
            json!({ "owner": repo.owner, "name": repo.name, "number": number, "after": cursor }),
        )
        .await?;
        let connection = data
            .pointer(&format!("/repository/pullRequest/{}", field.key()))
            .cloned()
            .ok_or_else(|| anyhow!("missing {} page", field.key()))?;
        let connection: Connection<T> = serde_json::from_value(connection)?;
        page_info = connection.page_info;
        nodes.extend(connection.nodes.into_iter().flatten());
    }
    Ok(nodes)
}

pub async fn load_pull_request(repo: &GithubRepo, number: u64) -> Result<PullRequest> {
    let query = format!("{DETAIL_QUERY}{THREAD_FIELDS}");
    let data: DetailData = graphql(
        &query,
        json!({ "owner": repo.owner, "name": repo.name, "number": number }),
    )
    .await?;
    let raw = data
        .repository
        .and_then(|repository| repository.pull_request)
        .with_context(|| format!("pull request #{number} not found in {}", repo.full_name()))?;

    let mut comments = raw.comments.nodes.into_iter().flatten().collect::<Vec<_>>();
    comments.extend(
        load_remaining_pages::<IssueComment>(
            repo,
            number,
            PagedField::Comments,
            raw.comments.page_info,
        )
        .await?,
    );
    let mut reviews = raw.reviews.nodes.into_iter().flatten().collect::<Vec<_>>();
    reviews.extend(
        load_remaining_pages::<Review>(repo, number, PagedField::Reviews, raw.reviews.page_info)
            .await?,
    );
    let mut threads = raw
        .review_threads
        .nodes
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    threads.extend(
        load_remaining_pages::<RawThread>(
            repo,
            number,
            PagedField::Threads,
            raw.review_threads.page_info,
        )
        .await?,
    );
    let mut files = Vec::new();
    if let Some(connection) = raw.files {
        files.extend(connection.nodes.into_iter().flatten());
        files.extend(
            load_remaining_pages::<RawFile>(repo, number, PagedField::Files, connection.page_info)
                .await?,
        );
    }

    let checks = raw
        .commits
        .into_nodes()
        .into_iter()
        .filter_map(|node| node.commit.status_check_rollup)
        .flat_map(|rollup| rollup.contexts.into_nodes())
        .map(Check::from)
        .collect();

    Ok(PullRequest {
        repo: repo.clone(),
        id: raw.id,
        number: raw.number,
        title: raw.title,
        body: raw.body,
        url: raw.url,
        state: raw.state,
        is_draft: raw.is_draft,
        created_at: raw.created_at,
        author: raw.author,
        base_ref_name: raw.base_ref_name,
        head_ref_name: raw.head_ref_name,
        base_ref_oid: raw.base_ref_oid,
        head_ref_oid: raw.head_ref_oid,
        head_repository: raw
            .head_repository
            .map(|repository| repository.name_with_owner),
        mergeable: raw.mergeable,
        review_decision: raw.review_decision,
        additions: raw.additions,
        deletions: raw.deletions,
        changed_files: raw.changed_files,
        viewer_login: data.viewer.login,
        checks,
        requested_reviewers: raw
            .review_requests
            .into_nodes()
            .into_iter()
            .filter_map(RawReviewRequest::reviewer_name)
            .collect(),
        comments,
        reviews,
        threads: threads.into_iter().map(ReviewThread::from).collect(),
        files: files.into_iter().map(ChangedFile::from).collect(),
    })
}

async fn mutate(query: &str, variables: Value) -> Result<Value> {
    graphql::<Value>(query, variables).await
}

fn draft_thread(location: &NewThreadLocation, body: &str) -> Value {
    let mut thread = json!({
        "path": location.path,
        "line": location.line,
        "side": location.side.as_graphql(),
        "body": body,
    });
    if let Some((start_line, start_side)) = location.start {
        thread["startLine"] = json!(start_line);
        thread["startSide"] = json!(start_side.as_graphql());
    }
    thread
}

/// Starts a new comment thread on a diff line.
pub async fn add_review_thread(
    pull_request: &PullRequest,
    location: &NewThreadLocation,
    body: &str,
    mode: CommentMode,
) -> Result<()> {
    let pending_review = pull_request
        .pending_review()
        .map(|review| review.id.clone());
    match (mode, pending_review) {
        (CommentMode::Review, Some(review_id)) => {
            let mut input = draft_thread(location, body);
            input["pullRequestReviewId"] = json!(review_id);
            mutate(
                "mutation($input: AddPullRequestReviewThreadInput!) { addPullRequestReviewThread(input: $input) { thread { id } } }",
                json!({ "input": input }),
            )
            .await?;
        }
        (CommentMode::Review, None) => {
            mutate(
                "mutation($input: AddPullRequestReviewInput!) { addPullRequestReview(input: $input) { pullRequestReview { id } } }",
                json!({ "input": {
                    "pullRequestId": pull_request.id,
                    "commitOID": pull_request.head_ref_oid,
                    "threads": [draft_thread(location, body)],
                } }),
            )
            .await?;
        }
        (CommentMode::Single, _) => {
            mutate(
                "mutation($input: AddPullRequestReviewInput!) { addPullRequestReview(input: $input) { pullRequestReview { id } } }",
                json!({ "input": {
                    "pullRequestId": pull_request.id,
                    "commitOID": pull_request.head_ref_oid,
                    "event": ReviewEvent::Comment.as_graphql(),
                    "threads": [draft_thread(location, body)],
                } }),
            )
            .await?;
        }
    }
    Ok(())
}

pub async fn reply_to_thread(
    pull_request: &PullRequest,
    thread_id: &str,
    body: &str,
    mode: CommentMode,
) -> Result<()> {
    let mut input = json!({ "pullRequestReviewThreadId": thread_id, "body": body });
    if mode == CommentMode::Review {
        let review_id = match pull_request.pending_review() {
            Some(review) => review.id.clone(),
            None => start_review(pull_request).await?,
        };
        input["pullRequestReviewId"] = json!(review_id);
    }
    mutate(
        "mutation($input: AddPullRequestReviewThreadReplyInput!) { addPullRequestReviewThreadReply(input: $input) { comment { id } } }",
        json!({ "input": input }),
    )
    .await?;
    Ok(())
}

/// Creates an empty pending review and returns its id.
pub async fn start_review(pull_request: &PullRequest) -> Result<String> {
    let data = mutate(
        "mutation($input: AddPullRequestReviewInput!) { addPullRequestReview(input: $input) { pullRequestReview { id } } }",
        json!({ "input": { "pullRequestId": pull_request.id, "commitOID": pull_request.head_ref_oid } }),
    )
    .await?;
    data.pointer("/addPullRequestReview/pullRequestReview/id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .context("GitHub did not return the new review")
}

pub async fn set_thread_resolved(thread_id: &str, resolved: bool) -> Result<()> {
    let query = if resolved {
        "mutation($id: ID!) { resolveReviewThread(input: {threadId: $id}) { thread { id } } }"
    } else {
        "mutation($id: ID!) { unresolveReviewThread(input: {threadId: $id}) { thread { id } } }"
    };
    mutate(query, json!({ "id": thread_id })).await?;
    Ok(())
}

pub async fn update_review_comment(comment_id: &str, body: &str) -> Result<()> {
    mutate(
        "mutation($id: ID!, $body: String!) { updatePullRequestReviewComment(input: {pullRequestReviewCommentId: $id, body: $body}) { pullRequestReviewComment { id } } }",
        json!({ "id": comment_id, "body": body }),
    )
    .await?;
    Ok(())
}

pub async fn delete_review_comment(comment_id: &str) -> Result<()> {
    mutate(
        "mutation($id: ID!) { deletePullRequestReviewComment(input: {id: $id}) { clientMutationId } }",
        json!({ "id": comment_id }),
    )
    .await?;
    Ok(())
}

pub async fn add_issue_comment(pull_request: &PullRequest, body: &str) -> Result<()> {
    mutate(
        "mutation($id: ID!, $body: String!) { addComment(input: {subjectId: $id, body: $body}) { clientMutationId } }",
        json!({ "id": pull_request.id, "body": body }),
    )
    .await?;
    Ok(())
}

pub async fn update_issue_comment(comment_id: &str, body: &str) -> Result<()> {
    mutate(
        "mutation($id: ID!, $body: String!) { updateIssueComment(input: {id: $id, body: $body}) { clientMutationId } }",
        json!({ "id": comment_id, "body": body }),
    )
    .await?;
    Ok(())
}

pub async fn delete_issue_comment(comment_id: &str) -> Result<()> {
    mutate(
        "mutation($id: ID!) { deleteIssueComment(input: {id: $id}) { clientMutationId } }",
        json!({ "id": comment_id }),
    )
    .await?;
    Ok(())
}

pub async fn submit_review(
    pull_request: &PullRequest,
    event: ReviewEvent,
    body: &str,
) -> Result<()> {
    match pull_request.pending_review() {
        Some(review) => {
            mutate(
                "mutation($input: SubmitPullRequestReviewInput!) { submitPullRequestReview(input: $input) { pullRequestReview { id } } }",
                json!({ "input": {
                    "pullRequestReviewId": review.id,
                    "event": event.as_graphql(),
                    "body": body,
                } }),
            )
            .await?;
        }
        None => {
            mutate(
                "mutation($input: AddPullRequestReviewInput!) { addPullRequestReview(input: $input) { pullRequestReview { id } } }",
                json!({ "input": {
                    "pullRequestId": pull_request.id,
                    "commitOID": pull_request.head_ref_oid,
                    "event": event.as_graphql(),
                    "body": body,
                } }),
            )
            .await?;
        }
    }
    Ok(())
}

pub async fn discard_pending_review(review_id: &str) -> Result<()> {
    mutate(
        "mutation($id: ID!) { deletePullRequestReview(input: {pullRequestReviewId: $id}) { clientMutationId } }",
        json!({ "id": review_id }),
    )
    .await?;
    Ok(())
}

pub async fn set_file_viewed(pull_request_id: &str, path: &str, viewed: bool) -> Result<()> {
    let query = if viewed {
        "mutation($id: ID!, $path: String!) { markFileAsViewed(input: {pullRequestId: $id, path: $path}) { clientMutationId } }"
    } else {
        "mutation($id: ID!, $path: String!) { unmarkFileAsViewed(input: {pullRequestId: $id, path: $path}) { clientMutationId } }"
    };
    mutate(query, json!({ "id": pull_request_id, "path": path })).await?;
    Ok(())
}

pub async fn merge_pull_request(pull_request: &PullRequest, method: MergeMethod) -> Result<()> {
    mutate(
        "mutation($id: ID!, $method: PullRequestMergeMethod!, $oid: GitObjectID!) { mergePullRequest(input: {pullRequestId: $id, mergeMethod: $method, expectedHeadOid: $oid}) { clientMutationId } }",
        json!({
            "id": pull_request.id,
            "method": method.as_graphql(),
            "oid": pull_request.head_ref_oid,
        }),
    )
    .await?;
    Ok(())
}

pub async fn set_pull_request_open(pull_request_id: &str, open: bool) -> Result<()> {
    let query = if open {
        "mutation($id: ID!) { reopenPullRequest(input: {pullRequestId: $id}) { clientMutationId } }"
    } else {
        "mutation($id: ID!) { closePullRequest(input: {pullRequestId: $id}) { clientMutationId } }"
    };
    mutate(query, json!({ "id": pull_request_id })).await?;
    Ok(())
}

pub async fn mark_ready_for_review(pull_request_id: &str) -> Result<()> {
    mutate(
        "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { clientMutationId } }",
        json!({ "id": pull_request_id }),
    )
    .await?;
    Ok(())
}

pub async fn checkout_pull_request(repo: &GithubRepo, number: u64, work_dir: &Path) -> Result<()> {
    run_gh(
        &[
            "pr",
            "checkout",
            &number.to_string(),
            "--repo",
            &repo.full_name(),
        ],
        None,
        Some(work_dir),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> GithubRepo {
        GithubRepo {
            owner: "octo".into(),
            name: "demo".into(),
            remote: "origin".into(),
        }
    }

    #[test]
    fn test_parse_branch_pull_requests() {
        let parsed = parse_branch_pull_requests(
            br#"[{"number":4,"headRefOid":"abc","headRepositoryOwner":{"id":"x","login":"someone"}},
                {"number":9,"headRefOid":"def","headRepositoryOwner":null}]"#,
        )
        .unwrap();
        assert_eq!(
            parsed,
            vec![
                BranchPullRequest {
                    number: 4,
                    head_ref_oid: "abc".into(),
                    head_owner: Some("someone".into()),
                },
                BranchPullRequest {
                    number: 9,
                    head_ref_oid: "def".into(),
                    head_owner: None,
                },
            ]
        );
    }

    #[test]
    fn test_graphql_errors_are_surfaced() {
        let stdout = br#"{"data":{"repository":null},"errors":[{"type":"NOT_FOUND","message":"Could not resolve"}]}"#;
        let error = parse_graphql_response::<Value>(stdout).unwrap_err();
        assert_eq!(error.to_string(), "Could not resolve");
    }

    #[test]
    fn test_parse_pull_request_list() {
        let stdout = br#"{"data":{"viewer":{"login":"me"},"repository":{"pullRequests":{"nodes":[
            {"number":7,"title":"Add thing","url":"https://github.com/octo/demo/pull/7","isDraft":false,
             "updatedAt":"2026-12-01T10:00:00Z","headRefName":"feature","baseRefName":"main",
             "additions":3,"deletions":1,"reviewDecision":"REVIEW_REQUIRED",
             "author":{"login":"someone","avatarUrl":"https://example.com/a.png"},
             "reviewRequests":{"nodes":[{"requestedReviewer":{"login":"me"}},{"requestedReviewer":{"name":"core"}}]}},
            {"number":8,"title":"Mine","url":"https://github.com/octo/demo/pull/8","isDraft":true,
             "updatedAt":"2026-12-02T10:00:00Z","headRefName":"mine","baseRefName":"main",
             "additions":0,"deletions":0,"reviewDecision":null,"author":{"login":"me"},
             "reviewRequests":{"nodes":[]}}
        ]}}}}"#;
        let items = parse_pull_request_list(&repo(), stdout).unwrap();
        assert_eq!(items.len(), 2);
        assert!(items[0].review_requested_from_viewer);
        assert!(!items[0].viewer_is_author);
        assert_eq!(
            items[0].review_decision,
            Some(ReviewDecision::ReviewRequired)
        );
        assert!(items[1].viewer_is_author);
        assert!(items[1].is_draft);
        assert_eq!(items[1].review_decision, None);
    }

    #[test]
    fn test_parse_detail() {
        let stdout = br#"{"data":{"viewer":{"login":"me"},"repository":{"pullRequest":{
            "id":"PR_1","number":7,"title":"Add thing","body":"Body","url":"u","state":"OPEN","isDraft":false,
            "createdAt":"2026-12-01T10:00:00Z","author":{"login":"someone"},
            "baseRefName":"main","headRefName":"feature","baseRefOid":"aaa","headRefOid":"bbb",
            "headRepository":{"nameWithOwner":"fork/demo"},"mergeable":"MERGEABLE","reviewDecision":null,
            "additions":3,"deletions":1,"changedFiles":1,
            "reviewRequests":{"nodes":[]},
            "commits":{"nodes":[{"commit":{"statusCheckRollup":{"contexts":{"nodes":[
                {"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS","detailsUrl":null},
                {"__typename":"StatusContext","context":"lint","state":"PENDING","targetUrl":"t"}
            ]}}}}]},
            "comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]},
            "reviews":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[
                {"id":"R1","author":{"login":"me"},"body":"","state":"PENDING","submittedAt":null,"createdAt":"2026-12-01T10:00:00Z","url":"r"}
            ]},
            "reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[
                {"id":"T1","isResolved":false,"isOutdated":false,"path":"src/lib.rs","line":4,"originalLine":4,
                 "startLine":null,"diffSide":"RIGHT","subjectType":"LINE","viewerCanResolve":true,
                 "viewerCanUnresolve":false,"viewerCanReply":true,"comments":{"nodes":[
                    {"id":"C1","author":{"login":"me"},"body":"nit","createdAt":"2026-12-01T10:00:00Z","url":"c",
                     "state":"PENDING","viewerCanUpdate":true,"viewerCanDelete":true}
                 ]}}
            ]},
            "files":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[
                {"path":"src/lib.rs","additions":3,"deletions":1,"changeType":"MODIFIED","viewerViewedState":"VIEWED"}
            ]}
        }}}}"#;
        let data: DetailData = parse_graphql_response(stdout).unwrap();
        let raw = data.repository.unwrap().pull_request.unwrap();
        assert_eq!(raw.review_threads.nodes.len(), 1);
        let checks = raw
            .commits
            .into_nodes()
            .into_iter()
            .filter_map(|node| node.commit.status_check_rollup)
            .flat_map(|rollup| rollup.contexts.into_nodes())
            .map(Check::from)
            .collect::<Vec<_>>();
        assert_eq!(checks[0].status, CheckStatus::Success);
        assert_eq!(checks[1].status, CheckStatus::Pending);
        let thread = ReviewThread::from(raw.review_threads.into_nodes().remove(0));
        assert!(thread.is_pending());
        assert!(thread.is_on_diff());
        let file = ChangedFile::from(raw.files.unwrap().into_nodes().remove(0));
        assert!(file.viewed);
    }

    #[test]
    fn test_paged_queries_reference_their_fields() {
        for field in [
            PagedField::Comments,
            PagedField::Reviews,
            PagedField::Threads,
            PagedField::Files,
        ] {
            let query = field.query();
            assert!(query.contains(&format!("{}(first: 100, after: $after)", field.key())));
        }
        assert!(
            PagedField::Threads
                .query()
                .contains("fragment ThreadFields")
        );
    }
}

/// Exercises every GitHub call against a real pull request the viewer authored.
/// Run with `PR_REVIEW_LIVE=owner/name#number PR_REVIEW_LIVE_DIR=<local clone>
/// cargo test -p pr_review live -- --ignored --nocapture`.
#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::pr_diff;

    fn live_target() -> Option<(GithubRepo, u64, std::path::PathBuf)> {
        let target = std::env::var("PR_REVIEW_LIVE").ok()?;
        let dir = std::env::var("PR_REVIEW_LIVE_DIR").ok()?;
        let (full_name, number) = target.split_once('#')?;
        let (owner, name) = full_name.split_once('/')?;
        Some((
            GithubRepo {
                owner: owner.into(),
                name: name.into(),
                remote: std::env::var("PR_REVIEW_LIVE_REMOTE").unwrap_or_else(|_| "origin".into()),
            },
            number.parse().ok()?,
            dir.into(),
        ))
    }

    #[test]
    #[ignore]
    fn live_review_round_trip() {
        let Some((repo, number, dir)) = live_target() else {
            eprintln!("PR_REVIEW_LIVE / PR_REVIEW_LIVE_DIR not set, skipping");
            return;
        };
        smol::block_on(async {
            let pull_request = load_pull_request(&repo, number).await.unwrap();
            eprintln!(
                "loaded #{} {:?}: {} files, {} threads, pending review: {:?}",
                pull_request.number,
                pull_request.title,
                pull_request.files.len(),
                pull_request.threads.len(),
                pull_request.pending_review().map(|review| &review.id)
            );
            if let Some(review) = pull_request.pending_review() {
                discard_pending_review(&review.id).await.unwrap();
            }

            let diff = pr_diff::load_pr_diff(
                &dir,
                &repo,
                number,
                &pull_request.base_ref_name,
                &pull_request.base_ref_oid,
                &pull_request.head_ref_oid,
            )
            .await
            .unwrap();
            for file in &diff.files {
                eprintln!(
                    "diff file {} (old {:?}) old={} new={} binary={}",
                    file.path,
                    file.old_path,
                    file.old_text.as_ref().map_or(0, |text| text.len()),
                    file.new_text.as_ref().map_or(0, |text| text.len()),
                    file.is_binary
                );
            }
            assert_eq!(diff.files.len(), pull_request.files.len());

            let added_file = diff
                .files
                .iter()
                .find(|file| file.old_text.is_none() && file.new_text.is_some())
                .expect("an added file");
            let deleted_file = diff
                .files
                .iter()
                .find(|file| file.new_text.is_none() && file.old_text.is_some())
                .expect("a deleted file");

            let pull_request = load_pull_request(&repo, number).await.unwrap();
            add_review_thread(
                &pull_request,
                &NewThreadLocation {
                    path: added_file.path.clone(),
                    line: 3,
                    side: DiffSide::Right,
                    start: None,
                },
                "Live test: pending review comment",
                CommentMode::Review,
            )
            .await
            .unwrap();
            let pull_request = load_pull_request(&repo, number).await.unwrap();
            let pending = pull_request
                .pending_review()
                .expect("pending review")
                .clone();
            assert_eq!(pull_request.pending_comment_count(), 1);
            let thread = pull_request
                .threads
                .iter()
                .find(|thread| thread.is_pending())
                .unwrap()
                .clone();
            assert_eq!(thread.line, Some(3));
            assert_eq!(thread.diff_side, DiffSide::Right);

            reply_to_thread(
                &pull_request,
                &thread.id,
                "Live test: pending reply",
                CommentMode::Review,
            )
            .await
            .unwrap();
            add_review_thread(
                &pull_request,
                &NewThreadLocation {
                    path: added_file.path.clone(),
                    line: 6,
                    side: DiffSide::Right,
                    start: Some((5, DiffSide::Right)),
                },
                "Live test: multi-line pending comment",
                CommentMode::Review,
            )
            .await
            .unwrap();
            let single_result = add_review_thread(
                &pull_request,
                &NewThreadLocation {
                    path: deleted_file.path.clone(),
                    line: 2,
                    side: DiffSide::Left,
                    start: None,
                },
                "Live test: single comment on a deleted line",
                CommentMode::Single,
            )
            .await;
            eprintln!("single comment while a review is pending: {single_result:?}");

            let pull_request = load_pull_request(&repo, number).await.unwrap();
            let pending_comment = pull_request
                .threads
                .iter()
                .flat_map(|thread| &thread.comments)
                .find(|comment| comment.is_pending && comment.body.contains("pending reply"))
                .unwrap()
                .clone();
            update_review_comment(&pending_comment.id, "Live test: edited pending reply")
                .await
                .unwrap();
            eprintln!(
                "pending comments before submit: {}",
                pull_request.pending_comment_count()
            );
            assert_eq!(
                pull_request.pending_review().map(|review| &review.id),
                Some(&pending.id)
            );

            let approve = submit_review(&pull_request, ReviewEvent::Approve, "").await;
            eprintln!("approving own pull request: {approve:?}");
            assert!(approve.is_err());

            let pull_request = load_pull_request(&repo, number).await.unwrap();
            submit_review(
                &pull_request,
                ReviewEvent::Comment,
                "Live test: review summary",
            )
            .await
            .unwrap();

            let pull_request = load_pull_request(&repo, number).await.unwrap();
            assert!(pull_request.pending_review().is_none());
            assert_eq!(pull_request.pending_comment_count(), 0);
            let thread = pull_request
                .threads
                .iter()
                .find(|thread| thread.id == thread.id && thread.comments.len() >= 2)
                .unwrap()
                .clone();
            assert!(
                thread
                    .comments
                    .iter()
                    .any(|comment| comment.body == "Live test: edited pending reply")
            );
            set_thread_resolved(&thread.id, true).await.unwrap();
            let pull_request = load_pull_request(&repo, number).await.unwrap();
            assert!(
                pull_request
                    .threads
                    .iter()
                    .find(|candidate| candidate.id == thread.id)
                    .unwrap()
                    .is_resolved
            );
            set_thread_resolved(&thread.id, false).await.unwrap();
            reply_to_thread(
                &pull_request,
                &thread.id,
                "Live test: immediate reply",
                CommentMode::Single,
            )
            .await
            .unwrap();
            let pull_request = load_pull_request(&repo, number).await.unwrap();
            let immediate = pull_request
                .threads
                .iter()
                .flat_map(|thread| &thread.comments)
                .find(|comment| comment.body == "Live test: immediate reply")
                .expect("immediate reply")
                .clone();
            assert!(!immediate.is_pending);
            delete_review_comment(&immediate.id).await.unwrap();

            add_issue_comment(&pull_request, "Live test: conversation comment")
                .await
                .unwrap();
            let pull_request = load_pull_request(&repo, number).await.unwrap();
            let issue_comment = pull_request
                .comments
                .iter()
                .find(|comment| comment.body == "Live test: conversation comment")
                .unwrap()
                .clone();
            update_issue_comment(&issue_comment.id, "Live test: edited conversation comment")
                .await
                .unwrap();
            delete_issue_comment(&issue_comment.id).await.unwrap();

            set_file_viewed(&pull_request.id, &added_file.path, true)
                .await
                .unwrap();
            let pull_request = load_pull_request(&repo, number).await.unwrap();
            assert!(
                pull_request
                    .files
                    .iter()
                    .find(|file| file.path == added_file.path)
                    .unwrap()
                    .viewed
            );
            set_file_viewed(&pull_request.id, &added_file.path, false)
                .await
                .unwrap();
            eprintln!(
                "final: {} threads, {} comments, {} reviews",
                pull_request.threads.len(),
                pull_request.comments.len(),
                pull_request.reviews.len()
            );
        });
    }
}
