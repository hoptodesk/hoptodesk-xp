
use std::mem::size_of;
use winapi::um::winuser::{
    SendInput, INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, VK_APPS,
    VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_HOME, VK_INSERT, VK_LEFT, VK_LWIN, VK_NEXT,
    VK_PRIOR, VK_RCONTROL, VK_RIGHT, VK_RMENU, VK_RWIN, VK_SNAPSHOT, VK_UP,
};

fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk as i32,
        VK_INSERT
            | VK_DELETE
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_DIVIDE
            | VK_SNAPSHOT
            | VK_RCONTROL
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_APPS
    )
}

fn scan_with_flags(scancode: u16) -> (u16, u32) {
    if scancode & 0xFF00 == 0xE000 {
        (scancode & 0x00FF, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY)
    } else {
        (scancode, KEYEVENTF_SCANCODE)
    }
}

fn vk_flags(vk: u16) -> u32 {
    if is_extended_vk(vk) {
        KEYEVENTF_EXTENDEDKEY
    } else {
        0
    }
}

const KEYEVENTF_UNICODE: u32 = 0x0004;
const MOUSEEVENTF_XDOWN: u32 = 0x0080;
const MOUSEEVENTF_XUP: u32 = 0x0100;
const MOUSEEVENTF_HWHEEL: u32 = 0x01000;
const XBUTTON1: i32 = 0x0001;
const XBUTTON2: i32 = 0x0002;

thread_local! {
    static HELD_VKS: std::cell::RefCell<std::collections::HashSet<u16>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
    static HELD_SCANCODES: std::cell::RefCell<std::collections::HashSet<u16>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

fn release_all_held_keys_now() {
    let vks: Vec<u16> = HELD_VKS.with(|h| h.borrow().iter().copied().collect());
    for vk in vks {
        let mut input: INPUT = unsafe { std::mem::zeroed() };
        input.type_ = INPUT_KEYBOARD;
        unsafe {
            let ki = input.u.ki_mut();
            ki.wVk = vk;
            ki.dwFlags = vk_flags(vk) | KEYEVENTF_KEYUP;
        }
        unsafe {
            SendInput(1, &mut input, size_of::<INPUT>() as i32);
        }
    }
    HELD_VKS.with(|h| h.borrow_mut().clear());

    let scancodes: Vec<u16> = HELD_SCANCODES.with(|h| h.borrow().iter().copied().collect());
    for scancode in scancodes {
        let mut input: INPUT = unsafe { std::mem::zeroed() };
        input.type_ = INPUT_KEYBOARD;
        unsafe {
            let ki = input.u.ki_mut();
            let (scan, flags) = scan_with_flags(scancode);
            ki.wScan = scan;
            ki.dwFlags = flags | KEYEVENTF_KEYUP;
        }
        unsafe {
            SendInput(1, &mut input, size_of::<INPUT>() as i32);
        }
    }
    HELD_SCANCODES.with(|h| h.borrow_mut().clear());
}

#[link(name = "user32")]
extern "system" {
    fn VkKeyScanW(ch: u16) -> i16;
    fn MapVirtualKeyW(code: u32, map_type: u32) -> u32;
}

const MAPVK_VK_TO_VSC: u32 = 0;

fn mouse_move_to_now(x: i32, y: i32) {

    let (sw, sh) = get_screen_size();
    if sw == 0 || sh == 0 {
        return;
    }
    let abs_x = ((x as i64 * 65536 + sw as i64 - 1) / sw as i64) as i32;
    let abs_y = ((y as i64 * 65536 + sh as i64 - 1) / sh as i64) as i32;

    let mut input: INPUT = unsafe { std::mem::zeroed() };
    input.type_ = INPUT_MOUSE;
    unsafe {
        let mi = input.u.mi_mut();
        mi.dx = abs_x;
        mi.dy = abs_y;
        mi.dwFlags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE;
    }

    *LAST_POINTER_MOVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
    INJECTED_POINTER_MOVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    unsafe {
        SendInput(1, &mut input, size_of::<INPUT>() as i32);
    }
}

fn is_activation_char(c: u32) -> bool {
    matches!(c, 0x0A | 0x0D | 0x20)
}

fn is_activation_vk(vk: u32) -> bool {
    matches!(vk, 0x0D | 0x20)
}

fn is_activation_scancode(sc: u32) -> bool {
    matches!(sc & 0xFF, 0x1C | 0x39)
}

fn note_remote_activation() {
    crate::cm::note_remote_activation();
}

static LAST_POINTER_MOVE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
static INJECTED_POINTER_MOVES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn injected_pointer_moves() -> usize {
    INJECTED_POINTER_MOVES.load(std::sync::atomic::Ordering::SeqCst)
}

pub fn pointer_moved_within(window: std::time::Duration) -> bool {
    LAST_POINTER_MOVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map_or(false, |at| at.elapsed() < window)
}

#[link(name = "user32")]
extern "system" {
    fn GetSystemMetrics(index: i32) -> i32;
}

const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;

fn get_screen_size() -> (i32, i32) {
    unsafe {
        (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
    }
}

#[derive(Debug, Clone, Copy)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

fn mouse_down_now(button: MouseButton) {
    let (flag, data) = match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, 0),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, 0),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, 0),
        MouseButton::Back => (MOUSEEVENTF_XDOWN, XBUTTON1),
        MouseButton::Forward => (MOUSEEVENTF_XDOWN, XBUTTON2),
    };
    send_mouse_event(flag, data);
}

