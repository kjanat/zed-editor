#!/usr/bin/env python3
"""Check that each packaged editor and its runtime use the same OS identity."""

import hashlib
import re
import tomllib
import unittest
import uuid
import xml.etree.ElementTree as ET
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EXPLORER = ROOT / "crates/explorer_command_injector"
CHANNELS = ("stable", "preview", "nightly", "dev")


def publisher_id(subject):
    digest = hashlib.sha256(subject.encode("utf-16-le")).digest()
    bits = int.from_bytes(digest[:8], "big") << 1
    alphabet = "0123456789abcdefghjkmnpqrstvwxyz"
    return "".join(alphabet[(bits >> shift) & 31] for shift in range(60, -1, -5))


class ForkIdentityTests(unittest.TestCase):
    def test_channels(self):
        runtime = (ROOT / "crates/release_channel/src/lib.rs").read_text()
        resources = (
            ROOT / "crates/windows_resources/src/windows_resources.rs"
        ).read_text()
        metadata = tomllib.loads(
            (ROOT / "crates/zed/Cargo.toml")
            .read_text()
            .split("[package.metadata.cargo-shear]")[0]
        )["package"]["metadata"]
        script = (ROOT / "script/bundle-windows.ps1").read_text()
        installer = script.split("function BuildInstaller")[1]
        dll = (EXPLORER / "src/explorer_command_injector.rs").read_text()
        ids = set()
        for channel in CHANNELS:
            with self.subTest(channel=channel):
                variant = channel.title()
                suffix = "" if channel == "stable" else variant
                name = ("Zed kjanat " + suffix).strip()
                app_id = "io.github.kjanat.Zed" + suffix
                windows_id = "kjanat.Zed" + ("." + suffix if suffix else "")
                mutex = "Zed-kjanat-" + variant
                for value in (name, app_id, windows_id, mutex):
                    self.assertIn(f'ReleaseChannel::{variant} => "{value}"', runtime)
                bundle = metadata["bundle-" + channel]
                self.assertEqual((bundle["name"], bundle["identifier"]), (name, app_id))
                for path in (
                    "bundle-linux",
                    "flatpak/bundle-flatpak",
                    "snap-build",
                    "install.sh",
                    "uninstall.sh",
                ):
                    self.assertIn(
                        f'"{app_id}"', (ROOT / "script" / path).read_text(), path
                    )

                block = installer.split(f'"{channel}" {{')[1].split("\n\t\t}")[0]
                values = dict(re.findall(r'\$(\w+) = "([^"]+)"', block))
                app_guid = uuid.UUID(values["appId"].removeprefix("{"))
                self.assertNotEqual(app_guid, uuid.UUID(values["legacyAppId"]))
                if channel == "stable":
                    self.assertEqual(
                        app_guid, uuid.UUID("1CAAD2D9-7DAF-4E71-A67B-8DB74B14B7F5")
                    )
                self.assertEqual(values["appName"], name)
                self.assertEqual(values["appDisplayName"], name)
                self.assertIn(f'"{name}"', resources)
                self.assertEqual(values["appMutex"], mutex + "-Instance-Mutex")
                self.assertEqual(values["appUserId"], windows_id)
                self.assertEqual(values["regValueName"], "Zedkjanat" + suffix)

                manifest = "AppxManifest" + ("-" + suffix if suffix else "") + ".xml"
                self.assertIn(manifest, script)
                xml = ET.parse(EXPLORER / manifest)
                icon = "app-icon" if channel == "stable" else f"app-icon-{channel}"
                self.assertTrue((ROOT / f"crates/zed/resources/{icon}.png").is_file())
                self.assertEqual(
                    xml.findtext(".//{*}Logo"), r"resources\logo_50x50.png"
                )
                visual = xml.find(".//{*}VisualElements")
                for size in (44, 150):
                    self.assertEqual(
                        visual.get(f"Square{size}x{size}Logo"),
                        rf"resources\logo_{size}x{size}.png",
                    )
                identity = xml.find("{*}Identity").attrib
                self.assertEqual(identity["Name"], windows_id)
                self.assertEqual(identity["Publisher"], "CN=kjanat")
                self.assertEqual(xml.findtext(".//{*}DisplayName"), name)
                self.assertEqual(
                    values["appAppxFullName"],
                    f"{windows_id}_{identity['Version']}_neutral__{publisher_id(identity['Publisher'])}",
                )
                clsid = xml.find(".//{*}Class").get("Id")
                self.assertEqual(
                    {verb.get("Clsid") for verb in xml.findall(".//{*}Verb")}, {clsid}
                )
                selector = f'feature = "{channel}"' if suffix != "Dev" else "_"
                self.assertIn(
                    selector
                    + " => { GUID::from_u128(0x"
                    + clsid.replace("-", "_")
                    + ")",
                    dll,
                )
                self.assertIn(
                    selector
                    + ' => { r#"Software\\Classes\\'
                    + values["regValueName"]
                    + 'ContextMenu"',
                    dll,
                )
                ids.update((app_guid, uuid.UUID(clsid)))
        self.assertEqual(len(ids), 2 * len(CHANNELS))


if __name__ == "__main__":
    unittest.main()
