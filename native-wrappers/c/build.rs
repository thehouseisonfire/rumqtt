use std::env;
use std::path::PathBuf;

fn main() {
    #[cfg(feature = "publish-buffer-proof")]
    {
        println!("cargo:rerun-if-changed=tests/native/publish_buffer_owner.c");
        cc::Build::new()
            .file("tests/native/publish_buffer_owner.c")
            .compile("publish_buffer_owner");
    }
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=cbindgen.toml");
    println!("cargo:rerun-if-changed=cbindgen-functions.toml");
    println!("cargo:rerun-if-changed=include/rumqttc.h");

    let crate_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("manifest directory"));
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"))
        .join("rumqttc.generated.h");
    // Regenerate the headers when a cached build directory is missing either file.
    println!("cargo:rerun-if-changed={}", output.display());
    let config = cbindgen::Config::from_file(crate_dir.join("cbindgen.toml"))
        .expect("valid cbindgen configuration");
    cbindgen::Builder::new()
        .with_crate(&crate_dir)
        .with_config(config)
        .generate()
        .expect("generate candidate C declarations")
        .write_to_file(output);

    let function_output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"))
        .join("rumqttc.generated-functions.h");
    println!("cargo:rerun-if-changed={}", function_output.display());
    let function_config = cbindgen::Config::from_file(crate_dir.join("cbindgen-functions.toml"))
        .expect("valid cbindgen function configuration");
    cbindgen::Builder::new()
        .with_crate(&crate_dir)
        .with_config(function_config)
        .generate()
        .expect("generate candidate C function declarations")
        .write_to_file(function_output);
}
