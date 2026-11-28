fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=src/macos/menubar.m");
        println!("cargo:rerun-if-changed=src/macos/applescript.m");
        cc::Build::new()
            .file("src/macos/menubar.m")
            .file("src/macos/applescript.m")
            .flag("-fobjc-arc")
            .flag("-Wall")
            .compile("spotapple_native");

        println!("cargo:rustc-link-lib=framework=Cocoa");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
        println!("cargo:rustc-link-lib=framework=Security");
    }
}
