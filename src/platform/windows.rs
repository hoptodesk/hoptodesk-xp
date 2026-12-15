
use std::mem::size_of;
use winapi::shared::minwindef::{BOOL, DWORD, FALSE, TRUE, UINT};
use winapi::shared::windef::{HBITMAP, HICON, POINT};

#[repr(C)]
struct CURSORINFO {
    cb_size: DWORD,
    flags: DWORD,
    h_cursor: HICON,
    pt_screen_pos: POINT,
}

#[repr(C)]
struct ICONINFO {
    f_icon: BOOL,
    x_hotspot: DWORD,
    y_hotspot: DWORD,
    hbm_mask: HBITMAP,
    hbm_color: HBITMAP,
}

extern "system" {
    fn GetCursorInfo(pci: *mut CURSORINFO) -> BOOL;
    fn GetIconInfo(hIcon: HICON, piconinfo: *mut ICONINFO) -> BOOL;
    fn CopyIcon(hIcon: HICON) -> HICON;
    fn DestroyIcon(hIcon: HICON) -> BOOL;
    fn BlockInput(fBlockIt: BOOL) -> BOOL;
    fn OpenInputDesktop(dwFlags: DWORD, fInherit: BOOL, dwDesiredAccess: DWORD) -> *mut std::ffi::c_void;
    fn SetThreadDesktop(hDesktop: *mut std::ffi::c_void) -> BOOL;
    fn CloseDesktop(hDesktop: *mut std::ffi::c_void) -> BOOL;
}

const CURSOR_SHOWING: DWORD = 0x00000001;

pub struct CursorState {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub cursor_handle: usize,
}

pub fn get_cursor() -> Option<CursorState> {
    unsafe {
        let mut ci: CURSORINFO = std::mem::zeroed();
        ci.cb_size = size_of::<CURSORINFO>() as DWORD;
        if GetCursorInfo(&mut ci) == FALSE {
            return None;
        }
        Some(CursorState {
            x: ci.pt_screen_pos.x,
            y: ci.pt_screen_pos.y,
            visible: (ci.flags & CURSOR_SHOWING) != 0,
            cursor_handle: ci.h_cursor as usize,
        })
    }
}

pub struct CursorData {
    pub id: u64,
    pub hotx: i32,
    pub hoty: i32,
    pub width: i32,
    pub height: i32,
    pub colors: Vec<u8>,
}

