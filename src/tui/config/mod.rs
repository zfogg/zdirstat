//! Keyboard-driven Config route. The same Draft backs every write in the CLI.

mod draw;
#[cfg(test)]
mod tests;

use std::path::PathBuf;

use crossterm::event::Event;
use ratatui::Frame;

use super::{
    Direction, Outcome,
    input::{Action, Context, Input, LineEditor, ShortcutHelp},
};
use crate::{
    config::{Change, Config, Draft, Entry, Error, KeyPath, Scope, parse_value},
    palette::TerminalPalette,
};

pub(super) struct ConfigView {
    config: Config,
    intercept_file_delete: bool,
    draft: Option<Draft>,
    entries: Vec<Entry>,
    screen: Screen,
    input: Input,
    help: ShortcutHelp,
    palette: TerminalPalette,
    filter: String,
    focus: usize,
    page: usize,
    scroll_limit: usize,
    notice: Option<(bool, String)>,
}

#[derive(Default)]
enum Screen {
    #[default]
    Browse,
    Inspect(usize),
    Filter(LineEditor),
    Form(Form),
    Picker(Picker),
    Switch {
        draft: Box<Draft>,
        choice: usize,
    },
    Review(ReviewScreen),
}

struct Form {
    edit: bool,
    key: LineEditor,
    value: LineEditor,
    value_focus: bool,
    file_allowed: bool,
}

struct Picker {
    save_as: bool,
    focus: usize,
    path: Option<LineEditor>,
    previous_review: Option<ReviewScreen>,
}

#[derive(Default)]
struct ReviewScreen {
    alternate: Option<Box<Draft>>,
    next_scope: Option<Scope>,
    scroll: usize,
}

impl ConfigView {
    pub(super) fn new(config: Config, initial: Scope, vim: bool, palette: TerminalPalette) -> Self {
        let mut view = Self {
            config,
            intercept_file_delete: false,
            draft: None,
            entries: Vec::new(),
            screen: Screen::Browse,
            input: Input::new(vim),
            help: ShortcutHelp::default(),
            palette,
            filter: String::new(),
            focus: 0,
            page: 1,
            scroll_limit: 0,
            notice: None,
        };
        match view.config.open(initial) {
            Ok(draft) => view.load(draft),
            Err(error) => view.problem(error),
        }
        view
    }

    pub(super) fn set_theme(&mut self, theme: crate::palette::Theme) {
        self.palette.theme = theme;
    }

    pub(super) fn vim(&self) -> bool {
        self.input.vim()
    }

    pub(super) fn draw(&mut self, frame: &mut Frame<'_>) {
        draw::render(self, frame);
    }

    pub(super) fn intercept_file_delete(&mut self) {
        self.intercept_file_delete = true;
    }

    pub(super) fn delete_target(&self) -> Option<&std::path::Path> {
        self.draft.as_ref().map(Draft::path)
    }

    pub(super) fn begin_file_delete(&mut self) {
        self.screen = self.browse(Action::DeleteFile);
    }

    pub(super) fn event(&mut self, event: Event) -> Outcome {
        self.event_with_clipboard(event, read_clipboard)
    }

    fn event_with_clipboard(
        &mut self,
        event: Event,
        read_clipboard: impl FnOnce() -> Result<String, String>,
    ) -> Outcome {
        let context = self.context();
        if let Some(outcome) = self.help.event(&mut self.input, &event, context) {
            return outcome;
        }
        match event {
            Event::Key(key) => {
                let Some(action) = self.input.resolve(key, context) else {
                    return Outcome::Wait;
                };
                if self.intercept_file_delete
                    && matches!(self.screen, Screen::Browse)
                    && action == Action::DeleteFile
                {
                    self.input.clear();
                    return Outcome::ConfigDeleteFile;
                }
                if action == Action::PasteClipboard {
                    match read_clipboard() {
                        Ok(text) => return self.paste(&text),
                        Err(error) => self.problem(format!("Could not paste clipboard text ({error}). Use your terminal's paste command.")),
                    }
                    return Outcome::Redraw;
                }
                let screen = std::mem::take(&mut self.screen);
                let (next, outcome) = self.act(screen, action);
                self.screen = next;
                outcome
            }
            Event::Paste(text) => self.paste(&text),
            Event::Resize(..) => Outcome::Redraw,
            Event::FocusLost => {
                self.input.clear();
                Outcome::Wait
            }
            _ => Outcome::Wait,
        }
    }

