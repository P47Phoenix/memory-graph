#!/usr/bin/env python3
"""Tests for check-no-c-deps.py using a fixture workspace, plus the workspace's own
deny-list check (`cargo tree -i ring` / `aws-lc-sys` must print nothing): python3 scripts/test_gate.py"""
import os, subprocess, sys, tempfile, textwrap

GATE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check-no-c-deps.py")
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(textwrap.dedent(text))

def run(cwd, env=None, args=()):
    e = dict(os.environ, **(env or {}))
    return subprocess.run([sys.executable, GATE, *args], cwd=cwd, env=e, capture_output=True, text=True)

with tempfile.TemporaryDirectory() as d:
    write(f"{d}/native-sys/Cargo.toml", '[package]\nname="native-sys"\nversion="0.1.0"\nedition="2021"\nlinks="native"\nbuild="build.rs"\n')
    write(f"{d}/native-sys/build.rs", "fn main(){}\n")
    write(f"{d}/native-sys/src/lib.rs", "")
    write(f"{d}/pure-sys/Cargo.toml", '[package]\nname="pure-sys"\nversion="0.1.0"\nedition="2021"\n')
    write(f"{d}/pure-sys/src/lib.rs", "")
    # Clean: only a pure-Rust -sys crate.
    write(f"{d}/clean/Cargo.toml", '[package]\nname="clean"\nversion="0.1.0"\nedition="2021"\n[dependencies]\npure-sys={path="../pure-sys"}\n')
    write(f"{d}/clean/src/lib.rs", "")
    r = run(f"{d}/clean")
    assert r.returncode == 0 and "checked 1 dependencies" in r.stdout, r.stdout + r.stderr
    assert "targets: x86_64-unknown-linux-gnu" in r.stdout and "aarch64-apple-darwin" in r.stdout, r.stdout
    # Same via --manifest-path from another directory.
    r = run(d, args=["--manifest-path", f"{d}/clean/Cargo.toml"])
    assert r.returncode == 0 and "checked 1 dependencies" in r.stdout, r.stdout + r.stderr
    # Dirty: native-linking crate must fail and be named.
    write(f"{d}/dirty/Cargo.toml", '[package]\nname="dirty"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nnative-sys={path="../native-sys"}\n')
    write(f"{d}/dirty/src/lib.rs", "")
    r = run(f"{d}/dirty")
    assert r.returncode == 1 and "native-sys" in r.stdout and "all targets" in r.stdout, r.stdout + r.stderr
    # Exception passes for that crate only, and is printed.
    write(f"{d}/exc.txt", "native-sys\n")
    r = run(f"{d}/dirty", {"C_DEPS_EXCEPTIONS": f"{d}/exc.txt"})
    assert r.returncode == 0 and "EXCEPTION: native-sys" in r.stdout, r.stdout + r.stderr
    write(f"{d}/exc.txt", "other-crate\n")
    assert run(f"{d}/dirty", {"C_DEPS_EXCEPTIONS": f"{d}/exc.txt"}).returncode == 1
    # Target-aware: a native crate only on a platform we never build for is ignored...
    write(f"{d}/haiku-only/Cargo.toml", '[package]\nname="haiku-only"\nversion="0.1.0"\nedition="2021"\n[target.\'cfg(target_os = "haiku")\'.dependencies]\nnative-sys={path="../native-sys"}\n')
    write(f"{d}/haiku-only/src/lib.rs", "")
    r = run(f"{d}/haiku-only")
    assert r.returncode == 0 and "checked 0 dependencies" in r.stdout, r.stdout + r.stderr
    # ...while one on a single shipped target still fails and names that target.
    write(f"{d}/windows-only/Cargo.toml", '[package]\nname="windows-only"\nversion="0.1.0"\nedition="2021"\n[target.\'cfg(windows)\'.dependencies]\nnative-sys={path="../native-sys"}\n')
    write(f"{d}/windows-only/src/lib.rs", "")
    r = run(f"{d}/windows-only")
    assert r.returncode == 1 and "native-sys" in r.stdout and "targets aarch64-pc-windows-msvc, x86_64-pc-windows-msvc" in r.stdout, r.stdout + r.stderr
    # Deny-list: a crate named like a native TLS/zlib binding fails by name even
    # when it has no `links` key and no build script at all.
    write(f"{d}/libz-sys/Cargo.toml", '[package]\nname="libz-sys"\nversion="0.1.0"\nedition="2021"\n')
    write(f"{d}/libz-sys/src/lib.rs", "")
    write(f"{d}/denied/Cargo.toml", '[package]\nname="denied"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nlibz-sys={path="../libz-sys"}\n')
    write(f"{d}/denied/src/lib.rs", "")
    r = run(f"{d}/denied", {"C_DEPS_EXCEPTIONS": f"{d}/none.txt"})
    assert r.returncode == 1 and "libz-sys" in r.stdout and "deny-listed" in r.stdout, r.stdout + r.stderr
    # Issue #104: a deny-listed crate kept in `cargo metadata`'s resolve only by a weak
    # feature (`alloc = ["ring?/alloc"]`, as in rustls-webpki) is never built: not flagged.
    write(f"{d}/ring/Cargo.toml", '[package]\nname="ring"\nversion="0.1.0"\nedition="2021"\n[features]\nalloc=[]\n')
    write(f"{d}/ring/src/lib.rs", "")
    write(f"{d}/webpki/Cargo.toml", '[package]\nname="webpki"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nring={path="../ring",optional=true}\n[features]\ndefault=["alloc"]\nalloc=["ring?/alloc"]\nring=["dep:ring"]\n')
    write(f"{d}/webpki/src/lib.rs", "")
    write(f"{d}/weak/Cargo.toml", '[package]\nname="weak"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nwebpki={path="../webpki"}\n')
    write(f"{d}/weak/src/lib.rs", "")
    r = run(f"{d}/weak", args=["--list"])
    assert r.returncode == 0 and "checked 1 dependencies" in r.stdout and "crate: ring" not in r.stdout, r.stdout + r.stderr
    # The same crate, activated through the feature, still fails by name.
    write(f"{d}/strong/Cargo.toml", '[package]\nname="strong"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nwebpki={path="../webpki",features=["ring"]}\n')
    write(f"{d}/strong/src/lib.rs", "")
    r = run(f"{d}/strong")
    assert r.returncode == 1 and "ring 0.1.0: deny-listed" in r.stdout and "all targets" in r.stdout, r.stdout + r.stderr
    # A crate whose build script uses `cc` (no `links` key) is still flagged; the
    # stand-in `cc` is never compiled since the gate only resolves, never builds.
    write(f"{d}/cc/Cargo.toml", '[package]\nname="cc"\nversion="1.0.0"\nedition="2021"\n')
    write(f"{d}/cc/src/lib.rs", "")
    write(f"{d}/cbuild/Cargo.toml", '[package]\nname="cbuild"\nversion="0.1.0"\nedition="2021"\nbuild="build.rs"\n[build-dependencies]\ncc={path="../cc"}\n')
    write(f"{d}/cbuild/build.rs", "fn main(){}\n")
    write(f"{d}/cbuild/src/lib.rs", "")
    write(f"{d}/uses-c/Cargo.toml", '[package]\nname="uses-c"\nversion="0.1.0"\nedition="2021"\n[dependencies]\ncbuild={path="../cbuild"}\n')
    write(f"{d}/uses-c/src/lib.rs", "")
    r = run(f"{d}/uses-c")
    assert r.returncode == 1 and "cbuild 0.1.0: build.rs uses cc" in r.stdout, r.stdout + r.stderr
    # Dev- and build-dependency edges are followed too (tests and build scripts compile them).
    write(f"{d}/dev-ring/Cargo.toml", '[package]\nname="dev-ring"\nversion="0.1.0"\nedition="2021"\n[dev-dependencies]\nring={path="../ring"}\n')
    write(f"{d}/dev-ring/src/lib.rs", "")
    r = run(f"{d}/dev-ring")
    assert r.returncode == 1 and "ring 0.1.0: deny-listed" in r.stdout, r.stdout + r.stderr
    write(f"{d}/build-c/Cargo.toml", '[package]\nname="build-c"\nversion="0.1.0"\nedition="2021"\nbuild="build.rs"\n[build-dependencies]\ncbuild={path="../cbuild"}\n')
    write(f"{d}/build-c/build.rs", "fn main(){}\n")
    write(f"{d}/build-c/src/lib.rs", "")
    r = run(f"{d}/build-c")
    assert r.returncode == 1 and "cbuild 0.1.0: build.rs uses cc" in r.stdout, r.stdout + r.stderr
    # An off-by-default workspace feature that pulls in a C crate is still checked (--all-features).
    write(f"{d}/opt-c/Cargo.toml", '[package]\nname="opt-c"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nnative-sys={path="../native-sys",optional=true}\n')
    write(f"{d}/opt-c/src/lib.rs", "")
    r = run(f"{d}/opt-c")
    assert r.returncode == 1 and "native-sys" in r.stdout, r.stdout + r.stderr
    # Fail closed on the cargo tree parse (C_DEPS_TREE_OUTPUT replaces cargo tree's output).
    fake = f"{d}/tree.txt"
    write(fake, "clean v0.1.0 (/x/clean)\npure-sys v0.1.0 (/x/pure-sys)\n")
    r = run(f"{d}/clean", {"C_DEPS_TREE_OUTPUT": fake})
    assert r.returncode == 0 and "checked 1 dependencies" in r.stdout, r.stdout + r.stderr
    write(fake, "clean v0.1.0 (/x/clean)\n??? garbled\n")
    r = run(f"{d}/clean", {"C_DEPS_TREE_OUTPUT": fake})
    assert r.returncode != 0 and "cannot parse cargo tree line" in r.stderr, r.stdout + r.stderr
    write(fake, "pure-sys v0.1.0\n")
    r = run(f"{d}/clean", {"C_DEPS_TREE_OUTPUT": fake})
    assert r.returncode != 0 and "lacks workspace members" in r.stderr, r.stdout + r.stderr
    write(fake, "clean v0.1.0 (/x/clean)\nphantom v9.9.9\n")
    r = run(f"{d}/clean", {"C_DEPS_TREE_OUTPUT": fake})
    assert r.returncode != 0 and "no target's cargo metadata knows: phantom 9.9.9" in r.stderr, r.stdout + r.stderr

