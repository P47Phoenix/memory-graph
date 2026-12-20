//! Issue #412: what the tools tell an AI client about how matching works.
//! The documented token rules are checked against the real store (a
//! string value is one literal token with its quotes; an identifier is
//! never split at case changes), and every hint path is exercised. Every
//! answer is also checked against its `outputSchema` (`common::Client`).
mod common;

use common::{Client, Tools};
use graph_core::Extractor;
use graph_mcp::StoreBackend;
use graph_store::open_store;
use serde_json::{json, Value};

fn rust() -> Vec<Box<dyn Extractor>> {
    vec![Box::new(graph_lang_rust::RustExtractor)]
}

const LIB: &str = "pub struct ExternalPartnerAPI;\n\
pub fn bucket() -> &'static str { \"my-bucket-name\" }\n";
// Python has no extractor registered here: tokens only, no symbols.
const PY: &str = "def handler(event):\n    return \"my-bucket-name\"\n";

fn client() -> (tempfile::TempDir, Client<StoreBackend>) {
    let d = tempfile::tempdir().unwrap();
    let store = open_store(&d.path().join("g.redb"), rust()).unwrap();
    store
        .index_bytes("acme", "infra", "src/lib.rs", LIB.as_bytes(), None)
        .unwrap();
    store
        .index_bytes("acme", "infra", "deploy/handler.py", PY.as_bytes(), None)
        .unwrap();
    (d, Client::new(StoreBackend::embedded(store)))
}

fn items(v: &Value) -> &Vec<Value> {
    v["items"].as_array().unwrap()
}

#[test]
fn literals_keep_their_quotes_and_identifiers_are_not_split() {
    let (_d, mut c) = client();
    // A string value is one literal token, quotes included.
    let bare = c.ok("search", json!({"text": "my-bucket-name", "grain": "file"}));
    assert!(items(&bare).is_empty(), "{bare}");
    let quoted = c.ok(
        "search",
        json!({"text": "\"my-bucket-name\"", "grain": "file", "token_class": "literal"}),
    );
    assert_eq!(items(&quoted).len(), 2, "{quoted}");
    assert!(quoted.get("hint").is_none(), "{quoted}");
    // An identifier is one token: the whole name matches, a part does not.
    let whole = c.ok(
        "search",
        json!({"text": "ExternalPartnerAPI", "grain": "token"}),
    );
    assert_eq!(items(&whole).len(), 1, "{whole}");
    let part = c.ok("search", json!({"text": "Partner", "grain": "token"}));
    assert!(items(&part).is_empty(), "{part}");
    // find_symbols matches inside a name.
    let inside = c.ok("find_symbols", json!({"pattern": "*Partner*"}));
    assert_eq!(items(&inside).len(), 1, "{inside}");
}

#[test]
fn an_empty_search_says_how_tokens_are_cut() {
    let (_d, mut c) = client();
    let r = c.ok("search", json!({"text": "my-bucket-name"}));
    let h = r["hint"].as_str().unwrap();
    assert!(
        h.contains("\"my-bucket-name\"") && h.contains("token_class literal"),
        "{h}"
    );
    assert!(
        !h.contains("never split") && !h.contains("find_symbols"),
        "{h}"
    );
    assert!(
        h.contains("'my-bucket-name'") && h.contains("`my-bucket-name`"),
        "{h}"
    );
    let h = c.ok("search", json!({"text": "api.example.internal"}))["hint"].clone();
    assert!(
        h.as_str().unwrap().contains("\"api.example.internal\""),
        "{h}"
    );
    // An identifier-like text gets the split rule and the find_symbols tip.
    let h = c.ok("search", json!({"text": "Partner"}))["hint"].clone();
    let h = h.as_str().unwrap();
    assert!(h.contains("never split") && h.contains("*Partner*"), "{h}");
    // One byte is below the needle minimum: no find_symbols tip.
    let h = c.ok("search", json!({"text": "Q"}))["hint"].clone();
    assert!(!h.as_str().unwrap().contains("find_symbols"), "{h}");
    let r = c.ok("search", json!({"text": "'my-bucket-name'"}));
    assert!(
        r["hint"].as_str().unwrap().contains("quotes included"),
        "{r}"
    );
    // A later page that is empty carries no hint.
    let r = c.ok("search", json!({"text": "nothing-here", "offset": 5}));
    assert!(r.get("hint").is_none(), "{r}");
}

