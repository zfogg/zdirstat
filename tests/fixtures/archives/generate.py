"""Regenerate the equivalent ZIP and TAR fixtures. Requires zstd on PATH."""

import bz2
import gzip
import io
import lzma
import struct
import subprocess
import tarfile
import zipfile
from datetime import datetime, timezone
from pathlib import Path


FIXTURES = Path(__file__).resolve().parent
MTIME = 1_742_000_000
MEMBERS = {"dir/deep/payload": b"a" * 1024, "dir/nested.zip": b"opaque"}


def main():
    tar_bytes = io.BytesIO()
    with tarfile.open(fileobj=tar_bytes, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        for name, data in MEMBERS.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mtime = MTIME
            tar.addfile(info, io.BytesIO(data))

    raw_tar = tar_bytes.getvalue()
    (FIXTURES / "nested.tar").write_bytes(raw_tar)
    (FIXTURES / "nested.tar.gz").write_bytes(gzip.compress(raw_tar, mtime=0))
    (FIXTURES / "nested.tar.bz2").write_bytes(bz2.compress(raw_tar))
    (FIXTURES / "nested.tar.xz").write_bytes(
        lzma.compress(raw_tar, format=lzma.FORMAT_XZ)
    )
    compressed = subprocess.run(
        ["zstd", "-q", "--stdout", "--threads=1"],
        input=raw_tar,
        stdout=subprocess.PIPE,
        check=True,
    ).stdout
    (FIXTURES / "nested.tar.zst").write_bytes(compressed)

    with zipfile.ZipFile(FIXTURES / "nested.zip", "w") as archive:
        modified = datetime.fromtimestamp(MTIME, tz=timezone.utc)
        for name, data in MEMBERS.items():
            info = zipfile.ZipInfo(name, modified.timetuple()[:6])
            info.create_system = 3
            info.external_attr = 0o100644 << 16
            info.extra = struct.pack("<HHBI", 0x5455, 5, 1, MTIME)
            archive.writestr(info, data, compress_type=zipfile.ZIP_DEFLATED)


if __name__ == "__main__":
    main()
