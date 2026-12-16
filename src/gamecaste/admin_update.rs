use hbb_common::{anyhow::anyhow, bail, log, ResultType};
use serde_json::Value;
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::Duration,
};

// The GameCaste backend; the second name is the same server, for when the first
// cannot be reached.
const BUILD_URLS: [&str; 2] = [
    "https://api.gcast.ru/shell/auth/remoteAdminBuild",
    "https://api.gamecaste.net/shell/auth/remoteAdminBuild",
];
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(30);
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(30 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_BUILD_INFO: u64 = 64 * 1024;
const MAX_MSI_SIZE: u64 = 512 * 1024 * 1024;
// As res/msi/gamecaste-sign.ps1 signs it.
#[cfg(windows)]
const SIGNER_CN: &str = "CN=Gamecast LLC";
const CLOSE_SESSIONS: &str = "Сначала закройте все подключения";
const NOTHING_TO_INSTALL: &str = "Обновление ещё не скачано";

struct Build {
    version: String,
    url: String,
    sha256: String,
    size: u64,
}

struct Ready {
    version: String,
    path: PathBuf,
    sha256: String,
}

static READY: Mutex<Option<Ready>> = Mutex::new(None);

/// Admin edition installed by its MSI: asks the backend for a newer build at start
/// and then daily, and downloads and verifies it before the admin is offered it.
/// The club host never updates itself: the shell's installer carries it.
pub fn start() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if !cfg!(windows)
        || !crate::common::gamecaste_is_admin_edition()
        || STARTED.swap(true, Ordering::SeqCst)
    {
        return;
    }
    std::thread::spawn(|| {
        std::thread::sleep(FIRST_CHECK_DELAY);
        loop {
            let wait = match check() {
                Ok(()) => CHECK_INTERVAL,
                Err(err) => {
                    log::warn!("Update check failed: {}", err);
                    RETRY_INTERVAL
                }
            };
            std::thread::sleep(wait);
        }
    });
}

/// The version a verified update is ready for, or empty.
pub fn ready_version() -> String {
    READY
        .lock()
        .unwrap()
        .as_ref()
        .map(|ready| ready.version.clone())
        .unwrap_or_default()
}

/// The admin pressed Update: the MSI installer asks for UAC and replaces the
/// program. Returns what to tell the admin when it cannot start, else empty.
pub fn install() -> String {
    let Some((path, sha256)) = READY
        .lock()
        .unwrap()
        .as_ref()
        .map(|ready| (ready.path.clone(), ready.sha256.clone()))
    else {
        return NOTHING_TO_INSTALL.to_owned();
    };
    if has_sessions() {
        return CLOSE_SESSIONS.to_owned();
    }
    std::thread::spawn(move || {
        if let Err(err) = install_msi(&path, &sha256) {
            log::error!("Update failed: {}", err);
        }
    });
    String::new()
}

fn check() -> ResultType<()> {
    let Some(installed) = installed_version()? else {
        // Running without being installed: nothing to upgrade.
        return Ok(());
    };
    let Some(build) = fetch_build()? else {
        return Ok(());
    };
    if version_number(&build.version)? <= version_number(&installed)? {
        return Ok(());
    }
    if ready_version() == build.version {
        return Ok(());
    }
    let path = download(&build)?;
    if let Err(err) = verify_signature(&path) {
        std::fs::remove_file(&path).ok();
        return Err(err);
    }
    log::info!("Update {} is downloaded and verified", build.version);
    *READY.lock().unwrap() = Some(Ready {
        version: build.version.clone(),
        path,
        sha256: build.sha256,
    });
    notify_ui(&build.version);
    Ok(())
}

