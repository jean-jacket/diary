#!/usr/bin/env python3
"""Standalone recovery tool for "DIARY ENCRYPTED FILE v1" files.

Needs only Python 3.8+ (hashlib.scrypt) and the `cryptography` package:

    pip install cryptography

Usage:

    # Decrypt one file to stdout (or to a file with -o)
    python3 recover.py entries/2024/01/2024-01-02.enc
    python3 recover.py entries/2024/01/2024-01-02.enc -o 2024-01-02.md

    # Recover a whole diary directory (or a backup), keeping YYYY/MM structure
    python3 recover.py ~/diary recovered/

The password is read from the terminal. For automation it may instead be
supplied via the DIARY_PASSWORD environment variable or --password-file.

Format summary (everything needed is in each file's header):

    key   = scrypt(password as UTF-8, salt, N=scrypt-n, r=scrypt-r, p=scrypt-p, dklen=32)
    plain = AES-256-GCM-decrypt(key, nonce, ciphertext || 16-byte tag,
                                associated_data = header bytes up to and including the blank line)

Existing output files are never overwritten.
"""

from __future__ import annotations

import argparse
import getpass
import hashlib
import os
import sys

try:
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM
except ImportError:  # pragma: no cover
    sys.exit("This script needs the 'cryptography' package: pip install cryptography")

MAGIC = b"DIARY ENCRYPTED FILE v1"
MAX_HEADER = 4096


class RecoveryError(Exception):
    pass


def parse(data: bytes):
    """Split a file into (header bytes, fields, ciphertext+tag)."""
    if not data.startswith(MAGIC + b"\n"):
        raise RecoveryError("not a DIARY ENCRYPTED FILE v1")
    end = data.find(b"\n\n", 0, MAX_HEADER)
    if end < 0:
        raise RecoveryError("header terminator (blank line) not found")
    header = data[: end + 2]
    fields = {}
    for line in header[:end].decode("ascii").split("\n")[1:]:
        key, sep, value = line.partition(": ")
        if not sep:
            raise RecoveryError(f"malformed header line: {line!r}")
        if key in fields:
            raise RecoveryError(f"duplicate header field: {key}")
        fields[key] = value.strip()
    if fields.get("cipher") != "AES-256-GCM" or fields.get("kdf") != "scrypt":
        raise RecoveryError("unsupported cipher or kdf")
    return header, fields, data[end + 2 :]


_keys: dict = {}


def derive(password: str, fields) -> bytes:
    salt = bytes.fromhex(fields["salt"])
    n, r, p = int(fields["scrypt-n"]), int(fields["scrypt-r"]), int(fields["scrypt-p"])
    ident = (salt, n, r, p)
    if ident not in _keys:
        _keys[ident] = hashlib.scrypt(
            password.encode("utf-8"), salt=salt, n=n, r=r, p=p, dklen=32,
            maxmem=128 * r * n + 64 * 1024 * 1024,  # Python's default limit (32 MiB) is too small
        )
    return _keys[ident]


def decrypt_bytes(data: bytes, password: str) -> bytes:
    header, fields, payload = parse(data)
    key = derive(password, fields)
    nonce = bytes.fromhex(fields["nonce"])
    try:
        return AESGCM(key).decrypt(nonce, payload, header)
    except Exception:
        raise RecoveryError("authentication failed: wrong password or modified file") from None


def write_new(path: str, data: bytes) -> None:
    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    with open(path, "xb") as f:  # 'x' never overwrites
        f.write(data)


def recover_tree(root: str, out: str, password: str, include_cache: bool) -> int:
    entries = os.path.join(root, "entries")
    if not os.path.isdir(entries):
        entries = root  # allow pointing at the entries/ directory itself
    count = failures = 0
    for dirpath, dirnames, filenames in os.walk(entries):
        dirnames.sort()
        for name in sorted(filenames):
            if not name.endswith(".enc"):
                continue
            src = os.path.join(dirpath, name)
            rel = os.path.relpath(src, entries)
            dst = os.path.join(out, rel[: -len(".enc")] + ".md")
            try:
                with open(src, "rb") as f:
                    write_new(dst, decrypt_bytes(f.read(), password))
                count += 1
            except (RecoveryError, OSError, ValueError) as e:
                failures += 1
                print(f"error: {src}: {e}", file=sys.stderr)
    if include_cache:
        cache = os.path.join(root, "cache")
        for name in sorted(os.listdir(cache)) if os.path.isdir(cache) else []:
            if name.endswith(".enc"):
                try:
                    with open(os.path.join(cache, name), "rb") as f:
                        write_new(os.path.join(out, "cache", name[: -len(".enc")]), decrypt_bytes(f.read(), password))
                except (RecoveryError, OSError) as e:
                    print(f"error: cache/{name}: {e}", file=sys.stderr)
    print(f"recovered {count} entries into {out}" + (f" ({failures} failed)" if failures else ""), file=sys.stderr)
    return 1 if failures else 0


def read_password(args) -> str:
    if args.password_file:
        with open(args.password_file, encoding="utf-8") as f:
            return f.read().rstrip("\n")
    if "DIARY_PASSWORD" in os.environ:
        return os.environ["DIARY_PASSWORD"]
    return getpass.getpass("Diary password: ")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("source", help="an .enc file, a diary directory, or a backup directory")
    ap.add_argument("dest", nargs="?", help="output directory (when recovering a directory)")
    ap.add_argument("-o", "--output", help="output file when decrypting a single file (default: stdout)")
    ap.add_argument("--password-file", help="read the password from this file")
    ap.add_argument("--include-cache", action="store_true", help="also decrypt cache/*.enc (derived data)")
    args = ap.parse_args()
    password = read_password(args)

    if os.path.isdir(args.source):
        if not args.dest:
            ap.error("recovering a directory needs a destination directory")
        return recover_tree(args.source, args.dest, password, args.include_cache)

    with open(args.source, "rb") as f:
        try:
            plain = decrypt_bytes(f.read(), password)
        except RecoveryError as e:
            print(f"error: {e}", file=sys.stderr)
            return 1
    if args.output:
        write_new(args.output, plain)
    else:
        sys.stdout.buffer.write(plain)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
