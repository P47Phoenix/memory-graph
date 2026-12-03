//! `memory-graph mcp` end to end over stdio with the real binary (ADR 0005
//! test plan 4, epic story 31): initialize, initialized, `tools/list`,
//! `tools/call search` on the vendored corpus with exact spans, equal to
//! `search --json`; against `--db` and against a `serve --server`. Stdout
//! carries only protocol messages; logs go to stderr.
mod common;

use common::readiness::{start_serve, ServeProcess, StartOptions};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_memory-graph");

fn corpus_repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/corpus/anyhow")
}

fn cmd() -> Command {
    let mut c = Command::new(BIN);
    c.env_remove("MEMORY_GRAPH_SERVER")
        .env_remove("MEMORY_GRAPH_READ")
        .env_remove("MEMORY_GRAPH_READ_DEADLINE")
        .env("MEMORY_GRAPH_LOCK_WAIT_MS", "300");
    c
}

fn ok(args: &[&str]) -> String {
    let o = cmd().args(args).output().unwrap();
    assert!(
        o.status.success(),
        "{args:?}: {}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}

/// A running `memory-graph mcp` with piped stdio.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl Mcp {
    fn start(target: &[&str]) -> Mcp {
        Self::start_with(target, &[])
    }

    /// `memory-graph <target> mcp <mcp_args>`.
    fn start_with(target: &[&str], mcp_args: &[&str]) -> Mcp {
        let mut child = cmd()
            .args(target)
            .arg("mcp")
            .args(mcp_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Mcp {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn send(&mut self, v: &Value) {
        let w = self.stdin.as_mut().unwrap();
        writeln!(w, "{v}").unwrap();
        w.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "mcp closed stdout");
        serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let r = self.recv();
        assert_eq!(r["id"], id, "{r}");
        r.get("result")
            .unwrap_or_else(|| panic!("{method}: {r}"))
            .clone()
    }

    fn tool(&mut self, name: &str, args: Value) -> Value {
        let r = self.request("tools/call", json!({"name": name, "arguments": args}));
        assert_eq!(r["isError"], false, "{name}: {r}");
        let sc = r["structuredContent"].clone();
        let schema = graph_mcp::tools::output_schema(name).unwrap();
        graph_mcp::schema::validate(&schema, &sc).unwrap();
        sc
    }

    /// Close stdin; the process must exit 0. Its stdout after the last
    /// reply must be empty, and its stderr (logs) is returned.
    fn finish(mut self) -> String {
        drop(self.stdin.take());
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut self.stdout, &mut rest).unwrap();
        assert_eq!(rest, "", "nothing but replies on stdout");
        let out = self.child.wait_with_output().unwrap();
        assert!(out.status.success(), "mcp exited with {:?}", out.status);
        String::from_utf8(out.stderr).unwrap()
    }
}

/// The byte offset of 1-based `line`, `col` (in Unicode scalar values).
fn offset_of(src: &str, line: u64, col: u64) -> usize {
    let start = src
        .split_inclusive('\n')
        .take(line as usize - 1)
        .map(str::len)
        .sum::<usize>();
    start
        + src[start..]
            .chars()
            .take(col as usize - 1)
            .map(char::len_utf8)
            .sum::<usize>()
}

/// initialize, initialized, tools/list, then `search` at the token and the
/// symbol grain; checked for exact spans and against `search --json`.
fn session(target: &[&str]) -> String {
    // The CLI's answers first: an embedded `mcp` holds the file lock.
    let cli = |extra: &[&str]| -> Value {
        let mut a: Vec<&str> = target.to_vec();
        a.extend(extra);
        a.push("--json");
        serde_json::from_str(&ok(&a)).unwrap()
    };
    let search = ["search", "Error", "--org", "corpus", "--repo", "anyhow"];
    let cli_tokens = cli(&[&search[..], &["--grain", "token", "--limit", "500"]].concat());
    let cli_symbols = cli(&[
        &search[..],
        &["--grain", "symbol", "--limit", "7", "--offset", "3"],
    ]
    .concat());
    let cli_find = cli(&["symbols", "Error*", "--limit", "500"]);
    let cli_describe = cli(&["describe"]);
    let mut m = Mcp::start(target);
    let init = m.request(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
               "clientInfo": {"name": "mcp_e2e", "version": "0"}}),
    );
    assert_eq!(init["protocolVersion"], "2025-06-18");
    assert_eq!(init["serverInfo"]["name"], "memory-graph");
    m.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let tools = m.request("tools/list", json!({}));
    assert_eq!(tools["tools"].as_array().unwrap().len(), 7);

    // Token grain: every hit's span is exactly the text, in bytes and in
    // line/column.
    let page = m.tool(
        "search",
        json!({"text": "Error", "grain": "token", "org": "corpus", "repo": "anyhow", "limit": 500}),
    );
    let items = page["items"].as_array().unwrap();
    assert!(items.len() > 20, "{} hits", items.len());
    for h in items {
        let file = h["file"].as_str().unwrap();
        let src = std::fs::read_to_string(corpus_repo().join(file)).unwrap();
        let sp = &h["span"];
        let (s, e) = (
            sp["start"].as_u64().unwrap() as usize,
            sp["end"].as_u64().unwrap() as usize,
        );
        assert_eq!(&src[s..e], "Error", "{h}");
        assert_eq!(
            offset_of(
                &src,
                sp["start_line"].as_u64().unwrap(),
                sp["start_col"].as_u64().unwrap()
            ),
            s
        );
        assert_eq!(
            offset_of(
                &src,
                sp["end_line"].as_u64().unwrap(),
                sp["end_col"].as_u64().unwrap()
            ),
            e
        );
    }
    // The same rows `search --json` prints, page by page.
    assert_eq!(page["items"], cli_tokens["results"]);
    let sym = m.tool(
        "search",
        json!({"text": "Error", "org": "corpus", "repo": "anyhow", "limit": 7, "offset": 3}),
    );
    assert_eq!(sym["items"], without_name_fields(&cli_symbols["results"]));
    assert_eq!(sym["next_offset"], 10);
    assert_eq!(sym["stale_possible"], false);
    // find_symbols and describe equal their --json twins.
    let f = m.tool("find_symbols", json!({"pattern": "Error*", "limit": 500}));
    assert_eq!(f["items"], without_name_fields(&cli_find["results"]));
    let d = m.tool("describe", json!({}));
    assert_eq!(d["repos"], cli_describe["repos"]);
    m.finish()
}

