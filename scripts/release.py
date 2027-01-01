"""Check release metadata, prepare a stable SemVer bump or print GitHub release notes."""
import argparse
import re
import tomllib
from datetime import date
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
VERSION = r"(?:0|[1-9]\d*)(?:\.(?:0|[1-9]\d*)){2}"
COMPARE = "https://github.com/bjstan1979/gap-harness/compare/"


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def validate(manifest, lock, log, tag=None):
    package = tomllib.loads(manifest)["package"]
    current = package["version"]
    require(re.fullmatch(VERSION, current), "Expected a stable X.Y.Z version")
    locked = [p["version"] for p in tomllib.loads(lock)["package"]
              if p["name"] == package["name"] and "source" not in p]
    require(locked == [current], f"Cargo.lock must contain {package['name']} {current}")

    sections = re.split(r"^## ", log.split("\n[Unreleased]:", 1)[0], flags=re.M)[1:]
    require(len(sections) >= 2 and sections[0].startswith("[Unreleased]\n"),
            "Start CHANGELOG.md with ## [Unreleased] followed by a release")
    pending = sections[0].partition("\n")[2].strip()
    previous = None
    for section in sections[1:]:
        title, _, body = section.partition("\n")
        match = re.fullmatch(rf"\[({VERSION})\] - (\d{{4}}-\d{{2}}-\d{{2}})", title)
        require(match, f"Invalid changelog heading: {title}")
        version, day = match.groups()
        date.fromisoformat(day)
        number = tuple(map(int, version.split(".")))
        require(previous is None or previous > number, "Versions must be strictly descending")
        require(re.search(r"^- \S", body, re.M), f"Missing changes for {version}")
        if previous is None:
            require(version == current, f"Latest changelog entry must be {current}")
        previous = number
    if tag is not None:
        require(tag == f"v{current}", f"Expected tag v{current}, got {tag}")
        require(not pending, "Move Unreleased changes into a version before tagging")
    return current, pending, sections[1].partition("\n")[2].strip()


def bump(manifest, lock, log, level):
    old, pending, _ = validate(manifest, lock, log)
    require(re.search(r"^- \S", pending, re.M), "Add changes under ## [Unreleased] first")
    parts = list(map(int, old.split(".")))
    index = ("major", "minor", "patch").index(level)
    parts[index] += 1
    parts[index + 1:] = [0] * (2 - index)
    new = ".".join(map(str, parts))
    key = f'name = "gap-harness"\nversion = "{old}"'
    replacement = f'name = "gap-harness"\nversion = "{new}"'
    manifest = manifest.replace(key, replacement, 1)
    lock = lock.replace(key, replacement, 1)
    log = log.replace("## [Unreleased]\n", f"## [Unreleased]\n\n## [{new}] - {date.today()}\n", 1)
    link = f"[Unreleased]: {COMPARE}v{old}...HEAD"
    require(link in log, f"Missing comparison link: {link}")
    log = log.replace(link, f"[Unreleased]: {COMPARE}v{new}...HEAD\n[{new}]: {COMPARE}v{old}...v{new}")
    validate(manifest, lock, log, f"v{new}")
    return manifest, lock, log


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["check", "bump", "notes"])
    parser.add_argument("value", nargs="?", help="patch/minor/major for bump; vX.Y.Z for notes or check")
    args = parser.parse_args()
    paths = [ROOT / name for name in ("Cargo.toml", "Cargo.lock", "CHANGELOG.md")]
    files = [path.read_text(encoding="utf-8") for path in paths]
    if args.action == "bump":
        require(args.value in ("major", "minor", "patch"), "Choose patch, minor or major")
        files = bump(*files, args.value)
        for path, text in zip(paths, files):
            path.write_text(text, encoding="utf-8", newline="\n")
    tag = None if args.action == "bump" else args.value
    require(args.action != "notes" or tag, "Provide a tag for release notes")
    version, _, notes = validate(*files, tag)
    print(notes if args.action == "notes" else f"gap-harness v{version}")


if __name__ == "__main__":
    main()
