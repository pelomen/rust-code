#![windows_subsystem = "windows"]

use flate2::read::GzDecoder;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_YESNO,
};

const CREATE_NO_WINDOW: u32 = 0x08000000;

static RUST_CODE_EXE_GZ: &[u8] = include_bytes!("../payload/rust-code.exe.gz");
static WEBVIEW2_DLL_GZ: &[u8] = include_bytes!("../payload/WebView2Loader.dll.gz");

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn msg_box(title: &str, text: &str, flags: u32) -> i32 {
    let t = to_wide(title);
    let b = to_wide(text);
    unsafe { MessageBoxW(std::ptr::null_mut(), b.as_ptr(), t.as_ptr(), flags) }
}

fn install_dir() -> PathBuf {
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    local.join("Programs").join("RustCode")
}

fn desktop_shortcut_path() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Desktop").join("Rust Code.lnk")
}

fn start_menu_shortcut_path() -> PathBuf {
    let appdata = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    appdata
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Rust Code.lnk")
}

fn decompress_to(gz_bytes: &[u8], dest: &Path) -> io::Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension("tmp");
    let mut decoder = GzDecoder::new(gz_bytes);
    let mut out = File::create(&tmp)?;
    io::copy(&mut decoder, &mut out)?;
    out.sync_all()?;
    drop(out);
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn stop_running_rust_code() {
    let _ = Command::new("taskkill.exe")
        .args(["/F", "/IM", "rust-code.exe"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    std::thread::sleep(std::time::Duration::from_millis(250));
}

fn create_shortcut(lnk: &Path, target: &Path, workdir: &Path) {
    if let Some(parent) = lnk.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let ps = format!(
        "$ws = New-Object -ComObject WScript.Shell; $s = $ws.CreateShortcut('{}'); $s.TargetPath = '{}'; $s.WorkingDirectory = '{}'; $s.IconLocation = '{},0'; $s.Description = 'Rust Code'; $s.Save()",
        lnk.to_string_lossy().replace('\'', "''"),
        target.to_string_lossy().replace('\'', "''"),
        workdir.to_string_lossy().replace('\'', "''"),
        target.to_string_lossy().replace('\'', "''"),
    );
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn register_uninstall(dir: &Path, exe: &Path, uninstall_exe: &Path) {
    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\RustCode";
    let entries: &[(&str, &str)] = &[
        ("DisplayName", "Rust Code"),
        ("DisplayVersion", "2.4.5"),
        ("Publisher", "Rust Code"),
        ("InstallLocation", &dir.to_string_lossy()),
        ("DisplayIcon", &exe.to_string_lossy()),
    ];
    for (name, val) in entries {
        let _ = Command::new("reg.exe")
            .args(["add", key, "/v", name, "/t", "REG_SZ", "/d", val, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    let uninst = format!("\"{}\" --uninstall", uninstall_exe.to_string_lossy());
    let _ = Command::new("reg.exe")
        .args(["add", key, "/v", "UninstallString", "/t", "REG_SZ", "/d", &uninst, "/f"])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

fn migrate_opencode_profile() -> (bool, bool) {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let opencode_db = home.join(".local").join("share").join("opencode").join("opencode.db");
    let db_found = opencode_db.exists();

    let appdata = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let opencode_desktop_dir = appdata.join("ai.opencode.desktop");
    let desktop_found = opencode_desktop_dir.exists();

    let rust_code_dir = appdata.join("RustCode");
    let _ = fs::create_dir_all(&rust_code_dir);
    let settings_file = rust_code_dir.join("settings.json");

    if !settings_file.exists() && (db_found || desktop_found) {
        // Pre-populate RustCode settings so onboarding is skipped and existing OpenCode DB is used seamlessly
        let mut bg = "#131010".to_string();
        let old_settings = opencode_desktop_dir.join("opencode.settings");
        if let Ok(mut f) = File::open(&old_settings) {
            let mut text = String::new();
            if f.read_to_string(&mut text).is_ok() {
                if let Some(pos) = text.find("\"backgroundColor\"") {
                    if let Some(q1) = text[pos + 17..].find('"') {
                        let rest = &text[pos + 17 + q1 + 1..];
                        if let Some(q2) = rest.find('"') {
                            let candidate = &rest[..q2];
                            if candidate.starts_with('#') && candidate.len() == 7 {
                                bg = candidate.to_string();
                            }
                        }
                    }
                }
            }
        }
        let json = format!(
            "{{\"background_color\":\"{bg}\",\"zoom_level\":1.0,\"pinch_zoom\":true,\"spellcheck\":true,\"smooth_scrolling\":true,\"keep_service_running\":true,\"first_launch_complete\":true,\"window_width\":1280,\"window_height\":800,\"window_x\":null,\"window_y\":null,\"window_maximized\":false}}"
        );
        let _ = fs::write(&settings_file, json);
    }

    (db_found, desktop_found)
}

fn do_uninstall() {
    stop_running_rust_code();
    let _ = fs::remove_file(desktop_shortcut_path());
    let _ = fs::remove_file(start_menu_shortcut_path());
    let _ = Command::new("reg.exe")
        .args([
            "delete",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\RustCode",
            "/f",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .status();

    let dir = install_dir();
    let _ = fs::remove_file(dir.join("rust-code.exe"));
    let _ = fs::remove_file(dir.join("WebView2Loader.dll"));

    // Schedule self-deletion of uninstall.exe and empty folder after exit
    let ps = format!(
        "Start-Sleep -Seconds 1; Remove-Item -LiteralPath '{}' -Recurse -Force -ErrorAction SilentlyContinue",
        dir.to_string_lossy().replace('\'', "''")
    );
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();

    msg_box(
        "Rust Code",
        "Rust Code удалён. Профиль и база OpenCode (.local\\share\\opencode) сохранены без изменений.",
        MB_OK | MB_ICONINFORMATION,
    );
}

fn main() {
    let silent = std::env::args().any(|a| a == "--silent");
    if std::env::args().any(|a| a == "--uninstall") {
        do_uninstall();
        return;
    }

    stop_running_rust_code();

    let dir = install_dir();
    let exe_path = dir.join("rust-code.exe");
    let dll_path = dir.join("WebView2Loader.dll");
    let uninst_path = dir.join("uninstall.exe");

    if let Err(e) = decompress_to(RUST_CODE_EXE_GZ, &exe_path) {
        msg_box(
            "Rust Code — Ошибка установки",
            &format!("Не удалось распаковать rust-code.exe:\n{e}"),
            MB_OK | MB_ICONERROR,
        );
        return;
    }
    if let Err(e) = decompress_to(WEBVIEW2_DLL_GZ, &dll_path) {
        msg_box(
            "Rust Code — Ошибка установки",
            &format!("Не удалось распаковать WebView2Loader.dll:\n{e}"),
            MB_OK | MB_ICONERROR,
        );
        return;
    }
    if let Ok(self_exe) = std::env::current_exe() {
        let _ = fs::copy(&self_exe, &uninst_path);
    }

    let (db_found, _) = migrate_opencode_profile();
    create_shortcut(&desktop_shortcut_path(), &exe_path, &dir);
    create_shortcut(&start_menu_shortcut_path(), &exe_path, &dir);
    register_uninstall(&dir, &exe_path, &uninst_path);

    let profile_msg = if db_found {
        "Профиль OpenCode (токены OpenAI Codex, модели, проекты и сессии) автоматически подключён."
    } else {
        "Папка установки готова. При первом запуске можно войти в OpenAI Codex или подключить любой API-ключ."
    };

    if !silent {
        let answer = msg_box(
            "Установка Rust Code завершена",
            &format!(
                "Rust Code установлен в:\n{}\n\n{}\n\nЯрлык добавлен на Рабочий стол и в меню Пуск.\nЗапустить Rust Code сейчас?",
                dir.display(),
                profile_msg
            ),
            MB_YESNO | MB_ICONINFORMATION,
        );

        if answer == IDYES {
            let _ = Command::new(&exe_path).current_dir(&dir).spawn();
        }
    }
}
