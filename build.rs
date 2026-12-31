fn main() {
    println!("cargo:rerun-if-changed=assets/gap-harness.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            // The portable CRT libraries may ship without their matching PDBs.
            println!("cargo:rustc-link-arg-bin=gap-harness=/ignore:4099");
        }
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/gap-harness.ico");
        if let Err(err) = res.compile() {
            panic!("failed to compile Windows icon resource: {err}");
        }
    }
}