    fn paste(&mut self, text: &str) -> Outcome {
        let literal = matches!(&self.screen, Screen::Form(form) if form.value_focus);
        let Some(editor) = self.editor_mut() else {
            return Outcome::Wait;
        };
        if literal {
            editor.paste_literal(text);
        } else {
            editor.paste(text);
        }
        if matches!(self.screen, Screen::Filter(_)) {
            self.focus = 0;
        }
        self.input.clear();
        self.notice = None;
        Outcome::Redraw
    }

    fn act(&mut self, screen: Screen, action: Action) -> (Screen, Outcome) {
        let next = match screen {
            Screen::Browse => {
                if action == Action::Escape {
                    self.input.clear();
                    return (Screen::Browse, Outcome::Quit);
                }
                self.browse(action)
            }
            Screen::Inspect(scroll) => match action {
                Action::Escape | Action::Activate => Screen::Browse,
                _ => Screen::Inspect(move_focus(scroll, self.scroll_limit + 1, self.page, action)),
            },
            Screen::Filter(mut editor) => match action {
                Action::Activate => {
                    self.filter = editor.text().to_owned();
                    self.focus = 0;
                    Screen::Browse
                }
                action if editor.apply(action) => {
                    self.focus = 0;
                    Screen::Filter(editor)
                }
                Action::Escape => Screen::Browse,
                _ => Screen::Filter(editor),
            },
            Screen::Form(form) => self.form(form, action),
            Screen::Picker(picker) => self.pick(picker, action),
            Screen::Switch { draft, mut choice } => match action {
                Action::Escape => Screen::Browse,
                Action::Activate => match choice {
                    0 => Screen::Review(ReviewScreen {
                        next_scope: Some(draft.scope().clone()),
                        ..Default::default()
                    }),
                    1 => match self.config.open(draft.scope().clone()) {
                        Ok(fresh) => {
                            self.load(fresh);
                            Screen::Browse
                        }
                        Err(error) => {
                            self.problem(error);
                            Screen::Switch { draft, choice }
                        }
                    },
                    _ => Screen::Browse,
                },
                _ => {
                    choice = move_focus(choice, 3, self.page, action);
                    Screen::Switch { draft, choice }
                }
            },
            Screen::Review(review) => self.review(review, action),
        };
        (next, Outcome::Redraw)
    }

    fn browse(&mut self, action: Action) -> Screen {
        match action {
            Action::Activate => {
                if self.selected().is_some() {
                    return Screen::Inspect(0);
                }
            }
            Action::Filter => {
                self.input.clear();
                return Screen::Filter(LineEditor::new(self.filter.clone(), self.vim()));
            }
            Action::Create | Action::Edit => return self.start_form(action == Action::Edit),
            Action::Load => return self.open_picker(None),
            Action::Save if self.draft.as_ref().is_some_and(Draft::dirty) => {
                return self.open_review();
            }
            Action::DeleteFile => {
                if self.stage(Change::DeleteFile) {
                    return self.open_review();
                }
            }
            Action::Delete => {
                if let Some(entry) = self.selected() {
                    self.stage(Change::Delete(entry.key.clone()));
                }
            }
            _ => self.focus = move_focus(self.focus, self.filtered().count(), self.page, action),
        }
        Screen::Browse
    }

    fn start_form(&mut self, edit: bool) -> Screen {
        let Some(draft) = &self.draft else {
            self.problem("Load a config target first");
            return Screen::Browse;
        };
        let file_allowed = !draft.exists() && !draft.dirty() && !edit;
        let (key, value) = if edit {
            let Some(entry) = self.selected() else {
                return Screen::Browse;
            };
            let Some(local) = entry.local.as_ref() else {
                self.problem("Use Create to add a local override for an inherited setting");
                return Screen::Browse;
            };
            (entry.key.to_string(), local.toml())
        } else {
            (String::new(), String::new())
        };
        self.input.clear();
        self.notice = None;
        Screen::Form(Form {
            edit,
            key: LineEditor::new(key, self.vim()),
            value: LineEditor::new(value, self.vim()),
            value_focus: edit,
            file_allowed,
        })
    }

    fn form(&mut self, mut form: Form, action: Action) -> Screen {
        match action {
            Action::FocusNext | Action::FocusPrevious if !form.edit => {
                self.input.clear();
                form.value_focus = !form.value_focus;
            }
            Action::Activate => match form.change() {
                Ok(change) => {
                    if self.stage(change) {
                        return Screen::Browse;
                    }
                }
                Err(error) => self.problem(error),
            },
            action if form.editor().apply(action) => self.notice = None,
            Action::Escape => {
                self.input.clear();
                self.notice = None;
                return Screen::Browse;
            }
            _ => {}
        }
        Screen::Form(form)
    }

