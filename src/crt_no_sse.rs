const DEFAULT_SECURITY_COOKIE: usize = 0xBB40_E64E;

extern "C" {
    static mut __security_cookie: usize;
    static mut __security_cookie_complement: usize;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetSystemTimeAsFileTime(time: *mut u64);
    fn GetCurrentProcessId() -> u32;
    fn GetCurrentThreadId() -> u32;
    fn GetTickCount() -> u32;
    fn QueryPerformanceCounter(count: *mut i64) -> i32;
}

#[no_mangle]
pub unsafe extern "C" fn __security_init_cookie() {
    if __security_cookie != DEFAULT_SECURITY_COOKIE {
        __security_cookie_complement = !__security_cookie;
        return;
    }
    let mut file_time = 0u64;
    GetSystemTimeAsFileTime(&mut file_time);
    let mut cookie = (file_time as usize) ^ ((file_time >> 32) as usize);
    cookie ^= GetCurrentThreadId() as usize;
    cookie ^= GetCurrentProcessId() as usize;
    cookie ^= GetTickCount() as usize;
    let mut counter = 0i64;
    QueryPerformanceCounter(&mut counter);
    cookie ^= (counter as usize) ^ (((counter as u64) >> 32) as usize);
    cookie ^= &cookie as *const usize as usize;
    if cookie == DEFAULT_SECURITY_COOKIE {
        cookie = DEFAULT_SECURITY_COOKIE + 1;
    } else if cookie & 0xFFFF_0000 == 0 {
        cookie |= (cookie | 0x4711) << 16;
    }
    __security_cookie = cookie;
    __security_cookie_complement = !cookie;
}

#[no_mangle]
pub extern "C" fn fabs(x: f64) -> f64 {
    libm::fabs(x)
}

#[no_mangle]
pub extern "C" fn ceil(x: f64) -> f64 {
    libm::ceil(x)
}

#[no_mangle]
pub extern "C" fn floor(x: f64) -> f64 {
    libm::floor(x)
}

#[no_mangle]
pub extern "C" fn trunc(x: f64) -> f64 {
    libm::trunc(x)
}

#[no_mangle]
pub extern "C" fn round(x: f64) -> f64 {
    libm::round(x)
}

#[no_mangle]
pub extern "C" fn sqrt(x: f64) -> f64 {
    libm::sqrt(x)
}

#[no_mangle]
pub extern "C" fn sin(x: f64) -> f64 {
    libm::sin(x)
}

#[no_mangle]
pub extern "C" fn cos(x: f64) -> f64 {
    libm::cos(x)
}

#[no_mangle]
pub extern "C" fn tan(x: f64) -> f64 {
    libm::tan(x)
}

#[no_mangle]
pub extern "C" fn acos(x: f64) -> f64 {
    libm::acos(x)
}

#[no_mangle]
pub extern "C" fn exp(x: f64) -> f64 {
    libm::exp(x)
}

#[no_mangle]
pub extern "C" fn log(x: f64) -> f64 {
    libm::log(x)
}

#[no_mangle]
pub extern "C" fn log10(x: f64) -> f64 {
    libm::log10(x)
}

#[no_mangle]
pub extern "C" fn pow(x: f64, y: f64) -> f64 {
    libm::pow(x, y)
}

#[no_mangle]
pub extern "C" fn atan2(x: f64, y: f64) -> f64 {
    libm::atan2(x, y)
}

#[no_mangle]
pub extern "C" fn fmod(x: f64, y: f64) -> f64 {
    libm::fmod(x, y)
}

#[no_mangle]
pub extern "C" fn fmax(x: f64, y: f64) -> f64 {
    libm::fmax(x, y)
}

#[no_mangle]
pub extern "C" fn fmin(x: f64, y: f64) -> f64 {
    libm::fmin(x, y)
}

#[no_mangle]
pub extern "C" fn _hypot(x: f64, y: f64) -> f64 {
    libm::hypot(x, y)
}

#[no_mangle]
pub extern "C" fn roundf(x: f32) -> f32 {
    libm::roundf(x)
}

#[no_mangle]
pub extern "C" fn fmaxf(x: f32, y: f32) -> f32 {
    libm::fmaxf(x, y)
}

#[no_mangle]
pub extern "C" fn fminf(x: f32, y: f32) -> f32 {
    libm::fminf(x, y)
}

#[no_mangle]
pub extern "C" fn _hypotf(x: f32, y: f32) -> f32 {
    libm::hypotf(x, y)
}
