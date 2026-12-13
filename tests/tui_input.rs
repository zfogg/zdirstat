use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};
use zdirstat::tui::{
    Direction, Outcome,
    input::{Action, Context, Input, LineEditor, Mode, ShortcutHelp},
};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn char_key(c: char) -> KeyEvent {
    key(KeyCode::Char(c))
}

fn buffer_text(buffer: &Buffer) -> String {
    let area = buffer.area;
    (area.y..area.bottom())
        .map(|y| {
            (area.x..area.right())
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn navigation_aliases_resolve_to_the_same_actions_and_hint_rows() {
    for context in [
        Context::Map,
        Context::Search,
        Context::Cleanup,
        Context::Config,
        Context::FilePicker,
    ] {
        let mut ordinary = Input::new(false);
        let mut vim = Input::new(true);
        for (code, alias, direction, label) in [
            (KeyCode::Left, 'h', Direction::Left, "Left"),
            (KeyCode::Down, 'j', Direction::Down, "Down"),
            (KeyCode::Up, 'k', Direction::Up, "Up"),
            (KeyCode::Right, 'l', Direction::Right, "Right"),
        ] {
            let action = Action::Move(direction);
            for input in [&mut ordinary, &mut vim] {
                assert_eq!(
                    input.resolve(key(code), context),
                    Some(action),
                    "{context:?}"
                );
            }
            assert_eq!(ordinary.resolve(char_key(alias), context), None);
            assert_eq!(vim.resolve(char_key(alias), context), Some(action));
            assert_eq!(vim.key_label(context, action), label);
            assert_eq!(vim.vim_label(context, action), alias.to_string());
            assert_eq!(ordinary.vim_label(context, action), "");
        }
    }
    let mut vim = Input::new(true);
    for context in [
        Context::Entries,
        Context::Search,
        Context::Cleanup,
        Context::Volumes,
        Context::Config,
        Context::FilePicker,
        Context::Details,
        Context::ConfigReview,
        Context::Help,
    ] {
        assert_eq!(
            vim.resolve(key(KeyCode::Home), context),
            Some(Action::First)
        );
        assert_eq!(vim.resolve(key(KeyCode::End), context), Some(Action::Last));
        assert_eq!(vim.resolve(char_key('g'), context), None);
        assert_eq!(vim.resolve(char_key('g'), context), Some(Action::First));
        assert_eq!(
            vim.resolve(
                KeyEvent::new(KeyCode::Char('g'), KeyModifiers::SHIFT),
                context
            ),
            Some(Action::Last)
        );
        for (alias, code, action) in [
            ('b', KeyCode::PageUp, Action::PageUp),
            ('f', KeyCode::PageDown, Action::PageDown),
        ] {
            assert_eq!(vim.resolve(key(code), context), Some(action));
            assert_eq!(
                vim.resolve(
                    KeyEvent::new(KeyCode::Char(alias), KeyModifiers::CONTROL),
                    context
                ),
                Some(action)
            );
        }
    }
}

#[test]
fn editor_help_only_advertises_vim_commands_in_normal_mode() {
    let mut input = Input::new(true);
    for mode in [Mode::Insert, Mode::Modeless] {
        let context = Context::Editor(mode);
        assert!(input.shortcuts(context).all(|row| row.vim.is_empty()));
        assert!(
            !input
                .shortcuts(context)
                .any(|row| row.action == Action::InsertMode)
        );
        assert_eq!(
            input.resolve(char_key('h'), context),
            Some(Action::InsertChar('h'))
        );
        assert_eq!(
            input.resolve(char_key('i'), context),
            Some(Action::InsertChar('i'))
        );
    }
    let normal = Context::Editor(Mode::Normal);
    assert_eq!(input.vim_label(normal, Action::Move(Direction::Left)), "h");
    assert_eq!(
        input.resolve(char_key('h'), normal),
        Some(Action::Move(Direction::Left))
    );
    assert_eq!(
        input.resolve(char_key('i'), normal),
        Some(Action::InsertMode)
    );
}

#[test]
fn pending_sequences_clear_on_context_focus_modal_and_setting_changes() {
    let mut input = Input::new(true);
    let context = Context::Config;
    let g = char_key('g');
    assert_eq!(input.resolve(g, context), None);
    assert_eq!(input.resolve(g, Context::FilePicker), None);
    input.clear(); // A different picker can use the same context.
    assert_eq!(input.resolve(g, Context::FilePicker), None);
    assert_eq!(
        input.resolve(char_key('j'), Context::FilePicker),
        Some(Action::Move(Direction::Down))
    );
    assert_eq!(input.resolve(g, Context::FilePicker), None);
    input.set_vim(false);
    input.set_vim(true);
    assert_eq!(input.resolve(g, context), None);
    let repeat =
        KeyEvent::new_with_kind(KeyCode::Char('g'), KeyModifiers::NONE, KeyEventKind::Repeat);
    assert_eq!(input.resolve(repeat, context), None);
    assert_eq!(input.resolve(g, context), None);
    let release = KeyEvent::new_with_kind(
        KeyCode::Char('g'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    );
    assert_eq!(input.resolve(release, context), None);
    assert_eq!(input.resolve(g, context), Some(Action::First));

    assert_eq!(input.resolve(g, context), None);
    let mut help = ShortcutHelp::default();
    for _ in 0..2 {
        assert_eq!(
            help.event(&mut input, &Event::Key(char_key('?')), context),
            Some(Outcome::Redraw)
        );
    }
    assert_eq!(input.resolve(g, context), None);
    assert_eq!(
        input.resolve(g, Context::Editor(Mode::Insert)),
        Some(Action::InsertChar('g'))
    );
}

#[test]
fn map_and_config_commands_respect_the_focused_widget() {
    let mut input = Input::new(true);
    let shifted_plus = KeyEvent::new(KeyCode::Char('+'), KeyModifiers::SHIFT);
    assert_eq!(
        input.resolve(shifted_plus, Context::Map),
        Some(Action::ZoomIn)
    );
    for (c, action) in [('+', Action::ZoomIn), ('-', Action::ZoomOut)] {
        let pad = KeyEvent::new_with_kind_and_state(
            KeyCode::Char(c),
            KeyModifiers::NONE,
            KeyEventKind::Press,
            KeyEventState::KEYPAD,
        );
        assert_eq!(input.resolve(pad, Context::Map), Some(action));
        assert_eq!(
            input.resolve(pad, Context::Editor(Mode::Insert)),
            Some(Action::InsertChar(c))
        );
        assert_eq!(input.resolve(pad, Context::Entries), None);
    }
    let pan = KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT);
    assert_eq!(
        input.resolve(pan, Context::Map),
        Some(Action::Pan(Direction::Left))
    );
    assert_eq!(input.resolve(pan, Context::Config), None);
    let f4 = key(KeyCode::F(4));
    assert_eq!(input.resolve(f4, Context::Map), None);
    input.set_config_available(true);
    assert_eq!(input.resolve(f4, Context::Map), Some(Action::Config));
    assert_eq!(input.key_label(Context::Map, Action::Config), "F4");
    assert_eq!(input.key_label(Context::Map, Action::ToggleEntries), "e");
    assert_eq!(input.key_label(Context::Map, Action::ToggleTree), "F2");
    assert_eq!(
        input.resolve(key(KeyCode::Tab), Context::Map),
        Some(Action::FocusNext)
    );
    for context in [Context::Map, Context::Tree, Context::Types] {
        assert_eq!(input.resolve(key(KeyCode::F(8)), context), None);
        assert_eq!(input.key_label(context, Action::FocusNext), "Tab");
        assert_eq!(input.key_label(context, Action::FocusPrevious), "Shift+Tab");
    }
    let ctrl_bracket = KeyEvent::new(KeyCode::Char('['), KeyModifiers::CONTROL);
    assert_eq!(
        input.resolve(ctrl_bracket, Context::Map),
        Some(Action::Parent)
    );
    assert_eq!(input.resolve(ctrl_bracket, Context::Tree), None);
    assert_eq!(
        input.resolve(ctrl_bracket, Context::Editor(Mode::Modeless)),
        None
    );
    assert_eq!(
        input.resolve(key(KeyCode::Tab), Context::Tree),
        Some(Action::FocusNext)
    );
    assert_eq!(
        input.resolve(key(KeyCode::BackTab), Context::Tree),
        Some(Action::FocusPrevious)
    );
    assert_eq!(
        input.resolve(key(KeyCode::Tab), Context::Types),
        Some(Action::FocusNext)
    );
    assert_eq!(
        input.resolve(char_key(' '), Context::Types),
        Some(Action::ToggleMark)
    );
    assert_eq!(
        input.resolve(key(KeyCode::Tab), Context::Editor(Mode::Modeless)),
        Some(Action::FocusNext)
    );
    assert_eq!(input.resolve(f4, Context::Editor(Mode::Modeless)), None);
    for (c, action) in [
        ('/', Action::Filter),
        ('c', Action::Create),
        ('e', Action::Edit),
        ('o', Action::Load),
        ('d', Action::Delete),
        ('s', Action::Save),
    ] {
        assert_eq!(input.resolve(char_key(c), Context::Config), Some(action));
        assert_eq!(
            input.resolve(char_key(c), Context::Editor(Mode::Modeless)),
            Some(Action::InsertChar(c))
        );
        assert_eq!(
            input.resolve(char_key(c), Context::ConfigReview),
            matches!(action, Action::Load | Action::Save).then_some(action),
        );
    }
    let delete_file = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert_eq!(
        input.resolve(delete_file, Context::Config),
        Some(Action::DeleteFile)
    );
    for context in [
        Context::Editor(Mode::Normal),
        Context::ConfigReview,
        Context::Help,
    ] {
        assert_eq!(input.resolve(delete_file, context), None);
    }
}

#[test]
fn pane_focus_sequences_use_shared_context_and_capabilities() {
    let mut input = Input::new(true);
    let prefix = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL);
    for (key, direction) in [
        ('h', Direction::Left),
        ('j', Direction::Down),
        ('k', Direction::Up),
        ('l', Direction::Right),
    ] {
        assert_eq!(input.resolve(prefix, Context::Tree), None);
        assert_eq!(
            input.resolve(char_key(key), Context::Tree),
            Some(Action::FocusPane(direction))
        );
    }
    assert_eq!(input.resolve(prefix, Context::Tree), None);
    assert_eq!(
        input.resolve(char_key('h'), Context::Map),
        Some(Action::Move(Direction::Left))
    );

    let f3 = key(KeyCode::F(3));
    assert_eq!(input.resolve(f3, Context::Map), None);
    input.set_types_available(true);
    assert_eq!(input.resolve(f3, Context::Map), Some(Action::ToggleTypes));
    assert_eq!(input.resolve(f3, Context::Editor(Mode::Insert)), None);
}

#[test]
fn tree_cleanup_keys_and_parent_dispatch_only_in_the_applicable_context() {
    for vim in [false, true] {
        let mut input = Input::new(vim);
        let delete = key(KeyCode::Delete);
        let permanent = KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL);
        let back = key(KeyCode::Backspace);
        assert_eq!(
            input.resolve(delete, Context::Tree),
            Some(Action::ReviewCleanup)
        );
        assert_eq!(
            input.resolve(permanent, Context::Tree),
            Some(Action::PermanentlyDeleteSelection)
        );
        assert_eq!(input.resolve(back, Context::Tree), Some(Action::Parent));
        let editor = Context::Editor(if vim { Mode::Insert } else { Mode::Modeless });
        assert_eq!(input.resolve(back, editor), Some(Action::Backspace));
        assert_eq!(input.resolve(delete, editor), Some(Action::DeleteForward));
        for context in [Context::CleanupConfirm, Context::Help] {
            for key in [delete, permanent, back] {
                assert_eq!(input.resolve(key, context), None);
            }
        }
        let repeat_enter =
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat);
        assert_eq!(input.resolve(repeat_enter, Context::CleanupConfirm), None);
        assert_eq!(
            input.resolve(key(KeyCode::Enter), Context::CleanupConfirm),
            Some(Action::Activate)
        );
    }
}

