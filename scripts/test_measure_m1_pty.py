"""Regression checks for the POSIX PTY marker parser."""

import unittest
from pathlib import Path
from runpy import run_path


Marker = run_path(str(Path(__file__).with_name("measure-m1-pty.py")))["Marker"]


class MarkerTests(unittest.TestCase):
    def test_marker_can_span_reads_and_styles(self):
        marker = Marker(b"Arrows Select")
        for part in (b"\x1b[24;1HArr", b"ows\x1b[", b"1m Sel"):
            self.assertFalse(marker.feed(part))
        self.assertTrue(marker.feed(b"ect"))

    def test_unrelated_screen_writes_do_not_form_a_marker(self):
        for separator in (b"\r", b"\n", b"\x1b[2;1H", b"\x1b[8C", b"\x1b[K"):
            with self.subTest(separator=separator):
                marker = Marker(b"Arrows Select")
                self.assertFalse(marker.feed(b"Arrows" + separator[:1]))
                self.assertFalse(marker.feed(separator[1:] + b" Select"))
                self.assertTrue(marker.feed(b"\x1b[24;1HArrows Select"))

    def test_title_text_and_missing_spaces_do_not_form_a_marker(self):
        marker = Marker(b"Arrows Select")
        self.assertFalse(marker.feed(b"\x1b]0;Arrows Select"))
        self.assertFalse(marker.feed(b"\x07ArrowsSelect"))
        self.assertTrue(marker.feed(b"\rArrows Select"))


if __name__ == "__main__":
    unittest.main()
