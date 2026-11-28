use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=src/macos/menubar.m");
        println!("cargo:rerun-if-changed=src/macos/applescript.m");
        println!("cargo:rerun-if-changed=src/macos/musickit_bridge.swift");

        cc::Build::new()
            .file("src/macos/menubar.m")
            .file("src/macos/applescript.m")
            .flag("-fobjc-arc")
            .flag("-Wall")
            .compile("spotapple_native");

        compile_swift_bridge();

        println!("cargo:rustc-link-lib=framework=Cocoa");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
        println!("cargo:rustc-link-lib=framework=Security");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=MusicKit");
    }
}

#[cfg(target_os = "macos")]
fn compile_swift_bridge() {
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR missing"));
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "aarch64".to_string());
    let swift_arch = match target_arch.as_str() {
        "aarch64" => "arm64",
        other => other,
    };
    let swift_target = format!("{swift_arch}-apple-macosx13.0");

    let swiftc_path = Command::new("xcrun")
        .args(["--find", "swiftc"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "swiftc".to_string());

    let sdk_path = env::var("SDKROOT").ok().filter(|s| !s.is_empty()).or_else(|| {
        Command::new("xcrun")
            .args(["--show-sdk-path"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    });

    let obj_path = out_dir.join("musickit_bridge.o");
    let lib_path = out_dir.join("libspotapple_swift.a");

    let mut swift_cmd = Command::new(&swiftc_path);
    swift_cmd.args([
        "-c",
        "-parse-as-library",
        "-O",
        "-target",
        &swift_target,
    ]);
    if let Some(ref sdk) = sdk_path {
        swift_cmd.args(["-sdk", sdk]);
    }
    let status = swift_cmd
        .arg("src/macos/musickit_bridge.swift")
        .arg("-o")
        .arg(&obj_path)
        .status()
        .expect("Failed to invoke swiftc");
    assert!(status.success(), "swiftc compilation of musickit_bridge.swift failed");

    let ar_status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("Failed to invoke ar");
    assert!(ar_status.success(), "ar failed archiving libspotapple_swift.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=spotapple_swift");

    if let Some(swift_bin_dir) = Path::new(&swiftc_path).parent() {
        let toolchain_swift_lib = swift_bin_dir.join("../lib/swift/macosx");
        if toolchain_swift_lib.is_dir() {
            println!("cargo:rustc-link-search=native={}", toolchain_swift_lib.display());
        }
    }
    println!("cargo:rustc-link-search=native=/usr/lib/swift");
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
}
