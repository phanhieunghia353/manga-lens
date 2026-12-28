//! Operating-system calls that safe Rust cannot make. `manga-lens-core` forbids
//! `unsafe`; the few calls it needs live here, each behind a safe function with
//! the reason for every `unsafe` block next to it.

/// Process ids listening on IPv4 TCP `port`, on any local address.
/// `None` when the system cannot tell (an API failure, a table that keeps
/// growing or is inconsistent). On Windows callers then refuse (fail closed);
/// elsewhere there is no table and they rely on their other checks.
#[cfg(windows)]
#[must_use]
pub fn tcp_listeners(port: u16) -> Option<Vec<u32>> {
    windows_tcp::listeners(port)
}

/// Not implemented outside Windows yet; callers fall back to their other checks.
#[cfg(not(windows))]
#[must_use]
pub const fn tcp_listeners(_port: u16) -> Option<Vec<u32>> {
    None
}

/// Text documents [`shell_open`] may open (`THIRD_PARTY.md`, logs).
const DOCUMENTS: [&str; 3] = ["md", "txt", "log"];

/// What [`shell_open`] accepts: an absolute path to an existing folder, or to an
/// existing text document. Never a program, a link file, a URL or a bare name:
/// "open" on those runs code (a planted `msedge.exe` in the current folder, a
/// `.lnk`, a protocol handler).
fn openable(target: &std::path::Path) -> std::io::Result<()> {
    let refuse = |reason: &str| Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, reason.to_owned()));
    if !target.is_absolute() || !on_a_drive(target) {
        return refuse("only an absolute path on a drive is opened");
    }
    // Checked before following anything: a junction or link could lead to a
    // network share (which would receive the user's credentials) or elsewhere.
    let own = std::fs::symlink_metadata(target)?;
    if reparse_point(&own) {
        return refuse("a link or junction is not opened");
    }
    let metadata = std::fs::metadata(target)?;
    if metadata.is_dir() {
        return Ok(());
    }
    let document = target.extension().and_then(std::ffi::OsStr::to_str).is_some_and(|extension| DOCUMENTS.iter().any(|allowed| extension.eq_ignore_ascii_case(allowed)));
    if metadata.is_file() && document { Ok(()) } else { refuse("only a folder or a text document is opened") }
}

/// On Windows: a path on a drive letter (`C:\\...` or `\\?\\C:\\...`), never a
/// network share, a device or another namespace, and without `.` or `..`
/// components or an alternate data stream (`example.txt:hidden`).
#[cfg(windows)]
fn on_a_drive(path: &std::path::Path) -> bool {
    use std::path::{Component, Prefix};
    let mut components = path.components();
    let drive = matches!(components.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)));
    drive && components.all(|component| match component {
        Component::RootDir => true,
        Component::Normal(name) => !name.to_string_lossy().contains(':'),
        Component::Prefix(_) | Component::CurDir | Component::ParentDir => false,
    })
}

/// Elsewhere: no `.` or `..` components.
#[cfg(not(windows))]
fn on_a_drive(path: &std::path::Path) -> bool {
    path.components().all(|component| !matches!(component, std::path::Component::CurDir | std::path::Component::ParentDir))
}

/// The path itself is a junction or a symbolic link.
#[cfg(windows)]
fn reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// The path itself is a symbolic link.
#[cfg(not(windows))]
fn reparse_point(metadata: &std::fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

/// Opens a folder, or a text document with its usual program, the way
/// Explorer would. Call it from the window's UI thread: the shell may hand the
/// work to extensions that need COM in a single-threaded apartment, which winit
/// 0.30 sets up there (`OleInitialize`, for drag and drop). Elsewhere some
/// handlers may fail; that is an error, not a memory-safety matter. See [`openable`] for what is refused before any system call.
///
/// # Errors
/// [`std::io::ErrorKind::InvalidInput`] for anything but an absolute folder or
/// text document; the path does not exist; the system could not open it.
#[cfg(windows)]
pub fn shell_open(target: &std::path::Path) -> std::io::Result<()> {
    openable(target)?;
    windows_shell::open(target.as_os_str())
}

/// Opens a folder or a text document with the desktop's default handler.
///
/// # Errors
/// As on Windows, or the opener could not be started.
#[cfg(not(windows))]
pub fn shell_open(target: &std::path::Path) -> std::io::Result<()> {
    openable(target)?;
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    std::process::Command::new(opener).arg(target).spawn().map(drop)
}

/// A graphics adapter as the system lists it (software renderers left out).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gpu {
    pub name: String,
    /// Memory of its own (a card's VRAM); small on integrated GPUs.
    pub dedicated: u64,
    /// System memory it may borrow.
    pub shared: u64,
}

/// Encrypts `data` so that only the current Windows account on this machine
/// can decrypt it (DPAPI, user scope: `CryptProtectData` without
/// `CRYPTPROTECT_LOCAL_MACHINE`, never showing a prompt). `entropy` is mixed
/// in: data sealed for another purpose does not open with this one.
///
/// # Errors
/// The system call fails, or this system has no such key store.
#[cfg(windows)]
pub fn protect(data: &[u8], entropy: &[u8]) -> std::io::Result<Vec<u8>> {
    windows_dpapi::protect(data, entropy)
}

/// No key store outside Windows yet: nothing is sealed.
///
/// # Errors
/// Always.
#[cfg(not(windows))]
pub fn protect(_data: &[u8], _entropy: &[u8]) -> std::io::Result<Vec<u8>> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no key store on this system"))
}

