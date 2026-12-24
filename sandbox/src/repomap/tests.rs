//! The repo map, against files held in the test.

use std::collections::HashMap;

use super::langs::Lang;
use super::{Cache, Tree, collect};

thread_local! {
    /// The paths the caller's patterns were tried on, by this test's thread.
    pub(super) static GLOBBED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn build(files: &[(String, String)], budget: u32) -> String {
    super::build(files, budget, false, &Cache::default())
}

fn files(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items.iter().map(|(path, text)| (path.to_string(), text.to_string())).collect()
}

#[test]
fn every_language_has_a_tags_query_that_its_grammar_accepts() {
    for lang in Lang::ALL {
        assert!(lang.query().is_some(), "{lang:?}");
    }
}

#[test]
fn definitions_are_found_in_every_language() {
    let map = build(
        &files(&[
            ("a.rs", "pub struct RustThing;\nfn rust_fn() {}\n"),
            ("b.py", "class PyThing:\n    def py_method(self):\n        pass\n\ndef py_fn():\n    pass\n"),
            ("c.js", "function jsFn() {}\nclass JsThing {}\n"),
            ("d.ts", "interface TsThing { x: number }\nfunction tsFn(): void {}\n"),
            ("e.tsx", "function TsxThing() { return <div/>; }\n"),
            ("f.go", "package f\n\nfunc GoFn() {}\n\ntype GoThing struct{}\n"),
        ]),
        1_000,
    );
    for name in [
        "RustThing",
        "rust_fn",
        "PyThing",
        "py_fn",
        "jsFn",
        "JsThing",
        "TsThing",
        "tsFn",
        "TsxThing",
        "GoFn",
        "GoThing",
    ] {
        assert!(map.contains(name), "{name} is missing from:\n{map}");
    }
}

#[test]
fn the_file_other_files_refer_to_comes_first() {
    let map = build(
        &files(&[
            ("z_solo.rs", "pub fn solo() {}\n"),
            ("a_core.rs", "pub fn popular() {}\npub fn lonely() {}\n"),
            ("b_user.rs", "pub fn user_b() { popular(); }\n"),
            ("c_user.rs", "pub fn user_c() { popular(); }\n"),
        ]),
        1_000,
    );
    let at = |path: &str| map.find(path).unwrap_or_else(|| panic!("{path} is missing from:\n{map}"));
    assert!(at("a_core.rs") < at("b_user.rs"), "{map}");
    assert!(at("a_core.rs") < at("z_solo.rs"), "{map}");
}

#[test]
fn what_a_file_refers_to_in_itself_does_not_rank_it() {
    let map = build(
        &files(&[
            ("a_selfish.rs", "pub fn loop_a() { loop_a(); loop_a(); }\n"),
            ("b_plain.rs", "pub fn used() {}\n"),
            ("c_user.rs", "pub fn caller() { used(); }\n"),
        ]),
        1_000,
    );
    assert!(map.find("b_plain.rs") < map.find("a_selfish.rs"), "{map}");
}

#[test]
fn the_map_stays_within_its_budget_and_is_cut_between_lines() {
    let many: Vec<(String, String)> = (0..40)
        .map(|n| (format!("src/file{n}.rs"), format!("pub fn first_{n}() {{}}\npub fn second_{n}() {{}}\n")))
        .collect();
    for budget in 1..=120 {
        let map = build(&many, budget);
        assert!(map.len() <= budget as usize * 4, "{} bytes for {budget} tokens", map.len());
        assert!(map.is_empty() || map.ends_with('\n'), "cut inside a line: {map:?}");
    }
    assert!(build(&many, 1_000).contains("src/file39.rs"), "a large budget outlines every file");
}

#[test]
fn the_same_files_give_the_same_map_in_any_order() {
    let mut items = files(&[
        ("a.rs", "pub fn a() { b(); }\n"),
        ("b.rs", "pub fn b() { c(); }\n"),
        ("c.rs", "pub fn c() { a(); }\n"),
        ("d.py", "def d():\n    a()\n"),
    ]);
    let first = build(&items, 500);
    items.reverse();
    assert_eq!(first, build(&items, 500));
}

#[test]
fn a_map_built_again_parses_only_what_changed() {
    use std::sync::atomic::Ordering::SeqCst;
    let cache = Cache::default();
    let mut items =
        files(&[("a.rs", "pub fn a() {}\n"), ("b.rs", "pub fn b() { a(); }\n"), ("c.py", "def c():\n    pass\n")]);
    let first = super::build(&items, 500, false, &cache);
    assert_eq!(cache.parses.load(SeqCst), 3);
    assert_eq!(super::build(&items, 500, false, &cache), first);
    assert_eq!(cache.parses.load(SeqCst), 3, "nothing changed, so nothing was parsed");
    items[1].1 = "pub fn b() { a(); }\npub fn extra() {}\n".into();
    assert!(super::build(&items, 500, false, &cache).contains("extra"));
    assert_eq!(cache.parses.load(SeqCst), 4, "only the changed file was parsed");
    items.remove(2);
    let without = super::build(&items, 500, false, &cache);
    assert!(!without.contains("c.py"), "{without}");
    assert_eq!(cache.outlines.lock().unwrap().len(), 2, "a file that is gone is forgotten");
}

#[test]
fn text_that_is_not_source_gives_what_it_can_and_never_panics() {
    let map = build(&files(&[("broken.rs", "fn (((( {{{ struct\n"), ("ok.rs", "pub fn fine() {}\n")]), 500);
    assert!(map.contains("fine"), "{map}");
}

fn tree(items: &[(&str, &str)]) -> HashMap<String, String> {
    items.iter().map(|(path, text)| (path.to_string(), text.to_string())).collect()
}

async fn collected(tree: &HashMap<String, String>, exclude: &[&str]) -> Vec<String> {
    let exclude: Vec<String> = exclude.iter().map(|glob| glob.to_string()).collect();
    let mut paths: Vec<String> = collect(tree, &exclude).await.0.into_iter().map(|(path, _)| path).collect();
    paths.sort();
    paths
}

#[tokio::test]
async fn the_walk_reads_only_source_the_caller_allows() {
    let tree = tree(&[
        ("src/lib.rs", "pub fn lib() {}\n"),
        ("src/nested/deep.py", "def deep():\n    pass\n"),
        ("secrets/key.rs", "pub fn key() {}\n"),
        (".hidden/x.rs", "pub fn x() {}\n"),
        ("node_modules/pkg/index.js", "function p() {}\n"),
        ("target/debug/build.rs", "fn b() {}\n"),
        ("README.md", "# not source\n"),
        ("src/.private.rs", "pub fn private() {}\n"),
    ]);
    assert_eq!(collected(&tree, &["secrets/**"]).await, ["src/lib.rs", "src/nested/deep.py"]);
}

#[tokio::test]
async fn the_callers_patterns_are_tried_once_and_only_on_what_could_be_in_the_map() {
    let big = "x".repeat(super::MAX_FILE_BYTES as usize + 1);
    let tree = tree(&[
        ("assets/a.png", ""),
        ("assets/b.png", ""),
        ("node_modules/pkg/index.js", "function p() {}\n"),
        ("src/lib.rs", "pub fn lib() {}\n"),
        ("src/.private.rs", "pub fn private() {}\n"),
        ("src/big.rs", &big),
        ("secrets/key.rs", "pub fn key() {}\n"),
    ]);
    GLOBBED.take();
    assert_eq!(collected(&tree, &["secrets/**"]).await, ["src/lib.rs"]);
    let mut globbed = GLOBBED.take();
    globbed.sort();
    assert_eq!(globbed, ["assets", "secrets", "src", "src/lib.rs"], "an excluded folder isn't walked");
}

#[tokio::test]
async fn the_walk_leaves_out_what_gitignore_files_ignore() {
    let tree = tree(&[
        (".gitignore", "generated/\n*.gen.rs\n/top_only.rs\n"),
        ("generated/a.rs", "pub fn a() {}\n"),
        ("src/b.gen.rs", "pub fn b() {}\n"),
        ("top_only.rs", "pub fn t() {}\n"),
        ("src/top_only.rs", "pub fn nested_t() {}\n"),
        ("src/keep.rs", "pub fn keep() {}\n"),
        ("src/.gitignore", "local.rs\n!b.gen.rs\n"),
        ("src/local.rs", "pub fn local() {}\n"),
        ("other/local.rs", "pub fn other_local() {}\n"),
    ]);
    assert_eq!(collected(&tree, &[]).await, ["other/local.rs", "src/b.gen.rs", "src/keep.rs", "src/top_only.rs"]);
}

#[tokio::test]
async fn the_walk_keeps_going_past_a_file_it_cannot_read() {
    struct Unreadable(HashMap<String, String>);

    #[async_trait::async_trait]
    impl Tree for Unreadable {
        async fn list(&self, dir: &str) -> Option<Vec<breacher_contracts::DirEntry>> {
            self.0.list(dir).await
        }

        async fn read(&self, path: &str) -> Option<String> {
            if path == "b.rs" { None } else { self.0.read(path).await }
        }
    }

    let tree =
        Unreadable(tree(&[("a.rs", "pub fn a() {}\n"), ("b.rs", "pub fn b() {}\n"), ("c.rs", "pub fn c() {}\n")]));
    let paths: Vec<String> = collect(&tree, &[]).await.0.into_iter().map(|(path, _)| path).collect();
    assert_eq!(paths, ["a.rs", "c.rs"]);
}

#[test]
fn a_file_that_does_not_fit_is_left_for_ones_that_do() {
    let map = build(
        &files(&[
            ("a/very/long/path/to/the/core/of/everything.rs", "pub fn core() {}\n"),
            ("user.rs", "pub fn user() { core(); }\n"),
        ]),
        6,
    );
    assert!(map.contains("user.rs"), "{map:?}");
    assert!(map.len() <= 24, "{map:?}");
}

#[tokio::test]
async fn a_walk_that_reaches_its_limit_says_the_map_is_partial() {
    let mut items: Vec<(String, String)> =
        (0..super::MAX_DIRS + 10).map(|n| (format!("data{n}/f.csv"), String::new())).collect();
    items.push(("zsrc/main.rs".into(), "pub fn main() {}\n".into()));
    let wide: HashMap<String, String> = items.into_iter().collect();
    let (found, partial) = collect(&wide, &[]).await;
    assert!(partial);
    assert_eq!(found.iter().map(|(path, _)| path.as_str()).collect::<Vec<_>>(), ["zsrc/main.rs"]);
    let map = match super::run(&wide, 1_000, &[], &Cache::default()).await {
        breacher_contracts::Outcome::Text { content } => content,
        other => panic!("{other:?}"),
    };
    assert!(map.contains("zsrc/main.rs") && map.ends_with("(partial: only part of the workspace was read)\n"), "{map}");
    let (_, whole) = collect(&tree(&[("src/a.rs", "pub fn a() {}\n")]), &[]).await;
    assert!(!whole, "a small workspace is read whole");
}