#[test]
fn modeless_and_vim_edits_keep_grapheme_boundaries_and_paste_data() {
    let mut editor = LineEditor::new("é 🧑‍💻 xyz".to_owned(), false);
    let mut input = Input::new(false);
    for (key, caret, text) in [
        (key(KeyCode::Home), 0, "é 🧑‍💻 xyz"),
        (key(KeyCode::Right), "é".len(), "é 🧑‍💻 xyz"),
        (key(KeyCode::Delete), "é".len(), "é🧑‍💻 xyz"),
        (key(KeyCode::Right), "é🧑‍💻".len(), "é🧑‍💻 xyz"),
        (key(KeyCode::Backspace), "é".len(), "é xyz"),
        (char_key('j'), "éj".len(), "éj xyz"),
    ] {
        assert!(editor.apply(input.resolve(key, Context::Editor(editor.mode())).unwrap()));
        assert_eq!((editor.caret(), editor.text()), (caret, text));
    }
    editor.set_vim(true);
    input.set_vim(true);
    assert_eq!(editor.mode(), Mode::Normal);
    assert_eq!(editor.caret(), "éj".len());
    for (event, mode) in [
        (char_key('w'), Mode::Normal),
        (char_key('b'), Mode::Normal),
        (char_key('a'), Mode::Insert),
        (char_key('g'), Mode::Insert),
        (char_key('g'), Mode::Insert),
        (char_key('l'), Mode::Insert),
        (key(KeyCode::Esc), Mode::Normal),
    ] {
        assert!(
            editor.apply(
                input
                    .resolve(event, Context::Editor(editor.mode()))
                    .unwrap()
            )
        );
        assert_eq!(editor.mode(), mode);
    }
    assert_eq!(editor.text(), "égglj xyz");
    assert_eq!(editor.caret(), "éggl".len());
    editor.set_vim(false);
    editor.paste("?\r\n-\t\u{1b}");
    assert_eq!(editor.text(), "éggl? - j xyz");
    editor.apply(Action::Last);
    editor.paste_literal(" [\r\n\t2]\u{1b}");
    assert_eq!(editor.text(), "éggl? - j xyz [\r\n\t2]");
}

