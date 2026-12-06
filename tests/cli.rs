//! The binary itself: what it says about itself.

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_myformer");

fn version_of(arg: &str) -> String {
    let o = Command::new(BIN).arg(arg).output().unwrap();
    assert!(o.status.success(), "{arg}: {o:?}");
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}

#[test]
fn version() {
    // A release's build names its version; any other build is dev.
    let want = format!(
        "myformer {}",
        option_env!("MYFORMER_VERSION")
            .filter(|v| !v.is_empty())
            .unwrap_or("dev")
    );
    assert_eq!(version_of("version"), want);
    assert_eq!(version_of("--version"), want);
}
