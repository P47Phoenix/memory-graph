//! Directory indexing, shared by the `memory-graph` binary and its tests.
use anyhow::{bail, Context, Result};
use graph_store::{IndexOptions, PreparedFile, Store, ORIGIN_DIRECTORY};
use std::collections::BTreeMap;
use std::io::{Read, Write};

pub mod auth_cmd;
pub mod dataflow;
pub mod diskinfo;
pub mod encoding_config;
pub mod logging;
use diskinfo::{DiskInputs, DiskPolicy, DiskProbe, MinFree};
pub mod progress;
pub mod report;
pub mod serve_config;
pub mod sysinfo;
pub mod target;
use dataflow::Trace;
use progress::{Board, Display};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Every extractor compiled into this build, one per enabled `lang-*` Cargo
/// feature. Third-party languages register their own `Extractor` the same
/// way (see `docs/adding-a-language.md`).
#[allow(unused_mut, clippy::vec_init_then_push)]
pub fn shipped_extractors() -> Vec<Box<dyn graph_core::Extractor>> {
    let mut v: Vec<Box<dyn graph_core::Extractor>> = Vec::new();
    #[cfg(feature = "lang-rust")]
    v.push(Box::new(graph_lang_rust::RustExtractor));
    #[cfg(feature = "lang-csharp")]
    v.push(Box::new(graph_lang_csharp::CSharpExtractor));
    #[cfg(feature = "lang-javascript")]
    v.push(Box::new(graph_lang_javascript::JavaScriptExtractor));
    #[cfg(feature = "lang-aspx")]
    v.push(Box::new(graph_lang_aspx::AspxExtractor));
    #[cfg(feature = "lang-html")]
    v.push(Box::new(graph_lang_html::HtmlExtractor));
    #[cfg(feature = "lang-typescript")]
    v.push(Box::new(graph_lang_typescript::TypeScriptExtractor));
    #[cfg(feature = "lang-python")]
    v.push(Box::new(graph_lang_python::PythonExtractor));
    #[cfg(feature = "lang-java")]
    v.push(Box::new(graph_lang_java::JavaExtractor));
    #[cfg(feature = "lang-sql")]
    v.push(Box::new(graph_lang_sql::SqlExtractor));
    #[cfg(feature = "lang-shell")]
    v.push(Box::new(graph_lang_shell::ShellExtractor));
    #[cfg(feature = "lang-r")]
    v.push(Box::new(graph_lang_r::RExtractor));
    #[cfg(feature = "lang-fsharp")]
    v.push(Box::new(graph_lang_fsharp::FSharpExtractor));
    #[cfg(feature = "lang-haskell")]
    v.push(Box::new(graph_lang_haskell::HaskellExtractor));
    #[cfg(feature = "lang-elixir")]
    v.push(Box::new(graph_lang_elixir::ElixirExtractor));
    #[cfg(feature = "lang-gdscript")]
    v.push(Box::new(graph_lang_gdscript::GdscriptExtractor));
    #[cfg(feature = "lang-hcl")]
    v.push(Box::new(graph_lang_hcl::TerraformExtractor));
    #[cfg(feature = "lang-hcl")]
    v.push(Box::new(graph_lang_hcl::HclExtractor));
    #[cfg(feature = "lang-docs")]
    v.push(Box::new(graph_lang_docs::MarkdownExtractor));
    #[cfg(feature = "lang-docs")]
    v.push(Box::new(graph_lang_docs::RstExtractor));
    #[cfg(feature = "lang-docs")]
    v.push(Box::new(graph_lang_docs::AsciiDocExtractor));
    #[cfg(feature = "lang-css")]
    v.push(Box::new(graph_lang_css::CssExtractor));
    #[cfg(feature = "lang-css")]
    v.push(Box::new(graph_lang_css::ScssExtractor));
    #[cfg(feature = "lang-config")]
    v.push(Box::new(graph_lang_config::YamlExtractor));
    #[cfg(feature = "lang-config")]
    v.push(Box::new(graph_lang_config::JsonExtractor));
    #[cfg(feature = "lang-config")]
    v.push(Box::new(graph_lang_config::Json5Extractor));
    #[cfg(feature = "lang-config")]
    v.push(Box::new(graph_lang_config::TomlExtractor));
    #[cfg(feature = "lang-config")]
    v.push(Box::new(graph_lang_config::IniExtractor));
    #[cfg(feature = "lang-xml")]
    v.push(Box::new(graph_lang_xml::XmlExtractor));
    #[cfg(feature = "lang-build")]
    v.push(Box::new(graph_lang_build::DockerfileExtractor));
    #[cfg(feature = "lang-build")]
    v.push(Box::new(graph_lang_build::MakeExtractor));
    #[cfg(feature = "lang-schema")]
    v.push(Box::new(graph_lang_schema::ProtoExtractor));
    #[cfg(feature = "lang-schema")]
    v.push(Box::new(graph_lang_schema::GraphqlExtractor));
    #[cfg(feature = "lang-kotlin")]
    v.push(Box::new(graph_lang_kotlin::KotlinExtractor));
    #[cfg(feature = "lang-swift")]
    v.push(Box::new(graph_lang_swift::SwiftExtractor));
    #[cfg(feature = "lang-dart")]
    v.push(Box::new(graph_lang_dart::DartExtractor));
    #[cfg(feature = "lang-ruby")]
    v.push(Box::new(graph_lang_ruby::RubyExtractor));
    #[cfg(feature = "lang-lua")]
    v.push(Box::new(graph_lang_lua::LuaExtractor));
    #[cfg(feature = "lang-perl")]
    v.push(Box::new(graph_lang_perl::PerlExtractor));
    #[cfg(feature = "lang-php")]
    v.push(Box::new(graph_lang_php::PhpExtractor));
    #[cfg(feature = "lang-groovy")]
    v.push(Box::new(graph_lang_groovy::GroovyExtractor));
    #[cfg(feature = "lang-groovy")]
    v.push(Box::new(graph_lang_groovy::GradleExtractor));
    #[cfg(feature = "lang-powershell")]
    v.push(Box::new(graph_lang_powershell::PowerShellExtractor));
    #[cfg(feature = "lang-razor")]
    v.push(Box::new(graph_lang_razor::RazorExtractor));
    #[cfg(feature = "lang-vb")]
    v.push(Box::new(graph_lang_vb::VbExtractor));
    #[cfg(feature = "lang-objc")]
    v.push(Box::new(graph_lang_objc::ObjcExtractor));
    #[cfg(feature = "lang-zig")]
    v.push(Box::new(graph_lang_zig::ZigExtractor));
    #[cfg(feature = "lang-zig")]
    v.push(Box::new(graph_lang_zig::ZonExtractor));
    #[cfg(feature = "lang-nim")]
    v.push(Box::new(graph_lang_nim::NimExtractor));
    #[cfg(feature = "lang-julia")]
    v.push(Box::new(graph_lang_julia::JuliaExtractor));
    #[cfg(feature = "lang-erlang")]
    v.push(Box::new(graph_lang_erlang::ErlangExtractor));
    #[cfg(feature = "lang-clojure")]
    v.push(Box::new(graph_lang_clojure::ClojureExtractor));
    #[cfg(feature = "lang-clojure")]
    v.push(Box::new(graph_lang_clojure::EdnExtractor));
    #[cfg(feature = "lang-ocaml")]
    v.push(Box::new(graph_lang_ocaml::OcamlExtractor));
    #[cfg(feature = "lang-c")]
    v.push(Box::new(graph_lang_c::CExtractor));
    #[cfg(feature = "lang-c")]
    v.push(Box::new(graph_lang_c::CppExtractor));
    #[cfg(feature = "lang-go")]
    v.push(Box::new(graph_lang_go::GoExtractor));
    #[cfg(feature = "lang-scala")]
    v.push(Box::new(graph_lang_scala::ScalaExtractor));
    #[cfg(feature = "lang-cobol")]
    v.push(Box::new(graph_lang_cobol::CobolExtractor));
    #[cfg(feature = "lang-rpg")]
    v.push(Box::new(graph_lang_rpg::RpgExtractor));
    #[cfg(feature = "lang-asm")]
    v.push(Box::new(graph_lang_asm::AsmExtractor));
    v
}

macro_rules! out {
    ($w:expr, $($a:tt)*) => {
        writeln!($w, $($a)*)?
    };
}