pub fn get_cursor_data(cursor_handle: usize) -> Option<CursorData> {
    use winapi::um::wingdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, RGBQUAD,
    };

    unsafe {
        let hcursor = cursor_handle as HICON;
        let hicon = CopyIcon(hcursor);
        if hicon.is_null() {
            return None;
        }

        let mut ii: ICONINFO = std::mem::zeroed();
        if GetIconInfo(hicon, &mut ii) == FALSE {
            DestroyIcon(hicon);
            return None;
        }

        let mut bmp: winapi::um::wingdi::BITMAP = std::mem::zeroed();
        if winapi::um::wingdi::GetObjectW(
            ii.hbm_mask as _,
            size_of::<winapi::um::wingdi::BITMAP>() as i32,
            &mut bmp as *mut _ as _,
        ) == 0
        {
            cleanup_icon_info(&ii, hicon);
            return None;
        }

        let width = bmp.bmWidth;
        let height = if ii.hbm_color.is_null() {
            bmp.bmHeight / 2
        } else {
            bmp.bmHeight
        };

        if width <= 0 || height <= 0 || width > 256 || height > 256 {
            cleanup_icon_info(&ii, hicon);
            return None;
        }

        let mut colors = vec![0u8; (width * height * 4) as usize];

        if !ii.hbm_color.is_null() {

            let hdc = CreateCompatibleDC(std::ptr::null_mut());
            if hdc.is_null() {
                cleanup_icon_info(&ii, hicon);
                return None;
            }

            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as _,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [RGBQUAD {
                    rgbBlue: 0,
                    rgbGreen: 0,
                    rgbRed: 0,
                    rgbReserved: 0,
                }],
            };

            GetDIBits(
                hdc,
                ii.hbm_color,
                0,
                height as _,
                colors.as_mut_ptr() as _,
                &mut bmi as _,
                DIB_RGB_COLORS,
            );

            let mask_size = (width * height) as usize;
            let mut mask = vec![0u8; mask_size * 4];
            bmi.bmiHeader.biHeight = -height;
            GetDIBits(
                hdc,
                ii.hbm_mask,
                0,
                height as _,
                mask.as_mut_ptr() as _,
                &mut bmi as _,
                DIB_RGB_COLORS,
            );

            for i in 0..mask_size {
                let mask_val = mask[i * 4];
                if mask_val == 0 {
                    colors[i * 4 + 3] = 255;
                }

            }

            DeleteDC(hdc);
        } else {

            let hdc = CreateCompatibleDC(std::ptr::null_mut());
            if hdc.is_null() {
                cleanup_icon_info(&ii, hicon);
                return None;
            }

            let full_height = bmp.bmHeight;
            let mut full_mask = vec![0u8; (width * full_height * 4) as usize];

            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as _,
                    biWidth: width,
                    biHeight: -full_height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [RGBQUAD {
                    rgbBlue: 0,
                    rgbGreen: 0,
                    rgbRed: 0,
                    rgbReserved: 0,
                }],
            };

            GetDIBits(
                hdc,
                ii.hbm_mask,
                0,
                full_height as _,
                full_mask.as_mut_ptr() as _,
                &mut bmi as _,
                DIB_RGB_COLORS,
            );

            let pixel_count = (width * height) as usize;
            for i in 0..pixel_count {
                let and_val = full_mask[i * 4];
                let xor_offset = pixel_count * 4;
                let xor_val = full_mask[xor_offset + i * 4];

                if and_val == 0 && xor_val == 0 {

                    colors[i * 4] = 0;
                    colors[i * 4 + 1] = 0;
                    colors[i * 4 + 2] = 0;
                    colors[i * 4 + 3] = 255;
                } else if and_val == 0xFF && xor_val == 0xFF {

                    colors[i * 4] = 255;
                    colors[i * 4 + 1] = 255;
                    colors[i * 4 + 2] = 255;
                    colors[i * 4 + 3] = 255;
                } else if and_val == 0xFF && xor_val == 0 {

                    colors[i * 4] = 0;
                    colors[i * 4 + 1] = 0;
                    colors[i * 4 + 2] = 0;
                    colors[i * 4 + 3] = 0;
                } else {

                    colors[i * 4] = 255;
                    colors[i * 4 + 1] = 255;
                    colors[i * 4 + 2] = 255;
                    colors[i * 4 + 3] = 128;
                }
            }

            DeleteDC(hdc);
        }

        let data = CursorData {
            id: cursor_handle as u64,
            hotx: ii.x_hotspot as i32,
            hoty: ii.y_hotspot as i32,
            width,
            height,
            colors,
        };

        cleanup_icon_info(&ii, hicon);
        Some(data)
    }
}

unsafe fn cleanup_icon_info(ii: &ICONINFO, hicon: HICON) {
    use winapi::um::wingdi::DeleteObject;
    if !ii.hbm_mask.is_null() {
        DeleteObject(ii.hbm_mask as _);
    }
    if !ii.hbm_color.is_null() {
        DeleteObject(ii.hbm_color as _);
    }
    DestroyIcon(hicon);
}

pub fn block_input(block: bool) -> bool {
    unsafe { BlockInput(if block { TRUE } else { FALSE }) != FALSE }
}

const DESKTOP_SWITCHDESKTOP: DWORD = 0x0100;
const GENERIC_ALL: DWORD = 0x10000000;

pub fn try_change_desktop() -> bool {
    unsafe {
        let hdesk = OpenInputDesktop(0, FALSE, GENERIC_ALL);
        if hdesk.is_null() {
            return false;
        }
        let result = SetThreadDesktop(hdesk) != FALSE;
        CloseDesktop(hdesk);
        result
    }
}

pub fn get_clipboard_text() -> Option<String> {
    use winapi::um::winuser::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, CF_UNICODETEXT,
    };
    use winapi::um::winbase::{GlobalLock, GlobalUnlock};

    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == FALSE {
            return None;
        }
        if OpenClipboard(std::ptr::null_mut()) == FALSE {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            CloseClipboard();
            return None;
        }
        let ptr = GlobalLock(handle) as *const u16;
        if ptr.is_null() {
            CloseClipboard();
            return None;
        }

        let mut len = 0;
        while *ptr.add(len) != 0 {
            len += 1;
            if len > 1024 * 1024 {
                break;
            }
        }

        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);

        GlobalUnlock(handle);
        CloseClipboard();
        Some(text)
    }
}

