#!/usr/bin/env python3
"""Validate release versions and atomically update a formula's version/checksums."""

import argparse
import os
from pathlib import Path
import re
import tempfile

VERSION_COMPONENT = r"(?:0|[1-9][0-9]*)"
VERSION = re.compile(rf"{VERSION_COMPONENT}\.{VERSION_COMPONENT}\.{VERSION_COMPONENT}")
VERSION_LINE = re.compile(r'^\s*version "([^"]+)"[ \t]*$', re.MULTILINE)
SHA256_HEX = r"[0-9a-f]{64}"
# A bare match identifies a sha256 declaration with invalid syntax.
SHA_LINE = re.compile(rf'^(\s*sha256\b)(?: "({SHA256_HEX})("[ \t]*)$)?', re.MULTILINE)


def version_tuple(value):
    if not VERSION.fullmatch(value):
        raise ValueError("expected a stable release version MAJOR.MINOR.PATCH")
    return tuple(int(part) for part in value.split("."))


def _newer_version_span(source, version):
    matches = VERSION_LINE.finditer(source)
    match = next(matches, None)
    if match is None or next(matches, None) is not None:
        raise ValueError("expected exactly one explicit formula version")
    current = match[1]
    try:
        current_tuple = version_tuple(current)
    except ValueError:
        raise ValueError(f"formula version {current!r} is not MAJOR.MINOR.PATCH") from None
    return match.span(1) if version_tuple(version) > current_tuple else None


def is_newer(source, version):
    return _newer_version_span(source, version) is not None


def update(path, shas, version=None):
    if not shas or any(not re.fullmatch(SHA256_HEX, sha) for sha in shas):
        raise ValueError("checksums must be 64 lowercase hexadecimal digits")
    unique_shas = set(shas)
    if len(unique_shas) != len(shas):
        raise ValueError("duplicate checksums: each platform archive has its own sha256")
    source = path.read_text()
    current = [match[2] for match in SHA_LINE.finditer(source)]
    if None in current:
        raise ValueError("formula has a malformed sha256 line (expected 64 lowercase hex digits)")
    if len(current) != len(shas):
        raise ValueError("checksum count does not match formula")
    if version is not None:
        span = _newer_version_span(source, version)
        if span is None:
            raise ValueError("release version must be newer than the formula")
        if not unique_shas.isdisjoint(current):
            raise ValueError("a new release cannot reuse the previous release's checksums")
        start, end = span
        source = "".join((source[:start], version, source[end:]))
    elif all(old == new for old, new in zip(current, shas)):
        return
    values = iter(shas)
    source = SHA_LINE.sub(lambda m: f'{m[1]} "{next(values)}{m[3]}', source)
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, prefix=f".{path.name}.",
                                         suffix=".tmp", delete=False) as out:
            temporary = Path(out.name)
            out.write(source)
            out.flush()
            os.fsync(out.fileno())
        temporary.chmod(path.stat().st_mode & 0o777)
        os.replace(temporary, path)
        temporary = None
        # Best effort: the formula is already updated, so a failed directory sync must not
        # report the update as failed.
        try:
            directory = os.open(path.parent, os.O_RDONLY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
        except OSError:
            pass
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("formula", type=Path)
    parser.add_argument(
        "shas", nargs="*",
        help="new sha256 values, one per sha256 line, in the order those lines appear in the "
             "formula (checksums are matched to archives by position only)")
    parser.add_argument("--version")
    parser.add_argument("--check-version")
    args = parser.parse_intermixed_args()  # checksums may follow --version on any Python 3
    try:
        if args.check_version is not None:
            if args.version is not None or args.shas:
                parser.error("--check-version cannot update the formula")
            print("newer" if is_newer(args.formula.read_text(), args.check_version) else "current")
        else:
            update(args.formula, args.shas, args.version)
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
