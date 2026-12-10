use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::anyhow;
use collections::HashMap;
use fuzzy::StringMatchCandidate;
use git::GitHostingProviderRegistry;
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Global,
    SharedString, Task, WeakEntity, Window, rems,
};
use picker::{Picker, PickerDelegate};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::{
    LocalRepository, active_local_repository,
    github::{self, PullRequestListItem, ReviewDecision, author_login},
    github_repos, open_pull_request,
    pr_view::format_relative_time,
};

pub(crate) fn open(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let local = match active_local_repository(workspace, cx) {
        Ok(local) => local,
        Err(error) => {
            workspace.show_error(error, cx);
            return;
        }
    };
    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        PullRequestPicker::new(local, workspace_handle, window, cx)
    });
}

/// GitHub can take several seconds to list pull requests, so the last list of each repository
/// is shown right away while a fresh one loads.
#[derive(Default)]
struct PullRequestListCache(HashMap<Arc<Path>, (Vec<PullRequestListItem>, bool)>);

impl Global for PullRequestListCache {}

const LIST_TIMEOUT: Duration = Duration::from_secs(60);

pub struct PullRequestPicker {
    pub(crate) picker: Entity<Picker<PullRequestPickerDelegate>>,
    _load_task: Task<()>,
    _ticker: Task<()>,
}

impl PullRequestPicker {
    fn new(
        local: LocalRepository,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let cached = cx
            .try_global::<PullRequestListCache>()
            .and_then(|cache| cache.0.get(&local.work_dir))
            .cloned();
        let (state, items, multiple_repos) = match cached {
            Some((items, multiple_repos)) => (LoadState::Loaded, items, multiple_repos),
            None => (LoadState::Loading, Vec::new(), false),
        };
        let delegate = PullRequestPickerDelegate {
            local: local.clone(),
            workspace,
            items,
            matches: Vec::new(),
            selected_index: 0,
            state,
            multiple_repos,
            fetch_started: Some(Instant::now()),
            refresh_error: None,
        };
        let picker = cx.new(|cx| {
            Picker::uniform_list(delegate, window, cx)
                .initial_width(rems(40.))
                .show_scrollbar(true)
        });
        cx.subscribe(&picker, |_, _, _: &DismissEvent, cx| cx.emit(DismissEvent))
            .detach();

        let registry = GitHostingProviderRegistry::default_global(cx);
        let work_dir = local.work_dir.clone();
        let load = cx.background_spawn(async move {
            let repos = github_repos(&local.work_dir, registry).await?;
            let lists = futures::future::join_all(
                repos.iter().map(|repo| github::list_pull_requests(repo)),
            )
            .await;
            let mut items = Vec::new();
            let mut errors = Vec::new();
            for list in lists {
                match list {
                    Ok(list) => items.extend(list),
                    Err(error) => errors.push(error),
                }
            }
            if items.is_empty()
                && let Some(error) = errors.into_iter().next()
            {
                return Err(error);
            }
            sort_items(&mut items);
            anyhow::Ok((items, repos.len() > 1))
        });
        let timeout = cx.background_executor().timer(LIST_TIMEOUT);
        let picker_handle = picker.downgrade();
        let load_task = cx.spawn_in(window, async move |_, cx| {
            let result = futures_lite::future::or(load, async move {
                timeout.await;
                Err(anyhow!(
                    "GitHub did not list the pull requests within {} seconds",
                    LIST_TIMEOUT.as_secs()
                ))
            })
            .await;
            picker_handle
                .update_in(cx, |picker, window, cx| {
                    let delegate = &mut picker.delegate;
                    delegate.fetch_started = None;
                    match result {
                        Ok((items, multiple_repos)) => {
                            cx.default_global::<PullRequestListCache>()
                                .0
                                .insert(work_dir, (items.clone(), multiple_repos));
                            delegate.state = LoadState::Loaded;
                            delegate.items = items;
                            delegate.multiple_repos = multiple_repos;
                            delegate.refresh_error = None;
                        }
                        Err(error) => {
                            let message = SharedString::from(error.to_string());
                            if matches!(delegate.state, LoadState::Loaded) {
                                delegate.refresh_error = Some(message);
                            } else {
                                delegate.state = LoadState::Failed(message);
                            }
                        }
                    }
                    picker.refresh(window, cx);
                })
                .log_err();
        });
        let ticker_picker = picker.downgrade();
        let ticker = cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let fetching = ticker_picker
                    .update(cx, |picker, cx| {
                        cx.notify();
                        picker.delegate.fetch_started.is_some()
                    })
                    .unwrap_or(false);
                if !fetching {
                    break;
                }
            }
        });

        Self {
            picker,
            _load_task: load_task,
            _ticker: ticker,
        }
    }
}

