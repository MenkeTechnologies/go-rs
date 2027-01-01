//! `math`'s transcendental functions against Go's results to the last bit:
//! `parity-scripts/math_go_algorithms.go` on the architecture the test runs on.
//! The two expectations were recorded with `GOARCH` set, since Go fuses
//! `x*y + z` on arm64 alone and has assembly of its own on each.
#![cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]

use std::process::Command;

/// The functions amd64's `Exp` reaches. Its assembly fuses when the processor
/// can, and the recorded run was on one that could not.
const OVER_EXP: &[&str] = &["Exp", "Sinh", "Cosh", "Tanh", "Pow", "Erf", "Erfc", "Gamma"];

#[cfg(target_arch = "x86_64")]
fn exp_fuses() -> bool {
    std::is_x86_feature_detected!("avx") && std::is_x86_feature_detected!("fma")
}

#[cfg(target_arch = "aarch64")]
fn exp_fuses() -> bool {
    false
}

#[test]
fn results_are_gos_to_the_last_bit() {
    let root = env!("CARGO_MANIFEST_DIR");
    let out = Command::new(env!("CARGO_BIN_EXE_go"))
        .args([
            "run",
            &format!("{root}/parity-scripts/math_go_algorithms.go"),
        ])
        .output()
        .expect("spawn go binary");
    let arch = std::env::consts::ARCH;
    let want = std::fs::read_to_string(format!(
        "{root}/tests/expected/math_go_algorithms.{arch}.txt"
    ))
    .expect("read expected output");
    let got = String::from_utf8(out.stdout).expect("UTF-8 output");
    assert_eq!(got.lines().count(), want.lines().count());
    let fuses = exp_fuses();
    for (got, want) in got.lines().zip(want.lines()) {
        let name = want.split(' ').next().unwrap_or_default();
        if !(fuses && OVER_EXP.contains(&name)) {
            assert_eq!(got, want);
        }
    }
}
