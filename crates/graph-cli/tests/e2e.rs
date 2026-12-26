use std::process::Command;

fn run(args: &[&str]) -> (bool, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_memory-graph"))
        .args(args)
        .output()
        .unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).into(),
        String::from_utf8_lossy(&o.stderr).into(),
    )
}

/// A Unix file named `a\b.txt` would be stored as `a/b.txt` (`\` is a
/// separator in stored paths on every OS), so the walk skips it, visibly.
#[cfg(unix)]
#[test]
fn backslash_in_unix_file_name_is_skipped() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a\\b.txt"), "foo").unwrap();
    std::fs::write(src.join("c.txt"), "foo").unwrap();
    let db = d.path().join("g.redb").display().to_string();
    let s = src.display().to_string();
    let (ok, out, err) = run(&["--db", &db, "index", "--org", "o", "--repo", "r", &s]);
    assert!(ok, "{err}");
    let all = format!("{out}{err}");
    assert!(all.contains("in file name"), "{all}");
    assert!(all.contains("skipped=1"), "{all}");
}

/// Issue #69: a small ASP.NET Web Forms site indexes with symbols for every
/// shipped language.
#[test]
fn aspnet_site_symbols() {
    {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("site");
        std::fs::create_dir_all(root.join("Scripts")).unwrap();
        let files = [
            (
                "Default.aspx",
                "<%@ Page Language=\"C#\" CodeBehind=\"Default.aspx.cs\" %>\n<form id=\"f\" runat=\"server\"><asp:Button ID=\"btnGo\" runat=\"server\" /></form>\n",
            ),
            (
                "Default.aspx.cs",
                "namespace Site { public partial class DefaultPage : Page { protected void Go_Click(object s, EventArgs e) { } } }\n",
            ),
            ("Scripts/app.js", "function initApp() {}\nconst go = () => 1;\n"),
            ("about.html", "<div id=\"about\"></div>\n"),
        ];
        for (path, src) in files {
            std::fs::write(root.join(path), src).unwrap();
        }
        let db = d.path().join("g").to_string_lossy().into_owned();
        let (ok, out, err) = run(&[
            "--db",
            &db,
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            root.to_str().unwrap(),
        ]);
        assert!(ok, "{out}{err}");
        let (ok, out, err) = run(&["--db", &db, "describe", "--json"]);
        assert!(ok, "{err}");
        for lang in ["aspx", "csharp", "javascript", "html"] {
            assert!(
                out.contains(&format!("\"{lang}\"")),
                "{lang} missing: {out}"
            );
        }
        for (name, lang_kind) in [
            ("btnGo", "control"),
            ("DefaultPage", "class"),
            ("Go_Click", "method"),
            ("initApp", "function"),
            ("go", "arrow_fn"),
            ("about", "element"),
        ] {
            let (ok, out, err) = run(&["--db", &db, "symbols", "--json", name]);
            assert!(ok, "{err}");
            let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            let hits = v["results"].as_array().unwrap();
            assert!(
                hits.iter().any(|h| h["lang_kind"] == lang_kind),
                "{name}/{lang_kind} not in {out}"
            );
        }
    }
}

/// Issue #269's third sample (ADR 0010 D3, story 56): `[Serializable]` on
/// line 1 and `public class Shape { }` on line 2. `symbols` and `search`
/// report the declaration on line 2; `--json` keeps the span (line 1) and
/// adds `name_line` / `name_col`.
#[test]
fn attributed_class_reports_its_declaration_line() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir_all(&root).unwrap();
    let src = "[Serializable]\npublic class Shape { }\n";
    std::fs::write(root.join("Shape.cs"), src).unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let (ok, out, err) = run(&["--db", &db, "symbols", "Shape"]);
    assert!(ok, "{err}");
    assert!(out.starts_with("o/r/Shape.cs:2:14\t"), "{out}");
    let (ok, out, err) = run(&["--db", &db, "symbols", "--json", "Shape"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let h = &v["results"][0];
    assert_eq!(h["name_line"], 2, "{h}");
    assert_eq!(h["name_col"], 14, "{h}");
    assert_eq!(h["span"]["start_line"], 1, "{h}");
    assert_eq!(h["span"]["start_col"], 1, "{h}");
    assert_eq!(h["span"]["end_line"], 2, "{h}");
    // Search text keeps the span range; `--json` adds the declaration.
    let (ok, out, err) = run(&["--db", &db, "search", "Serializable", "--grain", "class"]);
    assert!(ok, "{err}");
    assert!(out.starts_with("o/r/Shape.cs:1:1-2:23\t"), "{out}");
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "search",
        "Serializable",
        "--grain",
        "class",
        "--json",
    ]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let h = &v["results"][0];
    assert_eq!(
        (&h["name_line"], &h["name_col"]),
        (&2.into(), &14.into()),
        "{h}"
    );
    assert_eq!(h["span"]["start_line"], 1, "{h}");
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "search",
        "Serializable",
        "--grain",
        "token",
        "--json",
    ]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert!(v["results"][0].get("name_line").is_none(), "{out}");
}

/// Issue #269: C# enum members are `constant`/`enum_member` symbols nested
/// in their enum (and an enum's in its class), with exact spans; `--grain
/// class` on a member resolves to the enum.
#[test]
fn csharp_enum_members_end_to_end() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir_all(&root).unwrap();
    let color = "public enum Color { Red, Green, Blue }\n";
    let shape = "namespace Geo\n{\n    class Shape\n    {\n        public enum Kind { Square = 1, [Obsolete] Circle }\n    }\n}\n";
    std::fs::write(root.join("Color.cs"), color).unwrap();
    std::fs::write(root.join("Shape.cs"), shape).unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let symbol = |name: &str| {
        let (ok, out, err) = run(&["--db", &db, "symbols", "--json", name]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let hits = v["results"].as_array().unwrap().clone();
        assert_eq!(hits.len(), 1, "{name}: {out}");
        hits[0].clone()
    };
    let text = |src: &'static str, h: &serde_json::Value| {
        let s = h["span"]["start"].as_u64().unwrap() as usize;
        let e = h["span"]["end"].as_u64().unwrap() as usize;
        &src[s..e]
    };
    let c = symbol("Color");
    assert_eq!(
        (&c["kind"], &c["lang_kind"]),
        (&"type".into(), &"enum".into())
    );
    assert_eq!(text(color, &c), "public enum Color { Red, Green, Blue }");
    for name in ["Red", "Green", "Blue"] {
        let h = symbol(name);
        assert_eq!(h["kind"], "constant", "{h}");
        assert_eq!(h["lang_kind"], "enum_member", "{h}");
        assert_eq!(h["qualified"], format!("Color::{name}"), "{h}");
        assert_eq!(text(color, &h), name);
    }
    // member -> enum -> class -> namespace.
    let h = symbol("Circle");
    assert_eq!(h["qualified"], "Geo::Shape::Kind::Circle", "{h}");
    assert_eq!(text(shape, &h), "[Obsolete] Circle");
    assert_eq!(text(shape, &symbol("Square")), "Square = 1");
    assert_eq!(symbol("Kind")["qualified"], "Geo::Shape::Kind");
    // `--grain class`: the member's token rolls up to the enum.
    let (ok, out, err) = run(&["--db", &db, "search", "Green", "--grain", "class", "--json"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let rows = v["results"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{out}");
    assert_eq!(rows[0]["symbol"], "Color", "{out}");
    assert_eq!(rows[0]["lang_kind"], "enum", "{out}");
    assert_eq!(
        text(color, &rows[0]),
        "public enum Color { Red, Green, Blue }"
    );
}

/// Issue #269: Java enum constants (`constant`/`enum_constant`) and
/// TypeScript enum members (`constant`/`enum_member`) are symbols nested in
/// their enum, with exact spans; `--grain class` on a member resolves to the
/// enum.
#[test]
fn java_and_typescript_enum_members_end_to_end() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir_all(&root).unwrap();
    let java = "package geo;\n\nclass Shape {\n    enum Kind {\n        SQUARE(4),\n        @Deprecated CIRCLE(0) { int sides() { return 0; } };\n        final int n;\n        Kind(int n) { this.n = n; }\n    }\n}\n";
    let ts = "export const enum Mode { Off, 'on-high' = \"x\", Low = 1 << 2 }\n";
    std::fs::write(root.join("Shape.java"), java).unwrap();
    std::fs::write(root.join("mode.ts"), ts).unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let symbol = |name: &str| {
        let (ok, out, err) = run(&["--db", &db, "symbols", "--json", name]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let hits = v["results"].as_array().unwrap().clone();
        assert_eq!(hits.len(), 1, "{name}: {out}");
        hits[0].clone()
    };
    let text = |src: &'static str, h: &serde_json::Value| {
        let s = h["span"]["start"].as_u64().unwrap() as usize;
        let e = h["span"]["end"].as_u64().unwrap() as usize;
        src[s..e].to_string()
    };
    for (name, lang_kind, qualified, src, span) in [
        (
            "SQUARE",
            "enum_constant",
            "geo::Shape::Kind::SQUARE",
            java,
            "SQUARE(4)",
        ),
        (
            "CIRCLE",
            "enum_constant",
            "geo::Shape::Kind::CIRCLE",
            java,
            "@Deprecated CIRCLE(0) { int sides() { return 0; } }",
        ),
        ("Off", "enum_member", "Mode::Off", ts, "Off"),
        (
            "on-high",
            "enum_member",
            "Mode::on-high",
            ts,
            "'on-high' = \"x\"",
        ),
        ("Low", "enum_member", "Mode::Low", ts, "Low = 1 << 2"),
    ] {
        let h = symbol(name);
        assert_eq!(h["kind"], "constant", "{h}");
        assert_eq!(h["lang_kind"], lang_kind, "{h}");
        assert_eq!(h["qualified"], qualified, "{h}");
        assert_eq!(text(src, &h), span);
    }
    // Members after the `;` are unchanged.
    assert_eq!(symbol("n")["lang_kind"], "field");
    // `--grain class`: a member's token rolls up to its enum.
    for (token, enum_name) in [("SQUARE", "geo::Shape::Kind"), ("Low", "Mode")] {
        let (ok, out, err) = run(&["--db", &db, "search", token, "--grain", "class", "--json"]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let rows = v["results"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{out}");
        assert_eq!(rows[0]["symbol"], enum_name, "{out}");
        assert_eq!(rows[0]["lang_kind"], "enum", "{out}");
    }
}

/// Issue #269: C/C++ enumerators (`constant`/`enumerator`) and Rust enum
/// variants (`constant`/`variant`) are symbols nested in their enum (or, for
/// an anonymous C enum, in its typedef), with exact spans; `--grain class`
/// on a member resolves to the enum.
#[test]
fn c_cpp_and_rust_enum_members_end_to_end() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir_all(&root).unwrap();
    let c =
        "typedef enum {\n    LVL_LOW,\n#ifdef HIGH\n    LVL_HIGH = 1 << 4,\n#endif\n} level_t;\n";
    let cpp = "namespace geo {\nenum class Kind : unsigned char { Square, Circle [[deprecated]] = 3 };\n}\n";
    let rs = "pub enum Shape {\n    /// A dot.\n    Dot,\n    Rect { w: u32, h: u32 },\n    Code = 7,\n}\n";
    std::fs::write(root.join("level.c"), c).unwrap();
    std::fs::write(root.join("kind.cpp"), cpp).unwrap();
    std::fs::write(root.join("shape.rs"), rs).unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let symbol = |name: &str| {
        let (ok, out, err) = run(&["--db", &db, "symbols", "--json", name]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let hits = v["results"].as_array().unwrap().clone();
        assert_eq!(hits.len(), 1, "{name}: {out}");
        hits[0].clone()
    };
    let text = |src: &'static str, h: &serde_json::Value| {
        let s = h["span"]["start"].as_u64().unwrap() as usize;
        let e = h["span"]["end"].as_u64().unwrap() as usize;
        src[s..e].to_string()
    };
    for (name, lang_kind, qualified, src, span) in [
        ("LVL_LOW", "enumerator", "level_t::LVL_LOW", c, "LVL_LOW"),
        (
            "LVL_HIGH",
            "enumerator",
            "level_t::LVL_HIGH",
            c,
            "LVL_HIGH = 1 << 4",
        ),
        ("Square", "enumerator", "geo::Kind::Square", cpp, "Square"),
        (
            "Circle",
            "enumerator",
            "geo::Kind::Circle",
            cpp,
            "Circle [[deprecated]] = 3",
        ),
        ("Dot", "variant", "Shape::Dot", rs, "/// A dot.\n    Dot"),
        (
            "Rect",
            "variant",
            "Shape::Rect",
            rs,
            "Rect { w: u32, h: u32 }",
        ),
        ("Code", "variant", "Shape::Code", rs, "Code = 7"),
    ] {
        let h = symbol(name);
        assert_eq!(h["kind"], "constant", "{h}");
        assert_eq!(h["lang_kind"], lang_kind, "{h}");
        assert_eq!(h["qualified"], qualified, "{h}");
        assert_eq!(text(src, &h), span);
    }
    // Struct-variant fields are still not symbols.
    let (ok, out, _) = run(&["--db", &db, "symbols", "--json", "w"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert!(v["results"].as_array().unwrap().is_empty(), "{out}");
    // `--grain class`: a member's token rolls up to its enum.
    for (token, enum_name) in [("Circle", "geo::Kind"), ("Code", "Shape")] {
        let (ok, out, err) = run(&["--db", &db, "search", token, "--grain", "class", "--json"]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let rows = v["results"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{out}");
        assert_eq!(rows[0]["symbol"], enum_name, "{out}");
        assert_eq!(rows[0]["lang_kind"], "enum", "{out}");
    }
}

/// Issue #137: a Go receiver method rolls up under its struct with
/// `--grain class` (through the extractor's owner hint), and `symbols
/// --json` reports the owner.
#[test]
fn go_method_rolls_up_under_its_struct() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir_all(&root).unwrap();
    let src = "package shapes\n\ntype GoBox struct {\n\tw int\n}\n\nfunc (b *GoBox) Width() int {\n\treturn b.w\n}\n\nfunc Free() int { return 0 }\n";
    std::fs::write(root.join("box.go"), src).unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let (ok, out, err) = run(&["--db", &db, "search", "w", "--grain", "class", "--json"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let rows = v["results"].as_array().unwrap();
    // The field `w` and `b.w` in the method: one row, the struct's full span.
    assert_eq!(rows.len(), 1, "{out}");
    assert_eq!(rows[0]["symbol"], "shapes::GoBox", "{out}");
    assert_eq!(rows[0]["lang_kind"], "struct", "{out}");
    assert_eq!(rows[0]["count"], 2, "{out}");
    let sp = &rows[0]["span"];
    let (s, e) = (
        sp["start"].as_u64().unwrap() as usize,
        sp["end"].as_u64().unwrap() as usize,
    );
    assert_eq!(&src[s..e], "type GoBox struct {\n\tw int\n}");
    let (ok, out, err) = run(&["--db", &db, "symbols", "--json", "Width"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["results"][0]["owner"], "GoBox", "{out}");
    let (ok, out, err) = run(&["--db", &db, "symbols", "--json", "Free"]);
    assert!(ok, "{err}");
    assert!(!out.contains("\"owner\""), "{out}");
}

/// Issue #149: a Go method declared in one file of a package rolls up under
/// its receiver struct declared in a sibling file of the same directory; a
/// struct of that name in a subdirectory (another package) does not count.
#[test]
fn go_method_rolls_up_under_a_struct_in_a_sibling_file() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let ty = "package shapes\n\ntype GoBox struct {\n\tw int\n}\n";
    std::fs::write(root.join("box.go"), ty).unwrap();
    std::fs::write(
        root.join("a_methods.go"),
        "package shapes\n\nfunc (b *GoBox) Width() int {\n\treturn b.w\n}\n\nfunc (o *Other) W() int { return o.w }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("sub").join("other.go"),
        "package sub\n\ntype Other struct{ w int }\n",
    )
    .unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let (ok, out, err) = run(&["--db", &db, "search", "w", "--grain", "class", "--json"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let rows: Vec<_> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["file"].as_str().unwrap().to_string(),
                r["symbol"].as_str().map(str::to_string),
                r["count"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            // `o.w` in `W`: `Other` lives in another package.
            ("a_methods.go".to_string(), None, 1),
            // The field and `b.w` from the sibling file.
            ("box.go".to_string(), Some("shapes::GoBox".to_string()), 2),
            (
                "sub/other.go".to_string(),
                Some("sub::Other".to_string()),
                1
            ),
        ],
        "{out}"
    );
}

/// Issue #149: the same type declared in two sibling files resolves to the
/// first by path, and the method's file sorts after both type files.
#[test]
fn go_sibling_owner_takes_the_first_file_by_path() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("b_box.go"),
        "package shapes\n\ntype GoBox struct {\n\tw int\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("c_box.go"),
        "package shapes\n\ntype GoBox struct {\n\th int\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("z_methods.go"),
        "package shapes\n\nfunc (b *GoBox) Width() int {\n\treturn b.w\n}\n",
    )
    .unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    for limit in [None, Some("1")] {
        let mut args = vec!["--db", &db, "search", "w", "--grain", "class", "--json"];
        if let Some(l) = limit {
            args.extend(["--limit", l]);
        }
        let (ok, out, err) = run(&args);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let rows = v["results"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{out}");
        assert_eq!(rows[0]["file"], "b_box.go", "{out}");
        assert_eq!(rows[0]["symbol"], "shapes::GoBox", "{out}");
        assert_eq!(rows[0]["count"], 2, "{out}");
    }
}

/// Epic story 16: a repo with `.rs`, `.py` (and `.ts`, `.java`) files is
/// searchable by token text across languages, Python classes hold methods,
/// and a Python syntax error is flagged, not fatal.
#[test]
fn mixed_language_repo() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    for (path, src) in [
        ("lib.rs", "fn shared_name() {}\n"),
        (
            "app.py",
            "class Cart:\n    def shared_name(self):\n        pass\n",
        ),
        ("broken.py", "def f(:\n    pass\n"),
        ("ui.ts", "export interface Shape { shared_name: string }\n"),
        (
            "App.java",
            "package p;\nclass App { void shared_name() {} }\n",
        ),
    ] {
        std::fs::write(root.join(path), src).unwrap();
    }
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let (ok, out, err) = run(&["--db", &db, "search", "shared_name", "--json"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let langs: std::collections::BTreeSet<_> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["language"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        langs.into_iter().collect::<Vec<_>>(),
        ["java", "python", "rust", "typescript"]
    );
    for (name, lang_kind) in [("Cart", "class"), ("Shape", "interface"), ("App", "class")] {
        let (ok, out, err) = run(&["--db", &db, "symbols", "--json", name]);
        assert!(ok, "{err}");
        assert!(
            out.contains(&format!("\"lang_kind\":\"{lang_kind}\"")),
            "{out}"
        );
    }
    let (ok, out, err) = run(&["--db", &db, "symbols", "--json", "--kind", "method", "*"]);
    assert!(ok, "{err}");
    assert!(out.contains("\"Cart::shared_name\""), "{out}");
    // The broken file is indexed (tokens) and flagged.
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "search",
        "pass",
        "--language",
        "python",
        "--json",
    ]);
    assert!(ok, "{err}");
    assert!(out.contains("broken.py"), "{out}");
}

#[test]
fn index_reopen_search() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let rs = d.path().join("a.rs");
    let zig = d.path().join("b.zig");
    std::fs::write(&rs, "fn foo() { foo() }\n").unwrap();
    std::fs::write(&zig, "pub fn foo() void {}\n").unwrap();
    for (o, r, f) in [("o1", "r1", &rs), ("o2", "r2", &zig)] {
        let (ok, out, err) = run(&[
            "--db",
            &db,
            "index-file",
            "--org",
            o,
            "--repo",
            r,
            f.to_str().unwrap(),
        ]);
        assert!(ok, "{out}{err}");
    }
    // Re-index leaves no duplicates.
    run(&[
        "--db",
        &db,
        "index-file",
        "--org",
        "o1",
        "--repo",
        "r1",
        rs.to_str().unwrap(),
    ]);

    let (ok, out, _) = run(&["--db", &db, "search", "foo", "--language", "rust", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let r = v["results"].as_array().unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(r[0]["org"], "o1");
    assert_eq!(r[0]["span"]["start"], 3);
    assert_eq!(r[1]["span"]["start_col"], 12);

    let (_, out, _) = run(&["--db", &db, "search", "foo", "--grain", "org", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["results"].as_array().unwrap().len(), 2);
    assert_eq!(v["results"][0]["count"], 2);

    let (_, out, _) = run(&["--db", &db, "search", "nothing"]);
    assert!(out.is_empty());
}

/// #98: the Rust keyword `use` is found by `search --kind keyword`, and a
/// `use` that is not the keyword (a raw identifier) is not.
#[test]
fn rust_use_is_a_keyword() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let rs = d.path().join("a.rs");
    std::fs::write(&rs, "use std::fmt;\nfn f() { let r#use = 1; }\n").unwrap();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index-file",
        "--org",
        "o",
        "--repo",
        "r",
        rs.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let hits = |kind: &str| -> Vec<u64> {
        let (ok, out, err) = run(&["--db", &db, "search", "use", "--kind", kind, "--json"]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["span"]["start"].as_u64().unwrap())
            .collect()
    };
    assert_eq!(hits("keyword"), [0]);
    assert_eq!(hits("identifier"), [29]);
}

#[test]
fn errors() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, _, err) = run(&[
        "--db",
        &db,
        "index-file",
        "--org",
        "o",
        "--repo",
        "r",
        "/no/such/file",
    ]);
    assert!(!ok && err.contains("/no/such/file"));
    let bin = d.path().join("x.bin");
    // ADR 0007 C5: NULs, no BOM, not UTF-16 (odd length): binary.
    std::fs::write(&bin, [0x00, 0xff, 0x00]).unwrap();
    let (ok, _, err) = run(&[
        "--db",
        &db,
        "index-file",
        "--org",
        "o",
        "--repo",
        "r",
        bin.to_str().unwrap(),
    ]);
    assert!(!ok && err.contains("binary"), "{err}");
}

#[test]
fn json_purity_language_case_paths_and_bom() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let f = d.path().join("a.rs");
    std::fs::write(&f, "\u{feff}foo\r\nfoo // c\r\n").unwrap();
    let p = f.to_str().unwrap();
    assert!(
        run(&[
            "--db",
            &db,
            "index-file",
            "--org",
            "o",
            "--repo",
            "r",
            "--language",
            "Zig",
            p
        ])
        .0
    );
    let (ok, out, err) = run(&["--db", &db, "search", "foo", "--language", "ZIG", "--json"]);
    assert!(ok && err.is_empty());
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap(); // stdout is exactly one JSON doc
    assert_eq!(v["query"], "foo");
    let r = v["results"].as_array().unwrap();
    assert_eq!((r.len(), r[0]["span"]["start_col"].as_u64()), (2, Some(1)));
    assert_eq!(r[1]["span"]["start_line"], 2);
    // Same file via a different spelling is not a second file.
    let alt = format!("{}/./a.rs", d.path().display());
    let (_, out, _) = run(&["--db", &db, "index-file", "--org", "o", "--repo", "r", &alt]);
    assert!(out.contains("[replaced]"), "{out}");
    // --kind + --symbol-kind validation.
    let (ok, _, err) = run(&["--db", &db, "search", "foo", "--symbol-kind", "method"]);
    assert!(!ok && err.contains("--grain symbol"));
    // Missing database.
    let (ok, _, err) = run(&["--db", "/no/such.redb", "search", "foo"]);
    assert!(!ok && err.contains("does not exist"));
    // A directory as the database says so, on every OS (#100).
    let dir = d.path().display().to_string();
    for cmd in [&["describe"][..], &["symbols", "foo"]] {
        let mut args = vec!["--db", dir.as_str()];
        args.extend_from_slice(cmd);
        let (ok, _, err) = run(&args);
        assert!(!ok && err.contains("not a database file"), "{cmd:?}: {err}");
        assert!(!err.contains("writable"), "{err}");
    }
}

#[test]
fn non_utf8_stores_nothing_and_lock_is_reported() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g");
    let dbs = db.to_string_lossy().into_owned();
    let bad = d.path().join("bad.txt");
    // ADR 0007: invalid UTF-8 now decodes (windows-1252); a binary file is
    // what the store still refuses.
    std::fs::write(&bad, [b'f', 0, 0xff]).unwrap();
    let ok_file = d.path().join("ok.txt");
    std::fs::write(&ok_file, "x").unwrap();
    run(&[
        "--db",
        &dbs,
        "index-file",
        "--org",
        "o",
        "--repo",
        "r",
        ok_file.to_str().unwrap(),
    ]);
    let (ok, _, err) = run(&[
        "--db",
        &dbs,
        "index-file",
        "--org",
        "o",
        "--repo",
        "r",
        bad.to_str().unwrap(),
    ]);
    assert!(!ok && err.contains("binary"), "{err}");
    let (_, out, _) = run(&["--db", &dbs, "search", "f", "--grain", "file"]);
    assert!(out.is_empty());
    // Held lock -> clear message.
    let _held = graph_store::V2Store::open(&db).unwrap();
    let (ok, _, err) = run(&["--db", &dbs, "search", "x"]);
    assert!(!ok && err.contains("locked"), "{err}");
    // Directory as --db.
    let (ok, _, err) = run(&[
        "--db",
        d.path().to_str().unwrap(),
        "index-file",
        "--org",
        "o",
        "--repo",
        "r",
        ok_file.to_str().unwrap(),
    ]);
    assert!(!ok && err.contains("directory"));
}

#[test]
fn rust_symbols_grains_end_to_end() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let rs = d.path().join("lib.rs");
    std::fs::write(&rs, "struct S;\nimpl S {\n    fn a(&self) { foo(); foo(); }\n    fn b(&self) { foo(); }\n}\nfn free() { foo(); }\n").unwrap();
    let odin = d.path().join("m.odin");
    std::fs::write(&odin, "pub fn main() void { foo(); }\n").unwrap();
    for (o, f) in [("o1", &rs), ("o2", &odin)] {
        let (ok, out, err) = run(&[
            "--db",
            &db,
            "index-file",
            "--org",
            o,
            "--repo",
            "r",
            f.to_str().unwrap(),
        ]);
        assert!(ok, "{out}{err}");
    }
    let rows = |args: &[&str]| -> Vec<serde_json::Value> {
        let mut a = vec!["--db", &db, "search", "foo", "--json"];
        a.extend_from_slice(args);
        let (_, out, _) = run(&a);
        serde_json::from_str::<serde_json::Value>(&out).unwrap()["results"]
            .as_array()
            .unwrap()
            .clone()
    };
    assert_eq!(rows(&["--grain", "token"]).len(), 5);
    let m = rows(&["--grain", "symbol", "--symbol-kind", "method"]);
    let got: Vec<_> = m
        .iter()
        .map(|r| {
            (
                r["symbol"].as_str().map(String::from),
                r["count"].as_u64().unwrap(),
            )
        })
        .collect();
    // Rows are ordered by file then offset; the roll-up row for free() (no
    // enclosing method) sits at offset 0 of its file.
    assert_eq!(got[0], (None, 1));
    assert_eq!(m[0]["no_matching_symbol"], true);
    assert_eq!(got[1], (Some("S::a".into()), 2));
    assert_eq!(got[2], (Some("S::b".into()), 1));
    assert_eq!(m[3]["no_symbols"], true);
    assert_eq!(rows(&["--grain", "file"]).len(), 2);
    assert_eq!(rows(&["--grain", "repo"]).len(), 2);
    assert_eq!(rows(&["--grain", "org"]).len(), 2);

    // Method and class grains, across languages (c.js sorts before lib.rs).
    let js = d.path().join("c.js");
    std::fs::write(&js, "class C { m() { foo(); } }\n").unwrap();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index-file",
        "--org",
        "o1",
        "--repo",
        "r",
        js.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let summary = |r: &serde_json::Value| {
        (
            // index-file stores the path as given: compare the file name
            std::path::Path::new(r["file"].as_str().unwrap())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            r["symbol"].as_str().map(String::from),
            r["count"].as_u64().unwrap(),
            r["lang_kind"].as_str().map(String::from),
        )
    };
    let m = rows(&["--grain", "method"]);
    let got: Vec<_> = m.iter().map(summary).collect();
    assert_eq!(
        got,
        [
            ("c.js".into(), Some("C::m".into()), 1, Some("method".into())),
            ("lib.rs".into(), Some("S::a".into()), 2, Some("fn".into())),
            ("lib.rs".into(), Some("S::b".into()), 1, Some("fn".into())),
            ("lib.rs".into(), Some("free".into()), 1, Some("fn".into())),
            ("m.odin".into(), None, 1, None),
        ]
    );
    assert_eq!(m[0]["grain"], "method");
    assert_eq!(m[4]["no_symbols"], true);
    // The whole method, not just its first token.
    assert_eq!(
        (
            m[1]["span"]["start_line"].as_u64(),
            m[1]["span"]["end_line"].as_u64()
        ),
        (Some(3), Some(3))
    );
    assert_eq!(m[1]["span"]["end_col"], 34);
    let c = rows(&["--grain", "class"]);
    let got: Vec<_> = c.iter().map(summary).collect();
    assert_eq!(
        got,
        [
            ("c.js".into(), Some("C".into()), 1, Some("class".into())),
            // free()'s foo has no enclosing type: rolled to the file
            ("lib.rs".into(), None, 1, None),
            // the impl block is the class container of a and b
            ("lib.rs".into(), Some("S".into()), 3, Some("impl".into())),
            ("m.odin".into(), None, 1, None),
        ]
    );
    assert_eq!(c[0]["grain"], "class");
    assert_eq!(c[1]["no_matching_symbol"], true);
    assert_eq!(c[2]["symbol_kind"], "other");
    assert_eq!(c[2]["span"]["start_line"], 2);
    assert_eq!(c[2]["span"]["end_line"], 5);
    // --symbol-kind narrows within the grain; other grains still refuse it,
    // and a generic kind the grain can never hold is refused too.
    let n = rows(&["--grain", "class", "--symbol-kind", "class"]);
    assert_eq!(n.iter().filter(|r| r["symbol"].is_string()).count(), 1);
    let (ok, _, err) = run(&[
        "--db",
        &db,
        "search",
        "foo",
        "--grain",
        "class",
        "--symbol-kind",
        "method",
    ]);
    assert!(
        !ok && err.contains("can never be a --grain class row"),
        "{err}"
    );
    let (ok, _, err) = run(&[
        "--db",
        &db,
        "search",
        "foo",
        "--grain",
        "method",
        "--symbol-kind",
        "type",
    ]);
    assert!(
        !ok && err.contains("can never be a --grain method row"),
        "{err}"
    );
    let (ok, _, err) = run(&[
        "--db",
        &db,
        "search",
        "foo",
        "--grain",
        "file",
        "--symbol-kind",
        "method",
    ]);
    assert!(
        !ok && err.contains("--grain symbol, method or class"),
        "{err}"
    );
    // Text mode shows the definition's full span, start to end.
    let (ok, out, _) = run(&["--db", &db, "search", "foo", "--grain", "method"]);
    assert!(
        ok && out.contains("lib.rs:3:5-3:34\trust\tS::a\thits=2"),
        "{out}"
    );
    let (_, out, _) = run(&["--db", &db, "search", "foo"]);
    assert!(!out.contains("-3:"), "token rows keep start only: {out}");
    // Syntax error falls back and is reported.
    let bad = d.path().join("bad.rs");
    std::fs::write(&bad, "fn foo( {").unwrap();
    let (ok, out, _) = run(&[
        "--db",
        &db,
        "index-file",
        "--org",
        "o1",
        "--repo",
        "r",
        bad.to_str().unwrap(),
    ]);
    assert!(
        ok && out.contains("[has_errors]") && out.contains("symbols=0"),
        "{out}"
    );
}

#[test]
fn index_directory() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("proj");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("target")).unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();
    std::fs::write(root.join("src/lib.rs"), "fn foo() {}\n").unwrap();
    std::fs::write(root.join("main.zig"), "pub fn foo() void {}\n").unwrap();
    std::fs::write(root.join("target/gen.rs"), "fn foo() {}\n").unwrap();
    std::fs::write(root.join("a.log"), "foo\n").unwrap();
    std::fs::write(root.join(".git/config"), "foo\n").unwrap();
    std::fs::write(root.join("img.png"), [0x89, b'P', 0, 1, 2]).unwrap();
    std::fs::write(root.join("latin1.txt"), [b'f', 0xe9]).unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let r = root.to_str().unwrap();
    let (ok, out, err) = run(&[
        "--db", &db, "index", "--org", "o", "--repo", "p", "--json", r,
    ]);
    assert!(ok, "{out}{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    // .gitignore itself is text and indexed; ignored and .git paths are not.
    assert_eq!(v["languages"]["rust"], 1);
    assert_eq!(v["languages"]["zig"], 1);
    assert_eq!(
        v["skipped_by_reason"]["binary"].as_array().unwrap().len(),
        1
    );
    // ADR 0007: `latin1.txt` is decoded (windows-1252), not skipped.
    assert!(
        v["skipped_by_reason"].get("not valid UTF-8").is_none(),
        "{v}"
    );
    assert!(v["elapsed_ms"].is_u64() && v["symbols"].as_u64().unwrap() >= 1);
    let (_, out, _) = run(&["--db", &db, "search", "foo", "--grain", "file", "--json"]);
    let s: serde_json::Value = serde_json::from_str(&out).unwrap();
    let files: Vec<_> = s["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["file"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["main.zig", "src/lib.rs"]);
    // Re-running is idempotent.
    run(&["--db", &db, "index", "--org", "o", "--repo", "p", r]);
    let (_, out, _) = run(&["--db", &db, "search", "foo", "--grain", "file", "--json"]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap()["results"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (ok, _, err) = run(&["--db", &db, "index", "--org", "o", "--repo", "p", "/no/dir"]);
    assert!(!ok && err.contains("not a directory"));
}

/// `--chunk-bytes` forces `index_batch` to commit many small chunks (one
/// file per chunk here); the indexed result must be the same as an
/// unchunked run. The old spelling `--v2-chunk-bytes` is a hidden alias.
#[test]
fn chunk_bytes_flag() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    for i in 0..5 {
        std::fs::write(root.join(format!("f{i}.rs")), format!("fn f{i}() {{}}\n")).unwrap();
    }
    let r = root.to_str().unwrap();

    let db_chunked = d.path().join("chunked").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db_chunked,
        "--chunk-bytes",
        "1",
        "index",
        "--org",
        "o",
        "--repo",
        "p",
        r,
    ]);
    assert!(ok, "{out}{err}");

    let db_unchunked = d.path().join("unchunked").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db_unchunked,
        "index",
        "--org",
        "o",
        "--repo",
        "p",
        r,
    ]);
    assert!(ok, "{out}{err}");

    for db in [&db_chunked, &db_unchunked] {
        let (ok, out, _) = run(&["--db", db, "search", "f3", "--json"]);
        assert!(ok);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["results"].as_array().unwrap().len(), 1, "db={db}");
    }

    // The old flag name still works, as a hidden alias.
    let db_alias = d.path().join("alias").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db_alias,
        "--v2-chunk-bytes",
        "1",
        "index",
        "--org",
        "o",
        "--repo",
        "p",
        r,
    ]);
    assert!(ok, "{out}{err}");
    let describe = |db: &str| run(&["--db", db, "describe", "--json"]);
    assert_eq!(
        describe(&db_alias),
        describe(&db_chunked),
        "alias and new name index identically"
    );
    assert!(
        describe(&db_alias).1.contains("\"files\":5"),
        "{:?}",
        describe(&db_alias)
    );
    let (ok, out, _) = run(&["--help"]);
    assert!(
        ok && out.contains("--chunk-bytes") && !out.contains("--v2-chunk-bytes"),
        "{out}"
    );
}

