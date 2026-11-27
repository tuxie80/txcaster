#[cfg(windows)]
const CONTEXT_MENU_REG_PATH: &str = r"Software\Classes\SystemFileAssociations\video\shell\TxCaster";

#[cfg(windows)]
pub fn is_context_menu_supported() -> bool {
    true
}

#[cfg(not(windows))]
pub fn is_context_menu_supported() -> bool {
    false
}

#[cfg(windows)]
pub fn is_context_menu_registered() -> bool {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    hkcu.open_subkey(CONTEXT_MENU_REG_PATH).is_ok()
}

#[cfg(not(windows))]
pub fn is_context_menu_registered() -> bool {
    false
}

#[cfg(windows)]
pub fn register_context_menu() -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let exe = std::env::current_exe().map_err(|e| format!("Nelze zjistit cestu k aplikaci: {e}"))?;
    let exe_str = exe.to_string_lossy();
    let cmd_str = format!("\"{exe_str}\" \"%1\"");

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(CONTEXT_MENU_REG_PATH)
        .map_err(|e| format!("Chyba zápisu do registru: {e}"))?;
    key.set_value("", &"Poslat přes TxCaster na TV")
        .map_err(|e| format!("Chyba zápisu názvu: {e}"))?;
    key.set_value("Icon", &"imageres.dll,-5304")
        .map_err(|e| format!("Chyba zápisu ikony: {e}"))?;

    let (cmd_key, _) = key
        .create_subkey("command")
        .map_err(|e| format!("Chyba zápisu command klíče: {e}"))?;
    cmd_key
        .set_value("", &cmd_str)
        .map_err(|e| format!("Chyba zápisu příkazu: {e}"))?;
    Ok(())
}

#[cfg(not(windows))]
pub fn register_context_menu() -> Result<(), String> {
    Err("Kontextové menu Windows je dostupné pouze na Windows.".to_string())
}

#[cfg(windows)]
pub fn unregister_context_menu() -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let _ = hkcu.delete_subkey_all(CONTEXT_MENU_REG_PATH);
    Ok(())
}

#[cfg(not(windows))]
pub fn unregister_context_menu() -> Result<(), String> {
    Ok(())
}
