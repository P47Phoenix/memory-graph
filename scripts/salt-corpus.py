#!/usr/bin/env python3
r"""Issue #108's 20 B extension (docs/spikes/scale-curve.md): write salted
copy K of real corpus units, so a copy indexes like new code instead of
repeating the dictionary of the original.

Pure Python, standard library only.

  python scripts/salt-corpus.py --src D:/tmp/108-20b-src --units units.txt \
      --copy 3 [--jobs 16]

For every unit (a directory relative to --src, one per line; a line
`org<TAB>dir` is accepted and the org ignored) it writes <src>/sKK/<dir>/...
where every identifier that is not a keyword shape gets the suffix `_sK`.
The rule is lexical and language-agnostic. A word `[A-Za-z][A-Za-z0-9_]*`
not preceded by a letter, digit, `_`, `$` or a backslash (so an escape such
as `\x1B` stays one character) is salted when it mixes upper and lower case,
or has a lower-case letter and a digit or `_` (camelCase, PascalCase,
snake_case, `u8`). Left alone:

- all-lower-case words (most keywords: `fn`, `def`, `class`, `return`);
- all-upper-case words (SQL and COBOL keywords, C macros);
- words that start with `_` (`__init__`, `_Bool`);
- C type names ending in `_t` (some dialects treat `size_t` as a keyword);
- hex-digit-only words (`e0000` in `'\u{e0000}'`);
- a few mixed-case keywords and literals (STOP: `True`, `Self`, ...).

Salting can reach inside strings and comments. It keeps every token a token
(an identifier stays one identifier), so token counts and symbol structure
match the original (check with `describe`), while identifiers, and so the
dictionary, differ per copy.

Copied unchanged: files that are not UTF-8 or hold a NUL byte, `.gitignore`
files (their patterns name paths, which are not renamed), and files of
case-insensitive languages (NO_SALT_EXT: SQL, COBOL, RPG, assembly, ...),
where a mixed-case word may be a keyword. The `.gitignore` files of a unit's
ancestors inside the source (e.g. `llvm-project/.gitignore` for
`llvm-project/llvm/lib`) are copied too, because the indexer's walker reads
parent ignore files. Idempotent: a unit with a marker in `sKK/.salt-ok/`
(outside every unit, so it is never indexed) is skipped.
"""
import argparse
import os
import re
import shutil
import sys
from concurrent.futures import ProcessPoolExecutor

WORD = re.compile(rb"(?<![A-Za-z0-9_$\\])[A-Za-z][A-Za-z0-9_]*")
SKIP_DIRS = {".git"}
VERBATIM = {".gitignore"}
# Mixed-case keywords and literals (Python, Rust, R, Swift, Kotlin, Scala,
# Haskell, Objective-C): left alone like the all-lower and all-upper ones.
STOP = {b"True", b"False", b"None", b"NotImplemented", b"Ellipsis", b"Self",
        b"Inf", b"NaN", b"NA", b"NA_integer_", b"NA_real_", b"NA_character_",
        b"NA_complex_", b"Type", b"Nothing", b"Unit", b"Any", b"YES", b"NO", b"Nil"}
# Case-insensitive languages (SQL, COBOL, RPG and CL, JCL, assembly, Visual
# Basic): a mixed-case word may be a keyword, so their files are copied as
# they are.
NO_SALT_EXT = {".sql", ".pgsql", ".psql", ".cbl", ".cob", ".cpy", ".cobol", ".bms", ".jcl",
               ".rpg", ".rpgle", ".sqlrpgle", ".rpgleinc", ".clle", ".clp", ".cle", ".cmd",
               ".bnd", ".binder", ".dspf", ".prtf", ".pf", ".lf", ".s", ".asm", ".inc", ".mac",
               ".vb", ".vbs", ".bas", ".frm", ".cls", ".bat"}
MARKER = ".salt-ok"
HEX = re.compile(rb"[0-9A-Fa-f]+")


