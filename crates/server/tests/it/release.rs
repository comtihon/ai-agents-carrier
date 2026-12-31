//! What tests may do must not be possible in the binary that is shipped, and
//! the chart protects the pod it runs in.

use std::path::Path;
use std::process::Command;

/// Features that open a way around the network rules.
const TEST_ONLY: [&str; 2] = ["test-upstreams", "test-server"];

fn root() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

/// The features `cargo build -p carrier-server` enables on this platform (the
/// packages of others need not be downloaded), or with `edges`
/// `normal,dev` those of its tests.
fn features(edges: &str) -> String {
    let output = Command::new(env!("CARGO"))
        .args(["tree", "--locked", "--offline", "-p", "carrier-server", "-e"])
        .arg(format!("{edges},features"))
        .current_dir(root())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn no_test_feature_is_in_a_build() {
    let (built, tested) = (features("normal,build"), features("normal,build,dev"));
    for feature in TEST_ONLY {
        let line = format!("feature \"{feature}\"");
        assert!(!built.contains(&line), "{feature} is in the release binary");
        assert!(tested.contains(&line), "{feature} is not found where it is enabled: this test sees nothing");
    }
}

/// `--workspace` or `--all-features` would enable them after all.
#[test]
fn the_image_builds_the_server_alone() {
    let dockerfile = std::fs::read_to_string(root().join("Dockerfile")).unwrap();
    let builds: Vec<&str> = dockerfile.lines().filter_map(|line| Some(&line[line.find("cargo build")?..])).collect();
    assert!(!builds.is_empty());
    for build in builds {
        assert_eq!(build.trim(), "cargo build --release --locked -p carrier-server");
    }
    let manifest = std::fs::read_to_string(root().join("Cargo.toml")).unwrap();
    assert!(manifest.contains("resolver = \"2\""), "resolver 1 joins the features of tests and builds");
    assert!(!manifest.contains("debug-assertions"), "the guard in carrier-integrations relies on their default");
}

/// The pod holds live agent sessions and run leases: moving it to drain a node
/// cancels every agent at work.
#[test]
fn the_cluster_autoscaler_leaves_the_pod_alone() {
    let chart = |file: &str| std::fs::read_to_string(root().join("helm").join(file)).unwrap();
    let values: serde_json::Value = serde_norway::from_str(&chart("values.yaml")).unwrap();
    assert_eq!(values["podAnnotations"]["cluster-autoscaler.kubernetes.io/safe-to-evict"], "false");
    let deployment = chart("templates/deployment.yaml");
    let pod = deployment.split_once("\n  template:").unwrap().1.split_once("\n    spec:").unwrap().0;
    assert!(pod.contains(".Values.podAnnotations"), "{pod}");
}
