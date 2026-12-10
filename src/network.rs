
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

pub fn encode_frame(data: &[u8], buf: &mut Vec<u8>) {
    let n = data.len();
    if n <= 0x3F {
        buf.push((n << 2) as u8);
    } else if n <= 0x3FFF {
        let v = ((n << 2) as u16) | 0x1;
        buf.push(v as u8);
        buf.push((v >> 8) as u8);
    } else if n <= 0x3FFFFF {
        let v = ((n << 2) as u32) | 0x2;
        buf.push(v as u8);
        buf.push((v >> 8) as u8);
        buf.push((v >> 16) as u8);
    } else if n <= 0x3FFFFFFF {
        let v = ((n << 2) as u32) | 0x3;
        buf.push(v as u8);
        buf.push((v >> 8) as u8);
        buf.push((v >> 16) as u8);
        buf.push((v >> 24) as u8);
    }
    buf.extend_from_slice(data);
}

pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
pub const PRE_LOGIN_MAX_FRAME_LEN: usize = 4 * 1024 * 1024;

pub fn read_frame(stream: &mut TcpStream, max_len: usize) -> io::Result<Vec<u8>> {
    let mut first = [0u8; 1];
    stream.read_exact(&mut first)?;

    let head_len = ((first[0] & 0x3) + 1) as usize;
    let mut header = [0u8; 4];
    header[0] = first[0];

    if head_len > 1 {
        read_rest_of_frame(stream, &mut header[1..head_len])?;
    }

    let mut n = header[0] as usize;
    if head_len > 1 {
        n |= (header[1] as usize) << 8;
    }
    if head_len > 2 {
        n |= (header[2] as usize) << 16;
    }
    if head_len > 3 {
        n |= (header[3] as usize) << 24;
    }
    n >>= 2;

    if n > max_len {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Frame too large"));
    }

    let mut buf = vec![0u8; n];
    read_rest_of_frame(stream, &mut buf)?;
    Ok(buf)
}

const FRAME_STALL_LIMIT: Duration = Duration::from_secs(5);
const FRAME_BYTES_PER_EXTRA_SECOND: usize = 16 * 1024;

pub fn is_wait_expired(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut
}

fn read_rest_of_frame(stream: &mut TcpStream, buf: &mut [u8]) -> io::Result<()> {
    let mut filled = 0;
    let mut last_progress = Instant::now();
    let deadline = last_progress
        + FRAME_STALL_LIMIT
        + Duration::from_secs((buf.len() / FRAME_BYTES_PER_EXTRA_SECOND) as u64);
    while filled < buf.len() {
        match stream.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed inside a frame",
                ))
            }
            Ok(n) => {
                filled += n;
                last_progress = Instant::now();
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if is_wait_expired(&e) => {
                if last_progress.elapsed() >= FRAME_STALL_LIMIT || Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "frame stalled part way",
                    ));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

struct Encrypt {
    key: [u8; 32],
    send_seq: u64,
    recv_seq: u64,
}

impl Encrypt {
    fn new(key: [u8; 32]) -> Self {
        Self { key, send_seq: 0, recv_seq: 0 }
    }

    fn enc(&mut self, data: &[u8]) -> Vec<u8> {
        self.send_seq += 1;
        let mut nonce = [0u8; 24];
        nonce[..8].copy_from_slice(&self.send_seq.to_le_bytes());
        crate::crypto::secretbox_seal(&self.key, &nonce, data)
    }

    fn dec(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
        self.recv_seq += 1;
        let mut nonce = [0u8; 24];
        nonce[..8].copy_from_slice(&self.recv_seq.to_le_bytes());
        crate::crypto::secretbox_open(&self.key, &nonce, data)
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "decryption error"))
    }
}

pub struct FramedStream {
    stream: TcpStream,
    encrypt: Option<Encrypt>,
    max_frame_len: usize,
    relay: Option<crate::turn::RelayAllocation>,
}

impl FramedStream {
    pub fn from_tcp(stream: TcpStream) -> Self {
        Self { stream, encrypt: None, max_frame_len: MAX_FRAME_LEN, relay: None }
    }

    pub fn with_relay(mut self, relay: crate::turn::RelayAllocation) -> Self {
        self.relay = Some(relay);
        self
    }

