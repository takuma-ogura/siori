use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use git2::{DiffOptions, Repository, Status, StatusOptions};
use ratatui::widgets::ListState;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::RepoConfig;
use crate::version::{self, VersionFile};

// ============================================================================
// Constants & Helpers
// ============================================================================
pub const HEAD_LABEL: &str = "[HEAD]";

pub fn remote_label(branch: &str) -> String {
    format!("[{branch}]")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedbackScroll {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedbackInput {
    Dismiss,
    Scroll(FeedbackScroll),
    Quit,
    Ignore,
}

pub fn feedback_key_action(code: KeyCode, modifiers: KeyModifiers) -> FeedbackInput {
    match code {
        KeyCode::Enter | KeyCode::Esc => FeedbackInput::Dismiss,
        KeyCode::Char('j') | KeyCode::Down => FeedbackInput::Scroll(FeedbackScroll::Down),
        KeyCode::Char('k') | KeyCode::Up => FeedbackInput::Scroll(FeedbackScroll::Up),
        KeyCode::Char('q') => FeedbackInput::Quit,
        KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => FeedbackInput::Quit,
        _ => FeedbackInput::Ignore,
    }
}

pub fn feedback_mouse_action(kind: MouseEventKind) -> FeedbackInput {
    match kind {
        MouseEventKind::ScrollDown => FeedbackInput::Scroll(FeedbackScroll::Down),
        MouseEventKind::ScrollUp => FeedbackInput::Scroll(FeedbackScroll::Up),
        _ => FeedbackInput::Ignore,
    }
}

pub fn feedback_scroll(current: usize, direction: FeedbackScroll, max: usize) -> usize {
    match direction {
        FeedbackScroll::Up => current.saturating_sub(1),
        FeedbackScroll::Down => current.saturating_add(1).min(max),
    }
}

pub fn format_git_error(prefix: &str, stdout: &str, stderr: &str, status: Option<i32>) -> String {
    let stdout = stdout.trim();
    let stderr = stderr.trim();
    let detail = match (stderr.is_empty(), stdout.is_empty()) {
        (true, true) => {
            return match status {
                Some(code) => format!("{prefix} (git exited with status {code})"),
                None => format!("{prefix} (git exited without output)"),
            };
        }
        (false, true) => stderr.to_string(),
        (true, false) => stdout.to_string(),
        (false, false) if stderr == stdout => stderr.to_string(),
        (false, false) => format!("{stderr}\n{stdout}"),
    };
    format!("{prefix}: {detail}")
}

pub fn format_git_startup_error(prefix: &str, error: impl std::fmt::Display) -> String {
    format!("{prefix}: could not start git: {error}")
}

pub fn processing_feedback(result: GitResult, refresh_error: Option<String>) -> (String, bool) {
    let (message, is_error) = match result {
        Ok(message) => (message, false),
        Err(message) => (message, true),
    };
    match refresh_error {
        Some(error) => (format!("{message}\n\nRefresh failed: {error}"), true),
        None => (message, is_error),
    }
}

pub fn processing_poll(
    result: std::result::Result<GitResult, mpsc::TryRecvError>,
) -> Option<GitResult> {
    match result {
        Ok(result) => Some(result),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => {
            Some(Err(PROCESSING_DISCONNECTED_ERROR.to_string()))
        }
    }
}

// ============================================================================
// Types
// ============================================================================

/// Braille spinner characters for smooth animation
pub const SPINNER_FRAMES: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Processing state for async operations
#[derive(Clone, PartialEq, Debug)]
pub enum Processing {
    None,
    Pushing,
    Pulling,
    Committing,
    PushingTags,
}

pub fn update_tag_push_state(
    commits: &mut [CommitEntry],
    remote_tags_cache: &mut HashSet<String>,
    succeeded: bool,
) {
    if !succeeded {
        return;
    }
    for commit in commits {
        for tag in &mut commit.tags {
            tag.pushed = true;
            remote_tags_cache.insert(tag.name.clone());
        }
    }
}

struct RemoteTagsResult {
    repo_path: PathBuf,
    tags: HashSet<String>,
    success: bool,
}

struct AheadBehindResult {
    repo_path: PathBuf,
    local: git2::Oid,
    remote: git2::Oid,
    ahead_behind: Option<(usize, usize)>,
}

fn fetch_remote_tags(repo_path: PathBuf, cancel_rx: mpsc::Receiver<()>) -> RemoteTagsResult {
    let mut child = match std::process::Command::new("git")
        .current_dir(&repo_path)
        .args(["ls-remote", "--tags", "origin"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            return RemoteTagsResult {
                repo_path,
                tags: HashSet::new(),
                success: false,
            };
        }
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return RemoteTagsResult {
            repo_path,
            tags: HashSet::new(),
            success: false,
        };
    };
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        let success = stdout.read_to_end(&mut output).is_ok();
        (success, output)
    });

    let status = loop {
        match cancel_rx.try_recv() {
            Ok(()) | Err(mpsc::TryRecvError::Disconnected) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(reader);
                return RemoteTagsResult {
                    repo_path,
                    tags: HashSet::new(),
                    success: false,
                };
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }

        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(reader);
                return RemoteTagsResult {
                    repo_path,
                    tags: HashSet::new(),
                    success: false,
                };
            }
        }
    };

    let (read_success, stdout): (bool, Vec<u8>) = reader.join().unwrap_or_default();
    if !status.success() || !read_success {
        return RemoteTagsResult {
            repo_path,
            tags: HashSet::new(),
            success: false,
        };
    }

    let mut tags = HashSet::new();
    let stdout = String::from_utf8_lossy(&stdout);
    for line in stdout.lines() {
        if let Some(tag_ref) = line.split('\t').nth(1) {
            let tag_name = tag_ref
                .strip_prefix("refs/tags/")
                .unwrap_or(tag_ref)
                .trim_end_matches("^{}");
            tags.insert(tag_name.to_string());
        }
    }
    RemoteTagsResult {
        repo_path,
        tags,
        success: true,
    }
}

impl Processing {
    pub fn message(&self) -> &'static str {
        match self {
            Processing::None => "",
            Processing::Pushing => "Pushing...",
            Processing::Pulling => "Pulling...",
            Processing::Committing => "Committing...",
            Processing::PushingTags => "Pushing tags...",
        }
    }

    pub fn is_active(&self) -> bool {
        *self != Processing::None
    }
}

#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub enum Tab {
    #[default]
    Files,
    Log,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum BranchSelectOp {
    Merge,
    Rebase,
}

#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub enum InputMode {
    #[default]
    Normal,
    Insert,
    RemoteUrl,
    RepoSelect,
    TagInput,
    VersionConfirm,
    UncommittedWarning,
    DiscardConfirm,
    DeleteTagConfirm,
    DiffConfirm,
    WorktreeTypeSelect,
    WorktreeNewBranch,
    WorktreeExistingBranch,
    WorktreeRemoveConfirm,
    CherryPickInput,
    BranchSelect,
}

/// Pending version update information
#[derive(Clone)]
pub struct PendingVersionUpdate {
    pub tag_name: String,
    pub new_version: String,
    pub files: Vec<VersionFile>,
    pub commit_id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TagInfo {
    pub name: String,
    pub pushed: bool,
}

#[derive(Clone)]
pub struct FileEntry {
    pub path: String,
    pub status: FileStatus,
    pub staged: bool,
    pub diff_stats: Option<(usize, usize)>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Untracked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingDiscardAction {
    RestoreTracked,
    TrashUntracked,
}

impl PendingDiscardAction {
    pub fn confirm_title(self) -> &'static str {
        match self {
            Self::RestoreTracked => " Discard Changes ",
            Self::TrashUntracked => " Move to Trash ",
        }
    }

    pub fn confirm_heading(self) -> &'static str {
        match self {
            Self::RestoreTracked => "Discard changes to:",
            Self::TrashUntracked => "Move to trash:",
        }
    }

    pub fn confirm_warning(self) -> &'static str {
        match self {
            Self::RestoreTracked => "This cannot be undone!",
            Self::TrashUntracked => "You can restore it from the trash.",
        }
    }

    pub fn hint_label(self) -> &'static str {
        match self {
            Self::RestoreTracked => "discard",
            Self::TrashUntracked => "trash",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingDiscard {
    pub path: String,
    pub action: PendingDiscardAction,
}

impl PendingDiscard {
    pub fn for_file(file: &FileEntry) -> std::result::Result<Self, &'static str> {
        if file.staged {
            return Err("Unstage file first (Space)");
        }
        let action = match file.status {
            FileStatus::Untracked => PendingDiscardAction::TrashUntracked,
            FileStatus::Added | FileStatus::Modified | FileStatus::Deleted => {
                PendingDiscardAction::RestoreTracked
            }
        };
        Ok(Self {
            path: file.path.clone(),
            action,
        })
    }
}

#[derive(Clone, Debug)]
pub enum PendingDiscardTarget {
    Single(PendingDiscard),
    All(Vec<PendingDiscard>),
}

#[derive(Clone)]
pub struct CommitEntry {
    pub id: String,
    pub full_id: git2::Oid,
    pub message: String,
    pub time: String,
    pub is_head: bool,
    pub remote_branches: Vec<String>,
    pub tags: Vec<TagInfo>,
}

/// Result from background git operations
pub type GitResult = std::result::Result<String, String>;
pub const PROCESSING_DISCONNECTED_ERROR: &str =
    "Git operation failed: background operation disconnected";

/// Run a git command in the specified repository directory
fn run_git(
    repo_path: &std::path::Path,
    args: &[&str],
    success_msg: &str,
    error_prefix: &str,
) -> GitResult {
    match std::process::Command::new("git")
        .current_dir(repo_path)
        .args(args)
        .output()
    {
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            let stdout = String::from_utf8_lossy(&o.stdout);

            if o.status.success() {
                // Check if git actually did something
                let output_text = format!("{}{}", stdout, stderr);
                if output_text.contains("nothing to commit")
                    || output_text.contains("no changes added")
                {
                    return Err(format_git_error(
                        error_prefix,
                        &stdout,
                        &stderr,
                        o.status.code(),
                    ));
                }
                Ok(success_msg.to_string())
            } else {
                Err(format_git_error(
                    error_prefix,
                    &stdout,
                    &stderr,
                    o.status.code(),
                ))
            }
        }
        Err(e) => Err(format_git_startup_error(error_prefix, &e)),
    }
}