    fn open_review(&mut self) -> Screen {
        self.input.clear();
        Screen::Review(ReviewScreen::default())
    }

    fn open_picker(&mut self, previous_review: Option<ReviewScreen>) -> Screen {
        self.input.clear();
        self.notice = None;
        let focus = match self.draft.as_ref().map(Draft::scope) {
            Some(Scope::System) => 1,
            Some(Scope::Repo) => 2,
            Some(Scope::File(_)) => 3,
            _ => 0,
        };
        Screen::Picker(Picker {
            save_as: previous_review.is_some(),
            focus,
            path: None,
            previous_review,
        })
    }

    fn pick(&mut self, mut picker: Picker, action: Action) -> Screen {
        if let Some(path) = &mut picker.path {
            match action {
                Action::Activate if !path.text().is_empty() => {
                    let scope = Scope::File(PathBuf::from(path.text()));
                    return self.pick_scope(picker, scope);
                }
                Action::Activate => self.problem("Enter a TOML filename"),
                action if path.apply(action) => self.notice = None,
                Action::Escape => {
                    self.input.clear();
                    picker.path = None;
                }
                _ => {}
            }
            return Screen::Picker(picker);
        }
        match action {
            Action::Escape => {
                self.input.clear();
                return picker
                    .previous_review
                    .map_or(Screen::Browse, Screen::Review);
            }
            Action::Activate => {
                let scope = match picker.focus {
                    0 => Scope::User,
                    1 => Scope::System,
                    2 => Scope::Repo,
                    _ => {
                        let initial = if let Some(Scope::File(path)) =
                            self.draft.as_ref().map(Draft::scope)
                        {
                            path.to_string_lossy().into_owned()
                        } else {
                            String::new()
                        };
                        self.input.clear();
                        picker.path = Some(LineEditor::new(initial, self.vim()));
                        return Screen::Picker(picker);
                    }
                };
                return self.pick_scope(picker, scope);
            }
            _ => picker.focus = move_focus(picker.focus, 4, self.page, action),
        }
        Screen::Picker(picker)
    }

    fn pick_scope(&mut self, mut picker: Picker, scope: Scope) -> Screen {
        self.input.clear();
        if let Some(review) = picker.previous_review.as_mut() {
            let Some(draft) = self.draft.as_ref() else {
                return Screen::Browse;
            };
            return match draft.retarget(scope) {
                Ok(alternate) => {
                    self.notice = None;
                    review.alternate = Some(Box::new(alternate));
                    review.scroll = 0;
                    Screen::Review(picker.previous_review.expect("review exists"))
                }
                Err(error) => {
                    self.problem(error);
                    Screen::Picker(picker)
                }
            };
        }
        match self.config.open(scope) {
            Ok(draft) if self.draft.as_ref().is_some_and(Draft::dirty) => Screen::Switch {
                draft: Box::new(draft),
                choice: 0,
            },
            Ok(draft) => {
                self.load(draft);
                Screen::Browse
            }
            Err(error) => {
                self.problem(error);
                Screen::Picker(picker)
            }
        }
    }

    fn review(&mut self, mut review: ReviewScreen, action: Action) -> Screen {
        match action {
            Action::Activate | Action::Save => {
                let Some(draft) = review.alternate.as_deref_mut().or(self.draft.as_mut()) else {
                    return Screen::Browse;
                };
                let remove_file = draft
                    .changes()
                    .iter()
                    .any(|row| matches!(row.change, Change::DeleteFile));
                if let Err(error) = draft.save() {
                    self.problem(error);
                    return Screen::Review(review);
                }
                let saved_path = draft.path().display().to_string();
                match draft.vim_bindings() {
                    Ok(vim) => self.input.set_vim(vim),
                    Err(error) => self.problem(error),
                }
                if let Some(alternate) = review.alternate {
                    self.draft = Some(*alternate);
                }
                let action = if remove_file { "Removed" } else { "Saved" };
                self.notice = Some((false, format!("{action} {saved_path}")));
                self.refresh();
                if let Some(scope) = review.next_scope {
                    match self.config.open(scope) {
                        Ok(draft) => self.load(draft),
                        Err(error) => self.problem(error),
                    }
                }
                self.input.clear();
                Screen::Browse
            }
            Action::Load => self.open_picker(Some(review)),
            Action::Escape => {
                if self.draft.as_ref().is_some_and(|draft| {
                    draft
                        .changes()
                        .iter()
                        .any(|row| matches!(row.change, Change::DeleteFile))
                }) && let Some(draft) = self.draft.as_mut()
                {
                    draft.discard();
                    self.refresh();
                }
                self.notice = None;
                self.input.clear();
                Screen::Browse
            }
            _ => {
                review.scroll = move_focus(review.scroll, self.scroll_limit + 1, self.page, action);
                Screen::Review(review)
            }
        }
    }

