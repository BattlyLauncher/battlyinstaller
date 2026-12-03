use std::{
    fs::OpenOptions,
    io::{self, Read, Write},
    mem::{size_of, zeroed},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, process::CommandExt},
    path::Path,
    process::Command,
    ptr::{null, null_mut},
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Security::{
        Cryptography::{CertGetNameStringW, CERT_NAME_SIMPLE_DISPLAY_TYPE},
        WinTrust::*,
    },
    System::Threading::CREATE_NO_WINDOW,
    UI::WindowsAndMessaging::{MessageBoxW, IDOK, MB_ICONERROR, MB_ICONINFORMATION, MB_OKCANCEL},
};
use winreg::{
    enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY},
    RegKey,
};

const BOOTSTRAPPER: &str = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";
const WEBVIEW_KEY: &str =
    r"Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
const MAX_BOOTSTRAPPER_BYTES: u64 = 8 * 1024 * 1024;

fn valid_version(value: &str) -> bool {
    let parts: Vec<_> = value.split('.').map(str::parse::<u32>).collect();
    parts.len() == 4
        && parts.iter().all(Result::is_ok)
        && parts
            .iter()
            .any(|part| matches!(part, Ok(number) if *number != 0))
}

fn installed() -> bool {
    [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE].iter().any(|&hive| {
        [KEY_READ | KEY_WOW64_32KEY, KEY_READ].iter().any(|&view| {
            RegKey::predef(hive)
                .open_subkey_with_flags(WEBVIEW_KEY, view)
                .and_then(|key| key.get_value::<String, _>("pv"))
                .is_ok_and(|value| valid_version(&value))
        })
    })
}

fn permitted_origin(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
        && url.host_str().is_some_and(|host| {
            matches!(host, "go.microsoft.com" | "download.microsoft.com")
                || host.ends_with(".dl.delivery.mp.microsoft.com")
        })
}

fn microsoft_signature(file: &Path) -> bool {
    let name: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        // Keep the provider state open while reading the verified leaf signer.
        let mut file_info: WINTRUST_FILE_INFO = zeroed();
        file_info.cbStruct = size_of::<WINTRUST_FILE_INFO>() as u32;
        file_info.pcwszFilePath = name.as_ptr();
        let mut trust: WINTRUST_DATA = zeroed();
        trust.cbStruct = size_of::<WINTRUST_DATA>() as u32;
        trust.dwUIChoice = WTD_UI_NONE;
        trust.dwUnionChoice = WTD_CHOICE_FILE;
        trust.Anonymous.pFile = &mut file_info;
        trust.dwStateAction = WTD_STATEACTION_VERIFY;
        trust.dwProvFlags = WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT;
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let status = WinVerifyTrust(-1, &mut action, (&mut trust as *mut WINTRUST_DATA).cast());
        let signed_by_microsoft = status == 0 && {
            let provider = WTHelperProvDataFromStateData(trust.hWVTStateData);
            let signer = if provider.is_null() {
                null_mut()
            } else {
                WTHelperGetProvSignerFromChain(provider, 0, 0, 0)
            };
            let leaf = if signer.is_null() {
                null_mut()
            } else {
                WTHelperGetProvCertFromChain(signer, 0)
            };
            !leaf.is_null() && {
                let mut subject = [0u16; 128];
                let length = CertGetNameStringW(
                    (*leaf).pCert,
                    CERT_NAME_SIMPLE_DISPLAY_TYPE,
                    0,
                    null(),
                    subject.as_mut_ptr(),
                    subject.len() as u32,
                ) as usize;
                length > 1
                    && length <= subject.len()
                    && subject[..length - 1]
                        .iter()
                        .copied()
                        .eq("Microsoft Corporation".encode_utf16())
            }
        };
        trust.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(-1, &mut action, (&mut trust as *mut WINTRUST_DATA).cast());
        signed_by_microsoft
    }
}

fn install() -> Result<(), Box<dyn std::error::Error>> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(45))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 5 && permitted_origin(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("WebView2 download redirected outside Microsoft's download service")
            }
        }))
        .build()?;
    let response = client.get(BOOTSTRAPPER).send()?.error_for_status()?;
    let temporary = tempfile::Builder::new()
        .prefix("battly-webview2-")
        .tempdir()?;
    let setup = temporary.path().join("MicrosoftEdgeWebview2Setup.exe");
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&setup)?;
    let bytes = io::copy(&mut response.take(MAX_BOOTSTRAPPER_BYTES + 1), &mut output)?;
    if bytes == 0 || bytes > MAX_BOOTSTRAPPER_BYTES {
        return Err("Unexpected WebView2 bootstrapper size".into());
    }
    output.flush()?;
    drop(output);
    // Deny writes and replacement between signature verification and execution.
    let verified_file = OpenOptions::new().read(true).share_mode(1).open(&setup)?;
    if !microsoft_signature(&setup) {
        return Err("WebView2 bootstrapper does not have a valid Microsoft signature".into());
    }
    let status = Command::new(&setup)
        .args(["/silent", "/install"])
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;
    drop(verified_file);
    for _ in 0..10 {
        if installed() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(300));
    }
    Err(format!("WebView2 installation returned {status}").into())
}

fn dialog(message: &str, flags: u32) -> i32 {
    let body: Vec<u16> = message.encode_utf16().chain([0]).collect();
    let title: Vec<u16> = "Instalador de Battly".encode_utf16().chain([0]).collect();
    unsafe { MessageBoxW(0, body.as_ptr(), title.as_ptr(), flags) }
}

pub fn ensure_webview2() -> bool {
    if installed() {
        return true;
    }
    if dialog("Battly necesita Microsoft Edge WebView2 para mostrar el instalador. Pulsa Aceptar para descargarlo e instalarlo desde Microsoft.", MB_OKCANCEL | MB_ICONINFORMATION) != IDOK {
        return false;
    }
    match install() {
        Ok(()) => true,
        Err(error) => {
            dialog(&format!("No se pudo instalar Microsoft Edge WebView2. Comprueba tu conexión e inténtalo de nuevo.\n\n{error}"), MB_ICONERROR);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_requires_an_actual_runtime_version() {
        assert!(valid_version("145.0.3800.1"));
        for value in ["", "0.0.0.0", "latest", "1.2", "1.x.0.0"] {
            assert!(!valid_version(value), "{value}");
        }
    }

    #[test]
    fn bootstrapper_redirects_are_https_and_microsoft_only() {
        for value in [
            BOOTSTRAPPER,
            "https://msedge.sf.dl.delivery.mp.microsoft.com/setup.exe",
        ] {
            assert!(permitted_origin(&value.parse().unwrap()));
        }
        for value in [
            "http://go.microsoft.com/setup.exe",
            "https://evil.example/?go.microsoft.com",
            "https://msedge.dl.delivery.mp.microsoft.com.example.com/setup.exe",
            "https://download.microsoft.com:8443/setup.exe",
        ] {
            assert!(!permitted_origin(&value.parse().unwrap()));
        }
    }

    #[test]
    fn authenticode_rejects_unsigned_input() {
        let file = tempfile::NamedTempFile::new().unwrap();
        assert!(!microsoft_signature(file.path()));
    }

    #[test]
    #[ignore = "requires a locally downloaded copy of the Microsoft WebView2 bootstrapper"]
    fn authentic_microsoft_bootstrapper() {
        let file = std::env::var_os("BATTLY_WEBVIEW2_TEST_FILE").unwrap();
        assert!(microsoft_signature(Path::new(&file)));
    }
}