pub fn set_clipboard_text(text: &str) -> bool {
    use winapi::um::winuser::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData, CF_UNICODETEXT,
    };
    use winapi::um::winbase::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let size = wide.len() * 2;

    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == FALSE {
            return false;
        }
        EmptyClipboard();

        let hmem = GlobalAlloc(GMEM_MOVEABLE, size);
        if hmem.is_null() {
            CloseClipboard();
            return false;
        }

        let ptr = GlobalLock(hmem) as *mut u16;
        if ptr.is_null() {
            CloseClipboard();
            return false;
        }

        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        GlobalUnlock(hmem);

        SetClipboardData(CF_UNICODETEXT, hmem);
        CloseClipboard();
        true
    }
}

fn build_cf_html(fragment: &str) -> Vec<u8> {
    let pre = "<html>\r\n<body>\r\n<!--StartFragment-->";
    let post = "<!--EndFragment-->\r\n</body>\r\n</html>";
    let header_len = format!(
        "Version:0.9\r\nStartHTML:{:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\n",
        0, 0, 0, 0
    )
    .len();
    let start_html = header_len;
    let start_fragment = start_html + pre.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + post.len();
    let header = format!(
        "Version:0.9\r\nStartHTML:{:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\n",
        start_html, end_html, start_fragment, end_fragment
    );
    let mut out = Vec::with_capacity(end_html + 1);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(pre.as_bytes());
    out.extend_from_slice(fragment.as_bytes());
    out.extend_from_slice(post.as_bytes());
    out.push(0);
    out
}

pub fn set_clipboard_text_and_html(text: &str, html: Option<&str>) -> bool {
    use winapi::um::winbase::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use winapi::um::winuser::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
        CF_UNICODETEXT,
    };

    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == FALSE {
            return false;
        }
        EmptyClipboard();

        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let text_size = wide.len() * 2;
        let htext = GlobalAlloc(GMEM_MOVEABLE, text_size);
        if !htext.is_null() {
            let ptr = GlobalLock(htext) as *mut u16;
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                GlobalUnlock(htext);
                SetClipboardData(CF_UNICODETEXT, htext);
            }
        }

        if let Some(html) = html {
            let fmt_name: Vec<u16> = "HTML Format"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let cf_html = RegisterClipboardFormatW(fmt_name.as_ptr());
            if cf_html != 0 {
                let bytes = build_cf_html(html);
                let hhtml = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
                if !hhtml.is_null() {
                    let ptr = GlobalLock(hhtml) as *mut u8;
                    if !ptr.is_null() {
                        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
                        GlobalUnlock(hhtml);
                        SetClipboardData(cf_html, hhtml);
                    }
                }
            }
        }

        CloseClipboard();
        true
    }
}

