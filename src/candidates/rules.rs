use std::{ffi::OsStr, path::Path};

use super::Reason;

pub(super) fn named(name: &OsStr, names: &[&str]) -> bool {
    names.iter().any(|candidate| {
        name.as_encoded_bytes()
            .eq_ignore_ascii_case(candidate.as_bytes())
    })
}

pub(super) enum MarkerScope {
    ProjectFile,
    OutputFile,
    OutputDirectory,
}

pub(super) fn directory(
    name: &OsStr,
    has_marker: impl Fn(MarkerScope, &[&str]) -> bool,
) -> Option<Reason> {
    use MarkerScope::{OutputDirectory, OutputFile, ProjectFile};
    if named(
        name,
        &[
            ".cache",
            ".pytest_cache",
            ".mypy_cache",
            ".ruff_cache",
            "__pycache__",
            "Caches",
            "INetCache",
        ],
    ) {
        Some(Reason::Cache)
    } else if named(name, &["tmp", "temp"]) {
        Some(Reason::Temporary)
    } else if (named(name, &["target"])
        && (has_marker(ProjectFile, &["Cargo.toml"])
            || has_marker(OutputFile, &[".rustc_info.json", "CACHEDIR.TAG"])))
        || (named(name, &["build", "dist", "out"])
            && (has_marker(
                ProjectFile,
                &["package.json", "pyproject.toml", "CMakeLists.txt"],
            ) || has_marker(OutputFile, &["CMakeCache.txt"])
                || has_marker(OutputDirectory, &["CMakeFiles"])))
        || (named(name, &["bin", "obj"])
            && has_marker(ProjectFile, &["*.csproj", "*.fsproj", "*.vbproj"]))
        || (named(name, &["node_modules"])
            && (has_marker(ProjectFile, &["package.json"])
                || has_marker(OutputFile, &[".package-lock.json"])
                || has_marker(OutputDirectory, &[".pnpm"])))
        || named(name, &["DerivedData", ".next", ".gradle"])
    {
        Some(Reason::Build)
    } else {
        None
    }
}

pub(super) fn marker(name: &OsStr, markers: &[&str]) -> bool {
    named(name, markers)
        || Path::new(name).extension().is_some_and(|extension| {
            markers.iter().any(|marker| {
                marker
                    .strip_prefix("*.")
                    .is_some_and(|suffix| named(extension, &[suffix]))
            })
        })
}

pub(super) fn protected(name: &OsStr) -> bool {
    named(name, &[".git", ".hg", ".svn"])
}

pub(super) fn file(name: &OsStr, context: Option<(Reason, &OsStr)>) -> Option<Reason> {
    let name_bytes = name.as_encoded_bytes();
    let extension = Path::new(name).extension().unwrap_or_default();
    let category = context.map(|(reason, _)| reason);
    let javascript_tree =
        context.is_some_and(|(_, anchor)| named(anchor, &["node_modules", ".next"]));
    if named(
        extension,
        &["tmp", "temp", "swp", "swo", "part", "crdownload"],
    ) || name_bytes.ends_with(b"~")
        || (category == Some(Reason::Temporary) && named(extension, &["log", "pid"]))
    {
        Some(Reason::Temporary)
    } else if named(extension, &["cache", "pyc", "pyo"])
        || (category == Some(Reason::Cache)
            && (named(extension, &["dat", "bin", "stamp", "idx"])
                || named(name, &["CACHEDIR.TAG"])))
    {
        Some(Reason::Cache)
    } else if named(
        extension,
        &["o", "obj", "pch", "rmeta", "rlib", "ilk", "pdb", "dSYM"],
    ) || (category == Some(Reason::Build)
        && (named(
            extension,
            &[
                "a", "lib", "d", "so", "dylib", "dll", "exe", "wasm", "whl", "class", "jar",
                "ninja", "rsp", "tlog", "stamp", "pyd", "exp", "res",
            ],
        ) || named(
            name,
            &[
                "CACHEDIR.TAG",
                ".rustc_info.json",
                ".cargo-lock",
                "CMakeCache.txt",
                "cmake_install.cmake",
                "Makefile",
                "build.ninja",
            ],
        )))
        || (javascript_tree
            && (named(
                extension,
                &["js", "mjs", "cjs", "ts", "json", "map", "node", "css"],
            ) || named(name, &["README", "README.md", "LICENSE", "LICENSE.md"])))
    {
        Some(Reason::Build)
    } else {
        None
    }
}
