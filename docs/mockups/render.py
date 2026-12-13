# Run with: uv run --no-project --with pillow --with wcwidth docs/mockups/render.py
import os
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont
from wcwidth import wcswidth

OUT = Path(__file__).parent
COLS, ROWS, CELL, LINE, PAD = 104, 27, 10, 23, 22
FONT_DIR = Path(os.environ.get("WINDIR", "C:/Windows")) / "Fonts"
REGULAR = ImageFont.truetype(str(FONT_DIR / "consola.ttf"), 18)
BOLD = ImageFont.truetype(str(FONT_DIR / "consolab.ttf"), 18)

DARK = dict(
    bg="#0D1420",
    panel="#182335",
    fg="#EDF3FF",
    dim="#A7B9D3",
    rule="#415474",
    cyan="#59F2DF",
    lime="#BEF582",
    yellow="#FFDA82",
    red="#FFABAB",
    select="#213B50",
    ink="#0E1721",
)
LIGHT = dict(
    bg="#F7F9FD",
    panel="#E7EEF8",
    fg="#13243D",
    dim="#475C79",
    rule="#8097B8",
    cyan="#00695D",
    lime="#425F0C",
    yellow="#7F4805",
    red="#9A252C",
    select="#D5E9F3",
    ink="#FFFFFF",
)


