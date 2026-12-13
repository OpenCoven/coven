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

#[test]
fn workspace_crates_do_not_reintroduce_chrono() {
    // Inspect resolved package names so renamed and workspace-inherited
    // dependencies count. The pinned upstream Host still needs Chrono.
    let lock: toml::Table = toml::from_str(include_str!("../../../Cargo.lock"))
        .unwrap_or_else(|error| panic!("unable to parse Cargo.lock: {}", error.message()));
    for package in lock["package"].as_array().unwrap() {
        if package.get("source").is_some() {
            continue;
        }
        if let Some(dependencies) = package.get("dependencies") {
            for dep in dependencies.as_array().unwrap() {
                assert!(
                    !matches!(
                        dep.as_str().unwrap().split_whitespace().next(),
                        Some("chrono" | "chrono-tz")
                    ),
                    "{} depends on {dep}",
                    package["name"]
                );
            }
        }
    }
}
