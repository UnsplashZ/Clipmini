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

fn extract_block<'a>(source: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = source.find(open)?;
    let end = source[start..].find(close)?;
    Some(&source[start..start + end + close.len()])
}

/// windows-reactor-setup writes the WinUI activation manifest as a link input.
/// Add the application settings from app.manifest to that file instead of
/// emitting a second RT_MANIFEST, which the linker rejects as a duplicate.
fn merge_app_manifest() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out_dir = std::env::var_os("OUT_DIR").expect("OUT_DIR must be set on Windows");
    let path = std::path::PathBuf::from(out_dir).join("app.manifest");
    let mut manifest = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "missing windows-reactor-setup manifest at {}: {error}",
            path.display()
        )
    });
    let source = include_str!("app.manifest");
    let mut changed = false;

    let mut missing_settings = String::new();
    for (open, close, marker) in [
        ("<dpiAware ", "</dpiAware>", "<dpiAware "),
        ("<dpiAwareness ", "</dpiAwareness>", "PerMonitorV2"),
        ("<longPathAware ", "</longPathAware>", "<longPathAware"),
        ("<activeCodePage ", "</activeCodePage>", "<activeCodePage"),
    ] {
        if manifest.contains(marker) {
            continue;
        }
        if let Some(snippet) = extract_block(source, open, close) {
            missing_settings.push_str("      ");
            missing_settings.push_str(snippet);
            missing_settings.push('\n');
        }
    }

    let mut extra = String::new();
    if !missing_settings.is_empty() {
        if manifest.contains("</windowsSettings>") {
            manifest = manifest.replacen(
                "</windowsSettings>",
                &format!("{missing_settings}    </windowsSettings>"),
                1,
            );
            changed = true;
        } else if manifest.contains("</application>") {
            manifest = manifest.replacen(
                "</application>",
                &format!(
                    "    <windowsSettings>\n{missing_settings}    </windowsSettings>\n  </application>"
                ),
                1,
            );
            changed = true;
        } else {
            extra.push_str("  <application xmlns=\"urn:schemas-microsoft-com:asm.v3\">\n    <windowsSettings>\n");
            extra.push_str(&missing_settings);
            extra.push_str("    </windowsSettings>\n  </application>\n");
        }
    }

    for (open, close, marker) in [
        ("<trustInfo", "</trustInfo>", "<trustInfo"),
        ("<compatibility", "</compatibility>", "<compatibility"),
    ] {
        if manifest.contains(marker) {
            continue;
        }
        if let Some(block) = extract_block(source, open, close) {
            extra.push_str(block);
            extra.push('\n');
        }
    }
    if !extra.is_empty() {
        assert!(
            manifest.contains("</assembly>"),
            "manifest at {} is missing closing </assembly>",
            path.display()
        );
        manifest = manifest.replacen("</assembly>", &format!("{extra}</assembly>"), 1);
        changed = true;
    }
    if changed {
        std::fs::write(path, manifest).expect("merging app.manifest");
    }
}