pub struct App {
    pub tab: Tab,
    pub running: bool,
    pub input_mode: InputMode,
    pub commit_message: String,
    pub cursor_pos: usize, // Cursor position in commit_message (byte index)
    pub is_amending: bool, // true when editing existing commit message
    pub remote_url: String,
    pub tag_input: String,
    pub editing_tag: Option<String>,
    pub files: Vec<FileEntry>,
    pub visual_list: Vec<usize>,
    pub commits: Vec<CommitEntry>,
    pub files_state: ListState,
    pub commits_state: ListState,
    pub branch_name: String,
    pub ahead_behind: Option<(usize, usize)>,
    pub message: Option<(String, bool)>,
    pub message_scroll: usize,
    pub repo: Repository,
    pub repo_path: PathBuf,
    pub available_repos: Vec<PathBuf>,
    pub repo_select_state: ListState,
    // Processing state
    pub processing: Processing,
    pub spinner_frame: usize,
    processing_rx: Option<mpsc::Receiver<GitResult>>,
    #[allow(dead_code)]
    processing_handle: Option<JoinHandle<()>>,
    // Status fingerprint for change detection
    status_fingerprint: Option<u64>,
    // Repository-specific config
    pub repo_config: RepoConfig,
    // Pending version update (for confirmation dialog)
    pub pending_version_update: Option<PendingVersionUpdate>,
    // Pending discard action (for confirmation dialog)
    pub pending_discard: Option<PendingDiscardTarget>,
    // Pending delete tag (name, was_pushed)
    pub pending_delete_tag: Option<(String, bool)>,
    // Pending diff command (for copy confirmation)
    pub pending_diff_command: Option<String>,
    // Remote tags cache (to avoid frequent ls-remote calls)
    remote_tags_cache: HashSet<String>,
    remote_tags_last_fetch: Option<Instant>,
    remote_tags_rx: Option<mpsc::Receiver<RemoteTagsResult>>,
    remote_tags_handle: Option<JoinHandle<()>>,
    remote_tags_cancel: Option<mpsc::Sender<()>>,
    remote_tags_fetch_failed: bool,
    ahead_behind_pair: Option<(git2::Oid, git2::Oid)>,
    ahead_behind_rx: Option<mpsc::Receiver<AheadBehindResult>>,
    ahead_behind_handle: Option<JoinHandle<()>>,
    // Worktree state
    pub available_worktrees: Vec<WorktreeInfo>,
    pub worktree_type_new: bool,
    pub worktree_branch_input: String,
    pub worktree_base_branch: String,
    pub worktree_path_input: String,
    pub worktree_field_index: usize,
    pub worktree_branches: Vec<String>,
    pub worktree_branch_state: ListState,
    pub pending_remove_worktree: Option<WorktreeInfo>,
    pub worktree_target_repo: PathBuf, // worktree操作のターゲットリポジトリ
    // Cherry-pick / Merge / Rebase state
    pub cherry_pick_input: String,
    pub branch_select_op: BranchSelectOp,
    pub branch_list: Vec<String>,
    pub branch_select_state: ListState,
}

impl App {
    pub fn new() -> Result<Self> {
        // Prioritize .git in current directory to handle nested repositories correctly
        // This ensures that when working in a subdirectory with its own .git,
        // we use that repository instead of a parent repository
        let current_dir = std::env::current_dir().unwrap_or_default();
        let git_dir = current_dir.join(".git");

        let repo = if git_dir.exists() {
            // Use current directory's .git if it exists (handles nested repos)
            Repository::open(&current_dir).context("Failed to open git repository")?
        } else {
            // Fall back to discovering parent repositories
            Repository::discover(".").context("Not a git repository")?
        };
        let repo_path = repo.workdir().unwrap_or(repo.path()).to_path_buf();
        let base_dir = std::env::current_dir().unwrap_or_default();
        let available_repos = detect_repos(&base_dir);
        let repo_config = RepoConfig::load(&repo_path);

        let mut app = Self {
            tab: Tab::default(),
            running: true,
            input_mode: InputMode::default(),
            commit_message: String::new(),
            cursor_pos: 0,
            is_amending: false,
            remote_url: String::new(),
            tag_input: String::new(),
            editing_tag: None,
            files: Vec::new(),
            visual_list: Vec::new(),
            commits: Vec::new(),
            files_state: ListState::default(),
            commits_state: ListState::default(),
            branch_name: String::new(),
            ahead_behind: None,
            message: None,
            message_scroll: 0,
            repo,
            worktree_target_repo: repo_path.clone(),
            repo_path,
            available_repos,
            repo_select_state: ListState::default(),
            processing: Processing::None,
            spinner_frame: 0,
            processing_rx: None,
            processing_handle: None,
            status_fingerprint: None,
            repo_config,
            pending_version_update: None,
            pending_discard: None,
            pending_delete_tag: None,
            pending_diff_command: None,
            remote_tags_cache: HashSet::new(),
            remote_tags_last_fetch: None,
            remote_tags_rx: None,
            remote_tags_handle: None,
            remote_tags_cancel: None,
            remote_tags_fetch_failed: false,
            ahead_behind_pair: None,
            ahead_behind_rx: None,
            ahead_behind_handle: None,
            available_worktrees: Vec::new(),
            worktree_type_new: true,
            worktree_branch_input: String::new(),
            worktree_base_branch: String::new(),
            worktree_path_input: String::new(),
            worktree_field_index: 0,
            worktree_branches: Vec::new(),
            worktree_branch_state: ListState::default(),
            pending_remove_worktree: None,
            cherry_pick_input: String::new(),
            branch_select_op: BranchSelectOp::Merge,
            branch_list: Vec::new(),
            branch_select_state: ListState::default(),
        };
        app.refresh_status_and_branch(true)?;
        Ok(app)
    }

    pub fn refresh(&mut self) -> Result<()> {
        self.refresh_status_and_branch(true)?;
        if self.tab == Tab::Log {
            self.refresh_log()?;
        }
        Ok(())
    }

    /// Lightweight refresh for auto-refresh (no network calls, no diff stats or log walk)
    pub fn refresh_status_only(&mut self) -> Result<()> {
        self.refresh_status_and_branch(false)?;
        if self.tab == Tab::Log {
            self.refresh_log_local()?;
        }
        Ok(())
    }

    // ========================================================================
    // Processing state management
    // ========================================================================

    /// Advance spinner animation frame
    pub fn tick_spinner(&mut self) {
        self.spinner_frame = (self.spinner_frame + 1) % SPINNER_FRAMES.len();
    }

    /// Get current spinner character
    pub fn spinner_char(&self) -> char {
        SPINNER_FRAMES[self.spinner_frame]
    }

    /// Check if background operation completed and handle result
    pub fn check_processing(&mut self) -> Result<()> {
        let result = match self.processing_rx.as_ref() {
            Some(rx) => match processing_poll(rx.try_recv()) {
                Some(result) => result,
                None => return Ok(()),
            },
            None => return Ok(()),
        };
        let pushed_tags = self.processing == Processing::PushingTags;
        self.message_scroll = 0;
        if pushed_tags && result.is_ok() {
            update_tag_push_state(&mut self.commits, &mut self.remote_tags_cache, true);
            self.remote_tags_last_fetch = Some(Instant::now());
        }
        self.processing = Processing::None;
        self.processing_rx = None;
        self.processing_handle = None;

        let refresh_error = self.refresh_local().err().map(|error| error.to_string());
        let (message, is_error) = processing_feedback(result, refresh_error);
        self.message = Some((message, is_error));
        Ok(())
    }

