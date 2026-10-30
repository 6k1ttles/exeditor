#!/usr/bin/env python3
"""Create bounded-memory CSV fixtures without overwriting existing files.

--rows emits unique integer IDs. --mib repeats one deterministic block of
8192 logical rows for fast disk-scale fixtures; repeated IDs are intentional.
"""
from __future__ import annotations

import argparse
import csv
from decimal import Decimal, InvalidOperation
import io
import json
from pathlib import Path
import time

BLOCK_ROWS = 8192
HEADER = ["id", "name", "city", "status", "amount", "notes"]


def positive_mib(value: str) -> int:
    try:
        amount = Decimal(value)
        if not amount.is_finite() or amount <= 0:
            raise ValueError()
        return max(1, int(amount * 1024 * 1024))
    except (InvalidOperation, ValueError):
        raise argparse.ArgumentTypeError("--mib must be a positive number") from None


def nonnegative(value: str) -> int:
    try:
        number = int(value)
    except ValueError:
        raise argparse.ArgumentTypeError("--rows must be an integer") from None
    if number < 0:
        raise argparse.ArgumentTypeError("--rows cannot be negative")
    return number


def delimiter(value: str) -> str:
    if len(value) != 1 or ord(value) >= 128 or value in '\0"\r\n':
        raise argparse.ArgumentTypeError("delimiter must be one ASCII character other than NUL, quote, CR or LF")
    return value


def fields(index: int, separator: str) -> list[str]:
    notes = f"Запись {index}: обычное значение для просмотра и редактирования"
    if index % 97 == 0:
        notes = "needle-exeditor: цель потокового поиска"
    if index % 37 == 0:
        notes += f'\nВторая строка; кавычки "внутри" и разделитель {separator}'
    return [str(index), f"Пользователь {index % 10000}", ("Москва", "Казань", "Минск", "Самара")[index % 4], ("active", "pending", "closed")[index % 3], f"{index % 100000}.{index % 100:02}", notes]


def encode_rows(start: int, count: int, separator: str, newline: str, encoding: str) -> tuple[bytes, list[int]]:
    """Keep only one small block, with logical-record offsets for exact sizing."""
    output = bytearray()
    boundaries = []
    text = io.StringIO(newline="")
    writer = csv.writer(text, delimiter=separator, lineterminator=newline)
    for index in range(start, start + count):
        writer.writerow(fields(index, separator))
        output.extend(text.getvalue().encode(encoding))
        boundaries.append(len(output))
        text.seek(0)
        text.truncate(0)
    return bytes(output), boundaries


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", type=Path)
    size = parser.add_mutually_exclusive_group()
    size.add_argument("--rows", type=nonnegative, default=None, help="number of data records (default: 1000000)")
    size.add_argument("--mib", type=positive_mib, metavar="MIB", help="minimum physical size; repeats a deterministic block")
    parser.add_argument("--encoding", choices=["utf-8", "windows-1251"], default="utf-8")
    parser.add_argument("--delimiter", type=delimiter, default=",")
    parser.add_argument("--crlf", action="store_true")
    parser.add_argument("--bom", action="store_true", help="UTF-8 BOM at the beginning of the file")
    parser.add_argument("--no-header", action="store_true")
    args = parser.parse_args()
    if args.bom and args.encoding != "utf-8":
        parser.error("--bom requires UTF-8")
    encoding = "cp1251" if args.encoding == "windows-1251" else "utf-8"
    newline = "\r\n" if args.crlf else "\n"
    rows = 0
    written = 0
    created = False
    started = time.perf_counter()
    try:
        with args.path.open("xb", buffering=1024 * 1024) as output:
            created = True
            if args.bom:
                written += output.write(b"\xef\xbb\xbf")
            if not args.no_header:
                header = io.StringIO(newline="")
                csv.writer(header, delimiter=args.delimiter, lineterminator=newline).writerow(HEADER)
                written += output.write(header.getvalue().encode(encoding))
            if args.mib is not None:
                block, boundaries = encode_rows(0, BLOCK_ROWS, args.delimiter, newline, encoding)
                while written + len(block) < args.mib:
                    written += output.write(block)
                    rows += BLOCK_ROWS
                # Stop on a complete logical record, never cut a quoted multiline value.
                remaining = args.mib - written
                if remaining > 0:
                    for count, boundary in enumerate(boundaries, 1):
                        if boundary >= remaining:
                            written += output.write(block[:boundary])
                            rows += count
                            break
            else:
                target_rows = args.rows if args.rows is not None else 1_000_000
                while rows < target_rows:
                    count = min(BLOCK_ROWS, target_rows - rows)
                    block, _ = encode_rows(rows, count, args.delimiter, newline, encoding)
                    written += output.write(block)
                    rows += count
    except BaseException:
        if created:
            args.path.unlink(missing_ok=True)
        raise
    print(json.dumps({"path": str(args.path), "rows": rows, "bytes": written, "encoding": args.encoding, "delimiter": args.delimiter, "seconds": round(time.perf_counter() - started, 3), "repeated_block": args.mib is not None}, ensure_ascii=False))


if __name__ == "__main__":
    main()
