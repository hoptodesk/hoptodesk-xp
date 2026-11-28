use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use winapi::shared::minwindef::{BOOL, DWORD, FALSE, FILETIME, HKEY, HMODULE, LPVOID};
use winapi::shared::winerror::{
    ERROR_HANDLE_EOF, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS,
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_CANNOT_ACCEPT_CTRL, ERROR_SERVICE_DOES_NOT_EXIST,
    ERROR_SERVICE_NOT_ACTIVE, ERROR_SUCCESS,
};
use winapi::um::errhandlingapi::GetLastError;
use winapi::um::handleapi::{CloseHandle, INVALID_HANDLE_VALUE};
use winapi::um::libloaderapi::{FreeLibrary, LoadLibraryExW, LOAD_LIBRARY_AS_DATAFILE};
use winapi::um::processenv::ExpandEnvironmentStringsW;
use winapi::um::processthreadsapi::{GetCurrentProcessId, GetProcessTimes, OpenProcess, TerminateProcess};
use winapi::um::psapi::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use winapi::um::tlhelp32::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use winapi::um::winbase::{
    FormatMessageW, FORMAT_MESSAGE_FROM_HMODULE, FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS,
};
use winapi::um::winnt::{
    EVENTLOG_BACKWARDS_READ, EVENTLOG_SEQUENTIAL_READ, HANDLE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    LPCWSTR, PROCESS_QUERY_INFORMATION, PROCESS_TERMINATE, PROCESS_VM_READ, REG_DWORD, REG_EXPAND_SZ, REG_SZ,
    SERVICE_WIN32,
};
use winapi::um::winreg::{RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use winapi::um::winsvc::{
    CloseServiceHandle, ControlService, EnumDependentServicesW, EnumServicesStatusExW, OpenSCManagerW, OpenServiceW,
    QueryServiceConfigW, QueryServiceStatus, StartServiceW, ENUM_SERVICE_STATUSW, ENUM_SERVICE_STATUS_PROCESSW,
    QUERY_SERVICE_CONFIGW, SC_ENUM_PROCESS_INFO, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_ENUMERATE_SERVICE,
    SERVICE_ACTIVE, SERVICE_CONTROL_STOP, SERVICE_ENUMERATE_DEPENDENTS, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_STATE_ALL, SERVICE_STATUS, SERVICE_STOP, SERVICE_STOPPED,
};

#[link(name = "advapi32")]
extern "system" {
    fn OpenEventLogW(lpUNCServerName: LPCWSTR, lpSourceName: LPCWSTR) -> HANDLE;
    fn ReadEventLogW(
        hEventLog: HANDLE,
        dwReadFlags: DWORD,
        dwRecordOffset: DWORD,
        lpBuffer: LPVOID,
        nNumberOfBytesToRead: DWORD,
        pnBytesRead: *mut DWORD,
        pnMinNumberOfBytesNeeded: *mut DWORD,
    ) -> BOOL;
    fn CloseEventLog(hEventLog: HANDLE) -> BOOL;
}

const SOFTWARE_OUTPUT_MAX: usize = 50_000;
const SCRIPT_OUTPUT_MAX: usize = 64 * 1024;
const EVENT_MESSAGE_MAX_CHARS: usize = 300;
const EVENT_RECORD_HEADER: usize = 56;
const EVENT_BUFFER_MAX: usize = 4 * 1024 * 1024;
const SERVICE_BUFFER_MAX: usize = 4 * 1024 * 1024;
const RESTART_DEADLINE: Duration = Duration::from_secs(55);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const PROCESS_QUERY_LIMITED_INFORMATION: DWORD = 0x1000;
const UNINSTALL_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall";
const OWN_SERVICE_MESSAGE: &str = "This service runs HopToDesk on this device, so it cannot be restarted from here.";

pub fn is_exec_request(payload: &Value) -> bool {
    payload["method"].as_str() == Some("tools/call") && payload["params"]["name"].as_str() == Some("exec_operation")
}

pub fn tool_exec_operation(args: &Value) -> Value {
    let operation = args["operation"].as_str().unwrap_or("");
    let result = if operation.is_empty() {
        Err("operation is required".to_string())
    } else if !crate::dashboard::is_linked() {
        Err("Remote execution requires dashboard enrollment".to_string())
    } else {
        crate::config::write_log(&format!("[exec] Running operation: {}", operation));
        run_operation(operation, args)
    };
    let (exit_code, output) = match result {
        Ok(output) => (0, output),
        Err(message) => (1, message),
    };
    let response = json!({ "operation": operation, "exit_code": exit_code, "output": output });
    json!({
        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&response).unwrap_or_default() }]
    })
}

