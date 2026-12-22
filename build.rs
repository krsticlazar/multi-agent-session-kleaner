// Embed assets/icon.ico into the Windows exe so Explorer and the taskbar show it.
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .set("ProductName", "MASKL")
            .set("FileDescription", "MASKL")
            .compile()
            .expect("embed Windows icon resource");
    }
}
