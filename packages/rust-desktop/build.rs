use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=icons/app.rc");
    println!("cargo:rerun-if-changed=icons/icon.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let res_obj = out_dir.join("app_rc.o");

    let windres = std::env::var_os("LOCALAPPDATA")
        .map(|l| PathBuf::from(l).join("winlibs").join("mingw64").join("bin").join("windres.exe"))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("windres.exe"));

    let status = Command::new(&windres)
        .args(["icons/app.rc", "-O", "coff", "-o"])
        .arg(&res_obj)
        .status();

    if let Ok(s) = status {
        if s.success() {
            println!("cargo:rustc-link-arg={}", res_obj.display());
        }
    }
}
