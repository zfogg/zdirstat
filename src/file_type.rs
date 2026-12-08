//! Version 1 filename suffix rules shared by persistent queries and file-type views.

use std::{
    ffi::{OsStr, OsString},
    path::Path,
};

// A registered suffix starts with a dot. Choose the longest matching suffix
// so new rules can extend existing groups without depending on list order.
const COMPOUND_SUFFIXES: &[&str] = &[
    ".c.j2", ".d.ts", ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst",
];
const EXACT_NO_EXTENSION: &[&str] = &["makefile", ".env"];

/// Classify a basename without filesystem I/O. The returned key has no leading
/// dot and folds ASCII case while retaining any non-ASCII native spelling.
pub fn extension(path: &Path) -> Option<OsString> {
    let mut name = path.file_name()?.to_os_string();
    name.make_ascii_lowercase();
    if EXACT_NO_EXTENSION
        .iter()
        .any(|exact| name == OsStr::new(exact))
    {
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
