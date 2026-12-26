//! Embeds the icon in kvm.exe.
fn main() {
    println!("cargo:rerun-if-changed=assets/kvm.ico");
    println!("cargo:rerun-if-changed=assets/kvm.rc");
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap() == "windows" {
        let out = format!("{}/icon.o", std::env::var("OUT_DIR").unwrap());
        let r = std::process::Command::new("x86_64-w64-mingw32-windres").args(["assets/kvm.rc", "-O", "coff", "-o", &out]).status();
        assert!(r.expect("windres, part of mingw-w64, is required").success());
        println!("cargo:rustc-link-arg-bins={out}");
    }
}
