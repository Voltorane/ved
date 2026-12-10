//! Drives the pull request view in a real (offscreen, Metal-rendered) window and saves
//! screenshots for manual review into `target/pr_review_screenshots` (or
//! `PR_REVIEW_SCREENSHOT_DIR`).
//!
//! - `PR_REVIEW_SCREENSHOTS=1 cargo test -p pr_review --test visual` renders fixture data.
//! - `PR_REVIEW_LIVE=owner/name#N PR_REVIEW_LIVE_DIR=<clone> cargo test -p pr_review --test visual`
//!   reviews a real pull request through the UI with `gh`: it opens the picker, opens the pull
//!   request, adds an inline comment, submits a review, replies, resolves, and deletes its comments.
//!   The submitted review itself stays on the pull request, as GitHub cannot delete reviews.
//! - `PR_REVIEW_OPEN_DIRS=<dir>[:<dir>…] [PR_REVIEW_OPEN_PR=N]` opens real project directories,
//!   lists their pull requests and opens the first (or #N), saving what the app drew on its own.
//! - `PR_REVIEW_REAL_DIRS=<dir>[:<dir>…]` does the listing in a real, on-screen event loop, where
//!   frames are drawn only when the platform asks for them.
//! - `PR_REVIEW_WORKTREE=owner/name#N PR_REVIEW_LIVE_DIR=<clone>` checks a real pull request out
//!   into a new worktree of a throwaway clone and checks that it opens there.