#[test]
fn modal_preserves_unsaved_editor_and_passes_escape_to_the_view_after_close() {
    let mut input = Input::new(true);
    let mut editor = LineEditor::new("draft = false".to_owned(), true);
    let mut help = ShortcutHelp::default();
    assert!(editor.apply(Action::InsertMode));
    assert!(editor.apply(Action::First));
    let context = Context::Editor(Mode::Insert);
    let quote = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
    assert_eq!(help.event(&mut input, &quote, context), None);
    let Event::Key(quote) = quote else {
        unreachable!()
    };
    assert!(editor.apply(input.resolve(quote, context).unwrap()));
    let question = Event::Key(char_key('?'));
    assert_eq!(help.event(&mut input, &question, context), None);
    assert!(editor.apply(input.resolve(char_key('?'), context).unwrap()));
    assert_eq!((editor.text(), editor.caret()), ("?draft = false", 1));

    for close in [Event::Key(key(KeyCode::Esc)), question.clone()] {
        assert_eq!(
            help.event(&mut input, &question, context),
            Some(Outcome::Redraw)
        );
        for event in [
            Event::Key(char_key('q')),
            Event::Key(char_key('+')),
            Event::Key(char_key('j')),
            Event::Key(key(KeyCode::Enter)),
            Event::Paste("save?".to_owned()),
            Event::Resize(40, 12),
        ] {
            assert!(
                help.event(&mut input, &event, context).is_some(),
                "{event:?}"
            );
        }
        assert_eq!(
            help.event(&mut input, &close, context),
            Some(Outcome::Redraw)
        );
        assert_eq!(
            (editor.text(), editor.caret(), editor.mode()),
            ("?draft = false", 1, Mode::Insert)
        );
    }
    for _ in 0..2 {
        assert_eq!(
            help.event(&mut input, &Event::Key(key(KeyCode::Esc)), context),
            None
        );
    }
}

