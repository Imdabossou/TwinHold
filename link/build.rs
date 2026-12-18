//! Gives the Windows programs their icon.

fn main() {
    println!("cargo::rerun-if-changed=assets/twinhold-link.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows") {
        let mut r = winresource::WindowsResource::new();
        r.set_icon("assets/twinhold-link.ico").set("ProductName", "TwinHold Link").set("FileDescription", "TwinHold Link");
        if let Err(e) = r.compile() {
            println!("cargo::warning=The programs have no icon: {e}");
        }
    }
}
