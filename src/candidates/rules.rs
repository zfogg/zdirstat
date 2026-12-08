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

#[derive(Clone, Copy)]
pub(super) struct DirectoryMatch<'a> {
    pub(super) reason: Reason,
    pub(super) rule: &'static str,
    pub(super) marker: Option<&'a Path>,
}

pub(super) fn directory<'a>(
    name: &OsStr,
    find_marker: impl Fn(MarkerScope, &[&str]) -> Option<&'a Path>,
) -> Option<DirectoryMatch<'a>> {
    use MarkerScope::{OutputDirectory, OutputFile, ProjectFile};
    let named_directory = |reason, rule| {
        Some(DirectoryMatch {
            reason,
            rule,
            marker: None,
        })
    };
    let marked_build = |rule, marker: Option<&'a Path>| {
        marker.map(|marker| DirectoryMatch {
            reason: Reason::Build,
            rule,
            marker: Some(marker),
        })
    };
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
        named_directory(Reason::Cache, "recognized cache directory name")
    } else if named(name, &["tmp", "temp"]) {
        named_directory(Reason::Temporary, "recognized temporary directory name")
    } else if named(name, &["target"]) {
        marked_build(
            "Cargo target directory",
            find_marker(ProjectFile, &["Cargo.toml"])
                .or_else(|| find_marker(OutputFile, &[".rustc_info.json", "CACHEDIR.TAG"])),
        )
    } else if named(name, &["build", "dist", "out"]) {
        marked_build(
            "project build output directory",
            find_marker(
                ProjectFile,
                &["package.json", "pyproject.toml", "CMakeLists.txt"],
            )
            .or_else(|| find_marker(OutputFile, &["CMakeCache.txt"]))
            .or_else(|| find_marker(OutputDirectory, &["CMakeFiles"])),
        )
    } else if named(name, &["bin", "obj"]) {
        marked_build(
            ".NET build output directory",
            find_marker(ProjectFile, &["*.csproj", "*.fsproj", "*.vbproj"]),
        )
    } else if named(name, &["node_modules"]) {
        marked_build(
            "JavaScript dependency directory",
            find_marker(ProjectFile, &["package.json"])
                .or_else(|| find_marker(OutputFile, &[".package-lock.json"]))
                .or_else(|| find_marker(OutputDirectory, &[".pnpm"])),
        )
    } else if named(name, &["DerivedData", ".next", ".gradle"]) {
        named_directory(Reason::Build, "recognized build directory name")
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