pub struct DirOpts<'a> {
    pub db: &'a std::path::Path,
    pub org: &'a str,
    pub repo: &'a str,
    pub dir: &'a std::path::Path,
    pub json: bool,
    /// Skip files larger than this (`--max-file-size`); `None` = no limit
    /// below the store's span limit (`size_skip_reason`).
    pub max_file_size: Option<u64>,
    pub prune: bool,
    /// `--force`: with `prune`, remove files even when the run indexed
    /// nothing; and index even when it would drop stored symbols of a
    /// language whose extractor is missing (#165, [`check_extractor_gaps`]).
    pub force: bool,
    pub reindex: bool,
    /// Parsing threads; 0 sizes from the CPUs. Files are committed in walk
    /// order whatever the value, so the stored content is the same.
    pub jobs: usize,
    /// Cap on source bytes in flight (read, not yet committed): a fixed size,
    /// or a share of the free memory followed during the run; `None` means
    /// the default share (see `sysinfo::DEFAULT_FRACTION`).
    pub memory: Option<sysinfo::MemorySpec>,
    /// Commit the fixed batches of earlier releases (256 files / 32 MiB)
    /// instead of everything ready, so the database file is byte-for-byte
    /// the same on any machine.
    pub deterministic: bool,
    /// Print a per-stage time table on stderr at the end (and add `stats` to
    /// the `json` summary).
    pub stats: bool,
    /// Write a Chrome / Perfetto trace of the run here.
    pub trace: Option<&'a std::path::Path>,
    /// Live progress on stderr: `Some(true)` shows it even with `json`,
    /// `Some(false)` disables it, `None` shows it when `json` is off. It is
    /// never drawn when stderr is not a terminal.
    pub progress: Option<bool>,
    /// Where disk readings come from; `None` asks the OS (tests script one).
    pub disk_probe: Option<DiskProbe>,
    /// Free space to keep on the database's volume (`--min-free-disk`).
    pub min_free_disk: MinFree,
    /// Stop before the disk fills (`false` = `--no-disk-check`: report only).
    pub disk_check: bool,
    /// Source bytes per store transaction (`--chunk-bytes`): one group commit
    /// is capped at a few of these so a failure loses little.
    pub chunk_bytes: u64,
    /// Client mode (`index --server`): the store is remote, so `db` is not
    /// a local file and the disk guard is off (the server reports a full
    /// disk as a typed error); the board shows send / replicate stages and
    /// counts the RPCs.
    pub remote: Option<progress::RemoteBoard>,
    /// `--encoding` resolved on the client (`ansi` included); `None` is `auto`.
    /// It wins over the `.memory-graph.toml` globs at `dir`; a BOM wins over both.
    pub encoding: Option<&'static graph_core::encoding::Encoding>,
    /// `--strict-encoding`: refuse (and report) a file whose decode is lossy.
    pub strict_encoding: bool,
    /// `--compact` (#90): the caller compacts the file after a run that
    /// replaced files, so the `vacuum --compact` hint is not printed (unless
    /// files failed: the run then errors before the caller compacts).
    pub compact: bool,
    /// Bytes of store page cache the run's store holds (`--cache-bytes` or
    /// the derived size), subtracted from a fraction `memory` budget so the
    /// two do not double-claim RAM (#236); 0 subtracts nothing (a remote
    /// store, whose cache lives in the server).
    pub page_cache_bytes: u64,
    /// `--revision` (ADR 0015): recorded for the repo when the run
    /// completes.
    pub revision: Option<&'a str>,
    /// The extractors hash an embedded run records (ADR 0015 D5);
    /// `None` records nothing. A remote store ignores it: the server
    /// records its own.
    pub extractors_hash: Option<&'a str>,
}

impl DirOpts<'_> {
    /// What a flush records for the repo: every flush records the hash, and
    /// only the run's `last` one the revision, so a run that stops part way
    /// leaves no revision behind (ADR 0015 D2; one CLI run is several store
    /// batches).
    fn indexed_run(&self, last: bool) -> Option<graph_store::IndexedRun> {
        // A server records every run with its own hash, and takes only the
        // revision from the client; an embedded run records when it has a
        // hash (`index` always passes one).
        if self.extractors_hash.is_none() && self.revision.is_none() {
            return None;
        }
        let hash = self.extractors_hash.unwrap_or("");
        Some(graph_store::IndexedRun {
            revision: if last {
                self.revision.map(str::to_string)
            } else {
                None
            },
            extractors_hash: hash.to_string(),
        })
    }
}

/// Source bytes per redb transaction unless `--chunk-bytes` says otherwise
/// (the store's own default).
pub const DEFAULT_CHUNK_BYTES: u64 = 64 << 20;

/// Source bytes one group commit may take: half the memory budget (as it is
/// right now) so parsing can refill the other half meanwhile, and at most a
/// few store transactions so a failure loses little.
fn group_cap(board: &Board, o: &DirOpts) -> u64 {
    (board.budget.cap() / 2)
        .min(o.chunk_bytes.saturating_mul(8))
        .min(board.disk_group_cap.load(Relaxed))
        .max(1)
}

/// Whether `path` is the database file itself: (dev, ino) on unix, otherwise a
/// canonical-path comparison limited to entries with the database's file name.
fn is_db_file(
    meta: &std::fs::Metadata,
    path: &std::path::Path,
    db_meta: Option<&std::fs::Metadata>,
    db_canon: Option<&std::path::Path>,
    db_name: Option<&std::ffi::OsStr>,
) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = (path, db_canon, db_name);
        db_meta.is_some_and(|d| d.dev() == meta.dev() && d.ino() == meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, db_meta);
        path.file_name() == db_name
            && db_canon.is_some()
            && path.canonicalize().ok().as_deref() == db_canon
    }
}

/// `bytes` as `--memory` would spell it: `32M`, `16K`, `1.5G`, `100B`.
fn human_size(bytes: u64) -> String {
    for (unit, size) in [("G", 1u64 << 30), ("M", 1 << 20), ("K", 1 << 10)] {
        if bytes >= size {
            let v = bytes as f64 / size as f64;
            return if v.fract() == 0.0 {
                format!("{v:.0}{unit}")
            } else {
                format!("{v:.1}{unit}")
            };
        }
    }
    format!("{bytes}B")
}

/// #74, #165: before an index run writes anything, check `org/repo` for
/// languages whose stored symbols came from an extractor the store that
/// parses lacks (this build when embedded, the server with `--server`):
/// re-indexing those files would store them tokens-only and drop their
/// symbols. The check is repo-wide: any gap in the repo refuses the run,
/// whichever files it indexes. Refuses, naming each gap, unless `force`,
/// which only warns. A failed check refuses too (unless `force`), except
/// `Protocol` from a server too old to have the RPC, which only warns.
pub fn check_extractor_gaps(store: &dyn Store, org: &str, repo: &str, force: bool) -> Result<()> {
    let gaps = match store.extractor_gaps(Some(org), Some(repo)) {
        Ok(gaps) => gaps,
        // A server too old to have the RPC (UNIMPLEMENTED): fail open.
        Err(e @ graph_store::StoreError::Protocol(_)) => {
            eprintln!("warning: could not check stored extractors (the server is too old): {e}");
            return Ok(());
        }
        Err(e) if force => {
            eprintln!("warning: could not check stored extractors: {e} (--force: indexing anyway)");
            return Ok(());
        }
        // The typed StoreError stays in the chain (context only), so
        // `NoLeader` and the like keep their exit codes.
        Err(e) => {
            return Err(anyhow::Error::from(e).context(format!(
                "refusing to index {org}/{repo}: could not check for symbols stored by a missing extractor; retry, or pass --force to index anyway"
            )))
        }
    };
    if gaps.is_empty() {
        return Ok(());
    }
    if force {
        for g in &gaps {
            eprintln!("warning: {g} (--force: indexing anyway)");
        }
        return Ok(());
    }
    let list: Vec<String> = gaps.iter().map(|g| format!("  - {g}")).collect();
    bail!(
        "refusing to index {org}/{repo}: it would drop symbols stored by an extractor that is missing\n{}\nnothing was written; pass --force to index anyway",
        list.join("\n")
    )
}

/// The file is this many times its live data or more after a `--reindex`
/// that replaced files before the `vacuum --compact` hint is shown (#90).
/// Not 1.0: a fresh or just-compacted file already measures about 1.65x
/// (redb's doubling growth, page rounding), and compact cannot go below
/// that. 2.5 is 1.5x that baseline; a full `--reindex` measures about 3.2x
/// on the vendored corpus (size_gate pins both sides).
pub const COMPACT_HINT_RATIO: f64 = 2.5;

/// The `--reindex` hint (#90), if `u` warrants one. A full re-index writes
/// every file's replacement before the old pages can be reused, and redb
/// grows a file under 4 GiB by doubling it, so the file stays about twice
/// its live data until `vacuum --compact`.
pub fn compact_hint_text(u: graph_store::SpaceUsage) -> Option<String> {
    (u.live_bytes > 0 && u.file_bytes as f64 >= COMPACT_HINT_RATIO * u.live_bytes as f64).then(
        || {
            format!(
                "hint: the database file is {} but holds {} of live data ({:.1}x) after --reindex; run `memory-graph vacuum --compact` to reclaim the space",
                human_size(u.file_bytes),
                human_size(u.live_bytes),
                u.file_bytes as f64 / u.live_bytes as f64
            )
        },
    )
}

/// Whether a directory run should check for the `vacuum --compact` hint
/// (#90): only a `--reindex` that replaced files leaves old pages behind.
/// With `--compact` the caller reclaims them, but only when the run
/// succeeds; a run with failed files exits before that, so it still hints.
pub fn wants_compact_hint(reindex: bool, compact: bool, replaced: usize, failed: usize) -> bool {
    reindex && replaced > 0 && !(compact && failed == 0)
}

