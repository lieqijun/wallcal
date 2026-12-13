//! 开机自启：写 HKCU 的 Run 键，不需要管理员权限。

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "wallcal";

pub fn apply(enabled: bool) -> Result<(), String> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu
        .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
        .or_else(|_| hkcu.create_subkey(RUN_KEY).map(|(k, _)| k))
        .map_err(|e| format!("打不开注册表：{}", e))?;

    if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let cmd = format!("\"{}\"", exe.display());
        key.set_value(VALUE, &cmd).map_err(|e| e.to_string())?;
    } else {
        let _ = key.delete_value(VALUE);
    }
    Ok(())
}

/// 当前是不是已经在自启名单里
pub fn enabled() -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    match hkcu.open_subkey(RUN_KEY) {
        Ok(key) => key.get_value::<String, _>(VALUE).is_ok(),
        Err(_) => false,
    }
}
