//! Renders the fixture inventory and compares the `kapitan inventory -t`
//! document with what kapitan 0.36.3 printed (`tests/fixtures/expected`).

use std::path::PathBuf;

use krab_inventory::emit::yaml::{DumpOptions, dump_yaml};
use krab_inventory::{Inventory, InventoryConfig};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

/// The expected documents are generated with `compose_target_name=True` and
/// `enable_class_wildcards=True` (`tests/fixtures/generate_expected.py`), so
/// the fixture inventory is opened the same way; both default to off, as in
/// the reference.
fn fixture_inventory() -> Inventory {
    let mut cfg = InventoryConfig::new(fixtures().join("inventory"));
    cfg.compose_target_name = true;
    cfg.class_wildcards = true;
    Inventory::new(
        cfg,
        std::sync::Arc::new(krab_inventory::resolvers::Registry::with_builtins()),
    )
}

#[test]
fn renders_like_the_reference() {
    let inv = fixture_inventory();
    let report = inv.render_all().expect("discover targets");
    if let Some(e) = report.errors.first() {
        panic!("{e}");
    }
    let mut checked = 0;
    for entry in std::fs::read_dir(fixtures().join("expected")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_string_lossy().to_string();
        let expected = std::fs::read_to_string(&path).unwrap();
        let target = report
            .targets
            .get(&name)
            .unwrap_or_else(|| panic!("target {name} not rendered"));
        let actual = dump_yaml(&target.to_document(), &DumpOptions::default());
        if actual != expected {
            let diff: Vec<String> = expected
                .lines()
                .zip(actual.lines())
                .enumerate()
                .filter(|(_, (a, b))| a != b)
                .take(5)
                .map(|(i, (a, b))| format!("line {}:\n  expected: {a}\n  actual:   {b}", i + 1))
                .collect();
            panic!(
                "target {name} differs from the reference output:\n{}",
                diff.join("\n")
            );
        }
        checked += 1;
    }
    assert!(checked >= 3, "expected fixtures present");

    // The loop above catches an expected file with no target behind it. The
    // other direction is the one that goes quiet: a target added without its
    // expected output is never compared against the reference at all.
    let undocumented: Vec<&String> = report
        .targets
        .keys()
        .filter(|name| {
            !fixtures()
                .join("expected")
                .join(format!("{name}.yaml"))
                .exists()
        })
        .collect();
    assert!(
        undocumented.is_empty(),
        "fixture targets with no tests/fixtures/expected/<name>.yaml: {undocumented:?}\n\
         Regenerate with the reference implementation (tests/fixtures/README.md)."
    );
}

#[test]
fn explain_reports_overrides() {
    let inv = fixture_inventory();
    let target = inv.render_named("env.prod").unwrap();
    let e = krab_inventory::explain::explain(&inv, &target, "database.engine").unwrap();
    assert_eq!(e.value.py_str(), "mysql");
    assert!(
        e.origin
            .as_ref()
            .unwrap()
            .file
            .ends_with("targets/env/prod.yml")
    );
    assert_eq!(e.history.len(), 1, "{:?}", e.history);
    let e = krab_inventory::explain::explain(&inv, &target, "database.hosts").unwrap();
    assert!(
        e.history.len() >= 2,
        "list appends recorded: {:?}",
        e.history
    );
    let e = krab_inventory::explain::explain(&inv, &target, "app.hostname").unwrap();
    assert!(e.resolved_from.is_some());
}

#[test]
fn single_target_render_touches_only_its_closure() {
    let inv = fixture_inventory();
    let target = inv.render_named("bare").unwrap();
    let files: Vec<String> = target
        .files
        .iter()
        .map(|f| f.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert_eq!(files, vec!["bare.yml", "common.yml", "empty.yml"]);
    assert!(
        target
            .probes
            .iter()
            .any(|p| p.ends_with("classes/common/init.yml")),
        "misses are recorded"
    );
}

/// Registered resolvers the fixture inventory does not call yet. A name
/// leaves this list when a fixture case calls it; the test fails while a
/// name here is called or no longer registered.
const UNCALLED_RESOLVERS: &[&str] = &[
    "oc.env",
    "oc.deprecated",
    "yaml",
    "from_file",
    "filename",
    "parent_filename",
    "path",
    "parent_path",
    "to_csv",
    "pluck",
    "nested_dict_to_list_of_dicts",
    "select_fields",
    "join",
    "join_quoted",
];

fn read_tree(dir: &std::path::Path, out: &mut String) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            read_tree(&path, out);
        } else {
            out.push_str(&std::fs::read_to_string(&path).unwrap());
        }
    }
}

#[test]
fn every_registered_resolver_is_called_by_the_fixture() {
    let mut text = String::new();
    for dir in ["classes", "targets"] {
        read_tree(&fixtures().join("inventory").join(dir), &mut text);
    }
    let called = |name: &str| {
        text.contains(&format!("${{{name}:")) || text.contains(&format!("${{{name}}}"))
    };
    let registered = krab_inventory::resolvers::Registry::with_builtins().names();
    let uncalled: Vec<&String> = registered
        .iter()
        .filter(|n| !called(n) && !UNCALLED_RESOLVERS.contains(&n.as_str()))
        .collect();
    assert!(
        uncalled.is_empty(),
        "registered resolvers no class or target under tests/fixtures/inventory calls: {uncalled:?}\n\
         Add a fixture case (tests/fixtures/README.md) or, for a krab-only resolver, list it in UNCALLED_RESOLVERS."
    );
    let stale: Vec<&&str> = UNCALLED_RESOLVERS
        .iter()
        .filter(|n| called(n) || !registered.iter().any(|r| r == *n))
        .collect();
    assert!(
        stale.is_empty(),
        "UNCALLED_RESOLVERS names resolvers that are called by the fixture or not registered: {stale:?}"
    );
}