# The workspace itself must not pull a deny-listed crate on any platform
# (`cargo tree -i` inverts the tree). Absent means: cargo refuses the spec with
# "did not match any packages", or succeeds printing nothing. Anything else,
# including cargo failing for another reason (no network, a broken lockfile),
# fails the gate rather than passing it by accident.
def crate_absent(r):
    if r.returncode == 0:
        return r.stdout.strip() == ""
    return "did not match any packages" in r.stderr


class _R:
    def __init__(self, returncode, stdout, stderr):
        self.returncode, self.stdout, self.stderr = returncode, stdout, stderr


assert crate_absent(_R(0, "", ""))
assert crate_absent(_R(101, "", "error: package ID specification `ring` did not match any packages"))
assert not crate_absent(_R(0, "ring v0.17.0\n", ""))
assert not crate_absent(_R(101, "", "error: failed to load manifest"))

for crate in ["ring", "aws-lc-sys"]:
    r = subprocess.run(["cargo", "tree", "-i", crate, "--target", "all"], cwd=ROOT, capture_output=True, text=True)
    assert crate_absent(r), (
        f"`cargo tree -i {crate}` must report the crate absent "
        f"(exit {r.returncode}):\n{r.stdout}{r.stderr}"
    )
# Documentation links: every relative link and #anchor in README.md and docs/ resolves.
DOC_LINKS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check-doc-links.py")
for args in (["--self-test"], []):
    r = subprocess.run([sys.executable, DOC_LINKS, *args], cwd=ROOT, capture_output=True, text=True)
    assert r.returncode == 0, f"check-doc-links.py {' '.join(args)} failed:\n{r.stdout}{r.stderr}"
