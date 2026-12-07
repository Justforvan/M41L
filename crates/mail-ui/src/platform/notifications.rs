//! WinRT toast adapter, AUMID/Start Menu/COM activator registration, and text sanitization.
//!
//! All WinRT toast delivery and COM `INotificationActivationCallback` registration run on one
//! dedicated MTA notifier thread; message content is only ever placed into the toast DOM via
//! `CreateTextNode`, never interpolated into XML strings or logs.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering, fence};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use windows::Data::Xml::Dom::{IXmlNode, XmlDocument};
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::Foundation::{
    CLASS_E_NOAGGREGATION, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, ERROR_SUCCESS, PROPERTYKEY,
    S_OK,
};
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_AppUserModel_ID, PKEY_AppUserModel_ToastActivatorCLSID,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, COINIT, COINIT_APARTMENTTHREADED,
    COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoRegisterClassObject,
    CoRevokeClassObject, CoTaskMemAlloc, CoTaskMemFree, CoUninitialize, IClassFactory,
    IClassFactory_Vtbl, IPersistFile, REGCLS_MULTIPLEUSE,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_CREATE_KEY_DISPOSITION, REG_OPTION_NON_VOLATILE,
    REG_SZ, RegCloseKey, RegCreateKeyExW, RegSetValueExW,
};
use windows::Win32::System::Variant::{VT_CLSID, VT_LPWSTR};
use windows::Win32::UI::Notifications::{
    INotificationActivationCallback, INotificationActivationCallback_Vtbl,
    NOTIFICATION_USER_INPUT_DATA,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{
    FOLDERID_Programs, IShellLinkW, KF_FLAG_CREATE, SHGetKnownFolderPath,
    SetCurrentProcessExplicitAppUserModelID, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
use windows::core::{
    BOOL, GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, PWSTR,
};

use mail_core::domain::ThreadId;
use mail_core::ports::{NewMailToast, Notifier};
use mail_core::service::CoreHandle;

use super::ipc::{self, LaunchIntent};

/// Stable Windows AppUserModelID for M41L.
pub const AUMID: &str = "dev.m41.mail";
/// Stable COM activator CLSID registered for unpackaged Win32 toast deep-link activation.
pub const TOAST_ACTIVATOR_CLSID: GUID = GUID::from_u128(0x9b4f_8e72_3d6a_4b1c_9e25_7a1c_4d3b_8f01);
/// Uppercase braced string form of [`TOAST_ACTIVATOR_CLSID`] for registry registration.
pub const TOAST_ACTIVATOR_CLSID_STR: &str = "{9B4F8E72-3D6A-4B1C-9E25-7A1C4D3B8F01}";
/// CLI marker passed via `LocalServer32` when Windows COM launches M41L from a toast click.
pub const TOAST_ACTIVATED_ARG: &str = "--toast-activated";
const SHORTCUT_FILE_NAME: &str = "M41L.lnk";
const MAX_TOAST_TEXT_CHARS: usize = 120;
const SECONDARY_ACTIVATION_TIMEOUT: Duration = Duration::from_secs(2);

type ActivationHandler = Arc<dyn Fn(LaunchIntent) + Send + Sync>;

/// Formats a Windows `GUID` as an uppercase braced CLSID string (`{XXXXXXXX-...}`).
pub fn format_braced_clsid(guid: &GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        guid.data1,
        guid.data2,
        guid.data3,
        guid.data4[0],
        guid.data4[1],
        guid.data4[2],
        guid.data4[3],
        guid.data4[4],
        guid.data4[5],
        guid.data4[6],
        guid.data4[7],
    )
}

/// Returns `true` when CLI arguments include the `LocalServer32` toast activation marker.
pub fn is_toast_activated_args<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .any(|arg| arg.as_ref().eq_ignore_ascii_case(TOAST_ACTIVATED_ARG))
}

/// Parses toast COM `invoked_args` into a [`LaunchIntent`] using the same `thread_id=<uuid>`
/// rules as CLI arguments.
pub fn parse_invoked_args(invoked_args: &str) -> LaunchIntent {
    ipc::launch_intent_from_args(
        invoked_args
            .split(|ch: char| ch.is_whitespace() || ch == '&' || ch == ';')
            .filter(|token| !token.is_empty())
            .map(str::to_owned),
    )
}

