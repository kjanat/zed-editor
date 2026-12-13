import re
import unittest

from downloads import download_index, with_downloads


class DownloadTests(unittest.TestCase):
    def test_partial_release_only_links_uploaded_files(self):
        names = {
            "zed-remote-server-freebsd-x86_64.gz",
            "Zed-aarch64.exe",
            "zed-kjanat-3.0.0-1-aarch64.pkg.tar.zst",
            "notes.json",
        }
        index = download_index("v3.0.0", names)
        self.assertCountEqual(re.findall(r"/download/v3.0.0/([^)]+)", index), names)
        self.assertLess(index.index("Windows"), index.index("Arch / Manjaro"))
        self.assertLess(index.index("Arch / Manjaro"), index.index("Remote servers"))
        self.assertLess(index.index("FreeBSD"), index.index("notes.json"))
        self.assertIn("| Windows | — | [Installer]", index)
        self.assertNotIn("macOS", index)

    def test_refresh_replaces_only_the_generated_block(self):
        content = "## Highlights\n\nA new release."
        first = download_index("v3.0.0", {"notes.json", "Zed-x86_64.exe"})
        second = download_index("v3.0.0", {"notes.json", "Zed-x86_64.dmg"})
        body = with_downloads(content, first)
        self.assertEqual(with_downloads(body, first), body)
        self.assertEqual(with_downloads(body, second), second + "\n\n" + content)

    def test_auxiliary_files_follow_desktop_and_server_links(self):
        names = {
            "Zed-x86_64.dmg",
            "zed-remote-server-linux-aarch64.gz",
            "zed.symbols-windows-aarch64.dbg.zip",
            "zed.tools-bwrap-linux-x86_64.gz",
            "notes.json",
        }
        index = download_index("v3.0.0", names)
        self.assertEqual(
            re.findall(r"/download/v3.0.0/([^)]+)", index),
            [
                "Zed-x86_64.dmg",
                "zed-remote-server-linux-aarch64.gz",
                "zed.symbols-windows-aarch64.dbg.zip",
                "zed.tools-bwrap-linux-x86_64.gz",
                "notes.json",
            ],
        )