fn mouse_up_now(button: MouseButton) {
    let (flag, data) = match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTUP, 0),
        MouseButton::Right => (MOUSEEVENTF_RIGHTUP, 0),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEUP, 0),
        MouseButton::Back => (MOUSEEVENTF_XUP, XBUTTON1),
        MouseButton::Forward => (MOUSEEVENTF_XUP, XBUTTON2),
    };
    send_mouse_event(flag, data);
}

fn mouse_scroll_now(delta: i32) {
    send_mouse_event(MOUSEEVENTF_WHEEL, delta);
}

fn mouse_hscroll_now(delta: i32) {
    send_mouse_event(MOUSEEVENTF_HWHEEL, delta);
}

fn send_mouse_event(flags: u32, data: i32) {
    let mut input: INPUT = unsafe { std::mem::zeroed() };
    input.type_ = INPUT_MOUSE;
    unsafe {
        let mi = input.u.mi_mut();
        mi.dwFlags = flags;
        mi.mouseData = data as u32;
    }
    unsafe {
        SendInput(1, &mut input, size_of::<INPUT>() as i32);
    }
}

fn key_event_now(scancode: u16, down: bool) {
    HELD_SCANCODES.with(|h| {
        let mut set = h.borrow_mut();
        if down {
            set.insert(scancode);
        } else {
            set.remove(&scancode);
        }
    });
    let mut input: INPUT = unsafe { std::mem::zeroed() };
    input.type_ = INPUT_KEYBOARD;
    unsafe {
        let ki = input.u.ki_mut();
        let (scan, flags) = scan_with_flags(scancode);
        ki.wScan = scan;
        ki.dwFlags = flags | if down { 0 } else { KEYEVENTF_KEYUP };
    }
    unsafe {
        SendInput(1, &mut input, size_of::<INPUT>() as i32);
    }
}

fn vk_event_now(vk: u16, down: bool) {
    HELD_VKS.with(|h| {
        let mut set = h.borrow_mut();
        if down {
            set.insert(vk);
        } else {
            set.remove(&vk);
        }
    });
    let mut input: INPUT = unsafe { std::mem::zeroed() };
    input.type_ = INPUT_KEYBOARD;
    unsafe {
        let ki = input.u.ki_mut();
        ki.wVk = vk;
        ki.dwFlags = vk_flags(vk) | if down { 0 } else { KEYEVENTF_KEYUP };
    }
    unsafe {
        SendInput(1, &mut input, size_of::<INPUT>() as i32);
    }
}

fn unicode_char_down_now(ch: u16) {
    let mut input: INPUT = unsafe { std::mem::zeroed() };
    input.type_ = INPUT_KEYBOARD;
    unsafe {
        let ki = input.u.ki_mut();
        ki.wScan = ch;
        ki.dwFlags = KEYEVENTF_UNICODE;
    }
    unsafe {
        SendInput(1, &mut input, size_of::<INPUT>() as i32);
    }
}

fn unicode_char_up_now(ch: u16) {
    let mut input: INPUT = unsafe { std::mem::zeroed() };
    input.type_ = INPUT_KEYBOARD;
    unsafe {
        let ki = input.u.ki_mut();
        ki.wScan = ch;
        ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
    }
    unsafe {
        SendInput(1, &mut input, size_of::<INPUT>() as i32);
    }
}

fn unicode_sequence_now(text: &str) {
    for ch in text.encode_utf16() {
        unicode_char_down_now(ch);
        unicode_char_up_now(ch);
    }
}

pub fn char_to_vk(ch: char) -> Option<(u16, bool)> {
    let result = unsafe { VkKeyScanW(ch as u16) };
    if result == -1 {
        return None;
    }
    let vk = (result & 0xFF) as u16;
    let shift = (result >> 8) & 0x01 != 0;
    Some((vk, shift))
}

fn vk_to_scancode_event_now(vk: u16, down: bool) {
    if is_extended_vk(vk) {
        vk_event_now(vk, down);
        return;
    }
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    if scan != 0 {
        key_event_now(scan, down);
    } else {
        vk_event_now(vk, down);
    }
}