/// The lines `vacuum --compact` (and `delete --compact`, `index --reindex
/// --compact`) print for a compact's outcome (#349): the decision with its
/// estimate, then, when it ran, the `compact: X bytes -> Y bytes` line. An
/// older server reports no estimate (`live_bytes == 0`): just the sizes.
/// `force_hint` says how to compact anyway after a skip
/// ([`FORCE_HINT_VACUUM`] or [`FORCE_HINT_OTHER`]).
pub fn compact_report(c: &graph_store::CompactStats, force_hint: &str) -> Vec<String> {
    let sizes = format!(
        "compact: {} bytes -> {} bytes",
        c.before_bytes, c.after_bytes
    );
    if c.live_bytes == 0 && !c.skipped {
        return vec![sizes];
    }
    let pct = if c.before_bytes == 0 {
        0
    } else {
        u128::from(c.estimated_reclaim_bytes) * 100 / u128::from(c.before_bytes)
    };
    let estimate = format!(
        "estimated reclaim {} bytes ({pct}%) of {} bytes",
        c.estimated_reclaim_bytes, c.before_bytes
    );
    if c.skipped {
        return vec![format!(
            "compact: skipped, {estimate} is below the {}% threshold (--compact-min-reclaim); {force_hint}",
            c.min_reclaim_percent
        )];
    }
    let why = if c.forced {
        "forced".to_string()
    } else {
        format!(
            "at least the {}% threshold (--compact-min-reclaim)",
            c.min_reclaim_percent
        )
    };
    vec![format!("compact: running, {estimate}, {why}"), sizes]
}

/// [`compact_report`]'s way out of a skip for `vacuum --compact`.
pub const FORCE_HINT_VACUUM: &str = "pass --force-compact to compact anyway";
/// [`compact_report`]'s way out of a skip for `delete --compact` and
/// `index --reindex --compact`, which take the default threshold.
pub const FORCE_HINT_OTHER: &str =
    "run `memory-graph vacuum --compact --force-compact` to compact anyway";

/// Print [`compact_hint_text`] for `store` on stderr (embedded stores only:
/// a remote store reports no space usage).
fn compact_hint(store: &dyn Store) {
    match store.space_usage() {
        Ok(Some(u)) => {
            if let Some(h) = compact_hint_text(u) {
                eprintln!("{h}");
            }
        }
        Ok(None) => {}
        Err(e) => eprintln!("warning: could not measure the database's free space: {e}"),
    }
}

const BATCH_FILES: usize = 256;
const BATCH_BYTES: usize = 32 * 1024 * 1024;

/// The least memory budget `index` ever sets: one whole batch in
/// `--deterministic` (a fixed batch holds its files until it commits).
fn index_budget_floor(deterministic: bool) -> u64 {
    if deterministic {
        BATCH_BYTES as u64
    } else {
        1
    }
}

/// The page cache an embedded `index` opens its store with and subtracts
/// from its memory budget (#236), and a warning to print: `explicit` is
/// `--cache-bytes`, kept as given (warned about when it pushes the budget
/// onto its floor); without it the derived size, shrunk quietly when it
/// would (see [`sysinfo::Sizing::fit_page_cache`]).
pub fn index_page_cache(
    explicit: Option<u64>,
    memory: Option<sysinfo::MemorySpec>,
    deterministic: bool,
) -> (u64, Option<String>) {
    let cache = sysinfo::cache_bytes_or_derived(explicit);
    sysinfo::Sizing::detect(0, memory, index_budget_floor(deterministic))
        .fit_page_cache(cache, explicit.is_some())
}

/// Skip reason for a file refused by `--strict-encoding` (its decode was lossy).
pub const STRICT_ENCODING_REFUSED: &str = "invalid in its encoding (--strict-encoding)";

/// Skip reason for a file the store cannot hold: spans are 32-bit offsets.
pub const TOO_LARGE_FOR_SPANS: &str = "larger than 4 GiB (span limit)";

/// Why a file of `len` bytes is not indexed, if it is not: over the store's
/// span limit, or over the user's `--max-file-size`. Decided from the walk's
/// metadata, so nothing over either limit is ever read.
pub fn size_skip_reason(len: u64, max_file_size: Option<u64>) -> Option<&'static str> {
    if len > graph_store::MAX_SOURCE_BYTES as u64 {
        Some(TOO_LARGE_FOR_SPANS)
    } else if max_file_size.is_some_and(|m| len > m) {
        Some("too large")
    } else {
        None
    }
}

/// The directory walk `index_dir` uses, in path order, skipping `.git`.
/// Only the directory's own .gitignore files (and parents') apply: global
/// git config, .git/info/exclude and .ignore files would make results
/// differ between machines. A caller's own `filter_entry` replaces the
/// `.git` skip, so it must skip `.git` itself.
pub fn dir_walker(dir: &std::path::Path) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(dir);
    builder
        .hidden(false)
        .require_git(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .sort_by_file_path(|a, b| a.cmp(b))
        .filter_entry(|e| e.file_name() != ".git");
    builder
}

/// Bytes a file read may take before it is known to be over a limit.
pub fn read_cap(max_file_size: Option<u64>) -> u64 {
    let span_cap = graph_store::MAX_SOURCE_BYTES as u64;
    max_file_size.map_or(span_cap, |m| m.min(span_cap))
}

#[derive(Default)]
struct Tally {
    files: usize,
    unchanged: usize,
    /// Files that replaced a stored copy (#90: only these leave old pages).
    replaced: usize,
    symbols: usize,
    tokens: usize,
    by_lang: std::collections::BTreeMap<String, usize>,
    seen: std::collections::HashSet<String>,
    skipped: std::collections::BTreeMap<String, Vec<String>>,
    /// Files whose extraction failed span validation: (path, reason). Not stored.
    failed: Vec<(String, String)>,
    /// Files stored with their tokens and no symbols because the extractor's
    /// symbols failed span validation (#203): (path, warning).
    degraded: Vec<(String, String)>,
    /// Files in the run decoded from a non-UTF-8 encoding, and files in the
    /// run decoded lossily (ADR 0007; `--stats`). Unchanged files count too,
    /// with their stored encoding; refused files do not.
    transcoded: usize,
    lossy: usize,
}