/// Decrypts what [`protect`] sealed with the same `entropy`, in the same
/// Windows account.
///
/// # Errors
/// Another account, other entropy, damaged or edited data, or the call fails.
#[cfg(windows)]
pub fn unprotect(sealed: &[u8], entropy: &[u8]) -> std::io::Result<Vec<u8>> {
    windows_dpapi::unprotect(sealed, entropy)
}

/// No key store outside Windows yet.
///
/// # Errors
/// Always.
#[cfg(not(windows))]
pub fn unprotect(_sealed: &[u8], _entropy: &[u8]) -> std::io::Result<Vec<u8>> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no key store on this system"))
}

/// Today's date in this machine's time zone: `(year, month, day)`. The daily
/// token cap of the API mode follows the user's calendar day.
#[cfg(windows)]
#[must_use]
pub fn local_date() -> (u16, u8, u8) {
    windows_machine::local_date()
}

/// Outside Windows: the UTC date (the API mode is not offered there yet).
#[cfg(not(windows))]
#[must_use]
pub fn local_date() -> (u16, u8, u8) {
    let days = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() / 86_400);
    civil_from_days(i64::try_from(days).unwrap_or(0))
}

/// The proleptic Gregorian date of a day count since 1970-01-01
/// (Howard Hinnant's `civil_from_days`).
#[cfg(any(not(windows), test))]
fn civil_from_days(days: i64) -> (u16, u8, u8) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (u16::try_from(year).unwrap_or(0), u8::try_from(month).unwrap_or(1), u8::try_from(day).unwrap_or(1))
}

/// Bytes free for this user on the drive holding `path`; `None` when the
/// system cannot tell.
#[cfg(windows)]
#[must_use]
pub fn disk_free(path: &std::path::Path) -> Option<u64> {
    windows_machine::disk_free(path)
}

/// Not implemented outside Windows yet.
#[cfg(not(windows))]
#[must_use]
pub fn disk_free(_path: &std::path::Path) -> Option<u64> {
    None
}

/// The display language of Windows for this user, as a language id
/// (`0x042A` Vietnamese); its low 10 bits are the primary language.
#[cfg(windows)]
#[must_use]
pub fn ui_language() -> u16 {
    #[expect(unsafe_code, reason = "FFI: GetUserDefaultUILanguage takes nothing and returns a number")]
    // SAFETY: no arguments, no pointers; the call only reads the user's setting.
    unsafe {
        windows::Win32::Globalization::GetUserDefaultUILanguage()
    }
}

/// Not implemented outside Windows yet: 0 is "unknown".
#[cfg(not(windows))]
#[must_use]
pub const fn ui_language() -> u16 {
    0
}

/// Installed memory in bytes (what the computer is sold with, not the part
/// Windows keeps usable); `None` when the system cannot tell.
#[cfg(windows)]
#[must_use]
pub fn memory_total() -> Option<u64> {
    windows_machine::memory_total()
}

/// Not implemented outside Windows yet.
#[cfg(not(windows))]
#[must_use]
pub const fn memory_total() -> Option<u64> {
    None
}

/// The hardware graphics adapters, in the system's order; empty when none can
/// be listed.
#[cfg(windows)]
#[must_use]
pub fn gpus() -> Vec<Gpu> {
    windows_machine::gpus()
}

/// Not implemented outside Windows yet.
#[cfg(not(windows))]
#[must_use]
pub const fn gpus() -> Vec<Gpu> {
    Vec::new()
}

/// NUL-terminated UTF-16 for the `W` functions of Windows.
#[cfg(windows)]
mod windows_text {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    /// `text` with one NUL at the end; `None` when `text` holds a NUL itself,
    /// which Windows would take as the end and silently drop the rest.
    pub(super) fn terminated(text: &OsStr) -> Option<Vec<u16>> {
        let mut wide: Vec<u16> = text.encode_wide().collect();
        if wide.contains(&0) {
            return None;
        }
        wide.push(0);
        Some(wide)
    }
}

