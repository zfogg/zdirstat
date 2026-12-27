//! Zero-I/O file-type icon resolution with optional bounded magic-byte probing.

use std::{
    fs::OpenOptions,
    io::{ErrorKind, Read, Seek, SeekFrom},
    path::Path,
};

use file_format::{FileFormat, Kind};

use crate::snapshot::EntryKind;

/// Maximum number of leading bytes read during prefix fallback probing.
const PROBE_PREFIX_BYTES: usize = 8192;

/// Cumulative byte read budget for bounded `FileFormat::from_reader` probing.
///
/// Covers `file-format`'s initial signature scan (~36 KiB) plus deep container
/// tail reads such as ZIP EOCD scanning (~64 KiB) and up to 1024 central-directory
/// headers, while bounding huge-file scans (such as `from_pdf_reader`'s 32 MiB scan).
const PROBE_READ_BUDGET_BYTES: usize = 256 * 1024;

/// Maximum extension byte length lowercased on the stack without heap allocation.
const STACK_EXT_LEN: usize = 32;

#[cfg(any(windows, test))]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
#[cfg(any(windows, test))]
const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
#[cfg(any(windows, test))]
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
#[cfg(any(windows, test))]
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

#[cfg(any(windows, test))]
const WINDOWS_UNSAFE_PROBE_ATTRIBUTES: u32 = FILE_ATTRIBUTE_REPARSE_POINT
    | FILE_ATTRIBUTE_OFFLINE
    | FILE_ATTRIBUTE_RECALL_ON_OPEN
    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

/// Returns `true` when Windows file attributes mark a reparse point or cloud
/// placeholder that must not be followed or hydrated during read-only probing.
#[cfg(any(windows, test))]
const fn windows_unsafe_probe_attributes(attributes: u32) -> bool {
    (attributes & WINDOWS_UNSAFE_PROBE_ATTRIBUTES) != 0
}

/// Semantic icon category for filesystem entries across CLI and TUI views.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntryIcon {
    Directory,
    DirectoryOpen,
    Symlink,
    Special,
    File,
    Code,
    Config,
    Text,
    Document,
    Spreadsheet,
    Archive,
    Image,
    Audio,
    Video,
    Executable,
    Database,
    Font,
    Key,
    Disk,
}

impl EntryIcon {
    /// Standard single-codepoint Unicode emoji (no `U+FE0F`, display width 2).
    pub const fn utf8(self) -> &'static str {
        match self {
            Self::Directory => "📁",
            Self::DirectoryOpen => "📂",
            Self::Symlink => "🔗",
            Self::Special => "🔌",
            Self::File => "📄",
            Self::Code => "📜",
            Self::Config => "🔧",
            Self::Text => "📝",
            Self::Document => "📑",
            Self::Spreadsheet => "📊",
            Self::Archive => "📦",
            Self::Image => "📷",
            Self::Audio => "🎵",
            Self::Video => "🎬",
            Self::Executable => "⚡",
            Self::Database => "💾",
            Self::Font => "🔤",
            Self::Key => "🔒",
            Self::Disk => "💿",
        }
    }

    /// Pure ASCII fallback tag for non-UTF-8 terminals and `--ascii` output.
    pub const fn ascii_tag(self) -> &'static str {
        match self {
            Self::Directory | Self::DirectoryOpen => "[D]",
            Self::Symlink => "[L]",
            Self::Special => "[?]",
            Self::File => "[F]",
            Self::Code => "[C]",
            Self::Config => "[G]",
            Self::Text => "[T]",
            Self::Document => "[P]",
            Self::Spreadsheet => "[S]",
            Self::Archive => "[Z]",
            Self::Image => "[I]",
            Self::Audio => "[A]",
            Self::Video => "[V]",
            Self::Executable => "[X]",
            Self::Database => "[B]",
            Self::Font => "[N]",
            Self::Key => "[K]",
            Self::Disk => "[O]",
        }
    }

    /// Nerd Font v3 Private Use Area glyph for Nerd Font fallback rendering.
    pub const fn nerd(self) -> &'static str {
        match self {
            Self::Directory => "\u{e5ff}",
            Self::DirectoryOpen => "\u{f115}",
            Self::Symlink => "\u{f0c1}",
            Self::Special => "\u{f1e6}",
            Self::File => "\u{f15b}",
            Self::Code => "\u{f121}",
            Self::Config => "\u{f013}",
            Self::Text => "\u{f15c}",
            Self::Document => "\u{f1c1}",
            Self::Spreadsheet => "\u{f1c3}",
            Self::Archive => "\u{f410}",
            Self::Image => "\u{f1c5}",
            Self::Audio => "\u{f001}",
            Self::Video => "\u{f03d}",
            Self::Executable => "\u{eae8}",
            Self::Database => "\u{f1c0}",
            Self::Font => "\u{f031}",
            Self::Key => "\u{eb11}",
            Self::Disk => "\u{e271}",
        }
    }

    /// Select the open or closed directory icon from its expansion state.
    pub const fn for_directory(expanded: bool) -> Self {
        if expanded {
            Self::DirectoryOpen
        } else {
            Self::Directory
        }
    }
}

/// Controls whether local unknown regular files may be opened for magic-byte probing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbePolicy {
    /// Zero filesystem I/O. Mandatory for TUI redraws, remote trees, and archives.
    NameOnly,
    /// Probe local regular files only when name/extension/MIME leaves category as `EntryIcon::File`.
    ProbeUnknownLocal,
}

/// Resolved icon and descriptive metadata for a single filesystem entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedFileType {
    pub icon: EntryIcon,
    pub name: Option<&'static str>,
    pub mime: Option<&'static str>,
    pub extension: Option<&'static str>,
    pub probed: bool,
}

struct Rule {
    pattern: &'static str,
    icon: EntryIcon,
    name: &'static str,
    mime: Option<&'static str>,
    extension: Option<&'static str>,
}

const EXACT_BASENAMES: &[Rule] = &[
    Rule {
        pattern: "makefile",
        icon: EntryIcon::Code,
        name: "Makefile",
        mime: Some("text/x-makefile"),
        extension: None,
    },
    Rule {
        pattern: "gnumakefile",
        icon: EntryIcon::Code,
        name: "GNU Makefile",
        mime: Some("text/x-makefile"),
        extension: None,
    },
    Rule {
        pattern: "cmakelists.txt",
        icon: EntryIcon::Config,
        name: "CMake build configuration",
        mime: Some("text/x-cmake"),
        extension: Some("txt"),
    },
    Rule {
        pattern: "justfile",
        icon: EntryIcon::Code,
        name: "Justfile",
        mime: None,
        extension: None,
    },
    Rule {
        pattern: "dockerfile",
        icon: EntryIcon::Config,
        name: "Dockerfile",
        mime: Some("text/x-dockerfile"),
        extension: None,
    },
    Rule {
        pattern: "containerfile",
        icon: EntryIcon::Config,
        name: "Containerfile",
        mime: Some("text/x-dockerfile"),
        extension: None,
    },
    Rule {
        pattern: "vagrantfile",
        icon: EntryIcon::Config,
        name: "Vagrantfile",
        mime: None,
        extension: None,
    },
    Rule {
        pattern: "cargo.toml",
        icon: EntryIcon::Config,
        name: "Cargo manifest",
        mime: Some("application/toml"),
        extension: Some("toml"),
    },
    Rule {
        pattern: "cargo.lock",
        icon: EntryIcon::Config,
        name: "Cargo lockfile",
        mime: None,
        extension: Some("lock"),
    },
    Rule {
        pattern: "package.json",
        icon: EntryIcon::Config,
        name: "Node.js package manifest",
        mime: Some("application/json"),
        extension: Some("json"),
    },
    Rule {
        pattern: "package-lock.json",
        icon: EntryIcon::Config,
        name: "npm lockfile",
        mime: Some("application/json"),
        extension: Some("json"),
    },
    Rule {
        pattern: "pnpm-lock.yaml",
        icon: EntryIcon::Config,
        name: "pnpm lockfile",
        mime: Some("application/yaml"),
        extension: Some("yaml"),
    },
    Rule {
        pattern: "yarn.lock",
        icon: EntryIcon::Config,
        name: "Yarn lockfile",
        mime: None,
        extension: Some("lock"),
    },
    Rule {
        pattern: "go.mod",
        icon: EntryIcon::Config,
        name: "Go module manifest",
        mime: None,
        extension: Some("mod"),
    },
    Rule {
        pattern: "go.sum",
        icon: EntryIcon::Config,
        name: "Go module checksums",
        mime: None,
        extension: Some("sum"),
    },
    Rule {
        pattern: "pyproject.toml",
        icon: EntryIcon::Config,
        name: "Python project manifest",
        mime: Some("application/toml"),
        extension: Some("toml"),
    },
    Rule {
        pattern: "requirements.txt",
        icon: EntryIcon::Config,
        name: "Python requirements",
        mime: Some("text/plain"),
        extension: Some("txt"),
    },
    Rule {
        pattern: "pipfile",
        icon: EntryIcon::Config,
        name: "Pipenv manifest",
        mime: Some("application/toml"),
        extension: None,
    },
    Rule {
        pattern: "gemfile",
        icon: EntryIcon::Config,
        name: "Ruby Bundler manifest",
        mime: None,
        extension: None,
    },
    Rule {
        pattern: "flake.nix",
        icon: EntryIcon::Config,
        name: "Nix flake",
        mime: None,
        extension: Some("nix"),
    },
    Rule {
        pattern: ".gitignore",
        icon: EntryIcon::Config,
        name: "Git ignore rules",
        mime: None,
        extension: None,
    },
    Rule {
        pattern: ".gitattributes",
        icon: EntryIcon::Config,
        name: "Git attributes",
        mime: None,
        extension: None,
    },
    Rule {
        pattern: ".gitmodules",
        icon: EntryIcon::Config,
        name: "Git submodules configuration",
        mime: None,
        extension: None,
    },
    Rule {
        pattern: ".editorconfig",
        icon: EntryIcon::Config,
        name: "EditorConfig settings",
        mime: None,
        extension: None,
    },
    Rule {
        pattern: ".dockerignore",
        icon: EntryIcon::Config,
        name: "Docker ignore rules",
        mime: None,
        extension: None,
    },
    Rule {
        pattern: ".env",
        icon: EntryIcon::Config,
        name: "Environment configuration",
        mime: None,
        extension: None,
    },
    Rule {
        pattern: ".env.local",
        icon: EntryIcon::Config,
        name: "Local environment configuration",
        mime: None,
        extension: None,
    },
    Rule {
        pattern: ".env.example",
        icon: EntryIcon::Config,
        name: "Example environment configuration",
        mime: None,
        extension: None,
    },
    Rule {
        pattern: "readme",
        icon: EntryIcon::Text,
        name: "README document",
        mime: Some("text/plain"),
        extension: None,
    },
    Rule {
        pattern: "readme.md",
        icon: EntryIcon::Text,
        name: "README Markdown document",
        mime: Some("text/markdown"),
        extension: Some("md"),
    },
    Rule {
        pattern: "license",
        icon: EntryIcon::Text,
        name: "Software license",
        mime: Some("text/plain"),
        extension: None,
    },
    Rule {
        pattern: "license.md",
        icon: EntryIcon::Text,
        name: "Software license",
        mime: Some("text/markdown"),
        extension: Some("md"),
    },
    Rule {
        pattern: "copying",
        icon: EntryIcon::Text,
        name: "Software license",
        mime: Some("text/plain"),
        extension: None,
    },
    Rule {
        pattern: "changelog",
        icon: EntryIcon::Text,
        name: "Changelog",
        mime: Some("text/plain"),
        extension: None,
    },
    Rule {
        pattern: "changelog.md",
        icon: EntryIcon::Text,
        name: "Changelog",
        mime: Some("text/markdown"),
        extension: Some("md"),
    },
    Rule {
        pattern: "authors",
        icon: EntryIcon::Text,
        name: "Authors list",
        mime: Some("text/plain"),
        extension: None,
    },
    Rule {
        pattern: "contributing.md",
        icon: EntryIcon::Text,
        name: "Contributing guide",
        mime: Some("text/markdown"),
        extension: Some("md"),
    },
];

