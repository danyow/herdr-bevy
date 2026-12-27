//! 有这个集成测试，`cargo test` 才会构建 hb-x-hello 本身，核心的约定测试要用它。

use std::process::Command;

#[test]
fn prints_manifest() {
    let out = Command::new(env!("CARGO_BIN_EXE_hb-x-hello")).arg("--hb-manifest").env_clear().output().unwrap();
    let manifest = hf_ext_sdk::manifest::Manifest::parse(&out.stdout, "hello").unwrap();
    assert_eq!(manifest.interface, 1);
    assert!(manifest.has_hook("role-check") && manifest.tabs[0].key == "hello");
}
