fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=assets/Clipmini.ico");
    windows_reactor_setup::as_self_contained();
    merge_app_manifest();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winres::WindowsResource::new();
        resource.set_icon("assets/Clipmini.ico");
        resource
            .compile()
            .expect("embedding the Clipmini icon resource");
    }
}

/// windows-reactor-setup writes the WinUI activation manifest as a link input.
/// Add the application settings from app.manifest to that file instead of
/// emitting a second RT_MANIFEST, which the linker rejects as a duplicate.
fn merge_app_manifest() {
    let Some(out_dir) = std::env::var_os("OUT_DIR") else {
        return;
    };
    let path = std::path::PathBuf::from(out_dir).join("app.manifest");
    let Ok(manifest) = std::fs::read_to_string(&path) else {
        return;
    };
    let source = include_str!("app.manifest");
    let mut extra = String::new();
    for (open, close, marker) in [
        ("<application", "</application>", "PerMonitorV2"),
        ("<trustInfo", "</trustInfo>", "<trustInfo"),
        ("<compatibility", "</compatibility>", "<compatibility"),
    ] {
        if manifest.contains(marker) {
            continue;
        }
        let Some(start) = source.find(open) else {
            continue;
        };
        let Some(end) = source[start..].find(close) else {
            continue;
        };
        extra.push_str(&source[start..start + end + close.len()]);
        extra.push('\n');
    }
    if extra.is_empty() {
        return;
    }
    let merged = manifest.replacen("</assembly>", &format!("{extra}</assembly>"), 1);
    std::fs::write(path, merged).expect("merging app.manifest");
}
