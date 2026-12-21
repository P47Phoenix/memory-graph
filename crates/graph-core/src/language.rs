//! Path helpers shared by the CLI and the library so both build the same graph.

/// Lowercased language name from a file extension; unknown extensions use the
/// extension itself, and no extension gives `unknown`.
pub fn detect_language(path: &str) -> String {
    let ext = extension(path).unwrap_or_default();
    match builtin_language(&ext) {
        Some(lang) => lang.to_string(),
        None => ext,
    }
}

/// The built-in extension table: the language of a lowercased extension, or
/// `None` when the table does not map it (then the extension itself is the
/// language name, and `""` is `unknown`).
fn builtin_language(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "rs" => "rust",
        "py" => "python",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "tsx" => "typescript",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "hpp" => "cpp",
        "java" => "java",
        "rb" => "ruby",
        "cs" => "csharp",
        "kt" | "kts" => "kotlin",
        "yml" => "yaml",
        "sh" | "bash" | "zsh" => "shell",
        "" => "unknown",
        _ => return None,
    })
}

/// Language of a well-known file name (any case): `Makefile`, `GNUmakefile`,
/// `Dockerfile`, `Containerfile`, and a Dockerfile or Containerfile with a
/// suffix (`Dockerfile.dev`, `Containerfile.prod`) when that suffix is
/// neither an extension of the built-in table (`Dockerfile.rb` stays Ruby)
/// nor in [`NOT_DOCKERFILE_SUFFIXES`] (`Dockerfile.dockerignore`,
/// `Dockerfile.md`, `Dockerfile.ps1` keep their extension as language).
fn well_known_name(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "makefile" | "gnumakefile" => return Some("make"),
        "dockerfile" | "containerfile" => return Some("dockerfile"),
        _ => {}
    }
    let (base, _) = lower.split_once('.')?;
    let ext = extension(&lower).unwrap_or_default();
    (matches!(base, "dockerfile" | "containerfile")
        && !ext.is_empty()
        && builtin_language(&ext).is_none()
        && !NOT_DOCKERFILE_SUFFIXES.contains(&ext.as_str()))
    .then_some("dockerfile")
}

/// Final suffixes that keep `Dockerfile.<x>` / `Containerfile.<x>` out of
/// `dockerfile`: BuildKit's and Podman's per-file ignore files
/// (`dockerignore`, `containerignore`), environment and configuration files
/// (`env`, `conf`), and documentation, data, script and markup formats a file next to a Dockerfile is often
/// written in. Other suffixes (`.dev`, `.prod`, `.txt`, `.bak`, `.orig`,
/// `.j2`, `.erb`, `.tmpl`, `.in`, ...) are taken as Dockerfile variants.
const NOT_DOCKERFILE_SUFFIXES: &[&str] = &[
    "dockerignore",
    "containerignore",
    "env",
    "conf",
    "md",
    "markdown",
    "mdx",
    "rst",
    "adoc",
    "asciidoc",
    "html",
    "htm",
    "json",
    "jsonc",
    "json5",
    "yaml",
    "toml",
    "ini",
    "cfg",
    "xml",
    "ps1",
    "psm1",
    "bat",
    "cmd",
    "patch",
    "diff",
    "sig",
    "asc",
    "sha256",
    "lock",
];

/// Detect a language from the path and, when the path is inconclusive, the
/// content (a `#!` interpreter line). Never needs to be told the language.
pub fn detect_language_from_content(path: &str, src: &str) -> String {
    let by_path = detect_language(path);
    if let Some(lang) = well_known_name(file_name(path)) {
        return lang.into();
    }
    if by_path != "unknown" {
        return by_path;
    }
    let first = src
        .trim_start_matches('\u{feff}')
        .lines()
        .next()
        .unwrap_or("");
    let Some(shebang) = first.strip_prefix("#!") else {
        return by_path;
    };
    // `#!/usr/bin/env python3 -u` or `#!/bin/bash`: take the interpreter's name.
    let mut parts = shebang.split_whitespace();
    let mut prog = parts.next().unwrap_or("").rsplit('/').next().unwrap_or("");
    if prog == "env" {
        prog = parts.find(|a| !a.starts_with('-')).unwrap_or("");
    }
    let prog = prog.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    match prog {
        "" => by_path,
        "python" => "python".into(),
        "node" | "nodejs" => "javascript".into(),
        "bash" | "sh" | "zsh" | "dash" | "ksh" | "mksh" => "shell".into(),
        "Rscript" => "r".into(),
        other => other.to_string(),
    }
}

/// The last component of `path`, splitting on both `/` and `\` whatever the
/// host OS, so a path sent by a Windows client (`dir\.gitignore`) is read the
/// same way on a Linux server (#120).
pub fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Lowercased extension of [`file_name`]`(path)`, with the same rules as
/// [`std::path::Path::extension`] (`.gitignore` has none).
pub fn extension(path: &str) -> Option<String> {
    std::path::Path::new(file_name(path))
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
}

