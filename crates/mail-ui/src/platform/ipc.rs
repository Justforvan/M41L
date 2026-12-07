//! SID/session-scoped named-pipe transport for single-instance deep linking.
//!
//! Wire format: newline-terminated UTF-8 JSON, either `{"type":"focus"}` or
//! `{"type":"open_thread","thread_id":"<uuid>"}`, capped at [`MAX_FRAME_BYTES`].

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA,
    ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PRIVILEGE_NOT_HELD, GENERIC_WRITE, GetLastError,
    HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE,
    OPEN_EXISTING, PIPE_ACCESS_INBOUND, ReadFile, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT,
    WriteFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_MESSAGE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PeekNamedPipe,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{GetCurrentProcessId, Sleep};
use windows::core::PCWSTR;

use mail_core::domain::ThreadId;
use mail_core::service::CoreHandle;
use mail_core::storage_paths::current_user_sid_bytes;

use super::single_instance::sid_hash_hex;

/// Maximum accepted frame including the trailing newline.
pub const MAX_FRAME_BYTES: usize = 512;
/// Read deadline before the server drops a silent client.
const READ_TIMEOUT: Duration = Duration::from_millis(1000);
/// Client retry window must outlast one server read deadline or a click can be lost.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(2000);
const PIPE_PREFIX: &str = r"\\.\pipe\dev.m41.mail.ipc.";

/// Deep link requested by a toast activation or a second process launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchIntent {
    Focus,
    OpenThread(ThreadId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("frame exceeds maximum length")]
    TooLong,
    #[error("frame is empty")]
    Empty,
    #[error("frame has no newline terminator")]
    MissingNewline,
    #[error("frame is not valid JSON")]
    InvalidJson,
    #[error("frame type is unknown")]
    UnknownType,
    #[error("thread id is invalid")]
    InvalidThreadId,
}

/// Typed pipe failure carrying Win32/HRESULT codes only (never user content).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PipeError {
    #[error("sid lookup failed")]
    SidLookup,
    #[error("session id lookup failed (win32={0:#010x})")]
    Session(u32),
    #[error("security descriptor conversion failed (win32={0:#010x})")]
    Security(u32),
    #[error("pipe creation failed (win32={0:#010x})")]
    Create(u32),
    #[error("pipe connection failed (win32={0:#010x})")]
    Connect(u32),
    #[error("pipe read failed (win32={0:#010x})")]
    Read(u32),
    #[error("pipe write failed (win32={0:#010x})")]
    Write(u32),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireFrame {
    Focus,
    OpenThread {
        thread_id: String,
    },
    #[serde(other)]
    Unknown,
}

/// Parses `thread_id=<uuid>` launch arguments; no thread id (or a bad one) means focus only.
pub fn launch_intent_from_args<I: IntoIterator<Item = String>>(args: I) -> LaunchIntent {
    for arg in args {
        if let Some(raw) = arg.strip_prefix("thread_id=")
            && let Ok(thread_id) = ThreadId::parse(raw.trim())
        {
            return LaunchIntent::OpenThread(thread_id);
        }
    }
    LaunchIntent::Focus
}

/// Serializes one newline-terminated wire frame.
pub fn encode_frame(intent: &LaunchIntent) -> Vec<u8> {
    let frame = match intent {
        LaunchIntent::Focus => WireFrame::Focus,
        LaunchIntent::OpenThread(thread_id) => WireFrame::OpenThread {
            thread_id: thread_id.as_str().to_owned(),
        },
    };
    let mut bytes = serde_json::to_vec(&frame).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// Parses exactly one newline-terminated frame; malformed input is dropped by the caller.
pub fn parse_frame(bytes: &[u8]) -> Result<LaunchIntent, FrameError> {
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(FrameError::TooLong);
    }
    let Some(body) = bytes.strip_suffix(b"\n") else {
        return Err(FrameError::MissingNewline);
    };
    let body = body.strip_suffix(b"\r").unwrap_or(body);
    if body.is_empty() {
        return Err(FrameError::Empty);
    }
    match serde_json::from_slice::<WireFrame>(body) {
        Ok(WireFrame::Focus) => Ok(LaunchIntent::Focus),
        Ok(WireFrame::OpenThread { thread_id }) => ThreadId::parse(thread_id.trim())
            .map(LaunchIntent::OpenThread)
            .map_err(|_| FrameError::InvalidThreadId),
        Ok(WireFrame::Unknown) => Err(FrameError::UnknownType),
        Err(_) => Err(FrameError::InvalidJson),
    }
}

/// Parses one frame and forwards the resulting intent into the core control channel.
pub(crate) fn dispatch_frame(core: &CoreHandle, bytes: &[u8]) -> Result<(), FrameError> {
    match parse_frame(bytes)? {
        LaunchIntent::Focus => core.emit_focus(),
        LaunchIntent::OpenThread(thread_id) => core.emit_open_thread(thread_id),
    }
    Ok(())
}

