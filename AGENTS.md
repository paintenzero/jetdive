# Versioning

Bump the application patch version once per development turn, unless the user specifies an explicit version for that turn. Update `Cargo.toml` and regenerate `Cargo.lock` with Cargo. Verify the built binary with `./target/debug/jetkvm-remote --version`.