    pub fn connect(addr: &str, timeout: Duration) -> io::Result<Self> {
        let stream = if let Some(pos) = addr.rfind(':') {
            let host = &addr[..pos];
            let port: u16 = addr[pos + 1..].parse().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("bad port: {}", e))
            })?;

            crate::tls_client::connect_tcp_timeout(host, port, timeout)
                .map_err(|e| io::Error::new(io::ErrorKind::ConnectionRefused, e))?
        } else {
            TcpStream::connect(addr)?
        };
        stream.set_nodelay(true).ok();
        Ok(Self { stream, encrypt: None, max_frame_len: MAX_FRAME_LEN, relay: None })
    }

    pub fn set_key(&mut self, key: [u8; 32]) {
        self.encrypt = Some(Encrypt::new(key));
    }

    pub fn is_encrypted(&self) -> bool {
        self.encrypt.is_some()
    }

    pub fn set_max_frame_len(&mut self, max_len: usize) {
        self.max_frame_len = max_len;
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_write_timeout(timeout)
    }

    pub fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.stream.local_addr()
    }

    pub fn peer_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.stream.peer_addr()
    }

    pub fn send_msg(&mut self, data: &[u8]) -> io::Result<()> {
        let payload = if let Some(ref mut enc) = self.encrypt {
            enc.enc(data)
        } else {
            data.to_vec()
        };
        let mut buf = Vec::with_capacity(payload.len() + 4);
        encode_frame(&payload, &mut buf);
        self.stream.write_all(&buf)?;
        self.stream.flush()
    }

    pub fn recv_msg(&mut self) -> io::Result<Vec<u8>> {
        let raw = read_frame(&mut self.stream, self.max_frame_len)?;
        if let Some(ref mut enc) = self.encrypt {
            enc.dec(&raw)
        } else {
            Ok(raw)
        }
    }

    pub fn recv_waiting(&mut self, max_messages: usize) -> (Vec<Vec<u8>>, Option<io::Error>) {
        let mut messages = Vec::new();
        if !self.readable_now() {
            return (messages, None);
        }
        loop {
            match self.recv_msg() {
                Ok(m) => messages.push(m),
                Err(e) if is_wait_expired(&e) => break,
                Err(e) => return (messages, Some(e)),
            }
            if messages.len() >= max_messages || self.bytes_waiting() == 0 {
                break;
            }
        }
        (messages, None)
    }

    fn readable_now(&self) -> bool {
        use std::os::windows::io::AsRawSocket;
        use winapi::um::winsock2::{fd_set, select, timeval};
        let mut readable: fd_set = unsafe { std::mem::zeroed() };
        readable.fd_count = 1;
        readable.fd_array[0] = self.stream.as_raw_socket() as _;
        let no_wait = timeval { tv_sec: 0, tv_usec: 0 };
        let ready = unsafe {
            select(0, &mut readable, std::ptr::null_mut(), std::ptr::null_mut(), &no_wait)
        };
        ready != 0
    }

    pub fn bytes_waiting(&self) -> usize {
        use std::os::windows::io::AsRawSocket;
        let mut n: u32 = 0;
        let rc = unsafe {
            winapi::um::winsock2::ioctlsocket(
                self.stream.as_raw_socket() as _,
                winapi::um::winsock2::FIONREAD,
                &mut n,
            )
        };
        if rc == 0 {
            n as usize
        } else {
            0
        }
    }

    pub fn read_raw(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }

    pub fn write_raw(&mut self, data: &[u8]) -> io::Result<()> {
        self.stream.write_all(data)?;
        self.stream.flush()
    }

    pub fn tcp_stream(&self) -> &TcpStream {
        &self.stream
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            encrypt: self.encrypt.as_ref().map(|e| Encrypt {
                key: e.key,
                send_seq: e.send_seq,
                recv_seq: e.recv_seq,
            }),
            max_frame_len: self.max_frame_len,
            relay: None,
        })
    }
}

pub fn new_listener(addr: &str, port: u16) -> io::Result<std::net::TcpListener> {
    let bind_addr = format!("{}:{}", addr, port);
    let listener = std::net::TcpListener::bind(&bind_addr)?;
    Ok(listener)
}