# Test binds: no test listens on a non-loopback address outside
# graph_server::testing::wildcard_listen (Windows firewall prompts; docs/testing.md).
TEST_BINDS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check-test-binds.py")
for args in (["--self-test"], []):
    r = subprocess.run([sys.executable, TEST_BINDS, *args], cwd=ROOT, capture_output=True, text=True)
    assert r.returncode == 0, f"check-test-binds.py {' '.join(args)} failed:\n{r.stdout}{r.stderr}"
# Unwinding (#82, #443): the store catches an extractor panic as one failed
# file, which keeps a server's Raft apply alive. `panic = "abort"` in any
# profile or build config, or `-C panic=abort` in any RUSTFLAGS we ship
# with, would turn that file into a dead process (a dead cluster).
import re

def panic_abort_lines(text):
    """The lines of `text` that set panic to abort, comments left out."""
    out = []
    for line in text.splitlines():
        code = line.split("#", 1)[0]
        if re.search(r'\bpanic\s*=\s*"abort"', code) or re.search(r"panic\s*=\s*abort", code):
            out.append(line.strip())
    return out

assert panic_abort_lines('[profile.release]\npanic = "abort"\n')
assert panic_abort_lines('RUSTFLAGS="-C panic=abort"')
assert panic_abort_lines("export RUSTFLAGS='-Cpanic=abort -C strip=symbols'")
assert not panic_abort_lines('# Never set `panic = "abort"` in any profile\n')
assert not panic_abort_lines('[profile.release]\npanic = "unwind"\n')

# Directories never shipped from: other checkouts (`.claude/worktrees/*`
# holds whole copies of the repo, on other branches), build output and
# vendored test inputs.
SKIPPED_DIRS = (".git", ".claude", "target", "node_modules", "testdata")

def shipped_build_files(root=ROOT):
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [x for x in dirnames if x not in SKIPPED_DIRS]
        for f in filenames:
            rel = os.path.relpath(os.path.join(dirpath, f), root).replace(os.sep, "/")
            if f == "Cargo.toml" or f == "Dockerfile" or (rel.startswith(".cargo/") and f.startswith("config")) \
                    or (rel.startswith(".github/workflows/") and f.endswith((".yml", ".yaml"))):
                yield rel

with tempfile.TemporaryDirectory() as t:
    for rel in ("Cargo.toml", "crates/a/Cargo.toml", ".claude/worktrees/w/Cargo.toml",
                "target/debug/build/x/Cargo.toml", ".cargo/config.toml", ".github/workflows/ci.yml"):
        os.makedirs(os.path.dirname(os.path.join(t, rel)) or t, exist_ok=True)
        open(os.path.join(t, rel), "w").close()
    assert sorted(shipped_build_files(t)) == [".cargo/config.toml", ".github/workflows/ci.yml",
                                              "Cargo.toml", "crates/a/Cargo.toml"], sorted(shipped_build_files(t))

found = []
for rel in shipped_build_files():
    text = open(os.path.join(ROOT, rel), encoding="utf-8", errors="replace").read()
    found += [f"{rel}: {l}" for l in panic_abort_lines(text)]
assert not found, "panic must unwind (#443); these set it to abort:\n" + "\n".join(found)
print("gate tests passed")
