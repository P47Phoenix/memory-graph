//! Groovy and Gradle extractors (skeleton).
use graph_core::tokenizer::{tokenize_with, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor};

/// `.groovy` and `.gvy` files, language `groovy`.
pub struct GroovyExtractor;

/// `.gradle` build scripts, language `gradle`.
pub struct GradleExtractor;

fn extract(source: &str) -> Extraction {
    Extraction {
        symbols: Vec::new(),
        tokens: tokenize_with(source, TokenizerOptions::DEFAULT),
        has_errors: false,
    }
}

impl Extractor for GroovyExtractor {
    fn language(&self) -> &str {
        "groovy"
    }

    fn extensions(&self) -> &[&str] {
        &["groovy", "gvy"]
    }

    fn version(&self) -> String {
        format!("groovy-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        extract(source)
    }
}

impl Extractor for GradleExtractor {
    fn language(&self) -> &str {
        "gradle"
    }

    fn extensions(&self) -> &[&str] {
        &["gradle"]
    }

    fn version(&self) -> String {
        format!("gradle-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        extract(source)
    }
}
