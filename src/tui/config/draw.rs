use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    config::{Located, Origin},
    map::StyleRole::{self, Canvas, Error, Focus, Muted, Panel, Selection, Success, Text, Warning},
    tui::input::{KeyboardShortcutTextColorized, Mode},
};

use super::{Action, ConfigView, LineEditor, Picker, Screen};

pub(super) fn render(view: &mut ConfigView, frame: &mut Frame<'_>) {
    let area = frame.area();
    if area.is_empty() {
        return;
    }
    let palette = view.palette;
    let style = |role| palette.ratatui(role);
    let show_caret = !view.help.is_open();
    frame.render_widget(Block::new().style(style(Canvas)), area);
    let full = area.width >= 65;
    let header_height = if area.height >= 9 { 3 } else { 1 };
    let status_height = if area.height >= 12 { 3 } else { 1 };
    let [header, body, status, footer] = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Min(1),
        Constraint::Length(status_height),
        Constraint::Length(1),
    ])
    .areas(area);
    let title = match &view.screen {
        Screen::Browse | Screen::Filter(_) => "Config",
        Screen::Inspect(_) => "Config / Inspect setting",
        Screen::Form(form) if form.edit => "Config / Edit setting",
        Screen::Form(_) => "Config / Create setting or file",
        Screen::Picker(picker) if picker.save_as => "Config / Choose save target",
        Screen::Picker(_) => "Config / Load or reload",
        Screen::Switch { .. } => "Config / Unsaved changes",
        Screen::Review(_) => "Config / Review changes",
    };
    frame.render_widget(Block::new().style(style(Panel)), header);
    line(
        frame,
        header,
        0,
        title,
        style(Text).add_modifier(Modifier::BOLD),
    );
    if let Some(draft) = &view.draft {
        let change_count = draft.changes().len();
        let path = if draft.path() == draft.destination() {
            safe(&draft.path().display().to_string())
        } else {
            format!(
                "{} -> {}",
                safe(&draft.path().display().to_string()),
                safe(&draft.destination().display().to_string())
            )
        };
        let pending = if change_count == 0 {
            String::new()
        } else {
            format!("   |   {change_count} pending")
        };
        line(
            frame,
            header,
            1,
            format!("Target  {}{pending}", draft.scope().name()),
            style(Muted),
        );
        line(frame, header, 2, path, style(Text));
    }
    view.page = usize::from(body.height.saturating_sub(2).max(1));
    match &view.screen {
        Screen::Browse | Screen::Filter(_) => {
            let filter = if let Screen::Filter(editor) = &view.screen {
                Some(editor)
            } else {
                None
            };
            let [filter_area, table] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(body);
            if let Some(editor) = filter {
                field(frame, filter_area, "Filter  ", editor, show_caret, style);
            } else {
                line(
                    frame,
                    filter_area,
                    0,
                    format!(
                        "Filter  {}  |  {} of {} settings",
                        safe(&view.filter),
                        view.filtered().count(),
                        view.entries.len()
                    ),
                    style(Muted),
                );
            }
            list(view, frame, table, full);
        }
        Screen::Inspect(scroll) => {
            if let Some(entry) = view.selected() {
                let mut lines = vec![
                    Line::styled(entry.key.to_string(), style(Focus)),
                    Line::default(),
                ];
                for (label, value) in [
                    ("Effective", &entry.effective),
                    ("Selected file", &entry.local),
                    ("Merged TOML", &entry.saved),
                    ("Default", &entry.default),
                    ("Shadowed TOML", &entry.shadowed),
                ] {
                    lines.push(Line::styled(label, style(Muted)));
                    lines.push(Line::from(value.as_ref().map_or_else(
                        || "<unset>".into(),
                        |value| {
                            format!(
                                "{} ({}) · {}",
                                safe(&value.toml()),
                                value.kind().name(),
                                safe(&value.origin.to_string())
                            )
                        },
                    )));
                    lines.push(Line::default());
                }
                view.scroll_limit = wrapped(frame, body, lines, *scroll, style(Text));
            }
        }
        Screen::Form(form) => {
            let [keys, values, validation_area] = Layout::vertical([
                Constraint::Length(2),
                Constraint::Length(2),
                Constraint::Min(0),
            ])
            .areas(body);
            field(
                frame,
                keys,
                "Key    ",
                &form.key,
                show_caret && !form.value_focus,
                style,
            );
            field(
                frame,
                values,
                "Value  ",
                &form.value,
                show_caret && form.value_focus,
                style,
            );
            let validation = if form.file_allowed
                && form.key.text().is_empty()
                && form.value.text().is_empty()
            {
                Line::styled(
                    "Enter reviews creation of an empty file. Fill both fields to add a setting.",
                    style(Muted),
                )
            } else {
                match form.change().and_then(|change| {
                    let mut preview = view.draft.clone().expect("form opens with a draft");
                    preview.stage(change)
                }) {
                    Ok(()) => {
                        Line::styled("Valid change. Enter adds it to the draft.", style(Success))
                    }
                    Err(error) => Line::styled(safe(&error.to_string()), style(Warning)),
                }
            };
            wrapped(frame, validation_area, vec![validation], 0, style(Text));
        }
        Screen::Picker(picker) => picker_view(frame, body, picker, show_caret, style),
        Screen::Switch { draft, choice } => {
            line(
                frame,
                body,
                0,
                format!("Load {}", safe(&draft.path().display().to_string())),
                style(Text),
            );
            for (index, label) in [
                "Review and save current draft",
                "Discard current draft and load",
                "Cancel and keep working",
            ]
            .into_iter()
            .enumerate()
            {
                option(
                    frame,
                    body,
                    index as u16 + 2,
                    label,
                    *choice == index,
                    style,
                );
            }
        }
        Screen::Review(review) => {
            if let Some(draft) = review.alternate.as_deref().or(view.draft.as_ref()) {
                let mut lines = vec![
                    Line::styled("Write target", style(Muted)),
                    Line::styled(
                        safe(&draft.destination().display().to_string()),
                        style(Focus),
                    ),
                ];
                for row in draft.changes() {
                    let title = match row.change.key() {
                        Some(key) => format!("{} {key}", row.change.action()),
                        None => row.change.action().into(),
                    };
                    lines.push(Line::styled(title, style(Focus)));
                    if let Some(key) = row.change.key() {
                        let value = |value: &Option<Located>| {
                            value
                                .as_ref()
                                .map_or_else(|| "<unset>".into(), |value| safe(&value.toml()))
                        };
                        lines.push(Line::from(format!(
                            "  Local   {} -> {}",
                            value(&row.before),
                            value(&row.after)
                        )));
                        let effective = draft
                            .get(key)
                            .ok()
                            .flatten()
                            .and_then(|entry| entry.effective);
                        lines.push(Line::styled(
                            format!(
                                "  Result  {}{}",
                                value(&effective),
                                effective.as_ref().map_or_else(String::new, |value| format!(
                                    " · {}",
                                    safe(&value.origin.to_string())
                                ))
                            ),
                            style(Muted),
                        ));
                    } else if matches!(row.change, crate::config::Change::DeleteFile) {
                        lines.push(Line::styled(
                            "Enter confirms removal of this file.",
                            style(Warning),
                        ));
                    }
                }
                view.scroll_limit = wrapped(frame, body, lines, review.scroll, style(Text));
            }
        }
    }

    if let Some((error, notice)) = &view.notice {
        wrapped(
            frame,
            status,
            vec![Line::from(safe(notice))],
            0,
            if *error { style(Error) } else { style(Muted) },
        );
    }
    let context = view.context();
    let hint = |action| view.input.key_label(context, action);
    let vim_up = view
        .input
        .vim_label(context, Action::Move(crate::tui::Direction::Up));
    let vim_down = view
        .input
        .vim_label(context, Action::Move(crate::tui::Direction::Down));
    let movement = if !vim_up.is_empty() {
        format!("{vim_up}/{vim_down} ")
    } else {
        String::new()
    };
    let keys = match &view.screen {
        Screen::Browse if full => format!(
            "{movement}{} Inspect  {} Filter  {} Create  {} Edit  {} Delete  {} File  {} Review",
            hint(Action::Activate),
            hint(Action::Filter),
            hint(Action::Create),
            hint(Action::Edit),
            hint(Action::Delete),
            hint(Action::Load),
            hint(Action::Save),
        ),
        Screen::Browse => format!(
            "{} File  {} Review  {} Map",
            hint(Action::Load),
            hint(Action::Save),
            hint(Action::Escape)
        ),
        Screen::Review(_) => format!(
            "{} Save  {} Target  {} Draft",
            hint(Action::Activate),
            hint(Action::Load),
            hint(Action::Escape)
        ),
        Screen::Form(_) => format!(
            "{} Stage  {} Field  {} Cancel",
            hint(Action::Activate),
            hint(Action::FocusNext),
            hint(Action::Escape)
        ),
        Screen::Filter(_) => format!(
            "{} Filter  {} Cancel",
            hint(Action::Activate),
            hint(Action::Escape)
        ),
        _ => format!(
            "{} Select  {} Back",
            hint(Action::Activate),
            hint(Action::Escape)
        ),
    };
    let [left, right] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(if full { 8 } else { 2 }),
    ])
    .areas(footer);
    frame.render_widget(
        Paragraph::new(keys.colorize_shortcuts(&view.input, context, palette.shortcut_ratatui()))
            .style(style(Panel)),
        left,
    );
    frame.render_widget(
        Paragraph::new((if full { "? Help" } else { "?" }).colorize_shortcuts(
            &view.input,
            context,
            palette.shortcut_ratatui(),
        ))
        .style(style(Panel)),
        right,
    );
    view.help.set_key_style(palette.shortcut_ratatui());
    view.help
        .draw(area, frame.buffer_mut(), style(Panel), &view.input, context);
}

