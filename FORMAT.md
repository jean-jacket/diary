# Diary encrypted file format, version 1

This document fully describes how diary files are stored and encrypted. It is
meant to let anyone recover a diary decades from now without this application,
its source code or any configuration. `scripts/recover.py` is a ~150-line
reference implementation.

## Directory layout

```text
<diary>/
├── entries/
│   └── YYYY/MM/YYYY-MM-DD.enc      one Markdown entry per calendar day (canonical data)
└── cache/
    ├── search.db.enc               derived: SQLite full-text index (disposable)
    ├── embeddings.bin.enc          derived: embedding vectors (disposable)
    └── models/                     downloaded embedding model, if enabled (disposable)
```

* The date in an entry's file name is the entry's date (the writer's local calendar date).
* Year directories have four digits, month directories two zero-padded digits.
* There is no manifest: the set of entries is whatever `.enc` files exist.
* Everything in `cache/` can be deleted at any time; it is rebuilt from `entries/`.
* No key material or settings are needed beyond the password: every file carries
  its own salt and KDF parameters.

## Container format

Each `.enc` file is an ASCII header followed by raw binary ciphertext:

```text
DIARY ENCRYPTED FILE v1
cipher: AES-256-GCM
kdf: scrypt
scrypt-n: 131072
scrypt-r: 8
scrypt-p: 1
salt: 3f1c0a9d2b7e4f6a8c5d1e0b9a7f3c2d
nonce: 9a8b7c6d5e4f3a2b1c0d9e8f
key-length: 32 bytes
password-encoding: UTF-8
plaintext-encoding: UTF-8
content-type: text/markdown
payload: raw ciphertext followed by 16-byte GCM tag
aad: entire header including terminating blank line
delimiter: LF LF

<binary payload>
```

### Header

* ASCII text, LF (`0x0A`) line endings, at most 4096 bytes.
* Line 1 is exactly `DIARY ENCRYPTED FILE v1`.
* Every other line is `key: value` (key, colon, one space, value). Keys are lowercase.
* The header ends at the **first** occurrence of two consecutive LF bytes (`\n\n`).
  Everything after those two bytes is the payload.
* Duplicate keys make the file invalid. Unknown keys are ignored by readers.

| Field | Meaning |
|---|---|
| `cipher` | Always `AES-256-GCM`. |
| `kdf` | Always `scrypt`. |
| `scrypt-n`, `scrypt-r`, `scrypt-p` | scrypt cost parameters (decimal). N is a power of two. |
| `salt` | 16-byte scrypt salt, lowercase hex. Normally shared by all files of one diary. |
| `nonce` | 12-byte AES-GCM nonce, lowercase hex. Fresh and random for every write. |
| `key-length` | `32 bytes`. |
| `password-encoding` | The password is encoded as UTF-8 bytes (no normalisation, no trailing newline). |
| `plaintext-encoding` | `UTF-8` for entries, `binary` for caches. |
| `content-type` | `text/markdown` (entries), `application/vnd.sqlite3` (search cache), `application/x-diary-embeddings` (vector cache). |
| `payload`, `aad`, `delimiter` | Human-readable reminders of the rules in this document. |

### Key derivation

```text
key = scrypt(password_utf8, salt, N = scrypt-n, r = scrypt-r, p = scrypt-p, dkLen = 32)
```

scrypt as specified in RFC 7914. With the default parameters (N = 131072, r = 8)
scrypt needs 128 · r · N = 128 MiB of memory. Python's `hashlib.scrypt` must be
called with `maxmem` larger than that (its default limit is 32 MiB).

### Encryption

```text
payload = AES-256-GCM-Encrypt(key, nonce, plaintext, associated_data = header_bytes)
        = ciphertext (same length as plaintext) || 16-byte authentication tag
```

`header_bytes` are the exact bytes of the header **including** the terminating
blank line, i.e. from the first byte of the file up to and including the
`\n\n`. Changing any header byte (or any payload byte) makes decryption fail.

### Decrypting by hand (Python)

```python
import hashlib
from cryptography.hazmat.primitives.ciphers.aead import AESGCM

data = open("2024-01-02.enc", "rb").read()
end = data.index(b"\n\n") + 2
header, payload = data[:end], data[end:]
f = dict(l.split(": ", 1) for l in header.decode().strip().split("\n")[1:])
n, r, p = int(f["scrypt-n"]), int(f["scrypt-r"]), int(f["scrypt-p"])
key = hashlib.scrypt(b"my password", salt=bytes.fromhex(f["salt"]), n=n, r=r, p=p,
                     dklen=32, maxmem=128 * r * n + 2**26)
print(AESGCM(key).decrypt(bytes.fromhex(f["nonce"]), payload, header).decode())
```

## Entry content

Entries are UTF-8 Markdown, stored exactly as written. The application never
adds anything to them. An entry may begin with front matter the writer added
themselves:

```markdown
---
mood: tired
---

# Entry text…
```

It is kept exactly as written. The application only uses it to leave those
lines out of word counts, previews and embeddings.

## Derived caches

Caches use the same container. Their plaintext is:

* `search.db.enc` — a serialised SQLite 3 database (open it with any SQLite tool
  after decryption). Table `entries` holds per-entry metadata keyed by
  day number (days since 0001-01-01, where that day is 1); virtual table `fts`
  (FTS5) holds indexed plain text.
* `embeddings.bin.enc` — `DIARY-EMBEDDINGS\n`, a little-endian u64 length, a JSON
  document (model id, dimension, chunking strategy, and for each entry its date,
  fingerprint and chunk byte ranges), followed by all vectors as little-endian f32.

Neither is needed to recover a diary.

## What is not hidden

File names reveal entry dates, and file sizes approximate entry lengths. This
is an accepted trade-off for simple, robust, per-day files.
