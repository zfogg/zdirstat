# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Compatibility entry point for the cross-platform local loading check."""

import sys

sys.dont_write_bytecode = True
from local_loading_console import main


if __name__ == "__main__":
    main()
