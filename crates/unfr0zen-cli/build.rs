//! The version --version reports: UNFR0ZEN_BUILD_VERSION, else the package's,
//! as the GUI has it.

fn main() {
    println!("cargo:rerun-if-env-changed=UNFR0ZEN_BUILD_VERSION");
    // Release builds get theirs from the tag (CI, utils/make_macos_app.sh);
    // others are development builds, which do not update themselves.
    let version =
        std::env::var("UNFR0ZEN_BUILD_VERSION").unwrap_or_else(|_| std::env::var("CARGO_PKG_VERSION").unwrap());
    println!("cargo:rustc-env=UNFR0ZEN_BUILD_VERSION={version}");
}
