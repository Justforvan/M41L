//! Public-tree boundary: no private agent or planning paths may be committed.

use std::fs;

use super::repo_root;

#[test]
fn tree_contains_no_private_agent_or_planning_files() {
    assert!(is_private_name("_bmad-output"));
    assert!(is_private_name("_bmad"));
    assert!(is_private_name(".agent"));
    assert!(is_private_name(".agents"));
    assert!(is_private_name(".claude"));
    assert!(!is_private_name("src"));
    assert!(!is_private_name(".github"));

    let root = repo_root();
    let mut violations = Vec::new();
    let mut stack = vec![root.clone()];

    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .unwrap_or_else(|err| panic!("cannot read {}: {err}", dir.display()));
        for entry in entries {
            let entry = entry.unwrap_or_else(|err| panic!("bad entry in {}: {err}", dir.display()));
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" || name == "target" || name == "dist" {
                continue;
            }
            let path = entry.path();
            if is_private_name(&name) {
                violations.push(path.display().to_string());
                continue;
            }
            let is_dir = entry
                .file_type()
                .map(|file_type| file_type.is_dir())
                .unwrap_or(false);
            if is_dir {
                stack.push(path);
            }
        }
    }

    assert!(
        violations.is_empty(),
        "public tree contains private agent/planning paths: {violations:?}"
    );
}

fn is_private_name(name: &str) -> bool {
    name.starts_with("_bmad") || name.starts_with(".agent") || name.starts_with(".claude")
}
