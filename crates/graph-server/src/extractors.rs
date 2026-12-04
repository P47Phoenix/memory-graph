//! Extractors shared between a store and its reopenings, and the extractor
//! version set hash (ADR 0004 D5).
//!
//! `Registry::register` takes a `Box<dyn Extractor>` and a `Box` is not
//! `Clone`, but a server reopens its store (compact, snapshot install, a
//! test server restart) with the same extractors, so it keeps them as
//! `Arc<dyn Extractor>` and registers a [`SharedExtractor`] that delegates.
use graph_core::{Extraction, Extractor};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// An `Extractor` that delegates to a shared one.
pub struct SharedExtractor(pub Arc<dyn Extractor>);

impl Extractor for SharedExtractor {
    fn language(&self) -> &str {
        self.0.language()
    }
    fn extract(&self, source: &str) -> Extraction {
        self.0.extract(source)
    }
    fn extract_noted(&self, source: &str) -> (Extraction, Option<String>) {
        self.0.extract_noted(source)
    }
    fn version(&self) -> String {
        self.0.version()
    }
    fn extensions(&self) -> &[&str] {
        self.0.extensions()
    }
}

/// `Box<dyn Extractor>` -> `Arc<dyn Extractor>`.
pub fn share(extractors: Vec<Box<dyn Extractor>>) -> Vec<Arc<dyn Extractor>> {
    extractors.into_iter().map(Arc::from).collect()
}

/// Register shared extractors on a store.
pub fn register_all(store: &mut graph_store::V2Store, extractors: &[Arc<dyn Extractor>]) {
    for e in extractors {
        store.register(Box::new(SharedExtractor(Arc::clone(e))));
    }
}

/// SHA-256 (hex) over the sorted `language\0version\0ext,ext...` lines of
/// the extractor set, plus the store format, fingerprint, tokenizer and
/// source decoder versions: two nodes with the same hash decode and extract
/// identically, so their stores stay query-identical (ADR 0004 D5, ADR 0007
/// C10), plus [`LOG_COMMANDS_VERSION`]: two nodes with the same hash also
/// apply the same set of Raft log commands. Order-independent.
pub fn extractors_hash(extractors: &[Arc<dyn Extractor>]) -> String {
    hash_with(
        extractors,
        graph_core::encoding::DECODER_VERSION,
        LOG_COMMANDS_VERSION,
    )
}

/// The version of the set of `LogCommand`s this binary applies. Bump it
/// whenever a command is added: it is part of [`extractors_hash`], which
/// every peer Raft RPC (AppendEntries included), join and snapshot install
/// compare, so a node that could not apply a command (it would refuse the
/// entry and keep what the others changed) is refused instead of
/// replicating. 2: `LogCommand.Delete` (issue #323). 3: the admission-time
/// repo list of an org-wide `Delete` (ADR 0013 D6): a node that ignored it
/// would delete the whole org where the others keep a repo created after
/// admission. 4: `IndexChunk.revision` / `last` (ADR 0015): a node that
/// dropped them would never record a run's indexed revision.
pub const LOG_COMMANDS_VERSION: u32 = 4;

fn hash_with(extractors: &[Arc<dyn Extractor>], decoder_version: u32, log_commands: u32) -> String {
    let mut lines: Vec<String> = extractors
        .iter()
        .map(|e| {
            let mut ext: Vec<&str> = e.extensions().to_vec();
            ext.sort_unstable();
            format!("{}\0{}\0{}", e.language(), e.version(), ext.join(","))
        })
        .collect();
    lines.sort_unstable();
    let mut h = Sha256::new();
    h.update(format!(
        "format={}\0fingerprint={}\0tokenizer={}\0decoder={decoder_version}\0log_commands={log_commands}\n",
        graph_store::SCHEMA_VERSION,
        graph_store::FINGERPRINT_FORMAT_VERSION,
        graph_core::tokenizer::TOKENIZER_VERSION
    ));
    for l in lines {
        h.update(l);
        h.update(b"\n");
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Toy(&'static str, &'static str);
    impl Extractor for Toy {
        fn language(&self) -> &str {
            self.0
        }
        fn extract(&self, _: &str) -> Extraction {
            Extraction::default()
        }
        fn version(&self) -> String {
            self.1.into()
        }
    }

    #[test]
    fn hash_is_order_independent_and_version_sensitive() {
        let a: Vec<Arc<dyn Extractor>> = vec![Arc::new(Toy("a", "1")), Arc::new(Toy("b", "1"))];
        let b: Vec<Arc<dyn Extractor>> = vec![Arc::new(Toy("b", "1")), Arc::new(Toy("a", "1"))];
        let c: Vec<Arc<dyn Extractor>> = vec![Arc::new(Toy("a", "2")), Arc::new(Toy("b", "1"))];
        assert_eq!(extractors_hash(&a), extractors_hash(&b));
        assert_ne!(extractors_hash(&a), extractors_hash(&c));
        assert_ne!(extractors_hash(&a), extractors_hash(&[]));
        assert_eq!(extractors_hash(&a).len(), 64);
    }

    #[test]
    fn hash_includes_the_decoder_version() {
        // ADR 0007 C10: nodes that would decode differently refuse to share
        // a cluster.
        let a: Vec<Arc<dyn Extractor>> = vec![Arc::new(Toy("a", "1"))];
        let now = graph_core::encoding::DECODER_VERSION;
        let log = LOG_COMMANDS_VERSION;
        assert_eq!(extractors_hash(&a), hash_with(&a, now, log));
        assert_ne!(hash_with(&a, now, log), hash_with(&a, now + 1, log));
    }

    #[test]
    fn hash_includes_the_log_command_set() {
        // Issue #323: a binary without `LogCommand.Delete` (log commands 1)
        // gets another hash, so its peers refuse it.
        let a: Vec<Arc<dyn Extractor>> = vec![Arc::new(Toy("a", "1"))];
        let now = graph_core::encoding::DECODER_VERSION;
        // ADR 0013 D6: the org-wide delete's repo list (log commands 3).
        // ADR 0015: IndexChunk.revision / last (log commands 4).
        assert_eq!(LOG_COMMANDS_VERSION, 4);
        assert_ne!(hash_with(&a, now, 4), hash_with(&a, now, 3));
        assert_ne!(hash_with(&a, now, 2), hash_with(&a, now, 1));
        assert_ne!(hash_with(&a, now, 3), hash_with(&a, now, 2));
    }
}