/// Normalize a path for use as file identity: `/`-separated on every OS
/// (`\` is read as a separator, so `src\a.rs` is `src/a.rs`), no `.`
/// components, `..` resolved where possible. `a.rs`, `./a.rs` and `x/../a.rs`
/// are the same file.
///
/// Because `\` is a separator on every OS, a Unix file literally named
/// `a\b` maps to `a/b` (the directory walk skips such names, visibly, rather
/// than let them collide). Other shapes, which are not repo-relative and are
/// kept only so they stay distinct: a drive path `C:\x\a.rs` becomes
/// `C:/x/a.rs` (relative, `C:` is an ordinary component); a UNC path
/// `\\srv\share\a.rs` becomes `/srv/share/a.rs` (absolute, the doubled
/// separator collapses); a leading `..` is kept on a relative path
/// (`../a.rs`) and dropped at the root of an absolute one (`/../a.rs` is
/// `/a.rs`).
pub fn normalize_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    let abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if matches!(parts.last(), Some(p) if *p != "..") {
                    parts.pop();
                } else if !abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    format!("{}{}", if abs { "/" } else { "" }, parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(normalize_path("./a.rs"), "a.rs");
        assert_eq!(normalize_path("x/../a.rs"), "a.rs");
        assert_eq!(normalize_path("/tmp//a/./b.rs"), "/tmp/a/b.rs");
        assert_eq!(normalize_path("../a.rs"), "../a.rs");
        assert_eq!(normalize_path(r"src\lib.rs"), "src/lib.rs");
        assert_eq!(normalize_path(r".\a\..\b/c.rs"), "b/c.rs");
        assert_eq!(normalize_path(r"a\b"), "a/b");
        assert_eq!(normalize_path(r"C:\x\a.rs"), "C:/x/a.rs");
        assert_eq!(normalize_path(r"\\srv\share\a.rs"), "/srv/share/a.rs");
        assert_eq!(normalize_path(r"..\a.rs"), "../a.rs");
        assert_eq!(normalize_path("/../a.rs"), "/a.rs");
    }

    #[test]
    fn both_separators_detect_the_same_language() {
        // #120: a Windows client's path read on any host.
        assert_eq!(detect_language(r"dir\.gitignore"), "unknown");
        assert_eq!(detect_language("dir/.gitignore"), "unknown");
        assert_eq!(detect_language(r"a.b\c"), "unknown");
        assert_eq!(detect_language(r"x\lib.RS"), "rust");
        assert_eq!(detect_language_from_content(r"d\Makefile", ""), "make");
        assert_eq!(file_name(r"a\b/c"), "c");
    }

    #[test]
    fn content_detection() {
        let d = detect_language_from_content;
        assert_eq!(d("tool", "#!/usr/bin/env python3\nprint(1)"), "python");
        assert_eq!(d("run", "#!/bin/bash\n"), "shell");
        assert_eq!(d("run", "#!/bin/ksh\n"), "shell");
        assert_eq!(d("run", "#!/usr/bin/env Rscript\n"), "r");
        assert_eq!(d("x", "#!/usr/bin/env -S node --flag\n"), "javascript");
        assert_eq!(d("Makefile", ""), "make");
        assert_eq!(d("a.rs", "#!/usr/bin/env python"), "rust"); // extension wins
        assert_eq!(d("plain", "hello"), "unknown");
    }

    #[test]
    fn dockerfile_and_containerfile_names() {
        let d = detect_language_from_content;
        for p in [
            "Dockerfile",
            "x/dockerfile",
            r"x\DOCKERFILE",
            "Containerfile",
            "Dockerfile.dev",
            "build/Dockerfile.prod",
            "Dockerfile.alpine.arm64",
            "Containerfile.ci",
            "dockerfile.j2",
        ] {
            assert_eq!(d(p, ""), "dockerfile", "{p}");
        }
        // A suffix the built-in table knows keeps its language; no suffix,
        // or another base name, changes nothing.
        assert_eq!(d("Dockerfile.rb", ""), "ruby");
        // BuildKit ignore files and documentation, data and script formats
        // keep their extension as language, whatever extractors are built.
        assert_eq!(d("Dockerfile.dockerignore", ""), "dockerignore");
        assert_eq!(d("app/Containerfile.dockerignore", ""), "dockerignore");
        assert_eq!(d("Dockerfile.md", ""), "md");
        assert_eq!(d("Dockerfile.ps1", ""), "ps1");
        assert_eq!(d("Dockerfile.json", ""), "json");
        assert_eq!(d("Containerfile.containerignore", ""), "containerignore");
        assert_eq!(d("Dockerfile.containerignore", ""), "containerignore");
        assert_eq!(d("Dockerfile.env", ""), "env");
        assert_eq!(d("Dockerfile.conf", ""), "conf");
        for p in [
            "Dockerfile.txt",
            "Dockerfile.bak",
            "Dockerfile.orig",
            "Dockerfile.erb",
            "Dockerfile.tmpl",
            "Dockerfile.in",
        ] {
            assert_eq!(d(p, ""), "dockerfile", "{p}");
        }
        assert_eq!(d("Dockerfile.sh", ""), "shell");
        assert_eq!(d("Dockerfile.", ""), "unknown");
        assert_eq!(d("Dockerfiles.dev", ""), "dev");
        assert_eq!(d("my.Dockerfile.dev", ""), "dev");
        assert_eq!(d("Makefile.am", ""), "am");
        assert_eq!(d("Makefile.sh", ""), "shell");
        // The free extension table is unchanged.
        assert_eq!(detect_language("Dockerfile.dev"), "dev");
        assert_eq!(detect_language("Containerfile"), "unknown");
    }

    /// `detect_language` before #435, frozen (the extension table inline).
    fn old_detect_language(path: &str) -> String {
        let ext = extension(path).unwrap_or_default();
        match ext.as_str() {
            "rs" => "rust",
            "py" => "python",
            "js" | "mjs" | "cjs" | "jsx" => "javascript",
            "ts" | "tsx" => "typescript",
            "go" => "go",
            "c" | "h" => "c",
            "cc" | "cpp" | "hpp" => "cpp",
            "java" => "java",
            "rb" => "ruby",
            "cs" => "csharp",
            "kt" | "kts" => "kotlin",
            "yml" => "yaml",
            "sh" | "bash" | "zsh" => "shell",
            "" => "unknown",
            other => return other.to_string(),
        }
        .to_string()
    }

    /// `detect_language_from_content` before #435, frozen.
    fn old_detect(path: &str, src: &str) -> String {
        let by_path = old_detect_language(path);
        match file_name(path).to_ascii_lowercase().as_str() {
            "makefile" | "gnumakefile" => return "make".into(),
            "dockerfile" => return "dockerfile".into(),
            _ => {}
        }
        if by_path != "unknown" {
            return by_path;
        }
        let first = src
            .trim_start_matches('\u{feff}')
            .lines()
            .next()
            .unwrap_or("");
        let Some(shebang) = first.strip_prefix("#!") else {
            return by_path;
        };
        let mut parts = shebang.split_whitespace();
        let mut prog = parts.next().unwrap_or("").rsplit('/').next().unwrap_or("");
        if prog == "env" {
            prog = parts.find(|a| !a.starts_with('-')).unwrap_or("");
        }
        let prog = prog.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
        match prog {
            "" => by_path,
            "python" => "python".into(),
            "node" | "nodejs" => "javascript".into(),
            "bash" | "sh" | "zsh" | "dash" | "ksh" | "mksh" => "shell".into(),
            "Rscript" => "r".into(),
            other => other.to_string(),
        }
    }

    /// The names #435 moves to `dockerfile`, written out independently of
    /// the implementation for the suffixes the proptest generates: exactly
    /// `Containerfile`, and `Dockerfile.<x>` / `Containerfile.<x>` whose last
    /// suffix is one of these.
    fn moved(path: &str) -> bool {
        const MOVED: &[&str] = &["dev", "prod", "j2", "txt", "bak", "in", "zz"];
        let lower = file_name(path).to_ascii_lowercase();
        let last = lower.rsplit('.').next().unwrap_or("");
        lower == "containerfile"
            || ((lower.starts_with("dockerfile.") || lower.starts_with("containerfile."))
                && MOVED.contains(&last))
    }

    proptest::proptest! {
        /// Every other path detects exactly as before #435.
        #[test]
        fn detection_unchanged_outside_the_moved_names(
            dir in "([a-zA-Z.]{0,4}[/\\\\]){0,2}",
            base in "(Dockerfile|dockerfile|Containerfile|CONTAINERFILE|Makefile|GNUmakefile|Dockerfiles|x|a\\.b|)",
            suffix in "(\\.(rs|py|sh|rb|go|dev|prod|j2|txt|yml|c|h|md|ps1|dockerignore|json|bak|in|zz|RS|Dev)){0,2}",
            src in "(#!/usr/bin/env (python3|node|bash)\n)?[a-z ]{0,6}",
        ) {
            let path = format!("{dir}{base}{suffix}");
            proptest::prop_assert_eq!(detect_language(&path), old_detect_language(&path));
            let new = detect_language_from_content(&path, &src);
            if moved(&path) {
                proptest::prop_assert_eq!(new, "dockerfile");
            } else {
                proptest::prop_assert_eq!(new, old_detect(&path, &src), "{}", path);
            }
        }
    }

    #[test]
    fn languages() {
        assert_eq!(detect_language("A.RS"), "rust");
        assert_eq!(detect_language("x.zig"), "zig");
        assert_eq!(detect_language("Makefile"), "unknown");
    }
}