fn run_operation(operation: &str, args: &Value) -> Result<String, String> {
    match operation {
        "list_processes" => list_processes(args),
        "kill_process" => kill_process(args),
        "installed_software" => installed_software(),
        "list_services" => list_services(),
        "restart_service" => restart_service(args),
        "get_event_logs" => get_event_logs(args),
        "run_script" => run_script(args),
        _ => Err(format!("Unknown operation: {}", operation)),
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(units: &[u16]) -> String {
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

unsafe fn from_wide_ptr(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while len < 32_768 && *text.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => text[..cut].to_string(),
        None => text.to_string(),
    }
}

fn cut_at_char_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn last_error() -> DWORD {
    unsafe { GetLastError() }
}

fn error_text(code: DWORD) -> String {
    let mut buf = [0u16; 512];
    let len = unsafe {
        FormatMessageW(
            FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
            ptr::null(),
            code,
            0,
            buf.as_mut_ptr(),
            buf.len() as DWORD,
            ptr::null_mut(),
        )
    } as usize;
    let text = one_line(&String::from_utf16_lossy(&buf[..len.min(buf.len())]));
    if text.is_empty() {
        format!("Windows error {}", code)
    } else {
        text
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

struct ServiceHandle(SC_HANDLE);

impl Drop for ServiceHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseServiceHandle(self.0) };
        }
    }
}

struct RegistryKey(HKEY);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { RegCloseKey(self.0) };
        }
    }
}

struct EventLogHandle(HANDLE);

impl Drop for EventLogHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseEventLog(self.0) };
        }
    }
}

struct ProcessInfo {
    name: String,
    pid: u32,
    cpu_time: Option<u64>,
    working_set: Option<u64>,
}

fn process_name(exe: &str, pid: u32) -> String {
    if pid == 0 {
        return "Idle".to_string();
    }
    if exe.len() > 4 && exe.to_ascii_lowercase().ends_with(".exe") {
        exe[..exe.len() - 4].to_string()
    } else {
        exe.to_string()
    }
}

fn filetime_value(time: &FILETIME) -> u64 {
    ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64
}

fn process_usage(pid: u32) -> (Option<u64>, Option<u64>) {
    if pid == 0 {
        return (None, None);
    }
    let mut handle = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, FALSE, pid) };
    if handle.is_null() {
        handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
    }
    if handle.is_null() {
        return (None, None);
    }
    let handle = OwnedHandle(handle);
    let mut created: FILETIME = unsafe { std::mem::zeroed() };
    let mut exited: FILETIME = unsafe { std::mem::zeroed() };
    let mut kernel: FILETIME = unsafe { std::mem::zeroed() };
    let mut user: FILETIME = unsafe { std::mem::zeroed() };
    let cpu = if unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) } != FALSE {
        Some(filetime_value(&kernel).saturating_add(filetime_value(&user)))
    } else {
        None
    };
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as DWORD;
    let memory = if unsafe { GetProcessMemoryInfo(handle.0, &mut counters, counters.cb) } != FALSE {
        Some(counters.WorkingSetSize as u64)
    } else {
        None
    };
    (cpu, memory)
}

fn snapshot_processes() -> Result<Vec<ProcessInfo>, String> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(format!("Could not list processes: {}", error_text(last_error())));
    }
    let snapshot = OwnedHandle(snapshot);
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as DWORD;
    let mut processes = Vec::new();
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) };
    while more != FALSE && processes.len() < 10_000 {
        let pid = entry.th32ProcessID;
        let (cpu_time, working_set) = process_usage(pid);
        processes.push(ProcessInfo {
            name: process_name(&from_wide(&entry.szExeFile), pid),
            pid,
            cpu_time,
            working_set,
        });
        more = unsafe { Process32NextW(snapshot.0, &mut entry) };
    }
    Ok(processes)
}