fn picker_view(
    frame: &mut Frame<'_>,
    area: Rect,
    picker: &Picker,
    show_caret: bool,
    style: impl Fn(StyleRole) -> Style + Copy,
) {
    if let Some(path) = &picker.path {
        field(frame, area, "Path  ", path, show_caret, style);
        return;
    }
    for (index, label) in ["User", "System", "Repository", "Path…"]
        .into_iter()
        .enumerate()
    {
        option(
            frame,
            area,
            index as u16,
            label,
            picker.focus == index,
            style,
        );
    }
}

fn option(
    frame: &mut Frame<'_>,
    area: Rect,
    row: u16,
    label: &str,
    active: bool,
    style: impl Fn(StyleRole) -> Style,
) {
    line(
        frame,
        area,
        row,
        format!("{} {label}", if active { ">" } else { " " }),
        style(if active { Selection } else { Text }),
    );
}

fn list(view: &ConfigView, frame: &mut Frame<'_>, area: Rect, full: bool) {
    let style = |role| view.palette.ratatui(role);
    let columns = |row| {
        Layout::horizontal([
            Constraint::Percentage(49),
            Constraint::Percentage(31),
            Constraint::Percentage(20),
        ])
        .areas::<3>(row)
    };
    let [header, rows] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    if full {
        for (col, text) in columns(header)
            .into_iter()
            .zip(["  Key", "Effective value", "Origin"])
        {
            line(frame, col, 0, text, style(Muted));
        }
    } else {
        line(frame, header, 0, "Key  |  effective value", style(Muted));
    }
    let limit = usize::from(rows.height);
    let offset = view.focus.saturating_sub(limit.saturating_sub(1));
    for (index, entry) in view.filtered().enumerate().skip(offset).take(limit) {
        let row = Rect::new(rows.x, rows.y + (index - offset) as u16, rows.width, 1);
        let focused = index == view.focus;
        let row_style = style(if focused { Selection } else { Text });
        let key = format!("{} {}", if focused { ">" } else { " " }, entry.key);
        let value = entry
            .effective
            .as_ref()
            .map_or_else(|| "<unset>".into(), |value| safe(&value.toml()));
        frame.render_widget(Block::new().style(row_style), row);
        if full {
            let origin = entry
                .effective
                .as_ref()
                .map_or("", |value| short_origin(&value.origin));
            for (col, text) in columns(row).into_iter().zip([key.as_str(), &value, origin]) {
                line(frame, col, 0, text, row_style);
            }
        } else {
            line(frame, row, 0, format!("{key}  {value}"), row_style);
        }
    }
    if view.filtered().next().is_none() {
        line(frame, rows, 0, "No matching settings", style(Muted));
    }
}