fn indexed_db(dir: &Path) -> PathBuf {
    let db = dir.join("g.redb");
    let dbs = db.to_str().unwrap();
    ok(&[
        "--db",
        dbs,
        "index",
        "--org",
        "corpus",
        "--repo",
        "anyhow",
        corpus_repo().to_str().unwrap(),
    ]);
    db
}

#[test]
fn mcp_over_stdio_with_db() {
    let d = tempfile::tempdir().unwrap();
    let db = indexed_db(d.path());
    let logs = session(&["--db", db.to_str().unwrap()]);
    assert!(
        logs.contains("memory-graph mcp"),
        "logs go to stderr: {logs}"
    );
}

#[test]
fn mcp_over_stdio_with_server() {
    let d = tempfile::tempdir().unwrap();
    let db = indexed_db(d.path());
    let mut c = cmd();
    c.args(["serve", "--db"])
        .arg(&db)
        .args(["--listen", "127.0.0.1:0"]);
    let options = StartOptions {
        echo_stderr: false,
        ..StartOptions::default()
    };
    let ServeProcess {
        child: mut serve,
        addr,
        ..
    } = start_serve(c, options);
    let result = std::panic::catch_unwind(|| session(&["--server", &addr]));
    let _ = serve.kill();
    let _ = serve.wait();
    let logs = result.unwrap_or_else(|p| std::panic::resume_unwind(p));
    assert!(logs.contains(&addr), "{logs}");
}

