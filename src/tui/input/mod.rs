//! Shared keyboard bindings, modal help, and single-line editing.

mod editor;
mod help;
mod shortcut_text;

pub use editor::LineEditor;
pub use help::ShortcutHelp;
pub use shortcut_text::KeyboardShortcutTextColorized;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::Direction;
use Direction::{Down, Left, Right, Up};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Modeless,
    Normal,
    Insert,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Context {
    Map,
    Tree,
    Types,
    UnresolvedTypes,
    CleanupReview,
    IndexedCleanupReview,
    CleanupConfirm,
    CleanupProgress,
    CleanupApplying,
    CleanupResults,
    IndexedCleanupResults,
    Entries,
    Details,
    Search,
    Cleanup,
    Volumes,
    Config,
    ConfigReview,
    FilePicker,
    Editor(Mode),
    Help,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Move(Direction),
    First,
    Last,
    PageUp,
    PageDown,
    FocusNext,
    FocusPrevious,
    Activate,
    PromoteRoot,
    Escape,
    Quit,
    ToggleHelp,
    ToggleEntries,
    ToggleTree,
    ToggleTypes,
    ManageUnavailableMarks,
    FocusPane(Direction),
    ExpandTree,
    CollapseTree,
    SortPane,
    NextMatch,
    PreviousMatch,
    ClearQuery,
    ToggleMark,
    ClearUnresolvedTypeMarks,
    ReviewCleanup,
    EditSelectedFile,
    OpenNative,
    PermanentlyDeleteSelection,
    ChooseYes,
    ChooseNo,
    ToggleConfirmation,
    ToggleAge,
    Details,
    Parent,
    HistoryBack,
    HistoryForward,
    PreviousRoot,
    NextRoot,
    Pan(Direction),
    ZoomIn,
    ZoomOut,
    Config,
    Filter,
    OpenSearch,
    OpenCandidates,
    OpenVolumes,
    SwitchCandidates,
    ChoosePermanent,
    ChooseTrash,
    Create,
    Edit,
    Delete,
    DeleteFile,
    Load,
    Save,
    WordLeft,
    WordRight,
    Backspace,
    DeleteForward,
    InsertMode,
    AppendMode,
    QuoteNext,
    PasteClipboard,
    InsertChar(char),
}

use Action::*;
use Context::Editor;
use KeyCode::{BackTab, Char, End, Enter, Esc, Home, Tab};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Global,
    Help,
    Navigation,
    Map,
    Config,
    Editor,
}

