use crate::capture::CapturerGDI;
use crate::platform;
use crate::protocol::message_proto;
use crate::vpx;
use protobuf::Message;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const SCREEN_SETTLE_TIME: Duration = Duration::from_secs(1);
const LONGEST_REST: Duration = Duration::from_secs(1);
const CAPTURE_RETRY: Duration = Duration::from_millis(100);
const COMMAND_POLL: Duration = Duration::from_millis(10);
const BLINK_MAX_SIZE: usize = 64;
const BYTES_PER_PIXEL: usize = 4;
pub const STATS_EVERY: Duration = Duration::from_secs(10);

pub enum VideoCommand {
    Bitrate(u32),
    FrameInterval(Duration),
    Keyframe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameChange {
    Same,
    Blink,
    New,
}

pub fn classify_frame(frame: &[u8], last: &[u8], before_last: &[u8], width: usize) -> FrameChange {
    if frame == last {
        FrameChange::Same
    } else if frame == before_last && change_fits(frame, last, width, BLINK_MAX_SIZE) {
        FrameChange::Blink
    } else {
        FrameChange::New
    }
}

fn differing_chunks<'a>(a: &'a [u8], b: &'a [u8], size: usize) -> impl DoubleEndedIterator<Item = usize> + 'a {
    a.chunks_exact(size)
        .zip(b.chunks_exact(size))
        .enumerate()
        .filter(|(_, (x, y))| x != y)
        .map(|(i, _)| i)
}

fn change_fits(a: &[u8], b: &[u8], width: usize, limit: usize) -> bool {
    let stride = width * BYTES_PER_PIXEL;
    if stride == 0 || a.len() != b.len() {
        return false;
    }
    let (Some(top), Some(bottom)) = (
        differing_chunks(a, b, stride).next(),
        differing_chunks(a, b, stride).next_back(),
    ) else {
        return false;
    };
    if bottom - top >= limit {
        return false;
    }
    let rows = top * stride..(bottom + 1) * stride;
    let (left, right) = differing_chunks(&a[rows.clone()], &b[rows], BYTES_PER_PIXEL)
        .map(|pixel| pixel % width)
        .fold((usize::MAX, 0), |(left, right), column| (left.min(column), right.max(column)));
    right - left < limit
}

pub enum NextFrame {
    Ready(Vec<u8>),
    NotYet,
    Stopped,
}

pub struct VideoWorker {
    stop: Arc<AtomicBool>,
    commands: Sender<VideoCommand>,
    frames: Option<Receiver<Vec<u8>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl VideoWorker {
    pub fn start(capturer: CapturerGDI, encoder: vpx::Vp8Encoder, frame_interval: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (commands, command_rx) = mpsc::channel();
        let (frame_tx, frame_rx) = mpsc::sync_channel(1);
        let worker_stop = stop.clone();
        let handle = thread::spawn(move || {
            capture_and_encode(capturer, encoder, frame_interval, command_rx, frame_tx, worker_stop)
        });
        Self {
            stop,
            commands,
            frames: Some(frame_rx),
            handle: Some(handle),
        }
    }

    pub fn send(&self, command: VideoCommand) {
        let _ = self.commands.send(command);
    }

    pub fn next_frame(&self) -> NextFrame {
        match self.frames.as_ref().map(|frames| frames.try_recv()) {
            Some(Ok(frame)) => NextFrame::Ready(frame),
            Some(Err(TryRecvError::Empty)) => NextFrame::NotYet,
            _ => NextFrame::Stopped,
        }
    }
}

impl Drop for VideoWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.frames.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub fn next_frame_time(scheduled: Instant, now: Instant, work: Duration, frame_interval: Duration) -> Instant {
    (scheduled + frame_interval).max(now + (work / 2).min(LONGEST_REST))
}

#[derive(Default)]
pub struct Timing {
    total: Duration,
    max: Duration,
    count: u32,
}

impl Timing {
    pub fn add(&mut self, spent: Duration) {
        self.total += spent;
        self.max = self.max.max(spent);
        self.count += 1;
    }

