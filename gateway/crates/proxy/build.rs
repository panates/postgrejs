//! On Windows, embeds the version information, the application manifest
//! (gateway/windows/app.manifest) and the icon (gateway/windows/postgrejs-gateway.ico) in
//! postgrejs-gateway.exe. Elsewhere it does nothing.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=../../windows/app.manifest");
    println!("cargo::rerun-if-changed=../../windows/postgrejs-gateway.ico");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        windows::embed("postgrejs-gateway");
    }
}

#[cfg(windows)]
mod windows {
    /// Compiles the resources and links them into the binary `bin` only, not into tests.
    pub fn embed(bin: &str) {
        let mut res = winresource::WindowsResource::new();
        res.set_manifest(include_str!("../../windows/app.manifest"))
            .set_icon(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../windows/postgrejs-gateway.ico"
            ))
            .set("ProductName", "postgrejs")
            .set("FileDescription", env!("CARGO_PKG_DESCRIPTION"))
            .set("CompanyName", "Panates")
            .set("LegalCopyright", "Copyright (c) 2020 Panates. BSD 3-Clause License.");
        if let Err(e) = res.compile_for(bin) {
            panic!("cannot embed the Windows resources in {bin}: {e}");
        }
    }
}