#[test]
fn help_pairs_bindings_by_action_and_scrolls_after_resize() {
    for vim in [false, true] {
        let mut input = Input::new(vim);
        let mut help = ShortcutHelp::default();
        let context = Context::Map;
        help.event(&mut input, &Event::Key(char_key('?')), context);
        let wide = Rect::new(0, 0, 120, 40);
        let mut buffer = Buffer::empty(wide);
        help.draw(wide, &mut buffer, Style::default(), &input, context);
        let text = buffer_text(&buffer);
        assert!(
            text.lines()
                .any(|line| line.contains("General") && line.contains("Navigation"))
        );
        assert!(
            text.lines()
                .any(|line| line.contains("Map") && line.contains("Help controls"))
        );
        assert!(text.contains("Toggle this shortcut help modal"));
        assert_eq!(text.contains("Vim"), vim);
        assert_eq!(
            text.lines().any(|line| {
                line.contains("Right")
                    && line.split_whitespace().any(|key| key == "l")
                    && line.contains("Move right")
            }),
            vim
        );
        let narrow = Rect::new(0, 0, 40, 12);
        help.event(&mut input, &Event::Resize(40, 12), context);
        let mut buffer = Buffer::empty(narrow);
        help.draw(narrow, &mut buffer, Style::default(), &input, context);
        let before = buffer_text(&buffer);
        assert!(before.contains("Keyboard shortcuts"));
        let event = Event::Key(if vim {
            char_key('G')
        } else {
            key(KeyCode::End)
        });
        assert_eq!(
            help.event(&mut input, &event, context),
            Some(Outcome::Redraw)
        );
        help.draw(narrow, &mut buffer, Style::default(), &input, context);
        let after = buffer_text(&buffer);
        assert_ne!(before, after);
        assert!(after.contains("Bottom of help"));
        assert!(after.lines().last().unwrap().contains("? / Esc Close help"));
    }
}