    /// Start a background git operation
    fn start_processing<F>(&mut self, state: Processing, operation: F)
    where
        F: FnOnce() -> GitResult + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let result = operation();
            let _ = tx.send(result);
        });
        self.processing = state;
        self.processing_rx = Some(rx);
        self.processing_handle = Some(handle);
    }

    fn refresh_status(&mut self) -> Result<()> {
        self.refresh_status_internal(true)
    }

    fn refresh_status_and_branch(&mut self, compute_diff_stats: bool) -> Result<()> {
        self.refresh_status_internal(compute_diff_stats)?;
        self.refresh_branch_info()
    }

    fn refresh_local(&mut self) -> Result<()> {
        self.refresh_status_and_branch(true)?;
        if self.tab == Tab::Log {
            self.refresh_log_local()?;
        }
        Ok(())
    }

    fn refresh_status_internal(&mut self, compute_diff_stats: bool) -> Result<()> {
        let mut opts = StatusOptions::new();
        opts.include_untracked(true)
            .recurse_untracked_dirs(true)
            .include_ignored(false);

        let statuses = self.repo.statuses(Some(&mut opts))?;

        // Quick check: compute a fingerprint of current status and compare to previous
        if !compute_diff_stats {
            let new_fingerprint = Self::compute_status_fingerprint(&statuses);
            if Some(&new_fingerprint) == self.status_fingerprint.as_ref() {
                return Ok(()); // No changes, skip rebuild
            }
            self.status_fingerprint = Some(new_fingerprint);
        }

        self.files.clear();
        self.visual_list.clear();

        let mut staged_indices = Vec::new();
        let mut unstaged_indices = Vec::new();

        // Single pass: collect all files
        for entry in statuses.iter() {
            let path = entry.path().unwrap_or("").to_string();
            let status = entry.status();

            // Staged files
            if status.intersects(Status::INDEX_NEW | Status::INDEX_MODIFIED | Status::INDEX_DELETED)
            {
                let file_status = if status.contains(Status::INDEX_NEW) {
                    FileStatus::Added
                } else if status.contains(Status::INDEX_DELETED) {
                    FileStatus::Deleted
                } else {
                    FileStatus::Modified
                };
                let diff_stats = if compute_diff_stats {
                    self.get_diff_stats(&path, true)
                } else {
                    None
                };
                staged_indices.push(self.files.len());
                self.files.push(FileEntry {
                    path: path.clone(),
                    status: file_status,
                    staged: true,
                    diff_stats,
                });
            }

            // Unstaged/untracked files
            if status.intersects(Status::WT_NEW | Status::WT_MODIFIED | Status::WT_DELETED) {
                let file_status = if status.contains(Status::WT_NEW) {
                    FileStatus::Untracked
                } else if status.contains(Status::WT_DELETED) {
                    FileStatus::Deleted
                } else {
                    FileStatus::Modified
                };
                let diff_stats = if compute_diff_stats && !status.contains(Status::WT_NEW) {
                    self.get_diff_stats(&path, false)
                } else {
                    None
                };
                unstaged_indices.push(self.files.len());
                self.files.push(FileEntry {
                    path,
                    status: file_status,
                    staged: false,
                    diff_stats,
                });
            }
        }

        // Build visual_list: staged first, then unstaged
        self.visual_list.extend(staged_indices);
        self.visual_list.extend(unstaged_indices);

        // Adjust selection
        if self.files_state.selected().is_none() && !self.visual_list.is_empty() {
            self.files_state.select(Some(0));
        } else if let Some(idx) = self.files_state.selected()
            && idx >= self.visual_list.len()
        {
            self.files_state
                .select(self.visual_list.len().checked_sub(1));
        }

        Ok(())
    }

    /// Compute a fingerprint of the git status for change detection.
    /// This captures path + status bits for each file.
    fn compute_status_fingerprint(statuses: &git2::Statuses) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        for entry in statuses.iter() {
            if let Some(path) = entry.path() {
                path.hash(&mut hasher);
            }
            entry.status().bits().hash(&mut hasher);
        }
        hasher.finish()
    }

    fn get_diff_stats(&self, path: &str, staged: bool) -> Option<(usize, usize)> {
        let mut opts = DiffOptions::new();
        opts.pathspec(path);
        let diff = if staged {
            let head = self.repo.head().ok()?.peel_to_tree().ok()?;
            self.repo
                .diff_tree_to_index(Some(&head), None, Some(&mut opts))
                .ok()?
        } else {
            self.repo
                .diff_index_to_workdir(None, Some(&mut opts))
                .ok()?
        };
        let stats = diff.stats().ok()?;
        Some((stats.insertions(), stats.deletions()))
    }

    fn refresh_branch_info(&mut self) -> Result<()> {
        let Ok(head) = self.repo.head() else {
            self.branch_name = "(no commits)".to_string();
            self.ahead_behind = None;
            self.ahead_behind_pair = None;
            return Ok(());
        };
        self.branch_name = head.shorthand().unwrap_or("HEAD").to_string();
        let Ok(local) = head.peel_to_commit().map(|commit| commit.id()) else {
            self.ahead_behind = None;
            self.ahead_behind_pair = None;
            return Ok(());
        };
        let Ok(remote) = self
            .repo
            .find_branch(
                &format!("origin/{}", self.branch_name),
                git2::BranchType::Remote,
            )
            .and_then(|branch| branch.get().peel_to_commit().map(|commit| commit.id()))
        else {
            self.ahead_behind = None;
            self.ahead_behind_pair = None;
            return Ok(());
        };
        let pair = (local, remote);
        if self.ahead_behind_pair == Some(pair) {
            return Ok(());
        }

        self.ahead_behind = None;
        self.ahead_behind_pair = Some(pair);
        if local == remote {
            self.ahead_behind = Some((0, 0));
            self.ahead_behind_rx = None;
            self.ahead_behind_handle = None;
            return Ok(());
        }

        let repo_path = self.repo_path.clone();
        let (tx, rx) = mpsc::channel();
        self.ahead_behind_rx = Some(rx);
        self.ahead_behind_handle = Some(thread::spawn(move || {
            let ahead_behind = Repository::open(&repo_path)
                .ok()
                .and_then(|repo| repo.graph_ahead_behind(local, remote).ok());
            let _ = tx.send(AheadBehindResult {
                repo_path,
                local,
                remote,
                ahead_behind,
            });
        }));
        Ok(())
    }

    fn refresh_log(&mut self) -> Result<()> {
        self.refresh_log_internal()?;
        self.start_remote_tag_fetch();
        Ok(())
    }

    fn refresh_log_local(&mut self) -> Result<()> {
        self.refresh_log_internal()
    }

    fn refresh_log_internal(&mut self) -> Result<()> {
        self.commits.clear();
        let Ok(mut revwalk) = self.repo.revwalk() else {
            return Ok(());
        };
        if revwalk.push_head().is_err() {
            return Ok(());
        }
        let head_id = self.repo.head().ok().and_then(|h| h.target());

        // Collect remote branch refs
        let mut remote_refs: HashMap<git2::Oid, Vec<String>> = HashMap::new();
        // Collect local tags
        let mut local_tags: HashMap<git2::Oid, Vec<String>> = HashMap::new();
        if let Ok(refs) = self.repo.references() {
            for reference in refs.flatten() {
                let Some(name) = reference.name() else {
                    continue;
                };
                if name.starts_with("refs/remotes/") {
                    if let Ok(commit) = reference.peel_to_commit() {
                        let short_name = name.strip_prefix("refs/remotes/").unwrap_or(name);
                        remote_refs
                            .entry(commit.id())
                            .or_default()
                            .push(short_name.to_string());
                    }
                } else if name.starts_with("refs/tags/") {
                    let tag_name = name.strip_prefix("refs/tags/").unwrap_or(name);
                    if let Ok(obj) = reference.peel(git2::ObjectType::Commit) {
                        local_tags
                            .entry(obj.id())
                            .or_default()
                            .push(tag_name.to_string());
                    }
                }
            }
        }

        for (i, oid) in revwalk.enumerate() {
            if i >= 100 {
                break;
            }
            let Ok(oid) = oid else { continue };
            let Ok(commit) = self.repo.find_commit(oid) else {
                continue;
            };
            let tags: Vec<TagInfo> = local_tags
                .get(&oid)
                .map(|names| {
                    names
                        .iter()
                        .map(|name| TagInfo {
                            name: name.clone(),
                            pushed: self.remote_tags_cache.contains(name),
                        })
                        .collect()
                })
                .unwrap_or_default();

            self.commits.push(CommitEntry {
                id: format!("{:.7}", oid),
                full_id: oid,
                message: commit.summary().unwrap_or("").to_string(),
                time: format_relative_time(commit.time().seconds()),
                is_head: Some(oid) == head_id,
                remote_branches: remote_refs.get(&oid).cloned().unwrap_or_default(),
                tags,
            });
        }

        if self.commits_state.selected().is_none() && !self.commits.is_empty() {
            self.commits_state.select(Some(0));
        }
        Ok(())
    }

    fn start_remote_tag_fetch(&mut self) {
        if !self.commits.iter().any(|commit| !commit.tags.is_empty()) {
            self.remote_tags_fetch_failed = false;
            return;
        }
        if self.repo.find_remote("origin").is_err() {
            self.remote_tags_fetch_failed = false;
            return;
        }
        if self.remote_tags_rx.is_some()
            || self
                .remote_tags_last_fetch
                .is_some_and(|time| time.elapsed() <= Duration::from_secs(30))
        {
            return;
        }

        let repo_path = self.repo_path.clone();
        let (tx, rx) = mpsc::channel();
        let (cancel_tx, cancel_rx) = mpsc::channel();
        self.remote_tags_rx = Some(rx);
        self.remote_tags_cancel = Some(cancel_tx);
        self.remote_tags_fetch_failed = false;
        self.remote_tags_handle = Some(thread::spawn(move || {
            let result = fetch_remote_tags(repo_path, cancel_rx);
            let _ = tx.send(RemoteTagsResult {
                repo_path: result.repo_path,
                tags: result.tags,
                success: result.success,
            });
        }));
    }

    pub fn check_remote_tag_fetch(&mut self) -> bool {
        let result = self
            .remote_tags_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok());
        let Some(result) = result else {
            return false;
        };

        self.remote_tags_rx = None;
        self.remote_tags_cancel = None;
        if let Some(handle) = self.remote_tags_handle.take() {
            let _ = handle.join();
        }
        if result.repo_path != self.repo_path {
            return false;
        }

        if !result.success {
            self.remote_tags_fetch_failed = true;
            return false;
        }

        self.remote_tags_cache = result.tags;
        self.remote_tags_last_fetch = Some(Instant::now());
        self.remote_tags_fetch_failed = false;
        for commit in &mut self.commits {
            for tag in &mut commit.tags {
                tag.pushed = self.remote_tags_cache.contains(&tag.name);
            }
        }
        true
    }

    pub fn check_ahead_behind(&mut self) -> bool {
        let result = self
            .ahead_behind_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok());
        let Some(result) = result else {
            return false;
        };

        self.ahead_behind_rx = None;
        if let Some(handle) = self.ahead_behind_handle.take() {
            let _ = handle.join();
        }
        if result.repo_path != self.repo_path
            || self.ahead_behind_pair != Some((result.local, result.remote))
        {
            return false;
        }
        self.ahead_behind = result.ahead_behind;
        true
    }

    fn stage_selected(&mut self) -> Result<()> {
        let Some(visual_idx) = self.files_state.selected() else {
            self.message = Some(("No file selected".to_string(), true));
            return Ok(());
        };
        let Some(&file_index) = self.visual_list.get(visual_idx) else {
            self.message = Some(("Invalid selection".to_string(), true));
            return Ok(());
        };
        let Some(file) = self.files.get(file_index) else {
            self.message = Some(("File not found".to_string(), true));
            return Ok(());
        };

        let file_path = file.path.clone();
        let file_status = file.status;
        let is_staged = file.staged;

        // Check if path is a directory (ends with '/' or is actually a directory)
        let is_directory = file_path.ends_with('/') || {
            let workdir = self.repo.workdir().unwrap_or(self.repo.path());
            workdir.join(&file_path).is_dir()
        };

        // 操作前のセクション情報を記録
        let old_staged_count = self.files.iter().filter(|f| f.staged).count();
        let was_in_staged = visual_idx < old_staged_count;
        let pos_in_section = if was_in_staged {
            visual_idx
        } else {
            visual_idx - old_staged_count
        };

        if is_staged {
            // Unstaging
            if is_directory {
                // Use git command for directories
                let output = std::process::Command::new("git")
                    .args(["reset", "HEAD", "--", &file_path])
                    .output();
                match output {
                    Ok(out) if out.status.success() => {
                        self.message = Some((format!("Unstaged: {}", file_path), false));
                    }
                    Ok(out) => {
                        let err = String::from_utf8_lossy(&out.stderr);
                        self.message = Some((format!("Unstage failed: {}", err.trim()), true));
                    }
                    Err(e) => {
                        self.message = Some((format!("Unstage failed: {}", e), true));
                    }
                }
            } else if file_status == FileStatus::Added {
                let mut index = self.repo.index()?;
                index.remove_path(std::path::Path::new(&file_path))?;
                index.write()?;
                self.message = Some((format!("Unstaged (new): {}", file_path), false));
            } else if let Ok(head_commit) = self.repo.head().and_then(|h| h.peel_to_commit()) {
                match self
                    .repo
                    .reset_default(Some(head_commit.as_object()), [&file_path])
                {
                    Ok(_) => self.message = Some((format!("Unstaged: {}", file_path), false)),
                    Err(e) => self.message = Some((format!("Unstage failed: {}", e), true)),
                }
            } else {
                self.message = Some(("Cannot unstage: no HEAD".to_string(), true));
            }
        } else {
            // Staging
            if is_directory {
                // Use git command for directories (handles recursive add properly)
                let output = std::process::Command::new("git")
                    .args(["add", "--", &file_path])
                    .output();
                match output {
                    Ok(out) if out.status.success() => {
                        self.message = Some((format!("Staged: {}", file_path), false));
                    }
                    Ok(out) => {
                        let err = String::from_utf8_lossy(&out.stderr);
                        self.message = Some((format!("Stage failed: {}", err.trim()), true));
                    }
                    Err(e) => {
                        self.message = Some((format!("Stage failed: {}", e), true));
                    }
                }
            } else {
                let mut index = self.repo.index()?;
                if file_status == FileStatus::Deleted {
                    index.remove_path(std::path::Path::new(&file_path))?;
                } else {
                    index.add_path(std::path::Path::new(&file_path))?;
                }
                index.write()?;
                self.message = Some((format!("Staged: {}", file_path), false));
            }
        }

        self.refresh_status()?;

        // 同じセクション内にカーソルを維持
        let new_staged_count = self.files.iter().filter(|f| f.staged).count();
        let new_changes_count = self.visual_list.len() - new_staged_count;

        let new_idx = if was_in_staged {
            if new_staged_count > 0 {
                pos_in_section.min(new_staged_count - 1)
            } else if new_changes_count > 0 {
                new_staged_count // Changesの先頭へ
            } else {
                0
            }
        } else if new_changes_count > 0 {
            new_staged_count + pos_in_section.min(new_changes_count - 1)
        } else if new_staged_count > 0 {
            new_staged_count - 1 // Stagedの末尾へ
        } else {
            0
        };

        if !self.visual_list.is_empty() {
            self.files_state.select(Some(new_idx));
        }
        Ok(())
    }

    fn stage_all(&mut self) -> Result<()> {
        let has_unstaged = self.files.iter().any(|f| !f.staged);
        let output = if has_unstaged {
            std::process::Command::new("git")
                .current_dir(&self.repo_path)
                .args(["add", "-A"])
                .output()
        } else {
            std::process::Command::new("git")
                .current_dir(&self.repo_path)
                .args(["reset", "HEAD"])
                .output()
        };
        match output {
            Ok(out) if out.status.success() => {
                let action = if has_unstaged {
                    "Staged all"
                } else {
                    "Unstaged all"
                };
                self.message = Some((action.to_string(), false));
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                self.message = Some((format!("Failed: {}", err.trim()), true));
            }
            Err(e) => {
                self.message = Some((format!("Failed: {}", e), true));
            }
        }
        self.refresh_status()?;
        self.files_state.select(Some(0));
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        let message = self.commit_message.trim().to_string();
        if message.is_empty() {
            self.message = Some(("Empty commit message".to_string(), true));
            return Ok(());
        }

        let is_amending = self.is_amending;
        let repo_path = self.repo_path.clone();
        self.commit_message.clear();
        self.cursor_pos = 0;
        self.is_amending = false;
        self.input_mode = InputMode::Normal;

        if is_amending {
            self.start_processing(Processing::Committing, move || {
                run_git(
                    &repo_path,
                    &["commit", "--amend", "-m", &message],
                    "Amended successfully",
                    "Amend failed",
                )
            });
        } else {
            self.start_processing(Processing::Committing, move || {
                run_git(
                    &repo_path,
                    &["commit", "-m", &message],
                    "Committed successfully",
                    "Commit failed",
                )
            });
        }
        Ok(())
    }

    fn start_amend(&mut self) -> Result<()> {
        // Only allow amending HEAD commit
        let Some(idx) = self.commits_state.selected() else {
            return Ok(());
        };
        let Some(commit) = self.commits.get(idx) else {
            return Ok(());
        };
        if !commit.is_head {
            self.message = Some(("Can only amend HEAD commit".to_string(), true));
            return Ok(());
        }

        self.commit_message = commit.message.clone();
        self.cursor_pos = self.commit_message.len();
        self.is_amending = true;
        self.input_mode = InputMode::Insert;
        self.tab = Tab::Files; // Switch to Files tab to show input
        Ok(())
    }

    fn push(&mut self) -> Result<()> {
        // Only a missing origin opens the URL prompt. Other configuration errors
        // belong to the push result and must remain visible to the user.
        match self.repo.find_remote("origin") {
            Ok(_) => {}
            Err(error) if error.code() == git2::ErrorCode::NotFound => {
                self.input_mode = InputMode::RemoteUrl;
                self.remote_url.clear();
                self.message = Some((
                    "No remote configured. Enter repository URL:".to_string(),
                    false,
                ));
                return Ok(());
            }
            Err(error) => {
                self.message = Some((format!("Push failed: {error}"), true));
                return Ok(());
            }
        }

        // Check if upstream is configured
        let has_upstream = std::process::Command::new("git")
            .current_dir(&self.repo_path)
            .args(["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
            .output()
            .map(|o| o.status.success());
        let has_upstream = match has_upstream {
            Ok(has_upstream) => has_upstream,
            Err(error) => {
                self.message = Some((format_git_startup_error("Push failed", &error), true));
                return Ok(());
            }
        };

        let repo_path = self.repo_path.clone();
        if has_upstream {
            self.start_processing(Processing::Pushing, move || {
                run_git(&repo_path, &["push"], "Pushed successfully", "Push failed")
            });
        } else {
            let branch = self.branch_name.clone();
            self.start_processing(Processing::Pushing, move || {
                run_git(
                    &repo_path,
                    &["push", "-u", "origin", &branch],
                    "Pushed successfully",
                    "Push failed",
                )
            });
        }
        Ok(())
    }

    fn add_remote_and_push(&mut self) -> Result<()> {
        let url = self.remote_url.trim().to_string();
        if url.is_empty() {
            self.message = Some(("URL is empty".to_string(), true));
            return Ok(());
        }

        let add_output = std::process::Command::new("git")
            .current_dir(&self.repo_path)
            .args(["remote", "add", "origin", &url])
            .output();

        let add_output = match add_output {
            Ok(output) => output,
            Err(error) => {
                self.message = Some((
                    format_git_startup_error("Failed to add remote", &error),
                    true,
                ));
                return Ok(());
            }
        };

        if !add_output.status.success() {
            self.message = Some((
                format_git_error(
                    "Failed to add remote",
                    &String::from_utf8_lossy(&add_output.stdout),
                    &String::from_utf8_lossy(&add_output.stderr),
                    add_output.status.code(),
                ),
                true,
            ));
            return Ok(());
        }

        let repo_path = self.repo_path.clone();
        let branch = self.branch_name.clone();
        self.remote_url.clear();
        self.input_mode = InputMode::Normal;
        self.start_processing(Processing::Pushing, move || {
            run_git(
                &repo_path,
                &["push", "-u", "origin", &branch],
                "Remote added & pushed!",
                "Remote added, push failed",
            )
        });
        Ok(())
    }

    fn pull(&mut self) -> Result<()> {
        let repo_path = self.repo_path.clone();
        self.start_processing(Processing::Pulling, move || {
            run_git(
                &repo_path,
                &["pull", "--no-rebase"],
                "Pulled successfully",
                "Pull failed",
            )
        });
        Ok(())
    }

    // ========================================================================
    // Repository switcher
    // ========================================================================
    fn switch_repo(&mut self, path: PathBuf) -> Result<()> {
        self.repo = Repository::open(&path).context("Failed to open repository")?;
        self.repo_path = path.clone();
        self.repo_config = RepoConfig::load(&path);
        self.input_mode = InputMode::Normal;
        // Clear remote tags cache for new repo
        self.remote_tags_cache.clear();
        self.remote_tags_last_fetch = None;
        self.remote_tags_fetch_failed = false;
        self.cancel_remote_tag_fetch();
        self.ahead_behind = None;
        self.ahead_behind_pair = None;
        self.ahead_behind_rx = None;
        self.ahead_behind_handle = None;
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("repo");
        self.message = Some((format!("Switched to: {}", name), false));
        self.refresh()?;
        Ok(())
    }

    fn cancel_remote_tag_fetch(&mut self) {
        if let Some(cancel) = self.remote_tags_cancel.take() {
            let _ = cancel.send(());
        }
        self.remote_tags_rx = None;
        if let Some(handle) = self.remote_tags_handle.take() {
            let _ = handle.join();
        }
    }

    fn refresh_repo_and_worktree_list(&mut self) {
        let base_dir = std::env::current_dir().unwrap_or_default();
        let mut repos = detect_repos(&base_dir);

        // 全リポのworktreeを収集（worktreeが2つ以上あるリポのみ）
        let mut all_worktrees = Vec::new();
        let mut worktree_paths: HashSet<PathBuf> = HashSet::new();
        let mut processed_repos: HashSet<PathBuf> = HashSet::new();
        for repo in &repos {
            let wts = detect_worktrees(repo);
            if wts.len() >= 2 {
                // メインworktreeのパスで重複チェック
                let main_path = wts[0].repo_path.clone();
                let main_canonical =
                    std::fs::canonicalize(&main_path).unwrap_or_else(|_| main_path.clone());
                if !processed_repos.insert(main_canonical) {
                    continue; // 同じリポのworktreeは既に処理済み
                }
                for wt in &wts {
                    if !wt.is_main {
                        worktree_paths.insert(
                            std::fs::canonicalize(&wt.path).unwrap_or_else(|_| wt.path.clone()),
                        );
                    }
                }
                all_worktrees.extend(wts);
            }
        }

        // worktreeパス（メイン以外）をreposから除外
        repos.retain(|r| {
            let canonical = std::fs::canonicalize(r).unwrap_or_else(|_| r.clone());
            !worktree_paths.contains(&canonical)
        });

        self.available_repos = repos;
        self.available_worktrees = all_worktrees;
    }

    fn open_repo_select(&mut self) {
        self.refresh_repo_and_worktree_list();
        let current_idx = self.selector_current_index();
        self.repo_select_state.select(Some(current_idx));
        self.input_mode = InputMode::RepoSelect;
    }

    /// Total items in the selector (worktrees if >=2 + repos)
    fn selector_items_count(&self) -> usize {
        let wt = if self.available_worktrees.len() >= 2 {
            self.available_worktrees.len()
        } else {
            0
        };
        wt + self.available_repos.len()
    }

    /// Get the path for a selector index (worktrees first, then repos)
    fn selector_path_at(&self, idx: usize) -> Option<PathBuf> {
        let wt_count = if self.available_worktrees.len() >= 2 {
            self.available_worktrees.len()
        } else {
            0
        };
        if idx < wt_count {
            Some(self.available_worktrees[idx].path.clone())
        } else {
            self.available_repos.get(idx - wt_count).cloned()
        }
    }

    /// Check if selector index points to a worktree
    fn selector_is_worktree(&self, idx: usize) -> bool {
        let wt_count = if self.available_worktrees.len() >= 2 {
            self.available_worktrees.len()
        } else {
            0
        };
        idx < wt_count
    }

    /// Get worktree info at selector index (if it's a worktree)
    fn selector_worktree_at(&self, idx: usize) -> Option<&WorktreeInfo> {
        if self.selector_is_worktree(idx) {
            self.available_worktrees.get(idx)
        } else {
            None
        }
    }

    /// Find the selector index for the current repo_path
    fn selector_current_index(&self) -> usize {
        let wt_count = if self.available_worktrees.len() >= 2 {
            self.available_worktrees.len()
        } else {
            0
        };
        // Check worktrees first
        if wt_count > 0 {
            if let Some(idx) = self.available_worktrees.iter().position(|w| w.is_current) {
                return idx;
            }
        }
        // Then repos
        self.available_repos
            .iter()
            .position(|p| p == &self.repo_path)
            .map(|i| i + wt_count)
            .unwrap_or(0)
    }

    fn repo_select_next(&mut self) {
        let len = self.selector_items_count();
        if len > 0 {
            let i = self.repo_select_state.selected().unwrap_or(0);
            self.repo_select_state.select(Some((i + 1) % len));
        }
    }

    fn repo_select_prev(&mut self) {
        let len = self.selector_items_count();
        if len > 0 {
            let i = self.repo_select_state.selected().unwrap_or(0);
            self.repo_select_state
                .select(Some(if i == 0 { len - 1 } else { i - 1 }));
        }
    }

    // ========================================================================
    // Tag operations
    // ========================================================================
    fn block_tag_operation_while_fetching(&mut self) -> bool {
        if self.remote_tags_rx.is_some() {
            self.message = Some(("Checking remote tags...".to_string(), true));
            true
        } else if self.remote_tags_fetch_failed && self.repo.find_remote("origin").is_ok() {
            self.message = Some((
                "Remote tag status unavailable. Press Esc, then R to retry before changing tags."
                    .to_string(),
                true,
            ));
            true
        } else {
            false
        }
    }

    fn open_tag_input(&mut self) {
        if self.block_tag_operation_while_fetching() {
            return;
        }
        let Some(idx) = self.commits_state.selected() else {
            return;
        };
        let Some(commit) = self.commits.get(idx) else {
            return;
        };
        // If commit has a tag, pre-fill for editing
        if let Some(tag) = commit.tags.first() {
            self.tag_input = tag.name.clone();
            self.editing_tag = Some(tag.name.clone());
        } else {
            self.tag_input.clear();
            self.editing_tag = None;
        }
        self.input_mode = InputMode::TagInput;
    }

    fn create_or_update_tag(&mut self) -> Result<()> {
        if self.block_tag_operation_while_fetching() {
            self.input_mode = InputMode::Normal;
            return Ok(());
        }
        let version_input = self
            .tag_input
            .trim()
            .strip_prefix('v')
            .unwrap_or(self.tag_input.trim())
            .to_string();
        if version_input.is_empty() {
            self.input_mode = InputMode::Normal;
            self.message = Some(("Version is empty".to_string(), true));
            return Ok(());
        }

        // Validate version format
        if !version::is_valid_version(&version_input) {
            self.input_mode = InputMode::Normal;
            self.message = Some(("Invalid version format (e.g., 0.1.6)".to_string(), true));
            return Ok(());
        }

        // Generate tag name from version using tag_format
        let tag_format = &self.repo_config.version.tag_format;
        let tag_name = version::generate_tag_name(&version_input, tag_format);

        // Detect version files
        let files = version::detect_version_files(&self.repo_path, &self.repo_config);

        // Check if any file needs update
        let needs_update = files.iter().any(|f| f.current_version != version_input);

        if needs_update && !files.is_empty() {
            // Store pending update and show confirmation
            self.pending_version_update = Some(PendingVersionUpdate {
                tag_name,
                new_version: version_input,
                files,
                commit_id: "HEAD".to_string(),
            });

            if self.repo_config.version.confirm {
                self.input_mode = InputMode::VersionConfirm;
                return Ok(());
            } else {
                // Auto-confirm: check for uncommitted changes
                return self.check_uncommitted_and_update_version();
            }
        }

        // No version update needed, create tag directly
        self.finish_tag_creation(&tag_name, "HEAD")
    }

    fn check_uncommitted_and_update_version(&mut self) -> Result<()> {
        // Check for uncommitted changes
        let has_uncommitted = !self.files.is_empty();
        if has_uncommitted {
            self.input_mode = InputMode::UncommittedWarning;
            return Ok(());
        }
        self.do_version_update_and_tag()
    }

    fn do_version_update_and_tag(&mut self) -> Result<()> {
        let Some(pending) = self.pending_version_update.take() else {
            self.input_mode = InputMode::Normal;
            return Ok(());
        };

        // Update version files
        for file in &pending.files {
            let file_path = self.repo_path.join(&file.path);
            if let Ok(content) = std::fs::read_to_string(&file_path) {
                let updated =
                    version::update_version_content(&content, &file.pattern, &pending.new_version);
                if let Err(e) = std::fs::write(&file_path, updated) {
                    self.message = Some((format!("Failed to update {}: {e}", file.path), true));
                    self.input_mode = InputMode::Normal;
                    return Ok(());
                }
            }
        }

        // Stage and commit version changes
        let file_paths: Vec<&str> = pending.files.iter().map(|f| f.path.as_str()).collect();
        let _ = std::process::Command::new("git")
            .current_dir(&self.repo_path)
            .args(["add"])
            .args(&file_paths)
            .output();

        let commit_msg = self
            .repo_config
            .version
            .commit_message
            .replace("{version}", &pending.new_version);
        let commit_result = std::process::Command::new("git")
            .current_dir(&self.repo_path)
            .args(["commit", "-m", &commit_msg])
            .output();

        if let Ok(output) = commit_result {
            if !output.status.success() {
                let err = String::from_utf8_lossy(&output.stderr);
                self.message = Some((format!("Version commit failed: {err}"), true));
                self.input_mode = InputMode::Normal;
                return Ok(());
            }
        }

        // Refresh to get new commit
        self.refresh()?;

        // Create tag on the new version commit (HEAD)
        self.finish_tag_creation(&pending.tag_name, "HEAD")
    }

    fn finish_tag_creation(&mut self, tag_name: &str, commit_ref: &str) -> Result<()> {
        let was_pushed = self
            .commits
            .first()
            .and_then(|c| c.tags.first())
            .is_some_and(|t| t.pushed);
        let old_tag = self.editing_tag.clone();

        // Delete old tag if editing
        if let Some(ref old) = old_tag {
            if old != tag_name {
                self.delete_tag_by_name(old, was_pushed);
            }
        }

        // Create new tag using git command
        let output = std::process::Command::new("git")
            .current_dir(&self.repo_path)
            .args(["tag", "-f", tag_name, commit_ref])
            .output();

        if let Err(e) = output {
            self.message = Some((format!("Failed to create tag: {e}"), true));
            self.input_mode = InputMode::Normal;
            return Ok(());
        }

        // If old tag was pushed, push new tag too
        if was_pushed {
            let push_output = std::process::Command::new("git")
                .current_dir(&self.repo_path)
                .args(["push", "origin", tag_name])
                .output();
            if let Ok(out) = push_output {
                if !out.status.success() {
                    let err = String::from_utf8_lossy(&out.stderr);
                    self.message = Some((format!("Tag created, push failed: {err}"), true));
                    self.input_mode = InputMode::Normal;
                    self.refresh_log()?;
                    return Ok(());
                }
            }
            self.message = Some((format!("Tag updated: {} (pushed)", tag_name), false));
        } else {
            self.message = Some((format!("Created tag: {}", tag_name), false));
        }

        self.tag_input.clear();
        self.editing_tag = None;
        self.input_mode = InputMode::Normal;
        self.refresh_log()?;
        Ok(())
    }

    // === Discard Changes ===

    fn open_discard_confirm(&mut self) {
        let pending = match self.pending_discard_for_selected_file() {
            Ok(pending) => pending,
            Err(message) => {
                self.message = Some((message, true));
                return;
            }
        };
        self.pending_discard = Some(PendingDiscardTarget::Single(pending));
        self.input_mode = InputMode::DiscardConfirm;
    }

    fn discard_changes(&mut self) -> Result<()> {
        let Some(PendingDiscardTarget::Single(pending)) = self.pending_discard.take() else {
            return Ok(());
        };
        match execute_pending_discard_with(
            &self.repo_path,
            &pending,
            run_restore_command,
            move_to_trash,
        ) {
            Ok(message) => self.message = Some((message, false)),
            Err(message) => self.message = Some((message, true)),
        }
        self.input_mode = InputMode::Normal;
        self.refresh()?;
        Ok(())
    }

    fn open_discard_all_confirm(&mut self) {
        let targets: Vec<PendingDiscard> = self
            .files
            .iter()
            .filter_map(|f| PendingDiscard::for_file(f).ok())
            .collect();
        if targets.is_empty() {
            self.message = Some(("No unstaged changes to discard".to_string(), true));
            return;
        }
        self.pending_discard = Some(PendingDiscardTarget::All(targets));
        self.input_mode = InputMode::DiscardConfirm;
    }

    fn discard_all_changes(&mut self) -> Result<()> {
        let Some(PendingDiscardTarget::All(targets)) = self.pending_discard.take() else {
            return Ok(());
        };

        // Batch restore tracked files in a single git command
        let restore_paths: Vec<&str> = targets
            .iter()
            .filter(|p| p.action == PendingDiscardAction::RestoreTracked)
            .map(|p| p.path.as_str())
            .collect();

        let mut success = 0usize;
        let mut failure = 0usize;

        if !restore_paths.is_empty() {
            let mut args = vec!["restore", "--"];
            args.extend(&restore_paths);
            let output = std::process::Command::new("git")
                .current_dir(&self.repo_path)
                .args(&args)
                .output();
            match output {
                Ok(out) if out.status.success() => success += restore_paths.len(),
                _ => failure += restore_paths.len(),
            }
        }

        // Trash untracked files individually
        for pending in targets
            .iter()
            .filter(|p| p.action == PendingDiscardAction::TrashUntracked)
        {
            match move_to_trash(&self.repo_path, &pending.path) {
                Ok(()) => success += 1,
                Err(_) => failure += 1,
            }
        }

        let msg = if failure == 0 {
            format!("Discarded all {} files", success)
        } else {
            format!("Discarded {} files ({} failed)", success, failure)
        };
        self.message = Some((msg, failure > 0));
        self.input_mode = InputMode::Normal;
        self.refresh()?;
        Ok(())
    }

    // === Delete Tag ===

    fn open_delete_tag_confirm(&mut self) {
        if self.block_tag_operation_while_fetching() {
            return;
        }
        let Some(idx) = self.commits_state.selected() else {
            return;
        };
        let Some(commit) = self.commits.get(idx) else {
            return;
        };
        let Some(tag) = commit.tags.first() else {
            self.message = Some(("No tag on this commit".to_string(), true));
            return;
        };
        self.pending_delete_tag = Some((tag.name.clone(), tag.pushed));
        self.input_mode = InputMode::DeleteTagConfirm;
    }

    fn delete_tag_by_name(&self, tag_name: &str, include_remote: bool) {
        let _ = std::process::Command::new("git")
            .current_dir(&self.repo_path)
            .args(["tag", "-d", tag_name])
            .output();

        if include_remote {
            let _ = std::process::Command::new("git")
                .current_dir(&self.repo_path)
                .args(["push", "origin", &format!(":refs/tags/{tag_name}")])
                .output();
        }
    }

    fn delete_tag(&mut self, include_remote: bool) -> Result<()> {
        if self.block_tag_operation_while_fetching() {
            self.input_mode = InputMode::Normal;
            return Ok(());
        }
        let Some((tag_name, _)) = self.pending_delete_tag.take() else {
            return Ok(());
        };

        self.delete_tag_by_name(&tag_name, include_remote);

        // Invalidate cache if remote was modified
        if include_remote {
            self.remote_tags_last_fetch = None;
        }

        let msg = if include_remote {
            format!("Deleted: {tag_name} (local + remote)")
        } else {
            format!("Deleted: {tag_name} (local)")
        };
        self.message = Some((msg, false));
        self.input_mode = InputMode::Normal;
        self.refresh_log()?;
        Ok(())
    }

    fn push_tags(&mut self) -> Result<()> {
        if self.block_tag_operation_while_fetching() {
            return Ok(());
        }
        let repo_path = self.repo_path.clone();
        self.start_processing(Processing::PushingTags, move || {
            run_git(
                &repo_path,
                &["push", "--tags"],
                "Tags pushed successfully",
                "Push tags failed",
            )
        });
        Ok(())
    }

    pub fn unpushed_tag_count(&self) -> usize {
        self.commits
            .iter()
            .flat_map(|c| &c.tags)
            .filter(|t| !t.pushed)
            .count()
    }

    // ========================================================================
    // Worktree operations
    // ========================================================================

    fn open_worktree_type_select(&mut self) {
        // 選択中アイテムからターゲットリポを決定
        if let Some(idx) = self.repo_select_state.selected() {
            if let Some(wt) = self.selector_worktree_at(idx) {
                self.worktree_target_repo = wt.repo_path.clone();
            } else if let Some(path) = self.selector_path_at(idx) {
                self.worktree_target_repo = path;
            }
        }
        self.worktree_type_new = true;
        self.input_mode = InputMode::WorktreeTypeSelect;
    }

    fn open_worktree_new_branch(&mut self) {
        self.worktree_branch_input.clear();
        // ターゲットリポのブランチ名をbase初期値に
        self.worktree_base_branch = if self.worktree_target_repo == self.repo_path {
            self.branch_name.clone()
        } else {
            Repository::open(&self.worktree_target_repo)
                .ok()
                .and_then(|r| {
                    r.head()
                        .ok()
                        .and_then(|h| h.shorthand().map(|s| s.to_string()))
                })
                .unwrap_or_else(|| "main".to_string())
        };
        self.worktree_path_input.clear();
        self.worktree_field_index = 0;
        self.input_mode = InputMode::WorktreeNewBranch;
    }

    fn open_worktree_existing_branch(&mut self) {
        // ターゲットリポの実際のworktreeを取得してチェックアウト済みブランチを除外
        let target_wts = detect_worktrees(&self.worktree_target_repo);
        let wt_branches: HashSet<String> = target_wts.iter().map(|w| w.branch.clone()).collect();

        self.worktree_branches = Vec::new();
        // ターゲットリポからブランチ一覧取得
        let collect_branches = |repo: &Repository| -> Vec<String> {
            let mut result = Vec::new();
            if let Ok(branches) = repo.branches(Some(git2::BranchType::Local)) {
                for branch in branches.flatten() {
                    if let Some(name) = branch.0.name().ok().flatten() {
                        if !wt_branches.contains(name) {
                            result.push(name.to_string());
                        }
                    }
                }
            }
            result
        };
        if self.worktree_target_repo == self.repo_path {
            self.worktree_branches = collect_branches(&self.repo);
        } else if let Ok(repo) = Repository::open(&self.worktree_target_repo) {
            self.worktree_branches = collect_branches(&repo);
        }

        if self.worktree_branches.is_empty() {
            self.message = Some(("No available branches".to_string(), true));
            self.input_mode = InputMode::RepoSelect;
            return;
        }

        self.worktree_branch_state.select(Some(0));
        self.worktree_field_index = 0;
        self.update_worktree_path_from_selection();
        self.input_mode = InputMode::WorktreeExistingBranch;
    }

    fn update_worktree_path_from_selection(&mut self) {
        if let Some(idx) = self.worktree_branch_state.selected() {
            if let Some(branch) = self.worktree_branches.get(idx) {
                self.worktree_path_input = generate_worktree_path(
                    &self.worktree_target_repo,
                    branch,
                    &self.available_worktrees,
                );
            }
        }
    }

    fn open_worktree_remove_confirm(&mut self) {
        let Some(idx) = self.repo_select_state.selected() else {
            return;
        };
        let Some(wt) = self.selector_worktree_at(idx) else {
            self.message = Some(("Not a worktree".to_string(), true));
            return;
        };
        if wt.is_current {
            self.message = Some(("Cannot remove current worktree".to_string(), true));
            return;
        }
        if wt.is_main {
            self.message = Some(("Cannot remove main worktree".to_string(), true));
            return;
        }
        self.pending_remove_worktree = Some(wt.clone());
        self.input_mode = InputMode::WorktreeRemoveConfirm;
    }

    fn create_worktree_new_branch(&mut self) -> Result<()> {
        let branch = self.worktree_branch_input.trim().to_string();
        let base = self.worktree_base_branch.trim().to_string();
        if branch.is_empty() {
            self.message = Some(("Branch name is empty".to_string(), true));
            return Ok(());
        }
        // Auto-generate path if empty
        if self.worktree_path_input.is_empty() {
            self.worktree_path_input = generate_worktree_path(
                &self.worktree_target_repo,
                &branch,
                &self.available_worktrees,
            );
        }
        let path_str = self.worktree_path_input.trim().to_string();
        let abs_path = self.worktree_target_repo.join(&path_str);

        let result = std::process::Command::new("git")
            .current_dir(&self.worktree_target_repo)
            .args([
                "worktree",
                "add",
                abs_path.to_str().unwrap_or(""),
                "-b",
                &branch,
                &base,
            ])
            .output();

        match result {
            Ok(o) if o.status.success() => {
                self.message = Some((format!("Created worktree: {}", branch), false));
                self.switch_repo(abs_path)?;
            }
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                self.message = Some((format!("Failed: {}", err.trim()), true));
                self.input_mode = InputMode::RepoSelect;
            }
            Err(e) => {
                self.message = Some((format!("Failed: {}", e), true));
                self.input_mode = InputMode::RepoSelect;
            }
        }
        Ok(())
    }

    fn create_worktree_existing_branch(&mut self) -> Result<()> {
        let Some(idx) = self.worktree_branch_state.selected() else {
            return Ok(());
        };
        let Some(branch) = self.worktree_branches.get(idx).cloned() else {
            return Ok(());
        };
        if self.worktree_path_input.is_empty() {
            self.worktree_path_input = generate_worktree_path(
                &self.worktree_target_repo,
                &branch,
                &self.available_worktrees,
            );
        }
        let path_str = self.worktree_path_input.trim().to_string();
        let abs_path = self.worktree_target_repo.join(&path_str);

        let result = std::process::Command::new("git")
            .current_dir(&self.worktree_target_repo)
            .args(["worktree", "add", abs_path.to_str().unwrap_or(""), &branch])
            .output();

        match result {
            Ok(o) if o.status.success() => {
                self.message = Some((format!("Created worktree: {}", branch), false));
                self.switch_repo(abs_path)?;
            }
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                self.message = Some((format!("Failed: {}", err.trim()), true));
                self.input_mode = InputMode::RepoSelect;
            }
            Err(e) => {
                self.message = Some((format!("Failed: {}", e), true));
                self.input_mode = InputMode::RepoSelect;
            }
        }
        Ok(())
    }

    fn remove_worktree(&mut self) -> Result<()> {
        let Some(wt) = self.pending_remove_worktree.take() else {
            return Ok(());
        };

        let result = std::process::Command::new("git")
            .current_dir(&wt.repo_path)
            .args(["worktree", "remove", wt.path.to_str().unwrap_or("")])
            .output();

        match result {
            Ok(o) if o.status.success() => {
                self.message = Some((format!("Removed worktree: {}", wt.branch), false));
                self.refresh_repo_and_worktree_list();
                let current_idx = self.selector_current_index();
                self.repo_select_state.select(Some(current_idx));
                self.input_mode = InputMode::RepoSelect;
            }
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                self.message = Some((format!("Remove failed: {}", err.trim()), true));
                self.input_mode = InputMode::RepoSelect;
            }
            Err(e) => {
                self.message = Some((format!("Remove failed: {}", e), true));
                self.input_mode = InputMode::RepoSelect;
            }
        }
        Ok(())
    }

    // === Diff Command (clipboard copy) ===

    fn prepare_diff_command(&mut self) {
        let repo_path = self.repo_path.display();
        let cmd = match self.tab {
            Tab::Files => {
                let Some(idx) = self.files_state.selected() else {
                    return;
                };
                let Some(&file_idx) = self.visual_list.get(idx) else {
                    return;
                };
                let Some(file) = self.files.get(file_idx) else {
                    return;
                };
                let staged_flag = if file.staged { " --staged" } else { "" };
                format!(
                    "siori diff -C \"{}\" --file \"{}\"{}",
                    repo_path, file.path, staged_flag
                )
            }
            Tab::Log => {
                let Some(idx) = self.commits_state.selected() else {
                    return;
                };
                let Some(commit) = self.commits.get(idx) else {
                    return;
                };
                format!("siori diff -C \"{}\" {}", repo_path, commit.id)
            }
        };
        self.pending_diff_command = Some(cmd);
    }

    fn copy_diff_command(&mut self) -> Result<()> {
        if let Some(cmd) = self.pending_diff_command.take() {
            if let Err(e) = copy_to_clipboard(&cmd) {
                self.message = Some((format!("Copy failed: {}", e), true));
            } else {
                self.message = Some((format!("Copied: {}", cmd), false));
            }
        }
        self.input_mode = InputMode::Normal;
        Ok(())
    }

    fn open_diff_confirm(&mut self) -> Result<()> {
        self.prepare_diff_command();
        if self.pending_diff_command.is_none() {
            return Ok(());
        }
        self.input_mode = InputMode::DiffConfirm;
        Ok(())
    }

    // === Cherry-pick / Merge / Rebase ===

    fn copy_commit_hash(&mut self) -> Result<()> {
        let Some(idx) = self.commits_state.selected() else {
            return Ok(());
        };
        let Some(commit) = self.commits.get(idx) else {
            return Ok(());
        };
        let id = commit.id.clone();
        if let Err(e) = copy_to_clipboard(&id) {
            self.message = Some((format!("Copy failed: {}", e), true));
        } else {
            self.message = Some((format!("Copied: {}", id), false));
        }
        Ok(())
    }

    fn open_cherry_pick_input(&mut self) {
        self.cherry_pick_input.clear();
        self.input_mode = InputMode::CherryPickInput;
    }

    fn execute_cherry_pick(&mut self) -> Result<()> {
        let hash = self.cherry_pick_input.trim().to_string();
        if hash.is_empty() {
            self.message = Some(("Commit hash is empty".to_string(), true));
            self.input_mode = InputMode::Normal;
            return Ok(());
        }
        let result = run_git(
            &self.repo_path,
            &["cherry-pick", &hash],
            &format!("Cherry-picked: {}", hash),
            "Cherry-pick failed",
        );
        match result {
            Ok(msg) => {
                self.message = Some((msg, false));
                self.refresh()?;
            }
            Err(msg) => self.message = Some((msg, true)),
        }
        self.input_mode = InputMode::Normal;
        Ok(())
    }

    fn open_branch_select(&mut self, op: BranchSelectOp) {
        self.branch_select_op = op;
        self.branch_list.clear();
        if let Ok(branches) = self.repo.branches(Some(git2::BranchType::Local)) {
            for branch in branches.flatten() {
                if let Some(name) = branch.0.name().ok().flatten() {
                    if name != self.branch_name {
                        self.branch_list.push(name.to_string());
                    }
                }
            }
        }
        if self.branch_list.is_empty() {
            self.message = Some(("No other branches available".to_string(), true));
            return;
        }
        self.branch_select_state.select(Some(0));
        self.input_mode = InputMode::BranchSelect;
    }

    fn execute_branch_op(&mut self) -> Result<()> {
        let Some(idx) = self.branch_select_state.selected() else {
            return Ok(());
        };
        let Some(branch) = self.branch_list.get(idx).cloned() else {
            return Ok(());
        };
        let current = self.branch_name.clone();
        let result = match self.branch_select_op {
            BranchSelectOp::Merge => run_git(
                &self.repo_path,
                &["merge", &branch],
                &format!("Merged: {} into {}", branch, current),
                "Merge failed",
            ),
            BranchSelectOp::Rebase => run_git(
                &self.repo_path,
                &["rebase", &branch],
                &format!("Rebased {} onto {}", current, branch),
                "Rebase failed",
            ),
        };
        match result {
            Ok(msg) => {
                self.message = Some((msg, false));
                self.refresh()?;
            }
            Err(msg) => self.message = Some((msg, true)),
        }
        self.input_mode = InputMode::Normal;
        Ok(())
    }

    // ========================================================================
    // Label helpers
    // ========================================================================
    pub fn status_label(&self) -> String {
        match self.ahead_behind {
            None => String::new(),
            Some((0, 0)) => "synced".to_string(),
            Some((ahead, 0)) => format!("↑{}", ahead),
            Some((0, behind)) => format!("↓{}", behind),
            Some((ahead, behind)) => format!("↑{}  ↓{}", ahead, behind),
        }
    }

    pub fn selected_file(&self) -> Option<&FileEntry> {
        let idx = self.files_state.selected()?;
        let &file_idx = self.visual_list.get(idx)?;
        self.files.get(file_idx)
    }

    fn pending_discard_for_selected_file(&self) -> std::result::Result<PendingDiscard, String> {
        let file = self
            .selected_file()
            .ok_or_else(|| "No file selected".to_string())?;
        PendingDiscard::for_file(file).map_err(ToString::to_string)
    }

    pub fn files_x_action_label(&self) -> &'static str {
        self.pending_discard_for_selected_file()
            .ok()
            .map(|pending| pending.action.hint_label())
            .unwrap_or("discard")
    }

    pub fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> Result<()> {
        let code = match code {
            KeyCode::Char(c) => KeyCode::Char(normalize_fullwidth(c)),
            other => other,
        };

        if self.message.as_ref().is_some_and(|(_, is_error)| *is_error) {
            match feedback_key_action(code, modifiers) {
                FeedbackInput::Dismiss => {
                    self.message = None;
                    self.message_scroll = 0;
                }
                FeedbackInput::Scroll(FeedbackScroll::Down) => {
                    self.message_scroll =
                        feedback_scroll(self.message_scroll, FeedbackScroll::Down, usize::MAX);
                }
                FeedbackInput::Scroll(FeedbackScroll::Up) => {
                    self.message_scroll =
                        feedback_scroll(self.message_scroll, FeedbackScroll::Up, usize::MAX);
                }
                FeedbackInput::Quit => self.running = false,
                FeedbackInput::Ignore => {}
            }
            return Ok(());
        }

        self.message = None;
        self.message_scroll = 0;

        match self.input_mode {
            InputMode::Insert => match code {
                KeyCode::Esc => self.input_mode = InputMode::Normal,
                KeyCode::Enter => self.commit()?,
                KeyCode::Backspace => {
                    if self.cursor_pos > 0 {
                        let prev = self.cursor_prev_char();
                        self.commit_message.remove(prev);
                        self.cursor_pos = prev;
                    }
                }
                KeyCode::Delete => {
                    if self.cursor_pos < self.commit_message.len() {
                        self.commit_message.remove(self.cursor_pos);
                    }
                }
                KeyCode::Left => self.cursor_pos = self.cursor_prev_char(),
                KeyCode::Right => self.cursor_pos = self.cursor_next_char(),
                KeyCode::Home => self.cursor_pos = 0,
                KeyCode::End => self.cursor_pos = self.commit_message.len(),
                KeyCode::Char(c) => {
                    self.commit_message.insert(self.cursor_pos, c);
                    self.cursor_pos += c.len_utf8();
                }
                _ => {}
            },
            InputMode::RemoteUrl => match code {
                KeyCode::Esc => {
                    self.input_mode = InputMode::Normal;
                    self.remote_url.clear();
                    self.message = Some(("Cancelled".to_string(), false));
                }
                KeyCode::Enter => self.add_remote_and_push()?,
                KeyCode::Backspace => {
                    self.remote_url.pop();
                }
                KeyCode::Char(c) => self.remote_url.push(c),
                _ => {}
            },
            InputMode::RepoSelect => match code {
                KeyCode::Esc => self.input_mode = InputMode::Normal,
                KeyCode::Enter => {
                    if let Some(idx) = self.repo_select_state.selected()
                        && let Some(path) = self.selector_path_at(idx)
                    {
                        if path != self.repo_path {
                            self.switch_repo(path)?;
                        } else {
                            self.input_mode = InputMode::Normal;
                        }
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => self.repo_select_next(),
                KeyCode::Char('k') | KeyCode::Up => self.repo_select_prev(),
                KeyCode::Char('a') => self.open_worktree_type_select(),
                KeyCode::Char('x') => self.open_worktree_remove_confirm(),
                _ => {}
            },
            InputMode::TagInput => match code {
                KeyCode::Esc => {
                    self.input_mode = InputMode::Normal;
                    self.tag_input.clear();
                    self.editing_tag = None;
                }
                KeyCode::Enter => self.create_or_update_tag()?,
                KeyCode::Backspace => {
                    self.tag_input.pop();
                }
                KeyCode::Char(c) => self.tag_input.push(c),
                _ => {}
            },
            InputMode::VersionConfirm => match code {
                KeyCode::Esc => {
                    self.input_mode = InputMode::Normal;
                    self.pending_version_update = None;
                    self.tag_input.clear();
                }
                KeyCode::Enter => self.check_uncommitted_and_update_version()?,
                _ => {}
            },
            InputMode::UncommittedWarning => match code {
                KeyCode::Esc => {
                    self.input_mode = InputMode::Normal;
                    self.pending_version_update = None;
                    self.tag_input.clear();
                }
                KeyCode::Enter => self.do_version_update_and_tag()?,
                _ => {}
            },
            InputMode::DiscardConfirm => match code {
                KeyCode::Esc => {
                    self.input_mode = InputMode::Normal;
                    self.pending_discard = None;
                }
                KeyCode::Enter | KeyCode::Char('x') | KeyCode::Char('X') => {
                    match &self.pending_discard {
                        Some(PendingDiscardTarget::All(_)) => self.discard_all_changes()?,
                        Some(PendingDiscardTarget::Single(_)) => self.discard_changes()?,
                        None => {}
                    }
                }
                _ => {}
            },
            InputMode::DeleteTagConfirm => match code {
                KeyCode::Esc => {
                    self.input_mode = InputMode::Normal;
                    self.pending_delete_tag = None;
                }
                KeyCode::Enter => self.delete_tag(true)?, // Delete local + remote
                KeyCode::Char('l') => self.delete_tag(false)?, // Local only
                _ => {}
            },
            InputMode::DiffConfirm => match code {
                KeyCode::Esc => {
                    self.input_mode = InputMode::Normal;
                    self.pending_diff_command = None;
                }
                KeyCode::Enter => self.copy_diff_command()?,
                _ => {}
            },
            InputMode::WorktreeTypeSelect => match code {
                KeyCode::Esc => self.input_mode = InputMode::RepoSelect,
                KeyCode::Char('j') | KeyCode::Down => {
                    self.worktree_type_new = !self.worktree_type_new
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.worktree_type_new = !self.worktree_type_new
                }
                KeyCode::Enter => {
                    if self.worktree_type_new {
                        self.open_worktree_new_branch();
                    } else {
                        self.open_worktree_existing_branch();
                    }
                }
                _ => {}
            },
            InputMode::WorktreeNewBranch => match code {
                KeyCode::Esc => self.input_mode = InputMode::WorktreeTypeSelect,
                KeyCode::Tab => {
                    self.worktree_field_index = (self.worktree_field_index + 1) % 3;
                    // Auto-generate path when moving away from Branch field
                    if self.worktree_field_index != 0 && !self.worktree_branch_input.is_empty() {
                        self.worktree_path_input = generate_worktree_path(
                            &self.worktree_target_repo,
                            &self.worktree_branch_input,
                            &self.available_worktrees,
                        );
                    }
                }
                KeyCode::Enter => self.create_worktree_new_branch()?,
                KeyCode::Backspace => match self.worktree_field_index {
                    0 => {
                        self.worktree_branch_input.pop();
                    }
                    1 => {
                        self.worktree_base_branch.pop();
                    }
                    2 => {
                        self.worktree_path_input.pop();
                    }
                    _ => {}
                },
                KeyCode::Char(c) => match self.worktree_field_index {
                    0 => self.worktree_branch_input.push(c),
                    1 => self.worktree_base_branch.push(c),
                    2 => self.worktree_path_input.push(c),
                    _ => {}
                },
                _ => {}
            },
            InputMode::WorktreeExistingBranch => match code {
                KeyCode::Esc => self.input_mode = InputMode::WorktreeTypeSelect,
                KeyCode::Char('j') | KeyCode::Down => {
                    let len = self.worktree_branches.len();
                    if len > 0 {
                        let i = self.worktree_branch_state.selected().unwrap_or(0);
                        self.worktree_branch_state.select(Some((i + 1) % len));
                        self.update_worktree_path_from_selection();
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    let len = self.worktree_branches.len();
                    if len > 0 {
                        let i = self.worktree_branch_state.selected().unwrap_or(0);
                        self.worktree_branch_state.select(Some(if i == 0 {
                            len - 1
                        } else {
                            i - 1
                        }));
                        self.update_worktree_path_from_selection();
                    }
                }
                KeyCode::Tab => {
                    // Toggle path editing: cycle between list (field 0) and path (field 1)
                    self.worktree_field_index = if self.worktree_field_index == 0 { 1 } else { 0 };
                }
                KeyCode::Backspace if self.worktree_field_index == 1 => {
                    self.worktree_path_input.pop();
                }
                KeyCode::Char(c) if self.worktree_field_index == 1 => {
                    self.worktree_path_input.push(c);
                }
                KeyCode::Enter => self.create_worktree_existing_branch()?,
                _ => {}
            },
            InputMode::WorktreeRemoveConfirm => match code {
                KeyCode::Esc => self.input_mode = InputMode::RepoSelect,
                KeyCode::Char('y') => self.remove_worktree()?,
                _ => {}
            },
            InputMode::CherryPickInput => match code {
                KeyCode::Esc => {
                    self.input_mode = InputMode::Normal;
                    self.cherry_pick_input.clear();
                }
                KeyCode::Enter => self.execute_cherry_pick()?,
                KeyCode::Backspace => {
                    self.cherry_pick_input.pop();
                }
                KeyCode::Char(c) => self.cherry_pick_input.push(c),
                _ => {}
            },
            InputMode::BranchSelect => match code {
                KeyCode::Esc => self.input_mode = InputMode::Normal,
                KeyCode::Char('j') | KeyCode::Down => {
                    let len = self.branch_list.len();
                    if len > 0 {
                        let i = self.branch_select_state.selected().unwrap_or(0);
                        self.branch_select_state.select(Some((i + 1) % len));
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    let len = self.branch_list.len();
                    if len > 0 {
                        let i = self.branch_select_state.selected().unwrap_or(0);
                        self.branch_select_state
                            .select(Some(if i == 0 { len - 1 } else { i - 1 }));
                    }
                }
                KeyCode::Enter => self.execute_branch_op()?,
                _ => {}
            },
            InputMode::Normal => match code {
                KeyCode::Char('q') => self.running = false,
                KeyCode::Tab => self.toggle_tab()?,
                KeyCode::Char('j') | KeyCode::Down => self.select_next(),
                KeyCode::Char('k') | KeyCode::Up => self.select_prev(),
                KeyCode::Enter => self.open_diff_confirm()?,
                KeyCode::Char(' ') if self.tab == Tab::Files => self.stage_selected()?,
                KeyCode::Char('a') if self.tab == Tab::Files => self.stage_all()?,
                KeyCode::Char('c') if self.tab == Tab::Files => {
                    self.input_mode = InputMode::Insert;
                }
                KeyCode::Char('P') => self.push()?,
                KeyCode::Char('p') if self.tab == Tab::Log => self.pull()?,
                KeyCode::Char('t') if self.tab == Tab::Log => self.open_tag_input(),
                KeyCode::Char('T') if self.tab == Tab::Log => self.push_tags()?,
                KeyCode::Char('x') if self.tab == Tab::Files => self.open_discard_confirm(),
                KeyCode::Char('X') if self.tab == Tab::Files => self.open_discard_all_confirm(),
                KeyCode::Char('x') if self.tab == Tab::Log => self.open_delete_tag_confirm(),
                KeyCode::Char('e') if self.tab == Tab::Log => self.start_amend()?,
                KeyCode::Char('y') if self.tab == Tab::Log => self.copy_commit_hash()?,
                KeyCode::Char('C') => self.open_cherry_pick_input(),
                KeyCode::Char('m') => self.open_branch_select(BranchSelectOp::Merge),
                KeyCode::Char('b') => self.open_branch_select(BranchSelectOp::Rebase),
                KeyCode::Char('r') => self.open_repo_select(),
                KeyCode::Char('R') => {
                    self.refresh()?;
                    self.message = Some(("Refreshed".to_string(), false));
                }
                KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                    self.running = false;
                }
                _ => {}
            },
        }
        Ok(())
    }

    // ========================================================================
    // Cursor movement helpers for commit message editing
    // ========================================================================

    /// Move cursor to the start of the previous character (for Left key / Backspace)
    fn cursor_prev_char(&self) -> usize {
        if self.cursor_pos == 0 {
            return 0;
        }
        self.commit_message[..self.cursor_pos]
            .char_indices()
            .last()
            .map(|(i, _)| i)
            .unwrap_or(0)
    }

    /// Move cursor to the start of the next character (for Right key)
    fn cursor_next_char(&self) -> usize {
        if self.cursor_pos >= self.commit_message.len() {
            return self.commit_message.len();
        }
        self.commit_message[self.cursor_pos..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| self.cursor_pos + i)
            .unwrap_or(self.commit_message.len())
    }

    // ========================================================================
    // List navigation helpers
    // ========================================================================

    fn current_list_len(&self) -> usize {
        match self.tab {
            Tab::Files => self.visual_list.len(),
            Tab::Log => self.commits.len(),
        }
    }

    fn current_state(&mut self) -> &mut ListState {
        match self.tab {
            Tab::Files => &mut self.files_state,
            Tab::Log => &mut self.commits_state,
        }
    }

    fn select_next(&mut self) {
        let len = self.current_list_len();
        if len > 0 {
            let i = self.current_state().selected().unwrap_or(0);
            self.current_state().select(Some((i + 1) % len));
        }
    }

    fn select_prev(&mut self) {
        let len = self.current_list_len();
        if len > 0 {
            let i = self.current_state().selected().unwrap_or(0);
            self.current_state()
                .select(Some(if i == 0 { len - 1 } else { i - 1 }));
        }
    }

    fn select_index(&mut self, index: usize) {
        if index < self.current_list_len() {
            self.current_state().select(Some(index));
        }
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> Result<()> {
        if self.message.as_ref().is_some_and(|(_, is_error)| *is_error) {
            match feedback_mouse_action(event.kind) {
                FeedbackInput::Scroll(FeedbackScroll::Down) => {
                    self.message_scroll =
                        feedback_scroll(self.message_scroll, FeedbackScroll::Down, usize::MAX);
                }
                FeedbackInput::Scroll(FeedbackScroll::Up) => {
                    self.message_scroll =
                        feedback_scroll(self.message_scroll, FeedbackScroll::Up, usize::MAX);
                }
                FeedbackInput::Dismiss | FeedbackInput::Quit | FeedbackInput::Ignore => {}
            }
            return Ok(());
        }

        match event.kind {
            MouseEventKind::ScrollDown => self.select_next(),
            MouseEventKind::ScrollUp => self.select_prev(),
            MouseEventKind::Down(MouseButton::Left) => {
                self.handle_click(event.column, event.row)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn toggle_tab(&mut self) -> Result<()> {
        match self.tab {
            Tab::Files => {
                self.refresh_branch_info()?;
                self.refresh_log()?;
                self.tab = Tab::Log;
            }
            Tab::Log => self.tab = Tab::Files,
        }
        Ok(())
    }

    fn handle_click(&mut self, _x: u16, y: u16) -> Result<()> {
        // Title bar (repo name) click
        if y == 0 {
            self.open_repo_select();
            return Ok(());
        }

        // Tabs click
        if (1..=3).contains(&y) {
            self.toggle_tab()?;
            return Ok(());
        }

        match self.tab {
            Tab::Files => {
                if y >= 8 {
                    let clicked_row = (y - 8) as usize;
                    let staged_count = self
                        .visual_list
                        .iter()
                        .filter(|&&idx| self.files.get(idx).is_some_and(|f| f.staged))
                        .count();

                    let visual_index = if clicked_row == 0 {
                        None
                    } else if clicked_row <= staged_count {
                        Some(clicked_row - 1)
                    } else if clicked_row == staged_count + 1 {
                        None
                    } else {
                        Some(staged_count + (clicked_row - staged_count - 2))
                    };

                    if let Some(idx) = visual_index
                        && idx < self.visual_list.len()
                    {
                        self.select_index(idx);
                    }
                }
            }
            Tab::Log => {
                if y >= 6 {
                    let clicked_row = (y - 6) as usize;
                    self.select_index(clicked_row / 2);
                }
            }
        }
        Ok(())
    }
}

/// Copy text to clipboard (cross-platform)
#[allow(clippy::needless_return)]
fn copy_to_clipboard(text: &str) -> Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[cfg(target_os = "macos")]
    {
        let mut child = Command::new("pbcopy").stdin(Stdio::piped()).spawn()?;
        if let Some(stdin) = child.stdin.as_mut() {
            stdin.write_all(text.as_bytes())?;
        }
        child.wait()?;
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(mut child) = Command::new("xclip")
            .args(["-selection", "clipboard"])
            .stdin(Stdio::piped())
            .spawn()
        {
            if let Some(stdin) = child.stdin.as_mut() {
                stdin.write_all(text.as_bytes())?;
            }
            child.wait()?;
            return Ok(());
        }
        if let Ok(mut child) = Command::new("xsel")
            .args(["--clipboard", "--input"])
            .stdin(Stdio::piped())
            .spawn()
        {
            if let Some(stdin) = child.stdin.as_mut() {
                stdin.write_all(text.as_bytes())?;
            }
            child.wait()?;
            return Ok(());
        }
        anyhow::bail!("No clipboard tool found (xclip or xsel)");
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    anyhow::bail!("Clipboard not supported on this platform")
}

fn command_error(output: &std::process::Output, default: &str) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let message = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if message.is_empty() {
        default.to_string()
    } else {
        message.to_string()
    }
}

pub fn execute_pending_discard_with<FRestore, FTrash>(
    repo_path: &Path,
    pending: &PendingDiscard,
    mut restore: FRestore,
    mut trash: FTrash,
) -> std::result::Result<String, String>
where
    FRestore: FnMut(&Path, &str) -> std::result::Result<(), String>,
    FTrash: FnMut(&Path, &str) -> std::result::Result<(), String>,
{
    match pending.action {
        PendingDiscardAction::RestoreTracked => {
            restore(repo_path, &pending.path)?;
            Ok(format!("Discarded: {}", pending.path))
        }
        PendingDiscardAction::TrashUntracked => {
            trash(repo_path, &pending.path)?;
            Ok(format!("Moved to trash: {}", pending.path))
        }
    }
}

fn run_restore_command(repo_path: &Path, path: &str) -> std::result::Result<(), String> {
    let output = std::process::Command::new("git")
        .current_dir(repo_path)
        .args(["restore", path])
        .output()
        .map_err(|e| format!("Restore failed: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "Restore failed: {}",
            command_error(&output, "git restore failed")
        ))
    }
}

fn move_to_trash(repo_path: &Path, path: &str) -> std::result::Result<(), String> {
    let full_path = repo_path.join(path);
    trash::delete(&full_path).map_err(|e| format!("Move to trash failed: {e}"))
}

/// Normalize full-width ASCII characters to half-width (for Japanese IME support)
pub fn normalize_fullwidth(c: char) -> char {
    match c {
        '\u{FF41}'..='\u{FF5A}' => char::from_u32(c as u32 - 0xFF41 + 0x61).unwrap_or(c),
        '\u{FF21}'..='\u{FF3A}' => char::from_u32(c as u32 - 0xFF21 + 0x41).unwrap_or(c),
        '\u{FF10}'..='\u{FF19}' => char::from_u32(c as u32 - 0xFF10 + 0x30).unwrap_or(c),
        '\u{3000}' => ' ',
        _ => c,
    }
}

pub fn format_relative_time(timestamp: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let diff = now - timestamp;
    if diff < 60 {
        "just now".to_string()
    } else if diff < 3600 {
        format!("{} min ago", diff / 60)
    } else if diff < 86400 {
        format!("{} hours ago", diff / 3600)
    } else {
        format!("{} days ago", diff / 86400)
    }
}

// ============================================================================
// Worktree support
// ============================================================================

#[derive(Clone)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: String,
    pub is_current: bool,
    pub is_main: bool,
    pub repo_path: PathBuf, // メインworktreeのパス（このworktreeが属するリポジトリ）
}

/// Detect worktrees for the repository at `repo_path` using `git worktree list --porcelain`.
pub fn detect_worktrees(repo_path: &std::path::Path) -> Vec<WorktreeInfo> {
    let output = match std::process::Command::new("git")
        .current_dir(repo_path)
        .args(["worktree", "list", "--porcelain"])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let current_dir = std::env::current_dir().unwrap_or_default();
    let current_canonical = std::fs::canonicalize(&current_dir).unwrap_or(current_dir);

    let mut worktrees = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut branch = String::new();
    let mut is_bare = false;
    let mut main_path: Option<PathBuf> = None;

    for line in stdout.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            // End of entry
            if let Some(p) = path.take() {
                if !is_bare {
                    let p_canonical = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                    let is_current = p_canonical == current_canonical;
                    let is_main = worktrees.is_empty(); // First entry is main worktree
                    if is_main {
                        main_path = Some(p.clone());
                    }
                    worktrees.push(WorktreeInfo {
                        path: p,
                        branch: std::mem::take(&mut branch),
                        is_current,
                        is_main,
                        repo_path: main_path.clone().unwrap_or_default(),
                    });
                }
            }
            is_bare = false;
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(rest));
        } else if let Some(rest) = line.strip_prefix("branch refs/heads/") {
            branch = rest.to_string();
        } else if line == "bare" {
            is_bare = true;
        } else if line == "detached" {
            branch = "(detached)".to_string();
        }
    }

    worktrees
}

