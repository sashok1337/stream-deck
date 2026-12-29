fn main() {
    println!("cargo:rerun-if-changed=macos/Info.plist");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        // Keep Calendar purpose strings available to the unbundled Cargo
        // executable too. The .app uses this same file as Contents/Info.plist.
        let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        println!(
            "cargo:rustc-link-arg-bin=neo=-Wl,-sectcreate,__TEXT,__info_plist,{root}/macos/Info.plist"
        );
    }
}