impl Group {
    pub fn label(self) -> &'static str {
        match self {
            Self::Global => "General",
            Self::Help => "Help controls",
            Self::Navigation => "Navigation",
            Self::Map => "Map",
            Self::Config => "Config",
            Self::Editor => "Text editor",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key(KeyCode, KeyModifiers);

impl Key {
    fn matches(self, event: KeyEvent) -> bool {
        self.0 == event.code && self.1 == event.modifiers
    }
}

const fn key(code: KeyCode) -> Key {
    Key(code, KeyModifiers::NONE)
}

const fn ctrl(code: KeyCode) -> Key {
    Key(code, KeyModifiers::CONTROL)
}

const fn shift(code: KeyCode) -> Key {
    Key(code, KeyModifiers::SHIFT)
}

struct Keys {
    label: &'static str,
    alternatives: &'static [Key],
}

impl Keys {
    fn matches(&self, event: KeyEvent) -> bool {
        self.alternatives.iter().any(|key| key.matches(event))
    }
}

struct Binding {
    action: Action,
    label: &'static str,
    regular: Keys,
    vim: Keys,
    sequence: Option<[Key; 2]>,
}

macro_rules! binding {
    ($action:expr, $label:literal, $regular:literal => [$($key:expr),*] $(, $vim:literal => [$($alias:expr),*])?) => {
        Binding {
            action: $action,
            label: $label,
            regular: Keys { label: $regular, alternatives: &[$($key),*] },
            vim: Keys { label: concat!($($vim)?), alternatives: &[$($($alias),*)?] },
            sequence: None,
        }
    };
}

const TOGGLE_HELP: Binding =
    binding!(ToggleHelp, "Toggle this shortcut help modal", "?" => [key(Char('?'))]);
const ESCAPE: Binding = binding!(Escape, "Back / close", "Esc" => [key(Esc)]);
const LEAVE_INSERT: Binding = binding!(Escape, "Return to normal mode", "Esc" => [key(Esc)]);
const ACTIVATE: Binding = binding!(Activate, "Open / select", "Enter" => [key(Enter)]);
const PROMOTE_ROOT: Binding =
    binding!(PromoteRoot, "Use directory as browse root", "Shift+Enter" => [shift(Enter)]);
const FOCUS_NEXT: Binding = binding!(FocusNext, "Next field", "Tab" => [key(Tab)]);
const FOCUS_PREVIOUS: Binding =
    binding!(FocusPrevious, "Previous field", "Shift+Tab" => [shift(BackTab)]);
const SEARCH_JUMP: Binding =
    binding!(Activate, "Open selected path in map", "Enter" => [key(Enter)]);
const SEARCH_EDIT: Binding = binding!(Filter, "Edit query and filters", "/" => [key(Char('/'))]);
const OPEN_SEARCH: Binding = binding!(OpenSearch, "Open indexed search", "/" => [key(Char('/'))]);
const OPEN_CANDIDATES: Binding =
    binding!(OpenCandidates, "Open cleanup candidates", "F5" => [key(KeyCode::F(5))]);
const OPEN_VOLUMES: Binding =
    binding!(OpenVolumes, "Inspect volumes", "F7" => [key(KeyCode::F(7))]);
const FLAG: Binding = binding!(ToggleMark, "Toggle path flag", "Space" => [key(Char(' '))]);
const REVIEW: Binding = binding!(ReviewCleanup, "Review flagged paths for Trash", "Delete" => [key(KeyCode::Delete)], "D" => [key(Char('D'))]);
const CANDIDATE_ACTIONS: &[Binding] = &[
    FLAG,
    REVIEW,
    OPEN_VOLUMES,
    binding!(SwitchCandidates, "Switch filesystem / Docker candidates", "F6" => [key(KeyCode::F(6))]),
];
const MOVE_UP: Binding =
    binding!(Move(Up), "Move up", "Up" => [key(KeyCode::Up)], "k" => [key(Char('k'))]);
const MOVE_DOWN: Binding =
    binding!(Move(Down), "Move down", "Down" => [key(KeyCode::Down)], "j" => [key(Char('j'))]);
const MOVE_LEFT: Binding =
    binding!(Move(Left), "Move left", "Left" => [key(KeyCode::Left)], "h" => [key(Char('h'))]);
const MOVE_RIGHT: Binding =
    binding!(Move(Right), "Move right", "Right" => [key(KeyCode::Right)], "l" => [key(Char('l'))]);
const FIRST: Binding = Binding {
    sequence: Some([key(Char('g')), key(Char('g'))]),
    ..binding!(First, "First", "Home" => [key(Home)], "gg" => [])
};
const LAST: Binding = binding!(Last, "Last", "End" => [key(End)], "G" => [key(Char('G'))]);
const PAGE_UP: Binding =
    binding!(PageUp, "Page up", "PgUp" => [key(KeyCode::PageUp)], "Ctrl+B" => [ctrl(Char('b'))]);
const PAGE_DOWN: Binding = binding!(PageDown, "Page down", "PgDn" => [key(KeyCode::PageDown)], "Ctrl+F" => [ctrl(Char('f'))]);
const DETAILS: Binding = binding!(Details, "Inspect details", "d" => [key(Char('d'))]);
const ENTRIES: Binding = binding!(ToggleEntries, "Toggle entry list", "e" => [key(Char('e'))]);
const CONFIG_ROUTE: Binding = binding!(Config, "Open Config", "F4" => [key(KeyCode::F(4))]);
const EDIT_SELECTED: Binding =
    binding!(EditSelectedFile, "Edit selected local file", "Ctrl+Enter" => [ctrl(Enter)]);
const OPEN_NATIVE: Binding = binding!(OpenNative, "Open selected local path on desktop", "Ctrl+Shift+Enter" =>
    [Key(Enter, KeyModifiers::CONTROL.union(KeyModifiers::SHIFT))]);
const REVIEW_MARKS: Binding = binding!(ReviewCleanup, "Review selection for Trash", "Delete" => [key(KeyCode::Delete)], "D" => [key(Char('D'))]);
const REVIEW_PERMANENT: Binding = binding!(PermanentlyDeleteSelection, "Review permanent deletion", "Ctrl+Delete" => [ctrl(KeyCode::Delete)]);
const PANELS: &[Binding] = &[
    binding!(ToggleTree, "Toggle filesystem tree", "F2" => [key(KeyCode::F(2))]),
    binding!(ToggleTypes, "Toggle file types", "F3" => [key(KeyCode::F(3))]),
    binding!(FocusNext, "Focus next pane", "Tab" => [key(Tab)]),
    binding!(FocusPrevious, "Focus previous pane", "Shift+Tab" => [shift(BackTab), shift(Tab)]),
    Binding {
        sequence: Some([ctrl(Char('w')), key(Char('h'))]),
        ..binding!(FocusPane(Left), "Focus pane left", "" => [], "Ctrl+W h" => [])
    },
    Binding {
        sequence: Some([ctrl(Char('w')), key(Char('j'))]),
        ..binding!(FocusPane(Down), "Focus pane below", "" => [], "Ctrl+W j" => [])
    },
    Binding {
        sequence: Some([ctrl(Char('w')), key(Char('k'))]),
        ..binding!(FocusPane(Up), "Focus pane above", "" => [], "Ctrl+W k" => [])
    },
    Binding {
        sequence: Some([ctrl(Char('w')), key(Char('l'))]),
        ..binding!(FocusPane(Right), "Focus pane right", "" => [], "Ctrl+W l" => [])
    },
];
const SORT: Binding = binding!(SortPane, "Cycle sort order", "s" => [key(Char('s'))]);
const PANE_ACTIONS: &[Binding] = &[
    SORT,
    binding!(Filter, "Edit pane search", "/" => [key(Char('/'))]),
    binding!(ClearQuery, "Clear pane search", "c" => [key(Char('c'))]),
    binding!(NextMatch, "Next search match", "n" => [key(Char('n'))]),
    binding!(PreviousMatch, "Previous search match", "N" => [key(Char('N'))]),
    REVIEW_MARKS,
    REVIEW_PERMANENT,
    DETAILS,
];
const TREE: &[Binding] = &[
    PROMOTE_ROOT,
    binding!(ToggleMark, "Toggle cleanup mark", "Space" => [key(Char(' '))]),
    binding!(Activate, "Expand or collapse directory", "Enter" => [key(Enter)]),
    binding!(Parent, "Select parent row", "Backspace" => [key(KeyCode::Backspace)]),
    binding!(ExpandTree, "Expand directory recursively", "*" => [key(Char('*'))]),
    binding!(CollapseTree, "Collapse directory recursively", "_" => [key(Char('_'))]),
    ENTRIES,
];
const TYPE_ACTIONS: &[Binding] = &[
    ACTIVATE,
    binding!(ToggleMark, "Toggle cleanup mark", "Space" => [key(Char(' '))]),
    binding!(ClearUnresolvedTypeMarks, "Clear unresolved type marks", "U" => [key(Char('U'))]),
];
const CLEANUP_PREVIEW: &[Binding] = &[
    SORT,
    binding!(Activate, "Continue to confirmation", "Enter" => [key(Enter)]),
    binding!(ChoosePermanent, "Choose permanent deletion", "p" => [key(Char('p'))]),
    binding!(ChooseTrash, "Choose Trash", "t" => [key(Char('t'))]),
];
const INDEXED_REVIEW: &[Binding] = &[
    SORT,
    binding!(FocusNext, "Switch filesystem / Docker", "Tab" => [key(Tab)]),
    binding!(Activate, "Continue to confirmation", "Enter" => [key(Enter)]),
    binding!(ChoosePermanent, "Choose permanent deletion", "p" => [key(Char('p'))]),
    binding!(ChooseTrash, "Choose Trash", "t" => [key(Char('t'))]),
    binding!(Details, "Inspect selected members", "i" => [key(Char('i'))]),
    binding!(Parent, "Return to targets", "Backspace" => [key(KeyCode::Backspace)]),
];
const INDEXED_RESULTS: &[Binding] = &[
    binding!(FocusNext, "Switch filesystem / Docker", "Tab" => [key(Tab)]),
    binding!(Details, "Inspect selected names", "i / Enter" => [key(Char('i')), key(Enter)]),
    binding!(Parent, "Return to results", "Backspace" => [key(KeyCode::Backspace)]),
];
const CLEANUP_CONFIRM: &[Binding] = &[
    SORT,
    binding!(Activate, "Confirm selected choice", "Enter" => [key(Enter)]),
    binding!(ChooseYes, "Select Yes", "y / Left" => [key(Char('y')), key(KeyCode::Left)]),
    binding!(ChooseNo, "Select No", "n / Right" => [key(Char('n')), key(KeyCode::Right)]),
    binding!(ToggleConfirmation, "Switch Yes / No", "Tab" => [key(Tab)]),
];
const ROOTS: &[Binding] = &[
    binding!(PreviousRoot, "Previous scan root", "[" => [key(Char('['))]),
    binding!(NextRoot, "Next scan root", "]" => [key(Char(']'))]),
];
const UNRESOLVED_TYPES: &[Binding] = &[
    binding!(ToggleMark, "Remove unavailable mark", "Space" => [key(Char(' '))]),
    binding!(ToggleTypes, "Close unavailable marks", "F3" => [key(KeyCode::F(3))]),
];
const MAP: &[Binding] = &[
    binding!(ManageUnavailableMarks, "Manage path and unavailable type marks", "Ctrl+F3" => [ctrl(KeyCode::F(3))]),
    binding!(ZoomIn, "Zoom in", "+" => [key(Char('+')), key(Char('='))]),
    binding!(ZoomOut, "Zoom out", "-" => [key(Char('-'))]),
    binding!(Pan(Left), "Pan left", "Shift+Left" => [shift(KeyCode::Left)]),
    binding!(Pan(Right), "Pan right", "Shift+Right" => [shift(KeyCode::Right)]),
    binding!(Pan(Up), "Pan up", "Shift+Up" => [shift(KeyCode::Up)]),
    binding!(Pan(Down), "Pan down", "Shift+Down" => [shift(KeyCode::Down)]),
    binding!(Parent, "Previous map page", "Backspace / Ctrl+[" => [key(KeyCode::Backspace), ctrl(Char('[')), ctrl(KeyCode::Esc)]),
    // Crossterm decodes the legacy Ctrl+] byte (GS) as Ctrl+5 on Unix.
    binding!(HistoryForward, "Next map page", "Ctrl+]" => [ctrl(Char(']')), ctrl(Char('5'))]),
    binding!(ToggleAge, "Switch modification / birth-time texture", "a" => [key(Char('a'))]),
    binding!(ToggleMark, "Toggle mark on map tile", "Space" => [key(Char(' '))]),
    REVIEW_MARKS,
    PROMOTE_ROOT,
    REVIEW_PERMANENT,
    DETAILS,
    ENTRIES,
];
const NAVIGATION: &[Binding] = &[MOVE_LEFT, MOVE_RIGHT, MOVE_UP, MOVE_DOWN, ACTIVATE];
const SCROLL: &[Binding] = &[FIRST, LAST, PAGE_UP, PAGE_DOWN];
const GLOBAL: &[Binding] = &[TOGGLE_HELP, ESCAPE];
const QUIT: &[Binding] =
    &[binding!(Quit, "Quit", "q / Ctrl+C" => [key(Char('q')), ctrl(Char('c'))])];
const CONFIG: &[Binding] = &[
    binding!(Filter, "Filter settings", "/" => [key(Char('/'))]),
    binding!(Create, "Create", "c" => [key(Char('c'))]),
    binding!(Edit, "Edit value", "e" => [key(Char('e'))]),
    binding!(Delete, "Delete setting", "d" => [key(Char('d')), key(KeyCode::Delete)]),
    binding!(DeleteFile, "Review file removal", "Ctrl+D" => [ctrl(Char('d'))]),
    binding!(Load, "Choose file", "o" => [key(Char('o'))]),
    binding!(Save, "Review / save", "s" => [key(Char('s'))]),
];
const CONFIG_REVIEW: &[Binding] = &[
    binding!(Load, "Choose file", "o" => [key(Char('o'))]),
    binding!(Save, "Save changes", "s" => [key(Char('s'))]),
];
const EDITOR: &[Binding] = &[
    binding!(Move(Left), "Caret left", "Left" => [key(KeyCode::Left)], "h" => [key(Char('h'))]),
    binding!(Move(Right), "Caret right", "Right" => [key(KeyCode::Right)], "l" => [key(Char('l'))]),
    binding!(First, "Start of line", "Home" => [key(Home)], "0" => [key(Char('0'))]),
    binding!(Last, "End of line", "End" => [key(End)], "$" => [key(Char('$'))]),
    binding!(WordLeft, "Previous word", "Ctrl+Left" => [ctrl(KeyCode::Left)], "b" => [key(Char('b'))]),
    binding!(WordRight, "Next word", "Ctrl+Right" => [ctrl(KeyCode::Right)], "w" => [key(Char('w'))]),
    binding!(Backspace, "Delete before caret", "Backspace" => [key(KeyCode::Backspace)]),
    binding!(DeleteForward, "Delete at caret", "Delete" => [key(KeyCode::Delete)], "x" => [key(Char('x'))]),
    binding!(QuoteNext, "Quote next character (such as ?)", "Ctrl+Q" => [ctrl(Char('q'))]),
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    binding!(PasteClipboard, "Paste text from the clipboard", "Ctrl+V / Ctrl+Y" => [ctrl(Char('v')), ctrl(Char('y'))]),
    ACTIVATE,
    FOCUS_NEXT,
    FOCUS_PREVIOUS,
];
const CHANGE_MODE: &[Binding] = &[
    binding!(InsertMode, "Enter insert mode", "" => [], "i" => [key(Char('i'))]),
    binding!(AppendMode, "Insert after caret", "" => [], "a" => [key(Char('a'))]),
];
const CLOSE_LIST: Binding =
    binding!(Parent, "Close list", "Backspace" => [key(KeyCode::Backspace)]);
const CLOSE_DETAILS: Binding = binding!(Details, "Close details", "d / Backspace" => [key(Char('d')), key(KeyCode::Backspace)]);

fn bindings(context: Context, vim: bool) -> impl Iterator<Item = (Group, &'static Binding)> {
    use Context::*;
    let groups: &[(Group, &[Binding])] = match context {
        Map => &[
            (Group::Global, QUIT),
            (Group::Global, &[CONFIG_ROUTE]),
            (Group::Navigation, NAVIGATION),
            (Group::Navigation, &[PAGE_UP, PAGE_DOWN]),
            (Group::Map, MAP),
            (Group::Map, &[EDIT_SELECTED, OPEN_NATIVE]),
            (Group::Map, ROOTS),
            (Group::Navigation, PANELS),
            (Group::Global, &[OPEN_SEARCH, OPEN_CANDIDATES, OPEN_VOLUMES]),
        ],
        Tree | Types => &[
            (Group::Global, QUIT),
            (Group::Global, &[CONFIG_ROUTE]),
            (
                Group::Navigation,
                &[MOVE_LEFT, MOVE_RIGHT, MOVE_UP, MOVE_DOWN],
            ),
            (Group::Navigation, SCROLL),
            (Group::Navigation, PANELS),
            (Group::Map, PANE_ACTIONS),
            (Group::Global, &[OPEN_CANDIDATES, OPEN_VOLUMES]),
        ],
        UnresolvedTypes => &[
            (
                Group::Navigation,
                &[MOVE_LEFT, MOVE_RIGHT, MOVE_UP, MOVE_DOWN],
            ),
            (Group::Navigation, SCROLL),
            (Group::Map, UNRESOLVED_TYPES),
        ],
        CleanupReview => &[
            (Group::Navigation, &[MOVE_UP, MOVE_DOWN]),
            (Group::Navigation, SCROLL),
            (Group::Map, CLEANUP_PREVIEW),
        ],
        IndexedCleanupReview => &[
            (
                Group::Navigation,
                &[MOVE_UP, MOVE_DOWN, MOVE_LEFT, MOVE_RIGHT],
            ),
            (Group::Navigation, SCROLL),
            (Group::Map, INDEXED_REVIEW),
        ],
        CleanupProgress | CleanupApplying => &[],
        CleanupResults => &[
            (Group::Navigation, &[MOVE_UP, MOVE_DOWN]),
            (Group::Navigation, SCROLL),
        ],
        IndexedCleanupResults => &[
            (
                Group::Navigation,
                &[MOVE_UP, MOVE_DOWN, MOVE_LEFT, MOVE_RIGHT],
            ),
            (Group::Navigation, SCROLL),
            (Group::Map, INDEXED_RESULTS),
        ],
        CleanupConfirm => &[
            (Group::Navigation, &[MOVE_UP, MOVE_DOWN]),
            (Group::Navigation, SCROLL),
            (Group::Map, CLEANUP_CONFIRM),
        ],
        Entries => &[
            (Group::Global, QUIT),
            (Group::Global, &[CONFIG_ROUTE]),
            (Group::Navigation, &[MOVE_UP, MOVE_DOWN, ACTIVATE]),
            (Group::Navigation, SCROLL),
            (Group::Map, &[ENTRIES, DETAILS, REVIEW_PERMANENT]),
            (Group::Map, &[SORT]),
            (Group::Map, &[CLOSE_LIST, EDIT_SELECTED, OPEN_NATIVE]),
            (
                Group::Global,
                &[OPEN_SEARCH, OPEN_CANDIDATES, OPEN_VOLUMES, FLAG, REVIEW],
            ),
            (Group::Map, ROOTS),
        ],
        Details => &[
            (Group::Navigation, &[MOVE_UP, MOVE_DOWN, CLOSE_DETAILS]),
            (Group::Navigation, SCROLL),
        ],
        Help => &[
            (Group::Navigation, &[MOVE_UP, MOVE_DOWN]),
            (Group::Navigation, SCROLL),
        ],
        Volumes => &[
            (Group::Global, QUIT),
            (Group::Navigation, &[MOVE_UP, MOVE_DOWN]),
            (Group::Navigation, SCROLL),
        ],
        Search => &[
            (Group::Global, QUIT),
            (
                Group::Navigation,
                &[MOVE_UP, MOVE_DOWN, MOVE_LEFT, MOVE_RIGHT],
            ),
            (
                Group::Navigation,
                &[
                    FOCUS_NEXT,
                    FOCUS_PREVIOUS,
                    FIRST,
                    LAST,
                    PAGE_UP,
                    PAGE_DOWN,
                    SEARCH_JUMP,
                    SEARCH_EDIT,
                    FLAG,
                    REVIEW,
                ],
            ),
        ],
        Cleanup => &[
            (Group::Global, QUIT),
            (Group::Navigation, NAVIGATION),
            (Group::Navigation, SCROLL),
            (Group::Global, CANDIDATE_ACTIONS),
        ],
        Context::Config | ConfigReview | FilePicker => &[
            (Group::Navigation, NAVIGATION),
            (Group::Navigation, SCROLL),
            (Group::Navigation, &[FOCUS_NEXT, FOCUS_PREVIOUS]),
        ],
        Editor(_) => &[(Group::Editor, EDITOR)],
    };
    let global = match context {
        Editor(Mode::Insert) => &[TOGGLE_HELP, LEAVE_INSERT][..],
        CleanupApplying => &[TOGGLE_HELP][..],
        _ => GLOBAL,
    };
    std::iter::once((Group::Global, global))
        .chain(groups.iter().copied())
        .chain((context == Context::Config).then_some((Group::Config, CONFIG)))
        .chain((context == Tree).then_some((Group::Map, &[EDIT_SELECTED, OPEN_NATIVE][..])))
        .chain((context == ConfigReview).then_some((Group::Config, CONFIG_REVIEW)))
        .chain((context == Tree).then_some((Group::Map, TREE)))
        .chain((context == Types).then_some((Group::Map, TYPE_ACTIONS)))
        .chain((vim && context == Editor(Mode::Normal)).then_some((Group::Editor, CHANGE_MODE)))
        .flat_map(|(group, rows)| rows.iter().map(move |row| (group, row)))
}

#[derive(Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub group: Group,
    pub action: Action,
    pub key: &'static str,
    pub vim: &'static str,
    pub label: &'static str,
}

/// The same registry supplies dispatch, contextual help and footer hints.
#[derive(Default)]
pub struct Input {
    vim: bool,
    context: Option<Context>,
    pending: Option<Key>,
    quote_next: bool,
    config: bool,
    types: bool,
    workspace: bool,
    indexed: bool,
    multiple_roots: bool,
    pages: bool,
}

impl Input {
    pub fn new(vim: bool) -> Self {
        Self {
            vim,
            ..Self::default()
        }
    }