fn cpu_seconds(time: u64) -> String {
    let tenths = time.saturating_add(500_000) / 1_000_000;
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn megabytes(bytes: u64) -> String {
    (bytes.saturating_add(512 * 1024) / (1024 * 1024)).to_string()
}

fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let widths: Vec<usize> = headers
        .iter()
        .enumerate()
        .map(|(i, header)| {
            rows.iter()
                .map(|row| row.get(i).map(|cell| cell.chars().count()).unwrap_or(0))
                .chain(std::iter::once(header.chars().count()))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let render = |cells: Vec<String>| -> String {
        cells
            .iter()
            .zip(widths.iter())
            .map(|(cell, width)| format!("{:<width$}", cell, width = *width))
            .collect::<Vec<_>>()
            .join(" ")
            .trim_end()
            .to_string()
    };
    let mut lines = vec![
        render(headers.iter().map(|h| h.to_string()).collect()),
        render(headers.iter().map(|h| "-".repeat(h.chars().count())).collect()),
    ];
    for row in rows {
        lines.push(render(row.clone()));
    }
    lines.join("\n")
}

fn list_processes(args: &Value) -> Result<String, String> {
    let limit = args["limit"].as_u64().unwrap_or(20).min(100) as usize;
    let by_memory = args["sort_by"].as_str() == Some("memory");
    let mut processes = snapshot_processes()?;
    if by_memory {
        processes.sort_by(|a, b| b.working_set.unwrap_or(0).cmp(&a.working_set.unwrap_or(0)));
    } else {
        processes.sort_by(|a, b| b.cpu_time.unwrap_or(0).cmp(&a.cpu_time.unwrap_or(0)));
    }
    processes.truncate(limit);
    let rows: Vec<Vec<String>> = processes
        .iter()
        .map(|p| {
            vec![
                if p.name.is_empty() { "?".to_string() } else { p.name.clone() },
                p.pid.to_string(),
                p.cpu_time.map(cpu_seconds).unwrap_or_default(),
                p.working_set.map(megabytes).unwrap_or_default(),
            ]
        })
        .collect();
    Ok(format_table(&["Name", "Id", "CPU_s", "MemMB"], &rows))
}

fn kill_process(args: &Value) -> Result<String, String> {
    let name = args["process_name"].as_str().unwrap_or("").trim();
    let pid = args["pid"].as_u64();
    if name.is_empty() && pid.is_none() {
        return Err("process_name or pid is required".to_string());
    }
    if !name.is_empty() && name.chars().any(|c| ";|&`$(){}[]\\!#~<>\"'".contains(c)) {
        return Err("Invalid process name".to_string());
    }
    let targets: Vec<u32> = match pid {
        Some(pid) if pid <= u32::MAX as u64 => vec![pid as u32],
        Some(_) => return Err("Invalid process id".to_string()),
        None => {
            let wanted = process_name(name, 1).to_lowercase();
            snapshot_processes()?
                .into_iter()
                .filter(|p| p.name.to_lowercase() == wanted)
                .map(|p| p.pid)
                .collect()
        }
    };
    if targets.is_empty() {
        return Err(format!("ERROR: The process \"{}\" not found.", name));
    }
    let own = unsafe { GetCurrentProcessId() };
    if targets.contains(&own) {
        return Err("This is the HopToDesk app itself, so it cannot be stopped from here.".to_string());
    }
    let mut lines = Vec::new();
    for pid in targets {
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, FALSE, pid) };
        if handle.is_null() {
            return Err(format!(
                "ERROR: The process with PID {} could not be terminated. {}",
                pid,
                error_text(last_error())
            ));
        }
        let handle = OwnedHandle(handle);
        if unsafe { TerminateProcess(handle.0, 1) } == FALSE {
            return Err(format!(
                "ERROR: The process with PID {} could not be terminated. {}",
                pid,
                error_text(last_error())
            ));
        }
        lines.push(format!("SUCCESS: The process with PID {} has been terminated.", pid));
    }
    Ok(lines.join("\n"))
}

fn open_key(parent: HKEY, path: &str, view: DWORD) -> Option<RegistryKey> {
    let path = wide(path);
    let attempts: &[DWORD] = if view == 0 { &[KEY_READ] } else { &[KEY_READ | view, KEY_READ] };
    for &access in attempts {
        let mut key: HKEY = ptr::null_mut();
        let status = unsafe { RegOpenKeyExW(parent, path.as_ptr(), 0, access, &mut key) };
        if status as DWORD == ERROR_SUCCESS {
            return Some(RegistryKey(key));
        }
    }
    None
}

fn subkey_names(key: &RegistryKey) -> Vec<String> {
    let mut names = Vec::new();
    for index in 0..20_000u32 {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as DWORD;
        let status = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                buf.as_mut_ptr(),
                &mut len,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        } as DWORD;
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status == ERROR_SUCCESS {
            names.push(from_wide(&buf[..(len as usize).min(buf.len())]));
        } else if status != ERROR_MORE_DATA {
            break;
        }
    }
    names
}

fn reg_string(key: &RegistryKey, name: &str) -> Option<String> {
    let name = wide(name);
    let mut kind: DWORD = 0;
    let mut size: DWORD = 0;
    let status = unsafe {
        RegQueryValueExW(key.0, name.as_ptr(), ptr::null_mut(), &mut kind, ptr::null_mut(), &mut size)
    } as DWORD;
    if status != ERROR_SUCCESS || (kind != REG_SZ && kind != REG_EXPAND_SZ) || size as usize > 65_536 {
        return None;
    }
    let mut buf = vec![0u16; size as usize / 2 + 2];
    let mut size = (buf.len() * 2) as DWORD;
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            name.as_ptr(),
            ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        )
    } as DWORD;
    if status != ERROR_SUCCESS {
        return None;
    }
    Some(from_wide(&buf[..(size as usize / 2).min(buf.len())]))
}

fn reg_dword(key: &RegistryKey, name: &str) -> Option<u32> {
    let name = wide(name);
    let mut kind: DWORD = 0;
    let mut value: DWORD = 0;
    let mut size = std::mem::size_of::<DWORD>() as DWORD;
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            name.as_ptr(),
            ptr::null_mut(),
            &mut kind,
            &mut value as *mut DWORD as *mut u8,
            &mut size,
        )
    } as DWORD;
    if status == ERROR_SUCCESS && kind == REG_DWORD {
        Some(value)
    } else {
        None
    }
}

