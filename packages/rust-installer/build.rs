use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=../rust-desktop/icons/icon.ico");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let res_obj = out_dir.join("setup_rc.o");

    let windres = std::env::var_os("LOCALAPPDATA")
        .map(|l| PathBuf::from(l).join("winlibs").join("mingw64").join("bin").join("windres.exe"))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("windres.exe"));

    if let Ok(s) = Command::new(&windres)
        .args(["app.rc", "-O", "coff", "-o"])
        .arg(&res_obj)
        .status()
    {
        if s.success() {
            println!("cargo:rustc-link-arg={}", res_obj.display());
        }
    }
}