    pub fn vim(&self) -> bool {
        self.vim
    }

    pub fn set_vim(&mut self, enabled: bool) {
        if self.vim != enabled {
            self.clear();
            self.vim = enabled;
        }
    }

    pub fn set_config_available(&mut self, available: bool) {
        self.config = available;
    }

    pub fn set_types_available(&mut self, available: bool) {
        self.types = available;
    }

    pub(super) fn set_workspace_available(&mut self, available: bool, indexed: bool) {
        self.workspace = available;
        self.indexed = indexed;
    }

    pub(super) fn workspace_available(&self) -> bool {
        self.workspace
    }

    pub(super) fn set_pages_available(&mut self, available: bool) {
        self.pages = available;
    }

    pub(super) fn map_page_action(&self, event: KeyEvent) -> Option<Action> {
        if !self.pages {
            return None;
        }
        let event = normalize(event)?;
        [PAGE_UP, PAGE_DOWN]
            .into_iter()
            .find(|row| row.regular.matches(event) || self.vim && row.vim.matches(event))
            .map(|row| row.action)
    }

    pub(super) fn map_history_action(&self, event: KeyEvent) -> Option<Action> {
        if !self.pages {
            return None;
        }
        let event = normalize(event)?;
        self.bindings(Context::Map)
            .find(|(_, row)| {
                matches!(row.action, Parent | HistoryBack | HistoryForward)
                    && (row.regular.matches(event) || self.vim && row.vim.matches(event))
            })
            .map(|(_, row)| row.action)
    }

