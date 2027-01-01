//! Programs of the parity corpus whose reference stdout is checked in
//! (`tests/expected/*.out`, recorded by `tests/expected/capture.sh`), so the
//! comparison runs where no `go` toolchain is installed.

use std::path::Path;
use std::process::Command;

fn check(name: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new(env!("CARGO_BIN_EXE_go"))
        .arg("run")
        .arg(root.join(format!("parity-scripts/{name}.go")))
        .output()
        .expect("spawn go binary");
    let want = std::fs::read(root.join(format!("tests/expected/{name}.out"))).expect("read .out");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&want),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, want);
    assert_eq!(out.status.code(), Some(0));
}

macro_rules! programs {
    ($($name:ident)*) => { $(#[test] fn $name() { check(stringify!($name)); })* };
}

programs! {
    select_nil_channel_and_parked_send
    typed_nil_pointer_in_interface
    value_method_through_nil_pointer
}