fn installed_software() -> Result<String, String> {
    let views: [(HKEY, DWORD); 3] = [
        (HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY),
        (HKEY_CURRENT_USER, 0),
    ];
    let mut seen = HashSet::new();
    let mut apps: Vec<(String, String)> = Vec::new();
    for (hive, view) in views.iter() {
        let root = match open_key(*hive, UNINSTALL_KEY, *view) {
            Some(root) => root,
            None => continue,
        };
        for name in subkey_names(&root) {
            let entry = match open_key(root.0, &name, *view) {
                Some(entry) => entry,
                None => continue,
            };
            let display = match reg_string(&entry, "DisplayName") {
                Some(display) if !display.trim().is_empty() => display.trim().to_string(),
                _ => continue,
            };
            if reg_dword(&entry, "SystemComponent") == Some(1) {
                continue;
            }
            let version = reg_string(&entry, "DisplayVersion").unwrap_or_default().trim().to_string();
            if seen.insert((display.clone(), version.clone())) {
                apps.push((display, version));
            }
        }
    }
    apps.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    let as_json = |list: &[(String, String)]| -> String {
        let values: Vec<Value> = list
            .iter()
            .map(|(name, version)| json!({ "DisplayName": name, "DisplayVersion": version }))
            .collect();
        serde_json::to_string(&values).unwrap_or_else(|_| "[]".to_string())
    };
    let mut serialized = as_json(&apps);
    while serialized.len() > SOFTWARE_OUTPUT_MAX && apps.len() > 1 {
        let keep = (apps.len() * SOFTWARE_OUTPUT_MAX / serialized.len()).max(1);
        apps.truncate(keep);
        serialized = as_json(&apps);
    }
    Ok(serialized)
}

fn open_scm(access: DWORD) -> Result<ServiceHandle, String> {
    let scm = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), access) };
    if scm.is_null() {
        return Err(format!("Could not open the service list: {}", error_text(last_error())));
    }
    Ok(ServiceHandle(scm))
}

fn open_service(scm: &ServiceHandle, name: &str, access: DWORD) -> Result<ServiceHandle, String> {
    let name_w = wide(name);
    let service = unsafe { OpenServiceW(scm.0, name_w.as_ptr(), access) };
    if service.is_null() {
        let code = last_error();
        if code == ERROR_SERVICE_DOES_NOT_EXIST {
            return Err(format!("Cannot find any service with service name '{}'.", name));
        }
        return Err(format!("Could not open the service {}: {}", name, error_text(code)));
    }
    Ok(ServiceHandle(service))
}

fn state_name(state: DWORD) -> &'static str {
    match state {
        1 => "Stopped",
        2 => "Start Pending",
        3 => "Stop Pending",
        4 => "Running",
        5 => "Continue Pending",
        6 => "Pause Pending",
        7 => "Paused",
        _ => "Unknown",
    }
}

fn start_mode_name(start_type: DWORD) -> &'static str {
    match start_type {
        0 => "Boot",
        1 => "System",
        2 => "Auto",
        3 => "Manual",
        4 => "Disabled",
        _ => "Unknown",
    }
}

fn start_mode(scm: &ServiceHandle, name: &str) -> &'static str {
    let service = match open_service(scm, name, SERVICE_QUERY_CONFIG) {
        Ok(service) => service,
        Err(_) => return "Unknown",
    };
    let mut needed: DWORD = 0;
    unsafe { QueryServiceConfigW(service.0, ptr::null_mut(), 0, &mut needed) };
    if needed == 0 || needed as usize > 65_536 {
        return "Unknown";
    }
    let mut buf = vec![0u64; (needed as usize + 7) / 8];
    let config = buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW;
    if unsafe { QueryServiceConfigW(service.0, config, (buf.len() * 8) as DWORD, &mut needed) } == FALSE {
        return "Unknown";
    }
    start_mode_name(unsafe { (*config).dwStartType })
}

fn clean_field(text: &str) -> String {
    text.replace(['\t', '\r', '\n'], " ")
}