#[cfg(windows)]
mod windows_machine {
    use std::path::Path;

    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1};
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::Win32::System::SystemInformation::{GetPhysicallyInstalledSystemMemory, GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows::core::PCWSTR;

    use super::Gpu;

    pub(super) fn disk_free(path: &Path) -> Option<u64> {
        // Windows reads up to the first NUL: a path with one inside would be cut
        // short and answer for another folder, so it is refused.
        let wide = super::windows_text::terminated(path.as_os_str())?;
        let mut free = 0_u64;
        #[expect(unsafe_code, reason = "FFI: GetDiskFreeSpaceExW reads the NUL-terminated path and writes one u64")]
        // SAFETY: `wide` is a NUL-terminated UTF-16 buffer alive for the whole
        // call, and `free` is a valid `u64` out-parameter; the two other
        // out-parameters are documented as optional.
        let result = unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&raw mut free), None, None) };
        result.ok().map(|()| free)
    }

    /// Installed memory, as Settings and the box name it (32 GB); the memory
    /// Windows can use is a little less, so it is only the fallback.
    pub(super) fn memory_total() -> Option<u64> {
        let mut kilobytes = 0_u64;
        #[expect(unsafe_code, reason = "FFI: GetPhysicallyInstalledSystemMemory writes one u64")]
        // SAFETY: `kilobytes` is a valid `u64` out-parameter for the whole call.
        let installed = unsafe { GetPhysicallyInstalledSystemMemory(&raw mut kilobytes) };
        if installed.is_ok() && kilobytes > 0 {
            return kilobytes.checked_mul(1024);
        }
        usable_memory()
    }

    pub fn local_date() -> (u16, u8, u8) {
        #[expect(unsafe_code, reason = "FFI: GetLocalTime takes nothing and returns a struct by value")]
        // SAFETY: no arguments and no pointers; the call only reads the clock.
        let now = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        (now.wYear, u8::try_from(now.wMonth).unwrap_or(1), u8::try_from(now.wDay).unwrap_or(1))
    }

    fn usable_memory() -> Option<u64> {
        let mut status = MEMORYSTATUSEX { dwLength: u32::try_from(size_of::<MEMORYSTATUSEX>()).ok()?, ..MEMORYSTATUSEX::default() };
        #[expect(unsafe_code, reason = "FFI: GlobalMemoryStatusEx fills the struct whose size dwLength gives")]
        // SAFETY: `status` is a valid MEMORYSTATUSEX with `dwLength` set to its
        // size, as the call requires, and lives for the whole call.
        let result = unsafe { GlobalMemoryStatusEx(&raw mut status) };
        result.ok().map(|()| status.ullTotalPhys)
    }

    /// Whether Windows draws on the processor under this adapter's name. The
    /// Microsoft Basic Render Driver stands in for a missing display driver
    /// without the software flag, so it is also known by its fixed ids.
    pub(super) fn draws_in_software(desc: &DXGI_ADAPTER_DESC1) -> bool {
        let flag = u32::try_from(DXGI_ADAPTER_FLAG_SOFTWARE.0).unwrap_or(0);
        desc.Flags & flag != 0 || (desc.VendorId, desc.DeviceId) == (0x1414, 0x8c)
    }

    pub(super) fn gpus() -> Vec<Gpu> {
        #[expect(unsafe_code, reason = "FFI: CreateDXGIFactory1 returns an owned COM interface")]
        // SAFETY: no arguments; the result is a reference-counted interface the
        // `windows` crate releases on drop.
        let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        // The list ends with DXGI_ERROR_NOT_FOUND; a machine has a handful.
        for index in 0..16 {
            #[expect(unsafe_code, reason = "FFI: EnumAdapters1 returns an owned COM interface or an error")]
            // SAFETY: `factory` is a live interface; any index is valid input.
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
                break;
            };
            #[expect(unsafe_code, reason = "FFI: GetDesc1 returns the adapter description by value")]
            // SAFETY: `adapter` is a live interface for the whole call.
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if draws_in_software(&desc) {
                continue;
            }
            let end = desc.Description.iter().position(|unit| *unit == 0).unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(desc.Description.get(..end).unwrap_or_default()).trim().to_owned();
            let bytes = |value: usize| u64::try_from(value).unwrap_or(u64::MAX);
            found.push(Gpu { name, dedicated: bytes(desc.DedicatedVideoMemory), shared: bytes(desc.SharedSystemMemory) });
        }
        found
    }
}