pub fn get_clipboard_file_paths() -> Option<Vec<String>> {
    use winapi::um::winuser::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use winapi::um::winbase::{GlobalLock, GlobalUnlock, GlobalSize};

    const CF_HDROP: UINT = 15;

    unsafe {
        if IsClipboardFormatAvailable(CF_HDROP) == FALSE {
            return None;
        }
        if OpenClipboard(std::ptr::null_mut()) == FALSE {
            return None;
        }
        let handle = GetClipboardData(CF_HDROP);
        if handle.is_null() {
            CloseClipboard();
            return None;
        }
        let ptr = GlobalLock(handle) as *const u8;
        if ptr.is_null() {
            CloseClipboard();
            return None;
        }
        let mem_size = GlobalSize(handle);
        if mem_size < 20 {
            GlobalUnlock(handle);
            CloseClipboard();
            return None;
        }

        let p_files = *(ptr as *const u32) as usize;
        let f_wide = *(ptr.add(16) as *const i32);

        let mut paths = Vec::new();

        if f_wide != 0 {
            let start = ptr.add(p_files) as *const u16;
            let max_u16 = (mem_size - p_files) / 2;
            let mut pos = 0usize;
            while pos < max_u16 {
                if *start.add(pos) == 0 {
                    break;
                }
                let mut len = 0;
                while pos + len < max_u16 && *start.add(pos + len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(start.add(pos), len);
                paths.push(String::from_utf16_lossy(slice));
                pos += len + 1;
            }
        } else {
            let start = ptr.add(p_files);
            let max_bytes = mem_size - p_files;
            let mut pos = 0usize;
            while pos < max_bytes {
                if *start.add(pos) == 0 {
                    break;
                }
                let mut len = 0;
                while pos + len < max_bytes && *start.add(pos + len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(start.add(pos), len);
                if let Ok(s) = std::str::from_utf8(slice) {
                    paths.push(s.to_string());
                }
                pos += len + 1;
            }
        }

        GlobalUnlock(handle);
        CloseClipboard();
        if paths.is_empty() {
            None
        } else {
            Some(paths)
        }
    }
}

pub fn set_clipboard_files(paths: &[String]) -> bool {
    use winapi::um::winuser::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use winapi::um::winbase::{GlobalAlloc, GlobalFree, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT};

    const CF_HDROP: UINT = 15;

    if paths.is_empty() {
        return false;
    }

    let mut wide_data: Vec<u16> = Vec::new();
    for path in paths {
        let wide: Vec<u16> = path.encode_utf16().collect();
        wide_data.extend_from_slice(&wide);
        wide_data.push(0);
    }
    wide_data.push(0);

    let header_size = 20usize;
    let total_size = header_size + wide_data.len() * 2;

    unsafe {
        let mut opened = false;
        for _ in 0..10 {
            if OpenClipboard(std::ptr::null_mut()) != FALSE {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !opened {
            return false;
        }
        EmptyClipboard();

        let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_size);
        if hmem.is_null() {
            CloseClipboard();
            return false;
        }

        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            CloseClipboard();
            return false;
        }

        *(ptr as *mut u32) = header_size as u32;

        *(ptr.add(16) as *mut i32) = 1;

        let dest = ptr.add(header_size) as *mut u16;
        std::ptr::copy_nonoverlapping(wide_data.as_ptr(), dest, wide_data.len());

        GlobalUnlock(hmem);
        if SetClipboardData(CF_HDROP, hmem).is_null() {
            GlobalFree(hmem);
            CloseClipboard();
            return false;
        }
        CloseClipboard();
        true
    }
}

pub fn get_cursor_pos() -> Option<(i32, i32)> {
    unsafe {
        let mut pt: POINT = std::mem::zeroed();
        extern "system" {
            fn GetCursorPos(lpPoint: *mut POINT) -> BOOL;
        }
        if GetCursorPos(&mut pt) == FALSE {
            return None;
        }
        Some((pt.x, pt.y))
    }
}

pub fn console_user_profile_dir() -> Option<String> {
    use winapi::shared::ntdef::HANDLE;
    #[link(name = "kernel32")]
    extern "system" {
        fn WTSGetActiveConsoleSessionId() -> DWORD;
    }
    #[link(name = "wtsapi32")]
    extern "system" {
        fn WTSQueryUserToken(session_id: DWORD, token: *mut HANDLE) -> BOOL;
    }
    #[link(name = "userenv")]
    extern "system" {
        fn GetUserProfileDirectoryW(token: HANDLE, dir: *mut u16, size: *mut DWORD) -> BOOL;
    }
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        if session == 0xFFFF_FFFF {
            return None;
        }
        let mut token: HANDLE = std::ptr::null_mut();
        if WTSQueryUserToken(session, &mut token) == FALSE || token.is_null() {
            return None;
        }
        let mut buf = [0u16; 520];
        let mut size = buf.len() as DWORD;
        let ok = GetUserProfileDirectoryW(token, buf.as_mut_ptr(), &mut size) != FALSE;
        winapi::um::handleapi::CloseHandle(token);
        if !ok {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len]))
    }
}

pub fn with_desktop<T>(name: Option<&str>, f: impl FnOnce() -> T) -> Option<T> {
    use winapi::um::processthreadsapi::GetCurrentThreadId;
    use winapi::um::winuser::{GetThreadDesktop, OpenDesktopW};
    unsafe {
        let hdesk = match name {
            Some(name) => {
                let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
                OpenDesktopW(wide.as_ptr(), 0, FALSE, GENERIC_ALL) as *mut std::ffi::c_void
            }
            None => OpenInputDesktop(0, FALSE, GENERIC_ALL),
        };
        if hdesk.is_null() {
            return None;
        }
        let original = GetThreadDesktop(GetCurrentThreadId()) as *mut std::ffi::c_void;
        let result = if SetThreadDesktop(hdesk) != FALSE {
            let out = f();
            if !original.is_null() {
                SetThreadDesktop(original);
            }
            Some(out)
        } else {
            None
        };
        CloseDesktop(hdesk);
        result
    }
}

