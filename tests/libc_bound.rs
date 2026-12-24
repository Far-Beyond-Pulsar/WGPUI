//! `xattr` 0.2.3 does not compile against libc 0.2.190 or later (WGPUI#275).
//! While it is in the dependency graph, the manifest must hold libc below that,
//! or the next `cargo update` breaks the Linux build.

const MANIFEST: &str = include_str!("../Cargo.toml");
const LOCKFILE: &str = include_str!("../Cargo.lock");

/// The versions the lockfile holds of `package`.
fn locked(package: &str) -> Vec<&'static str> {
    let name = format!("name = \"{package}\"");
    let mut lines = LOCKFILE.lines();
    let mut versions = Vec::new();
    while let Some(line) = lines.next() {
        if line == name
            && let Some(version) = lines
                .next()
                .and_then(|next| next.strip_prefix("version = \""))
        {
            versions.push(version.trim_end_matches('"'));
        }
    }
    versions
}

#[test]
fn libc_is_capped_while_the_old_xattr_is_in_the_graph() {
    if !locked("xattr").contains(&"0.2.3") {
        return;
    }
    assert!(
        MANIFEST
            .lines()
            .any(|line| line.trim() == r#"libc = ">=0.2, <0.2.190""#),
        "Cargo.toml must cap libc below 0.2.190 while xattr 0.2.3 is a dependency"
    );
}
