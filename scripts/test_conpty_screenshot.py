# /// script
# requires-python = ">=3.10,<3.15"
# dependencies = ["pywinpty>=3.0", "pyte>=0.8.2", "pillow>=10"]
# ///
"""Windows end-to-end checks for the ConPTY screenshot driver."""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from PIL import Image
import pyte

DRIVER = Path(__file__).with_name("conpty-screenshot.py")


@unittest.skipUnless(os.name == "nt", "requires Windows ConPTY")
class ConptyScreenshots(unittest.TestCase):
    def run_driver(self, output, *args):
        return subprocess.run(
            [
                sys.executable,
                str(DRIVER),
                "--output",
                str(output),
                "--timeout",
                "8",
                "--settle",
                "0.15",
                *args,
            ],
            capture_output=True,
            text=True,
            timeout=20,
        )

    def test_next_row_glyphs_do_not_cover_previous_row(self):
        spec = importlib.util.spec_from_file_location("capture_driver", DRIVER)
        driver = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(driver)
        font = Path(os.environ.get("WINDIR", "C:/Windows")) / "Fonts/consola.ttf"
        with tempfile.TemporaryDirectory() as folder:
            images = []
            for suffix in (" ", "▓"):
                screen = pyte.Screen(10, 2)
                pyte.Stream(screen).feed("size 8 MiB\r\n" + suffix * 10)
                path = Path(folder) / ("filled.png" if suffix == "▓" else "blank.png")
                driver.screenshot(screen, path, font, 16)
                with Image.open(path) as png:
                    images.append(
                        png.crop((0, 0, png.width, png.height // 2)).tobytes()
                    )
            self.assertEqual(*images)

    def test_cli_keeps_scrollback_and_reports_failure(self):
        with tempfile.TemporaryDirectory() as folder:
            image = Path(folder) / "capture.png"
            child = Path(folder) / "child.py"
            child.write_text(
                "for i in range(25): print(f'line {i:02}')\n", encoding="utf-8"
            )
            result = self.run_driver(
                image,
                "--rows",
                "5",
                "--columns",
                "40",
                "--",
                sys.executable,
                str(child),
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            with Image.open(image) as png:
                self.assertGreater(png.height, 5 * 21)
            failed = self.run_driver(image, "--", "cmd.exe", "/c", "exit", "7")
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("status 7", failed.stderr)

    def test_ansi_color_survives_terminal_rendering(self):
        with tempfile.TemporaryDirectory() as folder:
            image = Path(folder) / "color.png"
            child = Path(folder) / "child.py"
            child.write_text('print("\\x1b[31mRED\\x1b[0m")\n', encoding="utf-8")
            result = self.run_driver(image, "--", sys.executable, str(child))
            self.assertEqual(result.returncode, 0, result.stderr)
            with Image.open(image) as png:
                self.assertIn(
                    (205, 85, 85),
                    {
                        color
                        for _, color in png.convert("RGB").getcolors(
                            png.width * png.height
                        )
                    },
                )

    def test_key_reaches_live_terminal_and_final_screen_is_checked(self):
        with tempfile.TemporaryDirectory() as folder:
            image = Path(folder) / "capture.png"
            child = Path(folder) / "child.py"
            child.write_text(
                "import msvcrt,sys,time\nprint('READY', flush=True)\nc=msvcrt.getwch()\nprint('GOT-' + c, flush=True)\ntime.sleep(3)\n",
                encoding="utf-8",
            )
            result = self.run_driver(
                image,
                "--wait-for",
                "READY",
                "--key",
                "x",
                "--expect",
                "GOT-x",
                "--",
                sys.executable,
                str(child),
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(image.exists())
            missing = self.run_driver(
                image,
                "--wait-for",
                "missing-marker",
                "--",
                "cmd.exe",
                "/c",
                "echo",
                "hello",
            )
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn("missing-marker", missing.stderr)


if __name__ == "__main__":
    unittest.main()