pub enum ConsoleSpawn {
    Started,
    NotSystem,
    NoUser,
}

pub fn spawn_in_console_session(exe: &str, args: &str) -> ConsoleSpawn {
    use winapi::shared::ntdef::HANDLE;
    use winapi::um::errhandlingapi::GetLastError;
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::processthreadsapi::{CreateProcessAsUserW, PROCESS_INFORMATION, STARTUPINFOW};
    #[link(name = "kernel32")]
    extern "system" {
        fn WTSGetActiveConsoleSessionId() -> DWORD;
    }
    #[link(name = "wtsapi32")]
    extern "system" {
        fn WTSQueryUserToken(session_id: DWORD, token: *mut HANDLE) -> BOOL;
    }
    #[link(name = "userenv")]
    extern "system" {
        fn CreateEnvironmentBlock(env: *mut *mut std::ffi::c_void, token: HANDLE, inherit: BOOL) -> BOOL;
        fn DestroyEnvironmentBlock(env: *mut std::ffi::c_void) -> BOOL;
    }
    const ERROR_PRIVILEGE_NOT_HELD: DWORD = 1314;
    const CREATE_UNICODE_ENVIRONMENT: DWORD = 0x0000_0400;
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        if session == 0xFFFF_FFFF {
            return ConsoleSpawn::NoUser;
        }
        let mut token: HANDLE = std::ptr::null_mut();
        if WTSQueryUserToken(session, &mut token) == FALSE || token.is_null() {
            return if GetLastError() == ERROR_PRIVILEGE_NOT_HELD {
                ConsoleSpawn::NotSystem
            } else {
                ConsoleSpawn::NoUser
            };
        }
        let mut cmd: Vec<u16> = format!("\"{}\" {}", exe, args)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(std::iter::once(0)).collect();
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = size_of::<STARTUPINFOW>() as DWORD;
        si.lpDesktop = desktop.as_mut_ptr();
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let mut env: *mut std::ffi::c_void = std::ptr::null_mut();
        if CreateEnvironmentBlock(&mut env, token, FALSE) == FALSE {
            env = std::ptr::null_mut();
        }
        let ok = CreateProcessAsUserW(
            token,
            std::ptr::null(),
            cmd.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            FALSE,
            CREATE_UNICODE_ENVIRONMENT,
            env as _,
            std::ptr::null(),
            &mut si,
            &mut pi,
        ) != FALSE;
        if !env.is_null() {
            DestroyEnvironmentBlock(env);
        }
        CloseHandle(token);
        if ok {
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            ConsoleSpawn::Started
        } else {
            ConsoleSpawn::NoUser
        }
    }
}

pub fn send_ctrl_alt_del() -> bool {
    use winapi::um::winuser::{FindWindowW, PostMessageW, MOD_ALT, MOD_CONTROL, VK_DELETE, WM_HOTKEY};
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    std::thread::spawn(|| {
        with_desktop(Some("Winlogon"), || unsafe {
            let hwnd = FindWindowW(wide("SAS window class").as_ptr(), wide("SAS window").as_ptr());
            if hwnd.is_null() {
                return false;
            }
            let lparam = ((VK_DELETE as isize) << 16) | (MOD_ALT | MOD_CONTROL) as isize;
            PostMessageW(hwnd, WM_HOTKEY, 0, lparam) != FALSE
        })
        .unwrap_or(false)
    })
    .join()
    .unwrap_or(false)
}

pub fn lock_screen() {
    extern "system" {
        fn LockWorkStation() -> BOOL;
    }
    unsafe {
        LockWorkStation();
    }
}

thread_local! {
    static LAST_DESKTOP_INPUT: std::cell::Cell<*mut std::ffi::c_void> =
        std::cell::Cell::new(std::ptr::null_mut());
}

pub fn desktop_changed() -> bool {
    unsafe {
        let hdesk = OpenInputDesktop(0, FALSE, DESKTOP_SWITCHDESKTOP);
        if hdesk.is_null() {
            return true;
        }
        let last = LAST_DESKTOP_INPUT.with(|l| l.replace(hdesk));
        CloseDesktop(hdesk);
        !last.is_null() && hdesk != last
    }
}