#[test]
fn mcp_refuses_a_missing_database_on_stderr() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("none.redb");
    let o = cmd()
        .args(["--db", db.to_str().unwrap(), "mcp"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(o.stdout.is_empty(), "stdout stays protocol-only");
    assert!(String::from_utf8_lossy(&o.stderr).contains("does not exist"));
}

/// The CLI's `--json` rows less the flat `name_line` / `name_col` it adds
/// (ADR 0010 D3); MCP carries the same position as `name_pos` only.
fn without_name_fields(rows: &serde_json::Value) -> serde_json::Value {
    let mut rows = rows.clone();
    for r in rows.as_array_mut().unwrap() {
        let o = r.as_object_mut().unwrap();
        o.remove("name_line");
        o.remove("name_col");
    }
    rows
}

/// Story 33: `mcp --allow-writes --index-root` adds index_path and prune;
/// indexing the corpus through MCP stores what `memory-graph index` stores.
#[test]
fn mcp_write_tools_over_stdio_equal_the_index_command() {
    let d = tempfile::tempdir().unwrap();
    let via_mcp = d.path().join("mcp.redb");
    let via_cli = d.path().join("cli.redb");
    let corpus = corpus_repo();
    let root = corpus.parent().unwrap().to_str().unwrap().to_string();
    // --allow-writes needs --index-root.
    let o = cmd()
        .args(["--db", via_mcp.to_str().unwrap(), "mcp", "--allow-writes"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!o.status.success());
    let mut m = Mcp::start_with(
        &["--db", via_mcp.to_str().unwrap()],
        &["--allow-writes", "--index-root", &root],
    );
    m.request(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
               "clientInfo": {"name": "mcp_e2e", "version": "0"}}),
    );
    m.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let tools = m.request("tools/list", json!({}));
    assert_eq!(tools["tools"].as_array().unwrap().len(), 9);
    let v = m.tool(
        "index_path",
        json!({"org": "corpus", "repo": "anyhow", "path": "anyhow"}),
    );
    assert!(v["indexed"].as_u64().unwrap() > 10, "{v}");
    let p = m.tool(
        "prune",
        json!({"org": "corpus", "repo": "anyhow", "path": "anyhow"}),
    );
    assert_eq!(p["removed_count"], 0, "{p}");
    let r = m.request(
        "tools/call",
        json!({"name": "index_path", "arguments": {"org": "corpus", "repo": "x", "path": ".."}}),
    );
    assert_eq!(r["isError"], true, "{r}");
    let logs = m.finish();
    assert!(logs.contains("write tools"), "{logs}");
    ok(&[
        "--db",
        via_cli.to_str().unwrap(),
        "index",
        "--org",
        "corpus",
        "--repo",
        "anyhow",
        corpus.to_str().unwrap(),
    ]);
    let describe = |db: &Path| -> Value {
        let mut v: Value =
            serde_json::from_str(&ok(&["--db", db.to_str().unwrap(), "describe", "--json"]))
                .unwrap();
        // ADR 0015: `index` records its extractor hash, the MCP write tool
        // (an embedded batch) records nothing; the data is compared.
        for r in v["repos"].as_array_mut().unwrap() {
            r.as_object_mut().unwrap().remove("indexed_extractors_hash");
        }
        v
    };
    assert_eq!(describe(&via_mcp), describe(&via_cli));
    let search = |db: &Path| -> Value {
        serde_json::from_str(&ok(&[
            "--db",
            db.to_str().unwrap(),
            "search",
            "Error",
            "--limit",
            "500",
            "--json",
        ]))
        .unwrap()
    };
    assert_eq!(search(&via_mcp), search(&via_cli));
}

