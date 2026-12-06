//! WinRT toast adapter, AUMID/Start Menu registration, and text sanitization.
//!
//! All WinRT calls run on one dedicated notifier thread; message content is only ever placed
//! into the toast DOM via `CreateTextNode`, never interpolated into XML strings or logs.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;

use windows::Data::Xml::Dom::{IXmlNode, XmlDocument};
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::Foundation::{ERROR_SUCCESS, PROPERTYKEY};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemAlloc, CoTaskMemFree, IPersistFile,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_CREATE_KEY_DISPOSITION, REG_OPTION_NON_VOLATILE,
    REG_SZ, RegCloseKey, RegCreateKeyExW, RegSetValueExW,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{
    FOLDERID_Programs, IShellLinkW, KF_FLAG_CREATE, SHGetKnownFolderPath,
    SetCurrentProcessExplicitAppUserModelID, ShellLink,
};
use windows::core::{HSTRING, Interface, PCWSTR, PWSTR};

use mail_core::domain::ThreadId;
use mail_core::ports::{NewMailToast, Notifier};

/// Stable Windows AppUserModelID for M41L.
pub const AUMID: &str = "dev.m41.mail";
const SHORTCUT_FILE_NAME: &str = "M41L.lnk";
const MAX_TOAST_TEXT_CHARS: usize = 120;

/// Sanitizes sender/subject text: whitespace collapses to single spaces, XML-invalid control
/// characters and zero-width/BiDi formatting are removed, and the result is capped at 120
/// characters.
pub fn sanitize_toast_text(input: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in input.chars() {
        if is_bidi_or_format(ch) {
            continue;
        }
        if ch.is_control() {
            if matches!(ch, '\t' | '\n' | '\r') {
                pending_space = !out.is_empty();
            }
            continue;
        }
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if !is_xml_1_0_char(ch) {
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out.chars()
        .take(MAX_TOAST_TEXT_CHARS)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn is_xml_1_0_char(ch: char) -> bool {
    matches!(ch,
        '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}')
}

/// Zero-width and BiDi override characters that could reorder or spoof toast text.
fn is_bidi_or_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
    )
}

/// Toast activation argument: exactly `thread_id=<uuid>`.
pub fn launch_argument(thread_id: &ThreadId) -> String {
    format!("thread_id={}", thread_id.as_str())
}

/// Best-effort AUMID registration: Start Menu shortcut, registry key, and process AUMID.
pub fn register_aumid() {
    let joined = std::thread::Builder::new()
        .name(String::from("m41l-aumid"))
        .spawn(|| {
            // SAFETY: Dedicated thread; STA is required by the shell-link property store.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let aumid = HSTRING::from(AUMID);
            // SAFETY: Null-terminated HSTRING; failure is logged as a typed HRESULT.
            if let Err(err) = unsafe { SetCurrentProcessExplicitAppUserModelID(&aumid) } {
                tracing::warn!(
                    target: "mail_ui::notifications",
                    hresult = err.code().0 as u32,
                    "aumid_process_failed"
                );
            }
            write_registry_aumid();
            write_start_menu_shortcut();
        });
    match joined {
        Ok(handle) => {
            let _ = handle.join();
        }
        Err(_) => tracing::warn!(
            target: "mail_ui::notifications",
            "aumid_thread_spawn_failed"
        ),
    }
}

fn write_registry_aumid() {
    let subkey = wide_null(&format!(r"Software\Classes\AppUserModelId\{AUMID}"));
    let value_name = wide_null("DisplayName");
    let display_name = wide_null("M41L");
    let mut key = HKEY::default();
    let mut disposition = REG_CREATE_KEY_DISPOSITION::default();
    // SAFETY: Wide strings are null-terminated and live through the calls; `key` is an out handle.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            Some(&mut disposition),
        )
    };
    if status != ERROR_SUCCESS {
        tracing::warn!(
            target: "mail_ui::notifications",
            win32_code = status.0,
            "aumid_registry_create_failed"
        );
        return;
    }
    // SAFETY: `display_name` is a null-terminated UTF-16 string used only as a byte slice.
    let status = unsafe {
        RegSetValueExW(
            key,
            PCWSTR(value_name.as_ptr()),
            None,
            REG_SZ,
            Some(std::slice::from_raw_parts(
                display_name.as_ptr().cast::<u8>(),
                display_name.len() * std::mem::size_of::<u16>(),
            )),
        )
    };
    if status != ERROR_SUCCESS {
        tracing::warn!(
            target: "mail_ui::notifications",
            win32_code = status.0,
            "aumid_registry_value_failed"
        );
    }
    // SAFETY: `key` was opened by `RegCreateKeyExW`.
    let _ = unsafe { RegCloseKey(key) };
}