/// Builds `\\.\pipe\dev.m41.mail.ipc.<sid_hash>.<session_id>`.
pub fn pipe_name_for_sid(sid_bytes: &[u8], session_id: u32) -> String {
    format!("{PIPE_PREFIX}{}.{session_id}", sid_hash_hex(sid_bytes))
}

/// Resolves the current user's pipe name.
pub fn current_pipe_name() -> Result<String, PipeError> {
    let sid = current_user_sid_bytes().map_err(|_| PipeError::SidLookup)?;
    Ok(pipe_name_for_sid(&sid, current_session_id()?))
}

/// Returns the current Windows session id (pipe names never cross sessions).
pub fn current_session_id() -> Result<u32, PipeError> {
    let mut session_id = 0u32;
    // SAFETY: `session_id` is a valid out pointer; failure maps to a typed Win32 code.
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) }
        .map_err(|err| PipeError::Session(win32_code(&err)))?;
    Ok(session_id)
}

/// Forwards one frame to the primary instance and returns immediately.
pub fn forward_launch_intent(intent: &LaunchIntent) -> Result<(), PipeError> {
    let name = current_pipe_name()?;
    let wide = wide_null(&name);
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let handle = loop {
        // SAFETY: `wide` is null-terminated for the duration of the call.
        match unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(SECURITY_SQOS_PRESENT.0 | SECURITY_ANONYMOUS.0),
                None,
            )
        } {
            Ok(handle) => break handle,
            Err(err) => {
                let code = win32_code(&err);
                let retryable = code == ERROR_PIPE_BUSY.0 || code == ERROR_FILE_NOT_FOUND.0;
                if retryable && Instant::now() < deadline {
                    // SAFETY: Sleep on the short-lived secondary process thread.
                    unsafe { Sleep(20) };
                    continue;
                }
                return Err(PipeError::Connect(code));
            }
        }
    };
    let guard = OwnedHandle(handle);
    let frame = encode_frame(intent);
    let mut written = 0u32;
    // SAFETY: `guard` owns a connected pipe handle; `frame` stays alive for the call.
    unsafe { WriteFile(guard.0, Some(&frame), Some(&mut written), None) }
        .map_err(|err| PipeError::Write(win32_code(&err)))?;
    Ok(())
}

/// Starts the primary's pipe listener on a dedicated thread.
pub fn spawn_server(core: Arc<CoreHandle>) -> Result<JoinHandle<()>, PipeError> {
    let name = current_pipe_name()?;
    let sid = current_user_sid_string()?;
    std::thread::Builder::new()
        .name(String::from("m41l-ipc"))
        .spawn(move || server_loop(&name, &sid, core))
        .map_err(|_| PipeError::Create(0))
}