fn list_services() -> Result<String, String> {
    let scm = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)?;
    let mut rows: Vec<[String; 4]> = Vec::new();
    let mut buf = vec![0u64; 8192];
    let mut resume: DWORD = 0;
    for _ in 0..64 {
        let mut needed: DWORD = 0;
        let mut returned: DWORD = 0;
        let ok = unsafe {
            EnumServicesStatusExW(
                scm.0,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_STATE_ALL,
                buf.as_mut_ptr() as *mut u8,
                (buf.len() * 8) as DWORD,
                &mut needed,
                &mut returned,
                &mut resume,
                ptr::null(),
            )
        };
        let code = if ok == FALSE { last_error() } else { 0 };
        if ok == FALSE && code != ERROR_MORE_DATA {
            return Err(format!("Could not list services: {}", error_text(code)));
        }
        let capacity = buf.len() * 8 / std::mem::size_of::<ENUM_SERVICE_STATUS_PROCESSW>();
        let count = (returned as usize).min(capacity);
        let entries = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW, count) };
        let mut batch = Vec::with_capacity(count);
        for entry in entries {
            let name = unsafe { from_wide_ptr(entry.lpServiceName) };
            let display = unsafe { from_wide_ptr(entry.lpDisplayName) };
            batch.push((name, display, entry.ServiceStatusProcess.dwCurrentState));
        }
        for (name, display, state) in batch {
            if name.is_empty() {
                continue;
            }
            let mode = start_mode(&scm, &name);
            let display = if display.is_empty() { name.clone() } else { display };
            rows.push([clean_field(&name), clean_field(&display), state_name(state).to_string(), mode.to_string()]);
        }
        if ok != FALSE {
            break;
        }
        if returned == 0 {
            if (needed as usize) > buf.len() * 8 && (needed as usize) <= SERVICE_BUFFER_MAX {
                buf = vec![0u64; (needed as usize + 7) / 8];
            } else {
                break;
            }
        }
    }
    rows.sort_by(|a, b| a[1].to_lowercase().cmp(&b[1].to_lowercase()));
    Ok(rows.iter().map(|r| r.join("\t")).collect::<Vec<_>>().join("\n"))
}

pub fn is_service_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.chars().all(|c| c.is_ascii_alphanumeric() || " _.@()-".contains(c))
}

fn is_own_service(name: &str) -> bool {
    name.eq_ignore_ascii_case(crate::install::SERVICE_NAME)
}

fn query_state(service: &ServiceHandle) -> Result<DWORD, String> {
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { QueryServiceStatus(service.0, &mut status) } == FALSE {
        return Err(error_text(last_error()));
    }
    Ok(status.dwCurrentState)
}

fn wait_for_state(service: &ServiceHandle, wanted: DWORD, deadline: Instant) -> Result<(), String> {
    loop {
        let state = query_state(service)?;
        if state == wanted {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "The service did not reach {} in time (it is {})",
                state_name(wanted),
                state_name(state)
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn stop_service(service: &ServiceHandle, deadline: Instant) -> Result<(), String> {
    if query_state(service)? != SERVICE_STOPPED {
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        if unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) } == FALSE {
            let code = last_error();
            if code != ERROR_SERVICE_NOT_ACTIVE && code != ERROR_SERVICE_CANNOT_ACCEPT_CTRL {
                return Err(error_text(code));
            }
        }
    }
    wait_for_state(service, SERVICE_STOPPED, deadline)
}

fn start_service(service: &ServiceHandle, deadline: Instant) -> Result<(), String> {
    if unsafe { StartServiceW(service.0, 0, ptr::null_mut()) } == FALSE {
        let code = last_error();
        if code != ERROR_SERVICE_ALREADY_RUNNING {
            return Err(error_text(code));
        }
    }
    wait_for_state(service, SERVICE_RUNNING, deadline)
}

fn active_dependents(service: &ServiceHandle) -> Result<Vec<String>, String> {
    let mut needed: DWORD = 0;
    let mut returned: DWORD = 0;
    let ok = unsafe { EnumDependentServicesW(service.0, SERVICE_ACTIVE, ptr::null_mut(), 0, &mut needed, &mut returned) };
    if ok != FALSE {
        return Ok(Vec::new());
    }
    let code = last_error();
    if code != ERROR_MORE_DATA || needed == 0 || needed as usize > SERVICE_BUFFER_MAX {
        return Err(format!("Could not list the services that depend on it: {}", error_text(code)));
    }
    let mut buf = vec![0u64; (needed as usize + 7) / 8];
    if unsafe {
        EnumDependentServicesW(
            service.0,
            SERVICE_ACTIVE,
            buf.as_mut_ptr() as *mut ENUM_SERVICE_STATUSW,
            (buf.len() * 8) as DWORD,
            &mut needed,
            &mut returned,
        )
    } == FALSE
    {
        return Err(format!(
            "Could not list the services that depend on it: {}",
            error_text(last_error())
        ));
    }
    let capacity = buf.len() * 8 / std::mem::size_of::<ENUM_SERVICE_STATUSW>();
    let count = (returned as usize).min(capacity);
    let entries = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const ENUM_SERVICE_STATUSW, count) };
    Ok(entries
        .iter()
        .map(|entry| unsafe { from_wide_ptr(entry.lpServiceName) })
        .filter(|name| !name.is_empty())
        .collect())
}