/// `--cache-bytes` sets redb's cache size; it must not change results
/// (indexing, describe, search, vacuum) and must work at any open (not just
/// indexing). The old spelling `--v2-cache-bytes` is a hidden alias.
#[test]
fn cache_bytes_flag() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    for i in 0..3 {
        std::fs::write(root.join(format!("f{i}.rs")), format!("fn f{i}() {{}}\n")).unwrap();
    }
    let r = root.to_str().unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();

    // A small cache is still correct at index time.
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "--cache-bytes",
        "65536",
        "index",
        "--org",
        "o",
        "--repo",
        "p",
        r,
    ]);
    assert!(ok, "{out}{err}");

    // And at every later open, including a different cache size than the one used to index.
    for cache_bytes in ["1048576", "65536"] {
        let (ok, out, _) = run(&[
            "--db",
            &db,
            "--cache-bytes",
            cache_bytes,
            "search",
            "f1",
            "--json",
        ]);
        assert!(ok, "{out}");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["results"].as_array().unwrap().len(), 1);

        let (ok, out, err) = run(&["--db", &db, "--cache-bytes", cache_bytes, "vacuum"]);
        assert!(ok, "{out}{err}");
    }

    // The old flag name still works, as a hidden alias.
    let (ok, out, err) = run(&["--db", &db, "--v2-cache-bytes", "65536", "describe"]);
    assert!(ok && out.contains("o/p"), "{out}{err}");
}

/// `delete` (issue #323) on --db: the refusal without --yes, --dry-run,
/// a repo delete, an org delete with --compact, and a missing target.
#[test]
fn delete_org_and_repo() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    for (org, repo) in [("acme", "a"), ("acme", "b"), ("other", "a")] {
        let root = d.path().join(format!("{org}-{repo}"));
        std::fs::create_dir_all(&root).unwrap();
        // `other/a` is small and `acme` large (redb rebuilds a file to no less than a few MiB), so deleting `acme` frees most of the file.
        let n = if org == "other" { 1 } else { 200 };
        for i in 0..n {
            let body: String = (0..30)
                .map(|j| format!("fn {org}_{repo}_{i}_{j}_{}() {{}}\n", "y".repeat(20)))
                .collect();
            std::fs::write(root.join(format!("f{i}.rs")), body).unwrap();
        }
        let (ok, out, err) = run(&[
            "--db",
            &db,
            "index",
            "--org",
            org,
            "--repo",
            repo,
            root.to_str().unwrap(),
        ]);
        assert!(ok, "{out}{err}");
    }
    let describe = || {
        let (ok, out, err) = run(&["--db", &db, "describe", "--json"]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        v["repos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                format!(
                    "{}/{}",
                    r["org"].as_str().unwrap(),
                    r["repo"].as_str().unwrap()
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(describe(), ["acme/a", "acme/b", "other/a"]);

    // No --yes: refused, nothing changes.
    let (ok, out, err) = run(&["--db", &db, "delete", "--org", "acme", "--repo", "a"]);
    assert!(!ok, "{out}");
    assert!(err.contains("without --yes"), "{err}");
    assert_eq!(describe(), ["acme/a", "acme/b", "other/a"]);
    // --compact makes no sense with --dry-run (a usage error).
    let (ok, _, _) = run(&[
        "--db",
        &db,
        "delete",
        "--org",
        "acme",
        "--dry-run",
        "--compact",
    ]);
    assert!(!ok);

    // --dry-run reports the counts and changes nothing.
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "delete",
        "--org",
        "acme",
        "--repo",
        "a",
        "--dry-run",
    ]);
    assert!(ok, "{out}{err}");
    assert!(
        out.contains("would delete acme/a: 1 repos (a), 200 files, 6000 symbols"),
        "{out}"
    );
    let (ok, out, _) = run(&[
        "--db",
        &db,
        "delete",
        "--org",
        "acme",
        "--repo",
        "a",
        "--dry-run",
        "--json",
    ]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["deleted"]["files"], 200);
    assert_eq!(v["deleted"]["org_removed"], false);
    assert_eq!(describe(), ["acme/a", "acme/b", "other/a"]);

    // A repo.
    let (ok, out, err) = run(&[
        "--db", &db, "delete", "--org", "acme", "--repo", "a", "--yes",
    ]);
    assert!(ok, "{out}{err}");
    assert!(
        out.contains("deleted acme/a: 1 repos (a), 200 files"),
        "{out}"
    );
    assert!(!out.contains("org acme removed"), "{out}");
    assert_eq!(describe(), ["acme/b", "other/a"]);

    // The org, with --compact: the file shrinks.
    let before = std::fs::metadata(&db).unwrap().len();
    let (ok, out, err) = run(&["--db", &db, "delete", "--org", "acme", "--yes", "--compact"]);
    assert!(ok, "{out}{err}");
    assert!(
        out.contains("deleted org acme: 1 repos (b), 200 files"),
        "{out}"
    );
    assert!(out.contains("org acme removed"), "{out}");
    assert!(out.contains("compact:"), "{out}");
    let after = std::fs::metadata(&db).unwrap().len();
    assert!(after < before, "before={before} after={after}");
    assert_eq!(describe(), ["other/a"]);
    for q in ["acme_a_0_0", "acme_b_0_0"] {
        let tok = format!("{q}_{}", "y".repeat(20));
        let (ok, out, _) = run(&["--db", &db, "search", &tok, "--json"]);
        assert!(ok);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["results"].as_array().unwrap().is_empty(), "{out}");
        let (ok, out, _) = run(&["--db", &db, "symbols", &tok, "--json"]);
        assert!(ok, "{out}");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["results"].as_array().unwrap().is_empty(), "{out}");
    }
    let tok = format!("other_a_0_0_{}", "y".repeat(20));
    let (ok, out, _) = run(&["--db", &db, "search", &tok, "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["results"].as_array().unwrap().len(),
        1,
        "other org untouched"
    );

    // Missing: a no-op, exit 0.
    let (ok, out, err) = run(&["--db", &db, "delete", "--org", "acme", "--yes"]);
    assert!(ok, "{out}{err}");
    assert!(
        out.contains("nothing to delete: org acme not found"),
        "{out}"
    );
    let (ok, out, _) = run(&[
        "--db", &db, "delete", "--org", "other", "--repo", "zz", "--yes",
    ]);
    assert!(ok);
    assert!(
        out.contains("nothing to delete: other/zz not found"),
        "{out}"
    );
    assert_eq!(describe(), ["other/a"]);
}

/// `vacuum --compact` (ADR 0003 story 3, slice 3f; #349): works end to end
/// and does not change query results. On a fresh store there is little to
/// reclaim, so it skips the rebuild and says why; `--force-compact` and
/// `--compact-min-reclaim 0` rebuild anyway; after pruning most of the
/// store a plain `--compact` rebuilds and shrinks the file.
#[test]
fn vacuum_compact_flag() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    // Enough distinct, sizeable tokens per file that pruning almost all of
    // them frees whole pages, not just a handful of table rows (a handful
    // of dead rows can still fit in already-allocated pages, so the file
    // would not visibly shrink even though `compact` worked), and enough
    // files that the store is well above the few MiB a compact rebuilds
    // even a tiny store to (else pruning cannot reach the threshold).
    const FILES: usize = 250;
    for i in 0..FILES {
        let body: String = (0..100)
            .map(|j| format!("fn f{i}_{j}_{}(a{j}: u{i}) {{}}\n", "x".repeat(20)))
            .collect();
        std::fs::write(root.join(format!("f{i}.rs")), body).unwrap();
    }
    let r = root.to_str().unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let size = || std::fs::metadata(&db).unwrap().len();

    // --deterministic: how far redb grows a fresh file depends on commit
    // timing (#302); fixed batches make it the same file on every run
    // (measured 17379328 bytes, 0% estimated reclaim).
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "p",
        "--deterministic",
        r,
    ]);
    assert!(ok, "{out}{err}");

    // Fresh: skipped, with the estimate, the threshold and the way out.
    let before = size();
    let (ok, out, err) = run(&["--db", &db, "vacuum", "--compact"]);
    assert!(ok, "{out}{err}");
    assert!(out.contains("vacuum:"), "{out}");
    assert!(
        out.contains("compact: skipped, estimated reclaim ")
            && out.contains("is below the 15% threshold (--compact-min-reclaim)")
            && out.contains("pass --force-compact to compact anyway"),
        "{out}"
    );
    assert!(!out.contains(" bytes -> "), "{out}");
    assert_eq!(size(), before, "a skipped compact leaves the file alone");
    // A threshold of its own: still skipped at 50%.
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "vacuum",
        "--compact",
        "--compact-min-reclaim",
        "50",
    ]);
    assert!(ok, "{out}{err}");
    assert!(out.contains("below the 50% threshold"), "{out}");

    // Forced: rebuilt whatever the estimate.
    let (ok, out, err) = run(&["--db", &db, "vacuum", "--compact", "--force-compact"]);
    assert!(ok, "{out}{err}");
    assert!(
        out.contains("compact: running, estimated reclaim ") && out.contains(", forced"),
        "{out}"
    );
    assert!(
        out.contains("compact: ") && out.contains(" bytes -> "),
        "{out}"
    );
    // 0 always rebuilds.
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "vacuum",
        "--compact",
        "--compact-min-reclaim",
        "0",
    ]);
    assert!(ok, "{out}{err}");
    assert!(out.contains("at least the 0% threshold"), "{out}");
    assert!(out.contains(" bytes -> "), "{out}");

    // Usage errors: the knobs need --compact; the threshold is a percent.
    for args in [
        &["vacuum", "--force-compact"][..],
        &["vacuum", "--compact-min-reclaim", "20"],
        &["vacuum", "--compact", "--compact-min-reclaim", "101"],
        &["vacuum", "--compact", "--compact-min-reclaim", "-1"],
    ] {
        let mut a = vec!["--db", db.as_str()];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(!ok, "{args:?} must be refused: {out}{err}");
    }

    let f3_tok = format!("f3_0_{}", "x".repeat(20));
    let (ok, out, _) = run(&["--db", &db, "search", &f3_tok, "--json"]);
    assert!(ok, "{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["results"].as_array().unwrap().len(), 1);

    // `--compact` after a real prune actually shrinks the file on disk, not
    // just runs without error: this is the property the whole feature
    // exists for, and a CLI-level assertion on it (not just a library-level
    // one) catches a future regression that silently reorders vacuum and
    // compact, or breaks the CLI's own stats reporting. No --force-compact:
    // the estimate itself must say it is worth it.
    for i in 1..FILES {
        std::fs::remove_file(root.join(format!("f{i}.rs"))).unwrap();
    }
    let (ok, out, err) = run(&[
        "--db", &db, "index", "--org", "o", "--repo", "p", "--prune", r,
    ]);
    assert!(ok, "{out}{err}");
    let before = size();
    let (ok, out, err) = run(&["--db", &db, "vacuum", "--compact"]);
    assert!(ok, "{out}{err}");
    assert!(
        out.contains("compact: running, estimated reclaim ")
            && out.contains("at least the 15% threshold"),
        "{out}"
    );
    let after = size();
    assert!(after < before, "before={before} after={after} {out}");
    assert!(
        out.contains(&format!("compact: {before} bytes -> {after} bytes")),
        "{out}"
    );

    let f0_tok = format!("f0_0_{}", "x".repeat(20));
    let (ok, out, _) = run(&["--db", &db, "search", &f0_tok, "--json"]);
    assert!(ok, "{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["results"].as_array().unwrap().len(),
        1,
        "surviving file still searchable"
    );
    let (ok, out, _) = run(&["--db", &db, "search", &f3_tok, "--json"]);
    assert!(ok, "{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["results"].as_array().unwrap().len(),
        0,
        "pruned file's data is gone"
    );
}

#[cfg(unix)]
mod dir_edge_cases {
    use super::run;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn json(args: &[&str]) -> serde_json::Value {
        let (ok, out, err) = run(args);
        assert!(ok, "{out}{err}");
        serde_json::from_str(out.trim()).unwrap()
    }