/// Store the pending files in one transaction and fold the outcomes into `t`.
/// Returns the source bytes of the files the store already had (unchanged)
/// and how many store transactions committed (#89).
fn flush_batch(
    store: &dyn Store,
    o: &DirOpts,
    pending: &mut Vec<(String, PreparedFile)>,
    t: &mut Tally,
    board_remote: Option<&progress::RemoteBoard>,
    last: bool,
) -> Result<(u64, u64)> {
    if pending.is_empty() {
        return Ok((0, 0));
    }
    let lens: Vec<u64> = pending.iter().map(|(_, p)| p.bytes_len() as u64).collect();
    let (rels, prepared): (Vec<String>, Vec<PreparedFile>) = pending.drain(..).unzip();
    let n = prepared.len();
    let t0 = std::time::Instant::now();
    let outcomes = store.index_prepared_counted(
        o.org,
        o.repo,
        prepared,
        IndexOptions {
            reindex: o.reindex,
            indexed: o.indexed_run(last),
            ..Default::default()
        },
    );
    if let Some(r) = board_remote {
        r.record(lens.iter().sum(), t0.elapsed());
    }
    let (outcomes, commits) = outcomes.map_err(|e| {
            if diskinfo::is_disk_full(&e.to_string()) {
                anyhow::anyhow!(
                    "disk full while indexing a batch of {n} files ({} files were already stored): {e}; free space and rerun to resume (stored files are skipped)",
                    t.files
                )
            } else {
                anyhow::Error::from(e).context(format!(
                    "database error while indexing a batch of {n} files ({} files were already stored)",
                    t.files
                ))
            }
        })?;
    let mut unchanged_bytes = 0u64;
    for ((rel, len), r) in rels.into_iter().zip(lens).zip(outcomes) {
        match r {
            Ok(st) => {
                t.files += 1;
                t.unchanged += usize::from(st.unchanged);
                t.replaced += usize::from(st.replaced);
                if st.unchanged {
                    unchanged_bytes += len;
                }
                t.symbols += st.symbols;
                t.tokens += st.tokens;
                *t.by_lang.entry(st.language).or_default() += 1;
                t.transcoded += usize::from(st.encoding.is_some());
                t.lossy += usize::from(st.lossy);
                if let Some(w) = st.span_warning {
                    t.degraded.push((rel, w));
                }
                t.seen.insert(st.path);
            }
            // ADR 0007 C5: the store's binary check, tallied with the walk's.
            Err(graph_store::StoreError::Binary(_)) => {
                t.skipped.entry("binary".into()).or_default().push(rel)
            }
            // ADR 0007 C3: only --strict-encoding refuses a file for its
            // encoding, as NotUtf8 (decoded as UTF-8) or StrictEncoding
            // naming it (or, from an older server, its legacy Rejected).
            Err(e) if graph_store::is_strict_encoding_refusal(&e) => t
                .skipped
                .entry(STRICT_ENCODING_REFUSED.into())
                .or_default()
                .push(rel),
            // The store's only `TooLarge` cause is `MAX_SOURCE_BYTES`, the
            // span limit; the walk normally catches such a file earlier.
            Err(graph_store::StoreError::TooLarge(_)) => t
                .skipped
                .entry(TOO_LARGE_FOR_SPANS.into())
                .or_default()
                .push(rel),
            Err(graph_store::StoreError::InvalidSpan(why)) => {
                // The store prefixes the path; the CLI names it separately.
                let reason = why
                    .strip_prefix('`')
                    .and_then(|w| w.split_once("`: "))
                    .map_or(why.as_str(), |(_, r)| r);
                let reason = format!("invalid span: {reason}");
                t.failed.push((rel, reason));
            }
            // #82, #443: the store contains an extractor panic as this
            // file's refusal, the same from an embedded store and a server.
            // The store names the file by its normalized path.
            Err(e)
                if graph_store::extractor_panic_reason(&e, &graph_core::normalize_path(&rel))
                    .is_some() =>
            {
                let path = graph_core::normalize_path(&rel);
                let reason = graph_store::extractor_panic_reason(&e, &path)
                    .unwrap_or_default()
                    .to_string();
                t.failed.push((rel, reason));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok((unchanged_bytes, commits))
}

/// One walk entry, kept in walk order.
enum Item {
    /// A regular file to read and prepare: relative path, full path, and the
    /// bytes it will take (its size at walk time; over-limit files are
    /// `Skip`ped by the walk and never read).
    File(String, std::path::PathBuf, u64),
    /// Skipped during the walk; `unreadable` blocks `--prune`.
    Skip {
        reason: &'static str,
        what: String,
        unreadable: bool,
    },
}

/// What a worker made of one `Item`.
enum Outcome {
    Prepared(String, Box<PreparedFile>),
    Skip {
        reason: &'static str,
        what: String,
        unreadable: bool,
    },
    /// Preparing it panicked (an extractor bug): a per-file failure, like a
    /// span rejection, so the rest of the run is stored (#82).
    Failed(String, String),
}

/// Read one file (enforcing the size cap while reading, so a file that grows
/// after the walk cannot exhaust memory), reject binaries, then `prepare` it,
/// reporting each step as parse thread `k`.
fn read_and_prepare(
    store: &dyn Store,
    o: &DirOpts,
    cfg: &encoding_config::EncodingConfig,
    known: &graph_store::FingerprintSnapshot,
    item: &Item,
    board: &Board,
    k: usize,
) -> Result<Outcome> {
    let (rel, path) = match item {
        Item::File(rel, path, _) => (rel, path),
        Item::Skip {
            reason,
            what,
            unreadable,
        } => {
            return Ok(Outcome::Skip {
                reason,
                what: what.clone(),
                unreadable: *unreadable,
            })
        }
    };
    let skip = |reason, unreadable| {
        Ok(Outcome::Skip {
            reason,
            what: rel.clone(),
            unreadable,
        })
    };
    // The walk already skipped over-limit files; a file that grew since is
    // caught here from fresh metadata, before anything of it is read.
    if let Ok(m) = std::fs::metadata(path) {
        if let Some(reason) = size_skip_reason(m.len(), o.max_file_size) {
            return skip(reason, false);
        }
    }
    let mut bytes = Vec::new();
    let read = board.parse.busy(k, "reading", rel, || {
        std::fs::File::open(path).and_then(|f| {
            f.take(read_cap(o.max_file_size).saturating_add(1))
                .read_to_end(&mut bytes)
        })
    });
    if read.is_err() {
        return skip("unreadable", true);
    }
    // ... and one that grew between the check and the read.
    if let Some(reason) = size_skip_reason(bytes.len() as u64, o.max_file_size) {
        return skip(reason, false);
    }
    // ADR 0007 C8: the hint is resolved here, on the client (--encoding,
    // then the first matching .memory-graph.toml glob), and sent with the
    // file; C5: the store's own binary check (a NUL, no BOM, not UTF-16).
    let hint = cfg.resolve(o.encoding, rel);
    if graph_core::encoding::is_binary_with_hint(&bytes, hint) {
        return skip("binary", false);
    }
    let file = graph_store::BatchFile {
        path: rel,
        bytes: &bytes,
        language: None,
        origin: Some(ORIGIN_DIRECTORY),
        encoding: hint,
        strict_encoding: o.strict_encoding,
    };
    let p = board
        .parse
        .busy(k, "parsing", rel, || {
            store.prepare_with(
                o.org,
                o.repo,
                &file,
                IndexOptions {
                    reindex: o.reindex,
                    ..Default::default()
                },
                known,
            )
        })
        .with_context(|| format!("database error while preparing `{rel}`"))?;
    Ok(Outcome::Prepared(rel.clone(), Box::new(p)))
}

/// `read_and_prepare` with any panic turned into a per-file failure, so one
/// bad file neither wedges nor aborts the run. Since #443 the store itself
/// contains an extractor panic (the file's slot gets
/// [`graph_store::extractor_panic_refusal`], reported by `flush_batch` with
/// the same text, as for `--server`); this net is kept for any other panic
/// while reading or preparing a file.
/// This relies on unwinding: building with `panic = "abort"` would undo #82.
/// The default panic hook still prints its one `thread ... panicked` line
/// to stderr for such a file; that is kept, as the backtrace pointer.
fn work(
    store: &dyn Store,
    o: &DirOpts,
    cfg: &encoding_config::EncodingConfig,
    known: &graph_store::FingerprintSnapshot,
    item: &Item,
    board: &Board,
    k: usize,
) -> Result<Outcome> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        read_and_prepare(store, o, cfg, known, item, board, k)
    }))
    .unwrap_or_else(|e| {
        let what = match item {
            Item::File(rel, _, _) => rel.clone(),
            Item::Skip { what, .. } => what.clone(),
        };
        let msg = graph_store::panic_message(&*e);
        Ok(Outcome::Failed(what, format!("extractor panicked: {msg}")))
    })
}

impl Tally {
    fn skipped_n(&self) -> usize {
        self.skipped.values().map(Vec::len).sum()
    }
}

/// What the committing stage collected.
#[derive(Default)]
struct Collected {
    tally: Tally,
    skipped: BTreeMap<String, Vec<String>>,
    walk_errors: bool,
}

/// Walk `o.dir` in path order and stream every entry, numbered, to `tx`.
fn walk(
    o: &DirOpts,
    board: &Board,
    tx: crossbeam_channel::Sender<(u64, Item)>,
    cancel: &AtomicBool,
) {
    let db_meta = std::fs::metadata(o.db).ok();
    let db_canon = o.db.canonicalize().ok();
    let db_name = o.db.file_name();
    let walker = dir_walker(o.dir).build();
    let dir = o.dir.display().to_string();
    board.walk.busy(0, "walking", &dir, || {
        let mut seq = 0u64;
        let mut send = |item: Item| {
            let size = match &item {
                Item::File(_, _, n) => *n,
                Item::Skip { .. } => 0,
            };
            board.found_bytes.fetch_add(size, Relaxed);
            board.found.fetch_add(1, Relaxed);
            board.walk.count(1, size);
            let ok = tx.send((seq, item)).is_ok();
            seq += 1;
            ok
        };
        for entry in walker {
            if cancel.load(Relaxed) {
                return;
            }
            let entry = match entry {
                Ok(e) => e,
                Err(err) => {
                    send(Item::Skip {
                        reason: "unreadable",
                        what: err.to_string(),
                        unreadable: true,
                    });
                    continue;
                }
            };
            if entry.depth() == 0 {
                continue;
            }
            let ft = entry.file_type();
            let rel = entry.path().strip_prefix(o.dir).unwrap_or(entry.path());
            // Stored paths are `/`-separated on every OS (#100), so a tree
            // indexed on Windows answers like one indexed on Linux.
            let skip = |reason| Item::Skip {
                reason,
                what: graph_core::normalize_path(&rel.to_string_lossy()),
                unreadable: false,
            };
            let Some(ft) = ft else { continue };
            let item = if ft.is_symlink() {
                skip("symlink")
            } else if ft.is_dir() {
                continue;
            } else if !ft.is_file() {
                skip("not a regular file")
            } else if !cfg!(windows) && rel.to_str().is_some_and(|s| s.contains('\\')) {
                // `\` is a path separator in stored paths on every OS, so a
                // Unix file named `a\b` would silently become (and collide
                // with) `a/b`: skip it, visibly.
                Item::Skip {
                    reason: "`\\` in file name (a path separator in stored paths)",
                    what: rel.to_string_lossy().into_owned(),
                    unreadable: false,
                }
            } else if let Some(rel_s) = rel.to_str().map(graph_core::normalize_path) {
                match entry.metadata() {
                    Err(_) => Item::Skip {
                        reason: "unreadable",
                        what: rel_s,
                        unreadable: true,
                    },
                    Ok(meta)
                        if is_db_file(
                            &meta,
                            entry.path(),
                            db_meta.as_ref(),
                            db_canon.as_deref(),
                            db_name,
                        ) =>
                    {
                        Item::Skip {
                            reason: "database file",
                            what: rel_s,
                            unreadable: false,
                        }
                    }
                    Ok(meta) => match size_skip_reason(meta.len(), o.max_file_size) {
                        Some(reason) => Item::Skip {
                            reason,
                            what: rel_s,
                            unreadable: false,
                        },
                        None => {
                            board.largest_file.fetch_max(meta.len(), Relaxed);
                            Item::File(rel_s, entry.into_path(), meta.len())
                        }
                    },
                }
            } else {
                skip("non-UTF-8 path")
            };
            if !send(item) {
                return;
            }
        }
    });
    board
        .walk_done
        .store(true, std::sync::atomic::Ordering::Release);
    board.walk.done(0);
}

