"""Build the download index from uploaded files, including partial releases."""

import hashlib
import json
import subprocess
import sys
import tempfile
from pathlib import Path
from urllib.parse import quote

START = "<!-- zed-downloads -->"
END = "<!-- /zed-downloads -->"
ARCHES = ("x86_64", "aarch64")


def download_index(tag: str, names: set[str]) -> str:
    # Draft browser_download_url values use a temporary untagged-* path.
    base = (
        f"https://github.com/kjanat/zed-editor/releases/download/{quote(tag, safe='')}"
    )
    version = tag.removeprefix("v")

    def link(name: str, label: str) -> str:
        # Older releases used unprefixed debug and bubblewrap filenames.
        if name not in names:
            name = name.replace("zed.symbols-", "zed-").removeprefix("zed.tools-")
        return f"[{label}]({base}/{quote(name)})" if name in names else "—"

    def table(rows: list[tuple[str, str, str]]) -> str:
        lines = []
        for title, template, label in rows:
            cells = [link(template.format(arch=arch), label) for arch in ARCHES]
            if cells != ["—", "—"]:
                lines.append(f"| {title} | {cells[0]} | {cells[1]} |")
        if not lines:
            return ""
        return "\n".join([
            "| Platform | x86-64 | ARM64 |",
            "| --- | --- | --- |",
            *lines,
        ])

    desktop = table([
        ("Windows", "Zed-{arch}.exe", "Installer"),
        ("macOS", "Zed-{arch}.dmg", "Disk image"),
        ("Linux", "zed-linux-{arch}.tar.gz", "Tarball"),
        (
            "Arch / Manjaro",
            "zed-kjanat-" + version + "-1-{arch}.pkg.tar.zst",
            "Package",
        ),
    ])
    servers = table([
        (
            os,
            f"zed-remote-server-{os.lower()}-{{arch}}.{ext}",
            "ZIP" if ext == "zip" else "Gzip",
        )
        for os, ext in [
            ("Windows", "zip"),
            ("macOS", "gz"),
            ("Linux", "gz"),
            ("FreeBSD", "gz"),
        ]
    ])
    extras = table([
        ("Windows symbols", "zed.symbols-windows-{arch}.dbg.zip", "PDB"),
        ("macOS symbols", "zed.symbols-macos-{arch}.dwarf.tar.gz", "DWARF"),
        ("Linux symbols", "zed.symbols-linux-{arch}.dbg.tar.gz", "DWARF"),
        ("Linux bubblewrap", "zed.tools-bwrap-linux-{arch}.gz", "Static binary"),
    ])
    sections = [START, "## Downloads"]
    if desktop:
        sections.append(desktop)
    if servers:
        sections.extend([
            "<details>\n<summary>Remote servers</summary>",
            servers,
            "</details>",
        ])
    metadata = []
    for arch, suffix in [("x86-64", ""), ("ARM64", "-aarch64")]:
        repo = "zed-kjanat" + suffix
        files = [link(repo + ".db", "database"), link(repo + ".files", "file list")]
        if files != ["—", "—"]:
            metadata.append(
                f"Pacman ({arch}) · "
                + " · ".join(item for item in files if item != "—")
            )
    sections.append(
        "<details>\n<summary>Repository metadata, debug symbols and other files</summary>"
    )
    sections.extend(metadata)
    if extras:
        sections.append(extras)
    sections.extend([link("notes.json", "Release notes (JSON)"), "</details>", END])
    return "\n\n".join(sections)


def with_downloads(body: str, index: str) -> str:
    if START in body or END in body:
        if (
            body.count(START) != 1
            or body.count(END) != 1
            or body.index(END) < body.index(START)
        ):
            raise ValueError("Invalid download index markers")
        before, _, rest = body.partition(START)
        body = before + rest.partition(END)[2]
    return (index + "\n\n" + body.strip()).rstrip()


def gh(*args: str, data: dict | None = None) -> str:
    return subprocess.check_output(
        ["gh", *args],
        input=json.dumps(data) if data is not None else None,
        text=True,
    )


def update_release(tag: str, notes: Path | None = None) -> None:
    url = gh("release", "view", tag, "--json", "apiUrl", "--jq", ".apiUrl").strip()
    release = json.loads(gh("api", url))
    if release["tag_name"] != tag:
        raise ValueError(f"Expected release {tag}")
    assets = {
        asset["name"]: asset
        for asset in release["assets"]
        if asset["state"] == "uploaded"
    }
    original = release["body"] or ""
    body = with_downloads(
        notes.read_text() if notes else original,
        download_index(tag, set(assets) | {"notes.json"}),
    )
    if body != original:
        # Omitting tag_name can reset a draft's tag to its temporary untagged-* slug.
        gh(
            "api",
            "--method",
            "PATCH",
            url,
            "--input",
            "-",
            data={"tag_name": tag, "body": body},
        )

    payload = json.dumps(
        {"title": release["name"] or tag, "release_notes": body},
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode()
    digest = "sha256:" + hashlib.sha256(payload).hexdigest()
    old = assets.get("notes.json")
    if old and old.get("digest") == digest:
        return

    # Verify the replacement before retiring the previous in-app notes.
    with tempfile.TemporaryDirectory() as directory:
        staged = Path(directory) / "notes.pending.json"
        staged.write_bytes(payload)
        gh("release", "upload", tag, f"{staged}#Release notes (JSON)", "--clobber")
    uploaded = json.loads(gh("api", release["assets_url"] + "?per_page=100"))
    pending = next(asset for asset in uploaded if asset["name"] == staged.name)
    if pending.get("digest") != digest:
        raise ValueError("Uploaded notes checksum mismatch")
    if old:
        gh("api", "--method", "DELETE", old["url"])
    updated = json.loads(
        gh(
            "api",
            "--method",
            "PATCH",
            pending["url"],
            "-f",
            "name=notes.json",
            "-f",
            "label=Release notes (JSON)",
        )
    )
    if updated["name"] != "notes.json" or updated.get("digest") != digest:
        raise ValueError("Could not verify the in-app release notes")


if __name__ == "__main__":
    update_release(sys.argv[1], Path(sys.argv[2]) if len(sys.argv) > 2 else None)