fn write_start_menu_shortcut() {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(_) => {
            tracing::warn!(
                target: "mail_ui::notifications",
                "aumid_exe_path_unavailable"
            );
            return;
        }
    };
    let programs = match start_menu_programs() {
        Ok(programs) => programs,
        Err(code) => {
            tracing::warn!(
                target: "mail_ui::notifications",
                hresult = code,
                "aumid_start_menu_unavailable"
            );
            return;
        }
    };
    if let Err(err) = create_shortcut(&exe, &programs.join(SHORTCUT_FILE_NAME)) {
        tracing::warn!(
            target: "mail_ui::notifications",
            hresult = err.code().0 as u32,
            "aumid_shortcut_failed"
        );
    }
}

fn start_menu_programs() -> Result<PathBuf, u32> {
    // SAFETY: Returns a CoTaskMem-allocated null-terminated path owned by this function.
    let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_CREATE, None) }
        .map_err(|err| err.code().0 as u32)?;
    // SAFETY: `raw` is a valid null-terminated string owned by this call.
    let path = unsafe { raw.to_string() }.map_err(|_| 0u32)?;
    // SAFETY: `raw` was allocated by `SHGetKnownFolderPath` (CoTaskMemAlloc).
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    Ok(PathBuf::from(path))
}

fn create_shortcut(exe: &Path, shortcut_path: &Path) -> windows::core::Result<()> {
    let exe = HSTRING::from(exe.to_string_lossy().as_ref());
    let shortcut = HSTRING::from(shortcut_path.to_string_lossy().as_ref());
    let description = HSTRING::from("M41L");
    // SAFETY: COM is initialized STA on this dedicated thread.
    let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }?;
    // SAFETY: Interface methods are called on a valid COM object.
    unsafe {
        link.SetPath(&exe)?;
        link.SetDescription(&description)?;
    }
    let store: IPropertyStore = link.cast()?;
    let value = string_prop_variant(AUMID)?;
    // SAFETY: `value` owns a CoTaskMem string and remains alive through `Commit`.
    unsafe {
        store.SetValue(&PKEY_AppUserModel_ID as *const PROPERTYKEY, &value.0)?;
        store.Commit()?;
    }
    let persist: IPersistFile = link.cast()?;
    // SAFETY: `shortcut` is a null-terminated HSTRING; the link is fully configured.
    unsafe { persist.Save(&shortcut, true) }?;
    Ok(())
}

struct OwnedPropVariant(PROPVARIANT);

impl Drop for OwnedPropVariant {
    fn drop(&mut self) {
        // SAFETY: The variant was initialized by `string_prop_variant` and cleared exactly once.
        let _ = unsafe { PropVariantClear(&mut self.0) };
    }
}

fn string_prop_variant(value: &str) -> windows::core::Result<OwnedPropVariant> {
    let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: Allocates `wide.len()` UTF-16 units on the COM task allocator.
    let raw = unsafe { CoTaskMemAlloc(wide.len() * std::mem::size_of::<u16>()) } as *mut u16;
    if raw.is_null() {
        return Err(windows::core::Error::from(
            windows::Win32::Foundation::E_OUTOFMEMORY,
        ));
    }
    // SAFETY: `raw` points to `wide.len()` writable UTF-16 units.
    unsafe { std::ptr::copy_nonoverlapping(wide.as_ptr(), raw, wide.len()) };
    let mut variant = PROPVARIANT::default();
    // SAFETY: The union is initialized to VT_LPWSTR with the allocated string pointer.
    variant.Anonymous = PROPVARIANT_0 {
        Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
            vt: VT_LPWSTR,
            wReserved1: 0,
            wReserved2: 0,
            wReserved3: 0,
            Anonymous: PROPVARIANT_0_0_0 {
                pwszVal: PWSTR(raw),
            },
        }),
    };
    Ok(OwnedPropVariant(variant))
}

/// Starts the single dedicated notifier thread and returns the installed adapter.
pub fn spawn_notifier() -> Arc<dyn Notifier> {
    let (tx, rx) = mpsc::channel::<NewMailToast>();
    let spawned = std::thread::Builder::new()
        .name(String::from("m41l-toast"))
        .spawn(move || {
            // SAFETY: WinRT/COM is initialized once on this dedicated thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let aumid = HSTRING::from(AUMID);
            if let Err(err) = unsafe { SetCurrentProcessExplicitAppUserModelID(&aumid) } {
                tracing::warn!(
                    target: "mail_ui::notifications",
                    hresult = err.code().0 as u32,
                    "aumid_process_failed"
                );
            }
            let notifier = match ToastNotificationManager::CreateToastNotifierWithId(&aumid) {
                Ok(notifier) => notifier,
                Err(err) => {
                    tracing::warn!(
                        target: "mail_ui::notifications",
                        hresult = err.code().0 as u32,
                        "toast_notifier_create_failed"
                    );
                    return;
                }
            };
            while let Ok(toast) = rx.recv() {
                if let Err(err) = show_toast(&notifier, &toast) {
                    tracing::warn!(
                        target: "mail_ui::notifications",
                        hresult = err.code().0 as u32,
                        "toast_show_failed"
                    );
                }
            }
        });
    if spawned.is_err() {
        tracing::warn!(
            target: "mail_ui::notifications",
            "toast_thread_spawn_failed"
        );
    }
    Arc::new(WindowsToastNotifier { tx })
}

