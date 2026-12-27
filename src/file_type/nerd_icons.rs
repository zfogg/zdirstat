//! `eza`-style Nerd Font v3 icon and semantic color resolution.
//!
//! All glyph lookups are pure, zero-I/O, stack-lowercased static `match` tables
//! using verified Nerd Fonts v3 non-deprecated codepoints (5-digit `U+F0000+`
//! for `nf-md-*` Material Design Icons). Non-UTF-8 basenames never panic and
//! still match ASCII extensions and compound suffixes cleanly.

use std::path::Path;

use crate::{
    file_type::{EntryIcon, ResolvedFileType},
    snapshot::EntryKind,
};

/// Maximum filename/extension length lowercased on the stack without heap allocation.
const STACK_LOWER_LEN: usize = 64;

/// Rendered icon style for CLI and TUI views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IconStyle {
    #[default]
    Emoji,
    Nerd,
    Ascii,
}

/// Theme-independent semantic foreground color for rendered icons.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconColor {
    Default,
    Blue,
    Cyan,
    Green,
    Yellow,
    Orange,
    Red,
    Magenta,
    Purple,
    Gray,
}

impl From<EntryIcon> for IconColor {
    fn from(icon: EntryIcon) -> Self {
        match icon {
            EntryIcon::Directory | EntryIcon::DirectoryOpen => Self::Blue,
            EntryIcon::Symlink | EntryIcon::Code => Self::Cyan,
            EntryIcon::Special | EntryIcon::Config | EntryIcon::Database | EntryIcon::Key => {
                Self::Yellow
            }
            EntryIcon::File | EntryIcon::Text => Self::Default,
            EntryIcon::Document | EntryIcon::Archive => Self::Red,
            EntryIcon::Spreadsheet | EntryIcon::Executable => Self::Green,
            EntryIcon::Image | EntryIcon::Video => Self::Magenta,
            EntryIcon::Audio | EntryIcon::Font => Self::Purple,
            EntryIcon::Disk => Self::Orange,
        }
    }
}

/// A resolved Nerd Font v3 glyph paired with its semantic foreground color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedNerdIcon {
    pub glyph: &'static str,
    pub color: IconColor,
}

impl ResolvedNerdIcon {
    const fn new(glyph: &'static str, color: IconColor) -> Self {
        Self { glyph, color }
    }
}

/// Resolve an `eza`-style Nerd Font v3 icon and semantic color purely from entry
/// kind and path name, without inspecting file contents or falling back to a
/// [`ResolvedFileType`] category.
///
/// Returns `Some` for all non-file entries (`Directory`, `Symlink`, `Other`) and
/// for regular files matched by exact/prefix filename, compound suffix, or single
/// extension. Returns `None` for regular files whose name has no Nerd Font rule,
/// allowing callers to skip local disk probing whenever a name rule already applies.
pub fn resolve_nerd_icon_by_name(
    path: &Path,
    kind: EntryKind,
    expanded: bool,
) -> Option<ResolvedNerdIcon> {
    match kind {
        EntryKind::Directory => {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                let lower = LowerAscii::from_str(name);
                if let Some(icon) = nerd_directory_icon(lower.as_str()) {
                    return Some(icon);
                }
            }
            let glyph = if expanded { "\u{f115}" } else { "\u{e5ff}" };
            return Some(ResolvedNerdIcon::new(glyph, IconColor::Blue));
        }
        EntryKind::Symlink => return Some(ResolvedNerdIcon::new("\u{f0c1}", IconColor::Cyan)),
        EntryKind::Other => return Some(ResolvedNerdIcon::new("\u{f1e6}", IconColor::Yellow)),
        EntryKind::File => {}
    }

    if let Some(name_bytes) = path.file_name().map(|n| n.as_encoded_bytes()) {
        if let Ok(name_str) = std::str::from_utf8(name_bytes) {
            let lower = LowerAscii::from_str(name_str);
            if let Some(icon) = nerd_filename_icon(lower.as_str()) {
                return Some(icon);
            }
        }

        if let Some(icon) = nerd_compound_suffix_icon(name_bytes) {
            return Some(icon);
        }

        if let Some(ext_bytes) = single_extension_bytes(name_bytes)
            && !ext_bytes.iter().all(u8::is_ascii_digit)
            && let Ok(ext_str) = std::str::from_utf8(ext_bytes)
        {
            let lower = LowerAscii::from_str(ext_str);
            if let Some(icon) = nerd_extension_icon(lower.as_str()) {
                return Some(icon);
            }
        }
    }

    None
}