    #[test]
    fn symlinks_unreadable_dirs_large_and_db_file_are_skipped_not_fatal() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("p");
        std::fs::create_dir_all(root.join("priv")).unwrap();
        std::fs::create_dir_all(root.join("ok")).unwrap();
        std::fs::write(root.join("ok/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(root.join("priv/p.rs"), "fn p() {}\n").unwrap();
        std::fs::write(root.join("big.txt"), vec![b'x'; 5000]).unwrap();
        std::fs::write(root.join("late.bin"), [vec![b'a'; 9000], vec![0]].concat()).unwrap();
        symlink(root.join("ok/a.rs"), root.join("link.rs")).unwrap();
        symlink(&root, root.join("loop")).unwrap();
        symlink(root.join("nowhere"), root.join("dangling")).unwrap();
        std::fs::set_permissions(root.join("priv"), std::fs::Permissions::from_mode(0o0)).unwrap();
        let db = root.join("graph.db");
        let dbs = db.to_str().unwrap();
        let r = root.to_str().unwrap();
        run(&["--db", dbs, "index", "--org", "o", "--repo", "r", r]); // creates the db inside the dir
        let v = json(&[
            "--db",
            dbs,
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            "--json",
            "--max-file-size",
            "1000",
            r,
        ]);
        std::fs::set_permissions(root.join("priv"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let s = &v["skipped_by_reason"];
        assert_eq!(s["symlink"].as_array().unwrap().len(), 3);
        assert_eq!(s["too large"].as_array().unwrap().len(), 2, "{s}"); // big.txt, late.bin (9 KB)
        assert_eq!(s["database file"].as_array().unwrap().len(), 1);
        assert!(!s["unreadable"].as_array().unwrap().is_empty());
        assert_eq!(v["languages"]["rust"], 1);
    }

    #[test]
    fn nul_after_8k_is_binary() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("p");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("late.bin"), [vec![b'a'; 9000], vec![0]].concat()).unwrap();
        let db = d.path().join("g");
        let v = json(&[
            "--db",
            db.to_str().unwrap(),
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            "--json",
            root.to_str().unwrap(),
        ]);
        assert_eq!(
            v["skipped_by_reason"]["binary"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn prune_deleted_files_and_nested_gitignore_negation() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("p");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join(".gitignore"), "*.log\n!keep.log\n").unwrap();
        std::fs::write(root.join("sub/.gitignore"), "hidden.txt\n").unwrap();
        for f in [
            "a.rs",
            "b.rs",
            "x.log",
            "keep.log",
            "sub/hidden.txt",
            "sub/shown.txt",
        ] {
            std::fs::write(root.join(f), "foo\n").unwrap();
        }
        let db = d.path().join("g");
        let (dbs, r) = (db.to_str().unwrap(), root.to_str().unwrap());
        let v = json(&[
            "--db", dbs, "index", "--org", "o", "--repo", "r", "--json", r,
        ]);
        assert_eq!(v["files"], 6); // a.rs b.rs keep.log shown.txt + two .gitignore files
        std::fs::remove_file(root.join("b.rs")).unwrap();
        // Without --prune the deleted file stays.
        json(&[
            "--db", dbs, "index", "--org", "o", "--repo", "r", "--json", r,
        ]);
        let (_, out, _) = run(&["--db", dbs, "search", "foo", "--grain", "file", "--json"]);
        assert!(out.contains("b.rs"));
        let v = json(&[
            "--db", dbs, "index", "--org", "o", "--repo", "r", "--json", "--prune", r,
        ]);
        assert_eq!(v["pruned"], serde_json::json!(["b.rs"]));
        let (_, out, _) = run(&["--db", dbs, "search", "foo", "--grain", "file", "--json"]);
        assert!(
            !out.contains("b.rs")
                && out.contains("a.rs")
                && out.contains("keep.log")
                && !out.contains("x.log")
        );
        assert!(!out.contains("hidden.txt") && out.contains("shown.txt"));
    }

    #[test]
    fn empty_org_rejected_and_text_summary_lists_skips() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("p");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("x.bin"), [0u8, 1]).unwrap();
        let db = d.path().join("g");
        let dbs = db.to_str().unwrap();
        let (ok, _, err) = run(&[
            "--db",
            dbs,
            "index",
            "--org",
            "",
            "--repo",
            "r",
            root.to_str().unwrap(),
        ]);
        assert!(!ok && err.contains("must not be empty"));
        let (ok, out, _) = run(&[
            "--db",
            dbs,
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            root.to_str().unwrap(),
        ]);
        assert!(
            ok && out.contains("skipped (binary): 1") && out.contains("x.bin"),
            "{out}"
        );
    }
}

mod prune_and_limits {
    use super::run;

    fn idx(db: &str, repo: &str, extra: &[&str], dir: &std::path::Path) -> (bool, String, String) {
        let mut a = vec!["--db", db, "index", "--org", "o", "--repo", repo];
        a.extend_from_slice(extra);
        a.push(dir.to_str().unwrap());
        run(&a)
    }

    fn files_of(db: &str, repo: &str) -> Vec<String> {
        let (_, out, _) = run(&[
            "--db", db, "search", "foo", "--grain", "file", "--repo", repo, "--json",
        ]);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["file"].as_str().unwrap().to_string())
            .collect()
    }

    fn setup(names: &[&str]) -> (tempfile::TempDir, std::path::PathBuf, String) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("p");
        std::fs::create_dir_all(&root).unwrap();
        for n in names {
            std::fs::write(root.join(n), "foo\n").unwrap();
        }
        let db = d.path().join("g").to_string_lossy().into_owned();
        (d, root, db)
    }

    #[test]
    fn prune_refused_on_empty_walk_unless_forced() {
        let (_d, root, db) = setup(&["a.txt", "b.txt"]);
        assert!(idx(&db, "r", &[], &root).0);
        std::fs::remove_file(root.join("a.txt")).unwrap();
        std::fs::remove_file(root.join("b.txt")).unwrap();
        let (ok, _, err) = idx(&db, "r", &["--prune"], &root);
        assert!(
            !ok && err.contains("--prune refused") && err.contains("--force"),
            "{err}"
        );
        assert_eq!(files_of(&db, "r"), ["a.txt", "b.txt"]);
        let (ok, out, err) = idx(&db, "r", &["--prune", "--force", "--json"], &root);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["pruned"], serde_json::json!(["a.txt", "b.txt"]));
        assert!(files_of(&db, "r").is_empty());
        // Nothing to lose: an empty walk is fine without --force.
        assert!(idx(&db, "r", &["--prune"], &root).0);
        // --force alone is allowed (#165: it also overrides the missing-
        // extractor refusal) and prunes nothing without --prune.
        std::fs::write(root.join("c.txt"), "foo\n").unwrap();
        assert!(idx(&db, "r", &["--prune"], &root).0);
        std::fs::remove_file(root.join("c.txt")).unwrap();
        let (ok, _, err) = idx(&db, "r", &["--force"], &root);
        assert!(ok, "{err}");
        assert_eq!(files_of(&db, "r"), ["c.txt"]);
        std::fs::write(root.join("c.txt"), "foo\n").unwrap();
        // --reindex is not --force: it never bypasses the empty-run guard.
        assert!(idx(&db, "r", &[], &root).0);
    }

    #[test]
    fn reindex_prune_on_empty_dir_is_still_refused() {
        let (_d, root, db) = setup(&["a.txt"]);
        assert!(idx(&db, "r", &[], &root).0);
        std::fs::remove_file(root.join("a.txt")).unwrap();
        let (ok, _, err) = idx(&db, "r", &["--reindex", "--prune"], &root);
        assert!(!ok && err.contains("--prune refused"), "{err}");
        assert_eq!(files_of(&db, "r"), ["a.txt"]);
    }

    #[test]
    fn prune_is_scoped_per_repo_and_spares_index_file_files() {
        let (d, root, db) = setup(&["a.txt", "b.txt"]);
        assert!(idx(&db, "r1", &[], &root).0);
        assert!(idx(&db, "r2", &[], &root).0);
        let single = d.path().join("s.txt");
        std::fs::write(&single, "foo\n").unwrap();
        let (ok, o, e) = run(&[
            "--db",
            &db,
            "index-file",
            "--org",
            "o",
            "--repo",
            "r1",
            "--language",
            "text",
            single.to_str().unwrap(),
        ]);
        assert!(ok, "{o}{e}");
        // b.txt re-added via index-file (same stored path) loses its directory mark.
        let b = root.join("b.txt");
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_memory-graph"))
            .current_dir(&root)
            .args([
                "--db",
                &db,
                "index-file",
                "--org",
                "o",
                "--repo",
                "r1",
                "b.txt",
            ])
            .output()
            .unwrap();
        assert!(o.status.success());
        std::fs::remove_file(&b).unwrap();
        std::fs::remove_file(root.join("a.txt")).unwrap();
        std::fs::write(root.join("c.txt"), "foo\n").unwrap();
        let (ok, out, err) = idx(&db, "r1", &["--prune", "--json"], &root);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["pruned"], serde_json::json!(["a.txt"]));
        let f = files_of(&db, "r1");
        assert!(f.contains(&"c.txt".to_string()) && !f.contains(&"a.txt".to_string()));
        assert_eq!(f.len(), 3, "{f:?}"); // b.txt (unmarked), c.txt, absolute s.txt
        assert_eq!(files_of(&db, "r2"), ["a.txt", "b.txt"]);
    }

    #[test]
    fn prune_after_file_becomes_binary_or_ignored_and_text_output_lists_paths() {
        let (_d, root, db) = setup(&["a.txt", "b.txt", "c.txt"]);
        assert!(idx(&db, "r", &[], &root).0);
        std::fs::write(root.join("a.txt"), [b'f', 0, 1]).unwrap();
        std::fs::write(root.join(".gitignore"), "b.txt\n").unwrap(); // no .git dir needed
        let (ok, out, err) = idx(&db, "r", &["--prune"], &root);
        assert!(ok, "{err}");
        assert!(
            out.contains("pruned=2") && out.contains("    a.txt") && out.contains("    b.txt"),
            "{out}"
        );
        assert_eq!(files_of(&db, "r"), ["c.txt"]);
    }

    #[test]
    fn prune_text_output_caps_at_twenty() {
        let (_d, root, db) = setup(&["keep.txt"]);
        for i in 0..25 {
            std::fs::write(root.join(format!("f{i:02}.txt")), "foo\n").unwrap();
        }
        assert!(idx(&db, "r", &[], &root).0);
        for i in 0..25 {
            std::fs::remove_file(root.join(format!("f{i:02}.txt"))).unwrap();
        }
        let (ok, out, _) = idx(&db, "r", &["--prune"], &root);
        assert!(ok && out.contains("... and 5 more"), "{out}");
    }

    #[test]
    fn max_file_size_boundary_and_zero_rejected() {
        let (_d, root, db) = setup(&[]);
        std::fs::write(root.join("exact.txt"), "12345").unwrap();
        std::fs::write(root.join("over.txt"), "123456").unwrap();
        let (ok, out, err) = idx(&db, "r", &["--max-file-size", "5", "--json"], &root);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["files"], 1);
        assert_eq!(
            v["skipped_by_reason"]["too large"],
            serde_json::json!(["over.txt"])
        );
        let (ok, _, err) = idx(&db, "r", &["--max-file-size", "0"], &root);
        assert!(!ok && err.contains("--max-file-size"), "{err}");
    }

    /// No default cap: a file over the old 8 MiB default indexes; the flag
    /// still opts in to a limit.
    #[test]
    fn no_default_file_size_limit() {
        let (_d, root, db) = setup(&[]);
        let mut big = vec![b'a'; (8 << 20) + 1];
        big.push(b'\n');
        std::fs::write(root.join("big.txt"), &big).unwrap();
        let (ok, out, err) = idx(&db, "r", &["--json"], &root);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["files"], 1, "{v}");
        assert_eq!(v["tokens"], 1, "{v}");
        assert!(v["skipped_by_reason"]["too large"].is_null(), "{v}");
        let (ok, out, err) = idx(&db, "r2", &["--max-file-size", "8388608", "--json"], &root);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["files"], 0, "{v}");
        assert_eq!(
            v["skipped_by_reason"]["too large"],
            serde_json::json!(["big.txt"])
        );
    }

    /// A file the store cannot hold (spans are 32-bit) is skipped from its
    /// metadata, without being read, and named with the reason. Sparse, so
    /// it costs no disk; only where `set_len` makes a sparse file cheaply.
    #[cfg(target_os = "linux")]
    #[test]
    fn over_4gib_is_skipped_by_reason() {
        let (_d, root, db) = setup(&["a.txt"]);
        let huge = std::fs::File::create(root.join("huge.txt")).unwrap();
        if huge.set_len((u32::MAX as u64) + 1).is_err() {
            eprintln!("skipping: cannot create a sparse 4 GiB file here");
            return;
        }
        let t0 = std::time::Instant::now();
        let (ok, out, err) = idx(&db, "r", &["--json"], &root);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["files"], 1, "{v}");
        assert_eq!(
            v["skipped_by_reason"]["larger than 4 GiB (span limit)"],
            serde_json::json!(["huge.txt"]),
            "{v}"
        );
        assert!(t0.elapsed().as_secs() < 30, "nothing of it was read");
    }

    /// `--deterministic` no longer needs a chunk sized for a maximum file:
    /// one fixed batch is enough, and a file larger than a batch is a batch
    /// of its own, admitted even on a budget smaller than the file. The
    /// content equals the adaptive run's.
    #[test]
    fn deterministic_takes_any_file_size() {
        let (_d, root, db) = setup(&["a.txt", "b.txt"]);
        let mut big = vec![b'z'; 40 << 20];
        big.push(b'\n');
        std::fs::write(root.join("m_big.txt"), &big).unwrap();
        std::fs::write(root.join("z.txt"), "foo\n").unwrap();
        let (ok, _, err) = run(&[
            "--db",
            &db,
            "--chunk-bytes",
            "33554432",
            "index",
            "--deterministic",
            "--memory",
            "32M",
            "--org",
            "o",
            "--repo",
            "r",
            "--json",
            root.to_str().unwrap(),
        ]);
        assert!(ok, "{err}");
        let (ok, det, err) = run(&["--db", &db, "export"]);
        assert!(ok, "{err}");
        let db2 = format!("{db}2");
        let (ok, _, err) = idx(&db2, "r", &["--json"], &root);
        assert!(ok, "{err}");
        let (_, ada, _) = run(&["--db", &db2, "export"]);
        assert!(det == ada, "deterministic and adaptive exports differ");
    }

    /// A large file skipped at read time (a binary) must not pin the budget
    /// while a small deterministic batch waits for the next file: with the
    /// skipped bytes held until the flush, admission and the writer waited
    /// on each other for ever.
    #[test]
    fn deterministic_survives_a_large_skipped_file() {
        let (_d, root, db) = setup(&["a.txt", "z.txt"]);
        std::fs::write(root.join("m_blob.bin"), vec![0u8; 40 << 20]).unwrap();
        let t = std::thread::spawn({
            let (db, root) = (db.clone(), root.clone());
            move || {
                run(&[
                    "--db",
                    &db,
                    "--chunk-bytes",
                    "33554432",
                    "index",
                    "--deterministic",
                    "--memory",
                    "32M",
                    "--org",
                    "o",
                    "--repo",
                    "r",
                    "--json",
                    root.to_str().unwrap(),
                ])
            }
        });
        let t0 = std::time::Instant::now();
        while !t.is_finished() {
            assert!(t0.elapsed().as_secs() < 120, "index hung");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let (ok, out, err) = t.join().unwrap();
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["files"], 2, "{v}");
        assert_eq!(
            v["skipped_by_reason"]["binary"],
            serde_json::json!(["m_blob.bin"])
        );
    }

    #[test]
    fn json_keys_and_clean_stderr() {
        let (_d, root, db) = setup(&["a.txt"]);
        let (ok, out, err) = idx(&db, "r", &["--json", "--prune"], &root);
        assert!(ok && err.is_empty(), "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert!(v["pruned"].as_array().unwrap().is_empty());
        assert!(v["skipped_by_reason"].is_object());
    }

    #[test]
    fn db_in_missing_directory_names_the_path() {
        let (d, root, _) = setup(&["a.txt"]);
        let db = d.path().join("missing").join("g");
        let (ok, _, err) = idx(db.to_str().unwrap(), "r", &[], &root);
        assert!(!ok && err.contains("missing"), "{err}");
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{symlink, PermissionsExt};

        #[test]
        fn prune_skipped_and_data_kept_when_subdir_unreadable() {
            let (_d, root, db) = setup(&["a.txt", "gone.txt"]);
            std::fs::create_dir(root.join("priv")).unwrap();
            std::fs::write(root.join("priv/p.txt"), "foo\n").unwrap();
            assert!(idx(&db, "r", &[], &root).0);
            std::fs::remove_file(root.join("gone.txt")).unwrap();
            std::fs::set_permissions(root.join("priv"), std::fs::Permissions::from_mode(0o0))
                .unwrap();
            let unreadable = std::fs::read_dir(root.join("priv")).is_err();
            let (ok, out, err) = idx(&db, "r", &["--prune", "--json"], &root);
            std::fs::set_permissions(root.join("priv"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            if !unreadable {
                return; // running as root: permissions are not enforced
            }
            assert!(ok, "{err}");
            assert!(err.contains("--prune skipped"), "{err}");
            let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            assert!(v["pruned"].as_array().unwrap().is_empty());
            assert_eq!(files_of(&db, "r"), ["a.txt", "gone.txt", "priv/p.txt"]);
        }

        #[test]
        fn non_utf8_filename_is_skipped() {
            let (_d, root, db) = setup(&["ok.txt"]);
            let bad = root.join(std::ffi::OsStr::from_bytes(b"bad\xff.txt"));
            if std::fs::write(&bad, "foo\n").is_err() {
                return; // filesystem refuses such names
            }
            let (ok, out, err) = idx(&db, "r", &["--json"], &root);
            assert!(ok, "{err}");
            let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            assert_eq!(v["files"], 1);
            assert_eq!(
                v["skipped_by_reason"]["non-UTF-8 path"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }

        #[test]
        fn symlinked_root_is_indexed_without_bogus_skip() {
            let (d, root, db) = setup(&["a.txt"]);
            let link = d.path().join("link");
            symlink(&root, &link).unwrap();
            let (ok, out, err) = idx(&db, "r", &["--json"], &link);
            assert!(ok, "{err}");
            let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            assert_eq!(v["files"], 1);
            assert!(
                v["skipped_by_reason"].as_object().unwrap().is_empty(),
                "{v}"
            );
        }

        #[test]
        fn fifo_is_skipped_as_not_a_regular_file() {
            let (_d, root, db) = setup(&["a.txt"]);
            let made = std::process::Command::new("mkfifo")
                .arg(root.join("pipe"))
                .status()
                .is_ok_and(|s| s.success());
            if !made {
                return;
            }
            let (ok, out, err) = idx(&db, "r", &["--json"], &root);
            assert!(ok, "{err}");
            let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            assert_eq!(
                v["skipped_by_reason"]["not a regular file"],
                serde_json::json!(["pipe"])
            );
            assert_eq!(v["files"], 1);
        }

        #[test]
        fn db_file_inside_dir_is_skipped_via_hard_link_too() {
            let (_d, root, _) = setup(&["a.txt"]);
            let db = root.join("g.redb");
            let dbs = db.to_str().unwrap();
            assert!(idx(dbs, "r", &[], &root).0);
            std::fs::hard_link(&db, root.join("alias.redb")).unwrap();
            let (ok, out, err) = idx(dbs, "r", &["--json"], &root);
            assert!(ok, "{err}");
            let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
            assert_eq!(
                v["skipped_by_reason"]["database file"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
        }
    }
}

#[test]
fn symbols_command() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("p");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "fn parse() {}\nstruct S;\nimpl S {\n    fn parse(&self) {}\n    fn parser(&self) {}\n}\n",
    )
    .unwrap();
    std::fs::write(root.join("other.py"), "def parse(): pass\n").unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let q = |args: &[&str]| -> Vec<serde_json::Value> {
        let mut a = vec!["--db", &db, "symbols", "--json"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok && err.is_empty(), "{err}");
        serde_json::from_str::<serde_json::Value>(out.trim()).unwrap()["results"]
            .as_array()
            .unwrap()
            .clone()
    };
    assert_eq!(q(&["parse"]).len(), 3); // two Rust symbols and Python's `def parse`
    let m = q(&["parse", "--kind", "method"]);
    assert_eq!(m.len(), 1);
    assert_eq!(m[0]["qualified"], "S::parse");
    assert_eq!(m[0]["lang_kind"], "fn");
    assert_eq!(m[0]["file"], "src/lib.rs");
    assert_eq!(q(&["pars*"]).len(), 4);
    assert_eq!(q(&["pars*", "--language", "python"]).len(), 1);
    assert_eq!(
        q(&["pars*", "--file", "src/lib.rs", "--repo", "r"]).len(),
        3
    );
    let (ok, out, _) = run(&["--db", &db, "symbols", "parser"]);
    assert!(
        ok && out.contains("src/lib.rs:5:")
            && out.contains("method (fn)")
            && out.contains("S::parser"),
        "{out}"
    );
    let (ok, _, err) = run(&["--db", "/no/such.redb", "symbols", "x"]);
    assert!(!ok && err.contains("does not exist"));
}

#[test]
fn polyglot_repo_is_described_and_filters_are_validated() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("mono");
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::write(root.join("lib.rs"), "struct Widget;\ntrait Draw { fn draw(&self); }\nenum E { A }\nimpl Widget { fn new() -> Self { Widget } }\n").unwrap();
    std::fs::write(
        root.join("bin/tool"),
        "#!/usr/bin/env python3\nprint('hi')\n",
    )
    .unwrap();
    std::fs::write(root.join("main.odin"), "pub fn main() void {}\n").unwrap();
    std::fs::write(root.join("Makefile"), "all:\n\techo hi\n").unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "mono",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    // Languages were detected (shebang, filename, extension); nothing was dictated.
    let (ok, out, _) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let langs = &v["repos"][0]["languages"];
    for l in ["rust", "python", "odin", "make"] {
        assert!(langs[l]["files"].as_u64().unwrap() >= 1, "{l}: {langs}");
    }
    let kinds = langs["rust"]["symbol_kinds"].as_object().unwrap();
    for k in [
        "type/struct",
        "type/trait",
        "type/enum",
        "other/impl",
        "method/fn",
    ] {
        assert!(kinds.contains_key(k), "{k} in {kinds:?}");
    }
    assert!(langs["odin"]["symbols"] == 0);
    // --kind accepts generic and language-specific names.
    let count = |args: &[&str]| -> usize {
        let mut a = vec!["--db", &db, "symbols", "--json"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        serde_json::from_str::<serde_json::Value>(out.trim()).unwrap()["results"]
            .as_array()
            .unwrap()
            .len()
    };
    assert_eq!(count(&["*", "--kind", "trait"]), 1);
    assert_eq!(count(&["*", "--kind", "type"]), 3); // struct, trait, enum
    assert_eq!(count(&["W*", "--kind", "struct", "--language", "rust"]), 1);
    // Unknown values fail loudly and list what exists.
    let (ok, _, err) = run(&["--db", &db, "symbols", "*", "--kind", "class"]);
    assert!(
        !ok && err.contains("kinds present") && err.contains("struct"),
        "{err}"
    );
    let (ok, _, err) = run(&["--db", &db, "symbols", "*", "--language", "cobol"]);
    assert!(
        !ok && err.contains("languages present") && err.contains("python"),
        "{err}"
    );
    let (ok, _, err) = run(&["--db", &db, "search", "x", "--language", "cobol"]);
    assert!(!ok && err.contains("languages present"));
    let (ok, _, err) = run(&["--db", &db, "symbols", "*", "--repo", "nope"]);
    assert!(!ok && err.contains("describe"));
    // A kind that exists, but not for the chosen language, is rejected too.
    let (ok, _, _) = run(&[
        "--db",
        &db,
        "symbols",
        "*",
        "--kind",
        "struct",
        "--language",
        "odin",
    ]);
    assert!(!ok);
    let (ok, out, _) = run(&["--db", &db, "describe"]);
    assert!(
        ok && out.contains("o/mono") && out.contains("python") && out.contains("type/struct"),
        "{out}"
    );
}

fn indexed_db(d: &tempfile::TempDir) -> String {
    let db = d.path().join("g").to_string_lossy().into_owned();
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    for i in 0..30 {
        std::fs::write(src.join(format!("f{i:02}.rs")), "fn foo() { foo(); }\n").unwrap();
    }
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        src.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    assert!(out.contains("files=30"), "{out}");
    db
}

#[test]
fn limit_flags_and_pattern_errors() {
    let d = tempfile::tempdir().unwrap();
    let db = indexed_db(&d);
    let (ok, out, _) = run(&["--db", &db, "symbols", "foo", "--limit", "3", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let r = v["results"].as_array().unwrap();
    assert_eq!(r.len(), 3);
    assert_eq!(r[0]["file"], "f00.rs");
    let (ok, out, _) = run(&["--db", &db, "search", "foo", "--limit", "5", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["results"].as_array().unwrap().len(), 5);
    let (ok, _, err) = run(&["--db", &db, "symbols", "foo", "--limit", "0"]);
    assert!(!ok && err.contains("limit"), "{err}");
    let (ok, _, err) = run(&["--db", &db, "symbols", "**"]);
    assert!(!ok && err.contains("ambiguous"), "{err}");
    let (ok, _, err) = run(&["--db", &db, "symbols", ""]);
    assert!(!ok && err.contains("empty"), "{err}");
    let (ok, _, err) = run(&["--db", &db, "symbols", "foo", "--org", ""]);
    assert!(!ok && err.contains("empty"), "{err}");
    // `other` is a valid generic kind even when nothing of that kind exists.
    let (ok, _, err) = run(&["--db", &db, "symbols", "foo", "--kind", "other"]);
    assert!(ok, "{err}");
}

#[cfg(unix)]
#[test]
fn broken_pipe_is_not_a_panic() {
    use std::process::Stdio;
    let d = tempfile::tempdir().unwrap();
    let db = indexed_db(&d);
    let mut c = Command::new(env!("CARGO_BIN_EXE_memory-graph"))
        .args(["--db", &db, "symbols", "*"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(c.stdout.take()); // close the read end immediately
    let o = c.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!err.contains("panicked"), "{err}");
    assert!(o.status.success(), "{err}");
}

fn write_rust_repo(d: &tempfile::TempDir) -> std::path::PathBuf {
    let src = d.path().join("rs");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(
        src.join("a.rs"),
        "struct S;\nimpl S {\n    fn m(&self) {}\n}\nfn foo() {}\nfn foobar() {}\n",
    )
    .unwrap();
    std::fs::write(src.join("b.rs"), "fn foo() { foo(); }\n").unwrap();
    src
}

fn symbols_json(db: &str, extra: &[&str]) -> Vec<serde_json::Value> {
    let mut a = vec!["--db", db, "symbols"];
    a.extend_from_slice(extra);
    a.push("--json");
    let (ok, out, err) = run(&a);
    assert!(ok, "{out}{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    v["results"].as_array().unwrap().clone()
}

#[test]
fn symbols_trailing_star_and_escaped_star_via_cli() {
    let d = tempfile::tempdir().unwrap();
    let src = write_rust_repo(&d);
    let db = d.path().join("g").to_string_lossy().into_owned();
    assert!(
        run(&[
            "--db",
            &db,
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            src.to_str().unwrap()
        ])
        .0
    );
    let names = |p: &str| -> Vec<String> {
        symbols_json(&db, &[p])
            .iter()
            .map(|x| x["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(names("foo*"), ["foo", "foobar", "foo"]);
    assert_eq!(names("foo"), ["foo", "foo"]);
    // `foo\*` is the literal name `foo*`: nothing is indexed under it.
    assert!(names("foo\\*").is_empty());
    // Documented edges.
    let (ok, _, err) = run(&["--db", &db, "symbols", "foo\\**"]);
    assert!(!ok && err.contains("ambiguous"), "{err}");
    assert!(names("foo\\").is_empty());
}

#[test]
fn kind_other_and_case_insensitive_kinds_match_real_symbols() {
    let d = tempfile::tempdir().unwrap();
    let src = write_rust_repo(&d);
    let db = d.path().join("g").to_string_lossy().into_owned();
    assert!(
        run(&[
            "--db",
            &db,
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            src.to_str().unwrap()
        ])
        .0
    );
    // The `impl S` block is generic kind `other`, language kind `impl`.
    for k in ["other", "Other", "OTHER", "impl", "IMPL"] {
        let r = symbols_json(&db, &["*", "--kind", k]);
        assert_eq!(r.len(), 1, "{k}: {r:?}");
        assert_eq!(r[0]["lang_kind"], "impl");
    }
    let r = symbols_json(&db, &["*", "--kind", "Function", "--language", "RUST"]);
    assert_eq!(r.len(), 3, "{r:?}");
    let (ok, _, err) = run(&["--db", &db, "symbols", "*", "--kind", "nosuchkind"]);
    assert!(!ok && err.contains("nosuchkind"), "{err}");
    // Search's --symbol-kind is case-insensitive too.
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "search",
        "S",
        "--grain",
        "symbol",
        "--symbol-kind",
        "IMPL",
        "--json",
    ]);
    assert!(ok, "{out}{err}");
}

#[test]
fn help_distinguishes_token_class_from_symbol_kind_and_documents_pattern_edges() {
    let (ok, out, _) = run(&["search", "--help"]);
    assert!(ok);
    let flat = out.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("Token class (NOT a symbol kind"), "{out}");
    assert!(flat.contains("symbol kind"), "{out}");
    let (ok, out, _) = run(&["symbols", "--help"]);
    assert!(ok);
    let flat = out.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("token class"), "{out}");
    assert!(flat.contains("case-insensitive"), "{out}");
    assert!(flat.contains("rejected as ambiguous"), "{out}");
    assert!(flat.contains("trailing backslash"), "{out}");
}

#[test]
fn directory_batch_ingest_matches_individual_index_file() {
    let d = tempfile::tempdir().unwrap();
    let src = write_rust_repo(&d);
    std::fs::write(src.join("c.txt"), "hello foo world\n").unwrap();
    let db_a = d.path().join("a").to_string_lossy().into_owned();
    let db_b = d.path().join("b").to_string_lossy().into_owned();
    assert!(
        run(&[
            "--db",
            &db_a,
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            src.to_str().unwrap()
        ])
        .0
    );
    for f in ["a.rs", "b.rs", "c.txt"] {
        let p = src.join(f);
        // index-file stores the path as given; run from the directory for relative paths.
        let o = Command::new(env!("CARGO_BIN_EXE_memory-graph"))
            .current_dir(&src)
            .args(["--db", &db_b, "index-file", "--org", "o", "--repo", "r", f])
            .output()
            .unwrap();
        assert!(o.status.success(), "{p:?}");
    }
    let dump = |db: &str| {
        let syms = symbols_json(db, &["*"]);
        let (_, toks, _) = run(&["--db", db, "search", "foo", "--json"]);
        let (_, desc, _) = run(&["--db", db, "describe", "--json"]);
        // ADR 0015: a directory run records its extractor hash, index-file
        // does not; the data is what is compared.
        let mut desc: serde_json::Value = serde_json::from_str(desc.trim()).unwrap();
        for r in desc["repos"].as_array_mut().unwrap() {
            r.as_object_mut().unwrap().remove("indexed_extractors_hash");
        }
        (syms, toks, desc)
    };
    assert_eq!(dump(&db_a), dump(&db_b));
}

#[cfg(unix)]
#[test]
fn closed_stdout_is_not_a_panic_for_index_and_index_file() {
    use std::process::Stdio;
    let d = tempfile::tempdir().unwrap();
    let src = write_rust_repo(&d);
    let db = d.path().join("g").to_string_lossy().into_owned();
    let file = src.join("a.rs");
    let cases: [Vec<&str>; 3] = [
        vec![
            "--db",
            &db,
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            src.to_str().unwrap(),
        ],
        vec![
            "--db",
            &db,
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            "--json",
            src.to_str().unwrap(),
        ],
        vec![
            "--db",
            &db,
            "index-file",
            "--org",
            "o",
            "--repo",
            "r",
            file.to_str().unwrap(),
        ],
    ];
    for args in cases {
        let mut c = Command::new(env!("CARGO_BIN_EXE_memory-graph"))
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(c.stdout.take());
        let o = c.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!err.contains("panicked"), "{args:?}: {err}");
        assert!(o.status.success(), "{args:?}: {err}");
    }
}

mod unchanged_files {
    use super::run;

    fn idx(db: &str, extra: &[&str], dir: &std::path::Path) -> serde_json::Value {
        let mut a = vec!["--db", db, "index", "--org", "o", "--repo", "r", "--json"];
        a.extend_from_slice(extra);
        a.push(dir.to_str().unwrap());
        let (ok, out, err) = run(&a);
        assert!(ok, "{out}{err}");
        serde_json::from_str(&out).unwrap()
    }

    #[test]
    fn index_reports_unchanged_and_reindexes_only_what_changed() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("g");
        let db = db.to_str().unwrap();
        let src = d.path().join("src");
        std::fs::create_dir(&src).unwrap();
        for i in 0..5 {
            std::fs::write(src.join(format!("f{i}.rs")), format!("fn f{i}() {{}}\n")).unwrap();
        }
        let v = idx(db, &[], &src);
        assert_eq!(
            (v["files"].as_u64(), v["unchanged"].as_u64()),
            (Some(5), Some(0))
        );
        let v = idx(db, &["--prune"], &src);
        assert_eq!(
            (v["files"].as_u64(), v["unchanged"].as_u64()),
            (Some(5), Some(5))
        );
        assert_eq!(v["pruned"], serde_json::json!([]));
        // Text summary carries the count too.
        let (ok, out, _) = run(&[
            "--db",
            db,
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            src.to_str().unwrap(),
        ]);
        assert!(ok && out.contains("files=5 unchanged=5"), "{out}");
        // Edit one file, delete another: one re-indexed, others skipped, prune still works.
        std::fs::write(src.join("f0.rs"), "fn changed() {}\n").unwrap();
        std::fs::remove_file(src.join("f4.rs")).unwrap();
        let v = idx(db, &["--prune"], &src);
        assert_eq!(
            (v["files"].as_u64(), v["unchanged"].as_u64()),
            (Some(4), Some(3))
        );
        assert_eq!(v["pruned"], serde_json::json!(["f4.rs"]));
        let (ok, out, _) = run(&["--db", db, "symbols", "changed", "--json"]);
        assert!(ok && out.contains("changed"), "{out}");
        let (_, out, _) = run(&["--db", db, "symbols", "f0", "--json"]);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["results"],
            serde_json::json!([]),
            "old symbol gone: {out}"
        );
        // --force --prune alone does not re-index.
        let v = idx(db, &["--prune", "--force"], &src);
        assert_eq!(
            (v["files"].as_u64(), v["unchanged"].as_u64()),
            (Some(4), Some(4))
        );
        // --reindex re-indexes everything.
        let v = idx(db, &["--reindex"], &src);
        assert_eq!(
            (v["files"].as_u64(), v["unchanged"].as_u64()),
            (Some(4), Some(0))
        );
    }

    #[test]
    fn index_file_reports_unchanged_and_reindex_reindexes() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("g");
        let db = db.to_str().unwrap();
        let f = d.path().join("a.rs");
        std::fs::write(&f, "fn a() {}\n").unwrap();
        let go = |extra: &[&str]| {
            let mut a = vec!["--db", db, "index-file", "--org", "o", "--repo", "r"];
            a.extend_from_slice(extra);
            a.push(f.to_str().unwrap());
            let (ok, out, err) = run(&a);
            assert!(ok, "{out}{err}");
            out
        };
        let out = go(&[]);
        assert!(!out.contains("[unchanged]"), "{out}");
        let out = go(&[]);
        assert!(
            out.contains("[unchanged]") && out.contains("symbols=0"),
            "{out}"
        );
        let out = go(&["--reindex"]);
        assert!(
            out.contains("[replaced]") && !out.contains("[unchanged]"),
            "{out}"
        );
        assert!(out.contains("symbols=1"), "{out}");
    }

    #[test]
    fn index_and_index_file_share_extractors_so_files_stay_unchanged() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("g");
        let db = db.to_str().unwrap();
        let src = d.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a.rs"), "fn a() {}\n").unwrap();
        // index-file stores the path as given (known issue), so run it from inside `src`.
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_memory-graph"))
            .current_dir(&src)
            .args([
                "--db",
                db,
                "index-file",
                "--org",
                "o",
                "--repo",
                "r",
                "a.rs",
            ])
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success() && out.contains("symbols=1"), "{out}");
        // Both paths register the Rust extractor: the directory run sees an identical fingerprint.
        let v = idx(db, &[], &src);
        assert_eq!(v["unchanged"].as_u64(), Some(1), "{v}");
        let (_, out, _) = run(&["--db", db, "symbols", "a", "--json"]);
        assert!(out.contains("\"a\""), "{out}");
    }
}

#[test]
fn filter_validation_follows_the_catalog_across_prune_and_reindex() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("lib.rs"), "struct Widget;\nfn new() {}\n").unwrap();
    std::fs::write(root.join("tool.py"), "def go():\n    pass\n").unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let r = root.to_str().unwrap();
    let index = |extra: &[&str]| {
        let mut a = vec!["--db", &db, "index", "--org", "o", "--repo", "r"];
        a.extend_from_slice(extra);
        a.push(r);
        let (ok, out, err) = run(&a);
        assert!(ok, "{out}{err}");
    };
    index(&[]);
    // No filters: nothing to validate, queries just run.
    let (ok, out, _) = run(&["--db", &db, "symbols", "new"]);
    assert!(ok && out.contains("new"), "{out}");
    let (ok, _, _) = run(&["--db", &db, "search", "Widget"]);
    assert!(ok);
    // With filters: values come from what is indexed.
    let (ok, _, _) = run(&["--db", &db, "symbols", "*", "--language", "python"]);
    assert!(ok);
    let (ok, _, err) = run(&["--db", &db, "symbols", "*", "--kind", "bogus"]);
    assert!(!ok && err.contains("kind"), "{err}");
    // Removing the python file (prune) removes the language from validation.
    std::fs::remove_file(root.join("tool.py")).unwrap();
    index(&["--prune"]);
    let (ok, _, err) = run(&["--db", &db, "symbols", "*", "--language", "python"]);
    assert!(!ok && err.contains("languages present"), "{err}");
    // Re-index (forced) keeps the counts stable.
    let (_, before, _) = run(&["--db", &db, "describe", "--json"]);
    index(&["--reindex"]);
    let (_, after, _) = run(&["--db", &db, "describe", "--json"]);
    assert_eq!(before, after);
}