fn legacy_char_event_now(chr: u32, down: bool, has_modifiers: bool) {
    if let Ok(c) = char::try_from(chr) {
        if has_modifiers {

            if let Some((vk, _shift)) = char_to_vk(c) {
                vk_event_now(vk, down);
            }
        } else if down {

            unicode_char_down_now(c as u16);
        } else {
            unicode_char_up_now(c as u16);
        }
    }
}

fn translate_chr_event_now(code: u32, down: bool) {
    let vk_code = (code >> 16) as u16;
    let scancode = (code & 0xFFFF) as u16;
    if vk_code != 0 {

        vk_event_now(vk_code, down);
    } else if scancode != 0 {

        key_event_now(scancode, down);
    }
}

fn win2win_hotkey_event_now(code: u32, down: bool) {
    let unicode = (code & 0x0000FFFF) as u16;
    if down && unicode != 0 {

        unicode_char_down_now(unicode);
        unicode_char_up_now(unicode);
        return;
    }
    let vk = ((code >> 16) & 0x0000FFFF) as u16;
    if vk != 0 {
        vk_to_scancode_event_now(vk, down);
    }
}

type InputJob = Box<dyn FnOnce() + Send>;

static INPUT_THREAD: std::sync::Mutex<Option<std::sync::mpsc::Sender<InputJob>>> =
    std::sync::Mutex::new(None);

fn on_input_thread<F: FnOnce() + Send + 'static>(job: F) {
    let mut guard = INPUT_THREAD.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let (tx, rx) = std::sync::mpsc::channel::<InputJob>();
        std::thread::spawn(move || {
            crate::platform::try_change_desktop();
            for job in rx {
                if crate::platform::desktop_changed() {
                    crate::platform::try_change_desktop();
                }
                job();
            }
        });
        *guard = Some(tx);
    }
    if let Some(tx) = guard.as_ref() {
        if tx.send(Box::new(job)).is_err() {
            *guard = None;
        }
    }
}

pub fn block_input(block: bool) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    on_input_thread(move || {
        let _ = tx.send(crate::platform::block_input(block));
    });
    rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap_or(false)
}

pub fn release_all_held_keys() {
    on_input_thread(release_all_held_keys_now);
}

pub fn mouse_move_to(x: i32, y: i32) {
    on_input_thread(move || mouse_move_to_now(x, y));
}

pub fn mouse_down(button: MouseButton) {
    if matches!(button, MouseButton::Left | MouseButton::Right) {
        note_remote_activation();
    }
    on_input_thread(move || mouse_down_now(button));
}

pub fn mouse_up(button: MouseButton) {
    if matches!(button, MouseButton::Left | MouseButton::Right) {
        note_remote_activation();
    }
    on_input_thread(move || mouse_up_now(button));
}

pub fn mouse_scroll(delta: i32) {
    on_input_thread(move || mouse_scroll_now(delta));
}

pub fn mouse_hscroll(delta: i32) {
    on_input_thread(move || mouse_hscroll_now(delta));
}

pub fn key_event(scancode: u16, down: bool) {
    if is_activation_scancode(scancode as u32) {
        note_remote_activation();
    }
    on_input_thread(move || key_event_now(scancode, down));
}

pub fn vk_event(vk: u16, down: bool) {
    if is_activation_vk(vk as u32) {
        note_remote_activation();
    }
    on_input_thread(move || vk_event_now(vk, down));
}

pub fn unicode_char_down(ch: u16) {
    if is_activation_char(ch as u32) {
        note_remote_activation();
    }
    on_input_thread(move || unicode_char_down_now(ch));
}

pub fn unicode_char_up(ch: u16) {
    if is_activation_char(ch as u32) {
        note_remote_activation();
    }
    on_input_thread(move || unicode_char_up_now(ch));
}

pub fn unicode_sequence(text: &str) {
    if text.chars().any(|c| is_activation_char(c as u32)) {
        note_remote_activation();
    }
    let text = text.to_string();
    on_input_thread(move || unicode_sequence_now(&text));
}

pub fn vk_to_scancode_event(vk: u16, down: bool) {
    if is_activation_vk(vk as u32) {
        note_remote_activation();
    }
    on_input_thread(move || vk_to_scancode_event_now(vk, down));
}

pub fn legacy_char_event(chr: u32, down: bool, has_modifiers: bool) {
    if (is_activation_char(chr) || is_activation_vk(chr)) {
        note_remote_activation();
    }
    on_input_thread(move || legacy_char_event_now(chr, down, has_modifiers));
}

pub fn translate_chr_event(code: u32, down: bool) {
    if (is_activation_vk(code >> 16) || is_activation_scancode(code & 0xFFFF)) {
        note_remote_activation();
    }
    on_input_thread(move || translate_chr_event_now(code, down));
}

pub fn win2win_hotkey_event(code: u32, down: bool) {
    if (is_activation_vk(code >> 16) || is_activation_char(code & 0xFFFF)) {
        note_remote_activation();
    }
    on_input_thread(move || win2win_hotkey_event_now(code, down));
}
