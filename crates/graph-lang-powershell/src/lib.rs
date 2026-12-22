//! PowerShell extractor (skeleton).
use graph_core::tokenizer::{tokenize_with, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor};

pub struct PowerShellExtractor;

impl Extractor for PowerShellExtractor {
    fn language(&self) -> &str {
        "powershell"
    }

    fn extensions(&self) -> &[&str] {
        &["ps1", "psm1", "psd1"]
    }

    fn version(&self) -> String {
        format!("powershell-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        Extraction {
            symbols: Vec::new(),
            tokens: tokenize_with(source, TokenizerOptions::DEFAULT),
            has_errors: false,
        }
    }
}