/// Review of #306: the MCP walk and `memory-graph index` agree on what is
/// stored and on what is skipped, and why (gitignore, `.git`, the database
/// file, a symlink and a non-UTF-8 name on Unix).
#[test]
fn index_path_skips_what_the_index_command_skips() {
    let d = tempfile::tempdir().unwrap();
    let tree = d.path().join("tree");
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::create_dir_all(tree.join(".git")).unwrap();
    std::fs::write(tree.join(".gitignore"), "ignored.rs\n").unwrap();
    std::fs::write(tree.join("ignored.rs"), "fn x() {}\n").unwrap();
    std::fs::write(tree.join(".git/HEAD"), "ref\n").unwrap();
    std::fs::write(tree.join("src/a.rs"), "fn a() {}\n").unwrap();
    std::fs::write(tree.join("b.txt"), "b\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::os::unix::fs::symlink(tree.join("b.txt"), tree.join("link.txt")).unwrap();
        let bad = std::ffi::OsStr::from_bytes(b"bad\xff.txt");
        // APFS (macOS) refuses non-UTF-8 names with EILSEQ (#350); the
        // rest of the comparison still holds without that file. EILSEQ per
        // platform; on any other Unix the errno is unknown here, so a
        // refusal fails the test loudly rather than being skipped.
        const EILSEQ: Option<i32> = if cfg!(any(target_os = "linux", target_os = "openbsd")) {
            Some(84)
        } else if cfg!(target_vendor = "apple") {
            Some(92)
        } else if cfg!(target_os = "freebsd") {
            Some(86)
        } else if cfg!(target_os = "netbsd") {
            Some(85)
        } else if cfg!(any(target_os = "illumos", target_os = "solaris")) {
            Some(88)
        } else {
            None
        };
        match std::fs::write(tree.join(bad), "x\n") {
            Ok(()) => {}
            Err(e) if EILSEQ.is_some() && e.raw_os_error() == EILSEQ => {
                eprintln!(
                    "note: this file system refuses non-UTF-8 names ({e}); skipping that case"
                );
            }
            Err(e) => panic!("creating a non-UTF-8 file name: {e}"),
        }
    }
    // The database lives inside the tree for both runs.
    let cli_db = tree.join("cli.redb");
    let out = ok(&[
        "--db",
        cli_db.to_str().unwrap(),
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        "--json",
        tree.to_str().unwrap(),
    ]);
    let cli: Value = serde_json::from_str(&out).unwrap();
    std::fs::remove_file(&cli_db).unwrap();
    let _ = std::fs::remove_file(tree.join("cli.redb.LOCK"));
    let mcp_db = tree.join("cli.redb");
    let mut m = Mcp::start_with(
        &["--db", mcp_db.to_str().unwrap()],
        &["--allow-writes", "--index-root", tree.to_str().unwrap()],
    );
    m.request(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
               "clientInfo": {"name": "mcp_e2e", "version": "0"}}),
    );
    m.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let v = m.tool("index_path", json!({"org": "o", "repo": "r", "path": "."}));
    // prune without dry_run is a dry run: it names the file and keeps it.
    std::fs::remove_file(tree.join("src/a.rs")).unwrap();
    let p = m.tool("prune", json!({"org": "o", "repo": "r", "path": "."}));
    assert_eq!(p["dry_run"], true, "{p}");
    assert_eq!(p["removed"], json!(["src/a.rs"]), "{p}");
    let files = m.tool("list_files", json!({"org": "o", "repo": "r"}));
    assert!(
        files.to_string().contains("src/a.rs"),
        "nothing removed: {files}"
    );
    m.finish();
    let mut cli_skips: Vec<(String, String)> = Vec::new();
    for (reason, paths) in cli["skipped_by_reason"].as_object().unwrap() {
        for p in paths.as_array().unwrap() {
            cli_skips.push((p.as_str().unwrap().to_string(), reason.clone()));
        }
    }
    let mut mcp_skips: Vec<(String, String)> = v["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["path"].as_str().unwrap().into(),
                s["reason"].as_str().unwrap().into(),
            )
        })
        .collect();
    cli_skips.sort();
    mcp_skips.sort();
    // The CLI's LOCK sidecar may not exist by the time the walk runs.
    mcp_skips.retain(|(p, _)| !p.ends_with(".LOCK"));
    cli_skips.retain(|(p, _)| !p.ends_with(".LOCK"));
    assert_eq!(mcp_skips, cli_skips, "{v}\n{cli}");
    assert_eq!(v["indexed"], cli["files"], "{v}\n{cli}");
}
