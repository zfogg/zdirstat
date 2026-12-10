use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use std::fs;
use tempfile::TempDir;

use crate::{
    palette::{ColorDepth, Theme},
    util::env::Environment,
};

struct Fixture {
    _root: TempDir,
    view: ConfigView,
    user: PathBuf,
    system: PathBuf,
}

impl Fixture {
    fn new(vim: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("user.toml");
        let system = root.path().join("system.toml");
        fs::write(&system, "vimBindings = false\n").unwrap();
        let settings = Config::new(
            root.path().to_path_buf(),
            system.clone(),
            Some(user.clone()),
            Environment::default(),
            None,
            false,
        );
        let view = ConfigView::new(
            settings,
            Scope::User,
            vim,
            TerminalPalette {
                theme: Theme::Dark,
                depth: ColorDepth::Monochrome,
            },
        );
        Self {
            _root: root,
            view,
            user,
            system,
        }
    }

    fn key(&mut self, code: KeyCode) -> Outcome {
        self.view
            .event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    fn char(&mut self, key: char) {
        self.key(KeyCode::Char(key));
    }

    fn paste(&mut self, text: &str) {
        self.view.event(Event::Paste(text.into()));
    }

    fn draw(&mut self, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| self.view.draw(frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(usize::from(width))
            .map(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[test]
fn clipboard_shortcuts_paste_literal_toml_and_stay_in_the_focused_editor() {
    let mut app = Fixture::new(true);
    let shortcut = |character| {
        Event::Key(KeyEvent::new(
            KeyCode::Char(character),
            KeyModifiers::CONTROL,
        ))
    };
    assert_eq!(
        app.view
            .event_with_clipboard(shortcut('v'), || panic!("Config list read the clipboard")),
        Outcome::Wait
    );
    app.char('c');
    app.view
        .event_with_clipboard(shortcut('v'), || Ok("example.value".into()));
    app.key(KeyCode::Tab);
    app.char('?');
    assert!(app.draw(100, 24).contains("Ctrl+V / Ctrl+Y"));
    app.view
        .event_with_clipboard(shortcut('y'), || panic!("Help read the clipboard"));
    app.key(KeyCode::Esc);
    app.view
        .event_with_clipboard(shortcut('y'), || Ok("[\n  \"? ♧\",\n  true,\n]".into()));
    app.view
        .event_with_clipboard(shortcut('v'), || Err("clipboard unavailable".into()));
    assert!(
        app.view
            .notice
            .as_ref()
            .unwrap()
            .1
            .contains("clipboard unavailable")
    );
    assert!(
        matches!(&app.view.screen, Screen::Form(form) if form.value.text() == "[\n  \"? ♧\",\n  true,\n]")
    );
    assert!(!app.view.help.is_open());
    app.key(KeyCode::Enter);
    app.char('s');
    app.key(KeyCode::Enter);
    let saved = fs::read_to_string(app.user).unwrap();
    assert!(
        saved.contains("\"? ♧\"") && saved.contains("[\n"),
        "{saved}"
    );
}

#[test]
fn keyboard_create_edit_delete_and_confirmed_save() {
    let mut app = Fixture::new(false);
    app.char('c');
    assert!(app.draw(80, 20).contains("Create setting or file"));
    app.key(KeyCode::Enter);
    assert!(!app.user.exists());
    app.char('s');
    assert!(app.draw(80, 20).contains("create file"));
    app.key(KeyCode::Enter);
    assert!(app.user.exists());
    app.char('c');
    app.paste(r#"profiles."build cache".roots"#);
    app.key(KeyCode::Tab);
    app.paste("[\"/build\",\n\"?\"]");
    app.key(KeyCode::Enter);
    assert!(app.view.draft.as_ref().unwrap().dirty());
    app.char('/');
    app.paste("build cache");
    app.key(KeyCode::Enter);
    app.key(KeyCode::Enter);
    let inspect = app.draw(40, 12);
    assert!(
        inspect.contains("Inspect setting") && inspect.contains("Effective"),
        "{inspect}"
    );
    app.key(KeyCode::Esc);
    app.char('e');
    app.key(KeyCode::Home);
    for _ in 0..18 {
        app.key(KeyCode::Delete);
    }
    app.paste("false");
    app.key(KeyCode::Enter);
    app.char('s');
    assert!(app.draw(100, 24).contains("false"));
    app.key(KeyCode::Enter);
    let saved = fs::read_to_string(&app.user).unwrap();
    assert!(saved.contains("roots = false"), "{saved}");
    app.char('d');
    app.char('s');
    let review = app.draw(80, 20);
    assert!(
        review.contains("delete profiles") && review.contains("<unset>"),
        "{review}"
    );
    app.key(KeyCode::Enter);
    assert!(!fs::read_to_string(&app.user).unwrap().contains("roots"));
    app.view.event(Event::Key(KeyEvent::new(
        KeyCode::Char('d'),
        KeyModifiers::CONTROL,
    )));
    app.key(KeyCode::Esc);
    assert!(app.user.exists() && !app.view.draft.as_ref().unwrap().dirty());
    app.view.event(Event::Key(KeyEvent::new(
        KeyCode::Char('d'),
        KeyModifiers::CONTROL,
    )));
    app.key(KeyCode::Enter);
    assert!(!app.user.exists());
}

#[test]
fn help_consumes_keys_in_vim_insert_and_preserves_caret_invalid_text_and_draft() {
    let mut app = Fixture::new(true);
    app.char('c');
    app.char('i');
    app.paste("new.setting");
    app.key(KeyCode::Tab);
    app.char('i');
    app.paste("\"a");
    let caret = match &app.view.screen {
        Screen::Form(form) => form.value.caret(),
        _ => panic!("expected form"),
    };
    app.char('?');
    app.paste("ignored");
    app.char('x');
    assert!(app.draw(80, 24).contains("shortcut help"));
    app.key(KeyCode::Esc);
    assert!(!app.view.help.is_open());
    assert!(matches!(&app.view.screen, Screen::Form(form)
        if form.value.caret() == caret && form.value.text() == "\"a" && form.value.mode() == crate::tui::input::Mode::Insert));
    app.key(KeyCode::Enter);
    assert!(app.view.notice.as_ref().unwrap().0);
    app.paste("?\"");
    app.key(KeyCode::Enter);
    assert!(!app.user.exists());
    app.char('s');
    assert!(app.draw(80, 20).contains("\"a?\""));
    app.key(KeyCode::Enter);
    assert!(fs::read_to_string(&app.user).unwrap().contains("\"a?\""));
}

#[test]
fn dirty_load_keeps_draft_on_cancel_or_parse_failure_and_allows_discard() {
    let mut app = Fixture::new(false);
    app.char('c');
    app.key(KeyCode::Enter);
    app.char('o');
    app.key(KeyCode::Down);
    app.key(KeyCode::Enter);
    assert!(matches!(app.view.screen, Screen::Switch { .. }));
    app.key(KeyCode::Esc);
    assert!(app.view.draft.as_ref().unwrap().dirty());
    assert!(!app.user.exists());
    fs::write(&app.system, "broken = [").unwrap();
    app.char('o');
    app.key(KeyCode::Down);
    app.key(KeyCode::Enter);
    assert!(matches!(app.view.screen, Screen::Picker(_)));
    assert!(app.view.notice.as_ref().unwrap().0);
    assert!(app.view.draft.as_ref().unwrap().dirty());
    assert!(!app.user.exists());
    fs::write(&app.system, "vimBindings = false").unwrap();
    app.key(KeyCode::Enter);
    app.key(KeyCode::Down);
    app.key(KeyCode::Enter);
    assert_eq!(app.view.draft.as_ref().unwrap().scope(), &Scope::System);
    assert!(!app.user.exists());
}

#[test]
fn concurrent_save_can_be_reviewed_against_fresh_target_and_refresh_vim() {
    let mut app = Fixture::new(false);
    app.char('c');
    app.paste("vimBindings");
    app.key(KeyCode::Tab);
    app.paste("true");
    app.key(KeyCode::Enter);
    app.char('s');
    assert!(!app.view.vim());
    fs::write(&app.user, "# changed on disk\nother = 1\n").unwrap();
    app.key(KeyCode::Enter);
    assert!(matches!(app.view.screen, Screen::Review(_)));
    assert!(app.view.notice.as_ref().unwrap().0);
    assert!(!app.view.vim());
    app.char('o');
    app.key(KeyCode::Enter);
    assert!(matches!(
        app.view.screen,
        Screen::Review(ReviewScreen {
            alternate: Some(_),
            ..
        })
    ));
    app.key(KeyCode::Enter);
    assert!(app.view.vim());
    assert!(!app.view.draft.as_ref().unwrap().dirty());
    assert_eq!(
        fs::read_to_string(&app.user).unwrap(),
        "# changed on disk\nother = 1\nvimBindings = true\n"
    );
}

#[test]
fn readonly_save_can_review_and_save_to_an_arbitrary_path() {
    let mut app = Fixture::new(false);
    fs::write(&app.user, "original = 1\n").unwrap();
    let permissions = fs::metadata(&app.user).unwrap().permissions();
    let mut readonly = permissions.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&app.user, readonly).unwrap();
    app.view.load(app.view.config.open(Scope::User).unwrap());
    let target = app.user.with_file_name("other settings.toml");
    fs::write(&target, "# unrelated\nexisting = true\n").unwrap();
    app.char('c');
    app.paste("new_value");
    app.key(KeyCode::Tab);
    app.paste("'new'");
    app.key(KeyCode::Enter);
    app.char('s');
    app.key(KeyCode::Enter);
    assert!(app.view.notice.as_ref().unwrap().1.contains("read-only"));
    assert!(app.view.draft.as_ref().unwrap().dirty());
    app.char('o');
    app.key(KeyCode::End);
    app.key(KeyCode::Enter);
    app.paste(&target.to_string_lossy());
    app.key(KeyCode::Enter);
    let review = app.draw(100, 24);
    assert!(
        review.contains("other settings.toml") && review.contains("'new'"),
        "{review}"
    );
    assert!(!fs::read_to_string(&target).unwrap().contains("new_value"));
    app.key(KeyCode::Enter);
    assert!(matches!(
        app.view.draft.as_ref().unwrap().scope(),
        Scope::File(_)
    ));
    let raw = fs::read_to_string(target).unwrap();
    assert!(raw.contains("# unrelated\nexisting = true\n") && raw.contains("new_value = 'new'"));
    assert_eq!(fs::read_to_string(&app.user).unwrap(), "original = 1\n");
    fs::set_permissions(app.user, permissions).unwrap();
}
#[test]
fn file_deletion_can_be_intercepted_before_staging() {
    let mut app = Fixture::new(false);
    fs::write(&app.user, "vimBindings = false\n").unwrap();
    app.view.load(app.view.config.open(Scope::User).unwrap());
    app.view.intercept_file_delete();
    let event = Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert_eq!(app.view.event(event), Outcome::ConfigDeleteFile);
    assert!(app.user.exists());
    assert!(!app.view.draft.as_ref().unwrap().dirty());
    app.view.begin_file_delete();
    assert!(app.view.draft.as_ref().unwrap().dirty());
    assert!(app.user.exists());
}