    pub fn count(&self) -> u32 {
        self.count
    }
}

impl std::fmt::Display for Timing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.count == 0 {
            return write!(f, "-");
        }
        write!(f, "{}/{}", (self.total / self.count).as_millis(), self.max.as_millis())
    }
}

struct WorkerStats {
    since: Instant,
    capture: Timing,
    convert: Timing,
    encode: Timing,
    work: Duration,
    changes: u32,
    blinks: u32,
    keyframes: u32,
    bytes: usize,
    capture_errors: u32,
}

impl WorkerStats {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            capture: Timing::default(),
            convert: Timing::default(),
            encode: Timing::default(),
            work: Duration::ZERO,
            changes: 0,
            blinks: 0,
            keyframes: 0,
            bytes: 0,
            capture_errors: 0,
        }
    }

    fn log_if_due(&mut self, frame_interval: Duration) {
        let elapsed = self.since.elapsed();
        if elapsed < STATS_EVERY {
            return;
        }
        let busy = self.work.as_millis() * 100 / elapsed.as_millis().max(1);
        crate::config::write_log(&format!(
            "[video] {}s: captures={} changes={} blinks={} encodes={} keyframes={} kb={} capture_ms={} convert_ms={} encode_ms={} busy={}% interval_ms={} capture_errors={}",
            elapsed.as_secs(),
            self.capture.count(),
            self.changes,
            self.blinks,
            self.encode.count(),
            self.keyframes,
            self.bytes / 1024,
            self.capture,
            self.convert,
            self.encode,
            busy,
            frame_interval.as_millis(),
            self.capture_errors
        ));
        *self = Self::new();
    }
}