fn server_loop(name: &str, sid_string: &str, core: Arc<CoreHandle>) {
    let security = PipeSecurity::new(sid_string);
    let security = match security {
        Ok(security) => security,
        Err(err) => {
            tracing::warn!(target: "mail_ui::ipc", "pipe_security_init_failed={err}");
            return;
        }
    };
    let mut attributes: &SECURITY_ATTRIBUTES = match &security.with_sacl {
        Some((_, attributes)) => attributes,
        None => &security.dacl_only.1,
    };
    let mut sacl_active = security.with_sacl.is_some();

    loop {
        match create_instance(name, attributes) {
            Ok(handle) => {
                serve_client(handle, &core);
                // SAFETY: `handle` is owned by this loop and closed exactly once.
                let _ = unsafe { CloseHandle(handle) };
            }
            Err(PipeError::Create(code))
                if sacl_active
                    && (code == ERROR_ACCESS_DENIED.0 || code == ERROR_PRIVILEGE_NOT_HELD.0) =>
            {
                tracing::warn!(
                    target: "mail_ui::ipc",
                    win32_code = code,
                    "pipe_sacl_create_failed_retrying_dacl_only"
                );
                attributes = &security.dacl_only.1;
                sacl_active = false;
            }
            Err(err) => {
                tracing::warn!(target: "mail_ui::ipc", "pipe_create_failed={err}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn create_instance(name: &str, attributes: &SECURITY_ATTRIBUTES) -> Result<HANDLE, PipeError> {
    let wide = wide_null(name);
    // SAFETY: `wide` is null-terminated and `attributes` outlives the call.
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_FIRST_PIPE_INSTANCE.0 | PIPE_ACCESS_INBOUND.0),
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            MAX_FRAME_BYTES as u32,
            MAX_FRAME_BYTES as u32,
            READ_TIMEOUT.as_millis() as u32,
            Some(attributes as *const SECURITY_ATTRIBUTES),
        )
    };
    if handle.is_invalid() {
        // SAFETY: Read the thread-local error set by the failed `CreateNamedPipeW`.
        let code = unsafe { GetLastError() };
        return Err(PipeError::Create(code.0));
    }
    Ok(handle)
}

fn serve_client(handle: HANDLE, core: &CoreHandle) {
    // SAFETY: `handle` is a fresh pipe instance waiting for one client.
    let connected = unsafe { ConnectNamedPipe(handle, None) };
    if let Err(err) = connected {
        let code = win32_code(&err);
        if code != ERROR_PIPE_CONNECTED.0 {
            tracing::warn!(
                target: "mail_ui::ipc",
                "pipe_connect_failed={code:#010x}"
            );
            return;
        }
    }

    match read_frame(handle) {
        Ok(Some(bytes)) => {
            if let Err(err) = dispatch_frame(core, &bytes) {
                tracing::warn!(target: "mail_ui::ipc", reason = ?err, "pipe_frame_dropped");
            }
        }
        Ok(None) => {}
        Err(err) => tracing::warn!(target: "mail_ui::ipc", "pipe_read_failed={err}"),
    }

    // SAFETY: `handle` is connected to one client; disconnecting only affects that client.
    let _ = unsafe { DisconnectNamedPipe(handle) };
}

fn read_frame(handle: HANDLE) -> Result<Option<Vec<u8>>, PipeError> {
    let deadline = Instant::now() + READ_TIMEOUT;
    loop {
        let mut available = 0u32;
        let mut left = 0u32;
        // SAFETY: `handle` is a valid pipe; both counters are valid stack locals.
        match unsafe { PeekNamedPipe(handle, None, 0, None, Some(&mut available), Some(&mut left)) }
        {
            Ok(()) => {
                if available > 0 {
                    break;
                }
            }
            Err(err) => {
                let code = win32_code(&err);
                if code == ERROR_BROKEN_PIPE.0 || code == 0 {
                    return Ok(None);
                }
                return Err(PipeError::Read(code));
            }
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        // SAFETY: Sleeping the dedicated pipe thread never blocks the UI.
        unsafe { Sleep(20) };
    }

    let mut buffer = vec![0u8; MAX_FRAME_BYTES + 1];
    let mut read = 0u32;
    // SAFETY: `buffer` is writable and sized for the largest accepted frame plus one byte.
    match unsafe { ReadFile(handle, Some(&mut buffer), Some(&mut read), None) } {
        Ok(()) => {
            buffer.truncate(read as usize);
            Ok(Some(buffer))
        }
        Err(err) => {
            let code = win32_code(&err);
            if code == ERROR_MORE_DATA.0 {
                return Ok(Some(vec![0u8; MAX_FRAME_BYTES + 1]));
            }
            if code == ERROR_BROKEN_PIPE.0 {
                return Ok(None);
            }
            Err(PipeError::Read(code))
        }
    }
}

fn current_user_sid_string() -> Result<String, PipeError> {
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{TOKEN_QUERY, TokenUser};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = HANDLE::default();
    // SAFETY: The current-process pseudo handle needs no close; `token` receives an owned handle.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|_| PipeError::SidLookup)?;
    let token_guard = OwnedHandle(token);

    let mut needed = 0u32;
    let first = unsafe {
        windows::Win32::Security::GetTokenInformation(token, TokenUser, None, 0, &mut needed)
    };
    if first.is_ok() || needed == 0 {
        return Err(PipeError::SidLookup);
    }
    let mut buf = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
    // SAFETY: `buf` is 8-byte aligned and at least `needed` bytes long.
    unsafe {
        windows::Win32::Security::GetTokenInformation(
            token_guard.0,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .map_err(|_| PipeError::SidLookup)?;

    // SAFETY: `buf` holds a `TOKEN_USER` whose `User.Sid` points inside `buf`.
    let token_user = unsafe { &*(buf.as_ptr().cast::<windows::Win32::Security::TOKEN_USER>()) };
    let mut raw = windows::core::PWSTR::null();
    // SAFETY: SID is valid for the lifetime of `buf`; `raw` receives a LocalAlloc string.
    unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut raw) }
        .map_err(|_| PipeError::SidLookup)?;
    let _raw_guard = LocalStringGuard(raw);
    let sid = unsafe { raw.to_string() }.map_err(|_| PipeError::SidLookup)?;
    Ok(sid)
}

fn wide_null(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Normalizes a `windows` error sourced from `GetLastError` to its plain Win32 code.
fn win32_code(err: &windows::core::Error) -> u32 {
    err.code().0 as u32 & 0xFFFF
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `OwnedHandle` is the sole owner of this handle.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct LocalStringGuard(windows::core::PWSTR);

impl Drop for LocalStringGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: String allocated by `ConvertSidToStringSidW` and freed exactly once.
            let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0.cast()))) };
        }
    }
}

