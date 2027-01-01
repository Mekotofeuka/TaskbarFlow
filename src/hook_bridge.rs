use crate::config::{RgbaColor, TaskbarStyleMode};
use crate::win32_api;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use windows::Win32::Foundation::{
    CloseHandle, FreeLibrary, HANDLE, HLOCAL, HMODULE, HWND, LPARAM, LRESULT, LocalFree, WPARAM,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowThreadProcessId, HHOOK, HOOKPROC, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_CALLWNDPROC, WM_NULL,
};
use windows::core::PCWSTR;

const POLICY_MAGIC: u32 = 0x5446_5032; // "TFP2"
const POLICY_VERSION: u32 = 2;
const MAX_TASKBAR_POLICIES: usize = 16;
const MAPPING_NAME: PCWSTR = windows::core::w!("Local\\TaskbarFlow_Policy_v2");
const HOOK_DLL_NAME: &str = "TaskbarFlowHook.dll";

const HOOK_STATE_ACTIVE: u32 = 1;
const HOOK_STATE_CONFLICT: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PolicyEntry {
    hwnd: u64,
    active: u32,
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PolicySlot {
    count: u32,
    _pad: u32,
    entries: [PolicyEntry; MAX_TASKBAR_POLICIES],
}

impl Default for PolicySlot {
    fn default() -> Self {
        Self {
            count: 0,
            _pad: 0,
            entries: [PolicyEntry::default(); MAX_TASKBAR_POLICIES],
        }
    }
}

#[repr(C)]
struct SharedPolicyTable {
    magic: u32,
    version: u32,
    table_size: u32,
    enabled: AtomicU32,
    daemon_pid: AtomicU32,
    active_idx: AtomicU32,
    heartbeat_tick: AtomicU64,
    hook_state: AtomicU32,
    hook_explorer_pid: AtomicU32,
    override_count: AtomicU64,
    slots: [PolicySlot; 2],
}

pub struct TaskbarPolicySpec {
    pub hwnd: HWND,
    pub mode: TaskbarStyleMode,
    pub color: RgbaColor,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HookDiagnostics {
    pub status: &'static str,
    pub override_count: u64,
}

/// Manages double-buffered shared policy memory and the pinned `TaskbarFlowHook.dll` injected into
/// `explorer.exe` via `SetWindowsHookExW(WH_CALLWNDPROC)` so Explorer's Start/Focus resets
/// of `SetWindowCompositionAttribute` are intercepted synchronously with 0 frames of flicker.
pub struct HookBridge {
    mapping: HANDLE,
    view: *mut SharedPolicyTable,
    dll_module: HMODULE,
    hook_proc: HOOKPROC,
    /// Keyed by `(explorer_pid, taskbar_tid)` so recycled TIDs after Explorer restart never collide.
    hooks: HashMap<(u32, u32), (HHOOK, HWND)>,
}

impl HookBridge {
    pub fn new() -> Self {
        let (mapping, view) = create_shared_table();
        let (dll_module, hook_proc) = load_hook_dll();
        Self {
            mapping,
            view,
            dll_module,
            hook_proc,
            hooks: HashMap::new(),
        }
    }

    pub fn is_hook_loaded(&self) -> bool {
        !self.view.is_null() && !self.dll_module.is_invalid() && self.hook_proc.is_some()
    }

    /// Refreshes the liveness heartbeat read lock-free by the Explorer hook DLL.
    pub fn pulse_heartbeat(&self) {
        if self.view.is_null() {
            return;
        }
        // SAFETY: `self.view` is valid for the lifetime of `HookBridge`; GetTickCount64 is always safe.
        let now = unsafe { GetTickCount64() };
        let table = unsafe { &*self.view };
        table.heartbeat_tick.store(now, Ordering::Release);
    }

    /// Reads real-time diagnostics reported by the pinned hook inside `explorer.exe`.
    pub fn diagnostics(&self) -> HookDiagnostics {
        if !self.is_hook_loaded() {
            return HookDiagnostics {
                status: "unavailable",
                override_count: 0,
            };
        }
        // SAFETY: `self.view` is a valid shared memory view.
        let table = unsafe { &*self.view };
        let state = table.hook_state.load(Ordering::Acquire);
        let overrides = table.override_count.load(Ordering::Relaxed);
        let status = match state {
            HOOK_STATE_ACTIVE => "active",
            HOOK_STATE_CONFLICT => "conflict",
            _ => "attaching",
        };
        HookDiagnostics {
            status,
            override_count: overrides,
        }
    }

    /// Writes the current taskbar policies into the inactive double-buffer slot and flips atomically.
    pub fn publish_policies(&mut self, specs: &[TaskbarPolicySpec]) {
        if self.view.is_null() {
            return;
        }
        // SAFETY: `self.view` is a valid RW mapping owned by this daemon.
        let table = unsafe { &mut *self.view };
        let cur = (table.active_idx.load(Ordering::Relaxed) & 1) as usize;
        let next = cur ^ 1;
        let slot = &mut table.slots[next];

        let n = specs.len().min(MAX_TASKBAR_POLICIES);
        let mut any_active = false;
        for (i, spec) in specs.iter().take(n).enumerate() {
            let active = spec.mode != TaskbarStyleMode::Default;
            if active {
                any_active = true;
            }
            let (state, flags, grad) = if active {
                let effective = if spec.mode == TaskbarStyleMode::LiquidGlass {
                    (TaskbarStyleMode::Transparent, RgbaColor::default())
                } else {
                    (spec.mode, spec.color)
                };
                win32_api::compute_accent_policy(effective.0, effective.1)
            } else {
                (0, 0, 0)
            };
            let entry = PolicyEntry {
                hwnd: win32_api::hwnd_to_u64(spec.hwnd),
                active: u32::from(active),
                accent_state: state,
                accent_flags: flags,
                gradient_color: grad,
                animation_id: 0,
                _pad: 0,
            };
            // SAFETY: Volatile write prevents compiler tearing across shared memory.
            unsafe {
                std::ptr::write_volatile(&mut slot.entries[i], entry);
            }
        }
        // SAFETY: Volatile write to inactive slot count before atomic index flip.
        unsafe {
            std::ptr::write_volatile(&mut slot.count, n as u32);
        }

        // SAFETY: GetTickCount64 reads KUSER_SHARED_DATA.
        let now = unsafe { GetTickCount64() };
        table.heartbeat_tick.store(now, Ordering::Release);
        table.active_idx.store(next as u32, Ordering::Release);
        table
            .enabled
            .store(u32::from(any_active), Ordering::Release);
    }

    /// Disables all policy overrides immediately so Explorer can freely restore default styles.
    pub fn clear_policies(&mut self) {
        if !self.view.is_null() {
            // SAFETY: Valid shared memory view.
            let table = unsafe { &*self.view };
            table.enabled.store(0, Ordering::Release);
        }
        self.publish_policies(&[]);
    }

    /// Ensures every live taskbar `(pid, tid)` in `explorer.exe` has our hook installed.
    pub fn ensure_attached(&mut self, tray_hwnds: &[HWND]) {
        if !self.is_hook_loaded() {
            return;
        }
        let mut live_keys = Vec::with_capacity(tray_hwnds.len());
        for &hwnd in tray_hwnds {
            if !win32_api::is_valid_window(hwnd) {
                continue;
            }
            let mut pid = 0u32;
            // SAFETY: Standard Win32 query for owning thread and process ID.
            let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            if tid == 0 || pid == 0 {
                continue;
            }
            let key = (pid, tid);
            live_keys.push(key);
            if !self.hooks.contains_key(&key) {
                // SAFETY: `self.dll_module` and `self.hook_proc` are valid; tid belongs to explorer.exe.
                let h = unsafe {
                    SetWindowsHookExW(
                        WH_CALLWNDPROC,
                        self.hook_proc,
                        Some(self.dll_module.into()),
                        tid,
                    )
                };
                if let Ok(hhook) = h
                    && !hhook.is_invalid()
                {
                    self.hooks.insert(key, (hhook, hwnd));
                    // Wake Explorer's message loop so TaskbarFlowHook.dll loads & installs immediately.
                    ping_window(hwnd);
                    crate::flyouts::tray_overflow::resync_native_overflow_cloak();
                }
            }
        }

        // Prune hooks for threads/processes that no longer own any taskbar.
        self.hooks.retain(|key, (hhook, _)| {
            if live_keys.contains(key) {
                true
            } else {
                // SAFETY: Unhooks stale HHOOK.
                unsafe {
                    let _ = UnhookWindowsHookEx(*hhook);
                }
                false
            }
        });
    }

    pub fn detach_all(&mut self) {
        self.clear_policies();
        let hooks: Vec<HHOOK> = self.hooks.drain().map(|(_, (h, _))| h).collect();
        for hhook in hooks {
            // SAFETY: Removes WH_CALLWNDPROC hook; pinned DLL remains a safe zero-cost pass-through.
            unsafe {
                let _ = UnhookWindowsHookEx(hhook);
            }
        }
    }
}

impl Drop for HookBridge {
    fn drop(&mut self) {
        self.detach_all();
        if !self.dll_module.is_invalid() {
            // SAFETY: Matches LoadLibraryW in load_hook_dll.
            unsafe {
                let _ = FreeLibrary(self.dll_module);
            }
            self.dll_module = HMODULE::default();
        }
        if !self.view.is_null() {
            // SAFETY: Matches MapViewOfFile in create_shared_table.
            unsafe {
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.view.cast::<c_void>(),
                });
            }
            self.view = std::ptr::null_mut();
        }
        if !self.mapping.is_invalid() {
            // SAFETY: Matches CreateFileMappingW in create_shared_table.
            unsafe {
                let _ = CloseHandle(self.mapping);
            }
            self.mapping = HANDLE::default();
        }
    }
}

