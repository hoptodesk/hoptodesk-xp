use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const FREE_WRONG_CODES: u32 = 10;
const FIRST_LOCK_MS: i64 = 60_000;
const MAX_LOCK_MS: i64 = 3_600_000;
const QUIET_RESET_MS: i64 = 86_400_000;
pub const DEVICE_LOCKED_MSG: &str = "Too many wrong attempts";

#[derive(Debug, PartialEq)]
pub enum TfaVerdict {
    DeviceLocked,
    Right,
    Wrong,
}

#[derive(Default)]
struct TfaDeviceGuard {
    wrong_codes: u32,
    last_wrong_ms: i64,
    locked_until_ms: i64,
}

impl TfaDeviceGuard {
    const fn new() -> Self {
        Self { wrong_codes: 0, last_wrong_ms: 0, locked_until_ms: 0 }
    }

    fn check(&mut self, now_ms: i64, code_is_right: impl FnOnce() -> bool) -> TfaVerdict {
        if now_ms < self.locked_until_ms {
            return TfaVerdict::DeviceLocked;
        }
        if code_is_right() {
            *self = Self::default();
            return TfaVerdict::Right;
        }
        self.record_wrong_code(now_ms);
        TfaVerdict::Wrong
    }

    fn record_wrong_code(&mut self, now_ms: i64) {
        if now_ms - self.last_wrong_ms >= QUIET_RESET_MS {
            self.wrong_codes = 0;
        }
        self.wrong_codes = self.wrong_codes.saturating_add(1);
        self.last_wrong_ms = now_ms;
        if self.wrong_codes >= FREE_WRONG_CODES {
            let doublings = (self.wrong_codes - FREE_WRONG_CODES).min(6);
            self.locked_until_ms = now_ms + (FIRST_LOCK_MS << doublings).min(MAX_LOCK_MS);
        }
    }
}

static GUARD: Mutex<TfaDeviceGuard> = Mutex::new(TfaDeviceGuard::new());
static CLOCK_START: OnceLock<Instant> = OnceLock::new();

pub fn check_code(code_is_right: impl FnOnce() -> bool) -> TfaVerdict {
    let now_ms = CLOCK_START.get_or_init(Instant::now).elapsed().as_millis() as i64;
    let mut guard = GUARD.lock().unwrap_or_else(|e| e.into_inner());
    guard.check(now_ms, code_is_right)
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: i64 = 1_000_000_000;

    fn wrong(guard: &mut TfaDeviceGuard, now: i64) -> TfaVerdict {
        guard.check(now, || false)
    }

    fn not_checked() -> bool {
        panic!("a code was checked while the device was locked")
    }

    #[test]
    fn tenth_wrong_code_locks_the_device_for_a_minute() {
        let mut guard = TfaDeviceGuard::default();
        for i in 0..FREE_WRONG_CODES {
            assert_eq!(wrong(&mut guard, START + i as i64), TfaVerdict::Wrong);
        }
        let last = START + FREE_WRONG_CODES as i64 - 1;
        assert_eq!(guard.check(last + 59_999, not_checked), TfaVerdict::DeviceLocked);
        assert_eq!(wrong(&mut guard, last + 60_000), TfaVerdict::Wrong);
    }

    #[test]
    fn nine_wrong_codes_leave_the_device_open() {
        let mut guard = TfaDeviceGuard::default();
        for i in 0..FREE_WRONG_CODES - 1 {
            wrong(&mut guard, START + i as i64);
        }
        assert_eq!(guard.check(START + 100, || true), TfaVerdict::Right);
    }

    #[test]
    fn each_further_wrong_code_doubles_the_wait_up_to_an_hour() {
        let mut guard = TfaDeviceGuard::default();
        let mut now = START;
        for _ in 0..FREE_WRONG_CODES {
            wrong(&mut guard, now);
        }
        let mut waits = vec![guard.locked_until_ms - now];
        for _ in 0..8 {
            now = guard.locked_until_ms;
            wrong(&mut guard, now);
            waits.push(guard.locked_until_ms - now);
        }
        let minute = 60_000;
        assert_eq!(
            waits,
            vec![minute, 2 * minute, 4 * minute, 8 * minute, 16 * minute, 32 * minute, 60 * minute, 60 * minute, 60 * minute]
        );
    }

    #[test]
    fn a_right_code_is_refused_while_the_device_is_locked() {
        let mut guard = TfaDeviceGuard::default();
        for _ in 0..FREE_WRONG_CODES {
            wrong(&mut guard, START);
        }
        assert_eq!(guard.check(START + 1, || true), TfaVerdict::DeviceLocked);
    }

    #[test]
    fn a_right_code_clears_the_count() {
        let mut guard = TfaDeviceGuard::default();
        for _ in 0..FREE_WRONG_CODES - 1 {
            wrong(&mut guard, START);
        }
        assert_eq!(guard.check(START, || true), TfaVerdict::Right);
        for _ in 0..FREE_WRONG_CODES - 1 {
            wrong(&mut guard, START);
        }
        assert_eq!(guard.check(START, || true), TfaVerdict::Right);
    }

    #[test]
    fn a_day_without_wrong_codes_clears_the_count() {
        let mut guard = TfaDeviceGuard::default();
        for _ in 0..FREE_WRONG_CODES - 1 {
            wrong(&mut guard, START);
        }
        let next_day = START + QUIET_RESET_MS;
        assert_eq!(wrong(&mut guard, next_day), TfaVerdict::Wrong);
        assert_eq!(guard.check(next_day + 1, || true), TfaVerdict::Right);
    }

    #[test]
    fn the_first_wrong_code_after_start_counts() {
        assert_eq!(check_code(|| false), TfaVerdict::Wrong);
        assert_eq!(check_code(|| true), TfaVerdict::Right);
    }
}