/// Slice 3o: `describe --json` surfaces a repo's crashed/in-progress
/// chunked-ingest batch (ADR 0003 story 3, decision D3, `RepoInfo::open_batch`).
/// A real mid-batch process crash is impractical to script reliably in an
/// e2e test, so this stamps the `open_batch`/`meta.open_batch_id` marker
/// directly on the database via redb -- exercising exactly what a reader
/// observes on disk after a crash, without depending on a specific
/// crash-timing mechanism.
#[test]
fn describe_json_surfaces_a_crashed_batch() {
    use redb::{Database, TableDefinition};
    let d = tempfile::tempdir().unwrap();
    let src = write_rust_repo(&d);
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, o, e) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        src.to_str().unwrap(),
    ]);
    assert!(ok, "{o}{e}");

    // Before corruption: no open batch.
    let (ok, out, _) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok);
    let before: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(before["repos"][0]["open_batch"], false);
    let (ok, out, _) = run(&["--db", &db, "describe"]);
    assert!(ok && !out.contains("WARNING"), "{out}");

    // Stamp the marker directly, as if a chunk committed mid-batch and the
    // process died before the final, marker-clearing chunk.
    let meta = TableDefinition::<&str, u64>::new("meta");
    let open_batch = TableDefinition::<&str, &str>::new("open_batch");
    {
        let raw = Database::open(&db).unwrap();
        let wt = raw.begin_write().unwrap();
        {
            wt.open_table(meta)
                .unwrap()
                .insert("open_batch_id", 0)
                .unwrap();
            let mut ob = wt.open_table(open_batch).unwrap();
            ob.insert("org", "o").unwrap();
            ob.insert("repo", "r").unwrap();
        }
        wt.commit().unwrap();
    }

    // After corruption: describe --json reports it, and human-readable
    // describe prints the warning.
    let (ok, out, err) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok, "{err}");
    let after: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(after["repos"][0]["open_batch"], true, "{after}");
    let (ok, out, err) = run(&["--db", &db, "describe"]);
    assert!(
        ok && out.contains("WARNING") && out.contains("o/r") && out.contains("incomplete ingest"),
        "{out}{err}"
    );
}

/// `export` produces one well-formed JSON line per node through the `Store`
/// trait (not layout-specific).
#[test]
fn export_ndjson_round_trips_node_counts() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("a.rs");
    std::fs::write(
        &f,
        "fn foo() { bar(); }
",
    )
    .unwrap();
    // ADR 0007: a UTF-16LE file (BOM) is indexed, and its File node carries
    // `encoding`; the UTF-8 one carries neither `encoding` nor `lossy`.
    let u16 = d.path().join("b.txt");
    let bytes: Vec<u8> = std::iter::once(0xFEFF_u16)
        .chain("alpha beta\n".encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    std::fs::write(&u16, bytes).unwrap();
    {
        let db = d.path().join("g.redb");
        for file in [&f, &u16] {
            let (ok, out, err) = run(&[
                "--db",
                db.to_str().unwrap(),
                "index-file",
                "--org",
                "o",
                "--repo",
                "r",
                file.to_str().unwrap(),
            ]);
            assert!(ok, "{out}{err}");
        }

        let out_path = d.path().join("g.ndjson");
        let (ok, _, err) = run(&[
            "--db",
            db.to_str().unwrap(),
            "export",
            "--out",
            out_path.to_str().unwrap(),
        ]);
        assert!(ok, "{err}");
        let text = std::fs::read_to_string(&out_path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(!lines.is_empty());
        let mut kinds: std::collections::BTreeMap<String, usize> = Default::default();
        for line in &lines {
            let v: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|e| {
                panic!("line is not well-formed JSON: {e}: {line}");
            });
            *kinds
                .entry(v["kind"].as_str().unwrap().to_string())
                .or_default() += 1;
            if v["kind"] == "file" {
                let name = v["name"].as_str().unwrap();
                let enc = v.get("encoding").and_then(|e| e.as_str());
                if name.ends_with("b.txt") {
                    assert_eq!(enc, Some("UTF-16LE"), "{line}");
                } else {
                    assert_eq!(enc, None, "{line}");
                }
                assert!(v.get("lossy").is_none(), "lossy only when set: {line}");
                // The line reads back as the store's node type.
                let n: graph_core::Node = serde_json::from_str(line).unwrap();
                assert_eq!(n.encoding.as_deref(), enc);
            }
        }
        assert_eq!(kinds.get("org").copied().unwrap_or(0), 1, "{kinds:?}");
        assert_eq!(kinds.get("repo").copied().unwrap_or(0), 1, "{kinds:?}");
        assert_eq!(kinds.get("file").copied().unwrap_or(0), 2, "{kinds:?}");
        assert!(kinds.get("token").copied().unwrap_or(0) > 0, "{kinds:?}");
    }
}

/// Index `dir` with `--json` and the given extra flags; returns the summary
/// without `elapsed_ms`, and the stderr.
fn index_json(db: &str, dir: &str, extra: &[&str]) -> (serde_json::Value, String) {
    let mut args = vec!["--db", db, "index", "--org", "o", "--repo", "r", "--json"];
    args.extend_from_slice(extra);
    args.push(dir);
    let (ok, out, err) = run(&args);
    assert!(ok, "{out}{err}");
    let mut v: serde_json::Value = serde_json::from_str(&out).expect("stdout is pure JSON");
    v.as_object_mut().unwrap().remove("elapsed_ms");
    (v, err)
}

/// With `--deterministic` (fixed batches), parallel parsing still commits in
/// walk order, so the database file and the summary are byte-identical for
/// any `--jobs`: first index, forced re-index, unchanged.
#[test]
fn index_is_identical_for_any_jobs() {
    let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/corpus");
    let corpus = corpus.to_str().unwrap();
    {
        let d = tempfile::tempdir().unwrap();
        let mut dbs = Vec::new();
        let mut sums = Vec::new();
        for jobs in ["1", "8"] {
            let db = d.path().join(format!("g{jobs}"));
            let db = db.to_str().unwrap();
            let (first, _) = index_json(db, corpus, &["--deterministic", "--jobs", jobs]);
            let (again, _) = index_json(
                db,
                corpus,
                &["--deterministic", "--jobs", jobs, "--reindex"],
            );
            let (skip, _) = index_json(db, corpus, &["--deterministic", "--jobs", jobs]);
            assert!(first["files"].as_u64().unwrap() > 100, "{first}");
            assert_eq!(skip["unchanged"], skip["files"], "{skip}");
            sums.push((first, again, skip));
            dbs.push(std::fs::read(db).unwrap());
        }
        assert_eq!(sums[0], sums[1], "summaries differ");
        assert!(dbs[0] == dbs[1], "database files differ");
    }
}

/// `--progress` draws on stderr only: stdout stays the pure JSON summary.
#[test]
fn progress_keeps_stdout_clean() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir(&root).unwrap();
    for i in 0..20 {
        std::fs::write(root.join(format!("f{i}.rs")), format!("fn f{i}() {{}}\n")).unwrap();
    }
    std::fs::write(root.join("bin.dat"), b"a\0b").unwrap();
    let root = root.to_str().unwrap();
    let db = |n: &str| d.path().join(n).to_string_lossy().into_owned();
    let (quiet, qerr) = index_json(&db("a"), root, &["--no-progress", "-j", "3"]);
    let (shown, _) = index_json(&db("b"), root, &["--progress", "-j", "3"]);
    assert_eq!(quiet, shown);
    assert_eq!(quiet["files"], 20);
    assert!(qerr.is_empty(), "no progress output: {qerr}");
    let (ok, _, err) = run(&[
        "index",
        "--progress",
        "--no-progress",
        "--org",
        "o",
        "--repo",
        "r",
        root,
    ]);
    assert!(!ok && err.contains("cannot be used with"), "{err}");
}

/// The default (adaptive group commit: transaction sizes follow timing)
/// stores the same content as `--deterministic` whatever the thread count or
/// memory budget: the exports and summaries match exactly.
#[test]
fn adaptive_commit_stores_the_same_content() {
    let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/corpus");
    let corpus = corpus.to_str().unwrap();
    {
        let d = tempfile::tempdir().unwrap();
        let mut seen = Vec::new();
        for flags in [
            vec!["--deterministic", "-j", "1"],
            vec!["-j", "8"],
            vec!["-j", "3", "--memory", "64K"],
            // The least budget `--deterministic` accepts (one fixed batch).
            vec!["--deterministic", "-j", "2", "--memory", "32M"],
        ] {
            let db = d.path().join(format!("g{}", seen.len()));
            let db = db.to_str().unwrap();
            let (sum, _) = index_json(db, corpus, &flags);
            let (ok, export, err) = run(&["--db", db, "export"]);
            assert!(ok, "{err}");
            seen.push((flags, sum, export));
        }
        for w in seen.windows(2) {
            assert_eq!(w[0].1, w[1].1, "{:?} vs {:?} summary", w[0].0, w[1].0);
            assert!(w[0].2 == w[1].2, "{:?} vs {:?} export", w[0].0, w[1].0);
        }
    }
}

/// `sysinfo` prints what the probes see (CPUs, memory with its source or
/// the cause of its absence, the starting budget, the volume), as text and
/// as JSON, and `index --stats` names the memory source too. On the
/// platforms with a probe (Linux, macOS, Windows) memory must be known.
#[test]
fn sysinfo_reports_the_probes() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb").to_string_lossy().into_owned();
    let (ok, out, err) = run(&["--db", &db, "sysinfo"]);
    assert!(ok, "{out}{err}");
    assert!(out.starts_with("cpus: "), "{out}");
    // "budget: " plain, or "index budget (after N page cache): " when the
    // page cache is subtracted (#236).
    assert!(
        out.contains("\nbudget: ") || out.contains("\nindex budget (after "),
        "{out}"
    );
    assert!(out.contains("\ndisk ("), "{out}");
    let (ok, out, err) = run(&["--db", &db, "sysinfo", "--json", "--memory", "3G"]);
    assert!(ok, "{out}{err}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("stdout is pure JSON");
    assert!(v["cpus"].as_u64().unwrap() >= 1, "{v}");
    assert_eq!(v["budget"]["bytes"], 3u64 << 30, "{v}");
    assert_eq!(v["budget"]["reason"], "fixed by --memory", "{v}");
    assert!(v["disk"]["total"].as_u64().unwrap() > 0, "{v}");
    assert!(v["disk"]["source"].is_string(), "{v}");
    let m = &v["memory"];
    if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        assert!(m["total"].as_u64().unwrap() > 0, "{v}");
        assert!(m["available"].as_u64().unwrap() > 0, "{v}");
        assert!(m["rss"].as_u64().unwrap() > 0, "{v}");
        assert!(!m["source"].as_str().unwrap().is_empty(), "{v}");
        assert!(m["error"].is_null(), "{v}");
    } else {
        assert!(m["total"].is_null(), "{v}");
        assert!(
            m["error"]
                .as_str()
                .unwrap()
                .starts_with("unsupported platform"),
            "{v}"
        );
    }
    // `index --stats` names the same source, and the JSON carries it.
    let root = d.path().join("src");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("a.rs"), "fn a() {}\n").unwrap();
    let root = root.to_str().unwrap();
    let (ok, _, err) = run(&[
        "--db", &db, "index", "--org", "o", "--repo", "r", "--stats", root,
    ]);
    assert!(ok, "{err}");
    let (sum, _) = index_json(&db, root, &["--stats", "--reindex"]);
    if let Some(src) = m["source"].as_str() {
        assert!(err.contains(&format!("  [{src}]")), "{err}");
        assert_eq!(sum["stats"]["memory"]["source"], src, "{sum}");
    } else {
        assert!(err.contains("memory: free RAM unknown ("), "{err}");
        assert_eq!(sum["stats"]["memory"]["error"], m["error"], "{sum}");
    }
}