fn ping_window(hwnd: HWND) {
    let mut res = 0usize;
    // SAFETY: Non-blocking bounded ping to trigger WH_CALLWNDPROC load in Explorer.
    unsafe {
        let _ = SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            250,
            Some(&mut res),
        );
    }
}

fn create_shared_table() -> (HANDLE, *mut SharedPolicyTable) {
    let size = std::mem::size_of::<SharedPolicyTable>() as u32;
    // Allow same-session interactive user (medium IL explorer.exe) even if daemon is elevated.
    let sddl = windows::core::w!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;IU)S:(ML;;NW;;;LW)");
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: SDDL string is valid UTF-16; returned descriptor is freed via LocalFree below.
    let has_sd = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl,
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .is_ok()
    };
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };

    // SAFETY: Creates/opens pagefile-backed local shared memory for policy table.
    let res = unsafe {
        CreateFileMappingW(
            windows::Win32::Foundation::INVALID_HANDLE_VALUE,
            if has_sd { Some(&sa) } else { None },
            PAGE_READWRITE,
            0,
            size,
            MAPPING_NAME,
        )
    };
    if has_sd && !sd.0.is_null() {
        // SAFETY: Matches ConvertStringSecurityDescriptorToSecurityDescriptorW allocation.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
    }

    let Ok(mapping) = res else {
        return (HANDLE::default(), std::ptr::null_mut());
    };
    // SAFETY: Maps the shared memory table into our process.
    unsafe {
        let addr = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size as usize);
        if addr.Value.is_null() {
            let _ = CloseHandle(mapping);
            return (HANDLE::default(), std::ptr::null_mut());
        }
        let table = addr.Value as *mut SharedPolicyTable;
        let already_init = (*table).magic == POLICY_MAGIC
            && (*table).version == POLICY_VERSION
            && (*table).table_size == size;
        if !already_init {
            std::ptr::write_bytes(table, 0, 1);
            (*table).magic = POLICY_MAGIC;
            (*table).version = POLICY_VERSION;
            (*table).table_size = size;
        }
        (*table)
            .daemon_pid
            .store(std::process::id(), Ordering::Release);
        (*table)
            .heartbeat_tick
            .store(GetTickCount64(), Ordering::Release);
        (mapping, table)
    }
}