    pub(super) fn root_action(&self, context: Context, event: KeyEvent) -> Option<Action> {
        if !self.multiple_roots {
            return None;
        }
        let event = normalize(event)?;
        self.bindings(context)
            .find(|(_, row)| {
                matches!(row.action, PreviousRoot | NextRoot)
                    && (row.regular.matches(event) || self.vim && row.vim.matches(event))
            })
            .map(|(_, row)| row.action)
    }

    pub(super) fn unavailable_marks_action(&self, event: KeyEvent) -> Option<Action> {
        let event = normalize(event)?;
        self.bindings(Context::Map)
            .find(|(_, row)| {
                row.action == ManageUnavailableMarks
                    && event.kind == KeyEventKind::Press
                    && row.regular.matches(event)
            })
            .map(|(_, row)| row.action)
    }

    fn bindings(
        &self,
        context: Context,
    ) -> impl Iterator<Item = (Group, &'static Binding)> + use<> {
        let (vim, config, types, workspace, indexed, multiple_roots, pages) = (
            self.vim,
            self.config,
            self.types,
            self.workspace,
            self.indexed,
            self.multiple_roots,
            self.pages,
        );
        bindings(context, vim).filter(move |(_, row)| match row.action {
            Config => config,
            ToggleTypes => types,
            PreviousRoot | NextRoot => multiple_roots,
            PageUp | PageDown if context == Context::Map => pages,
            FocusPane(_) => vim,
            OpenSearch => indexed,
            OpenCandidates | OpenVolumes | EditSelectedFile | OpenNative => workspace,
            ManageUnavailableMarks => workspace,
            ToggleMark | ReviewCleanup | PermanentlyDeleteSelection => {
                workspace
                    || matches!(
                        context,
                        Context::Map | Context::Tree | Context::Types | Context::UnresolvedTypes
                    )
            }
            _ => true,
        })
    }

