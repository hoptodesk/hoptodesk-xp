use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use winapi::shared::minwindef::{LPARAM, LRESULT, TRUE, UINT, WPARAM};
use winapi::shared::windef::HWND;
use winapi::um::libloaderapi::GetModuleHandleW;
use winapi::um::winuser::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassExW,
    TranslateMessage, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMECRITICAL, PBT_APMRESUMESTANDBY,
    PBT_APMRESUMESUSPEND, PBT_APMSTANDBY, PBT_APMSUSPEND, WM_ENDSESSION, WM_POWERBROADCAST,
    WNDCLASSEXW, WS_POPUP,
};

const SUSPEND_HOLD_MAX: Duration = Duration::from_secs(120);
const WAKE_POLL: Duration = Duration::from_millis(250);
const CLOCK_JUMP: Duration = Duration::from_secs(15);
const FIN_FLUSH: Duration = Duration::from_millis(200);
const GOODBYE_WAIT: Duration = Duration::from_millis(1500);
const GOODBYE_POLL: Duration = Duration::from_millis(10);
const QUICK_RETRY_AFTER_WAKE: Duration = Duration::from_secs(60);

static SUSPENDED: AtomicBool = AtomicBool::new(false);
static WATCHING: AtomicBool = AtomicBool::new(false);
static NEXT_LINK: AtomicU64 = AtomicU64::new(1);
static LINKS: Mutex<Vec<Link>> = Mutex::new(Vec::new());
static WOKE_AT: Mutex<Option<Instant>> = Mutex::new(None);

struct Link {
    id: u64,
    name: &'static str,
    socket: TcpStream,
    says_goodbye: bool,
}

pub struct LinkGuard(u64);

fn links() -> std::sync::MutexGuard<'static, Vec<Link>> {
    LINKS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Drop for LinkGuard {
    fn drop(&mut self) {
        links().retain(|link| link.id != self.0);
    }
}

pub fn track(name: &'static str, socket: std::io::Result<TcpStream>) -> Option<LinkGuard> {
    track_link(name, socket, false)
}

pub fn track_with_goodbye(name: &'static str, socket: std::io::Result<TcpStream>) -> Option<LinkGuard> {
    track_link(name, socket, true)
}

fn track_link(name: &'static str, socket: std::io::Result<TcpStream>, says_goodbye: bool) -> Option<LinkGuard> {
    let socket = match socket {
        Ok(socket) => socket,
        Err(e) => {
            crate::config::write_log(&format!("[power] cannot watch the {} link: {}", name, e));
            return None;
        }
    };
    let id = NEXT_LINK.fetch_add(1, Ordering::SeqCst);
    let mut tracked = links();
    if SUSPENDED.load(Ordering::SeqCst) {
        let _ = socket.shutdown(Shutdown::Both);
        crate::config::write_log(&format!("[power] {} opened while going to sleep: closed", name));
    }
    tracked.push(Link { id, name, socket, says_goodbye });
    Some(LinkGuard(id))
}

pub fn is_suspended() -> bool {
    SUSPENDED.load(Ordering::SeqCst)
}

pub fn going_down(reason: &str) {
    let started = Instant::now();
    SUSPENDED.store(true, Ordering::SeqCst);
    let mut names = close_links(|link| !link.says_goodbye);
    let saying_goodbye: Vec<u64> = links().iter().filter(|link| link.says_goodbye).map(|link| link.id).collect();
    while started.elapsed() < GOODBYE_WAIT && links().iter().any(|link| saying_goodbye.contains(&link.id)) {
        std::thread::sleep(GOODBYE_POLL);
    }
    let still_open = links().iter().filter(|link| saying_goodbye.contains(&link.id)).count();
    let ended_by_themselves = saying_goodbye.len() - still_open;
    names.extend(close_links(|link| link.says_goodbye));
    if !names.is_empty() || ended_by_themselves > 0 {
        std::thread::sleep(FIN_FLUSH);
    }
    crate::config::write_log(&format!(
        "[power] {}: closed {}, {} ended by themselves, in {} ms",
        reason,
        if names.is_empty() { "nothing".to_string() } else { names.join(", ") },
        ended_by_themselves,
        started.elapsed().as_millis()
    ));
}

fn close_links(pick: impl Fn(&Link) -> bool) -> Vec<&'static str> {
    links()
        .iter()
        .filter(|link| pick(link))
        .filter(|link| link.socket.shutdown(Shutdown::Both).is_ok())
        .map(|link| link.name)
        .collect()
}

pub fn resumed(reason: &str) {
    if let Ok(mut woke) = WOKE_AT.lock() {
        *woke = Some(Instant::now());
    }
    let was_waiting = SUSPENDED.swap(false, Ordering::SeqCst);
    crate::config::write_log(&format!(
        "[power] {}{}",
        reason,
        if was_waiting { ": reconnecting" } else { "" }
    ));
}

pub fn recently_woke() -> bool {
    WOKE_AT
        .lock()
        .ok()
        .and_then(|w| *w)
        .map_or(false, |at| at.elapsed() < QUICK_RETRY_AFTER_WAKE)
}

pub fn wait_until_awake() -> bool {
    if !SUSPENDED.load(Ordering::SeqCst) {
        return false;
    }
    let started = Instant::now();
    let mut last_clock = SystemTime::now();
    while SUSPENDED.load(Ordering::SeqCst) {
        std::thread::sleep(WAKE_POLL);
        let clock = SystemTime::now();
        let jump = clock.duration_since(last_clock).unwrap_or_default();
        last_clock = clock;
        if jump >= CLOCK_JUMP {
            resumed("clock jumped after sleep");
            break;
        }
        if started.elapsed() >= SUSPEND_HOLD_MAX {
            resumed("no resume notice");
            break;
        }
    }
    true
}

pub fn on_power_event(event: WPARAM) {
    match event {
        PBT_APMSUSPEND | PBT_APMSTANDBY => going_down("sleep"),
        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND | PBT_APMRESUMECRITICAL
        | PBT_APMRESUMESTANDBY => resumed("wake"),
        _ => {}
    }
}

unsafe extern "system" fn watcher_proc(hwnd: HWND, msg: UINT, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_POWERBROADCAST => {
            on_power_event(wparam);
            TRUE as LRESULT
        }
        WM_ENDSESSION => {
            const ENDSESSION_LOGOFF: LPARAM = 0x8000_0000u32 as i32 as LPARAM;
            if wparam != 0 && (lparam & ENDSESSION_LOGOFF) == 0 {
                going_down("shutdown");
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn watch_window() {
    if WATCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| unsafe {
        let class: Vec<u16> = "HopToDeskPowerWatch\0".encode_utf16().collect();
        let instance = GetModuleHandleW(std::ptr::null());
        let mut wc: WNDCLASSEXW = std::mem::zeroed();
        wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as UINT;
        wc.lpfnWndProc = Some(watcher_proc);
        wc.hInstance = instance;
        wc.lpszClassName = class.as_ptr();
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null_mut(),
        );
        if hwnd.is_null() {
            crate::config::write_log("[power] could not create the power watch window");
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}