/// `--stats` adds a per-stage table on stderr (a `stats` object with
/// `--json`), and `--trace` writes a valid Chrome trace.
#[test]
fn stats_and_trace() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir(&root).unwrap();
    for i in 0..30 {
        std::fs::write(root.join(format!("f{i}.rs")), format!("fn f{i}() {{}}\n")).unwrap();
    }
    let root = root.to_str().unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let trace = d.path().join("t.json").to_string_lossy().into_owned();
    let (sum, _) = index_json(&db, root, &["--stats", "--trace", &trace]);
    let stages = sum["stats"]["stages"].as_array().unwrap();
    let names: Vec<_> = stages
        .iter()
        .map(|s| s["stage"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["walk", "parse", "commit"]);
    assert_eq!(stages[0]["items"], 30);
    assert_eq!(stages[1]["items"], 30);
    assert_eq!(stages[2]["items"], 30);
    let t: serde_json::Value = serde_json::from_slice(&std::fs::read(&trace).unwrap()).unwrap();
    let evs = t["traceEvents"].as_array().unwrap();
    assert!(evs
        .iter()
        .any(|e| e["name"].as_str().unwrap_or("").starts_with("parsing f")));
    assert!(evs.iter().any(|e| e["name"]
        .as_str()
        .unwrap_or("")
        .starts_with("committing txn")));
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        "--stats",
        "--reindex",
        root,
    ]);
    assert!(ok, "{err}");
    assert!(out.starts_with("indexed o/r"), "stdout unchanged: {out}");
    assert!(
        err.contains("stage") && err.contains("commit") && err.contains("sizing:"),
        "{err}"
    );
}

/// Source bytes in flight never exceed `--memory` (unless one file alone is
/// bigger): held bytes stay counted until their transaction commits.
#[test]
fn memory_budget_bounds_bytes_in_flight() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir(&root).unwrap();
    for i in 0..200 {
        let body = format!("fn f{i}() {{ {} }}\n", "let x = 1; ".repeat(200));
        std::fs::write(root.join(format!("f{i:03}.rs")), body).unwrap();
    }
    let root = root.to_str().unwrap();
    // `--deterministic` needs at least one fixed batch of budget (#88).
    for mode in [
        &["--memory", "16K", "-j", "8"][..],
        &["--memory", "32M", "--deterministic", "-j", "8"][..],
    ] {
        let db = d.path().join(format!("g{}", mode.len()));
        let mut flags = vec!["--stats"];
        flags.extend_from_slice(mode);
        let (sum, _) = index_json(db.to_str().unwrap(), root, &flags);
        assert_eq!(sum["files"], 200, "{sum}");
        let peak = sum["stats"]["peak_in_flight"].as_u64().unwrap();
        let cap = sum["stats"]["memory_budget"].as_u64().unwrap();
        // A parse stack bigger than the whole budget (in debug, these
        // files plan a 16 MiB+ thread) goes through alone, like a file
        // bigger than the budget (#254), so it may come on top.
        let scratch = sum["stats"]["memory"]["scratch_peak"].as_u64().unwrap();
        if scratch <= cap {
            assert!(peak <= cap, "{mode:?}: peak {peak} > budget {cap}");
        } else {
            // At most one stack over the cap, never a byte overrun.
            // touched(MAX_PARSE_STACK): the 2 GiB cap over its 3x margin.
            let one = (2u64 << 30) / 3;
            assert!(scratch <= one, "{mode:?}: scratch {scratch} > one stack");
            assert!(
                peak <= cap + scratch,
                "{mode:?}: peak {peak} > budget {cap} + scratch {scratch}"
            );
        }
        if !mode.contains(&"--deterministic") {
            assert_eq!(cap, 16 * 1024, "adaptive keeps the requested budget");
            assert!(sum["stats"]["transactions"].as_u64().unwrap() > 1);
        }
    }
}

/// `--memory 25%` (also via `MEMORY_GRAPH_MEMORY`) budgets a share of the
/// free memory above the 20% kept for the OS, re-sampled during the run,
/// and `--stats` reports it.
#[test]
fn memory_share_follows_free_ram() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir(&root).unwrap();
    for i in 0..40 {
        std::fs::write(root.join(format!("f{i}.rs")), format!("fn f{i}() {{}}\n")).unwrap();
    }
    let root = root.to_str().unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (sum, _) = index_json(&db, root, &["--stats", "--memory", "10%"]);
    let m = &sum["stats"]["memory"];
    let total = m["total"].as_u64();
    if let (Some(total), Some(avail)) = (total, m["available"].as_u64()) {
        let cap = m["budget_max"].as_u64().unwrap();
        // At most 10% of what was free above the reserve, divided by the
        // measured growth per source byte, plus the floor.
        // The estimate starts at INITIAL_EXPANSION and settles at the
        // measured value (a running average, so it can wobble a little on
        // the way), which puts the cap under the bound at the lower of the
        // two.
        let growth = m["expansion"].as_f64().unwrap();
        assert!((1.0..=64.0).contains(&growth), "{m}");
        let growth = growth.min(graph_cli::sysinfo::INITIAL_EXPANSION);
        let bound = (((avail + sum["stats"]["peak_in_flight"].as_u64().unwrap())
            .saturating_sub(total / 5)) as f64
            / 10.0
            / growth) as u64;
        // `available` is the end-of-run sample: allow free memory to have
        // moved by a quarter meanwhile (other tests run alongside).
        // The floor scales with the host (#94): 256M on big hosts, else
        // FLOOR_SHARE of total at the growth estimate (1x..64x over a run).
        use graph_cli::sysinfo::{FLOOR, FLOOR_SHARE};
        let floor_at = |x: f64| FLOOR.min((total as f64 * FLOOR_SHARE / x) as u64);
        let (floor_lo, floor_hi) = (floor_at(64.0), floor_at(1.0));
        assert!(
            cap <= bound.max(floor_hi) * 5 / 4,
            "cap {cap} bound {bound}: {m}"
        );
        let reason = m["reason"].as_str().unwrap();
        // A loaded machine may already be under pressure; then the reason
        // says so and the cap only shrinks.
        if m["pressure_episodes"] == 0 {
            assert!(cap >= floor_lo.min(total / 2), "{m}");
            assert!(reason.contains("10%"), "{m}");
        } else {
            assert!(reason.contains("pressure"), "{m}");
        }
    } else {
        assert!(m["reason"].as_str().unwrap().contains("unknown"), "{m}");
    }
    // Everything in flight was released by the end.
    assert_eq!(m["footprint_in_flight"], 0, "{m}");
    // The environment variable is the default for --memory.
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_memory-graph"))
        .env("MEMORY_GRAPH_MEMORY", "16K")
        .args([
            "--db",
            &db,
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            "--json",
            "--stats",
            "--reindex",
            root,
        ])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["stats"]["memory_budget"], 16 * 1024, "{v}");
    assert_eq!(v["stats"]["memory"]["reason"], "fixed by --memory");
    let (ok, _, err) = run(&[
        "index", "--memory", "150%", "--org", "o", "--repo", "r", root,
    ]);
    assert!(!ok && err.contains("at most 100"), "{err}");
}

/// ADR 0007 C8 (epic story 43): the encodings of indexed files show in
/// `index --stats` (transcoded and lossy counts), `describe` (text and
/// `--json`, per repo), `symbols` and `search --json` (per hit's file, only
/// when not UTF-8).
#[test]
fn encodings_show_in_stats_describe_symbols_and_search() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a.rs"), "fn plain() { shared(); }\n").unwrap();
    let wide: Vec<u8> = std::iter::once(0xFEFF_u16)
        .chain("fn wide() { shared(); }\n".encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    std::fs::write(src.join("w.rs"), wide).unwrap();
    let latin = "// Kundennummer f\u{fc}r das Caf\u{e9}: cr\u{e8}me br\u{fb}l\u{e9}e, na\u{ef}ve r\u{e9}sum\u{e9}, d\u{e9}j\u{e0} vu, \u{e0} la carte\nshared caf\u{e9}\n";
    let (bytes, _, bad) = encoding_rs::WINDOWS_1252.encode(latin);
    assert!(!bad);
    std::fs::write(src.join("l.txt"), &bytes).unwrap();
    let db = d.path().join("g.redb").display().to_string();
    let s = src.display().to_string();

    let (ok, out, err) = run(&[
        "--db", &db, "index", "--org", "o", "--repo", "r", "--json", "--stats", &s,
    ]);
    assert!(ok, "{out}{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["stats"]["transcoded"], 2, "{v}");
    assert_eq!(v["stats"]["lossy"], 0, "{v}");
    // Text mode (a re-run: unchanged files still count).
    let (ok, out, err) = run(&[
        "--db", &db, "index", "--org", "o", "--repo", "r", "--stats", &s,
    ]);
    assert!(ok, "{out}{err}");
    assert!(err.contains("encodings: transcoded=2 lossy=0"), "{err}");
    // Without --stats, nothing about encodings.
    let (ok, out, err) = run(&["--db", &db, "index", "--org", "o", "--repo", "r", &s]);
    assert!(
        ok && !err.contains("transcoded") && !out.contains("transcoded"),
        "{out}{err}"
    );

    let (ok, out, err) = run(&["--db", &db, "describe"]);
    assert!(ok, "{err}");
    assert!(
        out.contains("  encodings: utf-8 1, UTF-16LE 1, windows-1252 1 (lossy 0)"),
        "{out}"
    );
    let (ok, out, err) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(
        v["repos"][0]["encodings"],
        serde_json::json!({"UTF-16LE": 1, "windows-1252": 1}),
        "{v}"
    );
    assert_eq!(v["repos"][0]["lossy"], 0, "{v}");

    let (ok, out, err) = run(&["--db", &db, "symbols", "wide", "--json"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["results"][0]["encoding"], "UTF-16LE", "{v}");
    assert!(v["results"][0].get("lossy").is_none(), "{v}");
    let (ok, out, err) = run(&["--db", &db, "symbols", "plain", "--json"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert!(v["results"][0].get("encoding").is_none(), "{v}");
    let (ok, out, err) = run(&["--db", &db, "symbols", "wide"]);
    assert!(
        ok && out.trim_end().ends_with("\tencoding=UTF-16LE"),
        "{out}{err}"
    );
    let (ok, out, err) = run(&["--db", &db, "symbols", "plain"]);
    assert!(ok && !out.contains("encoding="), "{out}{err}");

    let (ok, out, err) = run(&["--db", &db, "search", "shared", "--grain", "file", "--json"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let hits = v["results"].as_array().unwrap();
    assert_eq!(hits.len(), 3, "{v}");
    for h in hits {
        let want = match h["file"].as_str().unwrap() {
            "a.rs" => None,
            "w.rs" => Some("UTF-16LE"),
            "l.txt" => Some("windows-1252"),
            f => panic!("{f}"),
        };
        assert_eq!(h.get("encoding").and_then(|e| e.as_str()), want, "{h}");
    }
    let (ok, out, err) = run(&["--db", &db, "search", "shared", "--grain", "repo", "--json"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert!(v["results"][0].get("encoding").is_none(), "{v}");
}

/// #90: `index --reindex --compact` compacts only after a run that replaced
/// files, keeps stdout one JSON document under `--json`, needs `--reindex`,
/// and is refused over `--server` before connecting.
#[test]
fn index_reindex_compact() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a.rs"), "fn alpha() {}\n").unwrap();
    std::fs::write(src.join("b.txt"), "beta gamma\n").unwrap();
    let empty = d.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let db = d.path().join("g.redb").display().to_string();
    let s = src.display().to_string();
    let e = empty.display().to_string();
    let idx = |extra: &[&str], dir: &str| {
        let mut args = vec!["--db", &db, "index", "--org", "o", "--repo", "r"];
        args.extend_from_slice(extra);
        args.push(dir);
        run(&args)
    };
    // Into an empty database nothing is replaced: no compaction.
    let (ok, out, err) = idx(&["--reindex", "--compact"], &s);
    assert!(ok, "{out}{err}");
    assert!(!out.contains("compact:"), "fresh: {out}");
    // What queries answer before the reindex + compact must not change.
    let answers = || {
        let mut v = Vec::new();
        for args in [
            vec!["--db", db.as_str(), "search", "alpha", "--json"],
            vec!["--db", db.as_str(), "search", "beta", "--json"],
            vec!["--db", db.as_str(), "describe", "--json"],
        ] {
            let (ok, out, err) = run(&args);
            assert!(ok, "{args:?}: {err}");
            v.push(out);
        }
        v
    };
    let before = answers();
    // A real replace reaches the compact decision, with no hint left over.
    // This store is far below the few MiB a compact rebuilds even a tiny
    // store to, so it skips with the default threshold (#349) and names the
    // way to force it; size_gate's corpus run checks a real compact.
    let (ok, out, err) = idx(&["--reindex", "--compact"], &s);
    assert!(ok, "{out}{err}");
    assert!(
        out.contains("compact: skipped, estimated reclaim ")
            && out.contains("vacuum --compact --force-compact"),
        "{out}"
    );
    assert!(!err.contains("hint:"), "{err}");
    assert_eq!(
        answers(),
        before,
        "answers changed after --reindex --compact"
    );
    // Nothing indexed (an empty tree): nothing replaced, no compaction.
    let (ok, out, err) = idx(&["--reindex", "--compact"], &e);
    assert!(ok, "{out}{err}");
    assert!(!out.contains("compact:"), "no-op: {out}");
    // --json: stdout stays one JSON document; the compact line is on stderr.
    let (ok, out, err) = idx(&["--reindex", "--compact", "--json"], &s);
    assert!(ok, "{out}{err}");
    serde_json::from_str::<serde_json::Value>(out.trim()).expect("stdout is JSON");
    assert!(err.contains("compact: "), "{err}");
    // The store still answers after compaction.
    let (ok, out, err) = run(&["--db", &db, "search", "alpha"]);
    assert!(ok && out.contains("alpha"), "{out}{err}");
    // --compact needs --reindex.
    let (ok, _, err) = idx(&["--compact"], &s);
    assert!(!ok && err.contains("--reindex"), "{err}");
    // Embedded only: refused over --server, before connecting.
    let (ok, _, err) = run(&[
        "--server",
        "http://127.0.0.1:1",
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        "--reindex",
        "--compact",
        &s,
    ]);
    assert!(!ok, "{err}");
    assert!(
        err.contains("--compact is embedded-only") && err.contains("vacuum --compact"),
        "{err}"
    );
}

/// Issue #269's second sample (ADR 0010 D4, story 57): `symbols widget`
/// finds `public class Widget { }`, so do `WIDGET` and `WID*`, and
/// `--exact-case` keeps the old, case-sensitive answer.
#[test]
fn symbols_lookup_is_case_insensitive_by_default() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("Widget.cs"), "public class Widget { }\n").unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    for pattern in ["widget", "WIDGET", "WID*", "Widget"] {
        let (ok, out, err) = run(&["--db", &db, "symbols", pattern]);
        assert!(ok, "{pattern}: {err}");
        assert!(out.starts_with("o/r/Widget.cs:1:14\t"), "{pattern}: {out}");
        assert_eq!(out.lines().count(), 1, "{pattern}: {out}");
    }
    let (ok, out, err) = run(&["--db", &db, "symbols", "--exact-case", "widget"]);
    assert!(ok, "{err}");
    assert!(!out.contains("Widget.cs"), "{out}");
    let (ok, out, err) = run(&["--db", &db, "symbols", "--exact-case", "Widget"]);
    assert!(ok, "{err}");
    assert!(out.starts_with("o/r/Widget.cs:1:14\t"), "{out}");
}

/// Stories 59 and 68 / issue #278: the documented matching rules on
/// `public class Gadget { }` (docs/guide/querying.md, "What matches").
/// Prefix, case-insensitive, infix (`*get*`) and suffix (`*dget`) symbol
/// lookups find it; a bare fragment and a partial `search` token do not.
#[test]
fn symbols_prefix_and_infix_match_but_a_bare_fragment_does_not() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("Gadget.cs"), "public class Gadget { }\n").unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    for (args, found) in [
        (&["symbols", "Gadget"][..], true),
        (&["symbols", "gadget"][..], true),
        (&["symbols", "Gad*"][..], true),
        (&["symbols", "gad*"][..], true),
        (&["symbols", "--exact-case", "Gad*"][..], true),
        (&["symbols", "--exact-case", "gad*"][..], false),
        (&["symbols", "*"][..], true),
        (&["symbols", "Get"][..], false),
        (&["symbols", "dget"][..], false),
        (&["symbols", "*dget"][..], true),
        (&["symbols", "*get*"][..], true),
        (&["symbols", "*GET*"][..], true),
        (&["symbols", "--exact-case", "*Get*"][..], false),
        (&["symbols", "--exact-case", "*get*"][..], true),
        (&["symbols", "*gad"][..], false),
        (&["search", "Gadget"][..], true),
        (&["search", "Gad"][..], false),
        (&["search", "gadget"][..], false),
        (&["search", "Gad*"][..], false),
    ] {
        let mut full = vec!["--db", db.as_str()];
        full.extend_from_slice(args);
        let (ok, out, err) = run(&full);
        assert!(ok, "{args:?}: {err}");
        assert_eq!(out.contains("Gadget.cs"), found, "{args:?}: {out}");
    }
}

/// ADR 0013: `auth check` exit codes. 0 for a valid pair, with or without
/// --explain and whatever the decision; 1 for an invalid pair; an
/// unreadable file is an error (non-zero).
#[test]
fn auth_check_exit_codes() {
    let d = tempfile::tempdir().unwrap();
    let toks = d.path().join("tokens.toml");
    let pols = d.path().join("policies.cedar");
    let t = toks.to_str().unwrap();
    let p = pols.to_str().unwrap();
    let (ok, _, e) = run(&[
        "auth",
        "new-token",
        "--id",
        "ci",
        "--role",
        "write",
        "--append",
        t,
    ]);
    assert!(ok, "{e}");
    std::fs::write(
        &pols,
        "@id(\"web\")\npermit(principal == Token::\"ci\", action == Action::\"index\", resource == Repo::\"acme/web\");\n",
    )
    .unwrap();
    let code = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_memory-graph"))
            .args(args)
            .output()
            .unwrap()
    };
    let o = code(&["auth", "check", "--tokens", t, "--policies", p]);
    assert_eq!(o.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&o.stdout).starts_with("ok: 1 policies"));
    let o = code(&[
        "auth",
        "check",
        "--tokens",
        t,
        "--policies",
        p,
        "--explain",
        "ci",
        "index",
        "Repo::\"acme/web\"",
    ]);
    assert_eq!(o.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&o.stdout).contains("allow:"));
    let o = code(&[
        "auth",
        "check",
        "--tokens",
        t,
        "--policies",
        p,
        "--explain",
        "ci",
        "index",
        "Repo::\"acme/api\"",
    ]);
    assert_eq!(o.status.code(), Some(0), "a deny still exits 0");
    assert!(String::from_utf8_lossy(&o.stdout).contains("deny:"));
    std::fs::write(
        &pols,
        "@id(\"bad\")\npermit(principal, action, resource) when { true };",
    )
    .unwrap();
    let o = code(&["auth", "check", "--tokens", t, "--policies", p]);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("@id `bad`") && err.contains("line 2"), "{err}");
    let missing = d.path().join("nope.cedar");
    let o = code(&[
        "auth",
        "check",
        "--tokens",
        t,
        "--policies",
        missing.to_str().unwrap(),
    ]);
    assert!(!o.status.success());
}

/// ADR 0015 with `--db`: `index --revision` records the revision and this
/// binary's extractors hash; `describe` (JSON and text) shows them; a run
/// without `--revision` clears the revision and keeps the hash; an empty
/// directory and an all-unchanged run still record; a run spread over many
/// store batches (`--deterministic` with more files than a batch) records
/// once, at its end.
#[test]
fn index_revision_is_recorded_and_described_embedded() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    for i in 0..300 {
        std::fs::write(src.join(format!("f{i}.rs")), format!("fn f{i}() {{}}\n")).unwrap();
    }
    let db = d.path().join("g.redb").display().to_string();
    let s = src.display().to_string();
    let index = |dir: &str, extra: &[&str]| {
        let mut a = vec!["--db", &db, "index", "--org", "o", "--repo", "r"];
        a.extend_from_slice(extra);
        a.push(dir);
        let (ok, out, err) = run(&a);
        assert!(ok, "{out}{err}");
    };
    let repo = || -> serde_json::Value {
        let (ok, out, err) = run(&["--db", &db, "describe", "--json"]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["repos"][0].clone()
    };
    // Before any recording run the fields are absent.
    let (ok, _, err) = run(&[
        "--db",
        &db,
        "index-file",
        "--org",
        "o",
        "--repo",
        "r",
        &format!("{s}/f0.rs"),
    ]);
    assert!(ok, "{err}");
    let r = repo();
    assert!(
        r.get("indexed_revision").is_none() && r.get("indexed_extractors_hash").is_none(),
        "{r}"
    );
    index(&s, &["--revision", "37f0630c", "--deterministic"]);
    let r = repo();
    assert_eq!(r["indexed_revision"], "37f0630c", "{r}");
    assert_eq!(r["open_batch"], false);
    let hash = r["indexed_extractors_hash"].as_str().unwrap().to_string();
    assert_eq!(hash.len(), 64, "{r}");
    let (_, text, _) = run(&["--db", &db, "describe"]);
    assert!(
        text.contains(&format!("indexed: revision 37f0630c, extractors {hash}")),
        "{text}"
    );
    // All unchanged: still a completed run.
    index(&s, &["--revision", "next"]);
    assert_eq!(repo()["indexed_revision"], "next");
    // Without --revision: cleared, the hash stays.
    index(&s, &[]);
    let r = repo();
    assert!(r.get("indexed_revision").is_none(), "{r}");
    assert_eq!(r["indexed_extractors_hash"], hash.as_str());
    let (_, text, _) = run(&["--db", &db, "describe"]);
    assert!(text.contains("indexed: revision (none)"), "{text}");
    // An empty directory records too.
    let empty = d.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "e",
        "--revision",
        "e1",
        empty.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let (_, out, _) = run(&["--db", &db, "describe", "--repo", "e", "--json"]);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    // An empty run creates no repo, so there is nothing to describe (and
    // no record is kept for it).
    assert_eq!(v["repos"], serde_json::json!([]), "{out}");
    // An existing repo whose run finds nothing to index still records:
    // every file of `r` is now ignored.
    std::fs::write(src.join(".gitignore"), "*.rs\n").unwrap();
    index(&s, &["--revision", "ignored-all"]);
    assert_eq!(repo()["indexed_revision"], "ignored-all");
    // An empty or whitespace-only revision is a usage error (exit 2).
    for rev in ["", "  \t"] {
        let o = Command::new(env!("CARGO_BIN_EXE_memory-graph"))
            .args([
                "--db",
                &db,
                "index",
                "--org",
                "o",
                "--repo",
                "r",
                "--revision",
                rev,
                &s,
            ])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "{rev:?}: {err}");
        assert!(err.contains("revision"), "{err}");
    }
    assert_eq!(repo()["indexed_revision"], "ignored-all", "nothing written");
}