def salted(word, suffix):
    has_lower = any(97 <= c <= 122 for c in word)
    has_upper = any(65 <= c <= 90 for c in word)
    other = any(c == 95 or 48 <= c <= 57 for c in word)
    if has_lower and (has_upper or other) and word not in STOP and not word.endswith(b"_t") \
            and not HEX.fullmatch(word):
        return word + suffix
    return word


def salt_bytes(data, suffix):
    try:
        data.decode("utf-8")
    except UnicodeDecodeError:
        return data
    if b"\0" in data:
        return data
    return WORD.sub(lambda m: salted(m.group(0), suffix), data)


def long_path(p):
    if os.name == "nt":
        p = os.path.abspath(p)
        if not p.startswith("\\\\?\\"):
            return "\\\\?\\" + p
    return p


def salt_file(job):
    src, dst, suffix = job
    with open(long_path(src), "rb") as f:
        data = f.read()
    name = os.path.basename(src)
    if name not in VERBATIM and os.path.splitext(name)[1].lower() not in NO_SALT_EXT:
        data = salt_bytes(data, suffix)
    with open(long_path(dst), "wb") as f:
        f.write(data)
    return len(data)


def unit_jobs(src_root, unit, dst_root, suffix):
    base = os.path.join(src_root, unit)
    jobs = []
    for root, dirs, files in os.walk(long_path(base)):
        dirs[:] = [d for d in dirs if d not in SKIP_DIRS]
        rel = os.path.relpath(root, long_path(base))
        out = os.path.join(dst_root, unit, rel) if rel != "." else os.path.join(dst_root, unit)
        os.makedirs(long_path(out), exist_ok=True)
        for name in files:
            s = os.path.join(root, name)
            if os.path.islink(s):
                continue
            jobs.append((s, os.path.join(out, name), suffix))
    return jobs


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--src", required=True)
    ap.add_argument("--units", required=True)
    ap.add_argument("--copy", type=int, required=True)
    ap.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    a = ap.parse_args()
    if a.copy < 1:
        sys.exit("--copy must be at least 1")
    suffix = f"_s{a.copy}".encode()
    dst_root = os.path.join(a.src, f"s{a.copy:02}")
    units = []
    for line in open(a.units, encoding="utf-8"):
        line = line.strip()
        if line:
            units.append(line.split("\t")[-1])
    total = 0
    with ProcessPoolExecutor(a.jobs) as pool:
        for unit in units:
            if unit.startswith("s") and unit[1:3].isdigit() and unit[3:4] in ("/", ""):
                sys.exit(f"{unit}: already a salted copy")
            os.makedirs(os.path.join(dst_root, MARKER), exist_ok=True)
            marker = os.path.join(dst_root, MARKER, unit.replace("/", ".").replace("\\", "."))
            if os.path.exists(long_path(marker)):
                continue
            out = os.path.join(dst_root, unit)
            if os.path.exists(long_path(out)):
                shutil.rmtree(long_path(out))
            # Parent ignore files, verbatim.
            parts = unit.replace("\\", "/").split("/")
            for i in range(1, len(parts)):
                gi = os.path.join(a.src, *parts[:i], ".gitignore")
                if os.path.isfile(gi):
                    d = os.path.join(dst_root, *parts[:i])
                    os.makedirs(long_path(d), exist_ok=True)
                    shutil.copyfile(long_path(gi), long_path(os.path.join(d, ".gitignore")))
            jobs = unit_jobs(a.src, unit, dst_root, suffix)
            n = sum(pool.map(salt_file, jobs, chunksize=64))
            total += n
            with open(long_path(marker), "w") as f:
                f.write(f"{n}\n")
            print(f"s{a.copy:02}/{unit}: {len(jobs)} files, {n} bytes", flush=True)
    print(f"copy {a.copy}: {total} bytes written")


if __name__ == "__main__":
    main()
