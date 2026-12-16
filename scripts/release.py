"""Prepare one shared version bump, or validate and extract its release notes."""
import argparse
from datetime import datetime, timezone
from pathlib import Path
import re
import subprocess
import tomllib

MANIFEST = Path("Cargo.toml")
LOG = Path("CHANGELOG.md")
REPO = "https://github.com/pradelgorithm/RustDisplay"
BUMPS = ("major", "minor", "patch")


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


def version(ref=None):
    text = git("show", f"{ref}:Cargo.toml") if ref else MANIFEST.read_text()
    value = tomllib.loads(text)["workspace"]["package"].get("version")
    # v0.2.0 predates the shared workspace version.
    if ref and not value:
        old = git("show", f"{ref}:crates/dockcap-menubar/Cargo.toml")
        value = tomllib.loads(old)["package"]["version"]
    if not re.fullmatch(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", value or ""):
        raise SystemExit("Expected a stable major.minor.patch workspace version")
    return value


def bump(old, kind):
    parts = list(map(int, old.split(".")))
    i = BUMPS.index(kind)
    parts[i] += 1
    parts[i+1:] = [0] * (2-i)
    return ".".join(map(str, parts))


def notes(current):
    entries = LOG.read_text().split("\n## ")
    if len(entries) < 2 or not entries[1].startswith(f"[{current}]({REPO}/releases/tag/v{current}) "):
        raise SystemExit("First changelog heading must link to the workspace version")
    body = entries[1].partition("\n")[2].strip()
    if not body:
        raise SystemExit("Missing changelog details")
    return body


def prepare(kind):
    if git("status", "--porcelain"):
        raise SystemExit("Start from a clean checkout")
    old = version()
    notes(old)
    new = bump(old, kind)
    changes = git("log", "--first-parent", "--format=%s (%h)", f"v{old}..HEAD")
    if not changes:
        raise SystemExit("No changes since the previous release")
    heading, rest = LOG.read_text().split("\n## ", 1)
    today = datetime.now(timezone.utc).date()
    bullets = "\n".join("- " + line for line in changes.splitlines())
    entry = (f"## [{new}]({REPO}/releases/tag/v{new}) · {today}\n\n{bullets}\n\n"
             "Apple silicon, macOS 13+. The app is ad hoc signed, the PKG is unsigned "
             "and neither package is notarized. See SHA256SUMS and the build attestation.\n")
    LOG.write_text(f"{heading}\n{entry}\n## {rest}")
    MANIFEST.write_text(MANIFEST.read_text().replace(f'version = "{old}"', f'version = "{new}"', 1))
    if version() != new:
        raise SystemExit("Could not update workspace version")
    subprocess.run(["cargo", "metadata", "--format-version=1"], stdout=subprocess.DEVNULL, check=True)
    notes(new)
    print(new)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--prepare", choices=BUMPS)
    mode.add_argument("--check", metavar="BASE_SHA")
    options = parser.parse_args()
    if options.prepare:
        prepare(options.prepare)
        return
    base, current = version(options.check), version()
    body = notes(current)
    if current != base:
        if current not in [bump(base, kind) for kind in BUMPS]:
            raise SystemExit(f"Invalid version transition from {base} to {current}")
        if git("tag", "--list", f"v{current}"):
            raise SystemExit("Release tag already exists")
        print(f"release={current}")
    print(f"version={current}")
    Path("release-notes.md").write_text(body + "\n")


if __name__ == "__main__":
    main()