#[test]
fn a_language_without_symbols_is_named_on_an_empty_answer() {
    let (_d, mut c) = client();
    let r = c.ok(
        "find_symbols",
        json!({"pattern": "handler", "language": "python"}),
    );
    assert!(items(&r).is_empty());
    let h = r["hint"].as_str().unwrap();
    assert!(h.contains("`python` has no symbols"), "{h}");

    let r = c.ok("find_symbols", json!({"pattern": "handler"}));
    let h = r["hint"].as_str().unwrap();
    assert!(
        h.contains("no symbols indexed") && h.contains("python"),
        "{h}"
    );
    assert!(!h.contains("rust"), "{h}");

    assert!(h.contains("no extractor, or no declarations"), "{h}");
    // A kind or file filter is the likelier cause: no languages hint.
    for args in [
        json!({"pattern": "handler", "kind": "function"}),
        json!({"pattern": "handler", "file": "src/lib.rs"}),
    ] {
        let r = c.ok("find_symbols", args.clone());
        assert!(
            items(&r).is_empty() && r.get("hint").is_none(),
            "{args}: {r}"
        );
    }
    // A miss in a language that has symbols is a plain miss.
    let r = c.ok(
        "find_symbols",
        json!({"pattern": "nothing", "language": "rust"}),
    );
    assert!(r.get("hint").is_none(), "{r}");

    let r = c.ok(
        "file_outline",
        json!({"org": "acme", "repo": "infra", "path": "deploy/handler.py"}),
    );
    assert!(items(&r).is_empty());
    let h = r["hint"].as_str().unwrap();
    assert!(
        h.contains("`python` has no symbols") && h.contains("file_tokens"),
        "{h}"
    );
    let r = c.ok(
        "file_outline",
        json!({"org": "acme", "repo": "infra", "path": "src/lib.rs"}),
    );
    assert!(!items(&r).is_empty() && r.get("hint").is_none(), "{r}");

    // search still finds the tokens of a language without symbols.
    let r = c.ok("search", json!({"text": "handler", "language": "python"}));
    assert_eq!(items(&r).len(), 1, "{r}");
}

#[test]
fn describe_lists_orgs_languages_and_which_have_symbols() {
    let (_d, mut c) = client();
    let d = c.ok("describe", json!({}));
    assert_eq!(d["orgs"], json!(["acme"]));
    assert_eq!(d["languages"], json!(["python", "rust"]));
    assert_eq!(d["languages_with_symbols"], json!(["rust"]));
}

#[test]
fn an_unknown_org_lists_the_orgs_on_every_tool() {
    let (_d, mut c) = client();
    for (tool, args) in [
        ("search", json!({"text": "x", "org": "nope"})),
        ("find_symbols", json!({"pattern": "*", "org": "nope"})),
        ("describe", json!({"org": "nope"})),
        ("list_files", json!({"org": "nope", "repo": "infra"})),
    ] {
        let e = c.tool_error(tool, args);
        assert_eq!(e["code"], "invalid_argument", "{tool}: {e}");
        assert_eq!(
            e["message"], "no org `nope` is indexed; orgs present: acme",
            "{tool}: {e}"
        );
    }
}

