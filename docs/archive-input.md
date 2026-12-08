# Archive input

ZIP, TAR, and gzip TAR can share the same read-only snapshot used for a directory. The archive provider never extracts members. The native file path identifies the container. Member paths are relative to a separate virtual root. Calls to the provider use `archive::open_archive(path)` after resolving the requested regular file. An ordinary file returns `Ok(None)`. A structurally readable archive may carry path-specific issues and partial totals. Corruption, encryption, unsupported wrappers, I/O failures, and exhausted limits return an error before presentation.

```text
zdirstat backup.zip
zdirstat --tui backup.tar.gz
zdirstat backup.tar --output-file archive-map.png
```

## Formats and dependencies

| Container | Reader behavior                                                                                                                                                                                                                                                                                                                                                                                           |
| --------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| ZIP       | `rawzip` 0.5 with its standard-library feature provides a bounded-buffer central directory iterator, including ZIP64, raw names and duplicate records. The provider validates local header signatures and member data bounds, then uses the lengths in the index. It never decompresses a member or reads its payload to check CRC. ZIP with encrypted entries or metadata and split ZIP are unsupported. |
| TAR       | `tar` 0.4 with default features disabled provides the GNU, ustar and legacy header decoders. The provider checks header checksums and seeks over padded payloads. It reads bounded GNU long-name and PAX metadata. PAX path, size and absolute mtime are available where recorded. Sparse TAR extensions and global PAX path or size overrides are unsupported.                                           |
| gzip TAR  | `flate2` 1.1 with only the `miniz_oxide` feature streams gzip and validates its integrity trailer. This reuses the Rust deflate backend already present through PNG. The provider checks the decoded content for TAR and discards payloads in bounded chunks. A standalone gzip stream without TAR is unsupported.                                                                                        |

[rawzip](https://docs.rs/rawzip/latest/rawzip/) · [tar](https://docs.rs/tar/0.4.46/tar/) · [flate2](https://docs.rs/flate2/latest/flate2/)

bzip2, xz and Zstandard signatures receive wrapper-specific unsupported errors. bzip2 could use `bzip2` with its Rust backend, xz has a pure-Rust option in `lzma-rust2`, and Zstandard has a streaming Rust decoder in `ruzstd`. Each adds a decode path and a distinct memory budget for the wrapper's block, dictionary or window. The initial release ships only gzip, with no new native decompression dependencies. Signatures and validated TAR headers take precedence over suffixes. Recognized archive suffixes help diagnose missing or invalid signatures. [bzip2](https://docs.rs/bzip2/latest/bzip2/) · [lzma-rust2](https://docs.rs/lzma-rust2/latest/lzma_rust2/) · [ruzstd](https://docs.rs/ruzstd/latest/ruzstd/)

## Paths, metrics, and coverage

- Member paths use `/` as the archive separator. Empty components and `.` normalize away. Absolute names, Windows drive syntax at the root, backslashes, NUL and any `..` component are skipped with an issue. Invalid UTF-8 and terminal control bytes appear as reversible `%HH` sequences. A literal percent sign is represented as `%25`. No member path is used to open a host path.
- Parent directories are synthesized as needed. An explicit directory can later supply metadata for a synthesized row. The first usable member wins a duplicate or conflict, and issues mark the affected directory and its ancestors partial. IDs come from sorted normalized paths. ZIP and TAR symlinks and TAR hard links stay as leaf entries and contribute no file data. The reader neither looks up their targets nor recurses into archive members.
- The map measures uncompressed regular-file lengths. Container file length is shown separately, as are packed ZIP lengths in entry details when available. Per-member filesystem allocation and reclaimable bytes are unknown. An allocated request falls back to the archive's apparent metric and the renderers label the change.
- TAR mtime and ZIP UTC metadata are used when available. DOS-local ZIP timestamps have no time zone and stay unknown for absolute age calculations. Birth time is unknown. Synthesized directories have no native modification timestamp.
- Defaults cap input records and visible entries at 250,000 each, depth at 128, and raw member names at 4 KiB. The reader caps indexed path storage, ZIP index bytes and cumulative TAR extension payloads at 64 MiB each, with a 1 MiB ceiling on any single TAR extension. It caps a declared member at 1 TiB and the encoded and decoded gzip streams at 16 GiB each. Plain TAR payloads are skipped by seeking within the file. A reader can supply a smaller `ArchiveLimits` via `open_archive_with_limits`.

Run `cargo test --locked --test archive_input` for the format, coverage, resource and cross-renderer fixtures. The [six checked-in archives](../tests/fixtures/archives) contain the same nested files in ZIP, TAR, gzip TAR, bzip2 TAR, xz TAR and Zstandard TAR. Tests copy the fixtures to a disposable directory, check the three supported formats and the three distinct unsupported-wrapper diagnostics, and compare the input contents before and after reading. Regenerate the fixtures with `python tests/fixtures/archives/generate.py` and the `zstd` executable on PATH. The test suite itself requires only Rust and the committed fixtures.