/// One parse job's view of the ingest budget for extractor scratch (#254):
/// a reservation waits until it fits under `--memory`, unless this file is
/// the oldest still being parsed and no other scratch is held (see
/// [`dataflow::Budget::acquire_scratch`]).
struct JobScratch {
    budget: std::sync::Arc<dataflow::Budget>,
    inflight: std::sync::Arc<std::sync::Mutex<BTreeMap<u64, String>>>,
    cancel: std::sync::Arc<AtomicBool>,
    seq: u64,
}

impl graph_core::ScratchBudget for JobScratch {
    fn reserve(&self, bytes: u64) {
        let oldest = || {
            self.inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .keys()
                .next()
                .is_none_or(|&s| s >= self.seq)
        };
        self.budget.acquire_scratch(bytes, &oldest, &self.cancel);
    }
    fn release(&self, bytes: u64) {
        self.budget.release_scratch(bytes);
    }
}

/// Streams the directory through walk → admit (memory budget) → parse ×N →
/// commit (one writer, walk order). Stages never wait on each other except
/// through the byte budget: parsed files pile up in memory, up to the
/// budget, while the writer commits, and the writer commits everything that
/// is ready (in walk order) in one transaction.
fn run_pipeline(
    store: &dyn Store,
    o: &DirOpts,
    cfg: &encoding_config::EncodingConfig,
    board: &Board,
    display: &mut Display,
) -> Result<Collected> {
    let cancel_shared = std::sync::Arc::new(AtomicBool::new(false));
    let cancel: &AtomicBool = &cancel_shared;
    let finished = AtomicBool::new(false);
    let (walk_tx, walk_rx) = crossbeam_channel::unbounded::<(u64, Item)>();
    let (job_tx, job_rx) = crossbeam_channel::unbounded::<(u64, Item, u64)>();
    // (walk sequence, outcome, source bytes, heap footprint)
    let (res_tx, res_rx) = crossbeam_channel::unbounded::<(u64, Result<Outcome>, u64, u64)>();
    let inflight_shared =
        std::sync::Arc::new(std::sync::Mutex::new(BTreeMap::<u64, String>::new()));
    let inflight: &std::sync::Mutex<BTreeMap<u64, String>> = &inflight_shared;
    let admit_blocked = AtomicBool::new(false);
    // The stored fingerprints, read once before any commit of this run
    // (#172): the parse threads skip unchanged files from this snapshot and
    // never open a read transaction, so no commit's page reuse depends on
    // their timing (#158). The writer still re-checks each file. Not needed
    // with --reindex, which checks nothing.
    let known = if o.reindex {
        graph_store::FingerprintSnapshot::default()
    } else {
        store
            .fingerprint_snapshot(o.org, o.repo)
            .context("database error while reading stored fingerprints")?
    };
    std::thread::scope(|sc| {
        let (board, known) = (board, &known);
        let (cancel_shared, inflight_shared) = (&cancel_shared, &inflight_shared);
        sc.spawn(move || walk(o, board, walk_tx, cancel));
        // Admission: hold each file's bytes against the budget, in walk
        // order, before it may be read (so the writer can always progress).
        // In deterministic mode a file of any size is admitted while less
        // than one fixed batch is in flight: the pending batch (under
        // BATCH_BYTES) and this file are the "one batch plus one file" the
        // writer needs, and a file that does not fit the batch is committed
        // alone, so admission never waits on a batch that cannot close.
        let admit_blocked = &admit_blocked;
        let slack = if o.deterministic {
            BATCH_BYTES as u64
        } else {
            0
        };
        sc.spawn(move || {
            for (seq, item) in walk_rx {
                let size = match &item {
                    Item::File(_, _, n) => *n,
                    Item::Skip { .. } => 0,
                };
                admit_blocked.store(true, Relaxed);
                let ok = board.budget.acquire(size, slack, cancel);
                admit_blocked.store(false, Relaxed);
                if !ok || job_tx.send((seq, item, size)).is_err() {
                    return;
                }
            }
        });
        for k in 0..board.sizing.parse_threads {
            let (job_rx, res_tx) = (job_rx.clone(), res_tx.clone());
            let spawned = spawn_extract_scoped(sc, format!("parse-{k}"), move || {
                loop {
                    let why = if admit_blocked.load(Relaxed) {
                        "memory"
                    } else {
                        "input"
                    };
                    let next = if why == "memory" {
                        board.parse.blocked(k, "memory budget", || job_rx.recv())
                    } else {
                        board.parse.starved(k, "files to parse", || job_rx.recv())
                    };
                    let Ok((seq, item, size)) = next else { break };
                    if cancel.load(Relaxed) {
                        break;
                    }
                    if let Item::File(rel, _, _) = &item {
                        inflight
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(seq, rel.clone());
                    }
                    // The extractor's scratch (the Rust parse stack, #254)
                    // is reserved from the same budget as the bytes.
                    let scratch = std::sync::Arc::new(JobScratch {
                        budget: board.budget.clone(),
                        inflight: inflight_shared.clone(),
                        cancel: cancel_shared.clone(),
                        seq,
                    });
                    let oc = graph_core::with_scratch_budget(scratch, || {
                        work(store, o, cfg, known, &item, board, k)
                    });
                    let mut fp = 0;
                    if let Ok(Outcome::Prepared(_, p)) = &oc {
                        board.parse.count(1, size);
                        fp = p.memory_footprint() as u64;
                        board.footprint.fetch_add(fp, Relaxed);
                        board.prepared_bytes.fetch_add(size, Relaxed);
                    }
                    inflight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&seq);
                    if res_tx.send((seq, oc, size, fp)).is_err() {
                        break;
                    }
                }
                board.parse.done(k);
            });
            if let Err(e) = spawned {
                // Stop the walk, admission and already-started parse threads
                // (all of them check `cancel`) so the scope can join them.
                cancel.store(true, Relaxed);
                return Err(e).context("could not start a parse thread");
            }
        }
        drop((job_rx, res_tx));
        let finished = &finished;
        // Sampler + display: every 250 ms re-read the machine's memory and
        // move the budget (unless `--memory` fixed it) and re-read the disk;
        // redraw every 125 ms.
        sc.spawn(move || {
            let mut policy = board.sizing.policy.clone();
            let dynamic = matches!(policy.spec, sysinfo::MemorySpec::Fraction(_));
            let disk_policy = DiskPolicy {
                min_free: o.min_free_disk,
                enforce: o.disk_check,
            };
            let probe: DiskProbe = o
                .disk_probe
                .clone()
                .unwrap_or_else(|| std::sync::Arc::new(diskinfo::sample_disk));
            let mut tick = 0u32;
            while !finished.load(Relaxed) {
                if tick.is_multiple_of(2) {
                    let sample = probe(o.db);
                    let db_len = std::fs::metadata(o.db).map_or(0, |m| m.len());
                    // Size the next group to what fits on the volume (at the
                    // ratio measured so far), unless batches are fixed.
                    if let Some(s) = &sample {
                        if o.disk_check && !o.deterministic {
                            let min_free = o.min_free_disk.resolve(Some(s.total));
                            let ratio = f64::from_bits(board.disk_ratio.load(Relaxed));
                            board
                                .disk_group_cap
                                .store(diskinfo::group_fit(s.available, min_free, ratio), Relaxed);
                        }
                    }
                    // `walk_done` first: it publishes the final `found_bytes`.
                    let walk_done = board.walk_done.load(std::sync::atomic::Ordering::Acquire);
                    let d = disk_policy.decide(
                        sample.as_ref(),
                        DiskInputs {
                            db_len,
                            db_len_start: board.db_len_start.load(Relaxed),
                            found_bytes: board.found_bytes.load(Relaxed),
                            handled_bytes: board.handled_bytes.load(Relaxed),
                            unchanged_bytes: board.unchanged_bytes.load(Relaxed),
                            walk_done,
                            group_bytes: if o.deterministic {
                                // One fixed batch plus the largest file seen:
                                // a file that does not fit is a batch alone.
                                BATCH_BYTES as u64 + board.largest_file.load(Relaxed)
                            } else {
                                group_cap(board, o)
                            },
                        },
                    );
                    *board.disk.lock().unwrap_or_else(|e| e.into_inner()) = sample;
                    board.db_len.store(db_len, Relaxed);
                    board.disk_projected.store(d.projected_final, Relaxed);
                    board.disk_ratio.store(d.ratio.to_bits(), Relaxed);
                    board.disk_min_free.store(d.min_free, Relaxed);
                    if let Some(why) = d.stop {
                        let mut stop = board.disk_stop.lock().unwrap_or_else(|e| e.into_inner());
                        if stop.is_none() {
                            *stop = Some(why);
                            // Stop admitting and parsing; the writer commits
                            // what is pending and reports.
                            cancel.store(true, Relaxed);
                            board.budget.wake_all();
                        }
                    }
                }
                if dynamic && tick.is_multiple_of(2) {
                    // A probe that fails mid-run keeps the last good sample
                    // (the budget does not fall back to 512M because one
                    // read of /proc raced a cgroup change) and records why.
                    let probed = sysinfo::sample_memory();
                    let m = {
                        let mut mem = board.memory.lock().unwrap_or_else(|e| e.into_inner());
                        match probed {
                            Ok(m) => *mem = (Some(m), None),
                            Err(e) => mem.1 = Some(e),
                        }
                        mem.0
                    };
                    let held = board.budget.used();
                    let prepared = board.prepared_bytes.load(Relaxed);
                    let fp = board.footprint.load(Relaxed);
                    if let Some(d) = policy.update_measured(m.as_ref(), held, prepared, fp) {
                        board.budget.set_cap(d.cap, &d.reason, d.under_pressure);
                    }
                    board.expansion.store(policy.expansion.to_bits(), Relaxed);
                }
                tick = tick.wrapping_add(1);
                if !display.is_hidden() {
                    display.draw(&board.view());
                }
                std::thread::sleep(std::time::Duration::from_millis(125));
            }
            display.finish();
        });
        let r = commit_all(store, o, board, res_rx, inflight);
        // Stop every stage (after its current file) and wake budget waiters.
        cancel.store(true, Relaxed);
        board.budget.wake_all();
        finished.store(true, Relaxed);
        r
    })
}

