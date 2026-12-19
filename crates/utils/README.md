# savfox-utils

Native consumers opt into `image` for image loading, `pty` for terminal processes, or `test-support` for Cargo binary and runfile lookup. Enable `test-support` in development dependencies or test fixture packages only.

Run `cargo test -p savfox-utils --all-features` to include tests for optional modules. Use `cargo tree -p savfox-protocol -e normal` to inspect the base dependency set without test feature unification.