#[cfg(windows)]
mod windows_shell {
    use std::ffi::OsStr;

    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};

    /// `target` has passed `openable`: an absolute, existing folder or text document.
    pub(super) fn open(target: &OsStr) -> std::io::Result<()> {
        // A NUL inside would cut the string and open something else.
        let target = super::windows_text::terminated(target).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "text with a NUL character"))?;
        #[expect(unsafe_code, reason = "FFI: ShellExecuteW only reads the NUL-terminated strings, which live until it returns")]
        // SAFETY: `target` is a NUL-terminated UTF-16 buffer owned by this
        // function for the whole call, and holds no other NUL; the verb is a
        // static literal; parameters and directory are NULL, which the call
        // documents as "none". Nothing is returned to free. Errors come back as
        // a value of 32 or less (read below).
        let result = unsafe { ShellExecuteW(None, w!("open"), PCWSTR(target.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
        // Documented: a value above 32 means success; smaller values are error codes.
        let code = result.0.addr();
        if code > 32 { Ok(()) } else { Err(std::io::Error::other(format!("ShellExecute failed with code {code}"))) }
    }
}

#[cfg(windows)]
mod windows_tcp {
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER};
    use windows::Win32::Networking::WinSock::AF_INET;

    /// Words per `MIB_TCPROW_OWNER_PID`: state, local address, local port,
    /// remote address, remote port, owning pid.
    const ROW: usize = 6;

    /// Room asked for beyond the reported size, so that a table growing
    /// between two calls (a program opening ports on purpose) still fits.
    pub(super) const HEADROOM: u32 = 64 * 24;
    /// The most this reads: some 700 000 listeners. Beyond, the answer is "cannot tell".
    pub(super) const MOST: u32 = 16 * 1024 * 1024;

    /// One call into Windows: fills `buffer`, or says how many bytes it needs.
    /// Returns the status and that size. The size Windows may write is taken
    /// from `buffer` itself here, never from a caller, so no caller of this safe
    /// function can make Windows write past the buffer.
    fn fetch(buffer: &mut [u32]) -> (u32, u32) {
        // A buffer over 4 GiB is offered as 4 GiB: Windows then writes less, never more.
        let mut capacity = buffer.len().checked_mul(4).and_then(|bytes| u32::try_from(bytes).ok()).unwrap_or(u32::MAX);
        // An empty slice would give a dangling pointer: ask for the size alone with NULL.
        let table = (!buffer.is_empty()).then(|| buffer.as_mut_ptr().cast());
        #[expect(unsafe_code, reason = "FFI: GetExtendedTcpTable writes at most `capacity` bytes into `buffer` and updates `capacity`")]
        // SAFETY: `buffer` is a live, 4-byte aligned `u32` slice for the whole
        // call (passed as NULL when empty, with `capacity` 0: a size query), and
        // `capacity` (set just above, from `buffer` alone) is at most its size in
        // bytes, so the call writes inside it; `capacity` is a valid
        // `u32` in/out parameter in bytes. The table class and address family
        // match the documented TCP_TABLE_OWNER_PID_LISTENER layout (a DWORD
        // count, then rows of six DWORDs). The call allocates nothing. NO_ERROR
        // means the table was written; on ERROR_INSUFFICIENT_BUFFER it writes
        // only the size it needs into `capacity`; any other status is an error
        // and the buffer is not read.
        let status = unsafe { GetExtendedTcpTable(table, &raw mut capacity, false, u32::from(AF_INET.0), TCP_TABLE_OWNER_PID_LISTENER, 0) };
        (status, capacity)
    }

    /// The listener table as `u32` words: `[count, row, row, …]`. A `u32`
    /// buffer gives the 4-byte alignment the table needs; it is then read as
    /// plain words, never cast to a struct. `fetch` is the system call (a
    /// stand-in in tests): asked again with the size it reports plus headroom,
    /// at most eight times and never past [`MOST`].
    pub(super) fn table(mut fetch: impl FnMut(&mut [u32]) -> (u32, u32)) -> Option<Vec<u32>> {
        let mut size = 0_u32;
        for _ in 0..8 {
            if size > MOST {
                return None;
            }
            let words = usize::try_from(size).ok()?.div_ceil(4).max(1);
            let mut buffer = vec![0_u32; words];
            let (status, needed) = fetch(&mut buffer);
            if status == NO_ERROR.0 {
                return Some(buffer);
            }
            if status != ERROR_INSUFFICIENT_BUFFER.0 {
                return None;
            }
            // Too small (the first call asks for the size): try again with the size
            // it asked for and room to grow.
            size = needed.saturating_add(HEADROOM);
        }
        None
    }

    pub(super) fn listeners(port: u16) -> Option<Vec<u32>> {
        parse(&table(fetch)?, port)
    }

    /// The owners of `port` in a table read by [`table`]; `None` when the table
    /// announces more rows than it holds.
    pub(super) fn parse(words: &[u32], port: u16) -> Option<Vec<u32>> {
        let (count, rows) = words.split_first()?;
        let count = usize::try_from(*count).ok()?;
        let (rows, _) = rows.as_chunks::<ROW>();
        // More rows announced than written: not a table to trust.
        if count > rows.len() {
            return None;
        }
        let owners = rows
            .iter()
            .take(count)
            .filter_map(|&[_state, _address, local_port, _remote, _remote_port, pid]| {
                // Port: network byte order in the low 16 bits (documented).
                let local_port = u16::from_be(u16::try_from(local_port & 0xFFFF).ok()?);
                (local_port == port).then_some(pid)
            })
            .collect();
        Some(owners)
    }
}

