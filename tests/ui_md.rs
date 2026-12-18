//! The UI renders persona/memory/orders as markdown. The renderer is plain JS, so it is exercised
//! under node with a DOM stub (tests/md_doc.mjs). Skipped when node is not installed.
use std::process::Command;

#[test]
fn markdown_renderer_builds_expected_tree() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let out = match Command::new("node")
        .arg(format!("{dir}/tests/md_doc.mjs"))
        .arg(format!("{dir}/src/ui/assets/app.js"))
        .output()
    {
        Ok(o) => o,
        Err(_) => {
            eprintln!("node not found: skipping");
            return;
        }
    };
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}
