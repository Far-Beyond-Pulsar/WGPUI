//! `xattr` 0.2.3 does not compile against libc 0.2.190 or later, and a libc cap in this manifest would hold
//! every downstream application back with it (WGPUI#275). So the old chain must stay out of the graph.

const LOCKFILE: &str = include_str!("../Cargo.lock");

#[test]
fn the_old_xattr_chain_is_not_in_the_graph() {
    for package in ["zed-async-tar", "gpui_http_client"] {
        assert!(
            !LOCKFILE.contains(&format!("name = \"{package}\"")),
            "{package} brings back xattr 0.2.3, which needs a libc cap"
        );
    }
}