/// Best-effort grant of foreground window permission after a toast click or secondary launch.
pub fn allow_set_foreground_window() {
    // SAFETY: Advisory Win32 permission grant; failure simply leaves existing foreground policy.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
}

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

fn local_server_command(exe: &Path) -> String {
    format!("\"{}\" {TOAST_ACTIVATED_ARG}", exe.to_string_lossy())
}

/// Best-effort AUMID + COM toast activator registration: process AUMID, HKCU AUMID/CLSID keys,
/// and Start Menu shortcut with both AUMID and `ToastActivatorCLSID`.
pub fn register_aumid() {
    let joined = std::thread::Builder::new()
        .name(String::from("m41l-aumid"))
        .spawn(|| {
            // STA is required by the shell-link property store.
            let _com = ComGuard::init(COINIT_APARTMENTTHREADED);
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
            match std::env::current_exe() {
                Ok(exe) => {
                    write_registry_toast_activator(&exe);
                    write_start_menu_shortcut(&exe);
                }
                Err(_) => tracing::warn!(
                    target: "mail_ui::notifications",
                    "aumid_exe_path_unavailable"
                ),
            }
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

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        // SAFETY: `self.0` was opened by `RegCreateKeyExW` and is closed once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn create_hkcu_key(subkey: &str) -> Result<OwnedRegKey, u32> {
    let subkey = wide_null(subkey);
    let mut key = HKEY::default();
    let mut disposition = REG_CREATE_KEY_DISPOSITION::default();
    // SAFETY: `subkey` is null-terminated and lives through the call; `key` is an out handle.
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
    if status == ERROR_SUCCESS {
        Ok(OwnedRegKey(key))
    } else {
        Err(status.0)
    }
}

fn set_registry_sz(key: HKEY, value_name: Option<&str>, value: &str) -> Result<(), u32> {
    let name_wide = value_name.map(wide_null);
    let name_ptr = name_wide
        .as_ref()
        .map_or(PCWSTR::null(), |wide| PCWSTR(wide.as_ptr()));
    let value_wide = wide_null(value);
    // SAFETY: Wide buffers are null-terminated and live through the call.
    let status = unsafe {
        RegSetValueExW(
            key,
            name_ptr,
            None,
            REG_SZ,
            Some(std::slice::from_raw_parts(
                value_wide.as_ptr().cast::<u8>(),
                value_wide.len() * std::mem::size_of::<u16>(),
            )),
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(status.0)
    }
}

fn write_registry_aumid() {
    let key = match create_hkcu_key(&format!(r"Software\Classes\AppUserModelId\{AUMID}")) {
        Ok(key) => key,
        Err(code) => {
            tracing::warn!(
                target: "mail_ui::notifications",
                win32_code = code,
                "aumid_registry_create_failed"
            );
            return;
        }
    };
    let clsid = format_braced_clsid(&TOAST_ACTIVATOR_CLSID);
    debug_assert_eq!(clsid, TOAST_ACTIVATOR_CLSID_STR);
    for (name, value) in [("DisplayName", "M41L"), ("CustomActivator", clsid.as_str())] {
        if let Err(code) = set_registry_sz(key.0, Some(name), value) {
            tracing::warn!(
                target: "mail_ui::notifications",
                win32_code = code,
                "aumid_registry_value_failed"
            );
        }
    }
}

fn write_registry_toast_activator(exe: &Path) {
    let clsid = format_braced_clsid(&TOAST_ACTIVATOR_CLSID);
    let subkey = format!(r"Software\Classes\CLSID\{clsid}\LocalServer32");
    let key = match create_hkcu_key(&subkey) {
        Ok(key) => key,
        Err(code) => {
            tracing::warn!(
                target: "mail_ui::notifications",
                win32_code = code,
                "toast_activator_registry_create_failed"
            );
            return;
        }
    };
    if let Err(code) = set_registry_sz(key.0, None, &local_server_command(exe)) {
        tracing::warn!(
            target: "mail_ui::notifications",
            win32_code = code,
            "toast_activator_registry_value_failed"
        );
    }
}

fn write_start_menu_shortcut(exe: &Path) {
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
    if let Err(err) = create_shortcut(exe, &programs.join(SHORTCUT_FILE_NAME)) {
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
    let aumid_value = string_prop_variant(AUMID)?;
    let clsid_value = clsid_prop_variant(&TOAST_ACTIVATOR_CLSID)?;
    // SAFETY: Both variants own CoTaskMem allocations and remain alive through `Commit`.
    unsafe {
        store.SetValue(&PKEY_AppUserModel_ID as *const PROPERTYKEY, &aumid_value.0)?;
        store.SetValue(
            &PKEY_AppUserModel_ToastActivatorCLSID as *const PROPERTYKEY,
            &clsid_value.0,
        )?;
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
        // SAFETY: The variant was initialized by `string_prop_variant` or `clsid_prop_variant`.
        let _ = unsafe { PropVariantClear(&mut self.0) };
    }
}

fn string_prop_variant(value: &str) -> windows::core::Result<OwnedPropVariant> {
    let wide = wide_null(value);
    // SAFETY: Allocates `wide.len()` UTF-16 units on the COM task allocator.
    let raw = unsafe { CoTaskMemAlloc(wide.len() * std::mem::size_of::<u16>()) } as *mut u16;
    if raw.is_null() {
        return Err(windows::core::Error::from(E_OUTOFMEMORY));
    }
    // SAFETY: `raw` points to `wide.len()` writable UTF-16 units.
    unsafe { std::ptr::copy_nonoverlapping(wide.as_ptr(), raw, wide.len()) };
    let mut variant = PROPVARIANT::default();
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

fn clsid_prop_variant(clsid: &GUID) -> windows::core::Result<OwnedPropVariant> {
    // SAFETY: Allocates one `GUID` on the COM task allocator (`PropVariantClear` frees it).
    let raw = unsafe { CoTaskMemAlloc(std::mem::size_of::<GUID>()) } as *mut GUID;
    if raw.is_null() {
        return Err(windows::core::Error::from(E_OUTOFMEMORY));
    }
    // SAFETY: `raw` is non-null, properly aligned for `GUID`, and writable for one `GUID`.
    unsafe { std::ptr::write(raw, *clsid) };
    let mut variant = PROPVARIANT::default();
    variant.Anonymous = PROPVARIANT_0 {
        Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
            vt: VT_CLSID,
            wReserved1: 0,
            wReserved2: 0,
            wReserved3: 0,
            Anonymous: PROPVARIANT_0_0_0 { puuid: raw },
        }),
    };
    Ok(OwnedPropVariant(variant))
}

struct ComGuard(bool);

impl ComGuard {
    fn init(coinit: COINIT) -> Self {
        // SAFETY: Initializes COM on the current thread; paired with `CoUninitialize` iff `is_ok()`.
        let hr = unsafe { CoInitializeEx(None, coinit) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Matches a successful `CoInitializeEx` on this same thread.
            unsafe { CoUninitialize() };
        }
    }
}

struct ClassObjectGuard(u32);

impl Drop for ClassObjectGuard {
    fn drop(&mut self) {
        // SAFETY: Revokes the class object cookie registered on this thread.
        let _ = unsafe { CoRevokeClassObject(self.0) };
    }
}

fn decode_pcwstr(ptr: &PCWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: Non-null null-terminated UTF-16 string provided by Windows COM for the call duration.
    unsafe { ptr.to_string() }.unwrap_or_default()
}

// Direct COM vtable implementations avoid needing an extra direct `windows-core` dependency for `#[implement]`.
#[repr(C)]
struct ToastActivatorCom {
    vtable: &'static INotificationActivationCallback_Vtbl,
    refs: AtomicU32,
    on_activate: ActivationHandler,
}

impl ToastActivatorCom {
    const VTABLE: INotificationActivationCallback_Vtbl = INotificationActivationCallback_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: Self::query_interface,
            AddRef: Self::add_ref,
            Release: Self::release,
        },
        Activate: Self::activate,
    };

    fn into_interface(on_activate: ActivationHandler) -> INotificationActivationCallback {
        let boxed = Box::new(Self {
            vtable: &Self::VTABLE,
            refs: AtomicU32::new(1),
            on_activate,
        });
        // SAFETY: First field is `&'static INotificationActivationCallback_Vtbl` with initial refcount 1.
        unsafe { INotificationActivationCallback::from_raw(Box::into_raw(boxed).cast()) }
    }

    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        iid: *const GUID,
        interface: *mut *mut c_void,
    ) -> HRESULT {
        if interface.is_null() {
            return E_POINTER;
        }
        // SAFETY: `interface` was verified non-null; COM requires clearing it on error paths.
        unsafe { *interface = std::ptr::null_mut() };
        if this.is_null() || iid.is_null() {
            return E_POINTER;
        }
        // SAFETY: `iid` is non-null and points to the requested interface GUID.
        let requested = unsafe { *iid };
        if requested == IUnknown::IID || requested == INotificationActivationCallback::IID {
            // SAFETY: `this` is a live `ToastActivatorCom` pointer; AddRef before returning it.
            unsafe {
                Self::add_ref(this);
                *interface = this;
            }
            S_OK
        } else {
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: `this` is a live `ToastActivatorCom` allocated via `Box::new`.
        let obj = unsafe { &*(this as *const Self) };
        obj.refs.fetch_add(1, Ordering::Relaxed).saturating_add(1)
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: `this` is a live `ToastActivatorCom` allocated via `Box::new`.
        let prev = unsafe { &*(this as *const Self) }
            .refs
            .fetch_sub(1, Ordering::Release);
        let remaining = prev - 1;
        if remaining == 0 {
            fence(Ordering::Acquire);
            // SAFETY: Refcount reached zero; synchronize with prior releases and drop once.
            drop(unsafe { Box::from_raw(this as *mut Self) });
        }
        remaining
    }

    unsafe extern "system" fn activate(
        this: *mut c_void,
        _app_user_model_id: PCWSTR,
        invoked_args: PCWSTR,
        _data: *const NOTIFICATION_USER_INPUT_DATA,
        _count: u32,
    ) -> HRESULT {
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` is a live `ToastActivatorCom` pointer for the call duration.
        let obj = unsafe { &*(this as *const Self) };
        let intent = parse_invoked_args(&decode_pcwstr(&invoked_args));
        (obj.on_activate)(intent);
        S_OK
    }
}

#[repr(C)]
struct ToastActivatorFactoryCom {
    vtable: &'static IClassFactory_Vtbl,
    refs: AtomicU32,
    on_activate: ActivationHandler,
}

impl ToastActivatorFactoryCom {
    const VTABLE: IClassFactory_Vtbl = IClassFactory_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: Self::query_interface,
            AddRef: Self::add_ref,
            Release: Self::release,
        },
        CreateInstance: Self::create_instance,
        LockServer: Self::lock_server,
    };

    fn into_interface(on_activate: ActivationHandler) -> IClassFactory {
        let boxed = Box::new(Self {
            vtable: &Self::VTABLE,
            refs: AtomicU32::new(1),
            on_activate,
        });
        // SAFETY: First field is `&'static IClassFactory_Vtbl` with initial refcount 1.
        unsafe { IClassFactory::from_raw(Box::into_raw(boxed).cast()) }
    }

    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        iid: *const GUID,
        interface: *mut *mut c_void,
    ) -> HRESULT {
        if interface.is_null() {
            return E_POINTER;
        }
        // SAFETY: `interface` was verified non-null; COM requires clearing it on error paths.
        unsafe { *interface = std::ptr::null_mut() };
        if this.is_null() || iid.is_null() {
            return E_POINTER;
        }
        // SAFETY: `iid` is non-null and points to the requested interface GUID.
        let requested = unsafe { *iid };
        if requested == IUnknown::IID || requested == IClassFactory::IID {
            // SAFETY: `this` is a live `ToastActivatorFactoryCom` pointer; AddRef before returning it.
            unsafe {
                Self::add_ref(this);
                *interface = this;
            }
            S_OK
        } else {
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: `this` is a live `ToastActivatorFactoryCom` allocated via `Box::new`.
        let obj = unsafe { &*(this as *const Self) };
        obj.refs.fetch_add(1, Ordering::Relaxed).saturating_add(1)
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: `this` is a live `ToastActivatorFactoryCom` allocated via `Box::new`.
        let prev = unsafe { &*(this as *const Self) }
            .refs
            .fetch_sub(1, Ordering::Release);
        let remaining = prev - 1;
        if remaining == 0 {
            fence(Ordering::Acquire);
            // SAFETY: Refcount reached zero; synchronize with prior releases and drop once.
            drop(unsafe { Box::from_raw(this as *mut Self) });
        }
        remaining
    }

    unsafe extern "system" fn create_instance(
        this: *mut c_void,
        punkouter: *mut c_void,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> HRESULT {
        if ppvobject.is_null() {
            return E_POINTER;
        }
        // SAFETY: `ppvobject` was verified non-null; COM requires clearing it before error returns.
        unsafe { *ppvobject = std::ptr::null_mut() };
        if !punkouter.is_null() {
            return CLASS_E_NOAGGREGATION;
        }
        if this.is_null() || riid.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` is a live `ToastActivatorFactoryCom` pointer for the call duration.
        let obj = unsafe { &*(this as *const Self) };
        let activator = ToastActivatorCom::into_interface(Arc::clone(&obj.on_activate));
        // SAFETY: `riid` and `ppvobject` are non-null; `query` AddRefs `*ppvobject` on success.
        unsafe { activator.query(riid, ppvobject) }
    }

    unsafe extern "system" fn lock_server(_this: *mut c_void, _flock: BOOL) -> HRESULT {
        S_OK
    }
}

fn register_toast_class_object(
    clsid: &GUID,
    on_activate: ActivationHandler,
) -> windows::core::Result<ClassObjectGuard> {
    let factory = ToastActivatorFactoryCom::into_interface(on_activate);
    // SAFETY: `clsid` is valid and COM is initialized MTA on the calling thread.
    let cookie =
        unsafe { CoRegisterClassObject(clsid, &factory, CLSCTX_LOCAL_SERVER, REGCLS_MULTIPLEUSE) }?;
    Ok(ClassObjectGuard(cookie))
}

fn dispatch_activation(core: &CoreHandle, intent: LaunchIntent) {
    allow_set_foreground_window();
    match intent {
        LaunchIntent::Focus => core.emit_focus(),
        LaunchIntent::OpenThread(thread_id) => core.emit_open_thread(thread_id),
    }
}

/// Handles a race where Windows COM launched a secondary `--toast-activated` process while the
/// primary already holds the single-instance mutex: registers a temporary COM class object, waits
/// briefly for `Activate`, forwards the resulting intent over IPC, revokes, and returns.
pub fn forward_toast_activation_from_secondary() {
    let _com = ComGuard::init(COINIT_MULTITHREADED);
    let (tx, rx) = mpsc::sync_channel::<LaunchIntent>(1);
    let class_object = register_toast_class_object(
        &TOAST_ACTIVATOR_CLSID,
        Arc::new(move |intent| {
            allow_set_foreground_window();
            let _ = tx.try_send(intent);
        }),
    );
    let intent = match class_object {
        Ok(guard) => {
            let received = rx
                .recv_timeout(SECONDARY_ACTIVATION_TIMEOUT)
                .unwrap_or(LaunchIntent::Focus);
            drop(guard);
            received
        }
        Err(err) => {
            tracing::warn!(
                target: "mail_ui::notifications",
                hresult = err.code().0 as u32,
                "toast_activator_register_failed"
            );
            LaunchIntent::Focus
        }
    };
    allow_set_foreground_window();
    let _ = ipc::forward_launch_intent(&intent);
}

/// Starts the single dedicated MTA notifier/activator thread and returns the installed adapter.
pub fn spawn_notifier(core: Arc<CoreHandle>) -> Arc<dyn Notifier> {
    let (tx, rx) = mpsc::channel::<NewMailToast>();
    // Weak reference avoids an Arc cycle (`CoreHandle` -> `WindowsToastNotifier` -> class object -> `CoreHandle`).
    let core_weak = Arc::downgrade(&core);
    let spawned = std::thread::Builder::new()
        .name(String::from("m41l-toast"))
        .spawn(move || {
            // MTA lets Windows COM dispatch `Activate` immediately without an STA message loop.
            let _com = ComGuard::init(COINIT_MULTITHREADED);
            let aumid = HSTRING::from(AUMID);
            // SAFETY: Null-terminated HSTRING; failure is logged as a typed HRESULT.
            if let Err(err) = unsafe { SetCurrentProcessExplicitAppUserModelID(&aumid) } {
                tracing::warn!(
                    target: "mail_ui::notifications",
                    hresult = err.code().0 as u32,
                    "aumid_process_failed"
                );
            }
            let _class_object = match register_toast_class_object(
                &TOAST_ACTIVATOR_CLSID,
                Arc::new(move |intent| {
                    if let Some(core) = core_weak.upgrade() {
                        dispatch_activation(&core, intent);
                    }
                }),
            ) {
                Ok(guard) => Some(guard),
                Err(err) => {
                    tracing::warn!(
                        target: "mail_ui::notifications",
                        hresult = err.code().0 as u32,
                        "toast_activator_register_failed"
                    );
                    None
                }
            };
            let mut notifier = match ToastNotificationManager::CreateToastNotifierWithId(&aumid) {
                Ok(notifier) => Some(notifier),
                Err(err) => {
                    tracing::warn!(
                        target: "mail_ui::notifications",
                        hresult = err.code().0 as u32,
                        "toast_notifier_create_failed"
                    );
                    None
                }
            };
            while let Ok(toast) = rx.recv() {
                if notifier.is_none() {
                    notifier = ToastNotificationManager::CreateToastNotifierWithId(&aumid).ok();
                }
                if let Some(notifier) = notifier.as_ref()
                    && let Err(err) = show_toast(notifier, &toast)
                {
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
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_NOINTERFACE, E_POINTER};
    use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
    use windows::Win32::System::Com::{
        CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoCreateInstance, IClassFactory,
    };
    use windows::Win32::System::Variant::{VT_CLSID, VT_EMPTY};
    use windows::Win32::UI::Notifications::INotificationActivationCallback;
    use windows::core::{GUID, HSTRING, IUnknown, Interface, PCWSTR};

    use mail_core::domain::ThreadId;

    use super::{
        AUMID, ComGuard, MAX_TOAST_TEXT_CHARS, TOAST_ACTIVATED_ARG, TOAST_ACTIVATOR_CLSID,
        TOAST_ACTIVATOR_CLSID_STR, ToastActivatorFactoryCom, clsid_prop_variant,
        format_braced_clsid, is_toast_activated_args, launch_argument, local_server_command,
        parse_invoked_args, register_toast_class_object, sanitize_toast_text,
    };
    use crate::platform::ipc::{self, LaunchIntent};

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

    #[test]
    fn clsid_string_formatting_matches_braced_uppercase_constant() {
        assert_eq!(
            format_braced_clsid(&TOAST_ACTIVATOR_CLSID),
            TOAST_ACTIVATOR_CLSID_STR
        );
        let padded = GUID::from_u128(0x0001_0002_0003_0004_0005_0006_0007_0008);
        assert_eq!(
            format_braced_clsid(&padded),
            "{00010002-0003-0004-0005-000600070008}"
        );
    }

    #[test]
    fn toast_activated_arg_detection_and_cold_start_intent() {
        assert!(!is_toast_activated_args(Vec::<String>::new()));
        assert!(!is_toast_activated_args(["thread_id=123"]));
        assert!(is_toast_activated_args([TOAST_ACTIVATED_ARG]));
        assert!(is_toast_activated_args(["--TOAST-ACTIVATED"]));
        assert!(is_toast_activated_args(["--other", TOAST_ACTIVATED_ARG]));

        // Cold-start `--toast-activated` alone must resolve to Focus so COM Activate opens the thread.
        assert_eq!(
            ipc::launch_intent_from_args(vec![TOAST_ACTIVATED_ARG.to_owned()]),
            LaunchIntent::Focus
        );
        assert_eq!(
            local_server_command(Path::new(r"C:\Program Files\M41L\m41-mail.exe")),
            r#""C:\Program Files\M41L\m41-mail.exe" --toast-activated"#
        );
    }

    #[test]
    fn invoked_args_parse_into_launch_intent() {
        let thread_id = ThreadId::new_v7();
        assert_eq!(
            parse_invoked_args(&launch_argument(&thread_id)),
            LaunchIntent::OpenThread(thread_id.clone())
        );
        assert_eq!(
            parse_invoked_args(&format!(
                "--toast-activated thread_id={} extra=1",
                thread_id.as_str()
            )),
            LaunchIntent::OpenThread(thread_id.clone())
        );
        assert_eq!(
            parse_invoked_args(&format!(
                "source=toast&thread_id={}&foo=bar",
                thread_id.as_str()
            )),
            LaunchIntent::OpenThread(thread_id.clone())
        );
        assert_eq!(
            parse_invoked_args(&format!("a=1;thread_id={}", thread_id.as_str())),
            LaunchIntent::OpenThread(thread_id)
        );
        assert_eq!(parse_invoked_args(""), LaunchIntent::Focus);
        assert_eq!(parse_invoked_args("   \t\r\n "), LaunchIntent::Focus);
        assert_eq!(
            parse_invoked_args("thread_id=not-a-uuid"),
            LaunchIntent::Focus
        );
        assert_eq!(parse_invoked_args("thread_id="), LaunchIntent::Focus);
        assert_eq!(parse_invoked_args("action=dismiss"), LaunchIntent::Focus);
    }

    #[test]
    fn clsid_prop_variant_round_trips_and_clears() {
        let mut owned = clsid_prop_variant(&TOAST_ACTIVATOR_CLSID).expect("VT_CLSID variant");
        // SAFETY: `owned` was initialized to `VT_CLSID` with a CoTaskMem-allocated `GUID`.
        unsafe {
            assert_eq!(owned.0.Anonymous.Anonymous.vt, VT_CLSID);
            let puuid = owned.0.Anonymous.Anonymous.Anonymous.puuid;
            assert!(!puuid.is_null());
            assert_eq!(*puuid, TOAST_ACTIVATOR_CLSID);
            PropVariantClear(&mut owned.0).expect("PropVariantClear");
            assert_eq!(owned.0.Anonymous.Anonymous.vt, VT_EMPTY);
        }
    }

    #[test]
    fn com_activator_factory_and_callback_invoke_in_process() {
        let received = Arc::new(Mutex::new(Vec::<LaunchIntent>::new()));
        let sink = Arc::clone(&received);
        let factory = ToastActivatorFactoryCom::into_interface(Arc::new(move |intent| {
            sink.lock().expect("lock").push(intent);
        }));

        // Aggregation must be rejected with CLASS_E_NOAGGREGATION.
        let outer: IUnknown = factory.cast().expect("IUnknown");
        let agg_err =
            unsafe { factory.CreateInstance::<_, INotificationActivationCallback>(&outer) }
                .expect_err("aggregation must fail");
        assert_eq!(agg_err.code(), CLASS_E_NOAGGREGATION);

        // Unsupported interface queries must fail with E_NOINTERFACE.
        let wrong_iid = unsafe { factory.CreateInstance::<_, IClassFactory>(None) }
            .expect_err("wrong IID must fail");
        assert_eq!(wrong_iid.code(), E_NOINTERFACE);

        // Null output pointer must fail with E_POINTER.
        let vtbl = factory.vtable();
        let null_hr = unsafe {
            (vtbl.CreateInstance)(
                factory.as_raw(),
                std::ptr::null_mut(),
                &INotificationActivationCallback::IID,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(null_hr, E_POINTER);

        // Valid CreateInstance + Activate with thread_id, empty string, and null PCWSTR.
        let activator: INotificationActivationCallback =
            unsafe { factory.CreateInstance(None) }.expect("create activator");
        let thread_id = ThreadId::new_v7();
        let aumid = HSTRING::from(AUMID);
        let arg = HSTRING::from(launch_argument(&thread_id));
        let empty = HSTRING::new();
        unsafe {
            activator.Activate(&aumid, &arg, &[]).expect("activate");
            activator
                .Activate(&aumid, &empty, &[])
                .expect("activate empty");
            activator
                .Activate(&aumid, PCWSTR::null(), &[])
                .expect("activate null");
        }
        assert_eq!(
            *received.lock().expect("lock"),
            vec![
                LaunchIntent::OpenThread(thread_id),
                LaunchIntent::Focus,
                LaunchIntent::Focus,
            ]
        );
    }

    #[test]
    fn com_class_object_registers_and_activates_on_mta_without_registry() {
        let thread_id = ThreadId::new_v7();
        let expected_id = thread_id.clone();
        let handle = std::thread::spawn(move || {
            let _com = ComGuard::init(COINIT_MULTITHREADED);
            let test_clsid = GUID::new().expect("ephemeral CLSID");
            let received = Arc::new(Mutex::new(Vec::<LaunchIntent>::new()));
            let sink = Arc::clone(&received);
            let _guard = register_toast_class_object(
                &test_clsid,
                Arc::new(move |intent| {
                    sink.lock().expect("lock").push(intent);
                }),
            )
            .expect("register class object");

            // SAFETY: In-process MTA lookup resolves the registered class object without registry I/O.
            let activator: INotificationActivationCallback =
                unsafe { CoCreateInstance(&test_clsid, None, CLSCTX_LOCAL_SERVER) }
                    .expect("CoCreateInstance local class object");
            let aumid = HSTRING::from(AUMID);
            let arg = HSTRING::from(launch_argument(&expected_id));
            unsafe {
                activator.Activate(&aumid, &arg, &[]).expect("Activate");
            }
            received.lock().expect("lock").clone()
        });
        assert_eq!(
            handle.join().expect("MTA thread"),
            vec![LaunchIntent::OpenThread(thread_id)]
        );
    }
}
