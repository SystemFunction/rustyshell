//! Loads the bigger system libraries on first use. Most commands need none
//! of them, and they take most of the start-up time.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    println!("cargo:rustc-link-arg-bins=delayimp.lib");
    // Libraries that no part of the program uses are skipped by the linker.
    println!("cargo:rustc-link-arg-bins=/IGNORE:4199");
    for l in [
        "advapi32", "bcrypt", "combase", "crypt32", "cryptui", "dnsapi", "fwpuclnt", "gdi32", "iphlpapi", "ncrypt", "netapi32", "normaliz", "ole32", "oleaut32", "pdh", "powrprof", "propsys", "psapi", "secur32", "setupapi", "shell32", "shlwapi", "slc", "user32",
        "userenv", "version", "wevtapi", "winhttp", "winmm", "winspool.drv", "wintrust", "ws2_32", "wtsapi32",
    ] {
        let dll = if l.contains('.') { l.to_string() } else { format!("{l}.dll") };
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
    }
}