fn short_origin(origin: &Origin) -> &str {
    match origin {
        Origin::File(scope, _) => scope.name(),
        Origin::Default => "default",
        Origin::Personal => "personal profile",
        Origin::Environment | Origin::EnvironmentVar(_) => "environment",
        Origin::Dotenv(_) | Origin::DotenvVar(_, _) => "dotenv",
        Origin::CommandLine => "command line",
        Origin::Merged => "merged",
    }
}

fn field(
    frame: &mut Frame<'_>,
    area: Rect,
    label: &str,
    editor: &LineEditor,
    active: bool,
    style: impl Fn(StyleRole) -> Style,
) {
    if area.is_empty() {
        return;
    }
    let mode = match editor.mode() {
        Mode::Normal => " NORMAL",
        Mode::Insert => " INSERT",
        Mode::Modeless => "",
    };
    let mode_width = if usize::from(area.width) > label.len() + mode.len() + 3 {
        mode.len()
    } else {
        0
    };
    let available = usize::from(area.width).saturating_sub(label.len() + mode_width);
    let prior = safe(&editor.text()[..editor.caret()]);
    let after = safe(&editor.text()[editor.caret()..]);
    let mut display_width = 0;
    let mut start = prior.len();
    for (index, grapheme) in prior.grapheme_indices(true).rev() {
        display_width += grapheme.width();
        if display_width >= available {
            break;
        }
        start = index;
    }
    let label_style = style(if active { Focus } else { Muted });
    let content = Line::from(vec![
        Span::styled(label, label_style),
        Span::styled(format!("{}{}", &prior[start..], after), style(Text)),
    ]);
    frame.render_widget(Paragraph::new(content), area);
    if mode_width > 0 {
        let mode_area = Rect::new(
            area.right() - mode_width as u16,
            area.y,
            mode_width as u16,
            1,
        );
        line(frame, mode_area, 0, mode, label_style);
    }
    if active && available > 0 {
        let caret = (label.len() + prior[start..].width()) as u16;
        frame.set_cursor_position((area.x + caret, area.y));
    }
}

fn line(frame: &mut Frame<'_>, area: Rect, row: u16, text: impl Into<String>, style: Style) {
    if row < area.height && area.width > 0 {
        frame.render_widget(
            Paragraph::new(text.into()).style(style),
            Rect::new(area.x, area.y + row, area.width, 1),
        );
    }
}

fn wrapped(
    frame: &mut Frame<'_>,
    area: Rect,
    text: Vec<Line<'_>>,
    scroll: usize,
    style: Style,
) -> usize {
    if area.is_empty() {
        return 0;
    }
    let paragraph = Paragraph::new(text).wrap(Wrap { trim: false }).style(style);
    // Clamp home/end/page scrolling to the last complete viewport.
    let rows = paragraph.line_count(area.width);
    let limit = rows
        .saturating_sub(area.height.into())
        .min(usize::from(u16::MAX));
    let offset = scroll.min(limit);
    frame.render_widget(paragraph.scroll((offset as u16, 0)), area);
    limit
}

fn safe(text: &str) -> String {
    let mut out = String::new();
    for character in text.chars() {
        if character.is_control() {
            out.extend(character.escape_default());
        } else {
            out.push(character);
        }
    }
    out
}
