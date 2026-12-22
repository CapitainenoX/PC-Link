fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/pclink.ico");
        let mut r = winresource::WindowsResource::new();
        r.set_icon("assets/pclink.ico").set("ProductName", "PC-Link").set("FileDescription", "PC-Link").set("CompanyName", "CoreLabs");
        if let Err(e) = r.compile() {
            println!("cargo:warning=icon not embedded: {e}");
        }
    }
}