pub fn set_prevent_sleep(prevent: bool) {

    const ES_CONTINUOUS: DWORD = 0x80000000;
    const ES_SYSTEM_REQUIRED: DWORD = 0x00000001;
    const ES_DISPLAY_REQUIRED: DWORD = 0x00000002;

    extern "system" {
        fn SetThreadExecutionState(esFlags: DWORD) -> DWORD;
    }

    unsafe {
        if prevent {
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        } else {
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

pub fn get_double_click_time() -> u32 {
    extern "system" {
        fn GetDoubleClickTime() -> UINT;
    }
    unsafe { GetDoubleClickTime() }
}

pub fn wide_string(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[repr(C)]
struct PROCESSENTRY32 {
    dw_size: DWORD,
    cnt_usage: DWORD,
    th32_process_id: DWORD,
    th32_default_heap_id: usize,
    th32_module_id: DWORD,
    cnt_threads: DWORD,
    th32_parent_process_id: DWORD,
    pc_pri_class_base: i32,
    dw_flags: DWORD,
    sz_exe_file: [u8; 260],
}

extern "system" {
    fn CreateToolhelp32Snapshot(dwFlags: DWORD, th32ProcessID: DWORD) -> *mut std::ffi::c_void;
    fn Process32First(hSnapshot: *mut std::ffi::c_void, lppe: *mut PROCESSENTRY32) -> BOOL;
    fn Process32Next(hSnapshot: *mut std::ffi::c_void, lppe: *mut PROCESSENTRY32) -> BOOL;
}

const TH32CS_SNAPPROCESS: DWORD = 0x00000002;

pub fn is_exe_running(exe_name: &str) -> bool {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() || snapshot == -1isize as *mut std::ffi::c_void {
            return false;
        }

        let mut pe32: PROCESSENTRY32 = std::mem::zeroed();
        pe32.dw_size = size_of::<PROCESSENTRY32>() as DWORD;

        if Process32First(snapshot, &mut pe32) != FALSE {
            loop {
                let name = std::ffi::CStr::from_ptr(pe32.sz_exe_file.as_ptr() as *const i8)
                    .to_string_lossy();
                if name.to_lowercase() == exe_name.to_lowercase() {
                    CloseHandle(snapshot);
                    return true;
                }
                if Process32Next(snapshot, &mut pe32) == FALSE {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
        false
    }
}

pub fn get_current_process_session_id() -> Option<u32> {
    extern "system" {
        fn GetCurrentProcessId() -> DWORD;
        fn ProcessIdToSessionId(dwProcessId: DWORD, pSessionId: *mut DWORD) -> BOOL;
    }
    let mut sid: DWORD = 0;
    unsafe {
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) != FALSE {
            Some(sid)
        } else {
            None
        }
    }
}

#[repr(C)]
struct DEVMODEW {
    dm_device_name: [u16; 32],
    dm_spec_version: u16,
    dm_driver_version: u16,
    dm_size: u16,
    dm_driver_extra: u16,
    dm_fields: DWORD,

    dm_position_x: i32,
    dm_position_y: i32,
    dm_display_orientation: DWORD,
    dm_display_fixed_output: DWORD,

    dm_color: i16,
    dm_duplex: i16,
    dm_y_resolution: i16,
    dm_tt_option: i16,
    dm_collate: i16,
    dm_form_name: [u16; 32],
    dm_log_pixels: u16,
    dm_bits_per_pel: DWORD,
    dm_pels_width: DWORD,
    dm_pels_height: DWORD,
    dm_display_flags: DWORD,
    dm_display_frequency: DWORD,

    dm_icm_method: DWORD,
    dm_icm_intent: DWORD,
    dm_media_type: DWORD,
    dm_dither_type: DWORD,
    dm_reserved1: DWORD,
    dm_reserved2: DWORD,
    dm_panning_width: DWORD,
    dm_panning_height: DWORD,
}

extern "system" {
    fn EnumDisplaySettingsW(
        lpszDeviceName: *const u16,
        iModeNum: DWORD,
        lpDevMode: *mut DEVMODEW,
    ) -> BOOL;
    fn ChangeDisplaySettingsExW(
        lpszDeviceName: *const u16,
        lpDevMode: *mut DEVMODEW,
        hwnd: *mut std::ffi::c_void,
        dwflags: DWORD,
        lParam: *mut std::ffi::c_void,
    ) -> i32;
}

const ENUM_CURRENT_SETTINGS: DWORD = 0xFFFFFFFF;
const DM_PELSWIDTH: DWORD = 0x00080000;
const DM_PELSHEIGHT: DWORD = 0x00100000;
const CDS_UPDATEREGISTRY: DWORD = 0x00000001;
const CDS_GLOBAL: DWORD = 0x00000008;
const CDS_RESET: DWORD = 0x40000000;
const DISP_CHANGE_SUCCESSFUL: i32 = 0;

pub struct DisplayResolution {
    pub width: u32,
    pub height: u32,
}

pub fn current_resolution() -> Option<DisplayResolution> {
    unsafe {
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dm_size = size_of::<DEVMODEW>() as u16;
        if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut dm) == FALSE {
            return None;
        }
        Some(DisplayResolution {
            width: dm.dm_pels_width,
            height: dm.dm_pels_height,
        })
    }
}

pub fn available_resolutions() -> Vec<DisplayResolution> {
    let mut v = Vec::new();
    unsafe {
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dm_size = size_of::<DEVMODEW>() as u16;
        let mut num = 0u32;
        loop {
            if EnumDisplaySettingsW(std::ptr::null(), num, &mut dm) == FALSE {
                break;
            }
            let r = DisplayResolution {
                width: dm.dm_pels_width,
                height: dm.dm_pels_height,
            };
            if !v.iter().any(|x: &DisplayResolution| x.width == r.width && x.height == r.height) {
                v.push(r);
            }
            num += 1;
        }
    }
    v
}

pub fn change_resolution(width: u32, height: u32) -> bool {
    unsafe {
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dm_size = size_of::<DEVMODEW>() as u16;
        dm.dm_pels_width = width;
        dm.dm_pels_height = height;
        dm.dm_fields = DM_PELSWIDTH | DM_PELSHEIGHT;
        ChangeDisplaySettingsExW(
            std::ptr::null(),
            &mut dm,
            std::ptr::null_mut(),
            CDS_UPDATEREGISTRY | CDS_GLOBAL | CDS_RESET,
            std::ptr::null_mut(),
        ) == DISP_CHANGE_SUCCESSFUL
    }
}

pub fn is_elevated() -> bool {
    extern "system" {
        fn IsUserAnAdmin() -> BOOL;
    }
    unsafe { IsUserAnAdmin() != FALSE }
}

pub fn get_username() -> String {
    std::env::var("USERNAME").unwrap_or_default()
}

pub fn get_hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "XP-PC".into())
}

pub fn is_installed() -> bool {
    crate::install::is_installed()
}

extern "system" {
    fn CloseHandle(hObject: *mut std::ffi::c_void) -> BOOL;
}

#[repr(C)]
struct FileTimeU64 {
    lo: u32,
    hi: u32,
}

fn filetime_to_u64(t: &FileTimeU64) -> u64 {
    ((t.hi as u64) << 32) | t.lo as u64
}

pub fn get_cpu_times() -> Option<(u64, u64, u64)> {
    extern "system" {
        fn GetSystemTimes(
            lpIdleTime: *mut FileTimeU64,
            lpKernelTime: *mut FileTimeU64,
            lpUserTime: *mut FileTimeU64,
        ) -> BOOL;
    }
    let mut idle = FileTimeU64 { lo: 0, hi: 0 };
    let mut kernel = FileTimeU64 { lo: 0, hi: 0 };
    let mut user = FileTimeU64 { lo: 0, hi: 0 };
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == FALSE {
        return None;
    }
    Some((
        filetime_to_u64(&idle),
        filetime_to_u64(&kernel),
        filetime_to_u64(&user),
    ))
}

pub fn get_mem_pct() -> i64 {
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }
    extern "system" {
        fn GlobalMemoryStatusEx(lpBuffer: *mut MemoryStatusEx) -> BOOL;
    }
    let mut ms = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    let ok = unsafe { GlobalMemoryStatusEx(&mut ms) };
    if ok == FALSE {
        return 0;
    }
    (ms.dw_memory_load as i64).clamp(0, 100)
}

pub fn get_disk_pct() -> i64 {
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> BOOL;
    }
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let path: Vec<u16> = format!("{}\\", drive)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut avail: u64 = 0;
    let mut total: u64 = 0;
    let mut free: u64 = 0;
    let ok = unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut avail, &mut total, &mut free) };
    if ok == FALSE || total == 0 {
        return 0;
    }
    ((total.saturating_sub(free)).saturating_mul(100) / total).min(100) as i64
}
