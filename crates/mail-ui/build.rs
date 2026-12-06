fn main() {
    println!("cargo:rerun-if-changed=assets/m41l.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/m41l.ico");
        res.set("ProductName", "M41L");
        res.set("FileDescription", "M41L");
        res.set("InternalName", "m41-mail.exe");
        res.set("OriginalFilename", "m41-mail.exe");
        res.set("LegalCopyright", "GPL-3.0-only");
        res.set("FileVersion", env!("CARGO_PKG_VERSION"));
        res.set("ProductVersion", env!("CARGO_PKG_VERSION"));
        res.compile()
            .expect("failed to compile Windows icon and version resources");
    }
}
