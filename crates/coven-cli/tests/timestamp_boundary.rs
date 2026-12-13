//! All persisted and wire RFC 3339 conversions go through the CLI facade.
//! Scan source text so calls inside macros and conditional code count too.
use std::path::Path;

#[test]
fn no_direct_wire_conversions_outside_the_facade() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut directories = vec![root.clone()];
    let mut violations = Vec::new();
    let direct =
        regex::Regex::new(r"\b(parse_from_rfc3339|to_rfc3339(_opts)?|duration_trunc)\s*\(")
            .unwrap();
    while let Some(dir) = directories.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                directories.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && path != root.join("timestamp.rs")
            {
                let source = std::fs::read_to_string(&path).unwrap();
                if direct.is_match(&source) {
                    violations.push(path.strip_prefix(&root).unwrap().to_owned());
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "route timestamp operations through timestamp.rs in {violations:?}"
    );
}
