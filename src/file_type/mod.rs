//! Version 1 filename suffix rules shared by persistent queries and file-type views.

use std::{
    ffi::{OsStr, OsString},
    path::Path,
};

mod groups;
mod icons;
mod nerd_icons;
pub(crate) use groups::capture_proven_type_scope;
pub(crate) mod metrics;
pub use groups::{
    CapturedIndexedMarks, FileIcon, FileTypeIndex, FileTypeRow, IndexedCaptureRequest,
    IndexedCaptureScope, RankedTypeEvent, RankedTypeMarks, RankedTypeOutcome, RankedTypeRequest,
    RankedTypeSession, RankedTypeWindow, RankedTypeWorker, RemoteTypeError, RemoteTypeReview,
    ResolvedIndexedRankedReview, ResolvedRankedReview, TypeScope, TypeSort,
};
pub use icons::{EntryIcon, ProbePolicy, ResolvedFileType, resolve_entry};
pub use nerd_icons::{
    IconColor, IconStyle, ResolvedNerdIcon, nerd_for_extension, resolve_nerd_icon,
    resolve_nerd_icon_by_name,
};

/// Native, lossless identity of a filename extension cohort.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TypeKey {
    NoExtension,
    /// Native, ASCII-folded extension without its leading dot.
    Extension(OsString),
}

// A registered suffix starts with a dot. Choose the longest matching suffix
// so new rules can extend existing groups without depending on list order.
const COMPOUND_SUFFIXES: &[&str] = &[
    ".c.j2", ".d.ts", ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst",
];
const EXACT_NO_EXTENSION: &[(&str, FileIcon)] =
    &[("makefile", FileIcon::Code), (".env", FileIcon::Text)];

/// Version of the rules shared by the snapshot and persistent index.
/// Changing cohort boundaries requires rebuilding stored extension keys.
#[derive(Clone, Copy, Debug, Default)]
pub struct SuffixRules;

impl SuffixRules {
    pub const VERSION: u32 = 1;

    pub fn classify(self, path: &Path) -> TypeKey {
        extension(path).map_or(TypeKey::NoExtension, TypeKey::Extension)
    }
}

/// A basename-specific icon, independent of the deletion cohort.
pub fn basename_icon(path: &Path) -> Option<FileIcon> {
    let mut name = path.file_name()?.to_os_string();
    name.make_ascii_lowercase();
    exact_rule(&name)
}

fn exact_rule(name: &OsStr) -> Option<FileIcon> {
    EXACT_NO_EXTENSION
        .iter()
        .find_map(|(exact, icon)| (name == OsStr::new(exact)).then_some(*icon))
}

/// Classify a basename without filesystem I/O. The returned key has no leading
/// dot and folds ASCII case while retaining any non-ASCII native spelling.
pub fn extension(path: &Path) -> Option<OsString> {
    let mut name = path.file_name()?.to_os_string();
    name.make_ascii_lowercase();
    if exact_rule(&name).is_some() {
        return None;
    }
    let bytes = name.as_encoded_bytes();
    if let Some(suffix) = COMPOUND_SUFFIXES
        .iter()
        .filter(|suffix| bytes.len() > suffix.len() && bytes.ends_with(suffix.as_bytes()))
        .max_by_key(|suffix| suffix.len())
    {
        return Some(OsString::from(&suffix[1..]));
    }
    let suffix = Path::new(&name).extension()?;
    (!suffix.is_empty() && !suffix.as_encoded_bytes().iter().all(u8::is_ascii_digit))
        .then(|| suffix.to_os_string())
}