    pub(super) fn set_multiple_roots(&mut self, available: bool) {
        self.multiple_roots = available;
    }

    /// Clear transient input when a widget loses focus, including switches
    /// between different widgets with the same binding context.
    pub fn clear(&mut self) {
        self.context = None;
        self.pending = None;
        self.quote_next = false;
    }

    pub fn shortcuts(&self, context: Context) -> impl Iterator<Item = Shortcut> + '_ {
        self.bindings(context).map(move |(group, row)| Shortcut {
            group,
            action: row.action,
            key: row.regular.label,
            vim: if self.vim && !matches!(context, Editor(Mode::Insert | Mode::Modeless)) {
                row.vim.label
            } else {
                ""
            },
            label: row.label,
        })
    }

    pub fn key_label(&self, context: Context, action: Action) -> &'static str {
        self.shortcuts(context)
            .find(|row| row.action == action)
            .map_or("", |row| row.key)
    }

    pub fn vim_label(&self, context: Context, action: Action) -> &'static str {
        self.shortcuts(context)
            .find(|row| row.action == action)
            .map_or("", |row| row.vim)
    }

    pub fn resolve(&mut self, event: KeyEvent, context: Context) -> Option<Action> {
        if self.context != Some(context) {
            self.clear();
            self.context = Some(context);
        }
        let event = normalize(event)?;
        let character = match event.code {
            Char(c) if event.modifiers.is_empty() && !c.is_control() => Some(c),
            _ => None,
        };
        if std::mem::take(&mut self.quote_next)
            && let Some(c) = character
        {
            return Some(InsertChar(c));
        }
        let vim = self.vim && !matches!(context, Editor(Mode::Insert | Mode::Modeless));
        if let Some(pending) = self.pending.take()
            && event.kind == KeyEventKind::Press
            && let Some((_, row)) = self.bindings(context).find(|(_, row)| {
                row.sequence
                    .is_some_and(|[first, last]| first == pending && last.matches(event))
            })
        {
            return Some(row.action);
        }
        for (_, row) in self.bindings(context) {
            if row.regular.matches(event) || vim && row.vim.matches(event) {
                if (matches!(
                    row.action,
                    ToggleHelp
                        | Escape
                        | QuoteNext
                        | EditSelectedFile
                        | OpenNative
                        | ReviewCleanup
                        | PermanentlyDeleteSelection
                        | ToggleConfirmation
                        | ToggleMark
                        | ClearUnresolvedTypeMarks
                        | ToggleTree
                        | ToggleTypes
                        | ManageUnavailableMarks
                ) || context == Context::CleanupConfirm && row.action == Activate)
                    && event.kind != KeyEventKind::Press
                {
                    return None;
                }
                self.quote_next = row.action == QuoteNext;
                return Some(row.action);
            }
            if vim
                && let Some([first, _]) = row.sequence
                && first.matches(event)
            {
                if event.kind == KeyEventKind::Press {
                    self.pending = Some(first);
                }
                return None;
            }
        }
        if matches!(context, Editor(Mode::Insert | Mode::Modeless)) {
            return character.map(InsertChar);
        }
        None
    }
}

