fn main() {
    slint_build::compile("ui/app.slint").expect("failed to compile Slint UI");

    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=ui/mark.ico");
        winresource::WindowsResource::new()
            .set_icon("ui/mark.ico")
            .set("FileDescription", "DiskFold")
            .set("ProductName", "DiskFold")
            .set("LegalCopyright", "Copyright (C) 2026 DiskFold contributors")
            .compile()
            .expect("failed to embed Windows application icon");
    }
}