fn sort_items(items: &mut [PullRequestListItem]) {
    items.sort_by(|a, b| {
        b.review_requested_from_viewer
            .cmp(&a.review_requested_from_viewer)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });
}

impl ModalView for PullRequestPicker {}
impl EventEmitter<DismissEvent> for PullRequestPicker {}

impl Focusable for PullRequestPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for PullRequestPicker {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("PullRequestPicker")
            .w(rems(40.))
            .child(self.picker.clone())
    }
}

pub(crate) enum LoadState {
    Loading,
    Loaded,
    Failed(SharedString),
}

struct PullRequestMatch {
    index: usize,
    positions: Vec<usize>,
}

pub struct PullRequestPickerDelegate {
    local: LocalRepository,
    workspace: WeakEntity<Workspace>,
    items: Vec<PullRequestListItem>,
    matches: Vec<PullRequestMatch>,
    selected_index: usize,
    pub(crate) state: LoadState,
    multiple_repos: bool,
    /// When the list being fetched from GitHub was requested, while it is in flight.
    fetch_started: Option<Instant>,
    /// Why refreshing a cached list failed; the cached list stays visible.
    refresh_error: Option<SharedString>,
}

fn title_with_number(item: &PullRequestListItem) -> String {
    format!("#{} {}", item.number, item.title)
}