const CURATED_COMPOUND_SUFFIXES: &[Rule] = &[
    Rule {
        pattern: ".tar.gz",
        icon: EntryIcon::Archive,
        name: "Gzip-compressed tar archive",
        mime: Some("application/gzip"),
        extension: Some("tar.gz"),
    },
    Rule {
        pattern: ".tar.bz2",
        icon: EntryIcon::Archive,
        name: "Bzip2-compressed tar archive",
        mime: Some("application/x-bzip2"),
        extension: Some("tar.bz2"),
    },
    Rule {
        pattern: ".tar.xz",
        icon: EntryIcon::Archive,
        name: "XZ-compressed tar archive",
        mime: Some("application/x-xz"),
        extension: Some("tar.xz"),
    },
    Rule {
        pattern: ".tar.zst",
        icon: EntryIcon::Archive,
        name: "Zstandard-compressed tar archive",
        mime: Some("application/zstd"),
        extension: Some("tar.zst"),
    },
    Rule {
        pattern: ".tar.lz4",
        icon: EntryIcon::Archive,
        name: "LZ4-compressed tar archive",
        mime: Some("application/x-lz4"),
        extension: Some("tar.lz4"),
    },
    Rule {
        pattern: ".tar.lz",
        icon: EntryIcon::Archive,
        name: "Lzip-compressed tar archive",
        mime: Some("application/x-lzip"),
        extension: Some("tar.lz"),
    },
    Rule {
        pattern: ".tar.br",
        icon: EntryIcon::Archive,
        name: "Brotli-compressed tar archive",
        mime: Some("application/x-brotli"),
        extension: Some("tar.br"),
    },
    Rule {
        pattern: ".d.ts",
        icon: EntryIcon::Code,
        name: "TypeScript declaration",
        mime: Some("text/typescript"),
        extension: Some("d.ts"),
    },
    Rule {
        pattern: ".d.mts",
        icon: EntryIcon::Code,
        name: "TypeScript ES module declaration",
        mime: Some("text/typescript"),
        extension: Some("d.mts"),
    },
    Rule {
        pattern: ".d.cts",
        icon: EntryIcon::Code,
        name: "TypeScript CommonJS declaration",
        mime: Some("text/typescript"),
        extension: Some("d.cts"),
    },
    Rule {
        pattern: ".c.j2",
        icon: EntryIcon::Code,
        name: "Jinja2 C template",
        mime: Some("text/x-c"),
        extension: Some("c.j2"),
    },
    Rule {
        pattern: ".h.j2",
        icon: EntryIcon::Code,
        name: "Jinja2 C header template",
        mime: Some("text/x-c"),
        extension: Some("h.j2"),
    },
    Rule {
        pattern: ".min.js",
        icon: EntryIcon::Code,
        name: "Minified JavaScript",
        mime: Some("text/javascript"),
        extension: Some("min.js"),
    },
    Rule {
        pattern: ".min.css",
        icon: EntryIcon::Code,
        name: "Minified CSS",
        mime: Some("text/css"),
        extension: Some("min.css"),
    },
];

/// Resolve an entry's icon and file-type metadata.
///
/// Non-file entries (`Directory`, `Symlink`, `Other`) are classified strictly from
/// `kind` with zero filesystem I/O. Regular files match exact basenames, curated
/// compound suffixes and extensions, then `mime_guess2`. Only when `policy` is
/// [`ProbePolicy::ProbeUnknownLocal`] and the category is still [`EntryIcon::File`]
/// will up to 8 KiB be read from disk for `file-format` magic-byte probing.
pub fn resolve_entry(path: &Path, kind: EntryKind, policy: ProbePolicy) -> ResolvedFileType {
    match kind {
        EntryKind::Directory => {
            return ResolvedFileType {
                icon: EntryIcon::Directory,
                name: Some("Directory"),
                mime: None,
                extension: None,
                probed: false,
            };
        }
        EntryKind::Symlink => {
            return ResolvedFileType {
                icon: EntryIcon::Symlink,
                name: Some("Symbolic link"),
                mime: None,
                extension: None,
                probed: false,
            };
        }
        EntryKind::Other => {
            return ResolvedFileType {
                icon: EntryIcon::Special,
                name: Some("Special file"),
                mime: None,
                extension: None,
                probed: false,
            };
        }
        EntryKind::File => {}
    }

    let mut fallback = ResolvedFileType {
        icon: EntryIcon::File,
        name: None,
        mime: None,
        extension: None,
        probed: false,
    };

    if let Some(name_bytes) = path.file_name().map(|name| name.as_encoded_bytes()) {
        // 1. Exact basename match (ASCII case-insensitive, safe on non-UTF-8).
        if let Some(rule) = EXACT_BASENAMES
            .iter()
            .find(|rule| name_bytes.eq_ignore_ascii_case(rule.pattern.as_bytes()))
        {
            return ResolvedFileType {
                icon: rule.icon,
                name: Some(rule.name),
                mime: rule.mime,
                extension: rule.extension,
                probed: false,
            };
        }

        // 2. Curated compound suffixes (choose the longest match with a non-empty stem).
        if let Some(rule) = CURATED_COMPOUND_SUFFIXES
            .iter()
            .filter(|rule| {
                name_bytes.len() > rule.pattern.len()
                    && name_bytes[name_bytes.len() - rule.pattern.len()..]
                        .eq_ignore_ascii_case(rule.pattern.as_bytes())
            })
            .max_by_key(|rule| rule.pattern.len())
        {
            return ResolvedFileType {
                icon: rule.icon,
                name: Some(rule.name),
                mime: rule.mime,
                extension: rule.extension,
                probed: false,
            };
        }

        // 3. Single extension lookup (curated table, then mime_guess2 fallback).
        if let Some(ext_bytes) = single_extension_bytes(name_bytes)
            && !ext_bytes.iter().all(u8::is_ascii_digit)
            && let Ok(ext_str) = std::str::from_utf8(ext_bytes)
        {
            let ext_lower = LowercaseExt::from_str(ext_str);
            let ext_lower = ext_lower.as_str();
            if let Some((canonical_ext, icon, name, mime)) = curated_extension(ext_lower) {
                return ResolvedFileType {
                    icon,
                    name: Some(name),
                    mime: mime.or_else(|| mime_guess2::from_ext(canonical_ext).first_raw()),
                    extension: Some(canonical_ext),
                    probed: false,
                };
            }

            if let Some(mime) = mime_guess2::from_ext(ext_lower).first_raw() {
                let icon = icon_for_mime(mime);
                let formats = FileFormat::from_media_type(mime);
                let ff = formats
                    .iter()
                    .find(|f| f.extension().eq_ignore_ascii_case(ext_lower))
                    .or_else(|| (formats.len() == 1).then(|| &formats[0]));
                let resolved = ResolvedFileType {
                    icon,
                    name: ff.map(FileFormat::name),
                    mime: Some(mime),
                    extension: ff.map(FileFormat::extension).filter(|ext| !ext.is_empty()),
                    probed: false,
                };
                if icon != EntryIcon::File {
                    return resolved;
                }
                fallback = resolved;
            }
        }
    }

    // 4. Bounded local magic-byte probing when category is still EntryIcon::File.
    if policy == ProbePolicy::ProbeUnknownLocal
        && let Some(probed) = probe_local_file(path)
    {
        return probed;
    }

    fallback
}

/// Extract the final `.ext` bytes from an encoded filename, matching `Path::extension`
/// semantics (a leading dot alone is not an extension, and a trailing dot is empty).
fn single_extension_bytes(name_bytes: &[u8]) -> Option<&[u8]> {
    let dot = name_bytes.iter().rposition(|&b| b == b'.')?;
    (dot > 0 && dot + 1 < name_bytes.len()).then_some(&name_bytes[dot + 1..])
}

/// ASCII-lowercased extension avoiding heap allocation for lowercase inputs and
/// uppercase extensions up to [`STACK_EXT_LEN`] bytes.
enum LowercaseExt<'a> {
    Borrowed(&'a str),
    Stack {
        buf: [u8; STACK_EXT_LEN],
        len: usize,
    },
    Owned(String),
}

