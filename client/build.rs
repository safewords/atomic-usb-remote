//! On macOS, compiles the Objective-C shim around IOUSBHostControllerInterface (macos/hci.m).

fn main() {
    println!("cargo:rerun-if-changed=macos/hci.m");
    println!("cargo:rerun-if-changed=macos/hci.h");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    cc::Build::new()
        .file("macos/hci.m")
        .flag("-fobjc-arc")
        .flag("-Wall")
        .flag("-Wextra")
        .flag("-Werror")
        .flag("-mmacosx-version-min=12.0")
        .compile("aurhci");
    for framework in ["IOUSBHost", "IOKit", "Foundation"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