#[test]
fn the_descriptions_carry_the_search_rules() {
    let (_d, mut c) = client();
    let list = c.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let desc = |n: &str| {
        tools.iter().find(|t| t["name"] == n).unwrap()["description"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(desc("search").contains("never split"));
    assert!(desc("search").contains("token_class literal"));
    assert!(desc("find_symbols").contains("`*a*b*` is refused"));
    assert!(desc("file_outline").contains("path (not `file`)"));
    assert!(desc("file_tokens").contains("path (not `file`)"));
    assert!(desc("describe").contains("which of them have symbols"));
    // `*a*b*` really is refused, as the description says.
    let e = c.tool_error("find_symbols", json!({"pattern": "*a*b*"}));
    assert_eq!(e["code"], "rejected", "{e}");
}

/// Issue #426: an exact name also finds identifier tokens of languages
/// without symbols, in their own list; wildcards, a kind or a language
/// with symbols get none.
#[test]
fn exact_names_fall_back_to_identifier_tokens() {
    let (_d, mut c) = client();
    let r = c.ok("find_symbols", json!({"pattern": "handler"}));
    assert!(items(&r).is_empty(), "{r}");
    let toks = r["token_matches"].as_array().unwrap();
    assert_eq!(toks.len(), 1, "{r}");
    assert_eq!(toks[0]["file"], "deploy/handler.py");
    assert_eq!(toks[0]["language"], "python");
    assert_eq!(toks[0]["text"], "handler");
    assert!(toks[0].get("kind").is_none(), "a token has no kind: {r}");
    assert_eq!(toks[0]["span"]["start_line"], 1);
    assert_eq!(r["token_matches_truncated"], false);
    let h = r["hint"].as_str().unwrap();
    assert!(
        h.contains("token_matches") && h.contains("not declarations"),
        "{h}"
    );
    assert!(h.contains("in that language:"), "one language: {h}");
    // Exact case only, whatever exact_case says.
    let r = c.ok("find_symbols", json!({"pattern": "HANDLER"}));
    assert_eq!(r["token_matches"], json!([]), "{r}");
    assert!(r["hint"].as_str().unwrap().contains("either"), "{r}");
    // The fallback tokenizer has no keyword class: `def` is an identifier.
    let r = c.ok("find_symbols", json!({"pattern": "def"}));
    assert_eq!(r["token_matches"].as_array().unwrap().len(), 1, "{r}");
    // A wildcard: no token list, and the hint says why.
    let r = c.ok("find_symbols", json!({"pattern": "hand*"}));
    assert!(
        items(&r).is_empty() && r.get("token_matches").is_none(),
        "{r}"
    );
    let h = r["hint"].as_str().unwrap();
    assert!(
        h.contains("exact names only") && h.contains("search") && h.contains("python"),
        "{h}"
    );
    // A kind: no token list (a token has no kind).
    let r = c.ok(
        "find_symbols",
        json!({"pattern": "handler", "kind": "function"}),
    );
    assert!(r.get("token_matches").is_none(), "{r}");
    // A language with symbols: no token list, a plain miss.
    let r = c.ok(
        "find_symbols",
        json!({"pattern": "handler", "language": "rust"}),
    );
    assert!(
        r.get("token_matches").is_none() && r.get("hint").is_none(),
        "{r}"
    );
    // A declared symbol is never repeated as a token (rust has symbols),
    // and its items are unchanged.
    let r = c.ok("find_symbols", json!({"pattern": "bucket"}));
    assert_eq!(items(&r).len(), 1, "{r}");
    assert_eq!(r["token_matches"], json!([]), "{r}");
    assert!(r.get("hint").is_none(), "{r}");
    // A later page carries no token list.
    let r = c.ok("find_symbols", json!({"pattern": "handler", "offset": 1}));
    assert!(r.get("token_matches").is_none(), "{r}");
    // The file filter: tokens found there carry the hint too.
    let r = c.ok(
        "find_symbols",
        json!({"pattern": "event", "file": "deploy/handler.py"}),
    );
    assert_eq!(r["token_matches"].as_array().unwrap().len(), 1, "{r}");
    assert!(r["hint"].as_str().unwrap().contains("token_matches"), "{r}");
}

/// Issue #426: file_outline of a file with no symbols lists its distinct
/// identifier tokens; a file with symbols gets none.
#[test]
fn file_outline_lists_identifiers_of_a_file_without_symbols() {
    let (_d, mut c) = client();
    let r = c.ok(
        "file_outline",
        json!({"org": "acme", "repo": "infra", "path": "deploy/handler.py"}),
    );
    assert!(items(&r).is_empty() && r["next_offset"].is_null(), "{r}");
    let ids: Vec<(&str, u64)> = r["identifiers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["text"].as_str().unwrap(), i["count"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        ids,
        [("def", 1), ("handler", 1), ("event", 1), ("return", 1)],
        "{r}"
    );
    assert_eq!(r["identifiers_total"], 4);
    assert!(r["identifiers_next_offset"].is_null());
    let h = r["hint"].as_str().unwrap();
    assert!(
        h.contains("`python` has no symbols")
            && h.contains("identifiers")
            && h.contains("not declarations"),
        "{h}"
    );
    let r = c.ok(
        "file_outline",
        json!({"org": "acme", "repo": "infra", "path": "deploy/handler.py", "limit": 2, "offset": 1}),
    );
    assert_eq!(r["identifiers"].as_array().unwrap().len(), 2, "{r}");
    assert_eq!(r["identifiers"][0]["text"], "handler");
    assert_eq!(r["identifiers_next_offset"], 3);
    let r = c.ok(
        "file_outline",
        json!({"org": "acme", "repo": "infra", "path": "src/lib.rs"}),
    );
    assert!(!items(&r).is_empty(), "{r}");
    assert!(r.get("identifiers").is_none(), "{r}");
}
