//! Build script of `sace-server` (#296): on Windows MSVC targets, embed an application manifest
//! that declares `longPathAware`, so the server and CLI binaries can use paths past the classic
//! 260-char `MAX_PATH` once the machine enables `LongPathsEnabled`. Linux and macOS builds (and
//! other Windows toolchains) are untouched, and no external tool or crate is needed: MSVC
//! `link.exe` (and `lld-link`) embed the manifest themselves.

use std::path::PathBuf;

/// The embedded manifest: long-path awareness, and the `asInvoker` execution level the linker
/// would otherwise add on its own (`/MANIFESTUAC:NO` keeps it from adding a second one).
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings xmlns:ws2="http://schemas.microsoft.com/SMI/2016/WindowsSettings">
      <ws2:longPathAware>true</ws2:longPathAware>
    </windowsSettings>
  </application>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    let target = |key: &str| std::env::var(key).unwrap_or_default();
    if target("CARGO_CFG_TARGET_OS") != "windows" || target("CARGO_CFG_TARGET_ENV") != "msvc" {
        return Ok(());
    }
    let manifest = PathBuf::from(std::env::var("OUT_DIR")?).join("sace-server.manifest");
    std::fs::write(&manifest, MANIFEST)?;
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
        manifest.display()
    );
    println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:NO");
    Ok(())
}
