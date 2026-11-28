//! Build script: embeds the multi-resolution Windows icon (`assets/TxCaster.ico`)
//! and PE version metadata (`TxCaster`) into `txcaster.exe` on Windows builds.

fn main() {
    println!("cargo:rerun-if-changed=assets/TxCaster.ico");
    println!("cargo:rerun-if-changed=Cargo.toml");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    embed_windows_resources();
}

fn embed_windows_resources() {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set"),
    );
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));
    let ico_path = manifest_dir.join("assets").join("TxCaster.ico");
    if !ico_path.is_file() {
        return;
    }

    let ver_str = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "1.0.0".to_string());
    let mut parts = ver_str.split('.').map(|s| s.parse::<u16>().unwrap_or(0));
    let maj = parts.next().unwrap_or(1);
    let min = parts.next().unwrap_or(0);
    let pat = parts.next().unwrap_or(0);

    let ico_escaped = ico_path.to_string_lossy().replace('\\', "\\\\");
    let rc_content = format!(
        r#"1 ICON "{ico_escaped}"

1 VERSIONINFO
FILEVERSION {maj},{min},{pat},0
PRODUCTVERSION {maj},{min},{pat},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x00040004L
FILETYPE 0x00000001L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "Tuxie"
            VALUE "FileDescription", "TxCaster - Native Rust 4K Local Theater Player & DLNA/UPnP Smart TV Caster"
            VALUE "FileVersion", "{ver_str}"
            VALUE "InternalName", "txcaster"
            VALUE "LegalCopyright", "MIT License - Tuxie"
            VALUE "OriginalFilename", "txcaster.exe"
            VALUE "ProductName", "TxCaster"
            VALUE "ProductVersion", "{ver_str}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );

    let rc_path = out_dir.join("txcaster.rc");
    let res_path = out_dir.join("txcaster.res");
    std::fs::write(&rc_path, rc_content).expect("failed to write txcaster.rc");

    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "gnu" {
        let obj_path = out_dir.join("txcaster_res.o");
        if let Ok(status) = Command::new("windres")
            .args([rc_path.to_str().unwrap(), "-O", "coff", "-o", obj_path.to_str().unwrap()])
            .status()
            && status.success()
        {
            println!("cargo:rustc-link-arg-bin=txcaster={}", obj_path.display());
        }
        return;
    }

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=Could not locate Windows SDK rc.exe; skipping Windows icon embedding");
        return;
    };

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .expect("failed to run rc.exe");
    if status.success() {
        println!("cargo:rustc-link-arg-bin=txcaster={}", res_path.display());
    }

    fn find_rc_exe() -> Option<PathBuf> {
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let cand = dir.join("rc.exe");
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        if let Ok(entries) = std::fs::read_dir(kits_bin) {
            let mut versions: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            versions.sort();
            versions.reverse();
            for ver_dir in versions {
                let cand = ver_dir.join("x64").join("rc.exe");
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        None
    }
}
