//! The chat can move out of carrier only while it needs no more of it than the
//! ports.

#[test]
fn carrier_core_is_the_only_crate_of_carrier() {
    let manifest = include_str!("../../Cargo.toml");
    let mut section = "";
    let mut found = Vec::new();
    for line in manifest.lines() {
        if line.starts_with('[') {
            section = line;
        } else if line.starts_with("carrier-") && section != "[dev-dependencies]" {
            found.push(line);
        }
    }
    assert_eq!(found, ["carrier-core.workspace = true"]);
}
