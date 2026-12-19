use crossterm::event::{KeyCode, KeyModifiers};
use git2::{IndexAddOption, Repository, Signature};
use siori::app::{App, Tab};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static CURRENT_DIR_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

struct TestRepo {
    path: PathBuf,
    previous_dir: PathBuf,
}

impl TestRepo {
    fn new() -> Self {
        let previous_dir = std::env::current_dir().expect("current directory");
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("siori-startup-{suffix}"));
        fs::create_dir(&path).expect("test directory");
        let repo = Repository::init(&path).expect("initialize test repository");
        fs::write(path.join("README.md"), "initial\n").expect("write test file");
        commit(&repo, "initial");
        std::env::set_current_dir(&path).expect("enter test repository");
        Self { path, previous_dir }
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.previous_dir).expect("restore current directory");
        fs::remove_dir_all(&self.path).expect("remove test repository");
    }
}

fn commit(repo: &Repository, message: &str) -> git2::Oid {
    let mut index = repo.index().expect("open index");
    index
        .add_all([Path::new("README.md")], IndexAddOption::DEFAULT, None)
        .expect("add test file");
    let tree_id = index.write_tree().expect("write tree");
    let tree = repo.find_tree(tree_id).expect("find tree");
    let signature = Signature::now("Siori Test", "siori-test@example.invalid").expect("signature");
    let parent = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
    let parents = parent.iter().collect::<Vec<_>>();
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        message,
        &tree,
        &parents,
    )
    .expect("create test commit")
}

fn tag_head(repo: &Repository, name: &str) {
    let head = repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("head commit");
    let signature = Signature::now("Siori Test", "siori-test@example.invalid").expect("signature");
    repo.tag(name, head.as_object(), &signature, "test tag", false)
        .expect("create test tag");
}

fn current_dir_lock() -> std::sync::MutexGuard<'static, ()> {
    CURRENT_DIR_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .expect("current directory lock")
}

#[test]
fn startup_keeps_files_fast_path_free_of_log_history() {
    let _lock = current_dir_lock();
    let _repo = TestRepo::new();

    let app = App::new().expect("create app");

    assert_eq!(app.tab, Tab::Files);
    assert!(app.commits.is_empty());
}

#[test]
fn switching_to_log_loads_history_and_status_refresh_does_not() {
    let _lock = current_dir_lock();
    let repo = TestRepo::new();
    let repository = Repository::open(&repo.path).expect("open test repository");
    for i in 1..=120 {
        fs::write(repo.path.join("README.md"), format!("change {i}\n")).expect("update file");
        commit(&repository, &format!("commit {i}"));
    }

    let mut app = App::new().expect("create app");
    app.refresh_status_only().expect("refresh files status");
    assert!(app.commits.is_empty());

    app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
        .expect("switch to log");
    assert_eq!(app.tab, Tab::Log);
    assert_eq!(app.commits.len(), 100);
    assert!(app.commits[0].is_head);
}

#[test]
fn status_skips_diff_stats_for_untracked_files() {
    let _lock = current_dir_lock();
    let repo = TestRepo::new();
    fs::write(repo.path.join("README.md"), "modified\n").expect("modify tracked file");
    fs::write(repo.path.join("untracked.txt"), "untracked\n").expect("create untracked file");

    let app = App::new().expect("create app");
    let tracked = app.files.iter().find(|file| file.path == "README.md");
    let untracked = app.files.iter().find(|file| file.path == "untracked.txt");
    assert!(tracked.is_some_and(|file| file.diff_stats.is_some()));
    assert!(untracked.is_some_and(|file| file.diff_stats.is_none()));
}

#[test]
fn log_refresh_picks_up_a_commit_created_outside_the_app() {
    let _lock = current_dir_lock();
    let repo = TestRepo::new();
    let repository = Repository::open(&repo.path).expect("open test repository");
    let mut app = App::new().expect("create app");
    app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
        .expect("switch to log");

    fs::write(repo.path.join("README.md"), "external change\n").expect("update file");
    commit(&repository, "external commit");
    app.refresh_status_only().expect("refresh log");

    assert_eq!(
        app.commits.first().map(|commit| commit.message.as_str()),
        Some("external commit")
    );
    assert!(app.commits.first().is_some_and(|commit| commit.is_head));
}

#[test]
fn mismatched_ahead_behind_is_calculated_after_initial_display() {
    let _lock = current_dir_lock();
    let repo = TestRepo::new();
    let repository = Repository::open(&repo.path).expect("open test repository");
    let remote_oid = repository.head().expect("head").target().expect("head oid");
    fs::write(repo.path.join("README.md"), "local change\n").expect("update file");
    commit(&repository, "local commit");
    let branch = repository
        .head()
        .expect("head")
        .shorthand()
        .expect("branch")
        .to_string();
    repository
        .reference(
            &format!("refs/remotes/origin/{branch}"),
            remote_oid,
            true,
            "test remote tracking branch",
        )
        .expect("create remote tracking branch");

    let mut app = App::new().expect("create app");
    assert!(app.ahead_behind.is_none());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if app.check_ahead_behind() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.ahead_behind, Some((1, 0)));
}

#[test]
fn tag_operations_are_blocked_while_remote_tags_are_loading() {
    let _lock = current_dir_lock();
    let repo = TestRepo::new();
    let repository = Repository::open(&repo.path).expect("open test repository");
    tag_head(&repository, "v1.0.0");
    repository
        .remote(
            "origin",
            &repo.path.join("missing-remote").to_string_lossy(),
        )
        .expect("configure local failing remote");
    let mut app = App::new().expect("create app");
    app.handle_key(KeyCode::Tab, KeyModifiers::NONE)
        .expect("switch to log");
    app.handle_key(KeyCode::Char('x'), KeyModifiers::NONE)
        .expect("try delete tag");
    assert_eq!(app.input_mode, siori::app::InputMode::Normal);
    assert_eq!(
        app.message.as_ref().map(|message| message.0.as_str()),
        Some("Checking remote tags...")
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        app.message = None;
        app.check_remote_tag_fetch();
        app.handle_key(KeyCode::Char('x'), KeyModifiers::NONE)
            .expect("retry delete while lookup completes");
        if app
            .message
            .as_ref()
            .is_some_and(|message| message.0.starts_with("Remote tag status unavailable"))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        app.message
            .as_ref()
            .is_some_and(|message| message.0.starts_with("Remote tag status unavailable"))
    );
}