pub fn get_local_ip() -> String {

    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                return addr.ip().to_string();
            }
        }
    }
    "0.0.0.0".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn linked_pair() -> (TcpStream, FramedStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let writer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (reader, _) = listener.accept().unwrap();
        writer.set_nodelay(true).unwrap();
        let reader = FramedStream::from_tcp(reader);
        reader.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
        (writer, reader)
    }

    fn framed(data: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        encode_frame(data, &mut buf);
        buf
    }

    fn next_message(reader: &mut FramedStream) -> io::Result<Vec<u8>> {
        loop {
            match reader.recv_msg() {
                Err(e) if is_wait_expired(&e) => continue,
                other => return other,
            }
        }
    }

    #[test]
    fn frame_split_across_a_pause_arrives_whole() {
        let (mut writer, mut reader) = linked_pair();
        let first = framed(&[7u8; 300]);
        let second = framed(b"next");
        let sender = thread::spawn(move || {
            writer.write_all(&first[..10]).unwrap();
            thread::sleep(Duration::from_millis(200));
            writer.write_all(&first[10..]).unwrap();
            writer.write_all(&second).unwrap();
            writer
        });
        assert_eq!(next_message(&mut reader).unwrap(), vec![7u8; 300]);
        assert_eq!(next_message(&mut reader).unwrap(), b"next".to_vec());
        drop(sender.join().unwrap());
    }

    #[test]
    fn recv_waiting_takes_every_queued_message_in_one_call() {
        let (mut writer, mut reader) = linked_pair();
        let mut queued = Vec::new();
        for i in 0..50u8 {
            queued.extend(framed(&[i; 20]));
        }
        writer.write_all(&queued).unwrap();
        thread::sleep(Duration::from_millis(100));
        let (messages, error) = reader.recv_waiting(256);
        assert!(error.is_none());
        assert_eq!(messages.len(), 50);
        assert_eq!(messages[49], vec![49u8; 20]);
        let (messages, error) = reader.recv_waiting(256);
        assert!(messages.is_empty());
        assert!(error.is_none());
    }

    #[test]
    fn recv_waiting_returns_at_once_when_nothing_waits() {
        let (_writer, mut reader) = linked_pair();
        reader.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let started = Instant::now();
        let (messages, error) = reader.recv_waiting(256);
        assert!(messages.is_empty());
        assert!(error.is_none());
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn recv_waiting_does_not_wait_after_the_last_message() {
        let (mut writer, mut reader) = linked_pair();
        reader.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        writer.write_all(&framed(b"click")).unwrap();
        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        let (messages, error) = reader.recv_waiting(256);
        assert!(error.is_none());
        assert_eq!(messages, vec![b"click".to_vec()]);
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn recv_waiting_stops_at_the_cap() {
        let (mut writer, mut reader) = linked_pair();
        let mut queued = Vec::new();
        for i in 0..10u8 {
            queued.extend(framed(&[i]));
        }
        writer.write_all(&queued).unwrap();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(reader.recv_waiting(4).0.len(), 4);
        assert_eq!(reader.recv_waiting(4).0.len(), 4);
        assert_eq!(reader.recv_waiting(4).0.len(), 2);
    }

    #[test]
    fn recv_waiting_reports_a_closed_link() {
        let (mut writer, mut reader) = linked_pair();
        writer.write_all(&framed(b"last")).unwrap();
        drop(writer);
        thread::sleep(Duration::from_millis(100));
        let (messages, error) = reader.recv_waiting(256);
        assert_eq!(messages, vec![b"last".to_vec()]);
        assert!(error.is_none());
        let (messages, error) = reader.recv_waiting(256);
        assert!(messages.is_empty());
        assert_eq!(error.unwrap().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn frame_fed_one_byte_at_a_time_hits_the_total_deadline() {
        let (mut writer, mut reader) = linked_pair();
        let frame = framed(&[3u8; 100]);
        let feeder = thread::spawn(move || {
            for byte in frame.iter().take(30) {
                if writer.write_all(std::slice::from_ref(byte)).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(400));
            }
            writer
        });
        let started = Instant::now();
        let e = next_message(&mut reader).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
        assert!(started.elapsed() < FRAME_STALL_LIMIT + Duration::from_secs(2));
        drop(feeder.join().unwrap());
    }

    #[test]
    fn frame_cut_off_part_way_is_an_error_not_a_wait() {
        let (mut writer, mut reader) = linked_pair();
        let frame = framed(&[1u8; 100]);
        writer.write_all(&frame[..20]).unwrap();
        let started = Instant::now();
        let e = next_message(&mut reader).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
        assert!(started.elapsed() >= FRAME_STALL_LIMIT);
        drop(writer);
    }
}