/// The single writer: takes outcomes in walk order and commits them. By
/// default each transaction takes everything that is ready (group commit),
/// so a slow disk gets bigger transactions and a fast one smaller, with no
/// fixed batch size; `deterministic` keeps the fixed batches instead.
fn commit_all(
    store: &dyn Store,
    o: &DirOpts,
    board: &Board,
    res_rx: crossbeam_channel::Receiver<(u64, Result<Outcome>, u64, u64)>,
    inflight: &std::sync::Mutex<BTreeMap<u64, String>>,
) -> Result<Collected> {
    let mut c = Collected::default();
    let mut buf: BTreeMap<u64, (Result<Outcome>, u64, u64)> = BTreeMap::new();
    let mut next = 0u64;
    let mut pending: Vec<(String, PreparedFile)> = Vec::new();
    let (mut pending_bytes, mut held, mut held_fp, mut held_prepared) = (0u64, 0u64, 0u64, 0u64);
    let mut recorded = false;
    loop {
        let group_cap = group_cap(board, o);
        // Take everything that has arrived.
        for (seq, oc, size, fp) in res_rx.try_iter() {
            buf.insert(seq, (oc, size, fp));
        }
        // The disk guard asked to stop: store what is ready and report.
        let stop = board
            .disk_stop
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(why) = stop {
            // What was committed stays. A partial fixed batch (only
            // `--deterministic` leaves one pending here; the adaptive mode
            // flushes every pass) is stored too, bounded by the group cap so
            // it cannot fill the disk by itself. Everything else parsed so
            // far is abandoned and re-parsed on the rerun; the budget and
            // footprint those files hold die with the scope.
            if !pending.is_empty() {
                let n = pending.len();
                let (unchanged, commits) =
                    board
                        .commit
                        .busy(0, "committing", &format!("last {n} files"), || {
                            flush_batch(
                                store,
                                o,
                                &mut pending,
                                &mut c.tally,
                                board.remote.as_ref(),
                                false,
                            )
                        })?;
                board.unchanged_bytes.fetch_add(unchanged, Relaxed);
                board.txns.fetch_add(commits, Relaxed);
            }
            board.budget.release(held);
            board.footprint.fetch_sub(held_fp, Relaxed);
            board.prepared_bytes.fetch_sub(held_prepared, Relaxed);
            board.commit.done(0);
            bail!(
                "stopped before the disk filled: {why}; {} files stored in {} transactions; free space and rerun to resume (stored files are skipped)",
                c.tally.files,
                board.txns.load(Relaxed)
            );
        }
        // Deterministic: a file that would push the fixed batch past its
        // byte limit closes the batch first and starts the next one (alone,
        // if it is larger than a batch). A pure function of the files'
        // sizes in walk order, so the file stays reproducible.
        let overflows = |pending_bytes: u64, pending_n: usize, oc: &Result<Outcome>| {
            o.deterministic
                && pending_n > 0
                && matches!(oc, Ok(Outcome::Prepared(_, p)) if pending_bytes + p.bytes_len() as u64 > BATCH_BYTES as u64)
        };
        while let Some((oc, size, fp)) = buf.remove(&next) {
            if overflows(pending_bytes, pending.len(), &oc) {
                buf.insert(next, (oc, size, fp));
                break;
            }
            next += 1;
            held_fp += fp;
            match oc? {
                Outcome::Skip {
                    reason,
                    what,
                    unreadable,
                } => {
                    // Nothing of it is kept: give its walk-time bytes back
                    // now. Held until the batch flushed, a large file skipped
                    // at read time (a binary) would pin the budget while a
                    // small deterministic batch waits for the next file,
                    // which admission could then never let through.
                    board.budget.release(size);
                    board.handled_bytes.fetch_add(size, Relaxed);
                    c.walk_errors |= unreadable;
                    c.skipped.entry(reason.into()).or_default().push(what);
                    board.skipped.fetch_add(1, Relaxed);
                    board.handled.fetch_add(1, Relaxed);
                }
                Outcome::Failed(what, why) => {
                    board.budget.release(size);
                    board.handled_bytes.fetch_add(size, Relaxed);
                    c.tally.failed.push((what, why));
                    board.failed.fetch_add(1, Relaxed);
                    board.handled.fetch_add(1, Relaxed);
                }
                Outcome::Prepared(rel, p) => {
                    // Hold what was read, at most what admission charged; a
                    // file that shrank since the walk gives the rest back.
                    let len = (p.bytes_len() as u64).min(size);
                    if size > len {
                        board.budget.release(size - len);
                        board.handled_bytes.fetch_add(size - len, Relaxed);
                    }
                    held += len;
                    held_prepared += len;
                    pending_bytes += p.bytes_len() as u64;
                    pending.push((rel, *p));
                }
            }
            let full = if o.deterministic {
                pending.len() >= BATCH_FILES || pending_bytes >= BATCH_BYTES as u64
            } else {
                pending_bytes >= group_cap
            };
            if full {
                break;
            }
        }
        let all_in = board.walk_done.load(std::sync::atomic::Ordering::Acquire)
            && next == board.found.load(Relaxed);
        let batch_full = if o.deterministic {
            pending.len() >= BATCH_FILES
                || pending_bytes >= BATCH_BYTES as u64
                || buf
                    .get(&next)
                    .is_some_and(|(oc, _, _)| overflows(pending_bytes, pending.len(), oc))
        } else {
            !pending.is_empty()
        };
        if batch_full || (all_in && !pending.is_empty()) {
            let n = pending.len();
            let (skipped0, failed0) = (c.tally.skipped_n(), c.tally.failed.len());
            let txn = board.txns.load(Relaxed) + 1;
            let label = format!(
                "{} {txn}: {n} files ({:.1} MB)",
                if board.remote.is_some() {
                    "batch"
                } else {
                    "txn"
                },
                pending_bytes as f64 / 1048576.0
            );
            let t0 = std::time::Instant::now();
            // ADR 0015: the flush that takes the walk's last file is the
            // run's last, and records it.
            let last = all_in;
            recorded |= last;
            let (unchanged, commits) = board.commit.busy(0, "committing", &label, || {
                flush_batch(
                    store,
                    o,
                    &mut pending,
                    &mut c.tally,
                    board.remote.as_ref(),
                    last,
                )
            })?;
            board.unchanged_bytes.fetch_add(unchanged, Relaxed);
            board.txns.fetch_add(commits, Relaxed);
            board
                .last_txn
                .store(t0.elapsed().as_millis() as u64, Relaxed);
            let (sk, fa) = (
                c.tally.skipped_n() - skipped0,
                c.tally.failed.len() - failed0,
            );
            board.commit.count((n - sk - fa) as u64, pending_bytes);
            board.skipped.fetch_add(sk as u64, Relaxed);
            board.failed.fetch_add(fa as u64, Relaxed);
            board.handled.fetch_add(n as u64, Relaxed);
            pending_bytes = 0;
        }
        if pending.is_empty() {
            board.handled_bytes.fetch_add(held, Relaxed);
            board.budget.release(held);
            board.footprint.fetch_sub(held_fp, Relaxed);
            board.prepared_bytes.fetch_sub(held_prepared, Relaxed);
            (held, held_fp, held_prepared) = (0, 0, 0);
        }
        if all_in && pending.is_empty() && buf.is_empty() {
            // A stop that landed during the last commit lost nothing, but
            // the run must not report success with a stop recorded.
            if let Some(why) = board
                .disk_stop
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                board.commit.done(0);
                bail!(
                    "stopped before the disk filled: {why}; {} files stored in {} transactions; free space and rerun to resume (stored files are skipped)",
                    c.tally.files,
                    board.txns.load(Relaxed)
                );
            }
            // No flush took the last file (it was skipped, or there were
            // no files): record the run with a call of its own (ADR 0015).
            if !recorded {
                store
                    .index_prepared_counted(
                        o.org,
                        o.repo,
                        Vec::new(),
                        IndexOptions {
                            reindex: o.reindex,
                            indexed: o.indexed_run(true),
                            ..Default::default()
                        },
                    )
                    .context("database error while recording the indexed revision")?;
            }
            board.commit.done(0);
            return Ok(c);
        }
        if buf.contains_key(&next) {
            continue;
        }
        // Wait for the next file in walk order.
        let on = inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&next)
            .cloned()
            .unwrap_or_else(|| {
                if board.walk_done.load(std::sync::atomic::Ordering::Acquire) {
                    "parsed files".into()
                } else {
                    "the walk".into()
                }
            });
        match board.commit.starved(0, on, || {
            res_rx.recv_timeout(std::time::Duration::from_millis(50))
        }) {
            Ok((seq, oc, size, fp)) => {
                buf.insert(seq, (oc, size, fp));
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                if !(board.walk_done.load(std::sync::atomic::Ordering::Acquire)
                    && next == board.found.load(Relaxed))
                {
                    bail!("indexing workers stopped unexpectedly");
                }
            }
        }
    }
}

