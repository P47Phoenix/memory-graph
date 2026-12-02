#!/usr/bin/env python3
"""Keep local test runs off non-loopback addresses (no Windows firewall prompts).

On Windows, a process that *listens* on anything but loopback (0.0.0.0, [::],
a LAN address) makes Defender Firewall ask "allow public and private networks
to access this app?", once per test binary hash, so on every rebuild. A test
that needs a real wildcard listener gets its address from
`graph_server::testing::wildcard_listen`, which skips it on Windows unless
MEMORY_GRAPH_TEST_WILDCARD_BIND=1 (docs/testing.md).

This scans every Rust source under crates/ and examples/ (tests, test modules
and production code alike; the generated proto code is skipped) for wildcard
and private-network address literals. Each one must either

  * carry a `wildcard-ok: <why>` marker comment on its line (a guard that
    refuses the address before any socket is bound, or the gated helper), or
  * be in a file of ALLOWED below, which pins how many such literals the file
    has and why they never reach a bind (config parsing, doc comments, an
    address that is only compared or dialled).

A new literal anywhere else, or one more in an ALLOWED file, fails: look at
whether it binds, then route it through `wildcard_listen`, mark it, or raise
the pinned count with a reason. Pure stdlib:
python3 scripts/check-test-binds.py [--self-test]
"""
import os
import re
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SCAN = ["crates", "examples"]
SKIP = [os.path.join("crates", "graph-proto", "src", "gen")]
MARKER = "wildcard-ok:"

ADDRESS = re.compile(
    r"0\.0\.0\.0"
    r"|\[::\]"
    r"|Ipv[46]Addr::UNSPECIFIED"
    r"|\[0, ?0, ?0, ?0\]"
    r"|Ipv4Addr::new\(0, ?0, ?0, ?0\)"
    r"|\b10\.\d{1,3}\.\d{1,3}\.\d{1,3}\b"
    r"|\b192\.168\.\d{1,3}\.\d{1,3}\b"
    r"|\b172\.(?:1[6-9]|2\d|3[01])\.\d{1,3}\.\d{1,3}\b"
)

# path (forward slashes, from the repo root) -> (literals, why none is bound)
ALLOWED = {
    "crates/graph-cli/src/main.rs": (
        16,
        "a doc comment, and config-file/flag parsing tests that never start a server",
    ),
    "crates/graph-cli/src/serve_config.rs": (2, "config-file parsing tests"),
    "crates/graph-cli/src/target.rs": (
        6,
        "a doc comment and `connectable` tests: wildcard -> loopback rewriting, no socket",
    ),
    "crates/graph-cli/tests/deploy_manifests.rs": (1, "reads the deploy manifests' flags"),
    "crates/graph-server/src/join.rs": (4, "`next_target` tests compare peer address strings"),
    "crates/graph-server/src/mcp/mod.rs": (3, "`check_bind` unit test: the pure guard, no socket"),
    "crates/graph-server/src/paths.rs": (
        4,
        "a doc comment and a `default_advertise` test: formats an address, no socket",
    ),
    "crates/graph-server/src/testing.rs": (
        2,
        "`wildcard_listen` itself: its doc comment and skip note (the bind line is marked)",
    ),
    "crates/graph-server/src/telemetry/logs.rs": (1, "a log attribute value"),
    "crates/graph-server/tests/auth.rs": (
        7,
        "`insecure_transport_matrix` calls the pure `check_transport`, no socket",
    ),
}


def rust_files(root):
    for top in SCAN:
        for d, dirs, files in os.walk(os.path.join(root, top)):
            rel = os.path.relpath(d, root)
            if any(rel == s or rel.startswith(s + os.sep) for s in SKIP):
                dirs[:] = []
                continue
            dirs[:] = [x for x in dirs if x != "target"]
            for f in files:
                if f.endswith(".rs"):
                    yield os.path.join(d, f)


def check(root, allowed):
    """Return a list of problems (empty when clean)."""
    problems = []
    counts = {}
    for path in rust_files(root):
        rel = os.path.relpath(path, root).replace(os.sep, "/")
        with open(path, encoding="utf-8", errors="replace") as fh:
            for n, line in enumerate(fh, 1):
                hits = ADDRESS.findall(line)
                if not hits or MARKER in line:
                    continue
                if rel in allowed:
                    counts[rel] = counts.get(rel, 0) + len(hits)
                    continue
                problems.append(
                    f"{rel}:{n}: non-loopback address literal {hits[0]!r} with no "
                    f"`{MARKER}` marker; if a test listens on it, use "
                    f"graph_server::testing::wildcard_listen (docs/testing.md)"
                )
    for rel, (want, why) in sorted(allowed.items()):
        got = counts.get(rel, 0)
        if got != want:
            problems.append(
                f"{rel}: {got} non-loopback address literal(s), ALLOWED pins {want} ({why}); "
                f"check the new or removed ones never bind, then update the count in "
                f"scripts/check-test-binds.py"
            )
    return problems


def self_test():
    def write(root, rel, text):
        p = os.path.join(root, *rel.split("/"))
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "w", encoding="utf-8") as fh:
            fh.write(text)

    with tempfile.TemporaryDirectory() as d:
        write(d, "crates/a/tests/t.rs", 'fn t() { bind("127.0.0.1:0"); bind("[::1]:0"); }\n')
        assert check(d, {}) == [], check(d, {})
        # An unmarked wildcard bind fails, in tests and in src alike...
        for lit in ['"0.0.0.0:0"', '"[::]:0"', "Ipv4Addr::UNSPECIFIED", "[0, 0, 0, 0]",
                    '"192.168.1.10:7000"', '"10.0.0.1:1"', '"172.20.0.1:1"']:
            write(d, "crates/a/tests/t.rs", f"fn t() {{ bind({lit}); }}\n")
            p = check(d, {})
            assert len(p) == 1 and "crates/a/tests/t.rs:1" in p[0], (lit, p)
        # ...a marker passes it...
        write(d, "crates/a/tests/t.rs", 'bind("0.0.0.0:0"); // wildcard-ok: refused first\n')
        assert check(d, {}) == []
        # ...versions and public addresses are not addresses to worry about...
        write(d, "crates/a/tests/t.rs", '// 10.2x smaller; v110.0.0.1; 172.32.0.1; 8.8.8.8\n')
        assert check(d, {}) == [], check(d, {})
        # ...the generated code and target dirs are skipped...
        write(d, "crates/a/tests/t.rs", "\n")
        write(d, "crates/graph-proto/src/gen/x.rs", '"0.0.0.0"\n')
        write(d, "crates/target/debug/y.rs", '"0.0.0.0"\n')
        assert check(d, {}) == [], check(d, {})
        # ...and an ALLOWED file is pinned to its exact count, both ways.
        write(d, "crates/a/src/cfg.rs", 'parse("0.0.0.0:7000");\nparse("[::]:1");\n')
        assert check(d, {"crates/a/src/cfg.rs": (2, "parsing")}) == []
        p = check(d, {"crates/a/src/cfg.rs": (1, "parsing")})
        assert len(p) == 1 and "2 non-loopback" in p[0], p
        p = check(d, {"crates/a/src/cfg.rs": (3, "parsing")})
        assert len(p) == 1 and "pins 3" in p[0], p
    print("check-test-binds self-test passed")


def main(argv):
    if "--self-test" in argv:
        self_test()
        return 0
    problems = check(ROOT, ALLOWED)
    for p in problems:
        print(p)
    if problems:
        print(f"{len(problems)} problem(s): see docs/testing.md (Windows firewall prompts)")
        return 1
    print("check-test-binds: no unguarded non-loopback address literals")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
