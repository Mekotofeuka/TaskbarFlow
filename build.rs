fn main() {
    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    assert!(
        std::path::Path::new("assets/icon.ico").exists(),
        "assets/icon.ico is required for embedded tray and window icons"
    );
    assert!(
        std::path::Path::new("assets/app.manifest").exists(),
        "assets/app.manifest is required for DPI awareness and Common Controls v6"
    );
    let mut res = winresource::WindowsResource::new();
    res.set_manifest_file("assets/app.manifest");
    res.set_icon("assets/icon.ico");
    res.set("ProductName", "TaskbarFlow");
    res.set("FileDescription", "TaskbarFlow — Native Windows Taskbar Engine");
    res.set("CompanyName", "Mekotofeuka (Open Source)");
    res.set("OriginalFilename", "TaskbarFlow.exe");
    res.set("InternalName", "TaskbarFlow");
    res.set("LegalCopyright", "MIT License — TaskbarFlow Contributors");
    res.compile().expect("failed to compile Windows icon/manifest resources");
}
