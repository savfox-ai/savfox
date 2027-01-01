#![expect(clippy::expect_used)]

//! Optional live smoke tests. Build the CLI with cargo build -p savfox-cli --bin savfox,
//! then run cargo test -p savfox-core --test all -- --ignored suite::live_cli::.
//! The selected tests use OPENAI_API_KEY and can incur API charges.

use std::process::{Command, Stdio};

use assert_cmd::prelude::*;
use predicates::prelude::*;
use tempfile::TempDir;

fn run_live(prompt: &str) -> (assert_cmd::assert::Assert, TempDir) {
    let key = std::env::var("OPENAI_API_KEY").expect("selected live test requires OPENAI_API_KEY");
    let dir = TempDir::new().expect("temporary workspace");
    let home = TempDir::new().expect("isolated CLI configuration");
    let binary = savfox_utils::cargo_bin::cargo_bin("savfox").expect("build savfox-cli first");
    let result = Command::new(binary)
        .current_dir(dir.path())
        .env("SAVFOX_HOME", home.path())
        .env(savfox_core::auth::SAVFOX_API_KEY_ENV_VAR, key)
        .args(["exec", "--skip-git-repo-check", "--full-auto", "--", prompt])
        .stdin(Stdio::null())
        .assert();
    (result, dir)
}

#[ignore = "requires a built savfox CLI and a real OPENAI_API_KEY and incurs API charges"]
#[test]
fn live_create_file_hello_txt() {
    let (assert, dir) = run_live(
        "Use the shell tool with the apply_patch command to create a file named hello.txt containing the text 'hello'.",
    );

    assert.success();

    let path = dir.path().join("hello.txt");
    assert!(path.exists(), "hello.txt was not created by the model");

    let contents = std::fs::read_to_string(path).unwrap();

    assert_eq!(contents.trim(), "hello");
}

#[ignore = "requires a built savfox CLI and a real OPENAI_API_KEY and incurs API charges"]
#[test]
fn live_print_working_directory() {
    let (assert, dir) = run_live("Print the current working directory using the shell function.");

    assert
        .success()
        .stdout(predicate::str::contains(dir.path().to_string_lossy()));
}
