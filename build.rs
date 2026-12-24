// Include microphone usage metadata for standalone macOS executables as well
// as the .app. Cargo runs the CLI outside of the bundle during development.
fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    println!("cargo:rerun-if-changed=macos/Info.plist");
    let path = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("Info.plist");
    let plist = std::fs::read_to_string("macos/Info.plist")
        .unwrap()
        .replace("APP_VERSION", env!("CARGO_PKG_VERSION"))
        .replace(
            "<string>JetKVM Remote</string>",
            "<string>jetkvm-remote</string>",
        );
    std::fs::write(&path, plist).unwrap();
    println!(
        "cargo:rustc-link-arg-bin=jetkvm-remote=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        path.display()
    );
}