fn restart_service(args: &Value) -> Result<String, String> {
    let name = args["name"].as_str().unwrap_or("").trim();
    if !is_service_name(name) {
        return Err("Invalid service name".to_string());
    }
    if is_own_service(name) {
        return Err(OWN_SERVICE_MESSAGE.to_string());
    }
    let scm = open_scm(SC_MANAGER_CONNECT)?;
    let access = SERVICE_STOP | SERVICE_START | SERVICE_QUERY_STATUS;
    let service = open_service(&scm, name, access | SERVICE_ENUMERATE_DEPENDENTS)?;
    let dependents = active_dependents(&service)?;
    if dependents.iter().any(|d| is_own_service(d)) {
        return Err(OWN_SERVICE_MESSAGE.to_string());
    }
    let deadline = Instant::now() + RESTART_DEADLINE;
    let mut stopped = Vec::new();
    let mut outcome: Result<(), String> = Ok(());
    for dependent in &dependents {
        let stop = open_service(&scm, dependent, access).and_then(|d| stop_service(&d, deadline));
        if let Err(e) = stop {
            outcome = Err(format!("Could not stop {}, which depends on {}: {}", dependent, name, e));
            break;
        }
        stopped.push(dependent.clone());
    }
    if outcome.is_ok() {
        outcome = stop_service(&service, deadline).and_then(|_| start_service(&service, deadline));
    }
    for dependent in stopped.iter().rev() {
        if let Ok(d) = open_service(&scm, dependent, access) {
            let _ = start_service(&d, deadline);
        }
    }
    outcome?;
    Ok(state_name(query_state(&service)?).to_string())
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    match bytes.get(offset..offset + 2) {
        Some(b) => u16::from_le_bytes([b[0], b[1]]),
        None => 0,
    }
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    match bytes.get(offset..offset + 4) {
        Some(b) => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        None => 0,
    }
}

fn wide_string_at(bytes: &[u8], offset: usize) -> (String, usize) {
    let mut units = Vec::new();
    let mut at = offset;
    while at + 1 < bytes.len() && units.len() < 32_768 {
        let unit = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        at += 2;
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    (String::from_utf16_lossy(&units), at)
}

fn iso_utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year,
        month,
        day,
        rest / 3_600,
        (rest % 3_600) / 60,
        rest % 60
    )
}

fn expand_environment(text: &str) -> String {
    let source = wide(text);
    let mut buf = vec![0u16; 1024];
    let len = unsafe { ExpandEnvironmentStringsW(source.as_ptr(), buf.as_mut_ptr(), buf.len() as DWORD) } as usize;
    if len == 0 || len > buf.len() {
        return text.to_string();
    }
    from_wide(&buf[..len])
}

fn fill_inserts(template: &str, strings: &[String]) -> String {
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c != '%' || i + 1 >= chars.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let next = chars[i + 1];
        if next.is_ascii_digit() {
            let mut j = i + 1;
            let mut number = 0usize;
            while j < chars.len() && j < i + 3 && chars[j].is_ascii_digit() {
                number = number * 10 + chars[j].to_digit(10).unwrap_or(0) as usize;
                j += 1;
            }
            if number == 0 {
                break;
            }
            if j < chars.len() && chars[j] == '!' {
                if let Some(end) = chars[j + 1..].iter().position(|&c| c == '!') {
                    j += end + 2;
                }
            }
            if let Some(value) = strings.get(number - 1) {
                out.push_str(value);
            }
            i = j;
            continue;
        }
        match next {
            'n' | 'r' | 't' | 'b' => out.push(' '),
            '%' | '.' | '!' | ' ' => out.push(next),
            _ => {
                out.push('%');
                out.push(next);
            }
        }
        i += 2;
    }
    out
}

struct MessageFiles {
    log: String,
    modules: HashMap<String, HMODULE>,
    by_source: HashMap<String, Vec<HMODULE>>,
}

impl MessageFiles {
    fn new(log: &str) -> Self {
        Self { log: log.to_string(), modules: HashMap::new(), by_source: HashMap::new() }
    }

    fn modules_for(&mut self, source: &str) -> Vec<HMODULE> {
        if let Some(list) = self.by_source.get(source) {
            return list.clone();
        }
        let mut list = Vec::new();
        let path = format!("SYSTEM\\CurrentControlSet\\Services\\EventLog\\{}\\{}", self.log, source);
        let files = open_key(HKEY_LOCAL_MACHINE, &path, 0).and_then(|key| reg_string(&key, "EventMessageFile"));
        for file in files.unwrap_or_default().split(';') {
            let file = expand_environment(file.trim());
            if file.is_empty() {
                continue;
            }
            let module = match self.modules.get(&file.to_lowercase()) {
                Some(module) => *module,
                None => {
                    let file_w = wide(&file);
                    let module = unsafe { LoadLibraryExW(file_w.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_AS_DATAFILE) };
                    self.modules.insert(file.to_lowercase(), module);
                    module
                }
            };
            if !module.is_null() {
                list.push(module);
            }
        }
        self.by_source.insert(source.to_string(), list.clone());
        list
    }

