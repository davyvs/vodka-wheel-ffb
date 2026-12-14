// SPDX-License-Identifier: GPL-3.0-or-later
//! Adds the version information (version.rc) to the plugin, when the Windows SDK's rc.exe is there.
//! Without it the plugin builds the same, only without the Details tab.
use std::path::PathBuf;
use std::process::Command;

fn find_rc() -> Option<PathBuf> {
    if let Some(rc) = std::env::var_os("RC") {
        return Some(PathBuf::from(rc));
    }
    let bin = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(&bin).ok()?.filter_map(|e| e.ok().map(|e| e.path())).collect();
    versions.sort();
    versions.into_iter().rev().map(|v| v.join(r"x64\rc.exe")).find(|rc| rc.exists())
}

fn main() {
    println!("cargo:rerun-if-changed=version.rc");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("version.res");
    match find_rc() {
        Some(rc) => {
            let ok = Command::new(&rc)
                .args(["/nologo", "/fo"])
                .arg(&out)
                .arg("version.rc")
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                println!("cargo:rustc-link-arg-cdylib={}", out.display());
            } else {
                println!("cargo:warning=rc.exe failed; building without version information");
            }
        }
        None => println!("cargo:warning=rc.exe not found; building without version information"),
    }
}