/// A thread builder for threads that run extractors: named, with
/// [`graph_core::EXTRACT_STACK_BYTES`] of stack instead of the 2 MiB
/// default, which `syn` overflows on deeply nested sources (#245).
pub fn extract_thread(name: impl Into<String>) -> std::thread::Builder {
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(graph_core::EXTRACT_STACK_BYTES)
}

/// Spawn `f` as a scoped [`extract_thread`].
pub fn spawn_extract_scoped<'scope, 'env, F, T>(
    sc: &'scope std::thread::Scope<'scope, 'env>,
    name: impl Into<String>,
    f: F,
) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>>
where
    F: FnOnce() -> T + Send + 'scope,
    T: Send + 'scope,
{
    extract_thread(name).spawn_scoped(sc, f)
}

/// Index every text file under `dir`. Paths are stored relative to `dir`.
/// Per-file problems are counted as skips; only database failures abort.
///
/// The directory streams through walk → parse (one thread per spare CPU) →
/// commit (one writer, walk order), bounded by a memory budget sized from
/// the machine; a live view on stderr shows what every stage is doing.
///
/// Returns how many files replaced a stored copy (#90: only those leave
/// old pages behind for `--compact` to reclaim).
pub fn index_dir(
    o: DirOpts,
    open: impl FnOnce(&std::path::Path) -> Result<Box<dyn Store>>,
    out: &mut dyn Write,
) -> Result<usize> {
    use std::io::IsTerminal;
    let show = o
        .progress
        .unwrap_or_else(|| !o.json && std::io::stderr().is_terminal());
    let mut display = if show {
        Display::stderr()
    } else {
        Display::hidden()
    };
    index_dir_with(o, open, out, &mut display)
}

/// `index_dir` drawing on a caller-supplied `display`.
pub fn index_dir_with(
    mut o: DirOpts,
    open: impl FnOnce(&std::path::Path) -> Result<Box<dyn Store>>,
    out: &mut dyn Write,
    display: &mut Display,
) -> Result<usize> {
    if o.org.is_empty() || o.repo.is_empty() {
        bail!("--org and --repo must not be empty");
    }
    if !o.dir.is_dir() {
        bail!("`{}` is not a directory", o.dir.display());
    }
    let remote = o.remote.take();
    if remote.is_some() {
        // No local database: nothing to probe, and the server answers a
        // full disk with a typed error instead.
        o.disk_check = false;
        o.disk_probe = Some(std::sync::Arc::new(|_: &std::path::Path| None));
    }
    if remote.is_none() && o.db.is_dir() {
        bail!(
            "--db `{}` is a directory; give a database file path",
            o.db.display()
        );
    }
    if o.deterministic && o.chunk_bytes < BATCH_BYTES as u64 {
        bail!(
            "--deterministic needs --chunk-bytes of at least {} (one fixed batch), got {}; raise --chunk-bytes",
            BATCH_BYTES,
            o.chunk_bytes
        );
    }
    // A fixed batch is held until it commits, so a smaller fixed budget
    // would be silently raised to one batch (#88): say so instead.
    if let (true, Some(sysinfo::MemorySpec::Fixed(bytes))) = (o.deterministic, o.memory) {
        if bytes < BATCH_BYTES as u64 {
            let from_env = std::env::var("MEMORY_GRAPH_MEMORY")
                .ok()
                .and_then(|v| sysinfo::parse_memory_spec(&v).ok())
                == o.memory;
            bail!(
                "--deterministic needs --memory of at least 32M (one fixed batch is held in memory until it commits), got {}{}; raise it or drop --deterministic",
                human_size(bytes),
                if from_env {
                    " (from MEMORY_GRAPH_MEMORY)"
                } else {
                    ""
                }
            );
        }
    }
    // Pre-flight: refuse when the volume is already below the reserve.
    let probe: DiskProbe = o
        .disk_probe
        .clone()
        .unwrap_or_else(|| std::sync::Arc::new(diskinfo::sample_disk));
    if let Some(s) = probe(o.db) {
        let min_free = o.min_free_disk.resolve(Some(s.total));
        if o.disk_check && s.available < min_free {
            bail!(
                "refusing to index: only {} free on the database's volume (keeping {}); free space, lower --min-free-disk, or pass --no-disk-check",
                diskinfo::mb(s.available),
                diskinfo::mb(min_free)
            );
        }
    }
    // Read before the store is opened, so a bad config writes nothing.
    let cfg = encoding_config::EncodingConfig::load(o.dir)?;
    let start = std::time::Instant::now();
    let store = open(o.db)?;
    check_extractor_gaps(&*store, o.org, o.repo, o.force)?;
    let trace: Option<&'static Trace> = o.trace.map(|_| &*Box::leak(Box::new(Trace::new())));
    // A fixed batch holds its files' bytes until it commits, so in
    // deterministic mode the budget must always fit one whole batch; the
    // file that closes it is admitted on top (admission slack, below).
    let floor = index_budget_floor(o.deterministic);
    let sizing =
        sysinfo::Sizing::detect_with_page_cache(o.jobs, o.memory, floor, o.page_cache_bytes);
    let mut board = Board::new(&format!("{}/{}", o.org, o.repo), sizing, trace);
    if let Some(r) = remote {
        board.set_remote(r);
    }
    let board = board;
    board.disk_check.store(o.disk_check, Relaxed);
    board
        .db_len_start
        .store(std::fs::metadata(o.db).map_or(0, |m| m.len()), Relaxed);
    let run = run_pipeline(&*store, &o, &cfg, &board, display);
    let view = board.view();
    if let (Some(path), Some(t)) = (o.trace, trace) {
        t.write(path)
            .with_context(|| format!("cannot write trace `{}`", path.display()))?;
    }
    if o.stats && !o.json {
        eprint!("{}", view.stats_table());
    }
    let Collected {
        tally,
        mut skipped,
        walk_errors,
    } = run?;
    let Tally {
        files,
        unchanged,
        replaced,
        symbols,
        tokens,
        by_lang,
        seen,
        skipped: batch_skipped,
        mut failed,
        mut degraded,
        transcoded,
        lossy,
    } = tally;
    if o.stats && !o.json {
        eprintln!("encodings: transcoded={transcoded} lossy={lossy}");
    }
    // Span failures are recorded at their batch's flush, panics as they
    // arrive; sort so the report does not depend on batching (paths are
    // unique within a run).
    failed.sort();
    degraded.sort();
    for (r, v) in batch_skipped {
        skipped.entry(r).or_default().extend(v);
    }
    let mut pruned = Vec::new();
    if o.prune {
        if walk_errors {
            eprintln!("warning: --prune skipped because some paths could not be read");
        } else if !failed.is_empty() {
            eprintln!("warning: --prune skipped because some files failed to index");
        } else {
            if files == 0 && !o.force {
                let would = store.prune_files(o.org, o.repo, &seen, true)?;
                if !would.is_empty() {
                    bail!(
                        "--prune refused: no files were indexed but {}/{} has {} directory-indexed file(s) that would be removed; check `{}` or pass --force",
                        o.org,
                        o.repo,
                        would.len(),
                        o.dir.display()
                    );
                }
            }
            pruned = store.prune_files(o.org, o.repo, &seen, false)?;
        }
    }
    let ms = start.elapsed().as_millis();
    let skipped_n: usize = skipped.values().map(Vec::len).sum();
    if o.json {
        let summary = serde_json::json!({
            "org": o.org, "repo": o.repo, "files": files, "unchanged": unchanged, "symbols": symbols, "tokens": tokens,
            "languages": by_lang, "skipped": skipped_n, "skipped_by_reason": skipped,
            "pruned": pruned, "elapsed_ms": ms,
            "failed": failed.len(),
            "failed_files": failed.iter().map(|(p, r)| serde_json::json!({"path": p, "reason": r})).collect::<Vec<_>>(),
            "degraded": degraded.len(),
            "degraded_files": degraded.iter().map(|(p, w)| serde_json::json!({"path": p, "warning": w})).collect::<Vec<_>>(),
        });
        let mut summary = summary;
        if let Some(r) = &view.remote {
            // `--server`: whether the connected node forwarded the writes
            // to the leader (it is a follower).
            summary["forwarded_to_leader"] = r.forwarded_to_leader.into();
        }
        if o.stats {
            summary["stats"] = view.stats_json();
            summary["stats"]["transcoded"] = transcoded.into();
            summary["stats"]["lossy"] = lossy.into();
        }
        out!(out, "{}", serde_json::to_string(&summary)?);
    } else {
        out!(out,
            "indexed {}/{}: files={files} unchanged={unchanged} symbols={symbols} tokens={tokens} skipped={skipped_n} failed={} pruned={} elapsed={ms}ms",
            o.org, o.repo, failed.len(), pruned.len()
        );
        for (l, n) in &by_lang {
            out!(out, "  {l}: {n}");
        }
        if !pruned.is_empty() {
            out!(out, "  pruned:");
            for p in pruned.iter().take(20) {
                out!(out, "    {p}");
            }
            if pruned.len() > 20 {
                out!(
                    out,
                    "    ... and {} more (use --json for all)",
                    pruned.len() - 20
                );
            }
        }
        for (r, v) in &skipped {
            out!(out, "  skipped ({r}): {}", v.len());
            for p in v.iter().take(20) {
                out!(out, "    {p}");
            }
            if v.len() > 20 {
                out!(
                    out,
                    "    ... and {} more (use --json for all)",
                    v.len() - 20
                );
            }
        }
        for (p, w) in &degraded {
            out!(out, "  warning: {p}: {w}");
        }
        for (p, r) in &failed {
            out!(out, "  failed: {p}: {r}");
        }
    }
    // Only a run that replaced stored files leaves the old pages behind.
    if wants_compact_hint(o.reindex, o.compact, replaced, failed.len()) {
        compact_hint(&*store);
    }
    if !failed.is_empty() {
        bail!(
            "{} file(s) failed to index (all other files were stored)",
            failed.len()
        );
    }
    Ok(replaced)
}

