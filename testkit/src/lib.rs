//! What the test suites of several crates share. A dev-dependency by path alone,
//! which `cargo publish` leaves out of a published crate.

use proptest::prelude::ProptestConfig;

/// The configuration of a property that runs `default` cases, or as many as the
/// environment variable `PROPTEST_CASES` says, as the weekly run does
/// (`.github/workflows/weekly-tests.yml`).
///
/// `ProptestConfig::with_cases` ignores the variable, so no suite uses it.
///
/// # Panics
///
/// If the variable is not a number: a long run at the default would look like a
/// pass.
pub fn cases(default: u32) -> ProptestConfig {
    let cases = match std::env::var_os("PROPTEST_CASES") {
        None => default,
        Some(given) => given
            .to_str()
            .and_then(|given| given.parse().ok())
            .unwrap_or_else(|| panic!("PROPTEST_CASES must be a number, not {given:?}")),
    };
    ProptestConfig {
        cases,
        ..ProptestConfig::default()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// Every `proptest_config` in the workspace, with its file.
    fn configs(dir: &Path, found: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            let name = path.file_name().expect("a name").to_string_lossy();
            if path.is_dir() {
                // Neither is in the workspace.
                if !name.starts_with('.') && name != "target" && name != "spikes" {
                    configs(&path, found);
                }
            } else if name.ends_with(".rs") {
                let source = std::fs::read_to_string(&path).expect("read");
                for line in source.lines().filter(|l| l.contains("#![proptest_config")) {
                    found.push((path.display().to_string(), line.trim().to_owned()));
                }
            }
        }
    }

    /// A property with no configuration follows the variable by itself.
    #[test]
    fn every_configured_property_follows_the_variable() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut found = Vec::new();
        configs(&root, &mut found);
        // This file has the text once itself, in the filter above.
        found.retain(|(file, _)| !file.ends_with("testkit/src/lib.rs"));
        assert!(found.len() > 30, "only {} found", found.len());
        found.retain(|(_, line)| !line.contains("acetone_testkit::cases("));
        assert!(
            found.is_empty(),
            "use acetone_testkit::cases, which PROPTEST_CASES can raise: {found:#?}"
        );
    }
}