class Screen:
    def __init__(self, light=False):
        self.p = LIGHT if light else DARK
        self.image = Image.new(
            "RGB", (COLS * CELL + 2 * PAD, ROWS * LINE + 2 * PAD), self.p["bg"]
        )
        self.draw = ImageDraw.Draw(self.image)

    def box(self, x, y, width, height, color):
        self.draw.rectangle(
            (
                PAD + x * CELL,
                PAD + y * LINE,
                PAD + (x + width) * CELL - 1,
                PAD + (y + height) * LINE - 1,
            ),
            fill=self.p.get(color, color),
        )

    def text(self, x, y, value, color="fg", bold=False):
        assert 0 <= y < ROWS and 0 <= x <= x + wcswidth(value) <= COLS, (x, y, value)
        self.draw.text(
            (PAD + x * CELL, PAD + y * LINE + LINE // 2),
            value,
            fill=self.p.get(color, color),
            font=BOLD if bold else REGULAR,
            anchor="lm",
        )

    def rule(self, y):
        pixel = PAD + y * LINE + LINE // 2
        self.draw.line((PAD, pixel, PAD + COLS * CELL - 1, pixel), fill=self.p["rule"])

    def label(self, x, y, name, value):
        self.text(x, y, name, "dim")
        self.text(x, y + 1, value, bold=True)

    def table(self, y, columns, rows, selected=None):
        for x, header in columns:
            self.text(x, y, header, "dim", True)
        self.rule(y + 1)
        for offset, row in enumerate(rows):
            active = offset == selected
            line = y + 2 + offset
            if active:
                self.box(0, line, COLS, 1, "select")
                self.text(0, line, ">", "cyan", True)
            limits = [x for x, _ in columns[1:]] + [COLS]
            for (x, _), cell, limit in zip(columns, row, limits, strict=True):
                assert x + wcswidth(cell) < limit, (line, cell, limit)
                self.text(x, line, cell, "cyan" if active else "fg", active)

    def tui(self, tab, location, status="LIVE   Rev 18,402", status_color="lime"):
        self.box(0, 0, COLS, 3, "panel")
        self.text(1, 0, "zdirstat", "cyan", True)
        self.text(13, 0, location, bold=True)
        self.text(COLS - len(status) - 1, 0, status, status_color, True)
        for x, label in [
            (1, "Map"),
            (12, "/ Search"),
            (25, "F5 Cleanup"),
            (39, "F7 Volumes"),
            (54, "F4 Config"),
        ]:
            if label.split()[-1] == tab:
                self.box(x - 1, 2, len(label) + 2, 1, "select")
                self.text(x, 2, label, "cyan", True)
            else:
                self.text(x, 2, label, "dim")
        self.rule(3)

    def footer(self, keys, status):
        self.rule(24)
        self.text(1, 25, keys, "cyan", True)
        self.text(97, 25, "? Help", "cyan", True)
        self.text(1, 26, status, "dim")

    def prompt(self, row, command):
        self.text(0, row, "$", "cyan", True)
        self.text(2, row, command, bold=True)

    def cli(self, command, title, subtitle):
        self.prompt(0, command)
        self.rule(1)
        self.text(0, 2, title, "cyan", True)
        self.text(0, 3, subtitle, "dim")

    def save(self, name):
        self.image.save(OUT / f"{name}.png", optimize=True)


def tile(s, x, y, width, height, label, size, color, texture):
    s.box(x, y, width, height, color)
    if height >= 3:
        s.text(x + 1, y + 1, label, "ink", True)
        s.text(x + 1, y + 2, size, "ink")
    else:
        s.text(x + 1, y, f"{label} {size}", "ink", True)
    if height >= 4:
        s.text(x + 1, y + height - 1, texture * (width - 2), "ink")


def shortcut_help(s, context, vim_keys):
    is_map = context.startswith("Map")
    s.box(3, 3, 98, 21, "panel")
    s.draw.rectangle(
        (PAD + 3 * CELL, PAD + 3 * LINE, PAD + 101 * CELL - 1, PAD + 24 * LINE - 1),
        outline=s.p["rule"],
    )
    s.text(6, 4, "Keyboard shortcuts", "cyan", True)
    s.text(74, 4, "? / Esc  Close", "dim")
    s.text(6, 5, f"Current view  {context}", "dim")
    s.text(74, 5, f"Vim keys  {'on' if vim_keys else 'off'}", "dim")
    groups = [
        (
            6,
            7,
            "GENERAL",
            [
                ("?", "", "Toggle this shortcut help modal"),
                ("Esc", "", "Close help"),
                ("Up/Down", "k/j", "Scroll help"),
                ("PgUp/PgDn", "Ctrl+B/F", "Page through help"),
            ],
        ),
        (
            54,
            7,
            "NAVIGATION",
            [
                (
                    "Arrows",
                    "h j k l",
                    "Select a visible tile" if is_map else "Move focus",
                ),
                (
                    ("Enter", "", "Open selection")
                    if is_map
                    else ("Home End", "gg G", "First or last setting")
                ),
                (
                    ("e", "", "Toggle entry list")
                    if is_map
                    else ("Tab", "", "Next field")
                ),
            ],
        ),
    ]
    if is_map:
        groups.extend(
            [
                (
                    6,
                    14,
                    "MAP ACTIONS",
                    [
                        ("+ / -", "", "Zoom around selection"),
                        ("Shift+Arrows", "", "Pan the viewport"),
                        ("Enter", "", "Open directory or group"),
                        ("Backspace", "", "Return to parent"),
                    ],
                ),
                (
                    54,
                    14,
                    "MAP POINTER",
                    [
                        ("Click", "", "Select a tile or breadcrumb"),
                        ("Wheel", "", "Zoom around the pointer"),
                        ("Drag", "", "Pan the viewport"),
                        ("Open", "", "Open the selection"),
                    ],
                ),
            ]
        )
    else:
        line_editing = [
            ("Home End", "0 $", "Start or end of line"),
            ("Ctrl+←/→", "b w", "Move by word"),
            ("Ctrl+Q ?", "", "Insert a literal ?"),
        ]
        if vim_keys:
            line_editing.insert(0, ("", "i / a", "Enter insert mode"))
            line_editing.insert(3, ("Esc", "", "Return to normal mode"))
        else:
            line_editing.insert(0, ("← / →", "", "Move caret"))
            line_editing.insert(3, ("Backspace", "", "Delete before caret"))
        groups.extend(
            [
                (
                    6,
                    14,
                    "CONFIG ACTIONS",
                    [
                        ("O", "", "Load a TOML file"),
                        ("c", "", "Create setting or file"),
                        ("d", "", "Remove selected override"),
                        ("s", "", "Review changes"),
                    ],
                ),
                (54, 14, "LINE EDITING", line_editing),
            ]
        )
    for x, y, title, rows in groups:
        s.text(x, y, title, "cyan", True)
        if not vim_keys:
            offsets = (0, 15 if x == 6 and is_map else 11 if x == 6 else 13)
            headings = ("KEY", "ACTION")
        elif x == 6:
            offsets = (0, 11, 15)
            headings = ("KEY", "VIM", "ACTION")
        else:
            offsets = (0, 12, 23)
            headings = ("KEY", "VIM", "ACTION")
        for offset, heading in zip(offsets, headings, strict=True):
            s.text(x + offset, y + 1, heading, "dim")
        for index, row in enumerate(rows, start=2):
            values = row if vim_keys else (row[0], row[2])
            for offset, value in zip(offsets, values, strict=True):
                s.text(x + offset, y + index, value)
    s.text(6, 22, "Close to return to the same view, selection and draft.", "dim")


def overview(show_help=False):
    s = Screen()
    s.tui("Map", "/srv")
    s.label(1, 4, "ALLOCATED", "120.0 GiB")
    s.label(19, 4, "APPARENT", "124.6 GiB")
    s.label(37, 4, "FILES", "812,440")
    s.label(51, 4, "DIRECTORIES", "24,092")
    s.label(72, 4, "VOLUME FREE", "128.0 / 512.0 GiB")
    tile(s, 1, 7, 29, 15, "projects", "48.0 GiB", "#63CDC1", "▓")
    tile(s, 30, 7, 25, 11, "docker", "30.0 GiB", "#84B6F0", "▒")
    tile(s, 55, 7, 18, 11, "media", "22.0 GiB", "#BAA0F1", "░")
    tile(s, 30, 18, 43, 3, "cache", "16.0 GiB", "#C9DF78", "▓")
    tile(s, 30, 21, 43, 1, "tmp", "4.0 GiB", "#EEC08A", "░")
    s.box(74, 7, 30, 16, "panel")
    for row, text, color in (
        (8, "/srv/projects", "cyan"),
        (9, "App: 49.8 GiB", "fg"),
        (10, "Alloc: 48.0 GiB", "fg"),
        (11, "Items: 642 files, 193 dirs", "fg"),
        (12, "Coverage: complete", "dim"),
        (14, "Modified:", "dim"),
        (15, "2026-12-09 03:03:00", "fg"),
        (16, "14 minutes ago", "dim"),
        (17, "Largest child:", "dim"),
        (18, "api  18.0 GiB", "fg"),
        (20, "Selection", "cyan"),
        (21, "2 files | 1 directory", "fg"),
        (22, "Allocated 3.2 GiB", "fg"),
    ):
        s.text(75, row, text, color, row == 8)
    s.text(
        1,
        23,
        "MTIME  ▓ < 1d   ▒ 1–30d   ░ > 30d   · unknown   |   Color groups sibling paths",
        "dim",
    )
    s.footer(
        "Arrows Select  +/- Zoom  Shift+Arrows Pan  Enter Open  Backspace Back  Space Mark  Tab/Shift+Tab Pane",
        "Caught up just now  ·  UTF-8 map  ·  Allocated area  ·  Zoom 1×",
    )
    if show_help:
        shortcut_help(s, "Map · /srv", vim_keys=False)
    s.save("tui-help-map" if show_help else "tui-map")


def search():
    s = Screen()
    s.tui("Search", "/srv › projects")
    s.box(0, 4, COLS, 2, "select")
    s.text(
        1, 4, "/ target    kind:build    size:>=1GiB    sort:allocated", "cyan", True
    )
    s.text(
        1,
        5,
        "3 matches in /srv/projects   •   Search updated at revision 18,402",
        "dim",
    )
    s.table(
        7,
        [
            (2, "PATH"),
            (46, "ALLOCATED"),
            (61, "FILES"),
            (72, "MODIFIED"),
            (87, "MATCH"),
        ],
        [
            ("api/target", "18.0 GiB", "131,805", "14 min ago", "Rust build"),
            ("web/target", "5.2 GiB", "20,973", "2 days ago", "Rust build"),
            ("bench/target", "1.4 GiB", "5,020", "9 days ago", "Rust build"),
        ],
        0,
    )
    s.rule(13)
    s.text(1, 14, "MAP PREVIEW  /srv/projects/api", "cyan", True)
    tile(s, 1, 16, 38, 5, "target", "18.0 GiB", "#63CDC1", "▓")
    tile(s, 40, 16, 13, 5, "other", "6.0 GiB", "#84B6F0", "▒")
    s.label(56, 16, "SELECTED", "/srv/projects/api/target")
    s.text(56, 19, "18.6 GiB apparent  ·  2,608 directories", "dim")
    s.footer(
        "↑↓ Select   Enter Jump to map   F Flag   / Edit search   Esc Clear",
        "Map preview zoom 2×  ·  Pan position retained when returning from search",
    )
    s.save("tui-search")


CANDIDATES = [
    (
        "[x]",
        "18.0 GiB",
        "Build",
        "/srv/projects/api/target",
        "Whole Rust build directory",
    ),
    ("[x]", "8.4 GiB", "Docker", "image 9c3d…8eb2", "No container references"),
    ("[ ]", "6.2 GiB", "Cache", "/srv/cache/pip", "Whole package cache"),
    ("[ ]", "4.0 GiB", "Temporary", "/srv/tmp", "Children need review"),
    ("[ ]", "3.8 GiB", "Large file", "/srv/media/archive.tar", "Standalone archive"),
    ("[ ]", "1.3 GiB", "Docker", "container bench-old", "Exited 21 days ago"),
    ("[ ]", "620 MiB", "Docker", "volume bench-cache", "No attached containers"),
]


def cleanup():
    s = Screen()
    s.tui("Cleanup", "/srv")
    s.label(1, 4, "FLAGGED", "2 items")
    s.label(20, 4, "RECLAIM ESTIMATE", "Up to 26.4 GiB")
    s.label(53, 4, "DOCKER CONTEXT", "default · local")
    s.table(
        8,
        [
            (2, "FLAG"),
            (9, "RECLAIM"),
            (22, "KIND"),
            (35, "ITEM"),
            (68, "WHY IT MATCHED"),
        ],
        CANDIDATES,
        0,
    )
    s.rule(18)
    s.text(1, 19, "/srv/projects/api/target", "cyan", True)
    s.text(
        1,
        20,
        "131,805 files grouped as one candidate. Expand to inspect before flagging.",
    )
    s.text(1, 22, "Docker estimates can change when image layers are shared.", "dim")
    s.footer(
        "Space Flag   Enter Inspect   X Review flagged   / Filter   D Docker details",
        "7 candidates  ·  Filesystem index current  ·  Docker inventory refreshed 8s ago",
    )
    s.save("tui-cleanup")


def volumes():
    s = Screen(light=True)
    s.tui("Volumes", "Connected storage", "REFRESHING   2 of 3 checked", "yellow")
    s.table(
        5,
        [
            (2, "SOURCE"),
            (33, "FILESYSTEM / OWNER"),
            (59, "USED / CAPACITY"),
            (82, "AVAILABLE"),
        ],
        [
            ("/dev/nvme0n1p2 · /", "ext4", "384.0 / 512.0 GiB", "128.0 GiB"),
            ("/dev/sda1 · /mnt/archive", "ext4", "1.3 / 1.8 TiB", "508 GiB"),
            (
                "docker-data.qcow2",
                "QEMU · ci-lab",
                "38.0 / 128.0 GiB",
                "90.0 GiB guest",
            ),
        ],
        2,
    )
    s.rule(12)
    s.text(1, 13, "COMPACTION CANDIDATE  docker-data.qcow2", "cyan", True)
    s.label(1, 15, "HOST ALLOCATION", "76.0 GiB")
    s.label(29, 15, "GUEST FILESYSTEM USED", "38.0 GiB")
    s.label(62, 15, "PROVIDER STATE", "VM running")
    s.text(
        1,
        19,
        "Host space may be recoverable through QEMU after the guest is shut down.",
    )
    s.text(
        1,
        20,
        "Provider has not reported reclaimable bytes. Guest free space is shown separately.",
        "dim",
    )
    s.footer(
        "↑↓ Select   Enter Browse volume   I Details   R Refresh",
        "Read-only volume inspection  ·  Last guest measurement 10 min ago",
    )
    s.save("tui-volumes")


def docker():
    s = Screen()
    s.tui("Cleanup", "Docker inventory")
    s.text(1, 5, "CONTEXT  default · local", "cyan", True)
    s.text(
        1,
        6,
        "Images 2    Containers 2    Volumes 1    ·    Inventory refreshed 8s ago",
        "dim",
    )
    s.table(
        8,
        [(2, "KIND"), (15, "NAME / ID"), (43, "SIZE"), (57, "STATUS"), (84, "ACTION")],
        [
            ("Image", "buildkit:latest", "3.1 GiB", "1 running container", "In use"),
            ("Image", "9c3d…8eb2", "8.4 GiB", "No references", "Flagged"),
            ("Container", "buildkit", "260 MiB", "Running", "In use"),
            ("Container", "bench-old", "1.3 GiB", "Exited 21 days ago", "Can flag"),
            ("Volume", "bench-cache", "620 MiB", "No attached containers", "Can flag"),
        ],
        1,
    )
    s.rule(16)
    s.label(1, 17, "UNSHARED LAYERS", "6.1 GiB")
    s.label(28, 17, "SHARED OR UNVERIFIED", "2.3 GiB")
    s.label(60, 17, "MAXIMUM ESTIMATE", "8.4 GiB")
    s.text(
        1,
        21,
        "The removal plan rechecks image ownership and references in this Docker context.",
        "dim",
    )
    s.footer(
        "↑↓ Select   Space Flag   Enter Inspect   X Review flagged   Esc Cleanup",
        "1 Docker object flagged  ·  1 filesystem item flagged",
    )
    s.save("tui-docker")


def review():
    s = Screen()
    s.tui("Cleanup", "Review flagged items")
    s.text(1, 5, "Remove 2 flagged items", "cyan", True)
    s.table(
        7,
        [(2, "ITEM"), (45, "CHECK"), (80, "EST. RECLAIM")],
        [
            ("/srv/projects/api/target", "Path identity matched", "18.0 GiB"),
            (
                "Docker image 9c3d…8eb2",
                "Context default · no references",
                "Up to 8.4 GiB",
            ),
        ],
    )
    s.label(1, 13, "TOTAL ESTIMATED RECLAIM", "Up to 26.4 GiB")
    s.text(1, 17, "Deleting a directory removes all files inside it.", "yellow", True)
    s.text(
        1,
        18,
        "Type DELETE to enable removal. Items will be checked again before they are removed.",
        "dim",
    )
    s.box(1, 20, 28, 1, "select")
    s.text(2, 20, "DELE_", "cyan", True)
    s.text(32, 20, "[ Remove 2 items ]", "dim")
    s.footer(
        "Enter Remove when enabled   Esc Back   ↑↓ Inspect items",
        "No items removed  ·  Selection retained when you go back",
    )
    s.save("tui-review")


CONFIG_COLUMNS = [(2, "KEY"), (50, "EFFECTIVE VALUE"), (80, "ORIGIN")]
CONFIG_ROWS = [
    ("cleanup.large_file_min", '"2 GiB"', "default"),
    ("cleanup.tmp_min_age_days", "14", "user"),
    ("daemon.max_scan_threads", "4", "repo"),
    ("daemon.recheck_minutes", "30", "system"),
    ("display.colorscheme", '"auto"', "default"),
    ("display.glyphs", '"utf8"', "user"),
    ('profiles."build cache".roots', '["/srv/cache/build"]', "repo"),
    (r"profiles.cache\.ci.enabled", "true", "repo"),
    ("scan.follow_symlinks", "false", "default"),
    ("scan.roots", '["/srv", "/mnt/archive"]', "repo"),
    ("vimBindings", "false", "default"),
]


def config_list():
    s = Screen(light=True)
    s.tui("Config", "Settings")
    s.text(1, 4, "TARGET", "dim", True)
    s.text(12, 4, "user     system    [repo]    path…", "cyan", True)
    s.text(12, 5, "/srv/projects/zdirstat/.zdirstat.toml", bold=True)
    s.text(
        1,
        7,
        "/ Filter settings                                  11 of 11 shown   ·   Effective values",
        "dim",
    )
    s.table(9, CONFIG_COLUMNS, CONFIG_ROWS, 6)
    s.text(
        1,
        22,
        'Repository value overrides the inherited value for profiles."build cache".roots.',
        "dim",
    )
    s.footer(
        "↑↓ Select   Enter Edit   N Create   Del Remove override   O Load file",
        "Saved  ·  4 repository overrides  ·  2 user overrides  ·  1 system override",
    )
    s.save("tui-config-list")


def config_edit(show_help=False):
    s = Screen()
    s.tui("Config", "Edit setting")
    s.label(1, 5, "WRITE TARGET · REPO", "/srv/projects/zdirstat/.zdirstat.toml")
    s.label(1, 8, "KEY", 'profiles."build cache".roots')
    s.label(1, 11, "CURRENT VALUE", '["/srv/cache/build"]')
    s.text(1, 14, "NEW VALUE · TOML ARRAY", "dim")
    if show_help:
        s.text(62, 14, "INSERT", "cyan", True)
    s.box(1, 15, 73, 1, "select")
    s.text(2, 15, '["/srv/cache/build", "/mnt/archive/build"]_', "cyan", True)
    s.text(
        1, 17, "Valid TOML  ·  2 paths  ·  Applies to the build cache profile", "lime"
    )
    s.rule(19)
    s.text(
        1,
        20,
        "Save writes the selected file. Review shows the exact change first.",
        "dim",
    )
    esc_hint = "Normal mode" if show_help else "Back"
    s.footer(
        f"←→ Move   Ctrl+←/→ Word   Ctrl+S Review save   Esc {esc_hint}   Tab Next field",
        "1 unsaved edit  ·  Original value read from repo",
    )
    if show_help:
        shortcut_help(s, "Config · editing an unsaved TOML value", vim_keys=True)
    s.save("tui-help-config" if show_help else "tui-config-edit")


def config_save():
    s = Screen()
    s.tui("Config", "Review configuration changes")
    s.label(1, 5, "WRITE TARGET · PATH", "/mnt/archive/config/zdirstat.toml")
    s.table(
        8,
        [(2, "CHANGE"), (15, "KEY"), (61, "LOCAL VALUE / EFFECTIVE RESULT")],
        [
            ("Create", 'profiles."build cache".roots', '["/mnt/archive/build"]'),
            ("Edit", "daemon.max_scan_threads", "2 → 4"),
            ("Delete", r"profiles.cache\.ci.enabled", "true → unset"),
        ],
    )
    s.text(
        1,
        15,
        "Save failed: permission denied writing /mnt/archive/config/zdirstat.toml",
        "red",
        True,
    )
    s.text(
        1, 17, "Choose a writable path or retry after permissions have been changed."
    )
    s.text(1, 18, "All three draft changes are still available.", "dim")
    s.footer(
        "S Retry save   T Change target   Esc Back to draft   X Discard draft",
        "No on-disk changes  ·  Target is an explicitly selected TOML file",
    )
    s.save("tui-config-save")


def config_create():
    s = Screen(light=True)
    s.tui("Config", "Create configuration")
    s.text(1, 5, "TARGET", "dim", True)
    s.text(12, 5, "user    system    repo    [path]", "cyan", True)
    s.text(1, 8, "FILE PATH", "dim", True)
    s.box(1, 9, 77, 1, "select")
    s.text(2, 9, "/tmp/zdirstat.toml_", "cyan", True)
    s.text(
        1,
        12,
        "File does not exist. Create it here to begin saving local overrides.",
        "fg",
    )
    s.label(1, 17, "RESOLVED TARGET", "/tmp/zdirstat.toml")
    s.footer(
        "Tab Next field   Enter Create file   Esc Cancel",
        "Existing configuration files are preserved",
    )
    s.save("tui-config-create")


def config_load():
    s = Screen(light=True)
    s.tui("Config", "Load configuration")
    s.label(1, 5, "CURRENT SOURCE · REPO", "/srv/projects/zdirstat/.zdirstat.toml")
    s.text(1, 8, "LOAD FROM", "dim", True)
    s.text(13, 8, "user    system    repo    [path]", "cyan", True)
    s.box(1, 11, 77, 1, "select")
    s.text(2, 11, "/mnt/archive/config/zdirstat.toml_", "cyan", True)
    s.text(1, 14, "File found  ·  Valid TOML  ·  7 local settings", "lime")
    s.text(1, 17, "Your current draft has 1 unsaved edit.", "yellow", True)
    s.text(1, 18, "Save or discard that edit before switching to this file.")
    s.text(1, 21, "[ Review save ]    Discard and load    Cancel", "cyan", True)
    s.footer(
        "←→ Choose action   Enter Confirm   Esc Back to draft",
        "Current settings stay in view until the new file loads",
    )
    s.save("tui-config-load")


def stdout_map():
    s = Screen()
    s.cli(
        "zdirstat render",
        "Disk map  /srv",
        "120.0 GiB allocated   124.6 GiB apparent   812,440 files   24,092 directories",
    )
    tile(s, 0, 6, 28, 14, "projects", "48.0 GiB", "#63CDC1", "▓")
    tile(s, 28, 6, 24, 10, "docker", "30.0 GiB", "#84B6F0", "▒")
    tile(s, 52, 6, 18, 10, "media", "22.0 GiB", "#BAA0F1", "░")
    tile(s, 28, 16, 42, 3, "cache", "16.0 GiB", "#C9DF78", "▓")
    tile(s, 28, 19, 42, 1, "tmp", "4.0 GiB", "#EEC08A", "░")
    s.text(73, 7, "VOLUME  /dev/nvme0n1p2", "cyan", True)
    s.text(73, 9, "128.0 GiB free")
    s.text(73, 10, "512.0 GiB capacity", "dim")
    s.text(73, 13, "INDEX  CURRENT", "lime", True)
    s.text(73, 14, "Revision 18,402")
    s.text(73, 15, "Catch-up requested", "dim")
    s.text(
        0,
        22,
        "MTIME  ▓ < 1d   ▒ 1–30d   ░ > 30d   · unknown   |   Area = allocated bytes",
        "dim",
    )
    s.save("cli-map")


def stdout_ascii():
    s = Screen(light=True)
    s.prompt(0, "zdirstat render --glyphs ascii --color never")
    widths = (27, 23, 16)

    def cells(*values, sizes=widths):
        return (
            "|"
            + "|".join(
                f" {value:<{width - 2}} "
                for value, width in zip(values, sizes, strict=True)
            )
            + "|"
        )

    def border(*sizes):
        return "+" + "+".join("-" * width for width in sizes) + "+"

    lower = (27, 40)
    project_fill = "#" * 25
    lines = [
        "/srv  120.0 GiB allocated   812,440 files   24,092 directories",
        "Index current at revision 18,402",
        "",
        border(*widths),
        cells("projects         48.0 GiB", "docker       30.0 GiB", "media 22.0 GiB"),
        *[cells(project_fill, ":" * 21, "." * 14)] * 4,
        "|" + f" {project_fill} " + border(*widths[1:]),
        cells(project_fill, "cache                         16.0 GiB", sizes=lower),
        cells(project_fill, "#" * 38, sizes=lower),
        "|" + f" {project_fill} " + border(lower[1]),
        cells(project_fill, "tmp 4.0 GiB  ........................", sizes=lower),
        border(*lower),
        "",
        "MTIME  # < 1d   : 1-30d   . > 30d   ? unknown",
    ]
    assert len({len(line) for line in lines[3:14]}) == 1
    for row, line in enumerate(lines, 3):
        s.text(0, row, line)
    s.save("cli-ascii")


def stdout_search():
    s = Screen(light=True)
    s.cli(
        "zdirstat render --search target --min-size 1GiB",
        "Search  /srv/projects",
        "3 matching paths   ·   Sorted by allocated bytes   ·   Revision 18,402",
    )
    s.table(
        6,
        [
            (2, "ALLOCATED"),
            (17, "APPARENT"),
            (31, "FILES"),
            (43, "MODIFIED"),
            (60, "PATH"),
        ],
        [
            (
                "18.0 GiB",
                "18.6 GiB",
                "131,805",
                "14 min ago",
                "/srv/projects/api/target",
            ),
            ("5.2 GiB", "5.5 GiB", "20,973", "2 days ago", "/srv/projects/web/target"),
            ("1.4 GiB", "1.6 GiB", "5,020", "9 days ago", "/srv/projects/bench/target"),
        ],
    )
    s.prompt(14, "zdirstat render --view cleanup --kind build")
    s.text(0, 16, "Cleanup candidates  /srv  ·  build", "cyan", True)
    s.table(
        18,
        [(2, "EST. RECLAIM"), (21, "PATH"), (62, "MATCH")],
        [
            ("18.0 GiB", "/srv/projects/api/target", "Whole Rust build directory"),
            ("5.2 GiB", "/srv/projects/web/target", "Whole Rust build directory"),
            ("1.4 GiB", "/srv/projects/bench/target", "Whole Rust build directory"),
        ],
    )
    s.text(
        0, 24, "3 directory candidates  ·  157,798 descendant files represented", "dim"
    )
    s.save("cli-search-cleanup")


def stdout_help():
    s = Screen()
    s.cli(
        "zdirstat --help",
        "zdirstat",
        "Inspect the disk index, find cleanup candidates, and manage settings.",
    )
    s.text(0, 5, "Usage", "cyan", True)
    s.text(2, 6, "zdirstat [OPTIONS] <COMMAND>")
    s.table(
        8,
        [(2, "COMMAND"), (22, "DESCRIPTION")],
        [
            (
                "render",
                "Read the managed index and write to stdout or --output-file PATH",
            ),
            ("tui", "Browse the live index and edit settings (--fps, --vim-bindings)"),
            ("config", "Create, edit, list, get, and delete TOML settings"),
            ("daemon", "Run the indexer under the selected service manager"),
            ("server", "Serve the index API and live stream in the foreground"),
        ],
    )
    s.table(
        17,
        [(2, "OPTION"), (40, "DESCRIPTION")],
        [
            ("--config user|system|repo|PATH", "Select a TOML file"),
            ("--colorscheme light|dark", "Override terminal background detection"),
            ("--color auto|always|never", "Choose when to emit styles"),
            ("-h, --help", "Print help for the selected command"),
        ],
    )
    s.text(0, 25, "Example  zdirstat render --output-file /tmp/disk-map.txt", "dim")
    s.save("cli-help")


def stdout_config_read():
    s = Screen(light=True)
    s.cli(
        "zdirstat config list --config repo",
        "Effective configuration",
        "Target repo  /srv/projects/zdirstat/.zdirstat.toml   ·   11 settings",
    )
    for index, (key, value, origin) in enumerate(CONFIG_ROWS):
        s.text(2, 6 + index, f"{key}: {value}", "fg")
        s.text(80, 6 + index, origin, "dim")
    s.prompt(18, r"zdirstat config get 'profiles.cache\.ci.enabled' --config repo")
    s.text(0, 20, r"profiles.cache\.ci.enabled: true", "cyan", True)
    s.text(0, 21, "Origin  repo  /srv/projects/zdirstat/.zdirstat.toml", "dim")
    s.text(0, 24, 'Stored TOML key  profiles."cache.ci".enabled', "dim")
    s.save("cli-config-read")


def stdout_config_write():
    s = Screen()
    s.cli(
        "zdirstat config create --config /tmp/zdirstat.toml",
        "Configuration created",
        "Target path  /tmp/zdirstat.toml",
    )
    s.prompt(
        6,
        "zdirstat config create daemon.max_scan_threads --value 2 --config /tmp/zdirstat.toml",
    )
    s.text(0, 7, "Created  daemon.max_scan_threads: 2", "lime")
    s.text(0, 8, "Saved /tmp/zdirstat.toml", "dim")
    s.prompt(
        11,
        "zdirstat config edit daemon.max_scan_threads --value 4 --config /tmp/zdirstat.toml",
    )
    s.text(0, 12, "Changed  daemon.max_scan_threads: 2 → 4", "lime")
    s.text(0, 13, "Saved /tmp/zdirstat.toml", "dim")
    s.prompt(
        16, "zdirstat config delete daemon.max_scan_threads --config /tmp/zdirstat.toml"
    )
    s.text(0, 17, "Deleted  daemon.max_scan_threads", "lime")
    s.text(0, 18, "Effective value: 2 (system)   ·   Saved /tmp/zdirstat.toml", "dim")
    s.prompt(
        21, "zdirstat config edit daemon.recheck_minutes --value 60 --config system"
    )
    s.text(
        0,
        22,
        "error: cannot write /etc/zdirstat/config.toml (permission denied)",
        "red",
        True,
    )
    s.text(
        0,
        23,
        "The system file is unchanged. Use a writable target for a local override.",
        "dim",
    )
    s.save("cli-config-write")


if __name__ == "__main__":
    for render in (
        overview,
        search,
        cleanup,
        docker,
        volumes,
        review,
        config_create,
        config_load,
        config_list,
        config_edit,
        config_save,
        stdout_map,
        stdout_ascii,
        stdout_search,
        stdout_help,
        stdout_config_read,
        stdout_config_write,
    ):
        render()
    overview(show_help=True)
    config_edit(show_help=True)
