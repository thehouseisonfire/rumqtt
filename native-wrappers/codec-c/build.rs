use std::env;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    // CMake installs the Cargo artifact verbatim. Give every macOS build
    // the same identity, including builds outside the release workflow.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo::rustc-link-arg-cdylib=-Wl,-install_name,@rpath/libmqttbytes.dylib");
    }
}