/// Issue #411: Terraform and HCL files get symbols, so the searches from the
/// issue (`*cdn*`, `*cloudfront*`, `*redirect*`, `*maintenance*`) find them,
/// with `--language tf` and without, and a `.tf` file has an outline.
#[test]
fn terraform_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("infra");
    std::fs::create_dir_all(&root).unwrap();
    let fixtures =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../graph-lang-hcl/tests/fixtures");
    for f in ["main.tf", "variables.tf", "outputs.tf"] {
        std::fs::copy(fixtures.join(f), root.join(f)).unwrap();
    }
    std::fs::write(root.join("prod.tfvars"), "region = \"us-west-2\"\n").unwrap();
    std::fs::write(
        root.join("terragrunt.hcl"),
        "include \"root\" {\n  path = find_in_parent_folders()\n}\ninputs = {\n  maintenance_mode = false\n}\n",
    )
    .unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let names = |args: &[&str]| -> Vec<(String, String)> {
        let mut a = vec!["--db", &db, "symbols", "--json"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                (s("name"), s("lang_kind"))
            })
            .collect()
    };
    let has = |hits: &[(String, String)], name: &str, lk: &str| {
        assert!(
            hits.iter().any(|(n, k)| n == name && k == lk),
            "{name}/{lk} not in {hits:?}"
        );
    };
    for lang in [None, Some("tf")] {
        let with = |p: &'static str| -> Vec<(String, String)> {
            match lang {
                Some(l) => names(&[p, "--language", l]),
                None => names(&[p]),
            }
        };
        has(
            &with("*cdn*"),
            "aws_cloudfront_distribution.cdn",
            "resource",
        );
        has(&with("*cdn*"), "cdn_domain", "output");
        has(
            &with("*cloudfront*"),
            "aws_cloudfront_distribution.cdn",
            "resource",
        );
        has(
            &with("*redirect*"),
            "aws_iam_policy_document.redirect",
            "data",
        );
        has(&with("*maintenance*"), "maintenance_page", "module");
    }
    has(
        &names(&["region", "--language", "tf"]),
        "region",
        "variable",
    );
    has(
        &names(&["region", "--language", "tf"]),
        "region",
        "attribute",
    );
    has(&names(&["root", "--language", "hcl"]), "root", "include");
    has(&names(&["*", "--file", "main.tf"]), "bucket_name", "local");
    assert!(names(&["*", "--file", "outputs.tf"]).len() == 2);
}

/// Issue #429: Markdown, reStructuredText and AsciiDoc headings and CSS /
/// SCSS selectors, variables and at-rules are symbols, found by `symbols`
/// with and without `--language`; `.markdown` files are language `md` and
/// `.asciidoc` files `adoc`.
#[test]
fn docs_and_styles_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("site");
    std::fs::create_dir_all(&root).unwrap();
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let docs = manifest.join("../graph-lang-docs/tests/fixtures");
    for f in ["guide.md", "guide.rst", "guide.adoc"] {
        std::fs::copy(docs.join(f), root.join(f)).unwrap();
    }
    let css = manifest.join("../graph-lang-css/tests/fixtures");
    for f in ["site.css", "theme.scss"] {
        std::fs::copy(css.join(f), root.join(f)).unwrap();
    }
    std::fs::write(root.join("CHANGES.markdown"), "# Changelog\n\n## v1.0\n").unwrap();
    std::fs::write(root.join("api.asciidoc"), "= API\n\n== Endpoints\n").unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    // (name, lang_kind, language, file)
    let names = |args: &[&str]| -> Vec<(String, String, String, String)> {
        let mut a = vec!["--db", &db, "symbols", "--json"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                (s("name"), s("lang_kind"), s("language"), s("file"))
            })
            .collect()
    };
    let has = |args: &[&str], name: &str, lk: &str, lang: &str| {
        let hits = names(args);
        assert!(
            hits.iter()
                .any(|(n, k, l, _)| n == name && k == lk && l == lang),
            "{name}/{lk}/{lang} not in {hits:?} for {args:?}"
        );
    };
    has(&["*guide*"], "Memory graph guide", "h1", "md");
    has(&["Querying", "--language", "md"], "Querying", "h2", "md");
    has(&["FAQ", "--language", "md"], "FAQ", "h2", "md");
    has(
        &["Installation", "--language", "rst"],
        "Installation",
        "section",
        "rst",
    );
    has(
        &["install", "--language", "rst"],
        "install",
        "target",
        "rst",
    );
    has(
        &["*Details*", "--language", "adoc"],
        "Details",
        "h3",
        "adoc",
    );
    has(
        &["*btn-primary*", "--language", "css"],
        ".btn-primary, .btn-primary:hover",
        "rule",
        "css",
    );
    has(&["*brand-color"], "--brand-color", "custom_property", "css");
    has(
        &["*max-width*", "--language", "css"],
        "@media (max-width: 600px)",
        "media",
        "css",
    );
    has(
        &["respond", "--language", "scss"],
        "respond",
        "mixin",
        "scss",
    );
    has(
        &["$primary", "--language", "scss"],
        "$primary",
        "variable",
        "scss",
    );
    has(&["%button-base"], "%button-base", "placeholder", "scss");
    // Renamed languages.
    has(&["Changelog", "--language", "md"], "Changelog", "h1", "md");
    has(
        &["Endpoints", "--language", "adoc"],
        "Endpoints",
        "h2",
        "adoc",
    );
    let (ok, _, err) = run(&["--db", &db, "symbols", "*", "--language", "markdown"]);
    assert!(
        !ok && err.contains("no files of language `markdown`"),
        "{err}"
    );
    // Headings in fenced code or comments are not symbols.
    assert!(names(&["*not a heading*"]).is_empty());
    assert!(names(&["*commented*"]).is_empty());
    // Everything in guide.md is under its file.
    assert_eq!(names(&["*", "--file", "guide.md"]).len(), 6);
}

/// Issue #432: YAML, JSON, TOML and INI keys, tables and sections are
/// symbols, found by `symbols` with and without `--language`; `.yml` files
/// are language `yaml`, `.jsonc` files `json` and `.cfg` files `ini`.
#[test]
fn config_and_data_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("repo");
    let wf = root.join(".github/workflows");
    std::fs::create_dir_all(&wf).unwrap();
    let fx = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../graph-lang-config/tests/fixtures");
    std::fs::copy(fx.join("workflow.yml"), wf.join("ci.yml")).unwrap();
    for f in [
        "k8s.yaml",
        "compose.yaml",
        "package.json",
        "Cargo.toml",
        "pyproject.toml",
        "setup.cfg",
        "app.ini",
    ] {
        std::fs::copy(fx.join(f), root.join(f)).unwrap();
    }
    std::fs::copy(fx.join("tsconfig.json"), root.join("tsconfig.jsonc")).unwrap();
    std::fs::write(root.join("app.json5"), "{bareKey: 'v'}\n").unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    // (name, kind, lang_kind, language, file)
    let rows = |args: &[&str]| -> Vec<[String; 5]> {
        let mut a = vec!["--db", &db, "symbols", "--json"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                [
                    s("name"),
                    s("kind"),
                    s("lang_kind"),
                    s("language"),
                    s("file"),
                ]
            })
            .collect()
    };
    let has = |args: &[&str], name: &str, lk: &str, lang: &str| {
        let hits = rows(args);
        assert!(
            hits.iter()
                .any(|r| r[0] == name && r[2] == lk && r[3] == lang),
            "{name}/{lk}/{lang} not in {hits:?} for {args:?}"
        );
    };
    has(&["steps", "--language", "yaml"], "steps", "key", "yaml");
    has(&["runs-on"], "runs-on", "key", "yaml");
    has(
        &["replicas", "--language", "yaml"],
        "replicas",
        "key",
        "yaml",
    );
    has(&["depends_on"], "depends_on", "key", "yaml");
    has(
        &["@angular/core", "--language", "json"],
        "@angular/core",
        "key",
        "json",
    );
    has(
        &["compilerOptions", "--language", "json"],
        "compilerOptions",
        "key",
        "json",
    );
    has(
        &["bareKey", "--language", "json5"],
        "bareKey",
        "key",
        "json5",
    );
    has(
        &["dependencies", "--language", "toml"],
        "dependencies",
        "table",
        "toml",
    );
    has(&["bin", "--language", "toml"], "bin", "array_table", "toml");
    has(&["toml.workspace"], "toml.workspace", "key", "toml");
    has(&["tool.ruff.lint"], "tool.ruff.lint", "table", "toml");
    has(
        &["install_requires", "--language", "ini"],
        "install_requires",
        "key",
        "ini",
    );
    has(&["server", "--language", "ini"], "server", "section", "ini");
    // Tables and sections are modules, keys variables.
    let k = rows(&["package", "--language", "toml"]);
    assert_eq!(k[0][1], "module", "{k:?}");
    let k = rows(&["host", "--language", "ini"]);
    assert_eq!(k[0][1], "variable", "{k:?}");
    // The step keys under `jobs.build.steps` are past the depth cap.
    assert!(rows(&["uses"]).is_empty());
    // `.jsonc` is language `json`, `.cfg` is `ini`: the old names are gone.
    for old in ["jsonc", "cfg"] {
        let (ok, _, err) = run(&["--db", &db, "symbols", "*", "--language", old]);
        assert!(
            !ok && err.contains(&format!("no files of language `{old}`")),
            "{err}"
        );
    }
    assert!(rows(&["*", "--file", "tsconfig.jsonc"]).len() == 6);
}

/// Issue #435: XML (MSBuild, Maven, Android, XAML), Dockerfile and Makefile
/// symbols, found by `symbols` with and without `--language`; `.csproj`,
/// `.xaml` and `.plist` files are language `xml`, `Dockerfile.dev` and
/// `Containerfile` are `dockerfile`, `.mk` files are `make`.
#[test]
fn xml_docker_and_make_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("repo");
    std::fs::create_dir_all(root.join("res")).unwrap();
    let xml =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../graph-lang-xml/tests/fixtures");
    for f in ["Sample.csproj", "pom.xml", "MainWindow.xaml", "Info.plist"] {
        std::fs::copy(xml.join(f), root.join(f)).unwrap();
    }
    std::fs::copy(xml.join("strings.xml"), root.join("res/strings.xml")).unwrap();
    let build =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../graph-lang-build/tests/fixtures");
    std::fs::copy(build.join("Dockerfile"), root.join("Dockerfile")).unwrap();
    std::fs::copy(build.join("Makefile"), root.join("Makefile")).unwrap();
    std::fs::write(
        root.join("Dockerfile.dev"),
        "FROM node:20 AS dev\nARG PORT=3000\n",
    )
    .unwrap();
    std::fs::write(root.join("Containerfile"), "FROM fedora AS base\n").unwrap();
    std::fs::write(
        root.join("rules.mk"),
        "CFLAGS_EXTRA := -g\nrules_mk_target: x\n",
    )
    .unwrap();
    // Not XML: tokens only, no symbols, no error.
    std::fs::write(root.join("legacy.config"), "[main]\nkey = value\n").unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    // (name, kind, lang_kind, language, file)
    let rows = |args: &[&str]| -> Vec<[String; 5]> {
        let mut a = vec!["--db", &db, "symbols", "--json"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                [
                    s("name"),
                    s("kind"),
                    s("lang_kind"),
                    s("language"),
                    s("file"),
                ]
            })
            .collect()
    };
    let has = |args: &[&str], name: &str, kind: &str, lk: &str, lang: &str| {
        let hits = rows(args);
        assert!(
            hits.iter()
                .any(|r| r[0] == name && r[1] == kind && r[2] == lk && r[3] == lang),
            "{name}/{kind}/{lk}/{lang} not in {hits:?} for {args:?}"
        );
    };
    has(
        &["Stamp", "--language", "xml"],
        "Stamp",
        "function",
        "target",
        "xml",
    );
    has(
        &["TargetFramework"],
        "TargetFramework",
        "variable",
        "property",
        "xml",
    );
    has(
        &["Newtonsoft.Json"],
        "Newtonsoft.Json",
        "other",
        "item",
        "xml",
    );
    has(
        &["org.mybatis:mybatis"],
        "org.mybatis:mybatis",
        "other",
        "dependency",
        "xml",
    );
    has(&["OkButton"], "OkButton", "other", "element", "xml");
    has(&["app_name"], "app_name", "other", "element", "xml");
    has(&["CFBundleName"], "CFBundleName", "variable", "key", "xml");
    has(
        &["build", "--language", "dockerfile"],
        "build",
        "module",
        "stage",
        "dockerfile",
    );
    has(&["GOFLAGS"], "GOFLAGS", "variable", "env", "dockerfile");
    has(&["dev"], "dev", "module", "stage", "dockerfile");
    has(&["PORT"], "PORT", "variable", "arg", "dockerfile");
    has(&["base"], "base", "module", "stage", "dockerfile");
    has(
        &["app", "--language", "make"],
        "app",
        "function",
        "rule",
        "make",
    );
    has(&["CFLAGS"], "CFLAGS", "variable", "variable", "make");
    has(
        &["rules_mk_target"],
        "rules_mk_target",
        "function",
        "rule",
        "make",
    );
    // A make rule is a callable: `--kind function` finds it.
    let fns = rows(&["clean", "--kind", "function"]);
    assert!(fns.iter().any(|r| r[3] == "make"), "{fns:?}");
    // Renamed languages are gone; the non-XML `.config` has no symbols.
    for old in ["csproj", "xaml", "plist", "dev", "mk"] {
        let (ok, _, err) = run(&["--db", &db, "symbols", "*", "--language", old]);
        assert!(
            !ok && err.contains(&format!("no files of language `{old}`")),
            "{old}: {err}"
        );
    }
    assert!(rows(&["*", "--file", "legacy.config"]).is_empty());
    let (ok, out, _) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let langs = &v["repos"][0]["languages"];
    assert_eq!(langs["dockerfile"]["files"], 3, "{langs}");
    assert_eq!(langs["make"]["files"], 2, "{langs}");
    assert_eq!(langs["xml"]["files"], 6, "{langs}");
    // `describe` lists a closed set of symbol kinds for these languages.
    for (lang, set) in [
        ("xml", graph_lang_xml::LANG_KINDS),
        ("dockerfile", graph_lang_build::DOCKERFILE_LANG_KINDS),
        ("make", graph_lang_build::MAKE_LANG_KINDS),
    ] {
        for k in langs[lang]["symbol_kinds"].as_object().unwrap().keys() {
            let lk = k.split_once('/').map_or(k.as_str(), |(_, l)| l);
            assert!(set.contains(&lk), "{lang}: {k}");
        }
    }
}

/// Issue #438: Protobuf and GraphQL symbols, found by `symbols` with and
/// without `--language`; `.graphqls` and `.gql` files are language
/// `graphql`; rpcs roll up to their service with `--grain class`; a
/// text-format `.proto` gets tokens only.
#[test]
fn proto_and_graphql_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("repo");
    std::fs::create_dir_all(root.join("api")).unwrap();
    let fx = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../graph-lang-schema/tests/fixtures");
    for f in ["library.proto", "legacy.proto"] {
        std::fs::copy(fx.join(f), root.join("api").join(f)).unwrap();
    }
    std::fs::copy(fx.join("schema.graphql"), root.join("schema.graphql")).unwrap();
    std::fs::copy(fx.join("operations.graphql"), root.join("ops.gql")).unwrap();
    std::fs::write(
        root.join("extra.graphqls"),
        "type ExtraType {\n  extraField: Int\n}\n",
    )
    .unwrap();
    // Text format named `.proto`: tokens only, no symbols.
    std::fs::write(
        root.join("api/config.proto"),
        "name: \"vgg\"\nlayer { type: \"Conv\" }\n",
    )
    .unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    // (name, kind, lang_kind, language, file)
    let rows = |args: &[&str]| -> Vec<[String; 5]> {
        let mut a = vec!["--db", &db, "symbols", "--json"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                [
                    s("name"),
                    s("kind"),
                    s("lang_kind"),
                    s("language"),
                    s("file"),
                ]
            })
            .collect()
    };
    let has = |args: &[&str], name: &str, kind: &str, lk: &str, lang: &str| {
        let hits = rows(args);
        assert!(
            hits.iter()
                .any(|r| r[0] == name && r[1] == kind && r[2] == lk && r[3] == lang),
            "{name}/{kind}/{lk}/{lang} not in {hits:?} for {args:?}"
        );
    };
    has(
        &["LibraryService", "--language", "proto"],
        "LibraryService",
        "type",
        "service",
        "proto",
    );
    has(&["CreateShelf"], "CreateShelf", "method", "rpc", "proto");
    has(&["Shelf"], "Shelf", "type", "message", "proto");
    has(&["labels"], "labels", "variable", "field", "proto");
    has(
        &["HARDCOVER"],
        "HARDCOVER",
        "constant",
        "enum_value",
        "proto",
    );
    has(&["owner"], "owner", "other", "oneof", "proto");
    has(&["Result"], "Result", "variable", "group", "proto");
    has(
        &["example.library.v1"],
        "example.library.v1",
        "module",
        "package",
        "proto",
    );
    has(
        &["Query", "--language", "graphql"],
        "Query",
        "type",
        "type",
        "graphql",
    );
    has(&["Genre"], "Genre", "type", "enum", "graphql");
    has(&["cached"], "cached", "other", "directive", "graphql");
    has(&["GetBook"], "GetBook", "function", "query", "graphql");
    has(
        &["BookFields"],
        "BookFields",
        "function",
        "fragment",
        "graphql",
    );
    has(&["ExtraType"], "ExtraType", "type", "type", "graphql");
    has(
        &["extraField"],
        "extraField",
        "variable",
        "field",
        "graphql",
    );
    // An rpc rolls up to its service, a field to its message.
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "search",
        "ListShelvesResponse",
        "--grain",
        "class",
        "--json",
    ]);
    assert!(ok, "{err}");
    assert!(out.contains("\"LibraryService\""), "{out}");
    // Renamed languages are gone; the text-format file has no symbols.
    for old in ["graphqls", "gql"] {
        let (ok, _, err) = run(&["--db", &db, "symbols", "*", "--language", old]);
        assert!(
            !ok && err.contains(&format!("no files of language `{old}`")),
            "{old}: {err}"
        );
    }
    assert!(rows(&["*", "--file", "api/config.proto"]).is_empty());
    let (ok, out, _) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let langs = &v["repos"][0]["languages"];
    assert_eq!(langs["proto"]["files"], 3, "{langs}");
    assert_eq!(langs["graphql"]["files"], 3, "{langs}");
    // `describe` lists a closed set of symbol kinds for these languages.
    for (lang, set) in [
        ("proto", graph_lang_schema::PROTO_LANG_KINDS),
        ("graphql", graph_lang_schema::GRAPHQL_LANG_KINDS),
    ] {
        let kinds = langs[lang]["symbol_kinds"].as_object().unwrap();
        assert!(!kinds.is_empty());
        for k in kinds.keys() {
            let lk = k.split_once('/').map_or(k.as_str(), |(_, l)| l);
            assert!(set.contains(&lk), "{lang}: {k}");
        }
    }
}

/// Issue #440: Kotlin, Swift and Dart symbols, found by `symbols`; `.kts`
/// files are language `kotlin`; `--grain class` rolls a Kotlin extension
/// function up to its receiver type (owner hint), a Swift extension member
/// up to the extension and a Dart factory up to its class; `--grain
/// method` finds the enclosing callable; a file with an unterminated
/// string gets tokens only.
#[test]
fn kotlin_swift_and_dart_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("repo");
    std::fs::create_dir_all(root.join("app")).unwrap();
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for (from, to) in [
        (
            "graph-lang-kotlin/tests/fixtures/Shapes.kt",
            "app/Shapes.kt",
        ),
        (
            "graph-lang-swift/tests/fixtures/Shapes.swift",
            "app/Shapes.swift",
        ),
        (
            "graph-lang-dart/tests/fixtures/shapes.dart",
            "app/shapes.dart",
        ),
    ] {
        std::fs::copy(crates.join(from), root.join(to)).unwrap();
    }
    std::fs::write(
        root.join("build.gradle.kts"),
        "plugins {\n    kotlin(\"jvm\")\n}\nval ktorVersion: String by project\nfun gradleHelper() = 1\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/Widget.swift"),
        "struct Widget {}\n\nextension Widget {\n    func spin() {\n        rotateNow()\n    }\n}\n",
    )
    .unwrap();
    // Unterminated string: tokens only.
    std::fs::write(
        root.join("app/Broken.kt"),
        "class Broken {\n    val s = \"open\n}\n",
    )
    .unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    // (name, kind, lang_kind, language, file)
    let rows = |args: &[&str]| -> Vec<[String; 5]> {
        let mut a = vec!["--db", &db, "symbols", "--json", "--no-token-fallback"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                [
                    s("name"),
                    s("kind"),
                    s("lang_kind"),
                    s("language"),
                    s("file"),
                ]
            })
            .collect()
    };
    let has = |args: &[&str], name: &str, kind: &str, lk: &str, lang: &str| {
        let hits = rows(args);
        assert!(
            hits.iter()
                .any(|r| r[0] == name && r[1] == kind && r[2] == lk && r[3] == lang),
            "{name}/{kind}/{lk}/{lang} not in {hits:?} for {args:?}"
        );
    };
    has(
        &["Circle", "--language", "kotlin"],
        "Circle",
        "type",
        "data class",
        "kotlin",
    );
    has(&["Color"], "Color", "type", "enum class", "kotlin");
    has(&["GREEN"], "GREEN", "constant", "enum entry", "kotlin");
    has(&["diagonal"], "diagonal", "method", "fun", "kotlin");
    has(
        &["Companion"],
        "Companion",
        "type",
        "companion object",
        "kotlin",
    );
    has(&["ktorVersion"], "ktorVersion", "variable", "val", "kotlin");
    has(
        &["gradleHelper"],
        "gradleHelper",
        "function",
        "fun",
        "kotlin",
    );
    has(
        &["Shape", "--language", "swift"],
        "Shape",
        "type",
        "protocol",
        "swift",
    );
    has(&["Registry"], "Registry", "type", "actor", "swift");
    has(&["Widget"], "Widget", "type", "extension", "swift");
    has(&["mix"], "mix", "constant", "case", "swift");
    has(&["subscript"], "subscript", "method", "subscript", "swift");
    has(
        &["Circle.fromJson"],
        "Circle.fromJson",
        "method",
        "factory",
        "dart",
    );
    has(&["Logger"], "Logger", "type", "mixin class", "dart");
    has(
        &["Meters", "--language", "dart"],
        "Meters",
        "type",
        "extension type",
        "dart",
    );
    has(
        &["red", "--language", "dart"],
        "red",
        "constant",
        "enum value",
        "dart",
    );
    // The owner hint of a Kotlin extension function.
    let (ok, out, err) = run(&["--db", &db, "symbols", "--json", "diagonal"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["results"][0]["owner"], "Rect", "{out}");
    let grain = |token: &str, grain: &str, lang: &str| -> Vec<(String, String)> {
        let (ok, out, err) = run(&[
            "--db",
            &db,
            "search",
            token,
            "--grain",
            grain,
            "--language",
            lang,
            "--json",
        ]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                (s("symbol"), s("lang_kind"))
            })
            .collect()
    };
    // Kotlin: `sqrt` in `fun Rect.diagonal()` rolls up to `class Rect` (in
    // the same file, through the owner hint); `lowercase` to `fun label`.
    let rows_k = grain("sqrt", "class", "kotlin");
    assert_eq!(rows_k.len(), 1, "{rows_k:?}");
    assert!(
        rows_k[0].0.ends_with("Rect") && rows_k[0].1 == "class",
        "{rows_k:?}"
    );
    let rows_k = grain("lowercase", "method", "kotlin");
    assert!(
        rows_k.len() == 1 && rows_k[0].0.ends_with("label"),
        "{rows_k:?}"
    );
    // Swift: a member of an extension rolls up to the extension.
    let rows_s = grain("rotateNow", "class", "swift");
    assert_eq!(rows_s.len(), 1, "{rows_s:?}");
    assert!(
        rows_s[0].0.ends_with("Widget") && rows_s[0].1 == "extension",
        "{rows_s:?}"
    );
    let rows_s = grain("rotateNow", "method", "swift");
    assert!(
        rows_s.len() == 1 && rows_s[0].0.ends_with("spin"),
        "{rows_s:?}"
    );
    // Dart: a `$` name is one token, inside a factory of class Circle.
    let rows_d = grain("_$CircleFromJson", "class", "dart");
    assert!(
        rows_d.len() == 1 && rows_d[0].0.ends_with("Circle"),
        "{rows_d:?}"
    );
    let rows_d = grain("_$CircleFromJson", "method", "dart");
    assert!(
        rows_d.len() == 1 && rows_d[0].0.ends_with("Circle.fromJson"),
        "{rows_d:?}"
    );
    // The broken file has tokens but no symbols.
    assert!(rows(&["*", "--file", "app/Broken.kt"]).is_empty());
    let (ok, out, _) = run(&["--db", &db, "search", "Broken", "--json"]);
    assert!(ok && out.contains("Broken.kt"), "{out}");
    let (ok, out, _) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let langs = &v["repos"][0]["languages"];
    assert_eq!(langs["kotlin"]["files"], 3, "{langs}");
    assert_eq!(langs["swift"]["files"], 2, "{langs}");
    assert_eq!(langs["dart"]["files"], 1, "{langs}");
    // `describe` lists a closed set of symbol kinds for these languages.
    for (lang, set) in [
        ("kotlin", graph_lang_kotlin::LANG_KINDS),
        ("swift", graph_lang_swift::LANG_KINDS),
        ("dart", graph_lang_dart::LANG_KINDS),
    ] {
        let kinds = langs[lang]["symbol_kinds"].as_object().unwrap();
        assert!(!kinds.is_empty());
        for k in kinds.keys() {
            let lk = k.split_once('/').map_or(k.as_str(), |(_, l)| l);
            assert!(set.contains(&lk), "{lang}: {k}");
        }
    }
}