fn normalize(mut event: KeyEvent) -> Option<KeyEvent> {
    if event.kind == KeyEventKind::Release {
        return None;
    }
    // Crossterm maps keypad add/subtract to Char('+'/'-') with KEYPAD state.
    // Shift may accompany a printable character that is already translated.
    if let Char(c) = &mut event.code {
        let shifted = event.modifiers.contains(KeyModifiers::SHIFT);
        event.modifiers.remove(KeyModifiers::SHIFT);
        if event.modifiers == KeyModifiers::CONTROL {
            *c = c.to_ascii_lowercase();
        } else if shifted && c.is_ascii_lowercase() {
            *c = c.to_ascii_uppercase();
        }
    }
    if event.code == BackTab {
        event.modifiers.insert(KeyModifiers::SHIFT);
    }
    Some(event)
}

#[cfg(test)]
mod file_action_tests {
    use super::*;

    #[test]
    fn clear_unresolved_type_marks_is_scoped_and_ignores_repeat() {
        for vim in [false, true] {
            let mut input = Input::new(vim);
            let upper = KeyEvent::new(KeyCode::Char('U'), KeyModifiers::SHIFT);
            assert_eq!(
                input.resolve(upper, Context::Types),
                Some(ClearUnresolvedTypeMarks)
            );
            assert!(input.shortcuts(Context::Types).any(|row| {
                row.action == ClearUnresolvedTypeMarks
                    && row.key == "U"
                    && row.label == "Clear unresolved type marks"
            }));
            let mut repeat = upper;
            repeat.kind = KeyEventKind::Repeat;
            assert_eq!(input.resolve(repeat, Context::Types), None);
            assert_ne!(
                input.resolve(upper, Context::Tree),
                Some(ClearUnresolvedTypeMarks)
            );
            assert_ne!(
                input.resolve(upper, Context::Map),
                Some(ClearUnresolvedTypeMarks)
            );
        }
    }

