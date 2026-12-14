//! Embeds a Windows version resource into the executable (MSVC builds).
//!
//! A locally built, unsigned exe that carries no version info at all is exactly the profile
//! Windows Defender's machine-learning heuristic (`Trojan:Win32/Bearfoos.A!ml`) tends to flag. This
//! does not sign the app — only code signing really fixes that — but it gives the file a
//! publisher, product name and version instead of looking like a freshly generated unknown binary.
//!
//! `winresource` fills FILEVERSION / PRODUCTVERSION from `package.version` on its own; the strings
//! set here end up in the file's Properties → Details tab.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");

    // Dev console: a second binary (`src/bin/devconsole.rs`) that fires the demo peeks at the
    // running app, and the handler it talks to (`src/demo.rs`). Both are development-only. When
    // either is missing the app is built without them, so leaving them out of a push removes the
    // whole feature instead of breaking the build or shipping a handler for a tool that is not
    // there.
    println!("cargo:rerun-if-changed=src/bin/devconsole.rs");
    println!("cargo:rerun-if-changed=src/demo.rs");
    println!("cargo:rustc-check-cfg=cfg(devconsole)");
    if std::path::Path::new("src/bin/devconsole.rs").exists() && std::path::Path::new("src/demo.rs").exists() {
        println!("cargo:rustc-cfg=devconsole");
    }

    // Only the Windows toolchains have a resource compiler (rc.exe for MSVC, windres for GNU);
    // elsewhere skip the resource instead of failing a build that has nothing to do with it.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        Ok("msvc") | Ok("gnu") => {}
        _ => return,
    }

    let mut res = winresource::WindowsResource::new();
    res.set("CompanyName", "Sala-Lander")
        .set("ProductName", "Notch Island")
        .set("FileDescription", "Notch Island")
        .set("OriginalFilename", "notch-island.exe")
        .set("InternalName", "notch-island")
        .set("LegalCopyright", "MIT License");

    // Drop a real multi-size .ico at `assets/icon.ico` and it is embedded automatically; without
    // one the exe simply keeps the default icon.
    if std::path::Path::new("assets/icon.ico").exists() {
        res.set_icon("assets/icon.ico");
    }

    if let Err(e) = res.compile() {
        // The resource is nice-to-have metadata, never a reason to break someone's build.
        println!("cargo:warning=Windows version resource not embedded: {e}");
    }
}
