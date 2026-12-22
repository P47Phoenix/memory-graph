//! PHP extractor (skeleton).
use graph_core::tokenizer::{tokenize_with, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor};

pub struct PhpExtractor;

impl Extractor for PhpExtractor {
    fn language(&self) -> &str {
        "php"
    }

    fn extensions(&self) -> &[&str] {
        &["php", "phtml"]
    }

    fn version(&self) -> String {
        format!("php-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        Extraction {
            symbols: Vec::new(),
            tokens: tokenize_with(source, TokenizerOptions::DEFAULT),
            has_errors: false,
        }
    }
}