impl<'a> LowercaseExt<'a> {
    fn from_str(ext: &'a str) -> Self {
        if !ext.bytes().any(|b| b.is_ascii_uppercase()) {
            return Self::Borrowed(ext);
        }
        if ext.len() <= STACK_EXT_LEN {
            let mut buf = [0u8; STACK_EXT_LEN];
            for (dst, &src) in buf.iter_mut().zip(ext.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            Self::Stack {
                buf,
                len: ext.len(),
            }
        } else {
            Self::Owned(ext.to_ascii_lowercase())
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(s) => s,
            Self::Stack { buf, len } => {
                // `ext` was valid UTF-8 and ASCII lowercasing only transforms
                // `b'A'..=b'Z'` to `b'a'..=b'z'`, preserving UTF-8 validity.
                std::str::from_utf8(&buf[..*len]).expect("ASCII lowercasing preserves UTF-8")
            }
            Self::Owned(s) => s.as_str(),
        }
    }
}

fn curated_extension(
    ext: &str,
) -> Option<(&'static str, EntryIcon, &'static str, Option<&'static str>)> {
    let hit: (&'static str, EntryIcon, &'static str, Option<&'static str>) = match ext {
        // Code
        "rs" => ("rs", EntryIcon::Code, "Rust source", Some("text/x-rust")),
        "c" => ("c", EntryIcon::Code, "C source", Some("text/x-c")),
        "h" => ("h", EntryIcon::Code, "C header", Some("text/x-c")),
        "cc" => ("cc", EntryIcon::Code, "C++ source", Some("text/x-c++")),
        "cpp" => ("cpp", EntryIcon::Code, "C++ source", Some("text/x-c++")),
        "cxx" => ("cxx", EntryIcon::Code, "C++ source", Some("text/x-c++")),
        "hh" => ("hh", EntryIcon::Code, "C++ header", Some("text/x-c++")),
        "hpp" => ("hpp", EntryIcon::Code, "C++ header", Some("text/x-c++")),
        "hxx" => ("hxx", EntryIcon::Code, "C++ header", Some("text/x-c++")),
        "m" => ("m", EntryIcon::Code, "Objective-C source", None),
        "mm" => ("mm", EntryIcon::Code, "Objective-C++ source", None),
        "go" => ("go", EntryIcon::Code, "Go source", Some("text/x-go")),
        "py" => (
            "py",
            EntryIcon::Code,
            "Python source",
            Some("text/x-python"),
        ),
        "pyi" => (
            "pyi",
            EntryIcon::Code,
            "Python type stub",
            Some("text/x-python"),
        ),
        "pyw" => (
            "pyw",
            EntryIcon::Code,
            "Python source",
            Some("text/x-python"),
        ),
        "js" => (
            "js",
            EntryIcon::Code,
            "JavaScript source",
            Some("text/javascript"),
        ),
        "mjs" => (
            "mjs",
            EntryIcon::Code,
            "JavaScript ES module",
            Some("text/javascript"),
        ),
        "cjs" => (
            "cjs",
            EntryIcon::Code,
            "JavaScript CommonJS module",
            Some("text/javascript"),
        ),
        "jsx" => (
            "jsx",
            EntryIcon::Code,
            "JavaScript JSX source",
            Some("text/jsx"),
        ),
        "ts" => (
            "ts",
            EntryIcon::Code,
            "TypeScript source",
            Some("text/typescript"),
        ),
        "mts" => (
            "mts",
            EntryIcon::Code,
            "TypeScript ES module",
            Some("text/typescript"),
        ),
        "cts" => (
            "cts",
            EntryIcon::Code,
            "TypeScript CommonJS module",
            Some("text/typescript"),
        ),
        "tsx" => (
            "tsx",
            EntryIcon::Code,
            "TypeScript TSX source",
            Some("text/tsx"),
        ),
        "java" => (
            "java",
            EntryIcon::Code,
            "Java source",
            Some("text/x-java-source"),
        ),
        "kt" => ("kt", EntryIcon::Code, "Kotlin source", None),
        "kts" => ("kts", EntryIcon::Code, "Kotlin script", None),
        "scala" => ("scala", EntryIcon::Code, "Scala source", None),
        "cs" => ("cs", EntryIcon::Code, "C# source", None),
        "fs" => ("fs", EntryIcon::Code, "F# source", None),
        "fsx" => ("fsx", EntryIcon::Code, "F# script", None),
        "swift" => ("swift", EntryIcon::Code, "Swift source", None),
        "rb" => ("rb", EntryIcon::Code, "Ruby source", Some("text/x-ruby")),
        "php" => (
            "php",
            EntryIcon::Code,
            "PHP source",
            Some("application/x-httpd-php"),
        ),
        "pl" => ("pl", EntryIcon::Code, "Perl script", Some("text/x-perl")),
        "pm" => ("pm", EntryIcon::Code, "Perl module", Some("text/x-perl")),
        "lua" => ("lua", EntryIcon::Code, "Lua script", Some("text/x-lua")),
        "zig" => ("zig", EntryIcon::Code, "Zig source", None),
        "nim" => ("nim", EntryIcon::Code, "Nim source", None),
        "ex" => ("ex", EntryIcon::Code, "Elixir source", None),
        "exs" => ("exs", EntryIcon::Code, "Elixir script", None),
        "erl" => ("erl", EntryIcon::Code, "Erlang source", None),
        "hrl" => ("hrl", EntryIcon::Code, "Erlang header", None),
        "hs" => ("hs", EntryIcon::Code, "Haskell source", None),
        "ml" => ("ml", EntryIcon::Code, "OCaml source", None),
        "mli" => ("mli", EntryIcon::Code, "OCaml interface", None),
        "clj" => ("clj", EntryIcon::Code, "Clojure source", None),
        "cljs" => ("cljs", EntryIcon::Code, "ClojureScript source", None),
        "cljc" => ("cljc", EntryIcon::Code, "Clojure source", None),
        "r" => ("r", EntryIcon::Code, "R script", None),
        "jl" => ("jl", EntryIcon::Code, "Julia source", None),
        "dart" => ("dart", EntryIcon::Code, "Dart source", None),
        "groovy" => ("groovy", EntryIcon::Code, "Groovy source", None),
        "v" => ("v", EntryIcon::Code, "Verilog source", None),
        "sv" => ("sv", EntryIcon::Code, "SystemVerilog source", None),
        "vhdl" => ("vhdl", EntryIcon::Code, "VHDL source", None),
        "asm" => ("asm", EntryIcon::Code, "Assembly source", None),
        "s" => ("s", EntryIcon::Code, "Assembly source", None),
        "sh" => (
            "sh",
            EntryIcon::Code,
            "Shell script",
            Some("text/x-shellscript"),
        ),
        "bash" => (
            "bash",
            EntryIcon::Code,
            "Bash script",
            Some("text/x-shellscript"),
        ),
        "zsh" => (
            "zsh",
            EntryIcon::Code,
            "Zsh script",
            Some("text/x-shellscript"),
        ),
        "fish" => (
            "fish",
            EntryIcon::Code,
            "Fish script",
            Some("text/x-shellscript"),
        ),
        "ksh" => (
            "ksh",
            EntryIcon::Code,
            "Korn shell script",
            Some("text/x-shellscript"),
        ),
        "ps1" => ("ps1", EntryIcon::Code, "PowerShell script", None),
        "psm1" => ("psm1", EntryIcon::Code, "PowerShell module", None),
        "psd1" => ("psd1", EntryIcon::Code, "PowerShell data file", None),
        "bat" => ("bat", EntryIcon::Code, "Windows batch script", None),
        "cmd" => ("cmd", EntryIcon::Code, "Windows command script", None),
        "html" => ("html", EntryIcon::Code, "HTML document", Some("text/html")),
        "htm" => ("htm", EntryIcon::Code, "HTML document", Some("text/html")),
        "css" => ("css", EntryIcon::Code, "CSS stylesheet", Some("text/css")),
        "scss" => ("scss", EntryIcon::Code, "SCSS stylesheet", None),
        "sass" => ("sass", EntryIcon::Code, "Sass stylesheet", None),
        "less" => ("less", EntryIcon::Code, "Less stylesheet", None),
        "vue" => ("vue", EntryIcon::Code, "Vue component", None),
        "svelte" => ("svelte", EntryIcon::Code, "Svelte component", None),
        "astro" => ("astro", EntryIcon::Code, "Astro component", None),
        "graphql" => ("graphql", EntryIcon::Code, "GraphQL schema", None),
        "gql" => ("gql", EntryIcon::Code, "GraphQL query", None),
        "proto" => (
            "proto",
            EntryIcon::Code,
            "Protocol Buffers definition",
            None,
        ),
        "thrift" => ("thrift", EntryIcon::Code, "Apache Thrift definition", None),
        "j2" => ("j2", EntryIcon::Code, "Jinja2 template", None),
        "jinja" => ("jinja", EntryIcon::Code, "Jinja2 template", None),
        "jinja2" => ("jinja2", EntryIcon::Code, "Jinja2 template", None),
        "nix" => ("nix", EntryIcon::Code, "Nix expression", None),
        "cmake" => (
            "cmake",
            EntryIcon::Code,
            "CMake script",
            Some("text/x-cmake"),
        ),
        "mk" => (
            "mk",
            EntryIcon::Code,
            "Makefile fragment",
            Some("text/x-makefile"),
        ),
        "wat" => ("wat", EntryIcon::Code, "WebAssembly text", None),
        "glsl" => ("glsl", EntryIcon::Code, "GLSL shader", None),
        "wgsl" => ("wgsl", EntryIcon::Code, "WGSL shader", None),
        "hlsl" => ("hlsl", EntryIcon::Code, "HLSL shader", None),
        "sol" => ("sol", EntryIcon::Code, "Solidity smart contract", None),
        "awk" => ("awk", EntryIcon::Code, "AWK script", None),
        "vim" => ("vim", EntryIcon::Code, "Vim script", None),
        "el" => ("el", EntryIcon::Code, "Emacs Lisp source", None),

        // Config
        "toml" => (
            "toml",
            EntryIcon::Config,
            "TOML configuration",
            Some("application/toml"),
        ),
        "yaml" => (
            "yaml",
            EntryIcon::Config,
            "YAML configuration",
            Some("application/yaml"),
        ),
        "yml" => (
            "yml",
            EntryIcon::Config,
            "YAML configuration",
            Some("application/yaml"),
        ),
        "json" => (
            "json",
            EntryIcon::Config,
            "JSON data",
            Some("application/json"),
        ),
        "jsonc" => (
            "jsonc",
            EntryIcon::Config,
            "JSON with Comments",
            Some("application/json"),
        ),
        "json5" => (
            "json5",
            EntryIcon::Config,
            "JSON5 data",
            Some("application/json"),
        ),
        "jsonl" => (
            "jsonl",
            EntryIcon::Config,
            "JSON Lines data",
            Some("application/x-ndjson"),
        ),
        "ndjson" => (
            "ndjson",
            EntryIcon::Config,
            "Newline-delimited JSON",
            Some("application/x-ndjson"),
        ),
        "xml" => (
            "xml",
            EntryIcon::Config,
            "XML document",
            Some("application/xml"),
        ),
        "xsd" => (
            "xsd",
            EntryIcon::Config,
            "XML Schema",
            Some("application/xml"),
        ),
        "xsl" => (
            "xsl",
            EntryIcon::Config,
            "XSLT stylesheet",
            Some("application/xslt+xml"),
        ),
        "xslt" => (
            "xslt",
            EntryIcon::Config,
            "XSLT stylesheet",
            Some("application/xslt+xml"),
        ),
        "plist" => (
            "plist",
            EntryIcon::Config,
            "Apple Property List",
            Some("application/x-plist"),
        ),
        "ini" => ("ini", EntryIcon::Config, "INI configuration", None),
        "cfg" => ("cfg", EntryIcon::Config, "Configuration file", None),
        "conf" => ("conf", EntryIcon::Config, "Configuration file", None),
        "cnf" => ("cnf", EntryIcon::Config, "Configuration file", None),
        "env" => ("env", EntryIcon::Config, "Environment configuration", None),
        "properties" => (
            "properties",
            EntryIcon::Config,
            "Properties configuration",
            None,
        ),
        "lock" => ("lock", EntryIcon::Config, "Lockfile", None),
        "tf" => ("tf", EntryIcon::Config, "Terraform configuration", None),
        "tfvars" => ("tfvars", EntryIcon::Config, "Terraform variables", None),
        "hcl" => ("hcl", EntryIcon::Config, "HCL configuration", None),
        "service" => ("service", EntryIcon::Config, "systemd service unit", None),
        "socket" => ("socket", EntryIcon::Config, "systemd socket unit", None),
        "timer" => ("timer", EntryIcon::Config, "systemd timer unit", None),
        "target" => ("target", EntryIcon::Config, "systemd target unit", None),
        "desktop" => ("desktop", EntryIcon::Config, "Desktop entry", None),
        "reg" => ("reg", EntryIcon::Config, "Windows registry file", None),
        "ron" => ("ron", EntryIcon::Config, "RON configuration", None),
        "kdl" => ("kdl", EntryIcon::Config, "KDL document", None),
        "cue" => ("cue", EntryIcon::Config, "CUE configuration", None),
        "dhall" => ("dhall", EntryIcon::Config, "Dhall configuration", None),

        // Text
        "txt" => ("txt", EntryIcon::Text, "Plain text", Some("text/plain")),
        "text" => ("text", EntryIcon::Text, "Plain text", Some("text/plain")),
        "md" => (
            "md",
            EntryIcon::Text,
            "Markdown document",
            Some("text/markdown"),
        ),
        "markdown" => (
            "markdown",
            EntryIcon::Text,
            "Markdown document",
            Some("text/markdown"),
        ),
        "mdx" => ("mdx", EntryIcon::Text, "MDX document", Some("text/mdx")),
        "rst" => (
            "rst",
            EntryIcon::Text,
            "reStructuredText document",
            Some("text/x-rst"),
        ),
        "adoc" => (
            "adoc",
            EntryIcon::Text,
            "AsciiDoc document",
            Some("text/asciidoc"),
        ),
        "asciidoc" => (
            "asciidoc",
            EntryIcon::Text,
            "AsciiDoc document",
            Some("text/asciidoc"),
        ),
        "org" => ("org", EntryIcon::Text, "Org-mode document", None),
        "log" => ("log", EntryIcon::Text, "Log file", Some("text/plain")),
        "diff" => ("diff", EntryIcon::Text, "Diff patch", Some("text/x-diff")),
        "patch" => ("patch", EntryIcon::Text, "Patch file", Some("text/x-diff")),
        "nfo" => ("nfo", EntryIcon::Text, "Info text", Some("text/x-nfo")),
        "srt" => (
            "srt",
            EntryIcon::Text,
            "SubRip subtitles",
            Some("application/x-subrip"),
        ),
        "vtt" => ("vtt", EntryIcon::Text, "WebVTT subtitles", Some("text/vtt")),
        "ass" => (
            "ass",
            EntryIcon::Text,
            "Advanced SubStation Alpha subtitles",
            None,
        ),
        "ssa" => ("ssa", EntryIcon::Text, "SubStation Alpha subtitles", None),
        "sub" => ("sub", EntryIcon::Text, "Subtitle file", None),
        "ics" => (
            "ics",
            EntryIcon::Text,
            "iCalendar file",
            Some("text/calendar"),
        ),
        "vcf" => ("vcf", EntryIcon::Text, "vCard contact", Some("text/vcard")),

        // Document
        "pdf" => (
            "pdf",
            EntryIcon::Document,
            "PDF document",
            Some("application/pdf"),
        ),
        "doc" => (
            "doc",
            EntryIcon::Document,
            "Microsoft Word document",
            Some("application/msword"),
        ),
        "docx" => (
            "docx",
            EntryIcon::Document,
            "Microsoft Word document",
            Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        ),
        "docm" => (
            "docm",
            EntryIcon::Document,
            "Microsoft Word macro document",
            None,
        ),
        "odt" => (
            "odt",
            EntryIcon::Document,
            "OpenDocument text",
            Some("application/vnd.oasis.opendocument.text"),
        ),
        "rtf" => (
            "rtf",
            EntryIcon::Document,
            "Rich Text Format document",
            Some("application/rtf"),
        ),
        "pages" => ("pages", EntryIcon::Document, "Apple Pages document", None),
        "ppt" => (
            "ppt",
            EntryIcon::Document,
            "Microsoft PowerPoint presentation",
            Some("application/vnd.ms-powerpoint"),
        ),
        "pptx" => (
            "pptx",
            EntryIcon::Document,
            "Microsoft PowerPoint presentation",
            Some("application/vnd.openxmlformats-officedocument.presentationml.presentation"),
        ),
        "odp" => (
            "odp",
            EntryIcon::Document,
            "OpenDocument presentation",
            Some("application/vnd.oasis.opendocument.presentation"),
        ),
        "epub" => (
            "epub",
            EntryIcon::Document,
            "EPUB e-book",
            Some("application/epub+zip"),
        ),
        "mobi" => ("mobi", EntryIcon::Document, "Mobipocket e-book", None),
        "azw" => ("azw", EntryIcon::Document, "Kindle e-book", None),
        "azw3" => ("azw3", EntryIcon::Document, "Kindle e-book", None),
        "djvu" => (
            "djvu",
            EntryIcon::Document,
            "DjVu document",
            Some("image/vnd.djvu"),
        ),
        "tex" => (
            "tex",
            EntryIcon::Document,
            "TeX document",
            Some("application/x-tex"),
        ),
        "latex" => (
            "latex",
            EntryIcon::Document,
            "LaTeX document",
            Some("application/x-latex"),
        ),
        "bib" => ("bib", EntryIcon::Document, "BibTeX bibliography", None),
        "ps" => (
            "ps",
            EntryIcon::Document,
            "PostScript document",
            Some("application/postscript"),
        ),
        "eps" => (
            "eps",
            EntryIcon::Document,
            "Encapsulated PostScript",
            Some("application/postscript"),
        ),
        "xps" => ("xps", EntryIcon::Document, "OpenXPS document", None),
        "oxps" => ("oxps", EntryIcon::Document, "OpenXPS document", None),
        "chm" => ("chm", EntryIcon::Document, "Compiled HTML Help", None),
        "man" => ("man", EntryIcon::Document, "Manual page", None),

        // Spreadsheet
        "csv" => (
            "csv",
            EntryIcon::Spreadsheet,
            "CSV spreadsheet",
            Some("text/csv"),
        ),
        "tsv" => (
            "tsv",
            EntryIcon::Spreadsheet,
            "TSV spreadsheet",
            Some("text/tab-separated-values"),
        ),
        "xls" => (
            "xls",
            EntryIcon::Spreadsheet,
            "Microsoft Excel spreadsheet",
            Some("application/vnd.ms-excel"),
        ),
        "xlsx" => (
            "xlsx",
            EntryIcon::Spreadsheet,
            "Microsoft Excel spreadsheet",
            Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        ),
        "xlsm" => (
            "xlsm",
            EntryIcon::Spreadsheet,
            "Microsoft Excel macro spreadsheet",
            None,
        ),
        "xlsb" => (
            "xlsb",
            EntryIcon::Spreadsheet,
            "Microsoft Excel binary spreadsheet",
            None,
        ),
        "ods" => (
            "ods",
            EntryIcon::Spreadsheet,
            "OpenDocument spreadsheet",
            Some("application/vnd.oasis.opendocument.spreadsheet"),
        ),
        "numbers" => (
            "numbers",
            EntryIcon::Spreadsheet,
            "Apple Numbers spreadsheet",
            None,
        ),

        // Archive
        "tar" => (
            "tar",
            EntryIcon::Archive,
            "TAR archive",
            Some("application/x-tar"),
        ),
        "zip" => (
            "zip",
            EntryIcon::Archive,
            "ZIP archive",
            Some("application/zip"),
        ),
        "gz" => (
            "gz",
            EntryIcon::Archive,
            "Gzip archive",
            Some("application/gzip"),
        ),
        "gzip" => (
            "gzip",
            EntryIcon::Archive,
            "Gzip archive",
            Some("application/gzip"),
        ),
        "tgz" => (
            "tgz",
            EntryIcon::Archive,
            "Gzip-compressed tar archive",
            Some("application/gzip"),
        ),
        "bz2" => (
            "bz2",
            EntryIcon::Archive,
            "Bzip2 archive",
            Some("application/x-bzip2"),
        ),
        "bzip2" => (
            "bzip2",
            EntryIcon::Archive,
            "Bzip2 archive",
            Some("application/x-bzip2"),
        ),
        "tbz2" => (
            "tbz2",
            EntryIcon::Archive,
            "Bzip2-compressed tar archive",
            Some("application/x-bzip2"),
        ),
        "xz" => (
            "xz",
            EntryIcon::Archive,
            "XZ archive",
            Some("application/x-xz"),
        ),
        "txz" => (
            "txz",
            EntryIcon::Archive,
            "XZ-compressed tar archive",
            Some("application/x-xz"),
        ),
        "zst" => (
            "zst",
            EntryIcon::Archive,
            "Zstandard archive",
            Some("application/zstd"),
        ),
        "zstd" => (
            "zstd",
            EntryIcon::Archive,
            "Zstandard archive",
            Some("application/zstd"),
        ),
        "tzst" => (
            "tzst",
            EntryIcon::Archive,
            "Zstandard-compressed tar archive",
            Some("application/zstd"),
        ),
        "lz4" => (
            "lz4",
            EntryIcon::Archive,
            "LZ4 compressed archive",
            Some("application/x-lz4"),
        ),
        "lz" => (
            "lz",
            EntryIcon::Archive,
            "Lzip compressed archive",
            Some("application/x-lzip"),
        ),
        "lzma" => (
            "lzma",
            EntryIcon::Archive,
            "LZMA compressed archive",
            Some("application/x-lzma"),
        ),
        "br" => (
            "br",
            EntryIcon::Archive,
            "Brotli compressed archive",
            Some("application/x-brotli"),
        ),
        "7z" => (
            "7z",
            EntryIcon::Archive,
            "7-Zip archive",
            Some("application/x-7z-compressed"),
        ),
        "rar" => (
            "rar",
            EntryIcon::Archive,
            "RAR archive",
            Some("application/vnd.rar"),
        ),
        "cab" => (
            "cab",
            EntryIcon::Archive,
            "Windows Cabinet archive",
            Some("application/vnd.ms-cab-compressed"),
        ),
        "cpio" => (
            "cpio",
            EntryIcon::Archive,
            "CPIO archive",
            Some("application/x-cpio"),
        ),
        "deb" => (
            "deb",
            EntryIcon::Archive,
            "Debian package",
            Some("application/vnd.debian.binary-package"),
        ),
        "rpm" => (
            "rpm",
            EntryIcon::Archive,
            "RPM package",
            Some("application/x-rpm"),
        ),
        "apk" => (
            "apk",
            EntryIcon::Archive,
            "Android package",
            Some("application/vnd.android.package-archive"),
        ),
        "ipa" => ("ipa", EntryIcon::Archive, "iOS app package", None),
        "jar" => (
            "jar",
            EntryIcon::Archive,
            "Java archive",
            Some("application/java-archive"),
        ),
        "war" => (
            "war",
            EntryIcon::Archive,
            "Java Web Application archive",
            Some("application/java-archive"),
        ),
        "ear" => (
            "ear",
            EntryIcon::Archive,
            "Java Enterprise archive",
            Some("application/java-archive"),
        ),
        "whl" => (
            "whl",
            EntryIcon::Archive,
            "Python wheel package",
            Some("application/zip"),
        ),
        "crate" => (
            "crate",
            EntryIcon::Archive,
            "Cargo crate archive",
            Some("application/gzip"),
        ),
        "nupkg" => (
            "nupkg",
            EntryIcon::Archive,
            "NuGet package",
            Some("application/zip"),
        ),
        "pkg" => ("pkg", EntryIcon::Archive, "Installer package", None),
        "msi" => (
            "msi",
            EntryIcon::Archive,
            "Windows Installer package",
            Some("application/x-msi"),
        ),
        "msix" => ("msix", EntryIcon::Archive, "Windows MSIX package", None),
        "appx" => ("appx", EntryIcon::Archive, "Windows App package", None),
        "snap" => ("snap", EntryIcon::Archive, "Snap package", None),
        "flatpak" => ("flatpak", EntryIcon::Archive, "Flatpak bundle", None),
        "appimage" => ("appimage", EntryIcon::Archive, "AppImage bundle", None),

        // Image
        "png" => ("png", EntryIcon::Image, "PNG image", Some("image/png")),
        "jpg" => ("jpg", EntryIcon::Image, "JPEG image", Some("image/jpeg")),
        "jpeg" => ("jpeg", EntryIcon::Image, "JPEG image", Some("image/jpeg")),
        "jpe" => ("jpe", EntryIcon::Image, "JPEG image", Some("image/jpeg")),
        "gif" => ("gif", EntryIcon::Image, "GIF image", Some("image/gif")),
        "webp" => ("webp", EntryIcon::Image, "WebP image", Some("image/webp")),
        "avif" => ("avif", EntryIcon::Image, "AVIF image", Some("image/avif")),
        "heic" => ("heic", EntryIcon::Image, "HEIF image", Some("image/heic")),
        "heif" => ("heif", EntryIcon::Image, "HEIF image", Some("image/heif")),
        "jxl" => ("jxl", EntryIcon::Image, "JPEG XL image", Some("image/jxl")),
        "svg" => (
            "svg",
            EntryIcon::Image,
            "SVG vector image",
            Some("image/svg+xml"),
        ),
        "svgz" => (
            "svgz",
            EntryIcon::Image,
            "Compressed SVG image",
            Some("image/svg+xml"),
        ),
        "bmp" => ("bmp", EntryIcon::Image, "BMP image", Some("image/bmp")),
        "ico" => ("ico", EntryIcon::Image, "Icon image", Some("image/x-icon")),
        "cur" => (
            "cur",
            EntryIcon::Image,
            "Cursor image",
            Some("image/x-icon"),
        ),
        "icns" => (
            "icns",
            EntryIcon::Image,
            "Apple icon image",
            Some("image/icns"),
        ),
        "tif" => ("tif", EntryIcon::Image, "TIFF image", Some("image/tiff")),
        "tiff" => ("tiff", EntryIcon::Image, "TIFF image", Some("image/tiff")),
        "psd" => (
            "psd",
            EntryIcon::Image,
            "Adobe Photoshop image",
            Some("image/vnd.adobe.photoshop"),
        ),
        "psb" => ("psb", EntryIcon::Image, "Adobe Photoshop Big image", None),
        "xcf" => ("xcf", EntryIcon::Image, "GIMP image", Some("image/x-xcf")),
        "ai" => ("ai", EntryIcon::Image, "Adobe Illustrator artwork", None),
        "fig" => ("fig", EntryIcon::Image, "Figma design", None),
        "dng" => ("dng", EntryIcon::Image, "Digital Negative RAW image", None),
        "cr2" => ("cr2", EntryIcon::Image, "Canon RAW image", None),
        "cr3" => ("cr3", EntryIcon::Image, "Canon RAW 3 image", None),
        "nef" => ("nef", EntryIcon::Image, "Nikon RAW image", None),
        "arw" => ("arw", EntryIcon::Image, "Sony RAW image", None),
        "tga" => ("tga", EntryIcon::Image, "TGA image", None),
        "dds" => ("dds", EntryIcon::Image, "DirectDraw Surface image", None),
        "exr" => ("exr", EntryIcon::Image, "OpenEXR image", None),
        "hdr" => ("hdr", EntryIcon::Image, "Radiance HDR image", None),
        "qoi" => ("qoi", EntryIcon::Image, "Quite OK Image", Some("image/qoi")),
        "stl" => ("stl", EntryIcon::Image, "STL 3D model", None),
        "fbx" => ("fbx", EntryIcon::Image, "FBX 3D model", None),
        "gltf" => (
            "gltf",
            EntryIcon::Image,
            "glTF 3D model",
            Some("model/gltf+json"),
        ),
        "glb" => (
            "glb",
            EntryIcon::Image,
            "Binary glTF 3D model",
            Some("model/gltf-binary"),
        ),
        "blend" => ("blend", EntryIcon::Image, "Blender 3D scene", None),
        "3mf" => ("3mf", EntryIcon::Image, "3D Manufacturing Format", None),

        // Audio
        "mp3" => ("mp3", EntryIcon::Audio, "MP3 audio", Some("audio/mpeg")),
        "wav" => ("wav", EntryIcon::Audio, "WAV audio", Some("audio/wav")),
        "wave" => ("wave", EntryIcon::Audio, "WAV audio", Some("audio/wav")),
        "flac" => (
            "flac",
            EntryIcon::Audio,
            "FLAC lossless audio",
            Some("audio/flac"),
        ),
        "ogg" => ("ogg", EntryIcon::Audio, "Ogg audio", Some("audio/ogg")),
        "oga" => ("oga", EntryIcon::Audio, "Ogg audio", Some("audio/ogg")),
        "opus" => ("opus", EntryIcon::Audio, "Opus audio", Some("audio/opus")),
        "m4a" => ("m4a", EntryIcon::Audio, "AAC audio", Some("audio/mp4")),
        "aac" => ("aac", EntryIcon::Audio, "AAC audio", Some("audio/aac")),
        "wma" => (
            "wma",
            EntryIcon::Audio,
            "Windows Media Audio",
            Some("audio/x-ms-wma"),
        ),
        "aif" => ("aif", EntryIcon::Audio, "AIFF audio", Some("audio/aiff")),
        "aiff" => ("aiff", EntryIcon::Audio, "AIFF audio", Some("audio/aiff")),
        "mid" => ("mid", EntryIcon::Audio, "MIDI audio", Some("audio/midi")),
        "midi" => ("midi", EntryIcon::Audio, "MIDI audio", Some("audio/midi")),
        "m3u" => (
            "m3u",
            EntryIcon::Audio,
            "M3U playlist",
            Some("audio/x-mpegurl"),
        ),
        "m3u8" => (
            "m3u8",
            EntryIcon::Audio,
            "M3U8 playlist",
            Some("application/vnd.apple.mpegurl"),
        ),
        "pls" => (
            "pls",
            EntryIcon::Audio,
            "PLS playlist",
            Some("audio/x-scpls"),
        ),
        "mka" => (
            "mka",
            EntryIcon::Audio,
            "Matroska audio",
            Some("audio/x-matroska"),
        ),
        "wv" => ("wv", EntryIcon::Audio, "WavPack audio", None),
        "ape" => ("ape", EntryIcon::Audio, "Monkey's Audio", None),

        // Video
        "mp4" => ("mp4", EntryIcon::Video, "MP4 video", Some("video/mp4")),
        "m4v" => ("m4v", EntryIcon::Video, "MP4 video", Some("video/x-m4v")),
        "mkv" => (
            "mkv",
            EntryIcon::Video,
            "Matroska video",
            Some("video/x-matroska"),
        ),
        "webm" => ("webm", EntryIcon::Video, "WebM video", Some("video/webm")),
        "mov" => (
            "mov",
            EntryIcon::Video,
            "QuickTime video",
            Some("video/quicktime"),
        ),
        "qt" => (
            "qt",
            EntryIcon::Video,
            "QuickTime video",
            Some("video/quicktime"),
        ),
        "avi" => (
            "avi",
            EntryIcon::Video,
            "AVI video",
            Some("video/x-msvideo"),
        ),
        "wmv" => (
            "wmv",
            EntryIcon::Video,
            "Windows Media Video",
            Some("video/x-ms-wmv"),
        ),
        "flv" => ("flv", EntryIcon::Video, "Flash video", Some("video/x-flv")),
        "mpg" => ("mpg", EntryIcon::Video, "MPEG video", Some("video/mpeg")),
        "mpeg" => ("mpeg", EntryIcon::Video, "MPEG video", Some("video/mpeg")),
        "m2ts" => (
            "m2ts",
            EntryIcon::Video,
            "MPEG-2 Transport Stream",
            Some("video/mp2t"),
        ),
        "vob" => (
            "vob",
            EntryIcon::Video,
            "DVD Video Object",
            Some("video/x-ms-vob"),
        ),
        "ogv" => ("ogv", EntryIcon::Video, "Ogg video", Some("video/ogg")),
        "3gp" => ("3gp", EntryIcon::Video, "3GPP video", Some("video/3gpp")),
        "asf" => (
            "asf",
            EntryIcon::Video,
            "Advanced Systems Format video",
            Some("video/x-ms-asf"),
        ),

        // Executable
        "exe" => (
            "exe",
            EntryIcon::Executable,
            "Windows executable",
            Some("application/vnd.microsoft.portable-executable"),
        ),
        "dll" => (
            "dll",
            EntryIcon::Executable,
            "Windows dynamic library",
            Some("application/vnd.microsoft.portable-executable"),
        ),
        "so" => (
            "so",
            EntryIcon::Executable,
            "Shared object library",
            Some("application/x-sharedlib"),
        ),
        "dylib" => (
            "dylib",
            EntryIcon::Executable,
            "macOS dynamic library",
            Some("application/x-mach-binary"),
        ),
        "a" => (
            "a",
            EntryIcon::Executable,
            "Static library",
            Some("application/x-archive"),
        ),
        "lib" => ("lib", EntryIcon::Executable, "Static library", None),
        "rlib" => ("rlib", EntryIcon::Executable, "Rust static library", None),
        "o" => (
            "o",
            EntryIcon::Executable,
            "Object file",
            Some("application/x-object"),
        ),
        "ko" => ("ko", EntryIcon::Executable, "Linux kernel module", None),
        "elf" => (
            "elf",
            EntryIcon::Executable,
            "ELF executable",
            Some("application/x-executable"),
        ),
        "wasm" => (
            "wasm",
            EntryIcon::Executable,
            "WebAssembly module",
            Some("application/wasm"),
        ),
        "com" => ("com", EntryIcon::Executable, "DOS executable", None),
        "sys" => ("sys", EntryIcon::Executable, "System driver", None),
        "class" => (
            "class",
            EntryIcon::Executable,
            "Java bytecode",
            Some("application/java-vm"),
        ),
        "pyc" => ("pyc", EntryIcon::Executable, "Python bytecode", None),
        "pyo" => (
            "pyo",
            EntryIcon::Executable,
            "Python optimized bytecode",
            None,
        ),
        "dex" => ("dex", EntryIcon::Executable, "Dalvik executable", None),
        "pdb" => ("pdb", EntryIcon::Executable, "Program debug database", None),

        // Database
        "sql" => (
            "sql",
            EntryIcon::Database,
            "SQL script",
            Some("application/sql"),
        ),
        "db" => (
            "db",
            EntryIcon::Database,
            "Database file",
            Some("application/vnd.sqlite3"),
        ),
        "sqlite" => (
            "sqlite",
            EntryIcon::Database,
            "SQLite database",
            Some("application/vnd.sqlite3"),
        ),
        "sqlite3" => (
            "sqlite3",
            EntryIcon::Database,
            "SQLite 3 database",
            Some("application/vnd.sqlite3"),
        ),
        "db3" => (
            "db3",
            EntryIcon::Database,
            "SQLite 3 database",
            Some("application/vnd.sqlite3"),
        ),
        "s3db" => (
            "s3db",
            EntryIcon::Database,
            "SQLite 3 database",
            Some("application/vnd.sqlite3"),
        ),
        "duckdb" => ("duckdb", EntryIcon::Database, "DuckDB database", None),
        "mdb" => (
            "mdb",
            EntryIcon::Database,
            "Microsoft Access database",
            None,
        ),
        "accdb" => (
            "accdb",
            EntryIcon::Database,
            "Microsoft Access database",
            None,
        ),
        "parquet" => (
            "parquet",
            EntryIcon::Database,
            "Apache Parquet data",
            Some("application/vnd.apache.parquet"),
        ),
        "arrow" => ("arrow", EntryIcon::Database, "Apache Arrow data", None),
        "feather" => (
            "feather",
            EntryIcon::Database,
            "Apache Arrow Feather data",
            None,
        ),
        "avro" => ("avro", EntryIcon::Database, "Apache Avro data", None),
        "orc" => ("orc", EntryIcon::Database, "Apache ORC data", None),
        "hdf5" => ("hdf5", EntryIcon::Database, "HDF5 dataset", None),
        "h5" => ("h5", EntryIcon::Database, "HDF5 dataset", None),
        "ldb" => ("ldb", EntryIcon::Database, "LevelDB table", None),
        "sst" => ("sst", EntryIcon::Database, "Sorted String Table", None),
        "rdb" => ("rdb", EntryIcon::Database, "Redis database dump", None),
        "dbf" => ("dbf", EntryIcon::Database, "dBase database", None),

        // Font
        "ttf" => ("ttf", EntryIcon::Font, "TrueType font", Some("font/ttf")),
        "otf" => ("otf", EntryIcon::Font, "OpenType font", Some("font/otf")),
        "woff" => ("woff", EntryIcon::Font, "WOFF font", Some("font/woff")),
        "woff2" => ("woff2", EntryIcon::Font, "WOFF2 font", Some("font/woff2")),
        "eot" => (
            "eot",
            EntryIcon::Font,
            "Embedded OpenType font",
            Some("application/vnd.ms-fontobject"),
        ),
        "ttc" => (
            "ttc",
            EntryIcon::Font,
            "TrueType font collection",
            Some("font/collection"),
        ),
        "otc" => (
            "otc",
            EntryIcon::Font,
            "OpenType font collection",
            Some("font/collection"),
        ),
        "bdf" => ("bdf", EntryIcon::Font, "Bitmap distribution font", None),
        "pcf" => ("pcf", EntryIcon::Font, "Portable compiled font", None),
        "psf" => ("psf", EntryIcon::Font, "PC Screen Font", None),

        // Key / certificate / crypto
        "pem" => (
            "pem",
            EntryIcon::Key,
            "PEM key or certificate",
            Some("application/x-pem-file"),
        ),
        "key" => ("key", EntryIcon::Key, "Private key", None),
        "pub" => ("pub", EntryIcon::Key, "Public key", None),
        "crt" => (
            "crt",
            EntryIcon::Key,
            "X.509 certificate",
            Some("application/x-x509-ca-cert"),
        ),
        "cer" => (
            "cer",
            EntryIcon::Key,
            "X.509 certificate",
            Some("application/pkix-cert"),
        ),
        "der" => (
            "der",
            EntryIcon::Key,
            "DER-encoded certificate",
            Some("application/x-x509-ca-cert"),
        ),
        "csr" => (
            "csr",
            EntryIcon::Key,
            "Certificate signing request",
            Some("application/pkcs10"),
        ),
        "p12" => (
            "p12",
            EntryIcon::Key,
            "PKCS#12 keystore",
            Some("application/x-pkcs12"),
        ),
        "pfx" => (
            "pfx",
            EntryIcon::Key,
            "PKCS#12 keystore",
            Some("application/x-pkcs12"),
        ),
        "jks" => (
            "jks",
            EntryIcon::Key,
            "Java keystore",
            Some("application/x-java-keystore"),
        ),
        "keystore" => ("keystore", EntryIcon::Key, "Keystore", None),
        "gpg" => (
            "gpg",
            EntryIcon::Key,
            "OpenPGP encrypted file",
            Some("application/pgp-encrypted"),
        ),
        "pgp" => (
            "pgp",
            EntryIcon::Key,
            "OpenPGP file",
            Some("application/pgp-encrypted"),
        ),
        "asc" => (
            "asc",
            EntryIcon::Key,
            "ASCII-armored OpenPGP file",
            Some("application/pgp-signature"),
        ),
        "sig" => (
            "sig",
            EntryIcon::Key,
            "Digital signature",
            Some("application/pgp-signature"),
        ),
        "age" => ("age", EntryIcon::Key, "age encrypted file", None),
        "kdbx" => ("kdbx", EntryIcon::Key, "KeePass database", None),
        "ppk" => ("ppk", EntryIcon::Key, "PuTTY private key", None),

        // Disk / image / ROM
        "iso" => (
            "iso",
            EntryIcon::Disk,
            "ISO 9660 disc image",
            Some("application/x-iso9660-image"),
        ),
        "img" => (
            "img",
            EntryIcon::Disk,
            "Disk image",
            Some("application/x-raw-disk-image"),
        ),
        "dmg" => (
            "dmg",
            EntryIcon::Disk,
            "Apple Disk Image",
            Some("application/x-apple-diskimage"),
        ),
        "qcow" => (
            "qcow",
            EntryIcon::Disk,
            "QEMU disk image",
            Some("application/x-qemu-disk"),
        ),
        "qcow2" => (
            "qcow2",
            EntryIcon::Disk,
            "QEMU Copy-On-Write disk image",
            Some("application/x-qemu-disk"),
        ),
        "vmdk" => ("vmdk", EntryIcon::Disk, "VMware virtual disk", None),
        "vdi" => (
            "vdi",
            EntryIcon::Disk,
            "VirtualBox disk image",
            Some("application/x-virtualbox-vdi"),
        ),
        "vhd" => ("vhd", EntryIcon::Disk, "Virtual hard disk", None),
        "vhdx" => ("vhdx", EntryIcon::Disk, "Hyper-V virtual hard disk", None),
        "ova" => ("ova", EntryIcon::Disk, "Open Virtual Appliance", None),
        "ovf" => ("ovf", EntryIcon::Disk, "Open Virtualization Format", None),
        "wim" => ("wim", EntryIcon::Disk, "Windows Imaging archive", None),
        "esd" => (
            "esd",
            EntryIcon::Disk,
            "Windows Electronic Software Download",
            None,
        ),
        "squashfs" => (
            "squashfs",
            EntryIcon::Disk,
            "SquashFS filesystem image",
            None,
        ),
        "rom" => ("rom", EntryIcon::Disk, "ROM image", None),

        _ => return None,
    };
    Some(hit)
}

fn icon_for_mime(mime: &str) -> EntryIcon {
    let Some((family, subtype)) = mime.split_once('/') else {
        return EntryIcon::File;
    };
    match family {
        "image" | "model" => EntryIcon::Image,
        "audio" => EntryIcon::Audio,
        "video" => EntryIcon::Video,
        "font" => EntryIcon::Font,
        "text" => match subtype {
            "csv" | "tab-separated-values" => EntryIcon::Spreadsheet,
            "xml" | "yaml" | "x-yaml" | "toml" | "x-toml" | "x-ini" | "x-properties" => {
                EntryIcon::Config
            }
            "html" | "css" | "javascript" | "ecmascript" | "typescript" | "jsx" | "tsx" | "x-c"
            | "x-c++" | "x-python" | "x-rust" | "x-java-source" | "x-shellscript" | "x-sh"
            | "x-ruby" | "x-perl" | "x-lua" | "x-go" | "x-php" | "x-sql" | "x-asm" | "x-cmake"
            | "x-makefile" | "x-pascal" | "x-fortran" | "x-haskell" | "x-scala" | "x-tcl" => {
                EntryIcon::Code
            }
            _ => EntryIcon::Text,
        },
        "application" => {
            if matches!(
                subtype,
                "javascript"
                    | "x-javascript"
                    | "ecmascript"
                    | "typescript"
                    | "x-httpd-php"
                    | "x-sh"
                    | "x-csh"
                    | "x-python-code"
                    | "x-perl"
                    | "x-ruby"
                    | "x-tcl"
                    | "x-lua"
                    | "xhtml+xml"
            ) {
                EntryIcon::Code
            } else if matches!(
                subtype,
                "pdf"
                    | "msword"
                    | "rtf"
                    | "postscript"
                    | "epub+zip"
                    | "x-tex"
                    | "x-latex"
                    | "vnd.ms-powerpoint"
                    | "oxps"
                    | "vnd.ms-xpsdocument"
            ) || subtype.contains("wordprocessingml")
                || subtype.contains("presentationml")
                || subtype.contains("opendocument.text")
                || subtype.contains("opendocument.presentation")
            {
                EntryIcon::Document
            } else if matches!(subtype, "vnd.ms-excel")
                || subtype.contains("spreadsheetml")
                || subtype.contains("opendocument.spreadsheet")
                || subtype.contains("spreadsheet")
            {
                EntryIcon::Spreadsheet
            } else if matches!(
                subtype,
                "zip"
                    | "gzip"
                    | "x-gzip"
                    | "x-tar"
                    | "x-bzip"
                    | "x-bzip2"
                    | "x-xz"
                    | "zstd"
                    | "x-7z-compressed"
                    | "x-rar-compressed"
                    | "vnd.rar"
                    | "x-lz4"
                    | "x-lzip"
                    | "x-lzma"
                    | "x-cpio"
                    | "x-archive"
                    | "x-debian-package"
                    | "vnd.debian.binary-package"
                    | "x-rpm"
                    | "vnd.android.package-archive"
                    | "java-archive"
                    | "vnd.ms-cab-compressed"
                    | "x-msi"
            ) || subtype.contains("compressed")
                || subtype.contains("archive")
            {
                EntryIcon::Archive
            } else if matches!(
                subtype,
                "wasm"
                    | "x-executable"
                    | "x-elf"
                    | "x-sharedlib"
                    | "x-mach-binary"
                    | "x-dosexec"
                    | "x-msdownload"
                    | "vnd.microsoft.portable-executable"
                    | "x-object"
                    | "x-pie-executable"
                    | "x-msdos-program"
                    | "java-vm"
            ) {
                EntryIcon::Executable
            } else if matches!(
                subtype,
                "sql"
                    | "x-sql"
                    | "vnd.sqlite3"
                    | "x-sqlite3"
                    | "vnd.ms-access"
                    | "vnd.apache.parquet"
                    | "vnd.apache.arrow.file"
                    | "vnd.apache.arrow.stream"
            ) || subtype.contains("sqlite")
            {
                EntryIcon::Database
            } else if matches!(subtype, "vnd.ms-fontobject")
                || subtype.starts_with("font-")
                || subtype.starts_with("x-font-")
            {
                EntryIcon::Font
            } else if matches!(
                subtype,
                "x-pem-file"
                    | "pkix-cert"
                    | "pkix-crl"
                    | "x-java-keystore"
                    | "pgp-encrypted"
                    | "pgp-keys"
                    | "pgp-signature"
            ) || subtype.starts_with("pkcs")
                || subtype.starts_with("x-pkcs")
                || subtype.starts_with("x-x509-")
                || subtype.starts_with("x-pgp-")
            {
                EntryIcon::Key
            } else if matches!(
                subtype,
                "x-iso9660-image"
                    | "x-apple-diskimage"
                    | "x-qemu-disk"
                    | "x-raw-disk-image"
                    | "x-cd-image"
            ) || subtype.starts_with("x-virtualbox-")
                || subtype.starts_with("x-vhd")
            {
                EntryIcon::Disk
            } else if matches!(
                subtype,
                "json" | "toml" | "yaml" | "x-yaml" | "xml" | "x-ndjson" | "x-plist"
            ) || subtype.ends_with("+json")
                || subtype.ends_with("+xml")
            {
                EntryIcon::Config
            } else {
                EntryIcon::File
            }
        }
        _ => EntryIcon::File,
    }
}

/// `Read + Seek` wrapper capping cumulative bytes read while preserving
/// random-access seeking for container readers (e.g. ZIP EOCD and ID3v2 tags).
struct BoundedFileReader<R> {
    inner: R,
    remaining: usize,
    exhausted: bool,
}

impl<R> BoundedFileReader<R> {
    fn new(inner: R, budget: usize) -> Self {
        Self {
            inner,
            remaining: budget,
            exhausted: false,
        }
    }
}

impl<R: Read> Read for BoundedFileReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            self.exhausted = true;
            return Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "probe read budget exceeded",
            ));
        }
        let limit = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..limit])?;
        self.remaining -= n;
        Ok(n)
    }
}