/// Generate worktree path: `../{main_repo_name}-{branch with / replaced by -}`
/// Uses the main worktree's name (not the current worktree) for consistent naming.
fn generate_worktree_path(
    repo_path: &std::path::Path,
    branch_name: &str,
    worktrees: &[WorktreeInfo],
) -> String {
    // Use main worktree name for consistent path generation
    let main_name = worktrees
        .iter()
        .find(|w| w.is_main)
        .and_then(|w| w.path.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or_else(|| {
            repo_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("repo")
        });
    let sanitized = branch_name.replace('/', "-");
    format!("../{}-{}", main_name, sanitized)
}

/// Detect git repositories in base directory and subdirectories (up to 2 levels)
pub fn detect_repos(base: &std::path::Path) -> Vec<PathBuf> {
    let mut repos = Vec::new();

    // Current directory
    if base.join(".git").exists() {
        repos.push(base.to_path_buf());
    }

    // Scan subdirectories (2 levels deep)
    if let Ok(entries) = std::fs::read_dir(base) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            // Level 1: direct subdirectory
            if path.join(".git").exists() {
                repos.push(path.clone());
            }
            // Level 2: subdirectory of subdirectory
            if let Ok(sub_entries) = std::fs::read_dir(&path) {
                for sub_entry in sub_entries.flatten() {
                    let sub_path = sub_entry.path();
                    if sub_path.is_dir() && sub_path.join(".git").exists() {
                        repos.push(sub_path);
                    }
                }
            }
        }
    }

    repos.sort();
    repos
}