// Setup runs git synchronously before the app starts, so blocking is fine here.
#![allow(clippy::disallowed_methods)]

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    if let Ok(dirs) = std::env::var("PR_REVIEW_REAL_DIRS") {
        macos::run_real(&dirs);
    } else if let Ok(dirs) = std::env::var("PR_REVIEW_OPEN_DIRS") {
        macos::run_open(&dirs);
    } else if let Ok(target) = std::env::var("PR_REVIEW_WORKTREE") {
        macos::run_worktree(&target);
    } else if let Ok(target) = std::env::var("PR_REVIEW_LIVE") {
        macos::run_live(&target);
    } else if std::env::var("PR_REVIEW_SCREENSHOTS").is_ok() {
        macos::run_fixture();
    } else {
        println!("set PR_REVIEW_SCREENSHOTS or PR_REVIEW_LIVE to run the visual tests");
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{
        path::{Path, PathBuf},
        process::Command,
        sync::Arc,
        time::{Duration, Instant},
    };

    use fs::Fs;
    use gpui::{
        AnyWindowHandle, AppContext as _, Bounds, Entity, Focusable as _, VisualTestAppContext,
        WindowBounds, WindowHandle, WindowOptions, point, px, size,
    };
    use pr_review::{PullRequestView, test_support};
    use project::{LocalProjectFlags, Project};
    use serde_json::json;
    use workspace::{AppState, MultiWorkspace, Workspace};

    fn settle(cx: &mut VisualTestAppContext) {
        for _ in 0..6 {
            cx.advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
    }

    /// Offscreen windows only draw when asked to, and input is dispatched through the last
    /// drawn frame, so draw before every interaction.
    fn draw(cx: &mut VisualTestAppContext, window: AnyWindowHandle) {
        settle(cx);
        cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
            .expect("draw");
        cx.run_until_parked();
    }

    fn save_screenshot(cx: &mut VisualTestAppContext, window: AnyWindowHandle, name: &str) {
        cx.update_window(window, |_, window, _| window.refresh())
            .expect("window");
        settle(cx);
        let image = cx.capture_screenshot(window).expect("screenshot");
        let dir = std::env::var("PR_REVIEW_SCREENSHOT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/pr_review_screenshots")
            });
        std::fs::create_dir_all(&dir).expect("screenshot dir");
        let path = dir.join(format!("{name}.png"));
        image.save(&path).expect("save screenshot");
        println!("saved {}", path.display());
    }

    /// Pumps the app until `done` holds. External processes finish on their own threads, so this
    /// also sleeps in real time between polls.
    fn wait_until(
        cx: &mut VisualTestAppContext,
        window: AnyWindowHandle,
        what: &str,
        timeout: Duration,
        mut done: impl FnMut(&mut VisualTestAppContext) -> bool,
    ) {
        let start = Instant::now();
        loop {
            cx.advance_clock(Duration::from_millis(50));
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
                .expect("draw");
            if done(cx) {
                println!("ok: {what} ({:.1}s)", start.elapsed().as_secs_f32());
                return;
            }
            if start.elapsed() > timeout {
                save_screenshot(cx, window, "live_failure");
                panic!("timed out waiting for {what}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Like `wait_until`, but leaves drawing to the app: a window only redraws if something
    /// invalidated it, which is what the user sees.
    fn wait_without_drawing(
        cx: &mut VisualTestAppContext,
        what: &str,
        timeout: Duration,
        mut done: impl FnMut(&mut VisualTestAppContext) -> bool,
    ) {
        let start = Instant::now();
        loop {
            cx.advance_clock(Duration::from_millis(50));
            cx.run_until_parked();
            if done(cx) {
                println!("ok: {what} ({:.1}s)", start.elapsed().as_secs_f32());
                return;
            }
            assert!(start.elapsed() < timeout, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Saves the last frame the app drew, without forcing a redraw.
    fn save_drawn_frame(cx: &mut VisualTestAppContext, window: AnyWindowHandle, name: &str) {
        settle(cx);
        let image = cx.capture_screenshot(window).expect("screenshot");
        let dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/pr_review_screenshots");
        std::fs::create_dir_all(&dir).expect("screenshot dir");
        let path = dir.join(format!("{name}.png"));
        image.save(&path).expect("save screenshot");
        println!("saved {}", path.display());
    }

    /// Opens the picker in a real event loop, where frames are drawn only when the platform asks
    /// for them, and saves what the window last drew once the list has loaded.
    pub fn run_real(dirs: &str) {
        let paths = dirs.split(':').map(PathBuf::from).collect::<Vec<_>>();
        gpui::Application::with_platform(gpui_platform::current_platform(false))
            .with_assets(assets::Assets)
            .run(move |cx| {
                assets::Assets.load_fonts(cx).expect("fonts");
                settings::init(cx);
                let app_state = AppState::test(cx);
                workspace::init(app_state.clone(), cx);
                editor::init(cx);
                git::GitHostingProviderRegistry::set_global(
                    Arc::new(git::GitHostingProviderRegistry::new()),
                    cx,
                );
                git_hosting_providers::init(cx);
                pr_review::init(cx);
                let fs: Arc<dyn Fs> = fs::RealFs::new(None, cx.background_executor().clone());
                let project = Project::local(
                    app_state.client.clone(),
                    app_state.managed_resources.clone(),
                    app_state.user_store.clone(),
                    app_state.languages.clone(),
                    fs,
                    None,
                    LocalProjectFlags {
                        init_worktree_trust: false,
                        ..Default::default()
                    },
                    cx,
                );
                let open_window = cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds {
                            origin: point(px(0.), px(0.)),
                            size: size(px(1100.), px(860.)),
                        })),
                        ..Default::default()
                    },
                    {
                        let project = project.clone();
                        move |window, cx| {
                            let workspace =
                                cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
                            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
                        }
                    },
                );
                cx.activate(true);
                cx.spawn(async move |cx| {
                    let window = open_window.await.expect("window");
                    let executor = cx.background_executor().clone();
                    let pause = |millis| executor.timer(Duration::from_millis(millis));
                    for path in &paths {
                        project
                            .update(cx, |project, cx| {
                                project.find_or_create_worktree(path, true, cx)
                            })
                            .await
                            .expect("worktree");
                    }
                    while !cx.update(|cx| project.read(cx).active_repository(cx).is_some()) {
                        pause(100).await;
                    }
                    let workspace = window
                        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
                        .expect("workspace");
                    window
                        .update(cx, |_, window, cx| {
                            let pane = workspace.read(cx).active_pane().focus_handle(cx);
                            window.focus(&pane, cx);
                            window.dispatch_action(Box::new(pr_review::OpenPullRequest), cx);
                        })
                        .expect("dispatch");
                    let start = Instant::now();
                    while cx
                        .update(|cx| test_support::picker_state(workspace.read(cx), cx))
                        .is_none()
                    {
                        assert!(
                            start.elapsed() < Duration::from_secs(120),
                            "list never loaded"
                        );
                        pause(100).await;
                    }
                    println!(
                        "list loaded after {:.1}s: {:?}",
                        start.elapsed().as_secs_f32(),
                        cx.update(|cx| test_support::picker_state(workspace.read(cx), cx))
                    );
                    for (delay, name) in [(300, "real_01_after_300ms"), (3000, "real_02_after_3s")]
                    {
                        pause(delay).await;
                        let image = window
                            .update(cx, |_, window, _| window.render_to_image())
                            .expect("window")
                            .expect("render");
                        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                            .join("../../target/pr_review_screenshots");
                        std::fs::create_dir_all(&dir).expect("screenshot dir");
                        image.save(dir.join(format!("{name}.png"))).expect("save");
                        println!("saved {name}");
                    }
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
    }

    fn new_app() -> (VisualTestAppContext, Arc<AppState>) {
        new_app_with_fs(false)
    }

    /// With `real_fs`, the app state's file system is the real one, which opening new
    /// workspaces needs.
    fn new_app_with_fs(real_fs: bool) -> (VisualTestAppContext, Arc<AppState>) {
        let mut cx = VisualTestAppContext::with_asset_source(
            gpui_platform::current_platform(false),
            Arc::new(assets::Assets),
        );
        cx.update(|cx| {
            assets::Assets.load_fonts(cx).expect("fonts");
            settings::init(cx);
        });
        let mut app_state = cx.update(|cx| AppState::test(cx));
        if real_fs {
            let fs: Arc<dyn Fs> = fs::RealFs::new(None, cx.executor());
            cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));
            app_state = Arc::new(AppState {
                languages: app_state.languages.clone(),
                client: app_state.client.clone(),
                user_store: app_state.user_store.clone(),
                workspace_store: app_state.workspace_store.clone(),
                fs,
                build_window_options: app_state.build_window_options,
                managed_resources: app_state.managed_resources.clone(),
                session: app_state.session.clone(),
            });
        }
        cx.update(|cx| {
            workspace::init(app_state.clone(), cx);
            editor::init(cx);
            git::GitHostingProviderRegistry::set_global(
                Arc::new(git::GitHostingProviderRegistry::new()),
                cx,
            );
            git_hosting_providers::init(cx);
            pr_review::init(cx);
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-macos.json",
                cx,
            )
            .expect("keymap");
            cx.bind_keys(bindings);
        });
        (cx, app_state)
    }

    fn open_project(
        cx: &mut VisualTestAppContext,
        app_state: &Arc<AppState>,
        fs: Arc<dyn Fs>,
        path: &Path,
    ) -> Entity<Project> {
        open_project_paths(cx, app_state, fs, &[path])
    }

    fn open_project_paths(
        cx: &mut VisualTestAppContext,
        app_state: &Arc<AppState>,
        fs: Arc<dyn Fs>,
        paths: &[&Path],
    ) -> Entity<Project> {
        let project = cx.update(|cx| {
            Project::local(
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                fs,
                None,
                LocalProjectFlags {
                    init_worktree_trust: false,
                    ..Default::default()
                },
                cx,
            )
        });
        cx.background_executor.allow_parking();
        for path in paths {
            let add_worktree = project.update(cx, |project, cx| {
                project.find_or_create_worktree(path, true, cx)
            });
            cx.foreground_executor
                .block_test(add_worktree)
                .expect("worktree");
        }
        settle(cx);
        project
    }

    /// Opens real project directories (colon separated), lists their pull requests and opens
    /// the first one, reporting how long each step takes.
    pub fn run_open(dirs: &str) {
        let paths = dirs.split(':').map(PathBuf::from).collect::<Vec<_>>();
        let (mut cx, app_state) = new_app();
        let fs: Arc<dyn Fs> = fs::RealFs::new(None, cx.executor());
        let project = open_project_paths(
            &mut cx,
            &app_state,
            fs,
            &paths.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
        );
        let (window, workspace) = open_window(&mut cx, &app_state, project.clone());
        let any_window: AnyWindowHandle = window.into();
        let long = Duration::from_secs(180);
        wait_until(&mut cx, any_window, "git repository", long, |cx| {
            cx.read(|cx| project.read(cx).active_repository(cx).is_some())
        });
        let repository_dir = cx.read(|cx| {
            project
                .read(cx)
                .active_repository(cx)
                .map(|repository| repository.read(cx).work_directory_abs_path.clone())
        });
        println!("active repository: {repository_dir:?}");
        window
            .update(&mut cx, |_, window, cx| {
                let pane = workspace.read(cx).active_pane().focus_handle(cx);
                window.focus(&pane, cx);
            })
            .expect("focus pane");
        draw(&mut cx, any_window);
        cx.dispatch_action(any_window, pr_review::OpenPullRequest);
        draw(&mut cx, any_window);
        save_drawn_frame(&mut cx, any_window, "open_00_loading");
        wait_without_drawing(&mut cx, "pull request list", long, |cx| {
            cx.read(|cx| test_support::picker_state(workspace.read(cx), cx).is_some())
        });
        println!(
            "picker: {:?}",
            cx.read(|cx| test_support::picker_state(workspace.read(cx), cx))
        );
        save_drawn_frame(&mut cx, any_window, "open_00_loaded_undrawn");
        save_screenshot(&mut cx, any_window, "open_01_picker");
        draw(&mut cx, any_window);
        if let Ok(number) = std::env::var("PR_REVIEW_OPEN_PR") {
            cx.simulate_input(any_window, &format!("#{number} "));
            settle(&mut cx);
            draw(&mut cx, any_window);
        }
        cx.simulate_keystrokes(any_window, "enter");
        wait_until(&mut cx, any_window, "pull request view", long, |cx| {
            cx.read(|cx| {
                workspace
                    .read(cx)
                    .active_item_as::<PullRequestView>(cx)
                    .is_some_and(|view| test_support::is_idle(view.read(cx)))
            })
        });
        let view = cx
            .read(|cx| workspace.read(cx).active_item_as::<PullRequestView>(cx))
            .expect("view");
        println!(
            "opened #{:?}, diff error: {:?}, files differing from working tree: {:?}",
            cx.read(|cx| view.read(cx).pull_request().map(|pr| pr.number)),
            cx.read(|cx| test_support::diff_error(view.read(cx))),
            cx.read(|cx| test_support::files_differing_from_working_tree(view.read(cx)))
        );
        save_screenshot(&mut cx, any_window, "open_02_conversation");
        draw(&mut cx, any_window);
        cx.dispatch_action(any_window, pr_review::ShowFiles);
        settle(&mut cx);
        save_screenshot(&mut cx, any_window, "open_03_files");
        cx.update_window(any_window, |_, window, _| window.remove_window())
            .ok();
        cx.run_until_parked();
    }

    fn open_window(
        cx: &mut VisualTestAppContext,
        app_state: &Arc<AppState>,
        project: Entity<Project>,
    ) -> (WindowHandle<MultiWorkspace>, Entity<Workspace>) {
        let bounds = Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(1100.), px(860.)),
        };
        let app_state = app_state.clone();
        let task = cx.update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                move |window, cx| {
                    let workspace =
                        cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
                    cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
                },
            )
        });
        cx.run_until_parked();
        let window: WindowHandle<MultiWorkspace> = futures::FutureExt::now_or_never(task)
            .expect("window task")
            .expect("window");
        settle(cx);
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("workspace");
        (window, workspace)
    }

    fn update_view<R>(
        cx: &mut VisualTestAppContext,
        window: WindowHandle<MultiWorkspace>,
        view: &Entity<PullRequestView>,
        update: impl FnOnce(
            &mut PullRequestView,
            &mut gpui::Window,
            &mut gpui::Context<PullRequestView>,
        ) -> R,
    ) -> R {
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |view, cx| update(view, window, cx))
            })
            .expect("window")
    }

    pub fn run_fixture() {
        let (mut cx, app_state) = new_app();
        let fs = app_state.fs.as_fake();
        cx.foreground_executor.block_test(fs.insert_tree(
            "/project",
            json!({ ".git": {}, "src": { "lib.rs": "one\n2\nthree\nfour\nfive\n" } }),
        ));
        let project = open_project(
            &mut cx,
            &app_state,
            app_state.fs.clone(),
            Path::new("/project"),
        );
        cx.background_executor.forbid_parking();
        let repository = cx
            .read(|cx| project.read(cx).active_repository(cx))
            .expect("fake repository");
        let (window, workspace) = open_window(&mut cx, &app_state, project.clone());

        let view = window
            .update(&mut cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    let view = test_support::new_fixture_view(
                        project.clone(),
                        repository,
                        Path::new("/project"),
                        cx.entity(),
                        window,
                        cx,
                    );
                    workspace.add_item_to_active_pane(
                        Box::new(view.clone()),
                        None,
                        true,
                        window,
                        cx,
                    );
                    view
                })
            })
            .expect("view");
        settle(&mut cx);
        save_screenshot(&mut cx, window.into(), "01_conversation");

        update_view(&mut cx, window, &view, test_support::show_files);
        settle(&mut cx);
        save_screenshot(&mut cx, window.into(), "02_files");

        update_view(&mut cx, window, &view, test_support::start_composing);
        settle(&mut cx);
        draw(&mut cx, window.into());
        cx.simulate_input(window.into(), "Consider extracting this into a helper.");
        settle(&mut cx);
        save_screenshot(&mut cx, window.into(), "03_composing");

        draw(&mut cx, window.into());
        cx.dispatch_action(window.into(), pr_review::SubmitReview);
        settle(&mut cx);
        save_screenshot(&mut cx, window.into(), "04_review_panel");

        cx.update_window(window.into(), |_, window, _| window.remove_window())
            .ok();
        cx.run_until_parked();
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// Makes a clone that shares the source repository's objects and has an empty working tree,
    /// so the project stays small while the pull request's commits are available locally.
    fn prepare_clone(source: &Path, remote: &str) -> PathBuf {
        let url = git(source, &["remote", "get-url", remote]);
        let clone = std::env::temp_dir().join("pr-review-e2e");
        if clone.exists() {
            std::fs::remove_dir_all(&clone).expect("remove old clone");
        }
        let output = Command::new("git")
            .args(["clone", "--quiet", "--shared", "--no-checkout"])
            .arg(source)
            .arg(&clone)
            .output()
            .expect("clone");
        assert!(
            output.status.success(),
            "clone failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        git(&clone, &["switch", "--quiet", "--orphan", "pr-review-e2e"]);
        git(&clone, &["remote", "set-url", "origin", &url]);
        clone.canonicalize().expect("canonical clone path")
    }

    /// Opens pull request `number` through the picker and waits for it to load.
    fn open_through_picker(
        cx: &mut VisualTestAppContext,
        window: WindowHandle<MultiWorkspace>,
        workspace: &Entity<Workspace>,
        number: u64,
        screenshot_prefix: &str,
    ) -> Entity<PullRequestView> {
        let any_window: AnyWindowHandle = window.into();
        let long = Duration::from_secs(120);
        window
            .update(cx, |_, window, cx| {
                let pane = workspace.read(cx).active_pane().focus_handle(cx);
                window.focus(&pane, cx);
            })
            .expect("focus pane");
        draw(cx, any_window);
        cx.dispatch_action(any_window, pr_review::OpenPullRequest);
        assert!(
            cx.read(|cx| test_support::picker_is_open(workspace.read(cx), cx)),
            "the pull request picker did not open"
        );
        wait_until(cx, any_window, "pull request list", long, |cx| {
            cx.read(|cx| test_support::picker_state(workspace.read(cx), cx).is_some())
        });
        let picker_state = cx.read(|cx| test_support::picker_state(workspace.read(cx), cx));
        match picker_state {
            Some(Ok(count)) => assert!(count > 0, "the picker lists no open pull requests"),
            other => panic!("picker failed to load: {other:?}"),
        }
        save_screenshot(cx, any_window, &format!("{screenshot_prefix}_01_picker"));

        draw(cx, any_window);
        cx.simulate_input(any_window, &format!("#{number} "));
        settle(cx);
        draw(cx, any_window);
        cx.simulate_keystrokes(any_window, "enter");
        wait_until(cx, any_window, "pull request view", long, |cx| {
            cx.read(|cx| {
                workspace
                    .read(cx)
                    .active_item_as::<PullRequestView>(cx)
                    .is_some_and(|view| test_support::is_idle(view.read(cx)))
            })
        });
        let view = cx
            .read(|cx| workspace.read(cx).active_item_as::<PullRequestView>(cx))
            .expect("view");
        cx.read(|cx| {
            let view = view.read(cx);
            assert_eq!(view.pull_request().map(|pr| pr.number), Some(number));
            assert_eq!(test_support::diff_error(view), None);
        });
        view
    }

    /// Checks pull request `target` out into a new worktree of a throwaway clone of
    /// `PR_REVIEW_LIVE_DIR` and checks that the worktree opens with the pull request, its files
    /// matching the diff.
    pub fn run_worktree(target: &str) {
        let number: u64 = target
            .rsplit_once('#')
            .and_then(|(_, number)| number.parse().ok())
            .expect("PR_REVIEW_WORKTREE must look like owner/name#number");
        let source =
            PathBuf::from(std::env::var("PR_REVIEW_LIVE_DIR").expect("PR_REVIEW_LIVE_DIR"));
        let clone = prepare_clone(&source, "origin");
        // The default `git.worktree_directory` puts worktrees in `../worktrees/<repo>/`.
        let worktrees = clone
            .parent()
            .expect("clone parent")
            .join("worktrees")
            .join(clone.file_name().expect("clone name"));
        if worktrees.exists() {
            std::fs::remove_dir_all(&worktrees).expect("remove old worktrees");
        }
        // A second, non-git folder, like a notes folder opened next to the repository: the
        // worktree's workspace must keep it to stay in the same project group.
        let notes = clone
            .parent()
            .expect("clone parent")
            .join("pr-review-e2e-notes");
        std::fs::create_dir_all(&notes).expect("notes dir");
        std::fs::write(notes.join("notes.md"), "notes\n").expect("notes file");
        println!("using clone {} and {}", clone.display(), notes.display());

        let (mut cx, app_state) = new_app_with_fs(true);
        let project = open_project_paths(
            &mut cx,
            &app_state,
            app_state.fs.clone(),
            &[clone.as_path(), notes.as_path()],
        );
        let (window, workspace) = open_window(&mut cx, &app_state, project.clone());
        let any_window: AnyWindowHandle = window.into();
        let long = Duration::from_secs(300);
        wait_until(&mut cx, any_window, "git repository", long, |cx| {
            cx.read(|cx| project.read(cx).active_repository(cx).is_some())
        });
        open_through_picker(&mut cx, window, &workspace, number, "worktree");

        draw(&mut cx, any_window);
        cx.dispatch_action(any_window, pr_review::CheckoutPullRequestInWorktree);
        wait_until(
            &mut cx,
            any_window,
            "pull request in the worktree",
            long,
            |cx| {
                cx.read(|cx| {
                    let active = window.read(cx).expect("window").workspace().clone();
                    active != workspace
                        && active
                            .read(cx)
                            .active_item_as::<PullRequestView>(cx)
                            .is_some_and(|view| {
                                let view = view.read(cx);
                                test_support::is_idle(view) && view.pull_request().is_some()
                            })
                })
            },
        );
        let (roots, same_group, differing) = cx.read(|cx| {
            let active = window.read(cx).expect("window").workspace().clone();
            let roots = active
                .read(cx)
                .project()
                .read(cx)
                .visible_worktrees(cx)
                .map(|tree| tree.read(cx).abs_path().to_path_buf())
                .collect::<Vec<_>>();
            let same_group =
                active.read(cx).project_group_key(cx) == workspace.read(cx).project_group_key(cx);
            let view = active
                .read(cx)
                .active_item_as::<PullRequestView>(cx)
                .expect("view");
            (
                roots,
                same_group,
                test_support::files_differing_from_working_tree(view.read(cx)),
            )
        });
        println!("worktree workspace roots: {roots:?}");
        assert!(
            roots.contains(&notes),
            "the worktree's workspace should keep the non-git folder"
        );
        assert!(
            same_group,
            "the worktree should join the source's project group"
        );
        let worktree = roots
            .iter()
            .find(|root| root.starts_with(&worktrees))
            .expect("worktree root")
            .clone();
        let branch = git(&worktree, &["branch", "--show-current"]);
        println!(
            "worktree: {}, branch: {branch:?}, files differing from working tree: {differing:?}",
            worktree.display()
        );
        assert!(
            worktree.starts_with(&worktrees),
            "unexpected worktree location"
        );
        assert_eq!(
            differing.0, 0,
            "every file of the diff should match the worktree"
        );
        draw(&mut cx, any_window);
        cx.dispatch_action(any_window, pr_review::ShowFiles);
        settle(&mut cx);
        save_screenshot(&mut cx, any_window, "worktree_02_files");
        cx.update_window(any_window, |_, window, _| window.remove_window())
            .ok();
        cx.run_until_parked();
    }

    pub fn run_live(target: &str) {
        let number: u64 = target
            .rsplit_once('#')
            .and_then(|(_, number)| number.parse().ok())
            .expect("PR_REVIEW_LIVE must look like owner/name#number");
        let source =
            PathBuf::from(std::env::var("PR_REVIEW_LIVE_DIR").expect("PR_REVIEW_LIVE_DIR"));
        let remote = std::env::var("PR_REVIEW_LIVE_REMOTE").unwrap_or_else(|_| "origin".into());
        let clone = prepare_clone(&source, &remote);
        println!("using clone {}", clone.display());

        let (mut cx, app_state) = new_app();
        let fs: Arc<dyn Fs> = fs::RealFs::new(None, cx.executor());
        let project = open_project(&mut cx, &app_state, fs, &clone);
        let (window, workspace) = open_window(&mut cx, &app_state, project.clone());
        let any_window: AnyWindowHandle = window.into();
        let long = Duration::from_secs(120);

        wait_until(&mut cx, any_window, "git repository", long, |cx| {
            cx.read(|cx| project.read(cx).active_repository(cx).is_some())
        });

        let view = open_through_picker(&mut cx, window, &workspace, number, "live");
        save_screenshot(&mut cx, any_window, "live_02_conversation");

        draw(&mut cx, any_window);
        cx.dispatch_action(any_window, pr_review::ShowFiles);
        settle(&mut cx);
        save_screenshot(&mut cx, any_window, "live_03_files");

        let (path, line) = cx
            .read(|cx| test_support::first_added_line(view.read(cx), cx))
            .expect("the pull request adds at least one line");
        println!("commenting on {path}:{line}");
        let selected = update_view(&mut cx, window, &view, |view, window, cx| {
            test_support::select_line(view, &path, pr_review::DiffSide::Right, line, window, cx)
        });
        assert!(selected);
        settle(&mut cx);

        let marker = format!("Zed review e2e {}", std::process::id());
        draw(&mut cx, any_window);
        cx.simulate_keystrokes(any_window, "cmd-alt-m");
        settle(&mut cx);
        draw(&mut cx, any_window);
        cx.simulate_input(any_window, &marker);
        settle(&mut cx);
        save_screenshot(&mut cx, any_window, "live_04_draft");

        draw(&mut cx, any_window);
        cx.simulate_keystrokes(any_window, "cmd-enter");
        let find_thread = |cx: &VisualTestAppContext| {
            cx.read(|cx| {
                view.read(cx).pull_request().and_then(|pull_request| {
                    pull_request
                        .threads
                        .iter()
                        .find(|thread| {
                            thread
                                .comments
                                .first()
                                .is_some_and(|comment| comment.body == marker)
                        })
                        .cloned()
                })
            })
        };
        wait_until(&mut cx, any_window, "pending inline comment", long, |cx| {
            cx.read(|cx| test_support::is_idle(view.read(cx))) && find_thread(cx).is_some()
        });
        let thread = find_thread(&cx).expect("thread");
        assert!(
            thread.is_pending(),
            "the comment should start a pending review"
        );
        assert_eq!(thread.path, path);
        assert_eq!(thread.line, Some(line));
        assert_eq!(thread.diff_side, pr_review::DiffSide::Right);
        save_screenshot(&mut cx, any_window, "live_05_pending");

        draw(&mut cx, any_window);
        cx.dispatch_action(any_window, pr_review::SubmitReview);
        settle(&mut cx);
        draw(&mut cx, any_window);
        cx.simulate_input(any_window, "Reviewed from Zed (automated end-to-end test).");
        settle(&mut cx);
        save_screenshot(&mut cx, any_window, "live_06_review_panel");
        draw(&mut cx, any_window);
        cx.simulate_keystrokes(any_window, "cmd-enter");
        wait_until(&mut cx, any_window, "submitted review", long, |cx| {
            let submitted = cx.read(|cx| {
                let view = view.read(cx);
                test_support::is_idle(view)
                    && view
                        .pull_request()
                        .is_some_and(|pull_request| pull_request.pending_review().is_none())
            });
            submitted && find_thread(cx).is_some_and(|thread| !thread.is_pending())
        });
        save_screenshot(&mut cx, any_window, "live_07_submitted");

        let reply = format!("{marker} reply");
        update_view(&mut cx, window, &view, |view, window, cx| {
            test_support::open_reply(view, &thread.id, window, cx)
        });
        settle(&mut cx);
        draw(&mut cx, any_window);
        cx.simulate_input(any_window, &reply);
        settle(&mut cx);
        draw(&mut cx, any_window);
        cx.simulate_keystrokes(any_window, "cmd-shift-enter");
        wait_until(&mut cx, any_window, "immediate reply", long, |cx| {
            cx.read(|cx| test_support::is_idle(view.read(cx)))
                && find_thread(cx).is_some_and(|thread| {
                    thread
                        .comments
                        .iter()
                        .any(|comment| comment.body == reply && !comment.is_pending)
                })
        });

        update_view(&mut cx, window, &view, |view, window, cx| {
            test_support::set_thread_resolved(view, &thread.id, true, window, cx)
        });
        wait_until(&mut cx, any_window, "resolved thread", long, |cx| {
            cx.read(|cx| test_support::is_idle(view.read(cx)))
                && find_thread(cx).is_some_and(|thread| thread.is_resolved)
        });
        save_screenshot(&mut cx, any_window, "live_08_resolved");

        let comment_ids = find_thread(&cx)
            .expect("thread")
            .comments
            .iter()
            .rev()
            .map(|comment| comment.id.clone())
            .collect::<Vec<_>>();
        for comment_id in comment_ids {
            update_view(&mut cx, window, &view, |view, window, cx| {
                test_support::delete_review_comment(view, &comment_id, window, cx)
            });
            wait_until(&mut cx, any_window, "deleted comment", long, |cx| {
                cx.read(|cx| test_support::is_idle(view.read(cx)))
                    && find_thread(cx).is_none_or(|thread| {
                        thread
                            .comments
                            .iter()
                            .all(|comment| comment.id != comment_id)
                    })
            });
        }
        assert!(find_thread(&cx).is_none(), "cleanup left the thread behind");
        save_screenshot(&mut cx, any_window, "live_09_cleaned_up");

        cx.update_window(any_window, |_, window, _| window.remove_window())
            .ok();
        cx.run_until_parked();
        std::fs::remove_dir_all(&clone).ok();
        println!("live end-to-end review passed");
    }
}
