#!/usr/bin/env python3
"""Generate deterministic spreadsheet CSVs and verify exported cell values."""

import argparse
import csv
import sys
from itertools import zip_longest
from pathlib import Path


EDGE_ROWS = (
    ("中文", "😀", "000123", "a,b", 'a"b', "", "a\tb", "line 1\nline 2", "=1+2", "", ""),
    ("尾行", "🧪", "000000", ",", '"', "", "\t", "\n", "literal", "", ""),
)
SIZES = {
    "edge": (len(EDGE_ROWS[0]), len(EDGE_ROWS)),
    "40x3000": (40, 3000),
    "60x10000": (60, 10000),
    "60x50000": (60, 50000),
}
DISPLAY_LIMIT = 12


def expected_rows(name):
    if name == "edge":
        yield from EDGE_ROWS
        return
    columns, rows = SIZES[name]
    for row in range(1, rows + 1):
        yield (
            str(row),
            f"记录{row}",
            f"🧪{row}",
            *(f"R{row}C{col}" for col in range(4, columns + 1)),
        )


def generate(directory):
    directory.mkdir(parents=True, exist_ok=True)
    paths = {name: directory / f"{name}.csv" for name in SIZES}
    for path in paths.values():
        if path.exists():
            raise FileExistsError(f"fixture already exists: {path}")
    for name, path in paths.items():
        with path.open("x", encoding="utf-8-sig", newline="") as output:
            csv.writer(output).writerows(expected_rows(name))
        columns, rows = SIZES[name]
        print(f"{path}  rows={rows} columns={columns} bytes={path.stat().st_size}")


def verify(name, path, delimiter, encoding):
    missing = object()
    differences = 0
    with path.open(encoding=encoding, newline="") as exported:
        actual_rows = csv.reader(exported, delimiter=delimiter, strict=True)
        actual_count = 0
        for row, (expected, actual) in enumerate(
            zip_longest(expected_rows(name), actual_rows), start=1
        ):
            if actual is not None:
                actual_count += 1
            if expected is None or actual is None:
                differences += 1
                if differences <= DISPLAY_LIMIT:
                    status = "unexpected" if expected is None else "missing"
                    print(f"row {row}: {status}", file=sys.stderr)
                continue
            for column, (wanted, found) in enumerate(
                zip_longest(expected, actual, fillvalue=missing), start=1
            ):
                if wanted != found:
                    differences += 1
                    if differences <= DISPLAY_LIMIT:
                        before = "<missing>" if wanted is missing else repr(wanted)
                        after = "<missing>" if found is missing else repr(found)
                        print(
                            f"row {row}, column {column}: expected {before}, got {after}",
                            file=sys.stderr,
                        )
    columns, rows = SIZES[name]
    print(
        f"{name}: expected_rows={rows} columns={columns} "
        f"exported_rows={actual_count} differences={differences}"
    )
    return int(differences != 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    generate_parser = commands.add_parser(
        "generate", help="write CSV fixtures into a scratch directory"
    )
    generate_parser.add_argument("directory", type=Path)
    verify_parser = commands.add_parser("verify", help="compare an exported sheet with a fixture")
    verify_parser.add_argument("sample", choices=SIZES)
    verify_parser.add_argument("export", type=Path)
    verify_parser.add_argument("--format", choices=("csv", "tsv"), default="csv")
    verify_parser.add_argument("--encoding", default="utf-8-sig")
    args = parser.parse_args()
    try:
        if args.command == "generate":
            generate(args.directory)
            return 0
        delimiter = "," if args.format == "csv" else "\t"
        return verify(args.sample, args.export, delimiter, args.encoding)
    except (OSError, UnicodeError, LookupError, csv.Error) as error:
        print(f"{parser.prog}: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
