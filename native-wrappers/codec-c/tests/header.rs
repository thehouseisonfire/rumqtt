use std::{env, fs, path::Path};

#[test]
fn public_header_matches_exports() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = cbindgen::Config::from_file(root.join("cbindgen.toml")).unwrap();
    let bindings = cbindgen::Builder::new()
        .with_config(config)
        .with_crate(root)
        .generate()
        .unwrap();
    let header = root.join("include/mqttbytes.h");
    if env::var_os("MQTTBYTES_UPDATE_HEADER").is_some() {
        bindings.write_to_file(&header);
    }
    let mut generated = Vec::new();
    bindings.write(&mut generated);
    assert_eq!(
        fs::read_to_string(header).unwrap().replace("\r\n", "\n"),
        String::from_utf8(generated).unwrap()
    );
}