    fn message(&mut self, source: &str, event_id: u32, strings: &[String]) -> Option<String> {
        for module in self.modules_for(source) {
            let mut buf = vec![0u16; 8192];
            let len = unsafe {
                FormatMessageW(
                    FORMAT_MESSAGE_FROM_HMODULE | FORMAT_MESSAGE_IGNORE_INSERTS,
                    module as *const _,
                    event_id,
                    0,
                    buf.as_mut_ptr(),
                    buf.len() as DWORD,
                    ptr::null_mut(),
                )
            } as usize;
            if len > 0 {
                let template = String::from_utf16_lossy(&buf[..len.min(buf.len())]);
                return Some(fill_inserts(&template, strings));
            }
        }
        None
    }
}

impl Drop for MessageFiles {
    fn drop(&mut self) {
        for module in self.modules.values() {
            if !module.is_null() {
                unsafe { FreeLibrary(*module) };
            }
        }
    }
}

fn event_level(event_type: u16) -> u32 {
    match event_type {
        1 => 2,
        2 => 3,
        8 | 16 => 0,
        _ => 4,
    }
}

fn event_line(record: &[u8], max_level: Option<u32>, messages: &mut MessageFiles) -> Option<String> {
    let level = event_level(u16_at(record, 24));
    if let Some(max) = max_level {
        if level == 0 || level > max {
            return None;
        }
    }
    let time = u32_at(record, 12);
    let event_id = u32_at(record, 20);
    let string_count = u16_at(record, 26) as usize;
    let string_offset = u32_at(record, 36) as usize;
    let (source, _) = wide_string_at(record, EVENT_RECORD_HEADER);
    let mut strings = Vec::new();
    let mut at = string_offset;
    for _ in 0..string_count.min(256) {
        if at >= record.len() {
            break;
        }
        let (text, next) = wide_string_at(record, at);
        strings.push(text);
        at = next;
    }
    let message = messages.message(&source, event_id, &strings).unwrap_or_else(|| strings.join(" "));
    Some(format!(
        "{}\t{}\t{}\t{}\t{}",
        iso_utc(time as u64),
        level,
        event_id & 0xFFFF,
        one_line(&source),
        truncate_chars(&one_line(&message), EVENT_MESSAGE_MAX_CHARS)
    ))
}

fn get_event_logs(args: &Value) -> Result<String, String> {
    let log = if args["log"].as_str() == Some("Application") { "Application" } else { "System" };
    let max_level = match args["level"].as_str().unwrap_or("error") {
        "error" => Some(2),
        "warning" => Some(3),
        _ => None,
    };
    let count = args["count"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
    let log_w = wide(log);
    let handle = unsafe { OpenEventLogW(ptr::null(), log_w.as_ptr()) };
    if handle.is_null() {
        return Err(format!("Could not open the {} log: {}", log, error_text(last_error())));
    }
    let handle = EventLogHandle(handle);
    let mut messages = MessageFiles::new(log);
    let mut lines = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    'reading: for _ in 0..100_000 {
        let mut read: DWORD = 0;
        let mut needed: DWORD = 0;
        let ok = unsafe {
            ReadEventLogW(
                handle.0,
                EVENTLOG_SEQUENTIAL_READ | EVENTLOG_BACKWARDS_READ,
                0,
                buf.as_mut_ptr() as LPVOID,
                buf.len() as DWORD,
                &mut read,
                &mut needed,
            )
        };
        if ok == FALSE {
            let code = last_error();
            if code == ERROR_INSUFFICIENT_BUFFER && needed as usize > buf.len() && needed as usize <= EVENT_BUFFER_MAX {
                buf.resize(needed as usize, 0);
                continue;
            }
            if code == ERROR_HANDLE_EOF || !lines.is_empty() {
                break;
            }
            return Err(format!("Could not read the {} log: {}", log, error_text(code)));
        }
        let read = (read as usize).min(buf.len());
        if read == 0 {
            break;
        }
        let mut offset = 0usize;
        while offset + EVENT_RECORD_HEADER <= read {
            let length = u32_at(&buf, offset) as usize;
            if length < EVENT_RECORD_HEADER || offset + length > read {
                break 'reading;
            }
            if let Some(line) = event_line(&buf[offset..offset + length], max_level, &mut messages) {
                lines.push(line);
                if lines.len() >= count {
                    break 'reading;
                }
            }
            offset += length;
        }
    }
    Ok(lines.join("\n"))
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = crate::crypto::Sha256::new();
    hasher.update(data);
    hasher.finalize().iter().map(|b| format!("{:02x}", b)).collect()
}

fn random_hex(bytes: usize) -> Result<String, String> {
    use ring::rand::SecureRandom;
    let mut buf = vec![0u8; bytes];
    ring::rand::SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| "Could not create a script file name".to_string())?;
    Ok(buf.iter().map(|b| format!("{:02x}", b)).collect())
}

fn write_new_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("Could not save {}: {}", path.display(), e))?;
    file.write_all(contents).map_err(|e| format!("Could not save {}: {}", path.display(), e))
}