#[cfg(windows)]
mod windows_dpapi {
    use std::io;

    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData};
    use windows::core::PCWSTR;

    /// A real byte for empty data: `CryptProtectData` refuses a NULL pointer even
    /// with length 0 ("The parameter is incorrect", measured), and the dangling
    /// pointer Rust gives an empty slice is not one to hand to another program.
    static NOTHING: u8 = 0;

    /// A blob that points at `bytes`; the calls below only read it.
    fn blob(bytes: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
        let length = u32::try_from(bytes.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "data larger than 4 GiB"))?;
        let data = if bytes.is_empty() { std::ptr::from_ref(&NOTHING) } else { bytes.as_ptr() };
        Ok(CRYPT_INTEGER_BLOB { cbData: length, pbData: data.cast_mut() })
    }

    /// Copies what a successful call returned, wipes the system's buffer (it
    /// may hold a secret) and frees it, exactly once.
    fn take(out: CRYPT_INTEGER_BLOB) -> io::Result<Vec<u8>> {
        if out.pbData.is_null() {
            // Nothing was allocated: only an empty result may look like this.
            return if out.cbData == 0 { Ok(Vec::new()) } else { Err(io::Error::other("the system returned a size without a buffer")) };
        }
        // A slice may not be longer than isize::MAX bytes.
        let length = usize::try_from(out.cbData).ok().filter(|length| isize::try_from(*length).is_ok());
        let copy = length.map(|length| {
            #[expect(unsafe_code, reason = "FFI: the buffer the system allocated for the result")]
            // SAFETY: after a successful call `pbData` points at one LocalAlloc
            // buffer of `cbData` initialized bytes (checked non-NULL above, and
            // `length` fits a slice), owned by this process until LocalFree
            // below. Nothing else refers to it, and the slice ends before the free.
            let buffer = unsafe { std::slice::from_raw_parts_mut(out.pbData, length) };
            let copy = buffer.to_vec();
            buffer.fill(0);
            // The free below is an opaque call that receives the pointer, so the
            // wipe cannot be dropped as a dead store; this also says it is used.
            std::hint::black_box(&buffer);
            copy
        });
        #[expect(unsafe_code, reason = "FFI: LocalFree of the buffer the system allocated")]
        // SAFETY: `pbData` came from the successful system call, is not used
        // after this line and is freed only here. LocalFree returns NULL on
        // success and the same handle on failure.
        let left = unsafe { LocalFree(Some(HLOCAL(out.pbData.cast()))) };
        // A failed free (it returns the handle instead of NULL) only leaks an
        // already wiped buffer: the result is still good, and refusing it would
        // make callers delete a saved key. This crate has nowhere to log it.
        let _leaked = !left.0.is_null();
        copy.ok_or_else(|| io::Error::other("result too large"))
    }

    pub fn protect(data: &[u8], entropy: &[u8]) -> io::Result<Vec<u8>> {
        let (input, extra) = (blob(data)?, blob(entropy)?);
        let extra = (extra.cbData > 0).then_some(extra);
        let mut out = CRYPT_INTEGER_BLOB::default();
        #[expect(unsafe_code, reason = "FFI: CryptProtectData reads two blobs and writes one")]
        // SAFETY: `input` and `extra` point at slices alive for the whole call
        // (an empty one points at the static NOTHING with length 0; no entropy is
        // passed as absent), which only reads
        // them; `out` is a valid out-parameter that the call fills only on
        // success, with a LocalAlloc buffer that `take` frees. Description,
        // reserved and prompt are NULL; CRYPTPROTECT_UI_FORBIDDEN means no dialog
        // and no CRYPTPROTECT_LOCAL_MACHINE means this account's key only.
        // Failure is the returned error; `out` is then not read.
        let result = unsafe { CryptProtectData(&raw const input, PCWSTR::null(), extra.as_ref().map(std::ptr::from_ref), None, None, CRYPTPROTECT_UI_FORBIDDEN, &raw mut out) };
        result.map_err(|error| io::Error::other(error.message()))?;
        take(out)
    }

    /// Note: DPAPI also opens blobs sealed for the whole machine
    /// (`CRYPTPROTECT_LOCAL_MACHINE`), which any account on the machine can make.
    pub fn unprotect(sealed: &[u8], entropy: &[u8]) -> io::Result<Vec<u8>> {
        let (input, extra) = (blob(sealed)?, blob(entropy)?);
        let extra = (extra.cbData > 0).then_some(extra);
        let mut out = CRYPT_INTEGER_BLOB::default();
        #[expect(unsafe_code, reason = "FFI: CryptUnprotectData reads two blobs and writes one")]
        // SAFETY: as in `protect`. No description is asked for (it would be a
        // second buffer to free); a blob that wants a prompt fails instead of
        // showing one. Failure is the returned error; `out` is then not read.
        let result = unsafe { CryptUnprotectData(&raw const input, None, extra.as_ref().map(std::ptr::from_ref), None, None, CRYPTPROTECT_UI_FORBIDDEN, &raw mut out) };
        result.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.message()))?;
        take(out)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn reads_this_machine() {
        let folder = std::env::temp_dir();
        assert!(super::disk_free(&folder).unwrap() > 0);
        assert!(super::memory_total().unwrap() > 512 * 1024 * 1024);
        // Software renderers are left out; names are never empty.
        assert!(super::gpus().iter().all(|gpu| !gpu.name.is_empty() && !gpu.name.contains("Basic Render")));
    }

    #[cfg(windows)]
    #[test]
    fn the_basic_render_driver_is_no_gpu_with_or_without_its_flag() {
        let software = |vendor, device, flags| {
            super::windows_machine::draws_in_software(&windows::Win32::Graphics::Dxgi::DXGI_ADAPTER_DESC1 { VendorId: vendor, DeviceId: device, Flags: flags, ..Default::default() })
        };
        assert!(software(0x1414, 0x8c, 2));
        assert!(software(0x1414, 0x8c, 0), "it stands in for a missing display driver");
        assert!(software(0x8086, 0x7d51, 2), "any adapter with the flag");
        assert!(!software(0x8086, 0x7d51, 0));
        assert!(!software(0x10de, 0x8c, 0), "another maker's device of the same number");
        assert!(!software(0x1414, 0x8d, 0), "another adapter of Microsoft");
    }

    #[test]
    fn the_calendar_date_of_a_day_count() {
        assert_eq!(super::civil_from_days(0), (1970, 1, 1));
        assert_eq!(super::civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(super::civil_from_days(20_785), (2026, 11, 28));
        assert_eq!(super::civil_from_days(10_957), (2000, 1, 1));
    }

    #[cfg(windows)]
    #[test]
    fn today_is_a_real_date() {
        let (year, month, day) = super::local_date();
        assert!((2024..2200).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day), "{year}-{month}-{day}");
    }

    #[cfg(windows)]
    #[test]
    fn sealed_data_opens_only_with_its_entropy_and_unchanged() {
        let secret = b"3138bb9bc78df27c473ecfd1410f7bd45ebac1f59cf3ff9cfe4db77aab7aedd3";
        let sealed = super::protect(secret, b"purpose").unwrap();
        assert!(!sealed.windows(secret.len()).any(|window| window == secret), "not in the clear");
        assert_eq!(super::unprotect(&sealed, b"purpose").unwrap(), secret);
        assert!(super::unprotect(&sealed, b"another purpose").is_err());
        let mut edited = sealed.clone();
        let last = edited.len() - 1;
        edited[last] ^= 1;
        assert!(super::unprotect(&edited, b"purpose").is_err());
        assert!(super::unprotect(b"not sealed", b"purpose").is_err());
        assert_eq!(super::unprotect(&super::protect(b"", b"purpose").unwrap(), b"purpose").unwrap(), b"");
    }

    /// Private bytes of this process, as Windows counts them (for leak checks;
    /// read through PowerShell so the tests add no `unsafe`).
    #[cfg(windows)]
    fn private_bytes() -> u64 {
        let script = format!("(Get-Process -Id {}).PrivateMemorySize64", std::process::id());
        let output = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).output().unwrap();
        String::from_utf8(output.stdout).unwrap().trim().parse().unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_round_trips_every_size_and_any_entropy() {
        for size in [0_usize, 1, 15, 16, 17, 255, 4096, 1 << 20] {
            let data: Vec<u8> = (0..size).map(|index| u8::try_from(index % 251).unwrap()).collect();
            for entropy in [&b""[..], b"x", &[0_u8; 64][..]] {
                let sealed = super::protect(&data, entropy).unwrap();
                assert_eq!(super::unprotect(&sealed, entropy).unwrap(), data, "size {size}");
            }
        }
        let sealed = super::protect(b"secret", b"").unwrap();
        assert!(super::unprotect(&sealed, b"\0").is_err());
    }

    /// An attacker edits the sealed file: cut at every length, one bit flipped at
    /// every position, random bytes of many sizes. Every one is refused or opens
    /// to the very same data, and nothing panics.
    #[cfg(windows)]
    #[test]
    fn dpapi_refuses_cut_flipped_and_forged_blobs() {
        let secret = b"sk-test-0123456789abcdef";
        let sealed = super::protect(secret, b"purpose").unwrap();
        for length in 0..sealed.len() {
            assert!(super::unprotect(sealed.get(..length).unwrap(), b"purpose").is_err(), "cut at {length}");
        }
        let mut opened_after_flip = 0_u32;
        for index in 0..sealed.len() {
            for bit in [0x01_u8, 0x80] {
                let mut flipped = sealed.clone();
                *flipped.get_mut(index).unwrap() ^= bit;
                // A flip in a field DPAPI does not check may still open; it must then give the same data.
                if let Ok(opened) = super::unprotect(&flipped, b"purpose") {
                    assert_eq!(opened, secret, "flip at {index} opened to other data");
                    opened_after_flip += 1;
                }
            }
        }
        println!("flips that still opened to the same data: {opened_after_flip}");
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        for size in [1_usize, 16, 64, 200, 4096, 1 << 20] {
            let forged: Vec<u8> = (0..size)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state.to_le_bytes()[0]
                })
                .collect();
            assert!(super::unprotect(&forged, b"purpose").is_err(), "{size} random bytes");
        }
        let mut forged = sealed.clone();
        forged.truncate(sealed.len() / 2);
        forged.extend(std::iter::repeat_n(0xAA, 4096));
        assert!(super::unprotect(&forged, b"purpose").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_works_from_many_threads_at_once() {
        let threads: Vec<_> = (0..8_u8)
            .map(|thread| {
                std::thread::spawn(move || {
                    for round in 0..200_u32 {
                        let data = format!("thread {thread} round {round}");
                        let sealed = super::protect(data.as_bytes(), &[thread]).unwrap();
                        assert_eq!(super::unprotect(&sealed, &[thread]).unwrap(), data.as_bytes());
                        assert!(super::unprotect(&sealed, &[thread.wrapping_add(1)]).is_err());
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
    }

    /// Every call frees the buffer Windows allocated (`LocalFree`), on success and
    /// on failure: 60 000 calls must not grow the process.
    #[cfg(windows)]
    #[test]
    fn dpapi_does_not_leak() {
        let data = [7_u8; 300];
        let cycle = || {
            let sealed = super::protect(&data, b"leak").unwrap();
            assert_eq!(super::unprotect(&sealed, b"leak").unwrap().len(), data.len());
            assert!(super::unprotect(&sealed, b"other").is_err());
        };
        for _ in 0..2_000 {
            cycle();
        }
        let before = private_bytes();
        for _ in 0..20_000 {
            cycle();
        }
        let grown = private_bytes().saturating_sub(before);
        // Not freeing the output buffer alone (over 500 bytes a call) would add over 10 MB.
        assert!(grown < 2 * 1024 * 1024, "grew {grown} bytes");
    }

    #[cfg(windows)]
    #[test]
    fn paths_with_a_nul_or_impossible_paths_give_no_answer() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let temp = std::env::temp_dir();
        assert!(super::disk_free(&temp).is_some());
        let mut wide: Vec<u16> = temp.as_os_str().encode_wide().collect();
        wide.extend([0, u16::from(b'x')]);
        // Cut at the NUL this would read the temp folder's drive: refused instead.
        assert_eq!(super::disk_free(std::path::Path::new(&std::ffi::OsString::from_wide(&wide))), None);
        let long = format!("C:\\{}", "a\\".repeat(20_000));
        assert_eq!(super::disk_free(std::path::Path::new(&long)), None);
        // A drive that does not exist (no network lookup, unlike a UNC path).
        assert_eq!(super::disk_free(std::path::Path::new(r"Q:\no\such\drive\here")), None);
        // An unpaired surrogate is passed on as it is; it must not panic.
        let odd = std::ffi::OsString::from_wide(&[u16::from(b'C'), u16::from(b':'), 0xD800]);
        assert!(super::disk_free(std::path::Path::new(&odd)).is_none_or(|free| free > 0));
    }

    /// Only refusals are tried here: a real open would show a window. Each one
    /// is refused before any system call.
    #[cfg(windows)]
    #[test]
    fn shell_open_refuses_programs_links_names_and_odd_paths() {
        use std::os::windows::ffi::OsStringExt;
        let folder = std::env::temp_dir().join(format!("manga-lens-sys-open-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let planted = folder.join("msedge.exe");
        std::fs::write(&planted, b"MZ not a program").unwrap();
        let script = folder.join("run.bat");
        std::fs::write(&script, b"@echo pwned").unwrap();
        let link = folder.join("open.lnk");
        std::fs::write(&link, b"not a link").unwrap();
        let notes = folder.join("notes.md");
        std::fs::write(&notes, b"# notes").unwrap();
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("whoami.exe");
        let mut with_nul: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(notes.as_os_str()).collect();
        with_nul.extend([0, u16::from(b'x')]);
        let with_nul = std::path::PathBuf::from(std::ffi::OsString::from_wide(&with_nul));
        let invalid = [
            std::path::PathBuf::new(),
            "msedge.exe".into(),
            "dist".into(),
            "https://example.com/".into(),
            "search-ms:query=x".into(),
            planted,
            script,
            link,
            system,
        ];
        for target in &invalid {
            let error = super::shell_open(target).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{target:?}");
        }
        // Gone, or cut at a NUL: refused, never opened under another name.
        assert!(super::shell_open(&folder.join("missing.md")).is_err());
        assert!(super::shell_open(&with_nul).is_err());
        // What may be opened, checked without opening it.
        assert!(super::openable(&folder).is_ok() && super::openable(&notes).is_ok());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// A large table (300 listeners of this process) read from 8 threads at once:
    /// every one is found. That the reader copes with growth between two calls
    /// is proven with forged answers (`the_table_reader_retries_...`).
    #[cfg(windows)]
    #[test]
    fn a_large_table_is_read_from_many_threads() {
        let listeners: Vec<_> = (0..300).map(|_| std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap()).collect();
        let ports: Vec<u16> = listeners.iter().map(|listener| listener.local_addr().unwrap().port()).collect();
        let readers: Vec<_> = (0..8)
            .map(|reader| {
                let ports = ports.clone();
                std::thread::spawn(move || {
                    for port in ports.iter().skip(reader).step_by(8) {
                        assert_eq!(super::tcp_listeners(*port).unwrap(), [std::process::id()], "port {port}");
                    }
                })
            })
            .collect();
        for reader in readers {
            reader.join().unwrap();
        }
        assert!(super::tcp_listeners(0).is_some());
        drop(listeners);
    }

    #[cfg(windows)]
    #[test]
    fn machine_facts_agree_across_threads_and_do_not_leak() {
        let expected = (super::ui_language(), super::memory_total(), super::gpus());
        let threads: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(|| (0..20).map(|_| (super::ui_language(), super::memory_total(), super::gpus())).collect::<Vec<_>>()))
            .collect();
        for thread in threads {
            assert!(thread.join().unwrap().iter().all(|seen| *seen == expected));
        }
        let before = private_bytes();
        for _ in 0..300 {
            drop(super::gpus());
            assert!(super::local_date().0 >= 2024);
        }
        let grown = private_bytes().saturating_sub(before);
        assert!(grown < 4 * 1024 * 1024, "grew {grown} bytes");
    }

    /// The NUL check itself, not through a caller that may refuse earlier.
    #[cfg(windows)]
    #[test]
    fn a_nul_inside_text_is_refused_before_windows_sees_it() {
        use std::os::windows::ffi::OsStringExt;
        assert_eq!(super::windows_text::terminated(std::ffi::OsStr::new("C:\\x")), Some(vec![u16::from(b'C'), u16::from(b':'), u16::from(b'\\'), u16::from(b'x'), 0]));
        assert_eq!(super::windows_text::terminated(std::ffi::OsStr::new("")), Some(vec![0]));
        let cut = std::ffi::OsString::from_wide(&[u16::from(b'C'), 0, u16::from(b'x')]);
        assert_eq!(super::windows_text::terminated(&cut), None);
        assert_eq!(super::windows_text::terminated(&std::ffi::OsString::from_wide(&[0])), None);
    }

    /// Forged tables: rows announced but not written, a header alone, and the
    /// port bytes in network order with other bits set above them.
    #[cfg(windows)]
    #[test]
    fn a_table_that_announces_more_rows_than_it_holds_is_refused() {
        let port: u16 = 8767;
        let wire = u32::from(port.to_be()) | 0xABCD_0000;
        let row = |pid: u32| [2, 0x0100_007F, wire, 0, 0, pid];
        let table = |count: u32, rows: &[[u32; 6]]| std::iter::once(count).chain(rows.iter().flatten().copied()).collect::<Vec<u32>>();
        assert_eq!(super::windows_tcp::parse(&table(2, &[row(10), row(11)]), port), Some(vec![10, 11]));
        assert_eq!(super::windows_tcp::parse(&table(1, &[row(10), row(11)]), port), Some(vec![10]), "zeroed headroom rows after the count are ignored");
        assert_eq!(super::windows_tcp::parse(&table(3, &[row(10), row(11)]), port), None);
        assert_eq!(super::windows_tcp::parse(&table(u32::MAX, &[row(10)]), port), None);
        assert_eq!(super::windows_tcp::parse(&table(0, &[]), port), Some(vec![]));
        assert_eq!(super::windows_tcp::parse(&[], port), None);
        assert_eq!(super::windows_tcp::parse(&table(1, &[row(10)]), port.wrapping_add(1)), Some(vec![]));
    }

    /// A table that grows on every call (another program opening ports on
    /// purpose), one that settles, a fetch that fails, and one past the cap:
    /// the reader asks again with headroom, a bounded number of times, and
    /// never hands back a buffer Windows did not fill.
    #[cfg(windows)]
    #[test]
    fn the_table_reader_retries_with_headroom_and_gives_up_safely() {
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
        use super::windows_tcp::{HEADROOM, MOST, table};
        // Grows by 700 bytes between two calls: only the headroom makes the
        // second ask fit (without it, it would never catch up).
        const { assert!(HEADROOM > 700) };
        let mut calls = 0;
        let mut needed = 1000_u32;
        let read = table(|buffer| {
            calls += 1;
            let offered = u32::try_from(buffer.len() * 4).unwrap();
            if offered < needed {
                let asked = needed;
                needed += 700;
                return (ERROR_INSUFFICIENT_BUFFER.0, asked);
            }
            if let Some(first) = buffer.first_mut() {
                *first = 0;
            }
            (NO_ERROR.0, offered)
        });
        assert!(read.is_some() && calls == 2, "{calls} calls");
        // Grows faster than the headroom forever: eight tries, then "cannot tell".
        let mut calls = 0;
        let mut needed = 1000_u32;
        let read = table(|_| {
            calls += 1;
            needed += 2 * HEADROOM;
            (ERROR_INSUFFICIENT_BUFFER.0, needed)
        });
        assert!(read.is_none() && calls == 8, "{calls} calls");
        // Any other status: nothing read.
        assert!(table(|_| (ERROR_ACCESS_DENIED.0, 0)).is_none());
        // Past the cap: refused before allocating it.
        let mut largest = 0;
        let read = table(|buffer| {
            largest = largest.max(buffer.len());
            (ERROR_INSUFFICIENT_BUFFER.0, MOST + 1)
        });
        assert!(read.is_none() && largest <= 1, "allocated {largest} words");
    }

    /// The table really grows while it is read: one thread keeps opening
    /// listeners while eight threads look up every port opened so far.
    #[cfg(windows)]
    #[test]
    fn the_listener_table_is_read_while_it_grows() {
        let opened = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (opened, done) = (std::sync::Arc::clone(&opened), std::sync::Arc::clone(&done));
            std::thread::spawn(move || {
                let mut listeners = Vec::new();
                for _ in 0..400 {
                    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
                    opened.lock().unwrap().push(listener.local_addr().unwrap().port());
                    listeners.push(listener);
                }
                done.store(true, std::sync::atomic::Ordering::Release);
                listeners
            })
        };
        let readers: Vec<_> = (0..8)
            .map(|_| {
                let (opened, done) = (std::sync::Arc::clone(&opened), std::sync::Arc::clone(&done));
                std::thread::spawn(move || {
                    let mut looked = 0;
                    while !done.load(std::sync::atomic::Ordering::Acquire) || looked < 50 {
                        let port = opened.lock().unwrap().last().copied();
                        if let Some(port) = port {
                            assert_eq!(super::tcp_listeners(port).unwrap(), [std::process::id()], "port {port}");
                            looked += 1;
                        }
                    }
                })
            })
            .collect();
        for reader in readers {
            reader.join().unwrap();
        }
        drop(writer.join().unwrap());
    }

    /// What `shell_open` refuses before touching the path: other namespaces,
    /// `..`, streams, and a junction (which could lead to a network share).
    #[cfg(windows)]
    #[test]
    fn only_plain_drive_paths_without_links_are_opened() {
        for path in ["\\\\?\\C:\\..", "\\\\server\\share\\notes.md", "\\\\?\\UNC\\server\\share", "\\\\.\\pipe\\notes.txt", "\\\\?\\GLOBALROOT\\x", "C:\\a\\..\\b", "C:\\a\\notes.md:hidden"] {
            assert!(!super::on_a_drive(std::path::Path::new(path)), "{path}");
            assert_eq!(super::shell_open(std::path::Path::new(path)).unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{path}");
        }
        assert!(super::on_a_drive(std::path::Path::new("C:\\Example\\Manga Lens\\dist")));
        assert!(super::on_a_drive(std::path::Path::new("\\\\?\\C:\\Example\\x")));
        let folder = std::env::temp_dir().join(format!("manga-lens-sys-junction-{}", std::process::id()));
        let target = folder.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let junction = folder.join("chromium");
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&junction).arg(&target).output().unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stdout));
        assert_eq!(super::shell_open(&junction).unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
        assert!(super::openable(&target).is_ok());
        std::fs::remove_dir(&junction).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn finds_this_process_on_its_own_port() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let owners = super::tcp_listeners(port).unwrap();
        assert_eq!(owners, [std::process::id()]);
        drop(listener);
        assert_eq!(super::tcp_listeners(port).unwrap(), Vec::<u32>::new());
    }
}