    fn stage(&mut self, change: Change) -> bool {
        let Some(draft) = &mut self.draft else {
            self.problem("Load a config target first");
            return false;
        };
        match draft.stage(change) {
            Ok(()) => {
                self.notice = None;
                self.refresh();
                self.input.clear();
                true
            }
            Err(error) => {
                self.problem(error);
                false
            }
        }
    }

    fn load(&mut self, draft: Draft) {
        let status = if draft.exists() {
            "Valid TOML"
        } else {
            "File is missing. Create it with the Create action."
        };
        self.notice = Some((false, status.into()));
        self.draft = Some(draft);
        self.refresh();
        self.input.clear();
    }

    fn refresh(&mut self) {
        if let Some(draft) = &self.draft {
            match draft.list() {
                Ok(entries) => self.entries = entries,
                Err(error) => self.problem(error),
            }
        }
        self.focus = self.focus.min(self.filtered().count().saturating_sub(1));
    }

    fn problem(&mut self, error: impl std::fmt::Display) {
        self.notice = Some((true, error.to_string()));
    }

    fn context(&self) -> Context {
        match &self.screen {
            Screen::Form(form) => Context::Editor(form.active_editor().mode()),
            Screen::Filter(editor) => Context::Editor(editor.mode()),
            Screen::Picker(Picker {
                path: Some(path), ..
            }) => Context::Editor(path.mode()),
            Screen::Picker(_) | Screen::Switch { .. } | Screen::Inspect(_) => Context::FilePicker,
            Screen::Browse => Context::Config,
            Screen::Review(_) => Context::ConfigReview,
        }
    }

    fn editor_mut(&mut self) -> Option<&mut LineEditor> {
        match &mut self.screen {
            Screen::Form(form) => Some(form.editor()),
            Screen::Filter(editor) => Some(editor),
            Screen::Picker(Picker { path, .. }) => path.as_mut(),
            _ => None,
        }
    }

    fn selected(&self) -> Option<&Entry> {
        self.filtered().nth(self.focus)
    }

    fn filtered(&self) -> impl Iterator<Item = &Entry> {
        let filter = match &self.screen {
            Screen::Filter(editor) => editor.text(),
            _ => &self.filter,
        }
        .to_lowercase();
        self.entries.iter().filter(move |entry| {
            filter.is_empty()
                || entry.key.to_string().to_lowercase().contains(&filter)
                || entry.effective.as_ref().is_some_and(|value| {
                    value.toml().to_lowercase().contains(&filter)
                        || value.origin.to_string().to_lowercase().contains(&filter)
                })
        })
    }
}

#[cfg(windows)]
pub(super) fn read_clipboard() -> Result<String, String> {
    clipboard_win::get_clipboard_string().map_err(|error| format!("{error:?}"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn read_clipboard() -> Result<String, String> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get_text())
        .map_err(|error| error.to_string())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(super) fn read_clipboard() -> Result<String, String> {
    Err("desktop clipboard unavailable".into())
}

impl Form {
    fn change(&self) -> Result<Change, Error> {
        if self.file_allowed && self.key.text().is_empty() && self.value.text().is_empty() {
            return Ok(Change::CreateFile);
        }
        let key: KeyPath = self.key.text().parse()?;
        let value = parse_value(self.value.text())?;
        Ok(if self.edit {
            Change::Edit(key, value)
        } else {
            Change::Create(key, value)
        })
    }

    fn active_editor(&self) -> &LineEditor {
        if self.value_focus {
            &self.value
        } else {
            &self.key
        }
    }

    fn editor(&mut self) -> &mut LineEditor {
        if self.value_focus {
            &mut self.value
        } else {
            &mut self.key
        }
    }
}

fn move_focus(index: usize, len: usize, page: usize, action: Action) -> usize {
    let end = len.saturating_sub(1);
    let index = index.min(end);
    match action {
        Action::Move(Direction::Up | Direction::Left) | Action::FocusPrevious => {
            index.saturating_sub(1)
        }
        Action::Move(Direction::Down | Direction::Right) | Action::FocusNext => {
            index.saturating_add(1).min(end)
        }
        Action::PageUp => index.saturating_sub(page),
        Action::PageDown => index.saturating_add(page).min(end),
        Action::First => 0,
        Action::Last => end,
        _ => index,
    }
}
