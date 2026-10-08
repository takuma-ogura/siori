use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use git2::Oid;
use ratatui::{Terminal, backend::TestBackend, layout::Rect};
use siori::{app, ui};
use std::collections::HashSet;
use std::sync::mpsc;

fn draw_feedback(width: u16, height: u16, message: &str, mut scroll: usize) -> (String, usize) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| ui::render_feedback(frame, message, &mut scroll))
        .expect("render feedback");
    let buffer = terminal.backend().buffer();
    let text = buffer
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    (text, scroll)
}

fn draw_success(width: u16, height: u16, message: &str) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| ui::render_success_message(frame, message, Rect::new(0, 0, width, height)))
        .expect("render success");
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[test]
fn git_error_keeps_meaningful_output_and_avoids_duplicate_prefixes() {
    let error = app::format_git_error(
        "Push failed",
        "remote: rejected\n",
        "remote: rejected\n",
        Some(1),
    );

    assert_eq!(error, "Push failed: remote: rejected");
}

#[test]
fn git_error_falls_back_to_exit_status_when_output_is_empty() {
    let error = app::format_git_error("Push failed", "", "", Some(1));

    assert_eq!(error, "Push failed (git exited with status 1)");
}

#[test]
fn git_startup_error_explains_that_git_could_not_start() {
    let error = app::format_git_startup_error("Push failed", "permission denied");

    assert_eq!(error, "Push failed: could not start git: permission denied");
}

#[test]
fn feedback_lines_wrap_unicode_and_neutralize_terminal_controls() {
    let lines = ui::feedback_lines("日本語\nlong-text", 5);

    assert_eq!(lines, vec!["日本", "語", "long-", "text"]);

    let sanitized = ui::feedback_lines("\x1b[31m\t", 20);
    assert_eq!(sanitized, vec!["␛[31m "]);
    assert!(sanitized.iter().all(|line| !line.contains('\x1b')));

    let combining = ui::feedback_lines("e\u{301}x", 1);
    assert_eq!(combining, vec!["e\u{301}", "x"]);
}

#[test]
fn feedback_scroll_is_bounded_and_dismissal_is_explicit() {
    assert_eq!(app::feedback_scroll(0, app::FeedbackScroll::Up, 3), 0);
    assert_eq!(app::feedback_scroll(2, app::FeedbackScroll::Down, 3), 3);
    assert_eq!(app::feedback_scroll(9, app::FeedbackScroll::Down, 3), 3);
    assert_eq!(app::feedback_scroll(3, app::FeedbackScroll::Up, 3), 2);

    assert_eq!(ui::feedback_title("Push failed: rejected"), "Push failed");
    assert_eq!(ui::feedback_title("Refresh failed"), "Error");
    assert_eq!(
        ui::feedback_title("Push tags failed: rejected"),
        "Push failed"
    );
    assert_eq!(
        ui::feedback_title("Pushed successfully\n\nRefresh failed: status unavailable"),
        "Error"
    );
}

#[test]
fn feedback_input_consumes_background_actions_until_dismissed() {
    use app::{FeedbackInput, FeedbackScroll};

    assert_eq!(
        app::feedback_key_action(KeyCode::Char('P'), KeyModifiers::NONE),
        FeedbackInput::Ignore
    );
    assert_eq!(
        app::feedback_key_action(KeyCode::Tab, KeyModifiers::NONE),
        FeedbackInput::Ignore
    );
    assert_eq!(
        app::feedback_key_action(KeyCode::Enter, KeyModifiers::NONE),
        FeedbackInput::Dismiss
    );
    assert_eq!(
        app::feedback_key_action(KeyCode::Char('j'), KeyModifiers::NONE),
        FeedbackInput::Scroll(FeedbackScroll::Down)
    );
    assert_eq!(
        app::feedback_mouse_action(MouseEventKind::Down(MouseButton::Left)),
        FeedbackInput::Ignore
    );
}

#[test]
fn feedback_render_does_not_advance_scroll_on_repaint() {
    let message = (0..30)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (_, first_scroll) = draw_feedback(24, 10, &message, 0);
    let (_, second_scroll) = draw_feedback(24, 10, &message, first_scroll);

    assert_eq!(first_scroll, 0);
    assert_eq!(second_scroll, 0);
}

#[test]
fn feedback_render_keeps_error_visible_on_small_terminals() {
    let (normal, _) = draw_feedback(24, 4, "Push failed: rejected", 0);
    assert!(normal.contains("Push failed"));
    let (details, _) = draw_feedback(24, 6, "Push failed: rejected", 0);
    assert!(details.contains("rejected"));
    assert!(details.contains("Esc"));

    let (small, _) = draw_feedback(8, 3, "error", 0);
    assert!(small.contains("error"));

    let (_, _) = draw_feedback(1, 1, "error", 0);
    let (_, _) = draw_feedback(0, 0, "error", 0);
}

#[test]
fn feedback_render_wraps_and_reaches_last_line_after_scroll() {
    let message = "日本語日本語日本語\n最後のエラー";
    let (top, _) = draw_feedback(12, 6, message, 0);
    let (bottom, scroll) = draw_feedback(12, 6, message, usize::MAX);
    let (_, small_scroll) = draw_feedback(24, 4, message, usize::MAX);
    let (_, resized_scroll) = draw_feedback(24, 10, message, small_scroll);

    assert!(top.contains('日'));
    assert!(bottom.contains('最'));
    assert!(scroll > 0);
    assert!(resized_scroll <= small_scroll);
}

#[test]
fn success_render_is_available_without_hints() {
    assert!(draw_success(24, 3, "Pushed successfully").contains("Pushed successfully"));
}

#[test]
fn processing_feedback_preserves_operation_and_refresh_errors() {
    let (message, is_error) = app::processing_feedback(
        Err("Push failed: rejected".to_string()),
        Some("status unavailable".to_string()),
    );
    assert!(is_error);
    assert_eq!(
        message,
        "Push failed: rejected\n\nRefresh failed: status unavailable"
    );

    assert_eq!(
        app::PROCESSING_DISCONNECTED_ERROR,
        "Git operation failed: background operation disconnected"
    );

    let (sender, receiver) = mpsc::channel::<app::GitResult>();
    assert!(app::processing_poll(receiver.try_recv()).is_none());
    drop(sender);
    let disconnected = app::processing_poll(receiver.try_recv()).expect("terminal result");
    assert_eq!(
        disconnected,
        Err(app::PROCESSING_DISCONNECTED_ERROR.to_string())
    );
}

#[test]
fn tag_push_state_changes_only_after_success() {
    let mut commits = vec![app::CommitEntry {
        id: "abcdef0".to_string(),
        full_id: Oid::zero(),
        message: "release".to_string(),
        time: "now".to_string(),
        is_head: true,
        remote_branches: Vec::new(),
        tags: vec![app::TagInfo {
            name: "v1.0.0".to_string(),
            pushed: false,
        }],
    }];
    let mut cache = HashSet::from(["existing".to_string()]);

    app::update_tag_push_state(&mut commits, &mut cache, false);
    assert!(!commits[0].tags[0].pushed);
    assert_eq!(cache, HashSet::from(["existing".to_string()]));

    app::update_tag_push_state(&mut commits, &mut cache, true);
    assert!(commits[0].tags[0].pushed);
    assert!(cache.contains("v1.0.0"));
}