struct PipeSecurity {
    with_sacl: Option<(PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES)>,
    dacl_only: (PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES),
}

impl PipeSecurity {
    fn new(sid_string: &str) -> Result<Self, PipeError> {
        let dacl_only =
            convert_sddl(&format!("D:P(A;;GA;;;{sid_string})")).map_err(PipeError::Security)?;
        let dacl_only = (dacl_only, security_attributes(dacl_only));
        let with_sacl = format!("D:P(A;;GA;;;{sid_string})S:(ML;;NW;;;ME)");
        let with_sacl = match convert_sddl(&with_sacl) {
            Ok(descriptor) => Some((descriptor, security_attributes(descriptor))),
            Err(code) => {
                tracing::warn!(
                    target: "mail_ui::ipc",
                    win32_code = code,
                    "pipe_sacl_denied_retrying_dacl_only"
                );
                None
            }
        };
        Ok(Self {
            with_sacl,
            dacl_only,
        })
    }
}

fn security_attributes(descriptor: PSECURITY_DESCRIPTOR) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        for descriptor in [
            self.with_sacl.as_ref().map(|(descriptor, _)| *descriptor),
            Some(self.dacl_only.0),
        ]
        .into_iter()
        .flatten()
        {
            if !descriptor.0.is_null() {
                // SAFETY: Descriptor allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
                let _ = unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
            }
        }
    }
}

fn convert_sddl(sddl: &str) -> Result<PSECURITY_DESCRIPTOR, u32> {
    let wide = wide_null(sddl);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `wide` is null-terminated; `descriptor` receives a LocalAlloc security descriptor.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide.as_ptr()),
            windows::Win32::Security::Authorization::SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(|err| win32_code(&err))?;
    Ok(descriptor)
}

#[cfg(test)]
mod tests {
    use super::{
        CONNECT_TIMEOUT, FrameError, LaunchIntent, MAX_FRAME_BYTES, READ_TIMEOUT, encode_frame,
        launch_intent_from_args, parse_frame, pipe_name_for_sid,
    };

    #[test]
    fn connect_retry_window_outlasts_one_server_read() {
        assert!(CONNECT_TIMEOUT > READ_TIMEOUT);
    }

    #[test]
    fn pipe_name_is_deterministic_and_scoped_by_sid_and_session() {
        let sid_a = b"S-1-5-21-1000-2000-3000-1001";
        let sid_b = b"S-1-5-21-1000-2000-3000-1002";
        let a1 = pipe_name_for_sid(sid_a, 3);
        let a2 = pipe_name_for_sid(sid_a, 3);
        assert_eq!(a1, a2);
        assert_ne!(a1, pipe_name_for_sid(sid_b, 3));
        assert_ne!(a1, pipe_name_for_sid(sid_a, 4));
        assert!(a1.starts_with(r"\\.\pipe\dev.m41.mail.ipc."));
    }

    #[test]
    fn frames_round_trip_and_reject_bad_input() {
        let thread_id = mail_core::domain::ThreadId::new_v7();
        let open = LaunchIntent::OpenThread(thread_id.clone());
        assert_eq!(
            parse_frame(&encode_frame(&LaunchIntent::Focus)),
            Ok(LaunchIntent::Focus)
        );
        assert_eq!(parse_frame(&encode_frame(&open)), Ok(open));

        assert_eq!(
            parse_frame(br#"{"type":"focus"}"#),
            Err(FrameError::MissingNewline)
        );
        assert_eq!(parse_frame(b"\n"), Err(FrameError::Empty));
        assert_eq!(parse_frame(b"not json\n"), Err(FrameError::InvalidJson));
        assert_eq!(
            parse_frame(br#"{"type":"unknown"}"#.iter().copied().chain(*b"\n").collect::<Vec<_>>().as_slice()),
            Err(FrameError::UnknownType)
        );
        assert_eq!(
            parse_frame(br#"{"type":"open_thread","thread_id":"nope"}"#.iter().copied().chain(*b"\n").collect::<Vec<_>>().as_slice()),
            Err(FrameError::InvalidThreadId)
        );
        let too_long = vec![b'a'; MAX_FRAME_BYTES + 1];
        assert_eq!(parse_frame(&too_long), Err(FrameError::TooLong));
    }

    #[test]
    fn launch_args_accept_one_thread_id_and_otherwise_focus() {
        let thread_id = mail_core::domain::ThreadId::new_v7();
        assert_eq!(
            launch_intent_from_args(vec![format!("thread_id={}", thread_id.as_str())]),
            LaunchIntent::OpenThread(thread_id)
        );
        assert_eq!(
            launch_intent_from_args(vec![String::from("thread_id=not-a-uuid")]),
            LaunchIntent::Focus
        );
        assert_eq!(launch_intent_from_args(Vec::new()), LaunchIntent::Focus);
    }
}