    #[test]
    fn pane_cycle_and_marks_are_distinct_in_browse_contexts() {
        for vim in [false, true] {
            let mut input = Input::new(vim);
            input.set_workspace_available(true, true);
            input.set_types_available(true);
            for context in [Context::Map, Context::Tree, Context::Types] {
                assert_eq!(
                    input.resolve(KeyEvent::new(Tab, KeyModifiers::NONE), context),
                    Some(FocusNext)
                );
                assert_eq!(
                    input.resolve(KeyEvent::new(BackTab, KeyModifiers::SHIFT), context),
                    Some(FocusPrevious)
                );
                assert_eq!(
                    input.resolve(KeyEvent::new(Char(' '), KeyModifiers::NONE), context),
                    Some(ToggleMark)
                );
            }
        }
    }

    #[test]
    fn unavailable_mark_shortcut_is_workspace_only_and_keeps_f3_for_types() {
        let mut input = Input::new(false);
        input.set_types_available(true);
        let manage = KeyEvent::new(KeyCode::F(3), KeyModifiers::CONTROL);
        assert_eq!(input.unavailable_marks_action(manage), None);
        input.set_workspace_available(true, true);
        assert_eq!(
            input.unavailable_marks_action(manage),
            Some(ManageUnavailableMarks)
        );
        assert_eq!(
            input.key_label(Context::Map, ManageUnavailableMarks),
            "Ctrl+F3"
        );
        assert_eq!(
            input.resolve(
                KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE),
                Context::Map
            ),
            Some(ToggleTypes)
        );
        assert_eq!(input.resolve(manage, Context::Help), None);
    }

    #[test]
    fn indexed_page_keys_are_registered_only_when_available() {
        let mut input = Input::new(true);
        let page = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(input.map_page_action(page), None);
        assert!(
            !input
                .shortcuts(Context::Map)
                .any(|row| row.action == PageDown)
        );
        input.set_pages_available(true);
        assert_eq!(input.map_page_action(page), Some(PageDown));
        assert!(
            input
                .shortcuts(Context::Map)
                .any(|row| row.action == PageDown)
        );
        assert_eq!(input.resolve(page, Context::Help), Some(PageDown));
    }

    #[test]
    fn modified_enter_is_distinct_and_stays_out_of_modal_and_editor_contexts() {
        for vim in [false, true] {
            let mut input = Input::new(vim);
            input.set_workspace_available(true, true);
            let edit = KeyEvent::new(Enter, KeyModifiers::CONTROL);
            let desktop = KeyEvent::new(Enter, KeyModifiers::CONTROL | KeyModifiers::SHIFT);
            let enter = KeyEvent::new(Enter, KeyModifiers::NONE);
            for context in [Context::Map, Context::Entries, Context::Tree] {
                assert_eq!(input.resolve(edit, context), Some(EditSelectedFile));
                assert_eq!(input.resolve(desktop, context), Some(OpenNative));
                assert_eq!(input.resolve(enter, context), Some(Activate));
                assert_eq!(
                    input.resolve(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE), context),
                    Some(ReviewCleanup)
                );
                assert_eq!(
                    input.resolve(
                        KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL),
                        context
                    ),
                    Some(PermanentlyDeleteSelection)
                );
            }
            for context in [
                Context::Help,
                Context::CleanupReview,
                Editor(Mode::Insert),
                Editor(Mode::Modeless),
            ] {
                assert_eq!(input.resolve(edit, context), None);
                assert_eq!(input.resolve(desktop, context), None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_types_and_multiple_roots_bindings_are_enabled_independently() {
        let mut input = Input::default();
        let bindings = [
            (KeyCode::F(3), ToggleTypes, "F3"),
            (Char(']'), NextRoot, "]"),
        ];

        for (types, multiple_roots) in [(false, false), (true, false), (false, true), (true, true)]
        {
            input.set_types_available(types);
            input.set_multiple_roots(multiple_roots);
            for ((key, action, label), enabled) in bindings.into_iter().zip([types, multiple_roots])
            {
                assert_eq!(
                    input.resolve(KeyEvent::new(key, KeyModifiers::NONE), Context::Map),
                    enabled.then_some(action)
                );
                assert_eq!(
                    input.key_label(Context::Map, action),
                    if enabled { label } else { "" }
                );
            }
        }
    }
}