/// Resolve an `eza`-style Nerd Font v3 icon and semantic color for a filesystem entry.
///
/// Resolution order:
/// 1. `Directory` -> special directory names (`DIRECTORY_ICONS`), else open (`\u{f115}`) /
///    closed (`\u{e5ff}`) folder (`IconColor::Blue`).
/// 2. `Symlink` -> `("\u{f0c1}", IconColor::Cyan)`.
/// 3. `Other` -> `("\u{f1e6}", IconColor::Yellow)`.
/// 4. `File` -> exact/prefix filename (`FILENAME_ICONS`) -> compound suffix -> single extension ->
///    magic-probed extension (when `resolved.probed`) -> `(resolved.icon.nerd(), IconColor::from(resolved.icon))`.
pub fn resolve_nerd_icon(
    path: &Path,
    kind: EntryKind,
    expanded: bool,
    resolved: &ResolvedFileType,
) -> ResolvedNerdIcon {
    if let Some(icon) = resolve_nerd_icon_by_name(path, kind, expanded) {
        return icon;
    }

    if resolved.probed
        && let Some(ext) = resolved.extension
        && let Some(icon) = nerd_for_extension(ext)
    {
        return icon;
    }

    ResolvedNerdIcon::new(resolved.icon.nerd(), IconColor::from(resolved.icon))
}

/// Resolve a Nerd Font v3 icon and semantic color for an extension cohort
/// (with or without a leading `.`, ASCII case-insensitive, including compound
/// suffixes such as `"tar.gz"` or `"d.ts"`).
pub fn nerd_for_extension(ext: &str) -> Option<ResolvedNerdIcon> {
    let trimmed = ext.strip_prefix('.').unwrap_or(ext);
    if trimmed.is_empty() {
        return None;
    }
    let lower = LowerAscii::from_str(trimmed);
    nerd_extension_icon(lower.as_str())
}

fn single_extension_bytes(name_bytes: &[u8]) -> Option<&[u8]> {
    let dot = name_bytes.iter().rposition(|&b| b == b'.')?;
    (dot > 0 && dot + 1 < name_bytes.len()).then_some(&name_bytes[dot + 1..])
}

/// ASCII-lowercased string avoiding heap allocation for lowercase inputs and
/// mixed-case names up to [`STACK_LOWER_LEN`] bytes.
enum LowerAscii<'a> {
    Borrowed(&'a str),
    Stack {
        buf: [u8; STACK_LOWER_LEN],
        len: usize,
    },
    Owned(String),
}

