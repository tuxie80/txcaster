use crate::i18n::Lang;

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
pub fn register_context_menu(lang: Lang) -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let exe = std::env::current_exe().map_err(|e| format!("Cannot resolve executable path: {e}"))?;
    let exe_str = exe.to_string_lossy();
    let cmd_str = format!("\"{exe_str}\" \"%1\"");

    let label = match lang {
        Lang::En => "Send via TxCaster to TV",
        Lang::Cs => "Poslat přes TxCaster na TV",
        Lang::De => "Mit TxCaster an TV senden",
    };

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(CONTEXT_MENU_REG_PATH)
        .map_err(|e| format!("Registry write error: {e}"))?;
    key.set_value("", &label)
        .map_err(|e| format!("Registry label error: {e}"))?;
    key.set_value("Icon", &format!("\"{exe_str}\",0"))
        .map_err(|e| format!("Registry icon error: {e}"))?;

    let (cmd_key, _) = key
        .create_subkey("command")
        .map_err(|e| format!("Registry command key error: {e}"))?;
    cmd_key
        .set_value("", &cmd_str)
        .map_err(|e| format!("Registry command error: {e}"))?;
    Ok(())
}

#[cfg(not(windows))]
pub fn register_context_menu(_lang: Lang) -> Result<(), String> {
    Err("Windows context menu is only supported on Windows.".to_string())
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
