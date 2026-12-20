//! `PATELE_WORKSPACE_DIR` override and default for per-user workspace roots.

use patelebot_core::PatelebotPaths;

#[test]
fn workspace_root_defaults_to_home_subdir_and_honors_override() {
    let tmp = tempfile::TempDir::new().unwrap();
    let paths = PatelebotPaths {
        root: tmp.path().join(".patelebot"),
        projects_root: tmp.path().join("projects"),
    };
    std::env::set_var("PATELE_WORKSPACE_DIR", tmp.path().join("custom-ws"));
    assert_eq!(paths.workspace_root(), tmp.path().join("custom-ws"));
    std::env::set_var("PATELE_WORKSPACE_DIR", "");
    assert_eq!(paths.workspace_root(), paths.root.join("workspace"));
    std::env::remove_var("PATELE_WORKSPACE_DIR");
}