impl Drop for App {
    fn drop(&mut self) {
        self.cancel_remote_tag_fetch();
        self.ahead_behind_rx = None;
        self.ahead_behind_handle = None;
    }
}

// ============================================================================
// Tests
// ============================================================================
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tab_default() {
        assert_eq!(Tab::default(), Tab::Files);
    }

    #[test]
    fn test_input_mode_default() {
        assert_eq!(InputMode::default(), InputMode::Normal);
    }

    #[test]
    fn test_format_relative_time() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert_eq!(format_relative_time(now), "just now");
        assert_eq!(format_relative_time(now - 120), "2 min ago");
        assert_eq!(format_relative_time(now - 7200), "2 hours ago");
        assert_eq!(format_relative_time(now - 172800), "2 days ago");
    }

    #[test]
    fn test_file_status_display() {
        let file = FileEntry {
            path: "test.rs".to_string(),
            status: FileStatus::Added,
            staged: true,
            diff_stats: Some((10, 5)),
        };
        assert_eq!(file.path, "test.rs");
        assert!(file.staged);
    }

    #[test]
    fn test_normalize_fullwidth() {
        assert_eq!(normalize_fullwidth('ａ'), 'a');
        assert_eq!(normalize_fullwidth('ｚ'), 'z');
        assert_eq!(normalize_fullwidth('ｃ'), 'c');
        assert_eq!(normalize_fullwidth('Ｐ'), 'P');
        assert_eq!(normalize_fullwidth('０'), '0');
        assert_eq!(normalize_fullwidth('９'), '9');
        assert_eq!(normalize_fullwidth('\u{3000}'), ' ');
        assert_eq!(normalize_fullwidth('a'), 'a');
        assert_eq!(normalize_fullwidth('あ'), 'あ');
    }

    #[test]
    fn test_centered_rect() {
        use ratatui::prelude::Rect;
        let area = Rect::new(0, 0, 100, 40);
        let result = super::super::ui::centered_rect(60, 7, area);
        assert_eq!(result.width, 60);
        assert_eq!(result.height, 7);
        assert_eq!(result.x, 20); // (100 - 60) / 2
        assert_eq!(result.y, 16); // (40 - 7) / 2
    }

    #[test]
    fn test_tag_info() {
        let pushed_tag = TagInfo {
            name: "v1.0.0".to_string(),
            pushed: true,
        };
        let unpushed_tag = TagInfo {
            name: "v2.0.0".to_string(),
            pushed: false,
        };
        assert_eq!(pushed_tag.name, "v1.0.0");
        assert!(pushed_tag.pushed);
        assert_eq!(unpushed_tag.name, "v2.0.0");
        assert!(!unpushed_tag.pushed);
    }
}