fn spawn_reader<R: Read + Send + 'static>(pipe: Option<R>, is_stderr: bool, sender: mpsc::Sender<(bool, Vec<u8>)>) {
    let mut pipe = match pipe {
        Some(pipe) => pipe,
        None => return,
    };
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if kept.len() < SCRIPT_OUTPUT_MAX {
                        let room = SCRIPT_OUTPUT_MAX - kept.len();
                        kept.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
        }
        let _ = sender.send((is_stderr, kept));
    });
}

struct ScriptRun {
    exit_code: Option<i32>,
    timed_out: bool,
    text: String,
}

fn run_with_deadline(program: &str, flags: &[&str], path: &Path, timeout: Duration) -> Result<ScriptRun, String> {
    let mut child = Command::new(program)
        .args(flags)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("{} is not installed on this device", program)
            } else {
                format!("Could not start {}: {}", program, e)
            }
        })?;
    let (sender, receiver) = mpsc::channel();
    spawn_reader(child.stdout.take(), false, sender.clone());
    spawn_reader(child.stderr.take(), true, sender);
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {}
            Err(_) => break None,
        }
        if Instant::now() >= deadline {
            timed_out = true;
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let collect_until = Instant::now() + Duration::from_secs(5);
    for _ in 0..2 {
        match receiver.recv_timeout(collect_until.saturating_duration_since(Instant::now())) {
            Ok((true, data)) => stderr = data,
            Ok((false, data)) => stdout = data,
            Err(_) => break,
        }
    }
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);
    let joined = if stderr.trim().is_empty() { stdout.to_string() } else { format!("{}\n{}", stdout, stderr) };
    Ok(ScriptRun {
        exit_code,
        timed_out,
        text: cut_at_char_boundary(joined.trim_end(), SCRIPT_OUTPUT_MAX).to_string(),
    })
}

fn run_script(args: &Value) -> Result<String, String> {
    let body = args["script"].as_str().unwrap_or("");
    let sha256 = args["sha256"].as_str().unwrap_or("").to_ascii_lowercase();
    let shell = args["shell"].as_str().unwrap_or("");
    let timeout = args["timeout_seconds"].as_u64().unwrap_or(300).clamp(10, 1800);
    if body.is_empty() || sha256.len() != 64 {
        return Err("script and sha256 are required".to_string());
    }
    if sha256_hex(body.as_bytes()) != sha256 {
        return Err("The script does not match its approved checksum".to_string());
    }
    let (program, flags, extension): (&str, &[&str], &str) = match shell {
        "cmd" => ("cmd", &["/C"], "cmd"),
        "powershell" => (
            "powershell",
            &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"],
            "ps1",
        ),
        _ => return Err(format!("A {} script cannot run on this system", shell)),
    };
    let crlf = body.replace("\r\n", "\n").replace('\n', "\r\n");
    let contents = if extension == "ps1" { format!("\u{feff}{}", crlf) } else { crlf };
    let path = std::env::temp_dir().join(format!("hoptodesk-script-{}.{}", random_hex(16)?, extension));
    write_new_file(&path, contents.as_bytes())?;
    let result = run_with_deadline(program, flags, &path, Duration::from_secs(timeout));
    let _ = std::fs::remove_file(&path);
    let run = result?;
    if run.timed_out {
        return Err(format!("Stopped after {} seconds\n{}", timeout, run.text));
    }
    match run.exit_code {
        Some(0) => Ok(run.text),
        code => Err(format!("Exit code {}\n{}", code.unwrap_or(-1), run.text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserts_fill_and_escapes_collapse() {
        let strings = vec!["Spooler".to_string(), "stopped".to_string()];
        assert_eq!(
            fill_inserts("The %1 service entered the %2!s! state.%n%%done%0ignored", &strings),
            "The Spooler service entered the stopped state. %done"
        );
        assert_eq!(fill_inserts("Missing %3 and %", &strings), "Missing  and %");
    }

    #[test]
    fn utc_dates_match_known_values() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(iso_utc(1_763_570_096), "2025-11-19T16:34:56Z");
    }

    #[test]
    fn process_table_has_a_rule_under_each_header() {
        let rows = vec![
            vec!["Memory Compression".to_string(), "1234".to_string(), "".to_string(), "512".to_string()],
            vec!["svchost".to_string(), "88".to_string(), "12.3".to_string(), "40".to_string()],
        ];
        let table = format_table(&["Name", "Id", "CPU_s", "MemMB"], &rows);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines[0], "Name               Id   CPU_s MemMB");
        assert_eq!(lines[1], "----               --   ----- -----");
        assert_eq!(lines[2], "Memory Compression 1234       512");
    }

    #[test]
    fn service_names_are_checked() {
        assert!(is_service_name("W32Time"));
        assert!(!is_service_name("bad;name"));
        assert!(is_own_service("hoptodesk"));
        assert_eq!(cpu_seconds(123_456_789), "12.3");
        assert_eq!(megabytes(5 * 1024 * 1024), "5");
        assert_eq!(process_name("svchost.EXE", 9), "svchost");
        assert_eq!(process_name("[System Process]", 0), "Idle");
    }
}