impl<R: Seek> Seek for BoundedFileReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Trim a partial trailing UTF-8 codepoint (1..=3 bytes) split at a prefix cut
/// so valid UTF-8 text does not regress to `ArbitraryBinaryData`.
fn trim_incomplete_utf8_suffix(bytes: &[u8]) -> &[u8] {
    if bytes.is_empty() {
        return bytes;
    }
    let mut continuations = 0usize;
    let mut i = bytes.len();
    while i > 0 && continuations < 3 && (bytes[i - 1] & 0b1100_0000) == 0b1000_0000 {
        i -= 1;
        continuations += 1;
    }
    if i == 0 {
        return bytes;
    }
    let lead_idx = i - 1;
    let expected_len = match bytes[lead_idx] {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return bytes,
    };
    let actual_len = bytes.len() - lead_idx;
    if actual_len < expected_len {
        &bytes[..lead_idx]
    } else {
        bytes
    }
}

fn probe_prefix_bytes(
    file: &mut std::fs::File,
    preserve_zip_on_exhaustion: bool,
) -> Option<FileFormat> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = [0u8; PROBE_PREFIX_BYTES];
    let mut read = 0;
    while read < buf.len() {
        match file.read(&mut buf[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let prefix = if read == PROBE_PREFIX_BYTES {
        trim_incomplete_utf8_suffix(&buf[..read])
    } else {
        &buf[..read]
    };
    let fmt = FileFormat::from_bytes(prefix);
    if preserve_zip_on_exhaustion
        && fmt == FileFormat::ArbitraryBinaryData
        && buf[..read].starts_with(b"PK\x03\x04")
    {
        return Some(FileFormat::Zip);
    }
    Some(fmt)
}

fn probe_local_file(path: &Path) -> Option<ResolvedFileType> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;

        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_file() || windows_unsafe_probe_attributes(meta.file_attributes()) {
            return None;
        }
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    let mut file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    // Guard against TOCTOU replacement with a directory, FIFO, socket, device,
    // or (on Windows) a reparse point or cloud-storage placeholder.
    if !metadata.file_type().is_file() {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;

        if windows_unsafe_probe_attributes(metadata.file_attributes()) {
            return None;
        }
    }

    let file_len = metadata.len();
    let mut bounded = BoundedFileReader::new(&mut file, PROBE_READ_BUDGET_BYTES);
    let reader_result = FileFormat::from_reader(&mut bounded);
    let exhausted = bounded.exhausted;

    let fmt = match reader_result {
        Ok(fmt) if !exhausted && (fmt != FileFormat::ArbitraryBinaryData || file_len <= 65_536) => {
            fmt
        }
        Ok(fmt) => probe_prefix_bytes(&mut file, exhausted).unwrap_or(fmt),
        Err(_) if exhausted => probe_prefix_bytes(&mut file, true)?,
        Err(_) => return None,
    };

    let icon = icon_for_file_format(fmt);
    let fmt_ref = static_format_ref(fmt);
    Some(ResolvedFileType {
        icon,
        name: fmt_ref.map(FileFormat::name),
        mime: fmt_ref.map(FileFormat::media_type),
        extension: fmt_ref
            .map(FileFormat::extension)
            .filter(|ext| !ext.is_empty()),
        probed: true,
    })
}

fn static_format_ref(fmt: FileFormat) -> Option<&'static FileFormat> {
    FileFormat::from_kind(fmt.kind())
        .iter()
        .find(|&&candidate| candidate == fmt)
}