fn capture_and_encode(
    mut capturer: CapturerGDI,
    mut encoder: vpx::Vp8Encoder,
    mut frame_interval: Duration,
    commands: Receiver<VideoCommand>,
    frames: SyncSender<Vec<u8>>,
    stop: Arc<AtomicBool>,
) {
    platform::try_change_desktop();
    let width = capturer.width() as usize;
    let height = capturer.height() as usize;
    let mut frame_buf = Vec::new();
    let mut prev_frame_buf = Vec::new();
    let mut before_last_frame_buf = Vec::new();
    let mut yuv_buf = Vec::new();
    let mut last_screen_change = Instant::now();
    let mut force_keyframe = true;
    let mut next_frame_at = Instant::now();
    let mut capture_failing = false;
    let mut stats = WorkerStats::new();

    while !stop.load(Ordering::Relaxed) {
        loop {
            match commands.try_recv() {
                Ok(VideoCommand::Bitrate(kbps)) => {
                    if !encoder.set_bitrate(kbps) {
                        crate::config::write_log(&format!("[server] set_bitrate({}) failed, keeping previous", kbps));
                    }
                }
                Ok(VideoCommand::FrameInterval(interval)) => frame_interval = interval,
                Ok(VideoCommand::Keyframe) => force_keyframe = true,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }

        let now = Instant::now();
        if now < next_frame_at {
            thread::sleep((next_frame_at - now).min(COMMAND_POLL));
            continue;
        }

        if platform::desktop_changed() {
            platform::try_change_desktop();
        }

        let started = Instant::now();
        if let Err(e) = capturer.frame(&mut frame_buf) {
            if !capture_failing {
                crate::config::write_log(&format!("[server] Capture error: {}", e));
                capture_failing = true;
            }
            stats.capture_errors += 1;
            next_frame_at = Instant::now() + CAPTURE_RETRY;
            stats.log_if_due(frame_interval);
            continue;
        }
        if capture_failing {
            crate::config::write_log("[server] Capture working again");
            capture_failing = false;
        }
        let captured = Instant::now();
        stats.capture.add(captured - started);

        let change = classify_frame(&frame_buf, &prev_frame_buf, &before_last_frame_buf, width);
        if change != FrameChange::Same {
            std::mem::swap(&mut before_last_frame_buf, &mut prev_frame_buf);
            stats.changes += 1;
        }
        std::mem::swap(&mut frame_buf, &mut prev_frame_buf);
        match change {
            FrameChange::New => last_screen_change = captured,
            FrameChange::Blink => stats.blinks += 1,
            FrameChange::Same => {}
        }
        let screen_settled =
            change == FrameChange::Same && captured.duration_since(last_screen_change) >= SCREEN_SETTLE_TIME;

        let mut message = None;
        if force_keyframe || !screen_settled {
            let convert_started = Instant::now();
            vpx::bgra_to_i420(&prev_frame_buf, width, height, &mut yuv_buf);
            let encode_started = Instant::now();
            stats.convert.add(encode_started - convert_started);
            match encoder.encode(&mut yuv_buf, force_keyframe) {
                Ok(encoded) => {
                    force_keyframe = false;
                    stats.encode.add(encode_started.elapsed());
                    stats.keyframes += encoded.iter().filter(|frame| frame.key).count() as u32;
                    if !encoded.is_empty() {
                        message = video_frame_message(encoded);
                    }
                }
                Err(e) => crate::config::write_log(&format!("[server] VP8 encode error: {}", e)),
            }
        }

        let work = started.elapsed();
        stats.work += work;
        if let Some(bytes) = message {
            stats.bytes += bytes.len();
            if frames.send(bytes).is_err() {
                return;
            }
        }
        next_frame_at = next_frame_time(next_frame_at, Instant::now(), work, frame_interval);
        stats.log_if_due(frame_interval);
    }
}

fn video_frame_message(encoded: Vec<vpx::EncodedFrame>) -> Option<Vec<u8>> {
    let mut evfs = message_proto::EncodedVideoFrames::new();
    for frame in encoded {
        let mut evf = message_proto::EncodedVideoFrame::new();
        evf.data = frame.data.into();
        evf.key = frame.key;
        evf.pts = frame.pts;
        evfs.frames.push(evf);
    }

    let mut vf = message_proto::VideoFrame::new();
    vf.union = Some(message_proto::video_frame::Union::Vp8s(evfs));
    vf.display = 0;

    let mut msg = message_proto::Message::new();
    msg.set_video_frame(vf);
    match msg.write_to_bytes() {
        Ok(bytes) => Some(bytes),
        Err(e) => {
            crate::config::write_log(&format!("[server] VP8 frame not sent: {}", e));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fast_frame_keeps_the_frame_rate() {
        let t0 = Instant::now();
        let work = Duration::from_millis(10);
        let interval = Duration::from_millis(50);
        assert_eq!(next_frame_time(t0, t0 + work, work, interval), t0 + interval);
    }

    #[test]
    fn a_frame_that_starts_late_keeps_the_timetable() {
        let t0 = Instant::now();
        let started = t0 + Duration::from_millis(14);
        let work = Duration::from_millis(5);
        let interval = Duration::from_millis(33);
        assert_eq!(next_frame_time(t0, started + work, work, interval), t0 + interval);
    }

    #[test]
    fn a_slow_frame_is_followed_by_a_rest_of_half_its_time() {
        let t0 = Instant::now();
        let work = Duration::from_millis(800);
        let interval = Duration::from_millis(100);
        assert_eq!(next_frame_time(t0, t0 + work, work, interval), t0 + work + Duration::from_millis(400));
    }

    #[test]
    fn a_frame_that_fits_two_thirds_of_the_interval_keeps_the_frame_rate() {
        let t0 = Instant::now();
        let work = Duration::from_millis(40);
        let interval = Duration::from_millis(60);
        assert_eq!(next_frame_time(t0, t0 + work, work, interval), t0 + interval);
    }

    #[test]
    fn the_rest_after_a_very_slow_frame_is_capped() {
        let t0 = Instant::now();
        let work = Duration::from_secs(4);
        let interval = Duration::from_millis(100);
        assert_eq!(next_frame_time(t0, t0 + work, work, interval), t0 + work + LONGEST_REST);
    }

    #[test]
    fn a_long_stall_does_not_start_a_burst_of_catch_up_frames() {
        let t0 = Instant::now();
        let now = t0 + Duration::from_secs(2);
        let work = Duration::from_millis(4);
        let interval = Duration::from_millis(33);
        assert_eq!(next_frame_time(t0, now, work, interval), now + Duration::from_millis(2));
    }

    const W: usize = 200;
    const H: usize = 120;

    fn screen() -> Vec<u8> {
        (0..W * H * BYTES_PER_PIXEL).map(|i| (i * 7 % 251) as u8).collect()
    }

    fn paint(frame: &[u8], x: usize, y: usize, w: usize, h: usize) -> Vec<u8> {
        let mut out = frame.to_vec();
        for row in y..y + h {
            for col in x..x + w {
                let px = (row * W + col) * BYTES_PER_PIXEL;
                out[px..px + BYTES_PER_PIXEL].copy_from_slice(&[255, 255, 255, 0]);
            }
        }
        out
    }

    #[test]
    fn an_unchanged_frame_is_the_same() {
        let a = screen();
        assert_eq!(classify_frame(&a, &a.clone(), &[], W), FrameChange::Same);
    }

    #[test]
    fn a_caret_turning_off_again_is_a_blink() {
        let off = screen();
        let on = paint(&off, 40, 100, 8, 3);
        assert_eq!(classify_frame(&on, &off, &on, W), FrameChange::Blink);
        assert_eq!(classify_frame(&off, &on, &off, W), FrameChange::Blink);
    }

    #[test]
    fn the_first_change_has_no_earlier_state_to_return_to() {
        let off = screen();
        let on = paint(&off, 40, 100, 8, 3);
        assert_eq!(classify_frame(&on, &off, &[], W), FrameChange::New);
    }

    #[test]
    fn a_typed_letter_is_new_content() {
        let before = screen();
        let typed = paint(&before, 40, 100, 8, 14);
        let caret_moved = paint(&typed, 48, 111, 8, 3);
        assert_eq!(classify_frame(&caret_moved, &typed, &before, W), FrameChange::New);
    }

    #[test]
    fn a_large_area_returning_to_an_earlier_state_is_new_content() {
        let desktop = screen();
        let menu = paint(&desktop, 10, 10, 120, 90);
        assert_eq!(classify_frame(&desktop, &menu, &desktop, W), FrameChange::New);
    }

    #[test]
    fn a_blink_must_fit_the_size_limit_in_both_directions() {
        let base = screen();
        let tall = paint(&base, 10, 0, 2, BLINK_MAX_SIZE + 1);
        let wide = paint(&base, 0, 50, BLINK_MAX_SIZE + 1, 2);
        let largest = paint(&base, 0, 0, BLINK_MAX_SIZE, BLINK_MAX_SIZE);
        assert_eq!(classify_frame(&base, &tall, &base, W), FrameChange::New);
        assert_eq!(classify_frame(&base, &wide, &base, W), FrameChange::New);
        assert_eq!(classify_frame(&base, &largest, &base, W), FrameChange::Blink);
    }

    #[test]
    fn two_small_changes_far_apart_are_new_content() {
        let base = screen();
        let both = paint(&paint(&base, 0, 0, 4, 4), 150, 100, 4, 4);
        assert_eq!(classify_frame(&base, &both, &base, W), FrameChange::New);
    }

    #[test]
    fn timing_shows_average_and_longest() {
        let mut timing = Timing::default();
        assert_eq!(timing.to_string(), "-");
        timing.add(Duration::from_millis(10));
        timing.add(Duration::from_millis(30));
        assert_eq!(timing.to_string(), "20/30");
    }
}