fn hook_bin_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join("TaskbarFlow").join("bin");
    }
    std::env::temp_dir().join("TaskbarFlowBin")
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn load_hook_dll() -> (HMODULE, HOOKPROC) {
    let Ok(exe) = std::env::current_exe() else {
        return (HMODULE::default(), None);
    };
    let Some(dir) = exe.parent() else {
        return (HMODULE::default(), None);
    };
    let src_dll = dir.join(HOOK_DLL_NAME);
    let Ok(bytes) = std::fs::read(&src_dll) else {
        return (HMODULE::default(), None);
    };

    // Store content-hashed copy under %LOCALAPPDATA%\TaskbarFlow\bin so:
    // 1. Install dir DLL is never locked by Explorer during upgrades.
    // 2. Same DLL version reuses the exact same pinned file across daemon restarts.
    let hash = fnv1a_64(&bytes);
    let bin_dir = hook_bin_dir();
    let versioned_dll = bin_dir.join(format!("TaskbarFlowHook-v2-{hash:016x}.dll"));
    let load_path = if versioned_dll.exists() {
        versioned_dll
    } else if std::fs::create_dir_all(&bin_dir).is_ok()
        && std::fs::write(&versioned_dll, &bytes).is_ok()
    {
        cleanup_old_hook_dlls(&bin_dir, &versioned_dll);
        versioned_dll
    } else {
        src_dll
    };

    let wide: Vec<u16> = load_path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: Loads our companion hook DLL and resolves its exported CallWndProcHook symbol.
    unsafe {
        let Ok(hmod) = LoadLibraryW(PCWSTR(wide.as_ptr())) else {
            return (HMODULE::default(), None);
        };
        let Some(proc) = GetProcAddress(hmod, windows::core::s!("CallWndProcHook")) else {
            let _ = FreeLibrary(hmod);
            return (HMODULE::default(), None);
        };
        let hook_proc: HOOKPROC = Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
        >(proc));
        (hmod, hook_proc)
    }
}

fn cleanup_old_hook_dlls(dir: &std::path::Path, keep: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p != keep
            && let Some(name) = p.file_name().and_then(|n| n.to_str())
            && name.starts_with("TaskbarFlowHook-")
            && name.ends_with(".dll")
        {
            // Older pinned DLLs still mapped in Explorer will silently refuse deletion until Explorer restarts.
            let _ = std::fs::remove_file(p);
        }
    }
}