impl<'a> LowerAscii<'a> {
    fn from_str(input: &'a str) -> Self {
        if !input.bytes().any(|b| b.is_ascii_uppercase()) {
            return Self::Borrowed(input);
        }
        if input.len() <= STACK_LOWER_LEN {
            let mut buf = [0u8; STACK_LOWER_LEN];
            for (dst, &src) in buf.iter_mut().zip(input.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            Self::Stack {
                buf,
                len: input.len(),
            }
        } else {
            Self::Owned(input.to_ascii_lowercase())
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(s) => s,
            Self::Stack { buf, len } => {
                std::str::from_utf8(&buf[..*len]).expect("ASCII lowercasing preserves UTF-8")
            }
            Self::Owned(s) => s.as_str(),
        }
    }
}

/// Directory name overrides checked before the open/closed folder fallback.
fn nerd_directory_icon(lower: &str) -> Option<ResolvedNerdIcon> {
    use IconColor as C;
    let (glyph, color) = match lower {
        ".git" => ("\u{e5fb}", C::Orange),
        ".github" => ("\u{e5fd}", C::Purple),
        "src" => ("\u{f08de}", C::Cyan),
        "tests" | "test" => ("\u{f0668}", C::Green),
        "docs" | "doc" | "documents" => ("\u{f0c82}", C::Blue),
        "target" | "dist" | "out" | "build" => ("\u{f19fc}", C::Orange),
        "node_modules" | ".npm" | "npm_cache" => ("\u{e5fa}", C::Red),
        ".config" | "config" | "etc" | "include" => ("\u{e5fc}", C::Yellow),
        ".vscode" => ("\u{f0a1e}", C::Blue),
        ".idea" => ("\u{e7b5}", C::Magenta),
        ".cargo" => ("\u{e68b}", C::Orange),
        ".agents" | ".claude" => ("\u{f06a9}", C::Purple),
        ".ssh" | "ssh" => ("\u{f08ac}", C::Yellow),
        ".trash" => ("\u{f1f8}", C::Gray),
        "bin" | "lib" => ("\u{eb9c}", C::Green),
        "assets" | "pictures" => ("\u{f024f}", C::Magenta),
        "desktop" => ("\u{f108}", C::Blue),
        "downloads" => ("\u{f024d}", C::Cyan),
        "music" => ("\u{f1359}", C::Purple),
        "movies" => ("\u{f0fce}", C::Magenta),
        "videos" => ("\u{f03d}", C::Magenta),
        "home" => ("\u{f10b5}", C::Blue),
        _ => return None,
    };
    Some(ResolvedNerdIcon::new(glyph, color))
}

fn matches_stem_prefix(lower: &str, stem: &str) -> bool {
    lower == stem
        || lower
            .strip_prefix(stem)
            .is_some_and(|rest| rest.starts_with(['.', '-', '_']))
}

/// Exact filename and dotfile overrides (matched ASCII case-insensitively).
fn nerd_filename_icon(lower: &str) -> Option<ResolvedNerdIcon> {
    use IconColor as C;
    let exact = match lower {
        // Rust / Cargo
        "cargo.toml"
        | "cargo.lock"
        | ".rustfmt.toml"
        | "rustfmt.toml"
        | "rust-toolchain"
        | "rust-toolchain.toml"
        | "clippy.toml"
        | ".clippy.toml" => ("\u{e68b}", C::Orange),

        // Containers & compose
        "dockerfile"
        | "containerfile"
        | ".dockerignore"
        | "docker-compose.yml"
        | "docker-compose.yaml"
        | "compose.yml"
        | "compose.yaml" => ("\u{e650}", C::Blue),

        // Build systems
        "makefile" | "gnumakefile" | "bsdmakefile" => ("\u{e673}", C::Yellow),
        "cmakelists.txt" => ("\u{e794}", C::Blue),
        "justfile" | ".justfile" => ("\u{f0ad}", C::Orange),

        // JavaScript / TypeScript / Node / Bun
        "package.json" | "package-lock.json" | ".npmrc" | ".npmignore" => ("\u{e71e}", C::Red),
        "yarn.lock" | ".yarnrc" | ".yarnrc.yml" => ("\u{e6a7}", C::Cyan),
        "pnpm-lock.yaml" | "pnpm-workspace.yaml" => ("\u{e71e}", C::Orange),
        "tsconfig.json" => ("\u{e628}", C::Blue),
        "jsconfig.json" => ("\u{e74e}", C::Yellow),
        "bun.lockb" | "bun.lock" => ("\u{e76f}", C::Yellow),
        "dprint.json" | ".dprint.json" => ("\u{e60b}", C::Cyan),

        // Go / Nix / Python / Ruby / Zig
        "go.mod" | "go.sum" | "go.work" => ("\u{e65e}", C::Cyan),
        "flake.nix" | "flake.lock" => ("\u{f313}", C::Cyan),
        "pyproject.toml" | "requirements.txt" | "pipfile" | "pipfile.lock" | "uv.lock"
        | "setup.py" | "setup.cfg" => ("\u{e606}", C::Yellow),
        "gemfile" | "gemfile.lock" | "rakefile" => ("\u{e739}", C::Red),
        "build.zig.zon" | "build.zig" => ("\u{e6a9}", C::Orange),

        // Git & editor config
        ".gitignore" | ".gitattributes" | ".gitmodules" | ".gitconfig" | ".gitkeep" => {
            ("\u{f02a2}", C::Orange)
        }
        ".editorconfig" => ("\u{e652}", C::Gray),
        ".env" | ".envrc" => ("\u{f462}", C::Yellow),

        // Shell & editor dotfiles
        ".bashrc" | ".zshrc" | ".profile" | ".bash_profile" | ".zprofile" | ".zshenv"
        | ".bash_logout" => ("\u{f1183}", C::Green),
        ".vimrc" | ".gvimrc" | "_vimrc" => ("\u{e7c5}", C::Green),
        ".prettierrc" => ("\u{e6b4}", C::Cyan),
        ".eslintrc" | "eslint.config.js" | "eslint.config.mjs" | "eslint.config.ts" => {
            ("\u{e655}", C::Purple)
        }
        ".ds_store" => ("\u{f179}", C::Gray),

        // SSH & keys
        "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa" => ("\u{f0306}", C::Yellow),
        "id_rsa.pub" | "id_ed25519.pub" | "id_ecdsa.pub" | "id_dsa.pub" => ("\u{f0dd6}", C::Yellow),
        "authorized_keys" | "known_hosts" => ("\u{f08c0}", C::Yellow),

        // AI / Agent instruction docs
        "agents.md" | "claude.md" => ("\u{f06a9}", C::Purple),

        _ => {
            // Prefix-matched filename families.
            if lower.starts_with(".env.") {
                return Some(ResolvedNerdIcon::new("\u{f462}", C::Yellow));
            }
            if lower.starts_with(".prettierrc.") {
                return Some(ResolvedNerdIcon::new("\u{e6b4}", C::Cyan));
            }
            if lower.starts_with(".eslintrc.") {
                return Some(ResolvedNerdIcon::new("\u{e655}", C::Purple));
            }
            if (lower.starts_with("docker-compose.") || lower.starts_with("compose."))
                && (lower.ends_with(".yml") || lower.ends_with(".yaml"))
            {
                return Some(ResolvedNerdIcon::new("\u{e650}", C::Blue));
            }
            if matches_stem_prefix(lower, "readme") {
                return Some(ResolvedNerdIcon::new("\u{f00ba}", C::Cyan));
            }
            if matches_stem_prefix(lower, "license")
                || matches_stem_prefix(lower, "licence")
                || matches_stem_prefix(lower, "copying")
            {
                return Some(ResolvedNerdIcon::new("\u{f02d}", C::Yellow));
            }
            if matches_stem_prefix(lower, "changelog") {
                return Some(ResolvedNerdIcon::new("\u{f1ea}", C::Green));
            }
            if matches_stem_prefix(lower, "security") {
                return Some(ResolvedNerdIcon::new("\u{f0483}", C::Red));
            }
            if matches_stem_prefix(lower, "todo") {
                return Some(ResolvedNerdIcon::new("\u{f0ae}", C::Yellow));
            }
            if matches_stem_prefix(lower, "authors") || matches_stem_prefix(lower, "contributors") {
                return Some(ResolvedNerdIcon::new("\u{edca}", C::Blue));
            }
            if matches_stem_prefix(lower, "contributing") {
                return Some(ResolvedNerdIcon::new("\u{f00ba}", C::Green));
            }
            return None;
        }
    };
    Some(ResolvedNerdIcon::new(exact.0, exact.1))
}

const COMPOUND_SUFFIX_ICONS: &[(&str, &str, IconColor)] = &[
    (".tar.gz", "\u{f410}", IconColor::Red),
    (".tar.bz2", "\u{f410}", IconColor::Red),
    (".tar.xz", "\u{f410}", IconColor::Red),
    (".tar.zst", "\u{f410}", IconColor::Red),
    (".tar.lz4", "\u{f410}", IconColor::Red),
    (".tar.lz", "\u{f410}", IconColor::Red),
    (".tar.br", "\u{f410}", IconColor::Red),
    (".d.ts", "\u{e628}", IconColor::Blue),
    (".d.mts", "\u{e628}", IconColor::Blue),
    (".d.cts", "\u{e628}", IconColor::Blue),
    (".c.j2", "\u{e61e}", IconColor::Blue),
    (".h.j2", "\u{e61e}", IconColor::Blue),
    (".min.js", "\u{e74e}", IconColor::Yellow),
    (".min.css", "\u{e749}", IconColor::Blue),
];

/// Compound suffix matches requiring a non-empty stem (works on non-UTF-8 stems).
fn nerd_compound_suffix_icon(name_bytes: &[u8]) -> Option<ResolvedNerdIcon> {
    COMPOUND_SUFFIX_ICONS
        .iter()
        .filter(|(suffix, _, _)| {
            name_bytes.len() > suffix.len()
                && name_bytes[name_bytes.len() - suffix.len()..]
                    .eq_ignore_ascii_case(suffix.as_bytes())
        })
        .max_by_key(|(suffix, _, _)| suffix.len())
        .map(|(_, glyph, color)| ResolvedNerdIcon::new(glyph, *color))
}

/// Extension lookup table using verified Nerd Font v3 non-deprecated codepoints.
fn nerd_extension_icon(lower: &str) -> Option<ResolvedNerdIcon> {
    use IconColor as C;
    let (glyph, color) = match lower {
        // Programming languages
        "rs" | "rlib" => ("\u{e68b}", C::Orange),
        "py" | "pyi" | "pyw" | "whl" | "pyc" | "pyo" => ("\u{e606}", C::Yellow),
        "js" | "mjs" | "cjs" | "min.js" => ("\u{e74e}", C::Yellow),
        "ts" | "mts" | "cts" | "d.ts" | "d.mts" | "d.cts" => ("\u{e628}", C::Blue),
        "jsx" | "tsx" => ("\u{e7ba}", C::Cyan),
        "go" => ("\u{e65e}", C::Cyan),
        "c" | "h" | "m" | "mm" | "c.j2" | "h.j2" => ("\u{e61e}", C::Blue),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "ino" => ("\u{e61d}", C::Blue),
        "cs" | "csx" => ("\u{f031b}", C::Purple),
        "java" | "jar" | "war" | "class" => ("\u{e256}", C::Orange),
        "kt" | "kts" => ("\u{e634}", C::Purple),
        "swift" => ("\u{e755}", C::Orange),
        "rb" | "erb" | "gemspec" => ("\u{e739}", C::Red),
        "php" => ("\u{e73d}", C::Purple),
        "lua" => ("\u{e620}", C::Blue),
        "pl" | "pm" | "t" => ("\u{e67e}", C::Blue),
        "sh" | "bash" | "zsh" | "fish" | "ksh" | "nu" | "awk" | "csh" | "tcsh" => {
            ("\u{f489}", C::Green)
        }
        "ps1" | "psm1" | "psd1" => ("\u{ebc7}", C::Blue),
        "bat" | "cmd" | "exe" | "com" => ("\u{ebc4}", C::Green),
        "nix" => ("\u{f313}", C::Cyan),
        "zig" | "zon" => ("\u{e6a9}", C::Orange),
        "hs" | "lhs" => ("\u{e777}", C::Purple),
        "ml" | "mli" => ("\u{e67a}", C::Orange),
        "ex" | "exs" | "heex" | "eex" => ("\u{e62d}", C::Purple),
        "erl" | "hrl" => ("\u{e7b1}", C::Red),
        "clj" | "cljc" | "edn" => ("\u{e768}", C::Green),
        "cljs" => ("\u{e76a}", C::Cyan),
        "dart" => ("\u{e798}", C::Cyan),
        "scala" | "sc" | "sbt" => ("\u{e737}", C::Red),
        "nim" | "nims" => ("\u{e677}", C::Yellow),
        "jl" => ("\u{e624}", C::Purple),
        "r" | "rmd" => ("\u{e68a}", C::Blue),
        "gleam" => ("\u{f09a5}", C::Magenta),
        "fs" | "fsx" | "fsi" => ("\u{e7a7}", C::Cyan),
        "asm" | "s" | "nasm" => ("\u{e637}", C::Red),
        "sv" | "svh" | "v" | "vh" | "vhdl" => ("\u{f035b}", C::Cyan),
        "groovy" | "gradle" => ("\u{e775}", C::Cyan),
        "sol" => ("\u{e656}", C::Gray),
        "proto" => ("\u{e6b2}", C::Cyan),
        "wat" | "wast" => ("\u{eae8}", C::Purple),

        // Web, data & configuration
        "html" | "htm" | "xhtml" => ("\u{f13b}", C::Orange),
        "css" | "min.css" => ("\u{e749}", C::Blue),
        "scss" | "sass" => ("\u{e603}", C::Magenta),
        "less" => ("\u{e758}", C::Blue),
        "vue" => ("\u{f0844}", C::Green),
        "svelte" => ("\u{e697}", C::Orange),
        "graphql" | "gql" => ("\u{e662}", C::Magenta),
        "json" | "jsonc" | "json5" | "jsonl" | "ndjson" => ("\u{e60b}", C::Yellow),
        "yaml" | "yml" => ("\u{e8eb}", C::Red),
        "toml" => ("\u{e6b2}", C::Orange),
        "xml" | "xsd" | "xsl" | "xslt" | "wsdl" => ("\u{f05c0}", C::Orange),
        "ini" | "cfg" | "conf" | "config" | "properties" | "env" => ("\u{f107b}", C::Gray),
        "tf" | "tfvars" | "hcl" => ("\u{f1062}", C::Purple),
        "service" | "socket" | "timer" | "mount" | "target" => ("\u{eba2}", C::Gray),
        "vim" | "vimrc" => ("\u{e7c5}", C::Green),
        "el" | "elc" => ("\u{e632}", C::Purple),
        "lock" => ("\u{f023}", C::Gray),
        "dockerfile" => ("\u{e650}", C::Blue),
        "cmake" => ("\u{e794}", C::Blue),
        "mk" => ("\u{e673}", C::Yellow),

        // Documents & prose
        "md" | "markdown" | "mdx" => ("\u{f48a}", C::Cyan),
        "txt" | "rst" | "adoc" | "asciidoc" | "rtf" => ("\u{f15c}", C::Default),
        "org" => ("\u{e633}", C::Green),
        "log" => ("\u{f18d}", C::Gray),
        "diff" | "patch" => ("\u{f440}", C::Green),
        "pdf" => ("\u{f1c1}", C::Red),
        "doc" | "docx" | "odt" => ("\u{f1c2}", C::Blue),
        "xls" | "xlsx" | "ods" | "tsv" => ("\u{f1c3}", C::Green),
        "csv" => ("\u{eefc}", C::Green),
        "ppt" | "pptx" | "odp" => ("\u{f1c4}", C::Orange),
        "epub" | "mobi" | "azw" | "azw3" | "djvu" => ("\u{e28b}", C::Orange),
        "tex" | "latex" | "bib" | "sty" | "cls" => ("\u{e69b}", C::Green),
        "typ" => ("\u{f37f}", C::Cyan),
        "srt" | "vtt" | "ass" | "ssa" | "sub" => ("\u{f0a16}", C::Gray),

        // Images, vector, design & 3D
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico" | "tif" | "tiff" | "avif"
        | "heic" | "heif" | "jxl" | "apng" | "raw" | "cr2" | "nef" | "dng" | "qoi" | "tga"
        | "exr" | "hdr" => ("\u{f1c5}", C::Magenta),
        "svg" | "svgz" | "eps" | "ps" | "ai" => ("\u{f0559}", C::Orange),
        "psd" | "psb" => ("\u{e7b8}", C::Blue),
        "xcf" => ("\u{f338}", C::Purple),
        "blend" => ("\u{f00ab}", C::Orange),
        "stl" | "fbx" | "glb" | "gltf" | "3mf" | "obj" | "dae" | "ply" => ("\u{f01a7}", C::Cyan),

        // Audio & video
        "mp3" | "flac" | "wav" | "ogg" | "oga" | "opus" | "m4a" | "aac" | "wma" | "aiff"
        | "aif" | "alac" | "mid" | "midi" | "weba" | "spx" => ("\u{f001}", C::Purple),
        "m3u" | "m3u8" | "pls" => ("\u{f0cb9}", C::Purple),
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg" | "ogv"
        | "3gp" | "3g2" | "m2ts" | "vob" => ("\u{f03d}", C::Magenta),

        // Archives & packages
        "tar" | "zip" | "gz" | "gzip" | "bz2" | "bzip2" | "xz" | "zst" | "zstd" | "lz4" | "lz"
        | "lzma" | "7z" | "rar" | "cpio" | "tgz" | "tbz2" | "txz" | "tzst" | "cab" | "ar"
        | "br" | "tar.gz" | "tar.bz2" | "tar.xz" | "tar.zst" | "tar.lz4" | "tar.lz" | "tar.br" => {
            ("\u{f410}", C::Red)
        }
        "deb" => ("\u{e77d}", C::Red),
        "rpm" => ("\u{e7bb}", C::Red),
        "apk" => ("\u{e70e}", C::Green),
        "msi" => ("\u{f17a}", C::Blue),

        // Databases
        "sql" | "db" | "duckdb" | "parquet" | "arrow" | "avro" | "mdb" | "accdb" => {
            ("\u{f1c0}", C::Yellow)
        }
        "sqlite" | "sqlite3" | "db3" | "s3db" => ("\u{e7c4}", C::Blue),
        "rdb" => ("\u{e76d}", C::Red),

        // Executables, libraries & system artifacts
        "elf" | "bin" | "o" | "wasm" | "out" => ("\u{eae8}", C::Green),
        "dll" | "lib" => ("\u{eb9c}", C::Blue),
        "so" | "ko" | "a" => ("\u{f17c}", C::Green),
        "dylib" | "plist" | "app" | "pkg" => ("\u{f179}", C::Gray),

        // Fonts
        "ttf" | "otf" | "woff" | "woff2" | "eot" | "bdf" | "pcf" | "psf" => ("\u{f031}", C::Purple),

        // Keys, certificates & cryptography
        "key" | "pem" | "p12" | "pfx" | "jks" | "keystore" => ("\u{eb11}", C::Yellow),
        "pub" => ("\u{f0dd6}", C::Yellow),
        "crt" | "cer" | "der" | "csr" | "crl" => ("\u{eafa}", C::Yellow),
        "gpg" | "pgp" | "age" | "asc" => ("\u{f099d}", C::Yellow),
        "sig" => ("\u{f19c3}", C::Yellow),
        "kdbx" => ("\u{f23e}", C::Green),

        // Disk & VM images
        "iso" | "img" | "dmg" | "qcow2" | "qcow" | "vmdk" | "vdi" | "vhd" | "vhdx" | "squashfs"
        | "rom" => ("\u{e271}", C::Orange),

        _ => return None,
    };
    Some(ResolvedNerdIcon::new(glyph, color))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_type::{ProbePolicy, resolve_entry};

    #[test]
    fn directory_icons_check_special_names_before_open_closed_fallback() {
        let dir_resolved = resolve_entry(
            Path::new("anything"),
            EntryKind::Directory,
            ProbePolicy::NameOnly,
        );

        assert_eq!(
            resolve_nerd_icon(
                Path::new(".git"),
                EntryKind::Directory,
                false,
                &dir_resolved
            ),
            ResolvedNerdIcon::new("\u{e5fb}", IconColor::Orange)
        );
        assert_eq!(
            resolve_nerd_icon(
                Path::new("repo/SRC"),
                EntryKind::Directory,
                true,
                &dir_resolved
            ),
            ResolvedNerdIcon::new("\u{f08de}", IconColor::Cyan)
        );
        assert_eq!(
            resolve_nerd_icon(
                Path::new("plain_dir"),
                EntryKind::Directory,
                false,
                &dir_resolved
            ),
            ResolvedNerdIcon::new("\u{e5ff}", IconColor::Blue)
        );
        assert_eq!(
            resolve_nerd_icon(
                Path::new("plain_dir"),
                EntryKind::Directory,
                true,
                &dir_resolved
            ),
            ResolvedNerdIcon::new("\u{f115}", IconColor::Blue)
        );
    }

    #[test]
    fn nerd_for_extension_handles_dots_case_and_compound_suffixes() {
        assert_eq!(
            nerd_for_extension("rs"),
            Some(ResolvedNerdIcon::new("\u{e68b}", IconColor::Orange))
        );
        assert_eq!(nerd_for_extension(".RS"), nerd_for_extension("rs"));
        assert_eq!(
            nerd_for_extension("tar.gz"),
            Some(ResolvedNerdIcon::new("\u{f410}", IconColor::Red))
        );
        assert_eq!(
            nerd_for_extension("D.TS"),
            Some(ResolvedNerdIcon::new("\u{e628}", IconColor::Blue))
        );
        assert_eq!(nerd_for_extension(""), None);
        assert_eq!(nerd_for_extension("."), None);
        assert_eq!(nerd_for_extension("totally_unknown_ext"), None);
    }

    #[test]
    fn filename_prefix_does_not_overmatch_unrelated_identifiers() {
        let resolved = resolve_entry(
            Path::new("readmeister.rs"),
            EntryKind::File,
            ProbePolicy::NameOnly,
        );
        assert_eq!(
            resolve_nerd_icon(
                Path::new("readmeister.rs"),
                EntryKind::File,
                false,
                &resolved
            ),
            ResolvedNerdIcon::new("\u{e68b}", IconColor::Orange)
        );
    }

    #[test]
    fn resolve_nerd_icon_by_name_matches_known_files_and_returns_none_for_unknown() {
        for (name, expected) in [
            (
                "id_rsa",
                ResolvedNerdIcon::new("\u{f0306}", IconColor::Yellow),
            ),
            (
                "authorized_keys",
                ResolvedNerdIcon::new("\u{f08c0}", IconColor::Yellow),
            ),
            (
                ".bashrc",
                ResolvedNerdIcon::new("\u{f1183}", IconColor::Green),
            ),
            (
                ".gitconfig",
                ResolvedNerdIcon::new("\u{f02a2}", IconColor::Orange),
            ),
            ("TODO", ResolvedNerdIcon::new("\u{f0ae}", IconColor::Yellow)),
            (
                "SECURITY",
                ResolvedNerdIcon::new("\u{f0483}", IconColor::Red),
            ),
        ] {
            assert_eq!(
                resolve_nerd_icon_by_name(Path::new(name), EntryKind::File, false),
                Some(expected),
                "{name}"
            );
        }
        assert_eq!(
            resolve_nerd_icon_by_name(Path::new("mystery_blob"), EntryKind::File, false),
            None
        );
        assert_eq!(
            resolve_nerd_icon_by_name(Path::new("src"), EntryKind::Directory, false),
            Some(ResolvedNerdIcon::new("\u{f08de}", IconColor::Cyan))
        );
    }
}