/// Issue #446: Ruby, Lua and Perl symbols, found by `symbols`; `.rake`
/// files are language `ruby` and `.pm` files `perl`; `--grain class` rolls
/// a Lua `function M.new` up to the table `M` and a Perl `sub` up to its
/// package, `--grain method` finds the enclosing callable; the owner hints
/// of `def Circle.unit`, `function M.new` and `sub Shapes::Shape::extra`;
/// a file with a lexical error gets tokens only.
#[test]
fn ruby_lua_and_perl_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("repo");
    std::fs::create_dir_all(root.join("lib")).unwrap();
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for (from, to) in [
        ("graph-lang-ruby/tests/fixtures/shapes.rb", "lib/shapes.rb"),
        ("graph-lang-lua/tests/fixtures/shapes.lua", "lib/shapes.lua"),
        ("graph-lang-perl/tests/fixtures/Shapes.pm", "lib/Shapes.pm"),
    ] {
        std::fs::copy(crates.join(from), root.join(to)).unwrap();
    }
    std::fs::write(
        root.join("lib/tasks.rake"),
        "namespace :db do\n  task :seed do\n  end\nend\n\ndef rake_helper\n  1\nend\n",
    )
    .unwrap();
    std::fs::write(
        root.join("lib/run.pl"),
        "#!/usr/bin/perl\nuse strict;\nsub main { return 0 }\nexit main();\n",
    )
    .unwrap();
    // Sigiled names, found by their bare name.
    std::fs::write(
        root.join("lib/sigils.rb"),
        "def sig\n  @wcount = :wstatus\n  $wglobal = @wcount\nend\n",
    )
    .unwrap();
    std::fs::write(
        root.join("lib/Sigils.pm"),
        "my @warray = (1);\nmy $wscalar = $warray[0] + $#warray;\nmy %whash; &wfunc();\n",
    )
    .unwrap();
    // Unterminated quoted heredoc / string: tokens only.
    std::fs::write(
        root.join("lib/broken.rb"),
        "class Broken\n  X = <<~\"EOF\"\n    open\nend\n",
    )
    .unwrap();
    std::fs::write(
        root.join("lib/broken.lua"),
        "function Broken()\n  local s = \"open\nend\n",
    )
    .unwrap();
    std::fs::write(
        root.join("lib/Broken.pm"),
        "package Broken;\nsub f { print <<\"EOF\" }\nno end\n",
    )
    .unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    // (name, kind, lang_kind, language, owner)
    let rows = |args: &[&str]| -> Vec<[String; 5]> {
        let mut a = vec!["--db", &db, "symbols", "--json", "--no-token-fallback"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                [
                    s("name"),
                    s("kind"),
                    s("lang_kind"),
                    s("language"),
                    s("owner"),
                ]
            })
            .collect()
    };
    let has = |args: &[&str], name: &str, kind: &str, lk: &str, lang: &str| {
        let hits = rows(args);
        assert!(
            hits.iter()
                .any(|r| r[0] == name && r[1] == kind && r[2] == lk && r[3] == lang),
            "{name}/{kind}/{lk}/{lang} not in {hits:?} for {args:?}"
        );
    };
    has(
        &["Shapes", "--language", "ruby"],
        "Shapes",
        "type",
        "module",
        "ruby",
    );
    has(
        &["Circle", "--language", "ruby"],
        "Circle",
        "type",
        "class",
        "ruby",
    );
    has(&["Point"], "Point", "type", "Struct.new", "ruby");
    has(&["VERSION"], "VERSION", "constant", "constant", "ruby");
    has(&["color"], "color", "variable", "attr_accessor", "ruby");
    has(&["label"], "label", "method", "alias_method", "ruby");
    has(&["registry"], "registry", "method", "singleton def", "ruby");
    has(&["rake_helper"], "rake_helper", "function", "def", "ruby");
    has(&["M", "--language", "lua"], "M", "type", "table", "lua");
    has(
        &["new", "--language", "lua"],
        "new",
        "method",
        "function",
        "lua",
    );
    has(&["clamp"], "clamp", "function", "local function", "lua");
    has(&["DEFAULTS"], "DEFAULTS", "variable", "table", "lua");
    has(
        &["Shapes::Circle"],
        "Shapes::Circle",
        "type",
        "package",
        "perl",
    );
    has(
        &["describe", "--language", "perl"],
        "describe",
        "method",
        "sub",
        "perl",
    );
    has(&["PI"], "PI", "constant", "constant", "perl");
    has(&["$VERSION"], "$VERSION", "variable", "our", "perl");
    has(
        &["main", "--language", "perl"],
        "main",
        "function",
        "sub",
        "perl",
    );
    // An alias's name position is its name after the `:` sigil
    // (`    alias_method :label, :to_s`, line 40 of the fixture).
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "symbols",
        "label",
        "--json",
        "--language",
        "ruby",
    ]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let hit = &v["results"][0];
    assert_eq!(
        (hit["name_line"].as_u64(), hit["name_col"].as_u64()),
        (Some(40), Some(19)),
        "{hit}"
    );
    // Owner hints, the qualifier as written.
    let owner = |name: &str, lang: &str| -> String {
        let hits = rows(&[name, "--language", lang]);
        assert_eq!(hits.len(), 1, "{hits:?}");
        hits[0][4].clone()
    };
    assert_eq!(owner("unit", "ruby"), "Circle");
    assert_eq!(owner("area", "lua"), "M");
    assert_eq!(owner("extra", "perl"), "Shapes::Shape");
    let grain = |token: &str, grain: &str, lang: &str| -> Vec<(String, String)> {
        let (ok, out, err) = run(&[
            "--db",
            &db,
            "search",
            token,
            "--grain",
            grain,
            "--language",
            lang,
            "--json",
        ]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                (s("symbol"), s("lang_kind"))
            })
            .collect()
    };
    // Ruby: `ArgumentError` in `Shape#initialize`; `sqrt` in a method of
    // the `Point = Struct.new` block.
    let r = grain("ArgumentError", "class", "ruby");
    assert!(
        r.len() == 1 && r[0].0.ends_with("Shape") && r[0].1 == "class",
        "{r:?}"
    );
    let r = grain("ArgumentError", "method", "ruby");
    assert!(r.len() == 1 && r[0].0.ends_with("initialize"), "{r:?}");
    let r = grain("sqrt", "class", "ruby");
    assert!(r.len() == 1 && r[0].0.ends_with("Point"), "{r:?}");
    // Lua: `setmetatable` in `function M.new` rolls up to the table `M`
    // through the owner hint.
    let r = grain("setmetatable", "class", "lua");
    assert!(
        r.len() == 1 && r[0].0.ends_with('M') && r[0].1 == "table",
        "{r:?}"
    );
    let r = grain("setmetatable", "method", "lua");
    assert!(r.len() == 1 && r[0].0.ends_with("new"), "{r:?}");
    // Perl: `sprintf` in `sub describe` of `package Shapes::Shape;`.
    let r = grain("sprintf", "class", "perl");
    assert!(
        r.len() == 1 && r[0].0.ends_with("Shapes::Shape") && r[0].1 == "package",
        "{r:?}"
    );
    let r = grain("sprintf", "method", "perl");
    assert!(r.len() == 1 && r[0].0.ends_with("describe"), "{r:?}");
    // The broken files have tokens but no symbols.
    for f in ["lib/broken.rb", "lib/broken.lua", "lib/Broken.pm"] {
        assert!(rows(&["*", "--file", f]).is_empty(), "{f}");
    }
    let (ok, out, _) = run(&["--db", &db, "search", "Broken", "--json"]);
    assert!(
        ok && out.contains("broken.lua") && out.contains("Broken.pm"),
        "{out}"
    );
    // A bare name finds its sigiled uses (`@x`, `:x`, `$x[0]`, `$#x`).
    for (name, hits, file) in [
        ("wcount", 2, "sigils.rb"),
        ("wstatus", 1, "sigils.rb"),
        ("wglobal", 1, "sigils.rb"),
        ("warray", 3, "Sigils.pm"),
        ("wscalar", 1, "Sigils.pm"),
        ("whash", 1, "Sigils.pm"),
        ("wfunc", 1, "Sigils.pm"),
    ] {
        let (ok, out, err) = run(&["--db", &db, "search", name, "--json"]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let r = v["results"].as_array().unwrap();
        assert_eq!(r.len(), hits, "{name}: {out}");
        assert!(out.contains(file), "{name}: {out}");
    }
    let (ok, out, _) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let langs = &v["repos"][0]["languages"];
    assert_eq!(langs["ruby"]["files"], 4, "{langs}");
    assert_eq!(langs["lua"]["files"], 2, "{langs}");
    assert_eq!(langs["perl"]["files"], 4, "{langs}");
    // `describe` lists a closed set of symbol kinds for these languages.
    for (lang, set) in [
        ("ruby", graph_lang_ruby::LANG_KINDS),
        ("lua", graph_lang_lua::LANG_KINDS),
        ("perl", graph_lang_perl::LANG_KINDS),
    ] {
        let kinds = langs[lang]["symbol_kinds"].as_object().unwrap();
        assert!(!kinds.is_empty());
        for k in kinds.keys() {
            let lk = k.split_once('/').map_or(k.as_str(), |(_, l)| l);
            assert!(set.contains(&lk), "{lang}: {k}");
        }
    }
}

/// Issue #447: PHP, Groovy, Gradle and PowerShell symbols, found by
/// `symbols`; `.phtml` files are language `php`, `.gvy` files `groovy`,
/// `.ps1` / `.psm1` / `.psd1` files `powershell`, `.gradle` files keep
/// `gradle` and `.gradle.kts` files stay `kotlin`; `--grain class` and
/// `--grain method` roll a token up to its type and callable (members nest
/// in their types, so no symbol has an owner hint); a file with a lexical
/// error gets tokens only; a variable is found by its bare name.
#[test]
fn php_groovy_and_powershell_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("repo");
    std::fs::create_dir_all(root.join("lib")).unwrap();
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for (from, to) in [
        ("graph-lang-php/tests/fixtures/shapes.php", "lib/shapes.php"),
        (
            "graph-lang-groovy/tests/fixtures/Shapes.groovy",
            "lib/Shapes.groovy",
        ),
        (
            "graph-lang-groovy/tests/fixtures/build.gradle",
            "build.gradle",
        ),
        (
            "graph-lang-powershell/tests/fixtures/Shapes.psm1",
            "lib/Shapes.psm1",
        ),
    ] {
        std::fs::copy(crates.join(from), root.join(to)).unwrap();
    }
    let write = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
    // A template: only the code inside the tags is PHP.
    write(
        "lib/page.phtml",
        "<ul class=\"function\">\n<?php function page_title() { return 'x'; } ?>\n<li>class NotPhp { }</li>\n<?= page_title() ?>\n</ul>\n",
    );
    write("lib/Legacy.gvy", "class Legacy {\n    int legacyCount\n}\n");
    write("build.gradle.kts", "val ktsVersion = \"1.0\"\n");
    write(
        "lib/run.ps1",
        "function Invoke-Run {\n    $wtotal = 1\n    \"text $wtotal\"\n}\n",
    );
    write(
        "lib/Manifest.psd1",
        "@{\n    ModuleVersion = '1.0'\n    RootModule = 'Shapes.psm1'\n}\n",
    );
    // Sigiled names, found by their bare name.
    write(
        "lib/sigils.php",
        "<?php\n$wname = $$wdyn + $this->wprop + self::$wstatic;\necho \"$wname\";\n",
    );
    write(
        "lib/sigils.groovy",
        "def wplain = 1\nprintln \"$wplain ${wplain}\"\n",
    );
    // Unterminated string / here-string: tokens only.
    write(
        "lib/broken.php",
        "<?php\nclass BrokenPhp {\n    public $s = \"open;\n}\n",
    );
    write(
        "lib/broken.groovy",
        "class BrokenGroovy {\n    def s = \"\"\"open\n}\n",
    );
    write(
        "lib/broken.ps1",
        "function BrokenPs {\n    $text = @\"\nnever closed\n",
    );
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    // (name, kind, lang_kind, language, owner)
    let rows = |args: &[&str]| -> Vec<[String; 5]> {
        let mut a = vec!["--db", &db, "symbols", "--json", "--no-token-fallback"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                [
                    s("name"),
                    s("kind"),
                    s("lang_kind"),
                    s("language"),
                    s("owner"),
                ]
            })
            .collect()
    };
    let has = |name: &str, kind: &str, lk: &str, lang: &str| {
        let hits = rows(&[name, "--language", lang]);
        assert!(
            hits.iter()
                .any(|r| r[0] == name && r[1] == kind && r[2] == lk && r[4].is_empty()),
            "{name}/{kind}/{lk}/{lang} not in {hits:?}"
        );
    };
    for (name, kind, lk) in [
        ("App\\Shapes", "module", "namespace"),
        ("Shape", "type", "class"),
        ("HasArea", "type", "interface"),
        ("Describes", "type", "trait"),
        ("Color", "type", "enum"),
        ("Green", "constant", "case"),
        ("make", "function", "function"),
        ("page_title", "function", "function"),
        ("fromHex", "method", "method"),
        ("__construct", "method", "constructor"),
        ("radius", "variable", "property"),
        ("legacy", "variable", "property"),
        ("SIDES", "constant", "const"),
        ("SHAPES_LOADED", "constant", "define"),
    ] {
        has(name, kind, lk, "php");
    }
    for (name, kind, lk) in [
        ("shapes.core", "module", "package"),
        ("Shape", "type", "class"),
        ("Drawable", "type", "interface"),
        ("Named", "type", "trait"),
        ("Color", "type", "enum"),
        ("Tagged", "type", "annotation"),
        ("Legacy", "type", "class"),
        ("describe", "method", "method"),
        ("Circle", "method", "constructor"),
        ("helper", "function", "method"),
        ("tags", "variable", "field"),
        ("radius", "variable", "property"),
        ("legacyCount", "variable", "property"),
        ("PI", "constant", "constant"),
        ("GREEN", "constant", "enum_constant"),
        ("counter", "variable", "variable"),
    ] {
        has(name, kind, lk, "groovy");
    }
    for (name, kind, lk) in [
        ("hello", "function", "task"),
        ("copyDocs", "function", "task"),
        ("zipDocs", "function", "task"),
        ("integrationTest", "function", "task"),
        ("printName", "function", "task"),
        ("versionOf", "function", "method"),
        ("Greeting", "type", "class"),
        ("greet", "method", "method"),
        ("libVersion", "variable", "variable"),
    ] {
        has(name, kind, lk, "gradle");
    }
    // `tasks.named('test')` configures a task and defines none.
    assert!(rows(&["test", "--language", "gradle"]).is_empty());
    for (name, kind, lk) in [
        ("Color", "type", "enum"),
        ("Green", "constant", "enum_member"),
        ("Shape", "type", "class"),
        ("Shape", "method", "constructor"),
        ("Parse", "method", "method"),
        ("Radius", "variable", "property"),
        ("Get-Area", "function", "function"),
        ("Reset-Shapes", "function", "function"),
        ("Select-Round", "function", "filter"),
        ("Invoke-Batch", "function", "workflow"),
        ("WebServer", "function", "configuration"),
        ("Invoke-Run", "function", "function"),
    ] {
        has(name, kind, lk, "powershell");
    }
    // Text outside the PHP tags, a manifest's keys and a string's text
    // declare nothing.
    for name in ["NotPhp", "not_php", "ModuleVersion", "Nope", "Nope2"] {
        assert!(rows(&[name]).is_empty(), "{name}");
    }
    // The `.kts` build script is still Kotlin.
    let hits = rows(&["ktsVersion"]);
    assert!(hits.len() == 1 && hits[0][3] == "kotlin", "{hits:?}");
    let grain = |token: &str, grain: &str, lang: &str| -> Vec<(String, String)> {
        let (ok, out, err) = run(&[
            "--db",
            &db,
            "search",
            token,
            "--grain",
            grain,
            "--language",
            lang,
            "--json",
        ]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                (s("symbol"), s("lang_kind"))
            })
            .collect()
    };
    // PHP: `M_PI` in `Circle::area`; Groovy: `pattern` in
    // `Shape.describe`; Gradle: `greet`'s `message`; PowerShell: `-split`
    // in `[Shape]::Parse`.
    for (token, lang, class, class_kind, method) in [
        ("M_PI", "php", "Circle", "class", "area"),
        ("pattern", "groovy", "Shape", "class", "describe"),
        ("split", "powershell", "Shape", "class", "Parse"),
    ] {
        let r = grain(token, "class", lang);
        assert!(
            r.len() == 1 && r[0].0.ends_with(class) && r[0].1 == class_kind,
            "{token}: {r:?}"
        );
        let r = grain(token, "method", lang);
        assert!(r.len() == 1 && r[0].0.ends_with(method), "{token}: {r:?}");
    }
    let r = grain("useJUnitPlatform", "method", "gradle");
    assert!(
        r.iter()
            .any(|x| x.0.ends_with("integrationTest") && x.1 == "task"),
        "{r:?}"
    );
    // The broken files have tokens but no symbols.
    for f in ["lib/broken.php", "lib/broken.groovy", "lib/broken.ps1"] {
        assert!(rows(&["*", "--file", f]).is_empty(), "{f}");
    }
    for (name, file) in [
        ("BrokenPhp", "broken.php"),
        ("BrokenGroovy", "broken.groovy"),
        ("BrokenPs", "broken.ps1"),
    ] {
        let (ok, out, _) = run(&["--db", &db, "search", name, "--json"]);
        assert!(ok && out.contains(file), "{name}: {out}");
    }
    // A bare name finds its sigiled uses (`$x`, `$$x`, `->x`, `::$x`); a
    // name inside a string is part of the literal.
    for (name, hits, file) in [
        ("wname", 1, "sigils.php"),
        ("wdyn", 1, "sigils.php"),
        ("wprop", 1, "sigils.php"),
        ("wstatic", 1, "sigils.php"),
        ("wplain", 1, "sigils.groovy"),
        ("wtotal", 1, "run.ps1"),
    ] {
        let (ok, out, err) = run(&["--db", &db, "search", name, "--json"]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let r = v["results"].as_array().unwrap();
        assert_eq!(r.len(), hits, "{name}: {out}");
        assert!(out.contains(file), "{name}: {out}");
    }
    let (ok, out, _) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let langs = &v["repos"][0]["languages"];
    assert_eq!(langs["php"]["files"], 4, "{langs}");
    assert_eq!(langs["groovy"]["files"], 4, "{langs}");
    assert_eq!(langs["gradle"]["files"], 1, "{langs}");
    assert_eq!(langs["powershell"]["files"], 4, "{langs}");
    assert_eq!(langs["kotlin"]["files"], 1, "{langs}");
    for old in ["phtml", "gvy", "ps1", "psm1", "psd1"] {
        assert!(langs.get(old).is_none(), "{old}: {langs}");
    }
    // `describe` lists a closed set of symbol kinds for these languages.
    for (lang, set) in [
        ("php", graph_lang_php::LANG_KINDS),
        ("groovy", graph_lang_groovy::LANG_KINDS),
        ("gradle", graph_lang_groovy::LANG_KINDS),
        ("powershell", graph_lang_powershell::LANG_KINDS),
    ] {
        let kinds = langs[lang]["symbol_kinds"].as_object().unwrap();
        assert!(!kinds.is_empty());
        for k in kinds.keys() {
            let lk = k.split_once('/').map_or(k.as_str(), |(_, l)| l);
            assert!(set.contains(&lk), "{lang}: {k}");
        }
    }
}

