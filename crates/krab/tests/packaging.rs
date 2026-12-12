//! The PyPI distribution name differs from the executable and Python module.

#[test]
fn pypi_distribution_keeps_the_krab_command_and_module() {
    let manifest = include_str!("../../../pyproject.toml");
    let project = manifest
        .lines()
        .skip_while(|line| line.trim() != "[project]")
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with('['));
    assert!(
        project
            .into_iter()
            .any(|line| line.trim() == "name = \"kapicorp-krab\""),
        "the wheel must target the kapicorp-krab project on PyPI"
    );
    assert!(
        manifest
            .lines()
            .any(|line| line.trim() == "bindings = \"bin\"")
    );
    assert!(
        manifest
            .lines()
            .any(|line| line.trim() == "module-name = \"krab\"")
    );
    assert!(include_str!("../../../python/krab/__main__.py").contains("find_krab_bin"));
    assert!(std::path::Path::new(env!("CARGO_BIN_EXE_krab")).is_file());
}