impl PickerDelegate for PullRequestPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "pull request picker"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Search pull requests by number, title, author or branch…".into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(match &self.state {
            LoadState::Loading => "Loading pull requests…".into(),
            LoadState::Failed(error) => error.clone(),
            LoadState::Loaded if self.items.is_empty() => "No open pull requests".into(),
            LoadState::Loaded => "No matching pull requests".into(),
        })
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn render_footer(
        &self,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let (message, color) = if let Some(started) = self.fetch_started {
            let seconds = started.elapsed().as_secs();
            let action = if self.items.is_empty() {
                "Fetching pull requests from GitHub…"
            } else {
                "Refreshing from GitHub…"
            };
            let message = if seconds > 0 {
                format!("{action} {seconds}s")
            } else {
                action.to_string()
            };
            (message, Color::Muted)
        } else if let Some(error) = &self.refresh_error {
            (format!("Couldn't refresh: {error}"), Color::Error)
        } else {
            return None;
        };
        Some(
            h_flex()
                .px_2()
                .py_1()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(Label::new(message).size(LabelSize::Small).color(color))
                .into_any_element(),
        )
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = ix;
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        if query.is_empty() {
            self.matches = (0..self.items.len())
                .map(|index| PullRequestMatch {
                    index,
                    positions: Vec::new(),
                })
                .collect();
            self.selected_index = 0;
            return Task::ready(());
        }
        let candidates = self
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                StringMatchCandidate::new(
                    index,
                    &format!(
                        "{} {} {}",
                        title_with_number(item),
                        author_login(&item.author),
                        item.head_ref_name
                    ),
                )
            })
            .collect::<Vec<_>>();
        let title_lengths = self
            .items
            .iter()
            .map(|item| title_with_number(item).len())
            .collect::<Vec<_>>();
        cx.spawn_in(window, async move |picker, cx| {
            let matches = fuzzy::match_strings(
                &candidates,
                &query,
                true,
                true,
                1000,
                &Default::default(),
                cx.background_executor().clone(),
            )
            .await;
            picker
                .update(cx, |picker, _| {
                    picker.delegate.matches = matches
                        .into_iter()
                        .map(|found| {
                            let title_length =
                                title_lengths.get(found.candidate_id).copied().unwrap_or(0);
                            PullRequestMatch {
                                index: found.candidate_id,
                                positions: found
                                    .positions
                                    .into_iter()
                                    .filter(|position| *position < title_length)
                                    .collect(),
                            }
                        })
                        .collect();
                    picker.delegate.selected_index = 0;
                })
                .log_err();
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(item) = self
            .matches
            .get(self.selected_index)
            .and_then(|found| self.items.get(found.index))
        else {
            return;
        };
        let repo = item.repo.clone();
        let number = item.number;
        let local = self.local.clone();
        self.workspace
            .update(cx, |workspace, cx| {
                open_pull_request(workspace, local, repo, number, window, cx);
            })
            .log_err();
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let found = self.matches.get(ix)?;
        let item = self.items.get(found.index)?;

        let mut details = vec![
            author_login(&item.author).to_string(),
            format!("{} → {}", item.head_ref_name, item.base_ref_name),
            format_relative_time(&item.updated_at),
        ];
        if self.multiple_repos {
            details.push(item.repo.full_name());
        }

        let status = if item.is_draft {
            Some(("Draft", Color::Muted))
        } else if item.review_requested_from_viewer {
            Some(("Review requested", Color::Accent))
        } else {
            match item.review_decision {
                Some(ReviewDecision::Approved) => Some(("Approved", Color::Success)),
                Some(ReviewDecision::ChangesRequested) => Some(("Changes requested", Color::Error)),
                _ => None,
            }
        };

        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(
                    Icon::new(IconName::GitBranch)
                        .color(if item.viewer_is_author {
                            Color::Accent
                        } else {
                            Color::Muted
                        })
                        .size(IconSize::Small),
                )
                .child(
                    v_flex()
                        .w_full()
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_between()
                                .child(
                                    HighlightedLabel::new(
                                        title_with_number(item),
                                        found.positions.clone(),
                                    )
                                    .truncate(),
                                )
                                .when_some(status, |this, (label, color)| {
                                    this.child(
                                        Label::new(label)
                                            .size(LabelSize::Small)
                                            .color(color)
                                            .flex_none(),
                                    )
                                }),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Label::new(details.join(" · "))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .flex_none()
                                        .child(
                                            Label::new(format!("+{}", item.additions))
                                                .size(LabelSize::Small)
                                                .color(Color::Created),
                                        )
                                        .child(
                                            Label::new(format!("-{}", item.deletions))
                                                .size(LabelSize::Small)
                                                .color(Color::Deleted),
                                        ),
                                ),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::GithubRepo;

    fn item(number: u64, updated_at: &str, requested: bool) -> PullRequestListItem {
        PullRequestListItem {
            repo: GithubRepo {
                owner: "octo".into(),
                name: "demo".into(),
                remote: "origin".into(),
            },
            number,
            title: format!("PR {number}"),
            url: String::new(),
            author: None,
            head_ref_name: "feature".into(),
            base_ref_name: "main".into(),
            is_draft: false,
            review_decision: None,
            updated_at: updated_at.into(),
            additions: 0,
            deletions: 0,
            review_requested_from_viewer: requested,
            viewer_is_author: false,
        }
    }

    #[test]
    fn test_review_requests_sort_first_then_recent() {
        let mut items = vec![
            item(1, "2026-12-01T00:00:00Z", false),
            item(2, "2026-12-03T00:00:00Z", false),
            item(3, "2026-11-01T00:00:00Z", true),
        ];
        sort_items(&mut items);
        let numbers = items.iter().map(|item| item.number).collect::<Vec<_>>();
        assert_eq!(numbers, vec![3, 2, 1]);
    }
}