/// Issue #426: `symbols` with an exact name also lists identifier tokens of
/// languages without symbols, under their own heading (`token_matches` in
/// --json), never as symbols; wildcards, `--kind`, `--offset` and
/// `--no-token-fallback` turn it off; `--limit` caps it.
#[test]
fn symbols_lists_identifier_tokens_of_languages_without_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("src");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("lib.rs"), "pub struct Widget;\n").unwrap();
    std::fs::write(root.join("notes.txt"), "the Widget\nWidget again widget\n").unwrap();
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    let (ok, out, err) = run(&["--db", &db, "symbols", "Widget"]);
    assert!(ok, "{err}");
    // stdout is rows only: the symbol rows, then the token rows; the note
    // saying what the token rows are goes to stderr.
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("o/r/lib.rs:1:12\trust\ttype"), "{out}");
    assert_eq!(lines[1], "o/r/notes.txt:1:5\ttxt\ttoken\tWidget", "{out}");
    assert_eq!(lines[2], "o/r/notes.txt:2:1\ttxt\ttoken\tWidget", "{out}");
    assert_eq!(lines.len(), 3, "exact case: `widget` is not listed: {out}");
    assert!(!out.contains('#'), "{out}");
    assert!(
        err.contains("identifier tokens") && err.contains("--no-token-fallback"),
        "{err}"
    );
    // The fallback ran and found nothing (case differs): a note on stderr.
    let (ok, out, err) = run(&["--db", &db, "symbols", "--exact-case", "WIDGET"]);
    assert!(ok && out.is_empty(), "{out}{err}");
    assert!(err.contains("no identifier token"), "{err}");

    let (ok, out, err) = run(&["--db", &db, "symbols", "--json", "Widget"]);
    assert!(ok, "{err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["results"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["results"][0]["language"], "rust", "{v}");
    let t = v["token_matches"].as_array().unwrap();
    assert_eq!(t.len(), 2, "{v}");
    assert_eq!(t[0]["file"], "notes.txt");
    assert_eq!(t[0]["text"], "Widget");
    assert!(t[0].get("kind").is_none(), "{v}");
    assert_eq!(v["token_matches_truncated"], false);

    // --limit caps the token list too, and says more matched.
    let (ok, out, _) = run(&["--db", &db, "symbols", "--json", "--limit", "1", "Widget"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["token_matches"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["token_matches_truncated"], true, "{v}");
    let (_, out, err) = run(&["--db", &db, "symbols", "--limit", "1", "Widget"]);
    assert!(err.contains("# more identifier tokens matched"), "{err}");
    assert_eq!(out.lines().count(), 2, "{out}");
    // --limit 0 is refused by the argument parser, as before.
    let (ok, _, _) = run(&["--db", &db, "symbols", "--limit", "0", "Widget"]);
    assert!(!ok);

    // Off: a wildcard, a kind, a later page, --no-token-fallback, and a
    // language that has symbols.
    for extra in [
        &["Widg*"][..],
        &["--kind", "struct", "Widget"],
        &["--offset", "1", "Widget"],
        &["--no-token-fallback", "Widget"],
        &["--language", "rust", "Widget"],
    ] {
        let mut args = vec!["--db", db.as_str(), "symbols", "--json"];
        args.extend_from_slice(extra);
        let (ok, out, err) = run(&args);
        assert!(ok, "{extra:?}: {err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert!(v.get("token_matches").is_none(), "{extra:?}: {v}");
        let mut args = vec!["--db", db.as_str(), "symbols"];
        args.extend_from_slice(extra);
        let (_, out, err) = run(&args);
        assert!(
            !out.contains("token") && !err.contains("identifier token"),
            "{extra:?}: {out}{err}"
        );
    }
}

/// Issue #449: Razor, Visual Basic and Objective-C symbols, found by
/// `symbols`, `--grain` and `describe`. `.cshtml` files are language `razor`
/// and `.m` / `.mm` files `objc`; a MATLAB `.m` file has tokens only.
#[test]
fn razor_vb_and_objective_c_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("repo");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for (from, to) in [
        (
            "graph-lang-razor/tests/fixtures/Cart.razor",
            "src/Cart.razor",
        ),
        ("graph-lang-vb/tests/fixtures/Shapes.vb", "src/Shapes.vb"),
        ("graph-lang-objc/tests/fixtures/Shapes.mm", "src/Shapes.mm"),
    ] {
        std::fs::copy(crates.join(from), root.join(to)).unwrap();
    }
    let write = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
    write(
        "src/Index.cshtml",
        "@model Shop.WCart\n@inject IClock WClock\n<div id=\"wmain\" class=\"a @wcss\">@WClock.Now</div>\n@section WScripts { <script id=\"wjs\"></script> }\n@functions { int WTwice(int n) { return n * 2; } }\n",
    );
    // A bad C# region keeps the markup symbols.
    write(
        "src/Bad.cshtml",
        "@{ var wopen = 1;\n<p id=\"wbad\">x</p>\n@if (a { <p id=\"wbad2\"></p>\n",
    );
    write(
        "src/View.m",
        "#import \"View.h\"\n@interface WView ()\n@property (nonatomic) int wsize;\n@end\n@implementation WView\n- (id)initWithWidth:(int)w height:(int)h {\n    return [self wmeasure:w];\n}\n- (id)wmeasure:(int)w { return nil; }\n@end\n",
    );
    write("src/include.h", "int wheader(void) { return 1; }\n");
    // MATLAB.
    write(
        "src/wsolve.m",
        "% solve\nfunction y = wsolve(x)\n  y = x' + 1;\nend\n",
    );
    // An unterminated string / comment: tokens only.
    write(
        "src/broken.vb",
        "Class BrokenVb\n    Dim s = \"open\nEnd Class\n",
    );
    write(
        "src/broken.m",
        "#import <a.h>\n@interface BrokenObjc\n@end\n/* open\n",
    );
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    // (name, kind, lang_kind, language, owner)
    let rows = |args: &[&str]| -> Vec<[String; 5]> {
        let mut a = vec!["--db", &db, "symbols", "--json", "--no-token-fallback"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                [
                    s("name"),
                    s("kind"),
                    s("lang_kind"),
                    s("language"),
                    s("owner"),
                ]
            })
            .collect()
    };
    let has = |name: &str, kind: &str, lk: &str, lang: &str| {
        let hits = rows(&[name, "--language", lang]);
        assert!(
            hits.iter()
                .any(|r| r[0] == name && r[1] == kind && r[2] == lk && r[4].is_empty()),
            "{name}/{kind}/{lk}/{lang} not in {hits:?}"
        );
    };
    for (name, kind, lk) in [
        ("/basket", "other", "page"),
        ("Shop.WCart", "other", "model"),
        ("Shop.Data", "other", "using"),
        ("WClock", "variable", "inject"),
        ("WScripts", "other", "section"),
        ("wmain", "other", "element"),
        ("wjs", "other", "script"),
        ("pay", "other", "form"),
        ("WTwice", "method", "method"),
        ("OnInitializedAsync", "method", "method"),
        ("items", "variable", "field"),
        ("Row", "type", "class"),
        ("wbad", "other", "element"),
        ("wbad2", "other", "element"),
    ] {
        has(name, kind, lk, "razor");
    }
    for (name, kind, lk) in [
        ("Acme.Shapes", "module", "namespace"),
        ("Shape", "type", "class"),
        ("IShape", "type", "interface"),
        ("Point", "type", "structure"),
        ("Native", "type", "module"),
        ("Color", "type", "enum"),
        ("Blue", "constant", "enum_member"),
        ("Scale", "type", "delegate"),
        ("New", "method", "constructor"),
        ("Describe", "method", "function"),
        ("Reset", "method", "sub"),
        ("Operator +", "method", "operator"),
        ("GetTick", "method", "declare"),
        ("Title", "variable", "property"),
        ("Moved", "variable", "event"),
        ("Sides", "constant", "const"),
        ("Watcher", "variable", "field"),
    ] {
        has(name, kind, lk, "vb");
    }
    for (name, kind, lk) in [
        ("Box", "type", "interface"),
        ("Box", "type", "extension"),
        ("Box", "type", "implementation"),
        ("Box(Drawing)", "type", "category"),
        ("Shape", "type", "protocol"),
        ("initWithFrame:style:", "method", "method"),
        ("initWithWidth:height:", "method", "method"),
        ("boxWithSize:", "method", "class_method"),
        ("onTap", "variable", "property"),
        ("wsize", "variable", "property"),
        ("ShapeKind", "type", "enum"),
        ("ShapeKindBox", "constant", "enumerator"),
        ("Scale", "function", "function"),
        ("Holder", "type", "class"),
        ("SHAPE_MAX", "other", "macro"),
    ] {
        has(name, kind, lk, "objc");
    }
    // A method is found by its whole selector or a pattern.
    let hits = rows(&["initWith*", "--language", "objc"]);
    assert!(hits.len() >= 3, "{hits:?}");
    // A C++ member defined out of its class has it as owner.
    let hits = rows(&["total", "--language", "objc"]);
    assert!(hits.len() == 1 && hits[0][4] == "Outer", "{hits:?}");
    // Headers stay C, MATLAB files have no symbols.
    let hits = rows(&["wheader"]);
    assert!(hits.len() == 1 && hits[0][3] == "c", "{hits:?}");
    assert!(rows(&["*", "--file", "src/wsolve.m"]).is_empty());
    let grain = |token: &str, grain: &str, lang: &str| -> Vec<(String, String)> {
        let (ok, out, err) = run(&[
            "--db",
            &db,
            "search",
            token,
            "--grain",
            grain,
            "--language",
            lang,
            "--json",
        ]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                (s("symbol"), s("lang_kind"))
            })
            .collect()
    };
    // A name in a method, with its class and the method itself.
    for (token, lang, class, class_kind, method) in [
        ("doc", "vb", "Shape", "class", "Describe"),
        ("Print", "vb", "Native", "module", "Trace"),
        (
            "wmeasure",
            "objc",
            "WView",
            "implementation",
            "initWithWidth:height:",
        ),
    ] {
        let r = grain(token, "class", lang);
        assert!(
            r.iter().any(|x| x.0.ends_with(class) && x.1 == class_kind),
            "{token}: {r:?}"
        );
        let r = grain(token, "method", lang);
        assert!(r.iter().any(|x| x.0.ends_with(method)), "{token}: {r:?}");
    }
    let r = grain("Load", "method", "razor");
    assert!(
        r.len() == 1 && r[0].0.ends_with("OnInitializedAsync"),
        "{r:?}"
    );
    // The broken files have tokens but no symbols.
    for (name, file) in [
        ("BrokenVb", "src/broken.vb"),
        ("BrokenObjc", "src/broken.m"),
        ("wsolve", "src/wsolve.m"),
    ] {
        assert!(rows(&["*", "--file", file]).is_empty(), "{file}");
        let (ok, out, _) = run(&["--db", &db, "search", name, "--json"]);
        assert!(ok && out.contains(file), "{name}: {out}");
    }
    // Code in an attribute value and in a Blazor directive attribute.
    for (name, file) in [("wcss", "Index.cshtml"), ("Save", "Cart.razor")] {
        let (ok, out, _) = run(&["--db", &db, "search", name, "--json"]);
        assert!(ok && out.contains(file), "{name}: {out}");
    }
    let (ok, out, _) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let langs = &v["repos"][0]["languages"];
    assert_eq!(langs["razor"]["files"], 3, "{langs}");
    assert_eq!(langs["vb"]["files"], 2, "{langs}");
    assert_eq!(langs["objc"]["files"], 4, "{langs}");
    for old in ["cshtml", "m", "mm"] {
        assert!(langs.get(old).is_none(), "{old}: {langs}");
    }
    // `describe` lists a closed set of symbol kinds for these languages.
    for (lang, set) in [
        ("razor", graph_lang_razor::LANG_KINDS),
        ("vb", graph_lang_vb::LANG_KINDS),
        ("objc", graph_lang_objc::LANG_KINDS),
    ] {
        let kinds = langs[lang]["symbol_kinds"].as_object().unwrap();
        assert!(!kinds.is_empty());
        for k in kinds.keys() {
            let lk = k.split_once('/').map_or(k.as_str(), |(_, l)| l);
            assert!(set.contains(&lk), "{lang}: {k}");
        }
    }
}

/// Issue #456: Zig, Nim and Julia symbols, found by `symbols`, `--grain` and
/// `describe`. `.nims` and `.nimble` files are language `nim`, `.jl` files
/// `julia`, `.zon` files keep `zon`.
#[test]
fn zig_nim_and_julia_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("repo");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for (from, to) in [
        ("graph-lang-zig/tests/fixtures/shapes.zig", "src/shapes.zig"),
        ("graph-lang-nim/tests/fixtures/shapes.nim", "src/shapes.nim"),
        (
            "graph-lang-julia/tests/fixtures/shapes.jl",
            "src/shapes_jl.jl",
        ),
    ] {
        std::fs::copy(crates.join(from), root.join(to)).unwrap();
    }
    let write = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
    write(
        "build.zig.zon",
        ".{\n    .name = .wdemo,\n    .dependencies = .{\n        .@\"w-dep\" = .{ .url = \"https://x\" },\n    },\n}\n",
    );
    write(
        "config.nims",
        "switch(\"path\", \"$projectDir\")\ntask wdocs, \"Docs\":\n  exec \"nim doc x\"\n",
    );
    write(
        "w.nimble",
        "version = \"0.1.0\"\nrequires \"nim >= 1.0\"\nproc wversion(): string = \"1\"\n",
    );
    // An unterminated string: tokens only.
    write(
        "src/broken.zig",
        "const BrokenZig = struct {};\nconst s = \"open;\n",
    );
    write(
        "src/broken.nim",
        "type BrokenNim = object\nlet s = \"\"\"open\n",
    );
    write("src/broken.jl", "struct BrokenJulia end\ns = \"open\n");
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    // (name, kind, lang_kind, language, owner)
    let rows = |args: &[&str]| -> Vec<[String; 5]> {
        let mut a = vec!["--db", &db, "symbols", "--json", "--no-token-fallback"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                [
                    s("name"),
                    s("kind"),
                    s("lang_kind"),
                    s("language"),
                    s("owner"),
                ]
            })
            .collect()
    };
    let has = |name: &str, kind: &str, lk: &str, lang: &str, owner: &str| {
        let hits = rows(&[name, "--language", lang]);
        assert!(
            hits.iter()
                .any(|r| r[0] == name && r[1] == kind && r[2] == lk && r[4] == owner),
            "{name}/{kind}/{lk}/{lang}/{owner} not in {hits:?}"
        );
    };
    for (name, kind, lk) in [
        ("Point", "type", "struct"),
        ("Color", "type", "enum"),
        ("Shape", "type", "union"),
        ("Handle", "type", "opaque"),
        ("DrawError", "type", "error_set"),
        ("List", "function", "function"),
        ("List", "type", "struct"),
        ("push", "method", "function"),
        ("write", "function", "function"),
        ("max_sides", "constant", "const"),
        ("counter", "variable", "var"),
        ("sides", "variable", "field"),
        ("dark blue", "constant", "enum_member"),
        ("Empty", "constant", "error"),
        ("parse", "function", "test"),
    ] {
        has(name, kind, lk, "zig", "");
    }
    for name in ["name", "dependencies", "w-dep", "url"] {
        has(name, "variable", "key", "zon", "");
    }
    for (name, kind, lk, owner) in [
        ("Shape", "type", "object", ""),
        ("ShapeKind", "type", "enum", ""),
        ("Pair", "type", "tuple", ""),
        ("Drawable", "type", "concept", ""),
        ("Meters", "type", "distinct", ""),
        ("Callback", "type", "type", ""),
        ("radius", "variable", "field", ""),
        ("skRect", "constant", "enum_value", ""),
        ("maxSides", "constant", "const", ""),
        ("origin", "variable", "let", ""),
        ("counter", "variable", "var", ""),
        ("area", "function", "proc", "Shape"),
        ("+", "function", "func", "Point"),
        ("name=", "function", "proc", "Shape"),
        ("draw", "method", "method", "Shape"),
        ("items", "function", "iterator", "Point"),
        ("toFloat", "function", "converter", "Meters"),
        ("withShape", "function", "template", "Shape"),
        ("dump", "function", "macro", ""),
        ("docs", "function", "task", ""),
        ("wdocs", "function", "task", ""),
        ("wversion", "function", "proc", ""),
    ] {
        has(name, kind, lk, "nim", owner);
    }
    for (name, kind, lk, owner) in [
        ("Shapes", "module", "module", ""),
        ("Inner", "module", "baremodule", ""),
        ("Circle", "type", "struct", ""),
        ("Circle", "method", "function", "Circle"),
        ("AbstractShape", "type", "abstract_type", ""),
        ("Handle", "type", "primitive_type", ""),
        ("Color", "type", "enum", ""),
        ("green", "constant", "enum_value", ""),
        ("radius", "variable", "field", ""),
        ("scale!", "function", "function", ""),
        ("show", "function", "function", ""),
        ("shape", "function", "macro", ""),
        ("MAX_SIDES", "constant", "const", ""),
    ] {
        has(name, kind, lk, "julia", owner);
    }
    let grain = |token: &str, grain: &str, lang: &str| -> Vec<(String, String)> {
        let (ok, out, err) = run(&[
            "--db",
            &db,
            "search",
            token,
            "--grain",
            grain,
            "--language",
            lang,
            "--json",
        ]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                (s("symbol"), s("lang_kind"))
            })
            .collect()
    };
    // A name in a routine, with its class and the routine itself. The type a
    // Zig function returns holds its members; a Nim routine rolls up to the
    // type of its first parameter.
    for (token, lang, class, class_kind, method) in [
        ("dx", "zig", "Point", "struct", "distance"),
        ("item", "zig", "List", "struct", "push"),
        ("value", "nim", "Shape", "object", "name="),
        ("new", "julia", "Circle", "struct", "Circle"),
    ] {
        let r = grain(token, "class", lang);
        assert!(
            r.iter().any(|x| x.0.ends_with(class) && x.1 == class_kind),
            "{token}: {r:?}"
        );
        let r = grain(token, "method", lang);
        assert!(r.iter().any(|x| x.0.ends_with(method)), "{token}: {r:?}");
    }
    // The broken files have tokens but no symbols.
    for (name, file) in [
        ("BrokenZig", "src/broken.zig"),
        ("BrokenNim", "src/broken.nim"),
        ("BrokenJulia", "src/broken.jl"),
    ] {
        assert!(rows(&["*", "--file", file]).is_empty(), "{file}");
        let (ok, out, _) = run(&["--db", &db, "search", name, "--json"]);
        assert!(ok && out.contains(file), "{name}: {out}");
    }
    // Bare names: after a range, in backquotes, before `!`, a string prefix.
    for (name, lang) in [
        ("len", "zig"),
        ("n", "nim"),
        ("scale", "julia"),
        ("fmt", "nim"),
    ] {
        let (ok, out, _) = run(&["--db", &db, "search", name, "--language", lang, "--json"]);
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert!(
            ok && !v["results"].as_array().unwrap().is_empty(),
            "{name}: {out}"
        );
    }
    let (ok, out, _) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let langs = &v["repos"][0]["languages"];
    for (lang, files) in [("zig", 2), ("zon", 1), ("nim", 4), ("julia", 2)] {
        assert_eq!(langs[lang]["files"], files, "{lang}: {langs}");
    }
    for old in ["jl", "nims", "nimble"] {
        assert!(langs.get(old).is_none(), "{old}: {langs}");
    }
    // `describe` lists a closed set of symbol kinds for these languages.
    for (lang, set) in [
        ("zig", graph_lang_zig::LANG_KINDS),
        ("zon", graph_lang_zig::ZON_LANG_KINDS),
        ("nim", graph_lang_nim::LANG_KINDS),
        ("julia", graph_lang_julia::LANG_KINDS),
    ] {
        let kinds = langs[lang]["symbol_kinds"].as_object().unwrap();
        assert!(!kinds.is_empty());
        for k in kinds.keys() {
            let lk = k.split_once('/').map_or(k.as_str(), |(_, l)| l);
            assert!(set.contains(&lk), "{lang}: {k}");
        }
    }
}

/// Issue #461: Erlang, Clojure, EDN and OCaml symbols, found by `symbols`,
/// `--grain` and `describe`. `.erl`, `.hrl` and `.escript` files are language
/// `erlang`, `.clj`, `.cljs` and `.cljc` files `clojure`, `.ml` and `.mli`
/// files `ocaml`; `.edn` files keep `edn`.
#[test]
fn erlang_clojure_and_ocaml_symbols() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("repo");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for (from, to) in [
        (
            "graph-lang-erlang/tests/fixtures/shapes.erl",
            "src/shapes.erl",
        ),
        (
            "graph-lang-clojure/tests/fixtures/shapes.clj",
            "src/shapes_clj.clj",
        ),
        ("graph-lang-ocaml/tests/fixtures/shapes.ml", "src/shapes.ml"),
    ] {
        std::fs::copy(crates.join(from), root.join(to)).unwrap();
    }
    let write = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
    write("w.hrl", "-record(w_rec, {w_field = 1 :: integer()}).\n");
    write(
        "w.escript",
        "#!/usr/bin/env escript\n%%! -smp\nmain(_) -> w_main().\nw_main() -> ok.\n",
    );
    write("w.cljs", "(ns w.cljs)\n(defn w-cljs [] 1)\n");
    write("w.cljc", "(ns w.cljc)\n#?(:clj (defn w-cljc [] 1))\n");
    write(
        "deps.edn",
        "{:paths [\"src\"]\n :aliases {:w-dev {:extra-paths [\"dev\"] :deep {:gone {:x 1}}}}\n :deps {org.w/lib {:mvn/version \"1\"}}}\n",
    );
    write("w.mli", "type w_t\nval w_make : int -> w_t\n");
    // An unterminated string: tokens only.
    write("src/broken.erl", "broken_erl() -> ok.\ns() -> \"open.\n");
    write("src/broken.clj", "(defn broken-clj [])\n(def s \"open)\n");
    write("src/broken.edn", "{:broken-edn \"open}\n");
    write("src/broken.ml", "let broken_ml = 1\nlet s = \"open\n");
    let db = d.path().join("g").to_string_lossy().into_owned();
    let (ok, out, err) = run(&[
        "--db",
        &db,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        root.to_str().unwrap(),
    ]);
    assert!(ok, "{out}{err}");
    // (name, kind, lang_kind, language, owner)
    let rows = |args: &[&str]| -> Vec<[String; 5]> {
        let mut a = vec!["--db", &db, "symbols", "--json", "--no-token-fallback"];
        a.extend_from_slice(args);
        let (ok, out, err) = run(&a);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                [
                    s("name"),
                    s("kind"),
                    s("lang_kind"),
                    s("language"),
                    s("owner"),
                ]
            })
            .collect()
    };
    let has = |name: &str, kind: &str, lk: &str, lang: &str, owner: &str| {
        let hits = rows(&[name, "--language", lang]);
        assert!(
            hits.iter()
                .any(|r| r[0] == name && r[1] == kind && r[2] == lk && r[4] == owner),
            "{name}/{kind}/{lk}/{lang}/{owner} not in {hits:?}"
        );
    };
    for (name, kind, lk) in [
        ("shapes", "type", "module"),
        ("area", "method", "function"),
        ("odd name", "method", "function"),
        ("draw", "method", "callback"),
        ("shape", "type", "record"),
        ("name", "variable", "field"),
        ("pair", "type", "type"),
        ("handle", "type", "opaque"),
        ("MAX_SIDES", "constant", "define"),
        ("SQUARE", "function", "define"),
        ("gen_server", "other", "behaviour"),
        ("w_rec", "type", "record"),
        ("w_field", "variable", "field"),
        ("w_main", "function", "function"),
    ] {
        has(name, kind, lk, "erlang", "");
    }
    for (name, kind, lk) in [
        ("demo.shapes", "module", "ns"),
        ("max-sides", "variable", "def"),
        ("registry", "variable", "defonce"),
        ("valid?", "function", "defn-"),
        ("with-shape", "function", "defmacro"),
        ("render", "function", "defmulti"),
        ("render :circle", "method", "defmethod"),
        ("area-test", "function", "deftest"),
        ("Shape", "type", "defprotocol"),
        ("Named", "type", "definterface"),
        ("Circle", "type", "defrecord"),
        ("Box", "type", "deftype"),
        ("Shape", "type", "extend-protocol"),
        ("describe!", "method", "method"),
        ("radius", "variable", "field"),
        ("sides", "other", "spec"),
        ("app", "other", "definition"),
        ("w-cljs", "function", "defn"),
        ("w-cljc", "function", "defn"),
    ] {
        has(name, kind, lk, "clojure", "");
    }
    for name in ["paths", "aliases", "w-dev", "extra-paths"] {
        has(name, "variable", "key", "edn", "");
    }
    assert!(rows(&["gone", "--language", "edn"]).is_empty());
    for (name, kind, lk) in [
        ("Circle", "module", "module"),
        ("Make", "module", "functor"),
        ("SHAPE", "module", "module_type"),
        ("even", "function", "let"),
        ("max_sides", "variable", "let"),
        ("+.", "function", "let"),
        ("prints it", "function", "test"),
        ("color", "type", "type"),
        ("open_", "type", "type_extension"),
        ("Green", "constant", "constructor"),
        ("depth", "variable", "field"),
        ("Bad_shape", "type", "exception"),
        ("length", "function", "external"),
        ("sides", "variable", "val"),
        ("counter", "type", "class"),
        ("readable", "type", "class_type"),
        ("incr", "method", "method"),
        ("w_t", "type", "type"),
        ("w_make", "function", "val"),
    ] {
        has(name, kind, lk, "ocaml", "");
    }
    let grain = |token: &str, grain: &str, lang: &str| -> Vec<(String, String)> {
        let (ok, out, err) = run(&[
            "--db",
            &db,
            "search",
            token,
            "--grain",
            grain,
            "--language",
            lang,
            "--json",
        ]);
        assert!(ok, "{err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                let s = |k: &str| h[k].as_str().unwrap_or_default().to_string();
                (s("symbol"), s("lang_kind"))
            })
            .collect()
    };
    // A name in a routine, with its class and the routine itself.
    for (token, lang, class, class_kind, method) in [
        ("SQUARE", "erlang", "shapes", "module", "area"),
        ("alength", "clojure", "Shape", "extend-protocol", "area"),
        ("step", "ocaml", "counter", "class", "incr"),
    ] {
        let r = grain(token, "class", lang);
        assert!(
            r.iter().any(|x| x.0.ends_with(class) && x.1 == class_kind),
            "{token}: {r:?}"
        );
        let r = grain(token, "method", lang);
        assert!(r.iter().any(|x| x.0.ends_with(method)), "{token}: {r:?}");
    }
    // The broken files have tokens but no symbols.
    for (name, file) in [
        ("broken_erl", "src/broken.erl"),
        ("broken-clj", "src/broken.clj"),
        ("broken-edn", "src/broken.edn"),
        ("broken_ml", "src/broken.ml"),
    ] {
        assert!(rows(&["*", "--file", file]).is_empty(), "{file}");
        let (ok, out, _) = run(&["--db", &db, "search", name, "--json"]);
        assert!(ok && out.contains(file), "{name}: {out}");
    }
    // Bare names: a word in a quoted atom, a macro, a keyword, after `^`, a
    // type variable, a variant tag, a name with primes.
    for (name, lang) in [
        ("kind", "erlang"),
        ("MAX_SIDES", "erlang"),
        ("private", "clojure"),
        ("String", "clojure"),
        ("mvn", "edn"),
        ("Zero", "ocaml"),
        ("name'", "ocaml"),
    ] {
        let (ok, out, _) = run(&["--db", &db, "search", name, "--language", lang, "--json"]);
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert!(
            ok && !v["results"].as_array().unwrap().is_empty(),
            "{name}: {out}"
        );
    }
    let (ok, out, _) = run(&["--db", &db, "describe", "--json"]);
    assert!(ok);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    let langs = &v["repos"][0]["languages"];
    for (lang, files) in [("erlang", 4), ("clojure", 4), ("edn", 2), ("ocaml", 3)] {
        assert_eq!(langs[lang]["files"], files, "{lang}: {langs}");
    }
    for old in ["erl", "hrl", "escript", "clj", "cljs", "cljc", "ml", "mli"] {
        assert!(langs.get(old).is_none(), "{old}: {langs}");
    }
    // `describe` lists a closed set of symbol kinds for these languages.
    for (lang, set) in [
        ("erlang", graph_lang_erlang::LANG_KINDS),
        ("clojure", graph_lang_clojure::LANG_KINDS),
        ("edn", graph_lang_clojure::EDN_LANG_KINDS),
        ("ocaml", graph_lang_ocaml::LANG_KINDS),
    ] {
        let kinds = langs[lang]["symbol_kinds"].as_object().unwrap();
        assert!(!kinds.is_empty());
        for k in kinds.keys() {
            let lk = k.split_once('/').map_or(k.as_str(), |(_, l)| l);
            assert!(set.contains(&lk), "{lang}: {k}");
        }
    }
}