fn show_toast(
    notifier: &windows::UI::Notifications::ToastNotifier,
    toast: &NewMailToast,
) -> windows::core::Result<()> {
    let sender = sanitize_toast_text(&toast.sender_display_name);
    let subject = sanitize_toast_text(&toast.subject);
    let doc = XmlDocument::new()?;
    let toast_node = doc.CreateElement(&HSTRING::from("toast"))?;
    toast_node.SetAttribute(
        &HSTRING::from("launch"),
        &HSTRING::from(launch_argument(&toast.thread_id)),
    )?;
    let visual = doc.CreateElement(&HSTRING::from("visual"))?;
    let binding = doc.CreateElement(&HSTRING::from("binding"))?;
    binding.SetAttribute(&HSTRING::from("template"), &HSTRING::from("ToastGeneric"))?;
    append_text_element(&doc, &binding, &sender)?;
    append_text_element(&doc, &binding, &subject)?;
    append_node(&visual, &binding)?;
    append_node(&toast_node, &visual)?;
    let doc_root = doc_node(&doc)?;
    append_node_to_doc(&doc_root, &toast_node)?;

    let notification = ToastNotification::CreateToastNotification(&doc)?;
    notifier.Show(&notification)
}

fn doc_node(doc: &XmlDocument) -> windows::core::Result<IXmlNode> {
    doc.cast()
}

fn append_text_element(
    doc: &XmlDocument,
    binding: &windows::Data::Xml::Dom::XmlElement,
    text: &str,
) -> windows::core::Result<()> {
    let element = doc.CreateElement(&HSTRING::from("text"))?;
    let text_node: IXmlNode = doc.CreateTextNode(&HSTRING::from(text))?.cast()?;
    element.AppendChild(&text_node)?;
    append_node(binding, &element)
}

fn append_node(
    parent: &windows::Data::Xml::Dom::XmlElement,
    child: &windows::Data::Xml::Dom::XmlElement,
) -> windows::core::Result<()> {
    let child: IXmlNode = child.cast()?;
    parent.AppendChild(&child)?;
    Ok(())
}

fn append_node_to_doc(
    parent: &IXmlNode,
    child: &windows::Data::Xml::Dom::XmlElement,
) -> windows::core::Result<()> {
    let child: IXmlNode = child.cast()?;
    parent.AppendChild(&child)?;
    Ok(())
}

struct WindowsToastNotifier {
    tx: mpsc::Sender<NewMailToast>,
}

impl Notifier for WindowsToastNotifier {
    fn notify(&self, toast: &NewMailToast) {
        let _ = self.tx.send(toast.clone());
    }
}

fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::{MAX_TOAST_TEXT_CHARS, launch_argument, sanitize_toast_text};
    use mail_core::domain::ThreadId;

    #[test]
    fn sanitize_strips_controls_collapses_whitespace_and_truncates() {
        let raw = format!(
            "  <Alice & Bob> \"quoted\" 'single'\u{0000}\u{0007}\u{0085}\r\n\t{}  ",
            "x".repeat(200)
        );
        let clean = sanitize_toast_text(&raw);
        assert!(clean.starts_with("<Alice & Bob> \"quoted\" 'single' x"));
        assert!(!clean.contains('\u{0000}'));
        assert!(!clean.contains('\u{0007}'));
        assert!(!clean.contains('\u{0085}'));
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\t'));
        assert!(!clean.contains("  "));
        assert_eq!(clean.chars().count(), MAX_TOAST_TEXT_CHARS);

        assert_eq!(sanitize_toast_text("  a \n b  "), "a b");
        assert_eq!(sanitize_toast_text(""), "");
    }

    #[test]
    fn sanitize_strips_bidi_and_zero_width_formatting_before_truncating() {
        let raw = format!(
            "a\u{200E}b\u{200F}c\u{202C}d\u{2066}e\u{200B}f\u{FEFF}{}",
            "y".repeat(200)
        );
        let clean = sanitize_toast_text(&raw);
        assert!(clean.starts_with("abcdefyy"));
        for format_ch in [
            '\u{200E}', '\u{200F}', '\u{202C}', '\u{2066}', '\u{200B}', '\u{FEFF}',
        ] {
            assert!(!clean.contains(format_ch));
        }
        assert_eq!(clean.chars().count(), MAX_TOAST_TEXT_CHARS);
    }

    #[test]
    fn launch_argument_is_exactly_thread_id_equals_uuid() {
        let thread_id = ThreadId::new_v7();
        let launch = launch_argument(&thread_id);
        assert_eq!(launch, format!("thread_id={}", thread_id.as_str()));
        assert!(!launch.contains('<'));
        assert!(!launch.contains('&'));
    }
}