fn icon_for_file_format(fmt: FileFormat) -> EntryIcon {
    match fmt {
        FileFormat::Empty | FileFormat::ArbitraryBinaryData => EntryIcon::File,
        FileFormat::PlainText
        | FileFormat::Icalendar
        | FileFormat::Vcalendar
        | FileFormat::Vcard => EntryIcon::Text,
        FileFormat::ClojureScript
        | FileFormat::LuaScript
        | FileFormat::MsDosBatch
        | FileFormat::PerlScript
        | FileFormat::PythonScript
        | FileFormat::RubyScript
        | FileFormat::ShellScript
        | FileFormat::ToolCommandLanguageScript
        | FileFormat::WebassemblyText
        | FileFormat::HypertextMarkupLanguage
        | FileFormat::ExtensibleStylesheetLanguageTransformations => EntryIcon::Code,
        FileFormat::ExtensibleMarkupLanguage
        | FileFormat::JsonFeed
        | FileFormat::Atom
        | FileFormat::ReallySimpleSyndication
        | FileFormat::MicrosoftVisualStudioSolution
        | FileFormat::SimpleObjectAccessProtocol => EntryIcon::Config,
        FileFormat::AgeEncryption
        | FileFormat::DerCertificate
        | FileFormat::JavaKeystore
        | FileFormat::PemCertificate
        | FileFormat::PemCertificateSigningRequest
        | FileFormat::PemPrivateKey
        | FileFormat::PemPublicKey
        | FileFormat::PgpMessage
        | FileFormat::PgpPrivateKeyBlock
        | FileFormat::PgpPublicKeyBlock
        | FileFormat::PgpSignature
        | FileFormat::PgpSignedMessage => EntryIcon::Key,
        FileFormat::ApacheArrowColumnar | FileFormat::ApacheAvro | FileFormat::ApacheParquet => {
            EntryIcon::Database
        }
        FileFormat::Id3v2 => EntryIcon::Audio,
        FileFormat::Mpeg4Part14
        | FileFormat::AdvancedSystemsFormat
        | FileFormat::ExtensibleBinaryMetaLanguage
        | FileFormat::OggMultiplexedMedia
        | FileFormat::Realmedia => EntryIcon::Video,
        _ => match fmt.kind() {
            Kind::Archive | Kind::Compressed | Kind::Package => EntryIcon::Archive,
            Kind::Audio | Kind::Playlist => EntryIcon::Audio,
            Kind::Database => EntryIcon::Database,
            Kind::Disk | Kind::Rom => EntryIcon::Disk,
            Kind::Document | Kind::Ebook | Kind::Presentation | Kind::Formula => {
                EntryIcon::Document
            }
            Kind::Executable => EntryIcon::Executable,
            Kind::Font => EntryIcon::Font,
            Kind::Image | Kind::Diagram | Kind::Model => EntryIcon::Image,
            Kind::Spreadsheet => EntryIcon::Spreadsheet,
            Kind::Subtitle => EntryIcon::Text,
            Kind::Video => EntryIcon::Video,
            Kind::Metadata | Kind::Geospatial | Kind::Other | _ => EntryIcon::File,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use unicode_width::UnicodeWidthStr as _;

    use super::*;

    const ALL_ICONS: [EntryIcon; 19] = [
        EntryIcon::Directory,
        EntryIcon::DirectoryOpen,
        EntryIcon::Symlink,
        EntryIcon::Special,
        EntryIcon::File,
        EntryIcon::Code,
        EntryIcon::Config,
        EntryIcon::Text,
        EntryIcon::Document,
        EntryIcon::Spreadsheet,
        EntryIcon::Archive,
        EntryIcon::Image,
        EntryIcon::Audio,
        EntryIcon::Video,
        EntryIcon::Executable,
        EntryIcon::Database,
        EntryIcon::Font,
        EntryIcon::Key,
        EntryIcon::Disk,
    ];

    #[test]
    fn all_entry_icons_have_width_two_utf8_without_fe0f_and_pure_ascii_tags() {
        for icon in ALL_ICONS {
            let utf8 = icon.utf8();
            assert_eq!(utf8.width(), 2, "{icon:?} utf8={utf8:?} must have width 2");
            assert!(
                !utf8.contains('\u{fe0f}'),
                "{icon:?} utf8={utf8:?} must not contain U+FE0F"
            );
            assert_eq!(
                utf8.chars().count(),
                1,
                "{icon:?} utf8={utf8:?} must be single-codepoint"
            );

            let tag = icon.ascii_tag();
            assert!(tag.is_ascii(), "{icon:?} ascii_tag={tag:?} must be ASCII");
            assert!(
                tag.starts_with('[') && tag.ends_with(']'),
                "{icon:?} ascii_tag={tag:?} must be bracketed"
            );

            let nerd = icon.nerd();
            assert!(!nerd.is_empty(), "{icon:?} nerd glyph must be non-empty");
            assert!(
                !nerd.is_ascii(),
                "{icon:?} nerd glyph must be PUA/non-ASCII"
            );
        }
        assert_eq!(EntryIcon::for_directory(false), EntryIcon::Directory);
        assert_eq!(EntryIcon::for_directory(true), EntryIcon::DirectoryOpen);
        assert_eq!(EntryIcon::Directory.utf8(), "📁");
        assert_eq!(EntryIcon::DirectoryOpen.utf8(), "📂");
        assert_eq!(EntryIcon::Directory.ascii_tag(), "[D]");
        assert_eq!(EntryIcon::DirectoryOpen.ascii_tag(), "[D]");
    }

    #[test]
    fn non_file_kinds_resolve_without_io() {
        let temp = tempfile::tempdir().unwrap();
        let png_path = temp.path().join("actually_png");
        fs::write(&png_path, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();

        for policy in [ProbePolicy::NameOnly, ProbePolicy::ProbeUnknownLocal] {
            let dir = resolve_entry(&png_path, EntryKind::Directory, policy);
            assert_eq!(dir.icon, EntryIcon::Directory);
            assert_eq!(dir.name, Some("Directory"));
            assert!(!dir.probed);

            let link = resolve_entry(&png_path, EntryKind::Symlink, policy);
            assert_eq!(link.icon, EntryIcon::Symlink);
            assert_eq!(link.name, Some("Symbolic link"));
            assert!(!link.probed);

            let special = resolve_entry(&png_path, EntryKind::Other, policy);
            assert_eq!(special.icon, EntryIcon::Special);
            assert_eq!(special.name, Some("Special file"));
            assert!(!special.probed);
        }
    }

    #[test]
    fn exact_basenames_match_case_insensitively() {
        let cases = [
            ("Makefile", EntryIcon::Code),
            ("GNUmakefile", EntryIcon::Code),
            ("CMakeLists.txt", EntryIcon::Config),
            ("justfile", EntryIcon::Code),
            ("Dockerfile", EntryIcon::Config),
            ("Containerfile", EntryIcon::Config),
            ("Vagrantfile", EntryIcon::Config),
            ("Cargo.toml", EntryIcon::Config),
            ("Cargo.lock", EntryIcon::Config),
            ("package.json", EntryIcon::Config),
            ("package-lock.json", EntryIcon::Config),
            ("pnpm-lock.yaml", EntryIcon::Config),
            ("yarn.lock", EntryIcon::Config),
            ("go.mod", EntryIcon::Config),
            ("go.sum", EntryIcon::Config),
            ("pyproject.toml", EntryIcon::Config),
            ("requirements.txt", EntryIcon::Config),
            ("Pipfile", EntryIcon::Config),
            ("Gemfile", EntryIcon::Config),
            ("flake.nix", EntryIcon::Config),
            (".gitignore", EntryIcon::Config),
            (".gitattributes", EntryIcon::Config),
            (".gitmodules", EntryIcon::Config),
            (".editorconfig", EntryIcon::Config),
            (".dockerignore", EntryIcon::Config),
            (".env", EntryIcon::Config),
            (".ENV.LOCAL", EntryIcon::Config),
            (".env.example", EntryIcon::Config),
            ("README", EntryIcon::Text),
            ("README.md", EntryIcon::Text),
            ("LICENSE", EntryIcon::Text),
            ("LICENSE.MD", EntryIcon::Text),
            ("COPYING", EntryIcon::Text),
            ("CHANGELOG", EntryIcon::Text),
            ("CHANGELOG.md", EntryIcon::Text),
            ("AUTHORS", EntryIcon::Text),
            ("CONTRIBUTING.md", EntryIcon::Text),
        ];

        for (filename, expected) in cases {
            let resolved =
                resolve_entry(Path::new(filename), EntryKind::File, ProbePolicy::NameOnly);
            assert_eq!(resolved.icon, expected, "{filename}");
            assert!(resolved.name.is_some(), "{filename} should have a name");
            assert!(!resolved.probed, "{filename}");
        }
    }

    #[test]
    fn compound_suffixes_and_curated_extensions() {
        let cases = [
            ("backup.tar.gz", EntryIcon::Archive, Some("tar.gz")),
            ("backup.TAR.BZ2", EntryIcon::Archive, Some("tar.bz2")),
            ("backup.tar.xz", EntryIcon::Archive, Some("tar.xz")),
            ("backup.tar.zst", EntryIcon::Archive, Some("tar.zst")),
            ("backup.tar.lz4", EntryIcon::Archive, Some("tar.lz4")),
            ("types.d.ts", EntryIcon::Code, Some("d.ts")),
            ("template.c.j2", EntryIcon::Code, Some("c.j2")),
            ("main.RS", EntryIcon::Code, Some("rs")),
            ("config.toml", EntryIcon::Config, Some("toml")),
            ("notes.md", EntryIcon::Text, Some("md")),
            ("report.pdf", EntryIcon::Document, Some("pdf")),
            ("data.xlsx", EntryIcon::Spreadsheet, Some("xlsx")),
            ("table.csv", EntryIcon::Spreadsheet, Some("csv")),
            ("bundle.7z", EntryIcon::Archive, Some("7z")),
            ("photo.png", EntryIcon::Image, Some("png")),
            ("song.flac", EntryIcon::Audio, Some("flac")),
            ("clip.mkv", EntryIcon::Video, Some("mkv")),
            ("module.wasm", EntryIcon::Executable, Some("wasm")),
            ("index.sqlite3", EntryIcon::Database, Some("sqlite3")),
            ("schema.sql", EntryIcon::Database, Some("sql")),
            ("MIGRATION.SQL", EntryIcon::Database, Some("sql")),
            ("data.parquet", EntryIcon::Database, Some("parquet")),
            ("sans.woff2", EntryIcon::Font, Some("woff2")),
            ("server.pem", EntryIcon::Key, Some("pem")),
            ("ubuntu.iso", EntryIcon::Disk, Some("iso")),
            ("vm.qcow2", EntryIcon::Disk, Some("qcow2")),
            // Leading dot without a stem should not match compound suffix `.d.ts`.
            (".d.ts", EntryIcon::Code, Some("ts")),
            // Numeric or trailing-dot extensions stay unknown.
            ("archive.000", EntryIcon::File, None),
            ("trailing.", EntryIcon::File, None),
        ];

        for (filename, expected_icon, expected_ext) in cases {
            let resolved =
                resolve_entry(Path::new(filename), EntryKind::File, ProbePolicy::NameOnly);
            assert_eq!(resolved.icon, expected_icon, "{filename}");
            assert_eq!(resolved.extension, expected_ext, "{filename}");
            if expected_icon != EntryIcon::File {
                assert!(resolved.name.is_some(), "{filename} should have a name");
            }
            assert!(!resolved.probed, "{filename}");
        }
    }

    #[test]
    fn mime_guess_fallback_handles_uncurated_extensions() {
        // Extensions intentionally outside the curated table, resolved via mime_guess2.
        let cases = [
            ("anim.apng", EntryIcon::Image),
            ("track.weba", EntryIcon::Audio),
            ("clip.3g2", EntryIcon::Video),
            ("note.rtx", EntryIcon::Text),
        ];
        for (filename, expected_icon) in cases {
            let resolved =
                resolve_entry(Path::new(filename), EntryKind::File, ProbePolicy::NameOnly);
            assert_eq!(resolved.icon, expected_icon, "{filename}");
            assert!(resolved.mime.is_some(), "{filename} should have MIME");
            assert!(!resolved.probed, "{filename}");
        }

        // Verify file_format::FileFormat::from_media_type enriches the English name when available.
        let apng = resolve_entry(
            Path::new("anim.apng"),
            EntryKind::File,
            ProbePolicy::NameOnly,
        );
        assert_eq!(apng.mime, Some("image/apng"));
        assert_eq!(apng.name, Some("Animated Portable Network Graphics"));

        // Verify `.sql` curated classification aligns with `icon_for_mime("application/sql")`.
        let sql = resolve_entry(
            Path::new("schema.sql"),
            EntryKind::File,
            ProbePolicy::NameOnly,
        );
        assert_eq!(sql.icon, EntryIcon::Database);
        assert_eq!(sql.name, Some("SQL script"));
        assert_eq!(sql.mime, Some("application/sql"));
        assert_eq!(sql.extension, Some("sql"));
        assert_eq!(icon_for_mime("application/sql"), sql.icon);
    }

    #[test]
    fn lowercase_ext_avoids_heap_allocation_for_common_extensions() {
        // Already-lowercase extensions borrow directly without copying or allocating.
        let borrowed = LowercaseExt::from_str("sqlite3");
        assert!(matches!(borrowed, LowercaseExt::Borrowed("sqlite3")));
        assert_eq!(borrowed.as_str(), "sqlite3");

        // Mixed-case extensions up to 32 bytes use the stack buffer.
        let short_upper = LowercaseExt::from_str("SqLiTe3");
        assert!(matches!(short_upper, LowercaseExt::Stack { len: 7, .. }));
        assert_eq!(short_upper.as_str(), "sqlite3");

        // Multi-byte UTF-8 mixed with uppercase ASCII stays valid UTF-8 on the stack.
        let utf8_upper = LowercaseExt::from_str("AéB");
        assert!(matches!(utf8_upper, LowercaseExt::Stack { len: 4, .. }));
        assert_eq!(utf8_upper.as_str(), "aéb");

        // Exact 32-byte boundary uses the stack buffer.
        let exact_32 = "A".repeat(STACK_EXT_LEN);
        let stacked_32 = LowercaseExt::from_str(&exact_32);
        assert!(matches!(
            stacked_32,
            LowercaseExt::Stack {
                len: STACK_EXT_LEN,
                ..
            }
        ));
        assert_eq!(stacked_32.as_str(), "a".repeat(STACK_EXT_LEN));

        // Uppercase extensions longer than 32 bytes fall back to heap allocation.
        let over_32 = "A".repeat(STACK_EXT_LEN + 1);
        let owned_33 = LowercaseExt::from_str(&over_32);
        assert!(matches!(owned_33, LowercaseExt::Owned(_)));
        assert_eq!(owned_33.as_str(), "a".repeat(STACK_EXT_LEN + 1));

        // Long already-lowercase extensions still borrow without allocating.
        let lower_over_32 = "a".repeat(STACK_EXT_LEN + 5);
        let borrowed_long = LowercaseExt::from_str(&lower_over_32);
        assert!(matches!(borrowed_long, LowercaseExt::Borrowed(_)));
        assert_eq!(borrowed_long.as_str(), lower_over_32);
    }

    #[test]
    fn windows_unsafe_probe_attributes_flags_reparse_and_cloud_placeholders() {
        const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
        const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0000_0004;
        const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
        const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
        const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x0000_0200;
        const FILE_ATTRIBUTE_COMPRESSED: u32 = 0x0000_0800;
        const FILE_ATTRIBUTE_NOT_CONTENT_INDEXED: u32 = 0x0000_2000;
        const FILE_ATTRIBUTE_ENCRYPTED: u32 = 0x0000_4000;
        const FILE_ATTRIBUTE_PINNED: u32 = 0x0008_0000;
        const FILE_ATTRIBUTE_UNPINNED: u32 = 0x0010_0000;

        assert_eq!(
            WINDOWS_UNSAFE_PROBE_ATTRIBUTES,
            0x0000_0400 | 0x0000_1000 | 0x0004_0000 | 0x0040_0000
        );
        assert!(!windows_unsafe_probe_attributes(0));

        let safe_combo = FILE_ATTRIBUTE_READONLY
            | FILE_ATTRIBUTE_HIDDEN
            | FILE_ATTRIBUTE_SYSTEM
            | FILE_ATTRIBUTE_ARCHIVE
            | FILE_ATTRIBUTE_NORMAL
            | FILE_ATTRIBUTE_SPARSE_FILE
            | FILE_ATTRIBUTE_COMPRESSED
            | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED
            | FILE_ATTRIBUTE_ENCRYPTED
            | FILE_ATTRIBUTE_PINNED
            | FILE_ATTRIBUTE_UNPINNED;
        assert!(!windows_unsafe_probe_attributes(safe_combo));
        assert!(!windows_unsafe_probe_attributes(
            !WINDOWS_UNSAFE_PROBE_ATTRIBUTES
        ));

        for unsafe_flag in [
            FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_ATTRIBUTE_OFFLINE,
            FILE_ATTRIBUTE_RECALL_ON_OPEN,
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        ] {
            assert!(
                windows_unsafe_probe_attributes(unsafe_flag),
                "flag 0x{unsafe_flag:08x} must be rejected"
            );
            assert!(
                windows_unsafe_probe_attributes(safe_combo | unsafe_flag),
                "safe_combo | 0x{unsafe_flag:08x} must be rejected"
            );
        }
    }

    #[test]
    fn magic_probing_identifies_unknown_local_files_and_handles_errors() {
        let temp = tempfile::tempdir().unwrap();

        // 1. PNG without extension
        let png = temp.path().join("mystery_png");
        fs::write(&png, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
        let name_only = resolve_entry(&png, EntryKind::File, ProbePolicy::NameOnly);
        assert_eq!(name_only.icon, EntryIcon::File);
        assert!(!name_only.probed);

        let probed_png = resolve_entry(&png, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert_eq!(probed_png.icon, EntryIcon::Image);
        assert_eq!(probed_png.name, Some("Portable Network Graphics"));
        assert_eq!(probed_png.mime, Some("image/png"));
        assert_eq!(probed_png.extension, Some("png"));
        assert!(probed_png.probed);

        // 2. ELF executable header
        let elf = temp.path().join("mystery_elf");
        let mut elf_bytes = [0u8; 64];
        elf_bytes[..4].copy_from_slice(b"\x7fELF");
        elf_bytes[4] = 2; // 64-bit
        elf_bytes[5] = 1; // little-endian
        elf_bytes[6] = 1; // ELF version
        fs::write(&elf, elf_bytes).unwrap();
        let probed_elf = resolve_entry(&elf, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert_eq!(probed_elf.icon, EntryIcon::Executable);
        assert!(probed_elf.probed);
        assert!(probed_elf.name.is_some());

        // 3. SQLite 3 database header
        let sqlite = temp.path().join("mystery_db");
        let mut sqlite_bytes = [0u8; 100];
        sqlite_bytes[..16].copy_from_slice(b"SQLite format 3\0");
        fs::write(&sqlite, sqlite_bytes).unwrap();
        let probed_db = resolve_entry(&sqlite, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert_eq!(probed_db.icon, EntryIcon::Database);
        assert_eq!(probed_db.name, Some("SQLite 3"));
        assert!(probed_db.probed);

        // 4. Shebang shell script
        let script = temp.path().join("run_task");
        fs::write(&script, b"#!/usr/bin/env bash\necho hello\n").unwrap();
        let probed_script = resolve_entry(&script, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert_eq!(probed_script.icon, EntryIcon::Code);
        assert_eq!(probed_script.name, Some("Shell Script"));
        assert!(probed_script.probed);

        // 5. Plain text without extension
        let text = temp.path().join("notes");
        fs::write(&text, b"Just some plain UTF-8 text.\n").unwrap();
        let probed_text = resolve_entry(&text, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert_eq!(probed_text.icon, EntryIcon::Text);
        assert_eq!(probed_text.name, Some("Plain Text"));
        assert!(probed_text.probed);

        // 6. Empty file
        let empty = temp.path().join("empty_file");
        fs::write(&empty, b"").unwrap();
        let probed_empty = resolve_entry(&empty, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert_eq!(probed_empty.icon, EntryIcon::File);
        assert_eq!(probed_empty.name, Some("Empty"));
        assert!(probed_empty.probed);

        // 7. Arbitrary binary data
        let binary = temp.path().join("opaque.blob");
        fs::write(&binary, [0u8; 64]).unwrap();
        let probed_bin = resolve_entry(&binary, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert_eq!(probed_bin.icon, EntryIcon::File);
        assert_eq!(probed_bin.name, Some("Arbitrary Binary Data"));
        assert!(probed_bin.probed);

        // 8. Missing file swallows io::Error cleanly
        let missing = temp.path().join("does_not_exist");
        let probed_missing =
            resolve_entry(&missing, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert_eq!(probed_missing.icon, EntryIcon::File);
        assert!(!probed_missing.probed);
    }

    #[cfg(unix)]
    #[test]
    fn unix_non_utf8_names_and_nofollow_safety() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let temp = tempfile::tempdir().unwrap();

        // Non-UTF-8 stem with ASCII compound suffix and single extension.
        let non_utf8_tar = Path::new(OsStr::from_bytes(b"native\xff.TAR.GZ"));
        let resolved_tar = resolve_entry(non_utf8_tar, EntryKind::File, ProbePolicy::NameOnly);
        assert_eq!(resolved_tar.icon, EntryIcon::Archive);
        assert_eq!(resolved_tar.extension, Some("tar.gz"));

        let non_utf8_png = Path::new(OsStr::from_bytes(b"photo\xfe.PNG"));
        let resolved_png = resolve_entry(non_utf8_png, EntryKind::File, ProbePolicy::NameOnly);
        assert_eq!(resolved_png.icon, EntryIcon::Image);

        // Non-UTF-8 extension does not panic and falls through to local probing.
        // Filesystems enforcing UTF-8 filenames (e.g. macOS APFS) reject invalid bytes with EILSEQ.
        let non_utf8_ext = temp.path().join(OsStr::from_bytes(b"mystery.\xffx"));
        let symlink_target = match fs::write(&non_utf8_ext, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR")
        {
            Ok(()) => {
                let probed = resolve_entry(
                    &non_utf8_ext,
                    EntryKind::File,
                    ProbePolicy::ProbeUnknownLocal,
                );
                assert_eq!(probed.icon, EntryIcon::Image);
                assert!(probed.probed);
                non_utf8_ext
            }
            Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => {
                let fallback = temp.path().join("mystery_utf8_fallback");
                fs::write(&fallback, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
                fallback
            }
            Err(error) => panic!("failed to write non-UTF-8 test file: {error}"),
        };

        // Symlink pointing to PNG is never followed, even if EntryKind::File is passed (TOCTOU guard).
        let link_path = temp.path().join("link_to_png");
        symlink(&symlink_target, &link_path).unwrap();
        let as_symlink = resolve_entry(
            &link_path,
            EntryKind::Symlink,
            ProbePolicy::ProbeUnknownLocal,
        );
        assert_eq!(as_symlink.icon, EntryIcon::Symlink);
        assert!(!as_symlink.probed);

        let as_toctou_file =
            resolve_entry(&link_path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert_eq!(as_toctou_file.icon, EntryIcon::File);
        assert!(!as_toctou_file.probed);

        // Unreadable file swallows EACCES cleanly (skip assertion if running as root).
        let locked = temp.path().join("unreadable");
        fs::write(&locked, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let resolved_locked =
            resolve_entry(&locked, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o644));
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(resolved_locked.icon, EntryIcon::File);
            assert!(!resolved_locked.probed);
        }
    }

    #[test]
    fn trim_incomplete_utf8_suffix_handles_all_boundaries() {
        assert_eq!(trim_incomplete_utf8_suffix(b""), b"");
        assert_eq!(trim_incomplete_utf8_suffix(b"hello"), b"hello");

        // Complete 2-, 3-, and 4-byte UTF-8 sequences stay untouched.
        assert_eq!(
            trim_incomplete_utf8_suffix("café".as_bytes()),
            "café".as_bytes()
        );
        assert_eq!(
            trim_incomplete_utf8_suffix("hi中".as_bytes()),
            "hi中".as_bytes()
        );
        assert_eq!(
            trim_incomplete_utf8_suffix("go🦀".as_bytes()),
            "go🦀".as_bytes()
        );

        // Truncated 2-byte sequence (1 of 2 bytes).
        assert_eq!(trim_incomplete_utf8_suffix(b"caf\xc3"), b"caf");
        // Truncated 3-byte sequence (1 of 3 and 2 of 3 bytes).
        assert_eq!(trim_incomplete_utf8_suffix(b"hi\xe4"), b"hi");
        assert_eq!(trim_incomplete_utf8_suffix(b"hi\xe4\xb8"), b"hi");
        // Truncated 4-byte sequence (1, 2, and 3 of 4 bytes).
        assert_eq!(trim_incomplete_utf8_suffix(b"go\xf0"), b"go");
        assert_eq!(trim_incomplete_utf8_suffix(b"go\xf0\x9f"), b"go");
        assert_eq!(trim_incomplete_utf8_suffix(b"go\xf0\x9f\xa6"), b"go");

        // Standalone continuation bytes without a lead byte are left unchanged.
        assert_eq!(trim_incomplete_utf8_suffix(b"\x80\x80"), b"\x80\x80");
        assert_eq!(
            trim_incomplete_utf8_suffix(b"\x80\x80\x80\x80"),
            b"\x80\x80\x80\x80"
        );
    }

    #[test]
    fn bounded_file_reader_caps_cumulative_reads_and_marks_exhausted() {
        use std::io::Cursor;

        let data = vec![b'x'; 32];
        let mut reader = BoundedFileReader::new(Cursor::new(data), 10);
        let mut buf = [0u8; 6];

        assert_eq!(reader.read(&mut buf).unwrap(), 6);
        assert!(!reader.exhausted);
        assert_eq!(reader.read(&mut buf).unwrap(), 4);
        assert!(!reader.exhausted);

        let err = reader.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
        assert!(reader.exhausted);
    }

    fn build_multi_entry_stored_zip(entry_count: usize, name_prefix: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for idx in 0..entry_count {
            let name = format!("{name_prefix}{idx:04}.dat");
            let name_bytes = name.as_bytes();
            let name_len = u16::try_from(name_bytes.len()).unwrap();
            let local_offset = u32::try_from(out.len()).unwrap();

            // Local file header (0-byte stored payload)
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);

            // Central directory header
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&name_len.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }

        let cd_offset = u32::try_from(out.len()).unwrap();
        let cd_size = u32::try_from(central.len()).unwrap();
        out.extend_from_slice(&central);

        // End of central directory record
        let count_u16 = u16::try_from(entry_count).unwrap();
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count_u16.to_le_bytes());
        out.extend_from_slice(&count_u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn large_multi_entry_extensionless_zip_resolves_as_archive() {
        let temp = tempfile::tempdir().unwrap();

        // > 400-entry extensionless ZIP (exceeded the old 128 KiB budget).
        let zip_500 = temp.path().join("archive_500_entries");
        fs::write(&zip_500, build_multi_entry_stored_zip(500, "member_")).unwrap();
        let probed_500 = resolve_entry(&zip_500, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert!(probed_500.probed);
        assert_eq!(probed_500.icon, EntryIcon::Archive);
        assert_eq!(probed_500.extension, Some("zip"));

        // Huge-entry-name ZIP whose central directory exceeds the 256 KiB budget still
        // preserves FileFormat::Zip via the PK\x03\x04 exhaustion fallback.
        let long_prefix = "deep/".repeat(40);
        let zip_budget_overflow = temp.path().join("archive_budget_overflow");
        fs::write(
            &zip_budget_overflow,
            build_multi_entry_stored_zip(1000, &long_prefix),
        )
        .unwrap();
        let probed_overflow = resolve_entry(
            &zip_budget_overflow,
            EntryKind::File,
            ProbePolicy::ProbeUnknownLocal,
        );
        assert!(probed_overflow.probed);
        assert_eq!(probed_overflow.icon, EntryIcon::Archive);
        assert_eq!(probed_overflow.extension, Some("zip"));
    }

    #[test]
    fn binary_file_with_ascii_8k_header_stays_file_not_plain_text() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("ascii_header_binary");
        let mut bytes = vec![b'A'; 8 * 1024];
        bytes.extend_from_slice(&[0x00, 0xff].repeat(4 * 1024));
        assert_eq!(bytes.len(), 16 * 1024);
        fs::write(&path, &bytes).unwrap();

        let probed = resolve_entry(&path, EntryKind::File, ProbePolicy::ProbeUnknownLocal);
        assert!(probed.probed);
        assert_eq!(probed.icon, EntryIcon::File);
        assert_eq!(probed.name, Some("Arbitrary Binary Data"));
    }
}