#[cfg(test)]
mod hygiene_tests {
    use super::compact_hint_text;
    use graph_store::SpaceUsage;

    #[test]
    fn compact_hint_is_wanted_unless_compact_will_run() {
        use super::wants_compact_hint as w;
        // Not a reindex, or nothing replaced: no old pages.
        assert!(!w(false, false, 5, 0));
        assert!(!w(true, false, 0, 0));
        assert!(!w(true, true, 0, 3));
        // A replacing reindex hints, unless --compact will reclaim.
        assert!(w(true, false, 5, 0));
        assert!(w(true, false, 5, 2));
        assert!(!w(true, true, 5, 0));
        // --compact with failed files: the run errors before compacting,
        // so the hint must still be printed.
        assert!(w(true, true, 5, 2));
    }

    #[test]
    fn compact_hint_fires_at_two_and_a_half_times_live() {
        let u = |file_bytes, live_bytes| SpaceUsage {
            file_bytes,
            live_bytes,
        };
        // A fresh or compacted file's ~1.65x never hints.
        assert_eq!(compact_hint_text(u(165, 100)), None);
        assert_eq!(compact_hint_text(u(249, 100)), None);
        let h = compact_hint_text(u(250, 100)).unwrap();
        assert!(h.contains("vacuum --compact") && h.contains("2.5x"), "{h}");
        assert!(compact_hint_text(u(64 << 20, 16 << 20))
            .unwrap()
            .contains("64M"));
        // Nothing measured: no hint rather than a division by zero.
        assert_eq!(compact_hint_text(u(100, 0)), None);
    }

    /// #349: the decision line names the estimate, the threshold and how to
    /// force; a run keeps the `compact: X bytes -> Y bytes` line; an older
    /// server's stats (no estimate) print the sizes only.
    #[test]
    fn compact_report_names_the_decision() {
        use super::{FORCE_HINT_OTHER, FORCE_HINT_VACUUM};
        use graph_store::CompactStats;
        let compact_report = |c: &CompactStats| super::compact_report(c, FORCE_HINT_VACUUM);
        let skipped = CompactStats {
            before_bytes: 1000,
            after_bytes: 1000,
            skipped: true,
            live_bytes: 900,
            estimated_reclaim_bytes: 50,
            min_reclaim_percent: 15,
            ..CompactStats::default()
        };
        assert_eq!(
            compact_report(&skipped),
            vec!["compact: skipped, estimated reclaim 50 bytes (5%) of 1000 bytes is below the 15% threshold (--compact-min-reclaim); pass --force-compact to compact anyway"]
        );
        assert!(super::compact_report(&skipped, FORCE_HINT_OTHER)[0]
            .ends_with("; run `memory-graph vacuum --compact --force-compact` to compact anyway"));
        let ran = CompactStats {
            after_bytes: 400,
            skipped: false,
            estimated_reclaim_bytes: 500,
            ..skipped
        };
        assert_eq!(
            compact_report(&ran),
            vec![
                "compact: running, estimated reclaim 500 bytes (50%) of 1000 bytes, at least the 15% threshold (--compact-min-reclaim)",
                "compact: 1000 bytes -> 400 bytes"
            ]
        );
        let forced = CompactStats {
            forced: true,
            ..skipped
        };
        let forced = CompactStats {
            skipped: false,
            ..forced
        };
        assert!(compact_report(&forced)[0].ends_with(", forced"));
        let old = CompactStats {
            before_bytes: 10,
            after_bytes: 5,
            ..CompactStats::default()
        };
        assert_eq!(compact_report(&old), vec!["compact: 10 bytes -> 5 bytes"]);
    }

    /// #74 with the shipped registry: a database indexed with the Rust
    /// extractor, opened by a build without it (an empty registry stands in
    /// for `--no-default-features`), reports the gap by language and stored
    /// extractor version; the full build reports none.
    #[cfg(feature = "lang-rust")]
    #[test]
    fn a_build_without_an_extractor_reports_the_gap() {
        use graph_core::Extractor;
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("g.redb");
        let full = graph_store::open_store(&db, super::shipped_extractors()).unwrap();
        full.index_bytes("o", "r", "lib.rs", b"fn main() {}\n", None)
            .unwrap();
        assert!(full.extractor_gaps(None, None).unwrap().is_empty());
        let rust_version = graph_lang_rust::RustExtractor.version();
        drop(full);
        let bare = graph_store::open_store(&db, vec![]).unwrap();
        let gaps = bare.extractor_gaps(Some("o"), Some("r")).unwrap();
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert_eq!(
            (gaps[0].language.as_str(), gaps[0].stored_version.as_str()),
            ("rust", rust_version.as_str())
        );
        assert!(gaps[0].to_string().contains(&rust_version));
    }
}

#[cfg(test)]
mod size_tests {
    use super::{read_cap, size_skip_reason, TOO_LARGE_FOR_SPANS};

    const SPAN_CAP: u64 = graph_store::MAX_SOURCE_BYTES as u64;

    #[test]
    fn no_limit_by_default_except_the_span_cap() {
        assert_eq!(size_skip_reason(0, None), None);
        assert_eq!(size_skip_reason(1 << 30, None), None);
        assert_eq!(size_skip_reason(SPAN_CAP, None), None);
        assert_eq!(
            size_skip_reason(SPAN_CAP + 1, None),
            Some(TOO_LARGE_FOR_SPANS)
        );
    }

    #[test]
    fn user_cap_applies_below_the_span_cap() {
        assert_eq!(size_skip_reason(5, Some(5)), None);
        assert_eq!(size_skip_reason(6, Some(5)), Some("too large"));
        // A user cap above the span cap changes nothing.
        assert_eq!(size_skip_reason(SPAN_CAP, Some(u64::MAX)), None);
        assert_eq!(
            size_skip_reason(SPAN_CAP + 1, Some(u64::MAX)),
            Some(TOO_LARGE_FOR_SPANS)
        );
        assert_eq!(read_cap(None), SPAN_CAP);
        assert_eq!(read_cap(Some(5)), 5);
        assert_eq!(read_cap(Some(u64::MAX)), SPAN_CAP);
    }
}
