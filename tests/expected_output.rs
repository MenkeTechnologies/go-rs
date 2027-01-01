//! Programs of the parity corpus whose reference stdout is checked in
//! (`tests/expected/*.txt`, recorded by `tests/expected/capture.sh`), so the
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
    let want = std::fs::read(root.join(format!("tests/expected/{name}.txt")))
        .expect("read expected output");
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
    defer_recover_order
    errorf_wrapping
    generic_collections
    generic_constraints
    generic_containers
    generic_written_types
    go_defer_type_arguments
    goroutine_patterns
    iter_pull_and_spread_defer
    local_types_same_name
    select_nil_channel_and_parked_send
    sync_waiting
    type_assertion_panic_text
    typed_nil_pointer_in_interface
    value_method_through_nil_pointer
}

/// Unlocking an unlocked mutex is a fatal error, which no `recover` catches and
/// no deferred call outlives.
#[test]
fn unlock_of_unlocked_mutex_is_fatal() {
    let src = "package main\n\
        import (\"fmt\"; \"sync\")\n\
        func main() {\n\
        \tdefer fmt.Println(\"deferred\")\n\
        \tdefer func() { recover() }()\n\
        \tvar mu sync.Mutex\n\
        \tfmt.Println(\"start\")\n\
        \tmu.Unlock()\n\
        }\n";
    let err = gors::run_program(src, "").unwrap_err();
    assert_eq!(err, "fatal error: sync: unlock of unlocked mutex");
}
