# Local ntfs-mft patch

This is the source from [ntfs-mft 0.1.0](https://github.com/wangfu91/ntfs-mft),
distributed under the MIT license in `LICENSE`. The crates.io package SHA-256 is
`f1378f68110f13e8a0a5c56f521721b5dded69bb263dd7551784d0c98335945f`.
Examples, benchmarks and external test fixtures are omitted.

The local patch exposes a pinned volume source, duplicates the original handle
when opening MFT byte readers, exposes the serial parsed from its boot sector,
and allows callers to select a larger MFT volume-read buffer.
It also exposes an owned positional volume reader for same-volume directory
index traversal, without asserting that the reader is transferable across threads.
This keeps independent readers bound to the originally opened volume instead of
resolving a potentially changed drive letter or mount path again.
On Windows it also exposes a read-only reopen of the same volume object for
record verification. Reopening is not a filesystem consistency guarantee.
The patch also exposes cache invalidation and controlled mutable reader access
for record verification. These discard only process-local cached bytes; they
do not flush filesystem metadata or provide a consistent live snapshot.
The vendored Rust source is excluded from repository-wide dprint formatting;
format edited files with `rustfmt --edition 2024 --config skip_children=true`.