fn fetch_build() -> ResultType<Option<Build>> {
    let mut last_err = anyhow!("No backend address");
    for url in BUILD_URLS {
        match fetch_json(url) {
            Ok(response) => return parse_build(&response),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

fn fetch_json(url: &str) -> ResultType<Value> {
    let client = crate::hbbs_http::create_http_client_with_url_strict(url)?;
    let response = client.get(url).timeout(HTTP_TIMEOUT).send()?;
    if !response.status().is_success() {
        bail!("{} answered {}", url, response.status());
    }
    let mut body = Vec::new();
    response.take(MAX_BUILD_INFO).read_to_end(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

fn parse_build(response: &Value) -> ResultType<Option<Build>> {
    if response["status"].as_bool() != Some(true) {
        bail!("The backend refused: {}", response["error"]);
    }
    let data = &response["data"];
    if data.is_null() {
        return Ok(None);
    }
    let text = |key: &str| {
        data[key]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("The build has no {}", key))
    };
    let build = Build {
        version: text("version")?,
        url: text("url")?,
        sha256: text("sha256")?.to_ascii_lowercase(),
        size: data["size"]
            .as_u64()
            .ok_or_else(|| anyhow!("The build has no size"))?,
    };
    version_number(&build.version)?;
    if !build.url.starts_with("https://") {
        bail!("The build is not served over HTTPS: {}", build.url);
    }
    if build.sha256.len() != 64 || !build.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("The build has a malformed SHA-256: {}", build.sha256);
    }
    if build.size == 0 || build.size > MAX_MSI_SIZE {
        bail!("The build has an unlikely size: {}", build.size);
    }
    Ok(Some(build))
}

// An MSI product version: up to four numbers. Windows Installer ignores the
// fourth, the build number, so the order of builds is checked here.
fn version_number(version: &str) -> ResultType<[u32; 4]> {
    let fields = version.split('.').collect::<Vec<_>>();
    if fields.len() > 4 {
        bail!("Malformed version: {}", version);
    }
    let mut number = [0u32; 4];
    for (part, field) in number.iter_mut().zip(fields) {
        *part = field
            .parse()
            .map_err(|_| anyhow!("Malformed version: {}", version))?;
    }
    Ok(number)
}

fn download(build: &Build) -> ResultType<PathBuf> {
    // The version holds only digits and dots, see version_number.
    let path = std::env::temp_dir().join(format!(
        "{}-{}.msi",
        crate::get_app_name(),
        build.version
    ));
    let result = download_to(build, &path);
    if result.is_err() {
        std::fs::remove_file(&path).ok();
    }
    result.map(|()| path)
}

fn download_to(build: &Build, path: &Path) -> ResultType<()> {
    let client = crate::hbbs_http::create_http_client_with_url_strict(&build.url)?;
    let response = client.get(&build.url).timeout(DOWNLOAD_TIMEOUT).send()?;
    if !response.status().is_success() {
        bail!("{} answered {}", build.url, response.status());
    }
    let mut file = File::create(path)?;
    // One byte over the expected size is enough to tell it is wrong.
    let copied = std::io::copy(&mut response.take(build.size + 1), &mut file)?;
    file.flush()?;
    drop(file);
    if copied != build.size {
        bail!("Downloaded {} bytes instead of {}", copied, build.size);
    }
    let sha256 = crate::update_hash::sha256_reader_hex(&mut File::open(path)?)?;
    if sha256 != build.sha256 {
        bail!("SHA-256 {} instead of {}", sha256, build.sha256);
    }
    Ok(())
}

// Windows checks the chain and the timestamp; the subject must name our
// certificate exactly, not merely contain the name.
#[cfg(windows)]
fn verify_signature(path: &Path) -> ResultType<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let powershell =
        Path::new(&system_root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let script = format!(
        "$s = Get-AuthenticodeSignature -LiteralPath '{}'; '{{0}}|{{1}}' -f $s.Status, $s.SignerCertificate.Subject",
        path.display().to_string().replace('\'', "''")
    );
    let output = std::process::Command::new(powershell)
        .args(["-NoProfile", "-NonInteractive", "-Command", script.as_str()])
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (status, subject) = text.trim().split_once('|').unwrap_or((text.trim(), ""));
    if status != "Valid" || !subject.split(", ").any(|part| part == SIGNER_CN) {
        bail!("The update is not signed by {}: {} {}", SIGNER_CN, status, subject);
    }
    Ok(())
}

#[cfg(not(windows))]
fn verify_signature(_path: &Path) -> ResultType<()> {
    bail!("Signatures are checked on Windows only")
}

#[cfg(windows)]
fn installed_version() -> ResultType<Option<String>> {
    use winreg::{enums::*, RegKey};
    let flags = KEY_READ | KEY_WOW64_64KEY;
    let uninstall = match RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
        flags,
    ) {
        Ok(key) => key,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let app_name = crate::get_app_name();
    // The MSI's product name is the app name; msi_registry finds it the same way.
    for name in uninstall.enum_keys().flatten() {
        let Ok(entry) = uninstall.open_subkey_with_flags(&name, flags) else {
            continue;
        };
        let display_name: String = entry.get_value("DisplayName").unwrap_or_default();
        let windows_installer: u32 = entry.get_value("WindowsInstaller").unwrap_or_default();
        if display_name == app_name && windows_installer == 1 {
            return Ok(entry.get_value::<String, _>("DisplayVersion").ok());
        }
    }
    Ok(None)
}

#[cfg(not(windows))]
fn installed_version() -> ResultType<Option<String>> {
    Ok(None)
}

#[cfg(windows)]
fn install_msi(path: &Path, sha256: &str) -> ResultType<()> {
    let Some(path) = path.to_str() else {
        bail!("Not a UTF-8 path: {}", path.display());
    };
    // With the installer's own window: it closes this program and starts the new one.
    crate::platform::update_me_msi(path, sha256, false)
}

#[cfg(not(windows))]
fn install_msi(_path: &Path, _sha256: &str) -> ResultType<()> {
    bail!("Updates are installed on Windows only")
}

#[cfg(feature = "flutter")]
fn has_sessions() -> bool {
    !crate::flutter::sessions::get_sessions().is_empty()
}

#[cfg(not(feature = "flutter"))]
fn has_sessions() -> bool {
    false
}

#[cfg(feature = "flutter")]
fn notify_ui(version: &str) {
    let event = serde_json::json!({"name": "gamecaste_update_ready", "version": version});
    crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, event.to_string());
}

#[cfg(not(feature = "flutter"))]
fn notify_ui(_version: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_builds_by_all_four_numbers() {
        assert!(version_number("1.5.1.26").unwrap() > version_number("1.5.1.25").unwrap());
        assert!(version_number("1.5.2").unwrap() > version_number("1.5.1.99").unwrap());
        assert!(version_number("1.5.1.x").is_err());
        assert!(version_number("1.5.1.2.3").is_err());
    }
}
