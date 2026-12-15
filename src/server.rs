
use crate::capture::{self, CapturerGDI};
use crate::cm;
use crate::file_transfer;
use crate::input;
use crate::network::FramedStream;
use crate::platform;
use crate::protocol::message_proto;
use crate::video_worker;
use crate::vpx;
use protobuf::Message;
use std::collections::HashMap;
use std::io;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CM_POLL_INTERVAL: Duration = Duration::from_millis(200);
const CM_TIMEOUT: Duration = Duration::from_secs(60);

thread_local! {
    static CURRENT_CM_SESSION: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
}

fn set_cm_session(value: Option<String>) {
    CURRENT_CM_SESSION.with(|s| *s.borrow_mut() = value);
}

fn get_cm_session() -> Option<String> {
    CURRENT_CM_SESSION.with(|s| s.borrow().clone())
}

pub(crate) fn cm_disconnect_requested() -> bool {
    match get_cm_session() {
        Some(sid) => cm::cm_rejected_path(&sid).exists(),
        None => false,
    }
}

pub(crate) fn send_session_close(stream: &mut FramedStream) {
    let mut misc = message_proto::Misc::new();
    misc.set_close_reason("The remote partner has closed the session.".to_string());
    let mut msg = message_proto::Message::new();
    msg.set_misc(misc);
    let _ = stream.send_msg(&msg.write_to_bytes().unwrap_or_default());
    std::thread::sleep(Duration::from_millis(150));
}

pub fn run_direct_server(
    my_id: String,
    password: String,
    key_pair: (Vec<u8>, Vec<u8>),
) {
    loop {
        let cfg = crate::config::Config2::load();
        let enabled = cfg.get_option("direct-server");
        let service_stopped = cfg.get_option("stop-service") == "Y";
        if enabled.is_empty() || enabled == "N" || service_stopped {

            std::thread::sleep(Duration::from_secs(3));
            continue;
        }

        let port: u16 = cfg.get_option("direct-access-port")
            .parse()
            .unwrap_or(21118);
        let addr = format!("0.0.0.0:{}", port);

        let listener = match TcpListener::bind(&addr) {
            Ok(l) => {
                crate::config::write_log(&format!("[direct] Listening on port {}", port));
                l
            }
            Err(e) => {
                crate::config::write_log(&format!("[direct] Failed to bind {}: {}", addr, e));
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        };

        listener.set_nonblocking(true).ok();

        loop {

            let cfg2 = crate::config::Config2::load();
            let still_enabled = cfg2.get_option("direct-server");
            let service_stopped = cfg2.get_option("stop-service") == "Y";
            if still_enabled.is_empty() || still_enabled == "N" || service_stopped {
                crate::config::write_log("[direct] Direct server disabled or service stopped, stopping listener");
                break;
            }
            let new_port: u16 = cfg2.get_option("direct-access-port")
                .parse()
                .unwrap_or(21118);
            if new_port != port {
                crate::config::write_log(&format!("[direct] Port changed to {}, rebinding", new_port));
                break;
            }

            match listener.accept() {
                Ok((tcp_stream, peer_addr)) => {
                    crate::config::write_log(&format!(
                        "[direct] Incoming connection from {}",
                        crate::config::mask_ip(&peer_addr)
                    ));
                    tcp_stream.set_nonblocking(false).ok();
                    tcp_stream.set_nodelay(true).ok();

                    let my_id = my_id.clone();
                    let password = password.clone();
                    let key_pair = key_pair.clone();
                    std::thread::spawn(move || {
                        let direct_addr = tcp_stream.local_addr().ok().map(|a| a.ip().to_string());
                        let mut stream = FramedStream::from_tcp(tcp_stream);
                        stream.set_read_timeout(Some(Duration::from_secs(30))).ok();
                        stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
                        let stop = Arc::new(AtomicBool::new(false));
                        if let Err(e) = run_session_public(&mut stream, &my_id, &password, &key_pair, direct_addr, &stop) {
                            crate::config::write_log(&format!("[direct] Session error: {}", e));
                        }
                        crate::config::write_log("[direct] Session ended");
                    });
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => {
                    crate::config::write_log(&format!("[direct] Accept error: {}", e));
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }
    }
}

pub fn accept_connection(
    listener: TcpListener,
    my_id: &str,
    password: &str,
    key_pair: &(Vec<u8>, Vec<u8>),
    stop: Arc<AtomicBool>,
) {

    listener.set_nonblocking(true).ok();
    let deadline = Instant::now() + CONNECT_TIMEOUT;

    crate::config::write_log(&format!("[server] Waiting for incoming connection ({}s timeout)...", CONNECT_TIMEOUT.as_secs()));

    loop {
        match listener.accept() {
            Ok((tcp_stream, peer_addr)) => {
                crate::config::write_log(&format!("[server] Accepted connection from {}", crate::config::mask_ip(&peer_addr)));
                tcp_stream.set_nonblocking(false).ok();
                tcp_stream.set_nodelay(true).ok();
                let mut stream = FramedStream::from_tcp(tcp_stream);
                stream.set_read_timeout(Some(Duration::from_secs(30))).ok();
                stream.set_write_timeout(Some(Duration::from_secs(10))).ok();

                if let Err(e) = run_session_public(&mut stream, my_id, password, key_pair, None, &stop) {
                    crate::config::write_log(&format!("[server] Session error: {}", e));
                }
                crate::config::write_log(&format!("[server] Session ended"));
                return;
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
                    crate::config::write_log(&format!("[server] Accept timed out"));
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                crate::config::write_log(&format!("[server] Accept failed: {}", e));
                return;
            }
        }
    }
}

pub fn run_session_public(
    stream: &mut FramedStream,
    my_id: &str,
    _password: &str,
    key_pair: &(Vec<u8>, Vec<u8>),
    direct_addr: Option<String>,
    stop: &Arc<AtomicBool>,
) -> io::Result<()> {

    stream.set_max_frame_len(crate::network::PRE_LOGIN_MAX_FRAME_LEN);
    let config = crate::config::Config::load();
    let config_salt = config.salt.clone();
    let (signing_sk, signing_pk) = key_pair.clone();

    let (eph_sk, eph_pk) = crate::crypto::x25519_keypair();

    {
        let mut id_pk = message_proto::IdPk::new();
        id_pk.id = direct_addr.unwrap_or_else(|| my_id.to_string());
        id_pk.pk = eph_pk.to_vec().into();
        let id_pk_bytes = id_pk.write_to_bytes().map_err(io_err)?;

        let mut signed_id = message_proto::SignedId::new();

        if signing_sk.len() == 64 {
            let mut sk_arr = [0u8; 64];
            sk_arr.copy_from_slice(&signing_sk);
            signed_id.id = crate::crypto::ed25519_sign(&id_pk_bytes, &sk_arr).into();
            crate::config::write_log("[server] Sent Ed25519-signed IdPk");
        } else {
            signed_id.id = id_pk_bytes.into();
            crate::config::write_log("[server] Sent unsigned IdPk (no signing key)");
        }

        let mut msg = message_proto::Message::new();
        msg.set_signed_id(signed_id);
        stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
    }

    stream.set_read_timeout(Some(Duration::from_secs(30))).ok();

    let try_setup_encryption = |pk_msg: &message_proto::PublicKey, stream: &mut FramedStream, eph_sk: &[u8; 32]| {
        let their_pk = &pk_msg.asymmetric_value;
        let sealed_key = &pk_msg.symmetric_value;
        if their_pk.len() == 32 && !sealed_key.is_empty() {
            let mut their_pk_arr = [0u8; 32];
            their_pk_arr.copy_from_slice(their_pk);
            let nonce = [0u8; 24];
            match crate::crypto::crypto_box_open(&their_pk_arr, eph_sk, &nonce, sealed_key) {
                Ok(sym_key) if sym_key.len() == 32 => {
                    let mut key = [0u8; 32];
                    key.copy_from_slice(&sym_key);
                    stream.set_key(key);
                    crate::config::write_log(&format!("[server] Encryption established"));
                    true
                }
                _ => {
                    crate::config::write_log(&format!("[server] Failed to decrypt symmetric key"));
                    false
                }
            }
        } else {
            crate::config::write_log(&format!("[server] Client sent no encryption keys, proceeding unencrypted"));
            false
        }
    };

    let data = stream.recv_msg()?;
    let msg = message_proto::Message::parse_from_bytes(&data).map_err(io_err)?;

    match &msg.union {
        Some(message_proto::message::Union::PublicKey(pk_msg)) => {
            try_setup_encryption(pk_msg, stream, &eph_sk);
        }
        Some(message_proto::message::Union::Misc(_misc)) => {
            crate::config::write_log(&format!("[server] Got Misc from client during handshake"));

            let mut resp = message_proto::UnauthenticatedInitialPublicKeyResponse::new();

            resp.unauthenticated_initial_public_key = signing_pk.clone().into();
            let mut misc_resp = message_proto::Misc::new();
            misc_resp.set_unauthenticated_initial_public_key_response(resp);
            let mut msg_out = message_proto::Message::new();
            msg_out.set_misc(misc_resp);
            stream.send_msg(&msg_out.write_to_bytes().map_err(io_err)?)?;
            crate::config::write_log(&format!("[server] Sent UnauthenticatedInitialPublicKeyResponse"));

            let data2 = stream.recv_msg()?;
            let msg2 = message_proto::Message::parse_from_bytes(&data2).map_err(io_err)?;
            match &msg2.union {
                Some(message_proto::message::Union::PublicKey(pk_msg)) => {
                    try_setup_encryption(pk_msg, stream, &eph_sk);
                }
                _ => {
                    crate::config::write_log(&format!("[server] Unexpected message after pk exchange"));
                }
            }
        }
        _ => {
            crate::config::write_log(&format!("[server] Got empty/unknown message during handshake, proceeding"));
        }
    }

    if !stream.is_encrypted() {
        crate::config::write_log("[server] Refused: the connection is not encrypted");
        let mut resp = message_proto::LoginResponse::new();
        resp.union = Some(message_proto::login_response::Union::Error(
            "Connection not secure".to_string(),
        ));
        let mut msg = message_proto::Message::new();
        msg.set_login_response(resp);
        stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
        return Ok(());
    }

    let salt = config_salt;
    let challenge = generate_random_string(6);

    let mut hash = message_proto::Hash::new();
    hash.salt = salt.clone();
    hash.challenge = challenge.clone();

    let mut msg = message_proto::Message::new();
    msg.set_hash(hash);
    stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
    crate::config::write_log(&format!("[server] Sent Hash challenge"));

    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();

    let mut lr: message_proto::LoginRequest;
    let mut switched_sides = false;
    let login_deadline = Instant::now() + Duration::from_secs(120);
    let mut login_attempt = 0;
    let mut approval_cm_session: Option<String> = None;
    let mut last_login_keepalive = Instant::now();
    let mut keepalives_sent: u32 = 0;
    let mut keepalive_replies: u32 = 0;
    loop {
        if Instant::now() >= login_deadline {
            crate::config::write_log(&format!("[server] Login timeout (120s)"));
            return Ok(());
        }

        if last_login_keepalive.elapsed() >= Duration::from_secs(3) {
            last_login_keepalive = Instant::now();
            let mut td = message_proto::TestDelay::new();
            td.from_client = false;
            let mut keepalive = message_proto::Message::new();
            keepalive.set_test_delay(td);
            keepalives_sent += 1;
            if stream.send_msg(&keepalive.write_to_bytes().map_err(io_err)?).is_err() {
                crate::config::write_log("[server] Viewer left during login");
                return Ok(());
            }
        }

        let data = match stream.recv_msg() {
            Ok(d) => d,
            Err(e) => {
                if e.kind() == io::ErrorKind::TimedOut || e.kind() == io::ErrorKind::WouldBlock {
                    continue;
                }
                crate::config::write_log(&format!("[server] Login recv error: {}", e));
                return Err(e);
            }
        };
        let msg = match message_proto::Message::parse_from_bytes(&data) {
            Ok(m) => m,
            Err(e) => {
                crate::config::write_log(&format!("[server] Login parse error: {}", e));
                continue;
            }
        };

        match &msg.union {
            Some(message_proto::message::Union::TestDelay(_)) => {
                keepalive_replies += 1;
                continue;
            }
            Some(message_proto::message::Union::Misc(_)) => {

                continue;
            }
            Some(message_proto::message::Union::LoginRequest(_)) => {

            }
            Some(message_proto::message::Union::SwitchSidesResponse(ref ssr)) => {
                let switch_lr = ssr.lr.clone().unwrap_or_default();
                if cm::take_switch_sides(&ssr.uuid, &switch_lr.my_id) {
                    crate::config::write_log(&format!("[server] Switch Sides accepted for {}", switch_lr.my_id));
                    lr = switch_lr;
                    switched_sides = true;
                    break;
                }
                crate::config::write_log(&format!("[server] Switch Sides refused for {}: unknown or expired request", switch_lr.my_id));
                let mut resp = message_proto::LoginResponse::new();
                resp.union = Some(message_proto::login_response::Union::Error(
                    "Connection failed".to_string(),
                ));
                let mut msg = message_proto::Message::new();
                msg.set_login_response(resp);
                stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
                return Ok(());
            }
            Some(message_proto::message::Union::InviteRequest(req)) => {
                let req = req.clone();
                return handle_invite_request(stream, &req);
            }
            _ => {
                crate::config::write_log(&format!("[server] Ignoring non-login message during auth"));
                continue;
            }
        }

        lr = match &msg.union {
            Some(message_proto::message::Union::LoginRequest(login_req)) => login_req.clone(),
            _ => continue,
        };

        login_attempt += 1;
        crate::config::write_log(&format!(
            "[server] LoginRequest from {} ({}), platform={} (attempt {})",
            lr.my_id, lr.my_name, lr.my_platform, login_attempt
        ));

        let current_cfg = crate::config::Config::load();
        let current_password = &current_cfg.password;
        let perm_pw = &current_cfg.permanent_password;
        let mut password_ok = false;
        if lr.password.len() == 32 {

            if !current_password.is_empty() {
                let expected = compute_password_hash(current_password, &salt, &challenge);
                let expected_prehashed = compute_prehashed_check(current_password, &challenge);
                if lr.password[..] == expected[..] || lr.password[..] == expected_prehashed[..] {
                    password_ok = true;
                }
            }

            if !password_ok && !perm_pw.is_empty() {
                let expected = compute_password_hash(perm_pw, &salt, &challenge);
                let expected_prehashed = compute_prehashed_check(perm_pw, &challenge);
                if lr.password[..] == expected[..] || lr.password[..] == expected_prehashed[..] {
                    password_ok = true;
                }
            }
        }

        if password_ok {
            crate::config::write_log(&format!("[server] Password OK"));
            count_temporary_password_attempt(current_password, true);
            break;
        }

        if lr.password.is_empty() {

            crate::config::write_log(&format!("[server] Empty password, launching CM for approval..."));
            let session_id = generate_random_string(8);
            approval_cm_session = Some(session_id.clone());
            cm::write_cm_info(&session_id, &lr.my_id, &lr.my_name, &lr.my_platform);
            if switched_sides {
                cm::mark_switched_sides(&session_id);
            }
            cm::spawn_cm_process(&session_id);

            stream.set_read_timeout(Some(Duration::from_millis(200))).ok();
            let cm_deadline = Instant::now() + CM_TIMEOUT;
            let mut cm_accepted = false;
            loop {
                if Instant::now() >= cm_deadline {
                    crate::config::write_log(&format!("[server] CM timeout — rejecting"));
                    cm::cleanup_cm_files(&session_id);
                    cm::signal_cm_ended(&session_id);
                    let mut resp = message_proto::LoginResponse::new();
                    resp.union = Some(message_proto::login_response::Union::Error(
                        "Connection rejected (timeout)".to_string(),
                    ));
                    let mut msg = message_proto::Message::new();
                    msg.set_login_response(resp);
                    stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
                    return Ok(());
                }

                if last_login_keepalive.elapsed() >= Duration::from_secs(3) {
                    last_login_keepalive = Instant::now();
                    let mut td = message_proto::TestDelay::new();
                    td.from_client = false;
                    let mut keepalive = message_proto::Message::new();
                    keepalive.set_test_delay(td);
                    keepalives_sent += 1;
                    if stream.send_msg(&keepalive.write_to_bytes().map_err(io_err)?).is_err() {
                        crate::config::write_log("[server] Viewer left while CM open");
                        cm::cleanup_cm_files(&session_id);
                        cm::signal_cm_ended(&session_id);
                        return Ok(());
                    }
                }

                let recv = stream.recv_msg();
                if let Err(ref e) = recv {
                    if e.kind() != io::ErrorKind::TimedOut && e.kind() != io::ErrorKind::WouldBlock {
                        crate::config::write_log(&format!("[server] Viewer left while CM open, closing approval: {}", e));
                        cm::cleanup_cm_files(&session_id);
                        cm::signal_cm_ended(&session_id);
                        return Ok(());
                    }
                }
                if let Ok(data) = recv {
                    if let Ok(msg) = message_proto::Message::parse_from_bytes(&data) {
                        match &msg.union {
                            Some(message_proto::message::Union::TestDelay(_)) => keepalive_replies += 1,
                            Some(message_proto::message::Union::LoginRequest(new_lr)) => {

                                if new_lr.password.len() == 32 {
                                    let cfg_now = crate::config::Config::load();
                                    let exp1 = compute_password_hash(&cfg_now.password, &salt, &challenge);
                                    let exp1p = compute_prehashed_check(&cfg_now.password, &challenge);
                                    let mut pw_ok = new_lr.password[..] == exp1[..] || new_lr.password[..] == exp1p[..];
                                    if !pw_ok && !cfg_now.permanent_password.is_empty() {
                                        let exp2 = compute_password_hash(&cfg_now.permanent_password, &salt, &challenge);
                                        let exp2p = compute_prehashed_check(&cfg_now.permanent_password, &challenge);
                                        pw_ok = new_lr.password[..] == exp2[..] || new_lr.password[..] == exp2p[..];
                                    }
                                    count_temporary_password_attempt(&cfg_now.password, pw_ok);
                                    if pw_ok {
                                        crate::config::write_log(&format!("[server] Password received while CM open — accepting"));

                                        lr = new_lr.clone();

                                        cm::signal_cm_connected(&session_id);
                                        cm_accepted = true;
                                        break;
                                    } else {

                                        crate::config::write_log(&format!("[server] Wrong password while CM open, sending error"));
                                        let mut resp = message_proto::LoginResponse::new();
                                        resp.union = Some(message_proto::login_response::Union::Error(
                                            "Wrong Password".to_string(),
                                        ));
                                        let mut err_msg = message_proto::Message::new();
                                        err_msg.set_login_response(resp);
                                        let _ = stream.send_msg(&err_msg.write_to_bytes().unwrap_or_default());
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }

                match cm::check_cm_response(&session_id) {
                    Some(true) => {
                        crate::config::write_log(&format!("[server] CM accepted"));

                        cm::signal_cm_connected(&session_id);
                        cm_accepted = true;
                        break;
                    }
                    Some(false) => {
                        crate::config::write_log(&format!("[server] CM rejected"));
                        cm::cleanup_cm_files(&session_id);
                        cm::signal_cm_ended(&session_id);
                        let mut resp = message_proto::LoginResponse::new();
                        resp.union = Some(message_proto::login_response::Union::Error(
                            "Connection rejected".to_string(),
                        ));
                        let mut msg = message_proto::Message::new();
                        msg.set_login_response(resp);
                        stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
                        return Ok(());
                    }
                    None => {}
                }

                std::thread::sleep(CM_POLL_INTERVAL);
            }

            if cm_accepted {
                break;
            }

        } else {

            crate::config::write_log(&format!("[server] Wrong password (attempt {}), sending error and waiting for retry", login_attempt));
            count_temporary_password_attempt(current_password, false);
            let mut resp = message_proto::LoginResponse::new();
            resp.union = Some(message_proto::login_response::Union::Error(
                "Wrong Password".to_string(),
            ));
            let mut msg = message_proto::Message::new();
            msg.set_login_response(resp);
            stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
        }

        if login_attempt >= 5 {
            crate::config::write_log(&format!("[server] Max login attempts reached"));
            return Ok(());
        }
    }

    if let Some(totp_secret) = crate::auth_2fa::get_2fa_secret() {
        crate::config::write_log("[server] 2FA enabled, sending 2FA Required");
        let mut resp_2fa = message_proto::LoginResponse::new();
        resp_2fa.union = Some(message_proto::login_response::Union::Error(
            "2FA Required".to_string(),
        ));
        let mut msg_2fa = message_proto::Message::new();
        msg_2fa.set_login_response(resp_2fa);
        stream.send_msg(&msg_2fa.write_to_bytes().map_err(io_err)?)?;

        stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
        let mut tfa_verified = false;
        let mut tfa_attempts = 0;
        while tfa_attempts < 5 {
            let data = match stream.recv_msg() {
                Ok(d) => d,
                Err(_) => {
                    crate::config::write_log("[server] 2FA: connection closed or timeout");
                    return Ok(());
                }
            };
            let msg = match message_proto::Message::parse_from_bytes(&data) {
                Ok(m) => m,
                Err(_) => continue,
            };
            match &msg.union {
                Some(message_proto::message::Union::Auth2fa(tfa)) => {
                    tfa_attempts += 1;
                    let verdict = crate::tfa_guard::check_code(|| crate::auth_2fa::verify_code(&totp_secret, &tfa.code));
                    if verdict == crate::tfa_guard::TfaVerdict::DeviceLocked {
                        crate::config::write_log("[server] 2FA closed: too many wrong 2FA codes on this device");
                        let mut resp_err = message_proto::LoginResponse::new();
                        resp_err.union = Some(message_proto::login_response::Union::Error(
                            crate::tfa_guard::DEVICE_LOCKED_MSG.to_string(),
                        ));
                        let mut msg_err = message_proto::Message::new();
                        msg_err.set_login_response(resp_err);
                        let _ = stream.send_msg(&msg_err.write_to_bytes().map_err(io_err)?);
                        return Ok(());
                    }
                    if verdict == crate::tfa_guard::TfaVerdict::Right {
                        crate::config::write_log("[server] 2FA code verified");
                        tfa_verified = true;
                        break;
                    } else {
                        crate::config::write_log(&format!(
                            "[server] 2FA wrong code (attempt {})",
                            tfa_attempts
                        ));
                        let mut resp_err = message_proto::LoginResponse::new();
                        resp_err.union = Some(message_proto::login_response::Union::Error(
                            "2FA Required".to_string(),
                        ));
                        let mut msg_err = message_proto::Message::new();
                        msg_err.set_login_response(resp_err);
                        stream.send_msg(&msg_err.write_to_bytes().map_err(io_err)?)?;
                    }
                }
                Some(message_proto::message::Union::TestDelay(_)) => keepalive_replies += 1,
                _ => {}
            }
        }
        if !tfa_verified {
            crate::config::write_log("[server] 2FA failed, disconnecting");
            return Ok(());
        }
    }

    crate::config::write_log(&format!("[server] Password OK, sending PeerInfo"));
    stream.set_max_frame_len(crate::network::MAX_FRAME_LEN);

    let is_file_transfer = lr.union.as_ref().map_or(false, |u| {
        matches!(u, message_proto::login_request::Union::FileTransfer(_))
    });
    let is_port_forward = lr.union.as_ref().map_or(false, |u| {
        matches!(u, message_proto::login_request::Union::PortForward(_))
    });
    let is_terminal = lr.union.as_ref().map_or(false, |u| {
        matches!(u, message_proto::login_request::Union::Terminal(_))
    });
    let port_forward_target = lr.union.as_ref().and_then(|u| match u {
        message_proto::login_request::Union::PortForward(pf) => {
            let host = if pf.host.is_empty() { "127.0.0.1".to_string() } else { pf.host.clone() };
            let port = if pf.port == 0 { 3389u16 } else { pf.port as u16 };
            Some((host, port))
        }
        _ => None,
    });
    crate::config::write_log(&format!("[server] Session type: file_transfer={}, port_forward={}, terminal={}", is_file_transfer, is_port_forward, is_terminal));

    let cfg2_perms = crate::config::Config2::load();
    if is_file_transfer && cfg2_perms.get_option("enable-file-transfer") == "N" {
        crate::config::write_log("[server] File transfer denied — disabled in settings");
        let mut resp = message_proto::LoginResponse::new();
        resp.union = Some(message_proto::login_response::Union::Error(
            "File transfer is not enabled on the remote machine".to_string(),
        ));
        let mut msg = message_proto::Message::new();
        msg.set_login_response(resp);
        stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
        return Ok(());
    }
    if is_terminal && cfg2_perms.get_option("enable-terminal") == "N" {
        crate::config::write_log("[server] Terminal denied — disabled in settings");
        let mut resp = message_proto::LoginResponse::new();
        resp.union = Some(message_proto::login_response::Union::Error(
            "Remote terminal is not enabled on the remote machine".to_string(),
        ));
        let mut msg = message_proto::Message::new();
        msg.set_login_response(resp);
        stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
        return Ok(());
    }
    if is_port_forward && cfg2_perms.get_option("enable-tunnel") == "N" {
        crate::config::write_log("[server] TCP tunneling denied — disabled in settings");
        let mut resp = message_proto::LoginResponse::new();
        resp.union = Some(message_proto::login_response::Union::Error(
            "TCP tunneling is not enabled on the remote machine".to_string(),
        ));
        let mut msg = message_proto::Message::new();
        msg.set_login_response(resp);
        stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
        return Ok(());
    }

    let mut peer_info = message_proto::PeerInfo::new();
    peer_info.username = std::env::var("USERNAME").unwrap_or_default();
    peer_info.hostname = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "XP-PC".into());
    peer_info.platform = "Windows".to_string();
    peer_info.version = env!("CARGO_PKG_VERSION").to_string();
    peer_info.sas_enabled = crate::install::is_installed();
    peer_info.platform_additions = serde_json::json!({ "block_input": true }).to_string();
    peer_info.dashboard_linked = !crate::dashboard::get_dashboard_user_id().is_empty();

    let displays = capture::enumerate_displays();

    if !is_file_transfer && !is_terminal {
        let mut display_infos = Vec::new();
        for d in &displays {
            let mut di = message_proto::DisplayInfo::new();
            di.x = d.x;
            di.y = d.y;
            di.width = d.width;
            di.height = d.height;
            let name_str: String = d.name.iter().filter(|&&c| c != 0).map(|&c| c as u8 as char).collect();
            di.name = name_str;
            di.online = true;
            display_infos.push(di);
        }
        peer_info.displays = display_infos;
        peer_info.current_display = 0;

        let mut encoding = message_proto::SupportedEncoding::new();
        encoding.vp8 = true;
        peer_info.encoding = protobuf::MessageField::some(encoding);
    }

    let mut features = message_proto::Features::new();
    features.privacy_mode = true;
    features.terminal = cfg2_perms.get_option("enable-terminal") != "N";
    peer_info.features = protobuf::MessageField::some(features);

    if is_port_forward {
        wait_keepalive_replies(stream, keepalives_sent, keepalive_replies);
    }

    let mut resp = message_proto::LoginResponse::new();
    resp.union = Some(message_proto::login_response::Union::PeerInfo(peer_info));

    let mut msg = message_proto::Message::new();
    msg.set_login_response(resp);
    stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;

    crate::config::write_log(&format!("[server] Login successful, starting session"));

    let _session_report = if is_terminal || is_port_forward {
        None
    } else {
        let remote_ip = stream.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
        let session_type = if is_file_transfer { "file_transfer" } else { "screen" };
        Some(crate::dashboard::SessionGuard::start(session_type, &remote_ip, &lr.my_name))
    };

    {
        let cfg2 = crate::config::Config2::load();
        let perms = [
            (message_proto::permission_info::Permission::Keyboard, cfg2.get_option("enable-keyboard") != "N"),
            (message_proto::permission_info::Permission::Clipboard, cfg2.get_option("enable-clipboard") != "N"),
            (message_proto::permission_info::Permission::Audio, true),
            (message_proto::permission_info::Permission::File, cfg2.get_option("enable-file-transfer") != "N"),
            (message_proto::permission_info::Permission::Restart, cfg2.get_option("enable-remote-restart") != "N"),
        ];
        if !is_port_forward {
            for (perm, enabled) in perms {
                let mut perm_info = message_proto::PermissionInfo::new();
                perm_info.permission = protobuf::EnumOrUnknown::new(perm);
                perm_info.enabled = enabled;
                let mut misc = message_proto::Misc::new();
                misc.set_permission_info(perm_info);
                let mut pmsg = message_proto::Message::new();
                pmsg.set_misc(misc);
                let _ = stream.send_msg(&pmsg.write_to_bytes().unwrap_or_default());
            }
        }
    }

    let cm_session_id = if let Some(ref existing) = approval_cm_session {
        crate::config::write_log(&format!("[server] Reusing approval CM {} for session", existing));

        existing.clone()
    } else {
        let new_id = generate_random_string(8);
        cm::write_cm_info(&new_id, &lr.my_id, &lr.my_name, &lr.my_platform);
        cm::signal_cm_connected(&new_id);
        cm::spawn_cm_process(&new_id);
        new_id
    };

    set_cm_session(Some(cm_session_id.clone()));

    if is_file_transfer {
        crate::config::write_log(&format!("[server] File transfer session"));

        let result = run_file_transfer_loop(stream, stop);
        set_cm_session(None);
        cm::cleanup_cm_files(&cm_session_id);
        cm::signal_cm_ended(&cm_session_id);
        rotate_password_if_needed();
        return result;
    }

    if is_terminal {
        crate::config::write_log(&format!("[server] Terminal session"));

        let result = crate::terminal_service::run_terminal_loop(stream, stop);
        set_cm_session(None);
        cm::cleanup_cm_files(&cm_session_id);
        cm::signal_cm_ended(&cm_session_id);
        rotate_password_if_needed();
        return result;
    }

    if is_port_forward {
        let (target_host, target_port) = port_forward_target.clone().unwrap_or_else(|| ("127.0.0.1".to_string(), 3389));
        crate::config::write_log(&format!("[server] Port forward session -> {}:{}", target_host, target_port));
        let result = run_port_forward_loop(stream, &target_host, target_port, stop);
        set_cm_session(None);
        cm::cleanup_cm_files(&cm_session_id);
        cm::signal_cm_ended(&cm_session_id);
        rotate_password_if_needed();
        return result;
    }

    platform::try_change_desktop();

    platform::set_prevent_sleep(true);

    let result = run_video_input_loop(stream, &displays, stop, &lr.my_id, lr.option.get_or_default());

    platform::set_prevent_sleep(false);

    set_cm_session(None);
    cm::cleanup_cm_files(&cm_session_id);
    cm::signal_cm_ended(&cm_session_id);
    rotate_password_if_needed();

    result
}

fn handle_invite_request(stream: &mut FramedStream, req: &message_proto::InviteRequest) -> io::Result<()> {
    crate::config::write_log(&format!(
        "[server] Invitation from {} ({}), asking the user",
        req.from_id, req.from_name
    ));
    let session_id = generate_random_string(8);
    cm::write_invite_marker(&session_id, &req.from_id, &req.from_name, &req.password_to_connect);
    cm::write_cm_info(&session_id, &req.from_id, &req.from_name, "Invite");
    cm::spawn_cm_process(&session_id);

    stream.set_read_timeout(Some(Duration::from_millis(200))).ok();
    let deadline = Instant::now() + CM_TIMEOUT;
    let mut last_keepalive = Instant::now();
    let mut answer = None;
    while answer.is_none() && Instant::now() < deadline {
        if last_keepalive.elapsed() >= Duration::from_secs(3) {
            last_keepalive = Instant::now();
            let mut td = message_proto::TestDelay::new();
            td.from_client = false;
            let mut keepalive = message_proto::Message::new();
            keepalive.set_test_delay(td);
            if stream.send_msg(&keepalive.write_to_bytes().map_err(io_err)?).is_err() {
                crate::config::write_log("[server] Inviter went away before the user answered");
                break;
            }
        }
        if let Err(e) = stream.recv_msg() {
            if e.kind() != io::ErrorKind::TimedOut && e.kind() != io::ErrorKind::WouldBlock {
                crate::config::write_log(&format!("[server] Inviter disconnected: {}", e));
                break;
            }
        }
        answer = cm::check_cm_response(&session_id);
        if answer.is_none() {
            std::thread::sleep(CM_POLL_INTERVAL);
        }
    }
    cm::cleanup_cm_files(&session_id);
    cm::signal_cm_ended(&session_id);

    let accepted = answer == Some(true);
    crate::config::write_log(&format!(
        "[server] Invitation from {} {}",
        req.from_id,
        if accepted { "accepted" } else { "declined" }
    ));
    let mut resp = message_proto::InviteResponse::new();
    resp.accepted = accepted;
    if !accepted {
        resp.reason = "Declined".to_string();
    }
    let mut msg = message_proto::Message::new();
    msg.set_invite_response(resp);
    let _ = stream.send_msg(&msg.write_to_bytes().map_err(io_err)?);
    Ok(())
}

fn count_temporary_password_attempt(current_password: &str, success: bool) {
    const MAX_CONSECUTIVE_FAILURES: u32 = 10;
    static ATTEMPTS: std::sync::Mutex<(String, u32)> = std::sync::Mutex::new((String::new(), 0));

    if current_password.is_empty() {
        return;
    }
    let mut attempts = ATTEMPTS.lock().unwrap_or_else(|e| e.into_inner());
    if attempts.0 != current_password {
        *attempts = (current_password.to_string(), 0);
    }
    if success {
        attempts.1 = 0;
        return;
    }
    attempts.1 += 1;
    if attempts.1 < MAX_CONSECUTIVE_FAILURES {
        return;
    }
    attempts.1 = 0;
    crate::config::write_log(&format!("[server] {} wrong passwords in a row", MAX_CONSECUTIVE_FAILURES));
    rotate_password_if_needed();
}

fn rotate_password_if_needed() {
    let cfg2 = crate::config::Config2::load();
    let ua = cfg2.get_option("unattended-access");
    if ua != "Y" {
        let new_pw = crate::config::generate_random_string(6);
        let mut cfg = crate::config::Config::load();
        cfg.password = new_pw;
        cfg.save();
        crate::config::write_log(&format!("[server] Password rotated (unattended access disabled)"));
    }
}

fn video_target_fps(image_quality: message_proto::ImageQuality, custom_fps: u32) -> u64 {
    if custom_fps > 0 {
        return custom_fps.clamp(5, 30) as u64;
    }
    match image_quality {
        message_proto::ImageQuality::Low => 10,
        message_proto::ImageQuality::Best => 25,
        _ => 20,
    }
}

fn apply_video_option(
    opt: &message_proto::OptionMessage,
    image_quality: &mut message_proto::ImageQuality,
    quality_ratio: &mut f32,
    custom_fps: &mut u32,
) -> bool {
    let mut changed = false;
    if let Ok(q) = opt.image_quality.enum_value() {
        if q != message_proto::ImageQuality::NotSet {
            *image_quality = q;
            *quality_ratio = match q {
                message_proto::ImageQuality::Low => 0.5,
                message_proto::ImageQuality::Best => 1.5,
                _ => 1.0,
            };
            changed = true;
        }
    }
    if opt.custom_image_quality > 0 {
        let ratio = ((opt.custom_image_quality >> 8) & 0xFFF) as f32 * 2.0 / 100.0;
        *quality_ratio = ratio.clamp(0.1, 2.0);
        changed = true;
    }
    if opt.custom_fps > 0 {
        *custom_fps = (opt.custom_fps as u32).clamp(5, 30);
        changed = true;
    }
    changed
}

fn run_video_input_loop(
    stream: &mut FramedStream,
    displays: &[capture::DisplayInfo],
    stop: &Arc<AtomicBool>,
    peer_id: &str,
    initial_option: &message_proto::OptionMessage,
) -> io::Result<()> {
    struct SessionEndGuard {
        lock_after_end: std::rc::Rc<std::cell::Cell<bool>>,
        session_id: u32,
    }
    impl Drop for SessionEndGuard {
        fn drop(&mut self) {
            release_mouse_owner(self.session_id);
            input::release_all_held_keys();
            crate::privacy::turn_off();
            input::block_input(false);
            if self.lock_after_end.get() {
                crate::config::write_log("[server] Locking the screen after session end");
                platform::lock_screen();
            }
        }
    }
    let lock_after_end = std::rc::Rc::new(std::cell::Cell::new(false));
    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
    let _session_end_guard = SessionEndGuard { lock_after_end: lock_after_end.clone(), session_id };

    if displays.is_empty() {
        return Err(io::Error::new(io::ErrorKind::Other, "No displays found"));
    }

    let mut image_quality = message_proto::ImageQuality::NotSet;
    let mut quality_ratio: f32 = 1.0;
    let mut custom_fps: u32 = 0;
    apply_video_option(initial_option, &mut image_quality, &mut quality_ratio, &mut custom_fps);
    let mut viewer_view_only = option_yes(initial_option.disable_keyboard) == Some(true);
    let mut viewer_clipboard_off = option_yes(initial_option.disable_clipboard) == Some(true);
    let mut file_copy_paste = option_yes(initial_option.enable_file_transfer) == Some(true);
    lock_after_end.set(option_yes(initial_option.lock_after_session_end) == Some(true));

    let d = &displays[0];
    let (mut video, mut base_bitrate_kbps) = start_video(d, quality_ratio, video_frame_interval(image_quality, custom_fps))?;
    let mut screen_width = d.width;
    let mut screen_height = d.height;
    let mut display_x = d.x;
    let mut display_y = d.y;
    let mut primary_size = if d.x == 0 && d.y == 0 { (d.width, d.height) } else { capture::primary_screen_size() };
    let mut last_screen_check = Instant::now();
    let mut failed_restart_size = None;
    let mut last_cursor_handle: usize = 0;
    let mut last_cursor_pos: (i32, i32) = (i32::MIN, i32::MIN);
    let mut last_cursor_check = Instant::now();
    let mut injected_moves_at_last_change = input::injected_pointer_moves();
    let mut show_remote_cursor = option_yes(initial_option.show_remote_cursor) == Some(true);

    stream.set_read_timeout(Some(Duration::from_millis(1))).ok();

    let mut last_clipboard_check = Instant::now();
    let mut last_clipboard_text = String::new();
    let clipboard_check_interval = Duration::from_secs(1);
    let session_started = Instant::now();
    let mut last_message_at = Instant::now();
    let mut end_reason = "stopped by the app";
    let mut loop_stats = LoopStats::new();

    let mut last_cm_check = Instant::now();
    let mut last_keepalive = Instant::now();
    let mut pending_link: Option<(String, Instant)> = None;

    let cfg2 = crate::config::Config2::load();
    let mut keyboard_enabled = cfg2.get_option("enable-keyboard") != "N";
    let mut clipboard_enabled = cfg2.get_option("enable-clipboard") != "N";
    let mut audio_enabled = true;

    'session: loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let pass_started = Instant::now();

        if last_cm_check.elapsed() >= Duration::from_millis(500) {
            last_cm_check = Instant::now();
            if cm_disconnect_requested() {
                crate::config::write_log("[server] CM user disconnected session");
                send_session_close(stream);
                end_reason = "closed on this computer";
                break;
            }
        }

        if platform::desktop_changed() {
            platform::try_change_desktop();
        }

        let (incoming, link_error) = stream.recv_waiting(MAX_PEER_MESSAGES_PER_PASS);
        let received = incoming.len();
        if received > 0 {
            last_message_at = Instant::now();
            loop_stats.messages += received;
            loop_stats.max_batch = loop_stats.max_batch.max(received);
        }
        for msg in merge_mouse_move_runs(parse_peer_messages(incoming)) {
            if let Some(message_proto::message::Union::Misc(ref misc)) = msg.union {
                if let Some(message_proto::misc::Union::SwitchSidesRequest(ref req)) = misc.union {
                    crate::config::write_log(&format!("[server] Switch Sides request received from {}", peer_id));
                    send_session_close(stream);

                    if let Ok(uuid_bytes) = std::convert::TryInto::<[u8; 16]>::try_into(req.uuid.to_vec()) {
                        let uuid_str = format!(
                            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                            u32::from_be_bytes([uuid_bytes[0], uuid_bytes[1], uuid_bytes[2], uuid_bytes[3]]),
                            u16::from_be_bytes([uuid_bytes[4], uuid_bytes[5]]),
                            u16::from_be_bytes([uuid_bytes[6], uuid_bytes[7]]),
                            uuid_bytes[8], uuid_bytes[9],
                            uuid_bytes[10], uuid_bytes[11], uuid_bytes[12], uuid_bytes[13], uuid_bytes[14], uuid_bytes[15]
                        );
                        crate::config::write_log(&format!("[server] Spawning reverse connection with UUID {}", uuid_str));

                        let exe = std::env::current_exe().unwrap_or_default();
                        let _ = std::process::Command::new(&exe)
                            .args(["--connect", peer_id, "--switch_uuid", &uuid_str])
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .spawn();
                    }

                    end_reason = "switched sides";
                    break 'session;
                }
            }

            if let Some(message_proto::message::Union::Misc(ref misc)) = msg.union {
                if let Some(message_proto::misc::Union::LinkDashboardRequest(ref req)) = misc.union {
                    let code = req.invite_code.trim().to_string();
                    crate::config::write_log("[server] LinkDashboardRequest received");
                    let reason = if code.is_empty() {
                        Some("invalid_invite")
                    } else if pending_link.is_some() {
                        Some("busy")
                    } else {
                        match crate::dashboard::validate_invite(&code) {
                            Ok((_, new_user_id, _, account_name)) => {
                                let existing = crate::dashboard::get_dashboard_user_id();
                                if !existing.is_empty() && existing == new_user_id {
                                    Some("already_linked")
                                } else {
                                    let mut asked = false;
                                    if let Some(cm_sid) = get_cm_session() {
                                        let sid = &cm_sid; {
                                            let _ = std::fs::remove_file(cm::cm_link_response_path(sid));
                                            asked = std::fs::write(cm::cm_link_request_path(sid), &account_name).is_ok();
                                        }
                                    }
                                    if asked {
                                        pending_link = Some((code.clone(), Instant::now()));
                                        None
                                    } else {
                                        Some("link_failed")
                                    }
                                }
                            }
                            Err(e) => {
                                crate::config::write_log(&format!("[server] LinkDashboard validate_invite failed: {}", e));
                                Some("invalid_invite")
                            }
                        }
                    };
                    if let Some(r) = reason {
                        let _ = stream.send_msg(&link_dashboard_response_msg(false, r).write_to_bytes().unwrap_or_default());
                    }
                }
            }

            if let Some(message_proto::message::Union::Misc(ref misc)) = msg.union {
                if let Some(message_proto::misc::Union::Option(ref opt)) = misc.union {
                    match opt.show_remote_cursor.enum_value() {
                        Ok(message_proto::option_message::BoolOption::Yes) => show_remote_cursor = true,
                        Ok(message_proto::option_message::BoolOption::No) => show_remote_cursor = false,
                        _ => {}
                    }
                    if apply_video_option(opt, &mut image_quality, &mut quality_ratio, &mut custom_fps) {
                        let kbps = scaled_bitrate_kbps(base_bitrate_kbps, quality_ratio);
                        video.send(video_worker::VideoCommand::Bitrate(kbps));
                        video.send(video_worker::VideoCommand::FrameInterval(video_frame_interval(
                            image_quality,
                            custom_fps,
                        )));
                        crate::config::write_log(&format!(
                            "[server] Video options applied: quality_ratio={:.2} kbps={} fps={}",
                            quality_ratio, kbps, video_target_fps(image_quality, custom_fps)
                        ));
                    }
                    if keyboard_enabled {
                        if let Some(on) = option_yes(opt.privacy_mode) {
                            let reply = set_privacy_mode(on, "");
                            let _ = stream.send_msg(&reply.write_to_bytes().unwrap_or_default());
                        }
                        if let Some(on) = option_yes(opt.block_input) {
                            let ok = input::block_input(on);
                            crate::config::write_log(&format!(
                                "[server] Block user input {} requested by peer -> {}",
                                if on { "on" } else { "off" },
                                if ok { "ok" } else { "failed" }
                            ));
                            let state = match (on, ok) {
                                (true, true) => message_proto::back_notification::BlockInputState::BlkOnSucceeded,
                                (true, false) => message_proto::back_notification::BlockInputState::BlkOnFailed,
                                (false, true) => message_proto::back_notification::BlockInputState::BlkOffSucceeded,
                                (false, false) => message_proto::back_notification::BlockInputState::BlkOffFailed,
                            };
                            let _ = stream.send_msg(&block_input_msg(state).write_to_bytes().unwrap_or_default());
                        }
                        if let Some(lock) = option_yes(opt.lock_after_session_end) {
                            lock_after_end.set(lock);
                        }
                    }
                    if let Some(view_only) = option_yes(opt.disable_keyboard) {
                        viewer_view_only = view_only;
                    }
                    if let Some(off) = option_yes(opt.disable_clipboard) {
                        viewer_clipboard_off = off;
                        if off {
                            last_clipboard_text.clear();
                        }
                    }
                    if let Some(on) = option_yes(opt.enable_file_transfer) {
                        file_copy_paste = on;
                    }
                }
                let refresh_requested = match &misc.union {
                    Some(message_proto::misc::Union::RefreshVideo(r)) => *r,
                    Some(message_proto::misc::Union::RefreshVideoDisplay(_)) => true,
                    _ => false,
                };
                if refresh_requested {
                    video.send(video_worker::VideoCommand::Keyframe);
                    crate::config::write_log("[server] Refresh requested, forcing keyframe");
                }
            }

            if let Some(message_proto::message::Union::Cliprdr(ref cliprdr)) = msg.union {
                if clipboard_enabled && !viewer_clipboard_off && file_copy_paste {
                    let replies = crate::clipboard_file::handle_cliprdr_host(cliprdr);
                    for reply in replies {
                        let _ = stream.send_msg(&reply.write_to_bytes().unwrap_or_default());
                    }
                }
            } else if let Some(reply) = handle_peer_message(
                &msg,
                session_id,
                screen_width,
                screen_height,
                keyboard_enabled && !viewer_view_only,
                clipboard_enabled && !viewer_clipboard_off,
            ) {
                let _ = stream.send_msg(&reply.write_to_bytes().unwrap_or_default());
            }
        }
        if let Some(e) = link_error {
            crate::config::write_log(&format!(
                "[server] Peer disconnected: {} (last message {} ms before)",
                e,
                last_message_at.elapsed().as_millis()
            ));
            end_reason = "peer disconnected";
            break;
        }

        if let Some(cm_sid) = get_cm_session() {
            let sid = &cm_sid; {
                let path = cm::cm_perm_path(sid);
                if let Ok(text) = std::fs::read_to_string(&path) {
                    let _ = std::fs::remove_file(&path);
                    for entry in text.split(';') {
                        let (perm_name, enabled) = match entry.trim().split_once('|') {
                            Some((name, value)) => (name, value == "1"),
                            None => continue,
                        };
                        let (perm, current, setting) = match perm_name {
                            "keyboard" => (message_proto::permission_info::Permission::Keyboard, &mut keyboard_enabled, "enable-keyboard"),
                            "clipboard" => (message_proto::permission_info::Permission::Clipboard, &mut clipboard_enabled, "enable-clipboard"),
                            "audio" => (message_proto::permission_info::Permission::Audio, &mut audio_enabled, ""),
                            _ => continue,
                        };
                        if enabled && !setting.is_empty() && crate::config::Config2::load().get_option(setting) == "N" {
                            continue;
                        }
                        if *current == enabled {
                            continue;
                        }
                        *current = enabled;
                        crate::config::write_log(&format!("[server] Permission change: {}={}", perm_name, enabled));
                        if perm_name == "clipboard" && !enabled {
                            last_clipboard_text.clear();
                        }
                        let mut perm_info = message_proto::PermissionInfo::new();
                        perm_info.permission = protobuf::EnumOrUnknown::new(perm);
                        perm_info.enabled = enabled;
                        let mut misc = message_proto::Misc::new();
                        misc.set_permission_info(perm_info);
                        let mut msg = message_proto::Message::new();
                        msg.set_misc(misc);
                        let _ = stream.send_msg(&msg.write_to_bytes().unwrap_or_default());
                    }
                }
            }
        }

        if clipboard_enabled && !viewer_clipboard_off && last_clipboard_check.elapsed() >= clipboard_check_interval {
            last_clipboard_check = Instant::now();

            let files_msg = if file_copy_paste {
                crate::clipboard_file::check_clipboard_files_change()
            } else {
                None
            };
            if let Some(msg) = files_msg {
                let _ = stream.send_msg(&msg.write_to_bytes().unwrap_or_default());
            } else if let Some(msg) = crate::clipboard::check_clipboard_change(&mut last_clipboard_text) {
                let _ = stream.send_msg(&msg.write_to_bytes().unwrap_or_default());
            }
        }

        if pending_link.is_some() {
            let response = {
                let mut found = None;
                if let Some(cm_sid) = get_cm_session() {
                    let sid = &cm_sid; {
                        let path = cm::cm_link_response_path(sid);
                        if let Ok(text) = std::fs::read_to_string(&path) {
                            let _ = std::fs::remove_file(&path);
                            found = Some(text.trim() == "Y");
                        }
                    }
                }
                found
            };
            if let Some(accepted) = response {
                let (code, _) = pending_link.take().unwrap();
                let reply = if !accepted {
                    link_dashboard_response_msg(false, "declined")
                } else {
                    match crate::dashboard::link_with_code(&code) {
                        Ok(()) => {
                            let mut cfg2 = crate::config::Config2::load();
                            cfg2.set_option("last_enrolled_invite_code", &code);
                            cfg2.save();
                            link_dashboard_response_msg(true, "")
                        }
                        Err(e) => {
                            crate::config::write_log(&format!("[server] LinkDashboard link_device failed: {}", e));
                            link_dashboard_response_msg(false, if e.contains("\"device_limit\"") { "device_limit" } else { "link_failed" })
                        }
                    }
                };
                let _ = stream.send_msg(&reply.write_to_bytes().unwrap_or_default());
            } else if pending_link.as_ref().map_or(false, |(_, started)| started.elapsed() >= Duration::from_secs(120)) {
                pending_link = None;
                if let Some(cm_sid) = get_cm_session() {
                    let sid = &cm_sid; {
                        let _ = std::fs::remove_file(cm::cm_link_request_path(sid));
                        let _ = std::fs::remove_file(cm::cm_link_response_path(sid));
                    }
                }
                let _ = stream.send_msg(&link_dashboard_response_msg(false, "timeout").write_to_bytes().unwrap_or_default());
            }
        }

        if let Some(cm_sid) = get_cm_session() {
            let sid = &cm_sid; {
                let path = cm::cm_chat_send_path(sid);
                if let Ok(text) = std::fs::read_to_string(&path) {
                    let _ = std::fs::remove_file(&path);
                    if !text.is_empty() {
                        let mut chat = message_proto::ChatMessage::new();
                        chat.text = text;
                        let mut misc = message_proto::Misc::new();
                        misc.union = Some(message_proto::misc::Union::ChatMessage(chat));
                        let mut msg = message_proto::Message::new();
                        msg.set_misc(misc);
                        let _ = stream.send_msg(&msg.write_to_bytes().unwrap_or_default());
                    }
                }
            }
        }

        let now = Instant::now();
        if now.duration_since(last_keepalive) >= Duration::from_secs(3) {
            last_keepalive = now;
            let mut td = message_proto::TestDelay::new();
            td.from_client = false;
            let mut msg = message_proto::Message::new();
            msg.set_test_delay(td);
            if let Err(e) = stream.send_msg(&msg.write_to_bytes().map_err(io_err)?) {
                crate::config::write_log(&format!("[server] Keepalive send error: {}", e));
                end_reason = "keepalive send failed";
                break;
            }
        }

        if crate::privacy::take_turned_off_locally() {
            let off = privacy_mode_msg(
                message_proto::back_notification::PrivacyModeState::PrvOffByPeer,
                String::new(),
                "",
            );
            let _ = stream.send_msg(&off.write_to_bytes().map_err(io_err)?);
        }

        if now.duration_since(last_cursor_check) >= Duration::from_millis(100) {
            last_cursor_check = now;
            if let Some(cs) = platform::get_cursor() {
                if cs.visible {
                    if cs.cursor_handle != 0 && cs.cursor_handle != last_cursor_handle {
                        if let Some(data) = platform::get_cursor_data(cs.cursor_handle).filter(|d| {
                            d.width > 0
                                && d.height > 0
                                && d.colors.len() == (d.width * d.height * 4) as usize
                        }) {
                            let mut colors = data.colors;
                            let mut i = 0;
                            while i + 2 < colors.len() {
                                colors.swap(i, i + 2);
                                i += 4;
                            }
                            let mut cd = message_proto::CursorData::new();
                            cd.id = data.id;
                            cd.hotx = data.hotx;
                            cd.hoty = data.hoty;
                            cd.width = data.width;
                            cd.height = data.height;
                            cd.colors = file_transfer::zstd_wrap_raw(&colors).into();
                            let mut msg = message_proto::Message::new();
                            msg.set_cursor_data(cd);
                            let _ = stream.send_msg(&msg.write_to_bytes().map_err(io_err)?);
                            last_cursor_handle = cs.cursor_handle;
                        }
                    }
                    let pos = (cs.x - display_x, cs.y - display_y);
                    if show_remote_cursor && pos != last_cursor_pos {
                        last_cursor_pos = pos;
                        let injected_moves = input::injected_pointer_moves();
                        let own_echo = is_own_pointer_echo(
                            MOUSE_OWNER_SESSION.load(Ordering::SeqCst),
                            session_id,
                            injected_moves != injected_moves_at_last_change,
                            input::pointer_moved_within(OWN_POINTER_ECHO_WINDOW),
                        );
                        injected_moves_at_last_change = injected_moves;
                        if !own_echo {
                            let mut cp = message_proto::CursorPosition::new();
                            cp.x = pos.0;
                            cp.y = pos.1;
                            let mut msg = message_proto::Message::new();
                            msg.set_cursor_position(cp);
                            let _ = stream.send_msg(&msg.write_to_bytes().map_err(io_err)?);
                        }
                    }
                }
            }
        }

        if last_screen_check.elapsed() >= SCREEN_SIZE_CHECK_INTERVAL {
            last_screen_check = Instant::now();
            let size_now = capture::primary_screen_size();
            if size_now != primary_size && size_now.0 > 0 && size_now.1 > 0 {
                let restarted = capture::enumerate_displays().into_iter().next().map(|d| {
                    start_video(&d, quality_ratio, video_frame_interval(image_quality, custom_fps)).map(|started| (d, started))
                });
                match restarted {
                    Some(Ok((d, (new_video, new_base_bitrate_kbps)))) => {
                        drop(std::mem::replace(&mut video, new_video));
                        base_bitrate_kbps = new_base_bitrate_kbps;
                        primary_size = size_now;
                        failed_restart_size = None;
                        screen_width = d.width;
                        screen_height = d.height;
                        display_x = d.x;
                        display_y = d.y;
                        last_cursor_pos = (i32::MIN, i32::MIN);
                        crate::config::write_log(&format!(
                            "[server] Screen size changed to {}x{}, video restarted",
                            d.width, d.height
                        ));
                        if let Err(e) = stream.send_msg(&switch_display_msg(&d).write_to_bytes().unwrap_or_default()) {
                            crate::config::write_log(&format!("[server] Send screen size error: {}", e));
                            end_reason = "screen size send failed";
                            break 'session;
                        }
                    }
                    failed => {
                        if failed_restart_size != Some(size_now) {
                            failed_restart_size = Some(size_now);
                            let reason = match failed {
                                Some(Err(e)) => e.to_string(),
                                _ => "no display found".to_string(),
                            };
                            crate::config::write_log(&format!(
                                "[server] Screen size changed to {}x{}, video restart failed, will retry: {}",
                                size_now.0, size_now.1, reason
                            ));
                        }
                    }
                }
            }
        }

        let mut frames_sent = 0;
        loop {
            match video.next_frame() {
                video_worker::NextFrame::Ready(frame) => {
                    let send_started = Instant::now();
                    if let Err(e) = stream.send_msg(&frame) {
                        crate::config::write_log(&format!("[server] Send VP8 frame error: {}", e));
                        end_reason = "video frame send failed";
                        break 'session;
                    }
                    loop_stats.send.add(send_started.elapsed());
                    loop_stats.bytes += frame.len();
                    frames_sent += 1;
                }
                video_worker::NextFrame::NotYet => break,
                video_worker::NextFrame::Stopped => {
                    crate::config::write_log("[server] Video worker stopped");
                    end_reason = "video worker stopped";
                    break 'session;
                }
            }
        }

        loop_stats.longest_pass = loop_stats.longest_pass.max(pass_started.elapsed());
        loop_stats.log_if_due();
        if received == 0 && frames_sent == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    crate::config::write_log(&format!(
        "[server] Session loop ended after {} s: {}",
        session_started.elapsed().as_secs(),
        end_reason
    ));
    crate::clipboard_file::reset();
    Ok(())
}

struct LoopStats {
    since: Instant,
    messages: usize,
    max_batch: usize,
    bytes: usize,
    send: video_worker::Timing,
    longest_pass: Duration,
}

impl LoopStats {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            messages: 0,
            max_batch: 0,
            bytes: 0,
            send: video_worker::Timing::default(),
            longest_pass: Duration::ZERO,
        }
    }

    fn log_if_due(&mut self) {
        let elapsed = self.since.elapsed();
        if elapsed < video_worker::STATS_EVERY {
            return;
        }
        crate::config::write_log(&format!(
            "[server] {}s: msgs={} max_batch={} frames={} kb={} send_ms={} longest_pass_ms={}",
            elapsed.as_secs(),
            self.messages,
            self.max_batch,
            self.send.count(),
            self.bytes / 1024,
            self.send,
            self.longest_pass.as_millis()
        ));
        *self = Self::new();
    }
}

fn handle_peer_message(msg: &message_proto::Message, session_id: u32, screen_w: i32, screen_h: i32, keyboard_enabled: bool, clipboard_enabled: bool) -> Option<message_proto::Message> {
    match &msg.union {
        Some(message_proto::message::Union::MouseEvent(me)) => {
            if keyboard_enabled && claim_mouse(me, session_id) {
                handle_mouse_event(me, screen_w, screen_h);
            }
        }
        Some(message_proto::message::Union::KeyEvent(ke)) => {
            if keyboard_enabled {
                handle_key_event(ke);
            }
        }
        Some(message_proto::message::Union::Clipboard(cb)) => {
            if clipboard_enabled {
                crate::clipboard::handle_clipboard_message(cb);
            }
        }
        Some(message_proto::message::Union::MultiClipboards(mc)) => {
            if clipboard_enabled {
                crate::clipboard::handle_multi_clipboards_message(mc);
            }
        }
        Some(message_proto::message::Union::Misc(misc)) => {
            return handle_misc(misc);
        }
        Some(message_proto::message::Union::TestDelay(_td)) => {
            return None;
        }
        _ => {}
    }
    None
}

const MAX_PEER_MESSAGES_PER_PASS: usize = 256;
const OWN_POINTER_ECHO_WINDOW: Duration = Duration::from_millis(500);

fn is_own_pointer_echo(
    mouse_owner: u32,
    session_id: u32,
    injected_since_last_change: bool,
    injected_just_now: bool,
) -> bool {
    mouse_owner == session_id && (injected_since_last_change || injected_just_now)
}

fn parse_peer_messages(raw: Vec<Vec<u8>>) -> Vec<message_proto::Message> {
    raw.iter()
        .filter_map(|data| message_proto::Message::parse_from_bytes(data).ok())
        .collect()
}

fn is_mouse_move(msg: &message_proto::Message) -> bool {
    matches!(&msg.union, Some(message_proto::message::Union::MouseEvent(me)) if me.mask & 0x7 == MOUSE_TYPE_MOVE)
}

fn merge_mouse_move_runs(messages: Vec<message_proto::Message>) -> Vec<message_proto::Message> {
    let mut kept: Vec<message_proto::Message> = Vec::with_capacity(messages.len());
    for msg in messages {
        if is_mouse_move(&msg) && kept.last().map_or(false, is_mouse_move) {
            kept.pop();
        }
        kept.push(msg);
    }
    kept
}

const MOUSE_TYPE_MOVE: i32 = 0;
const MOUSE_TYPE_DOWN: i32 = 1;
const MOUSE_TYPE_UP: i32 = 2;
const MOUSE_TYPE_WHEEL: i32 = 3;
const MOUSE_TYPE_TRACKPAD: i32 = 4;
const WHEEL_DELTA: i32 = 120;

const MOUSE_BUTTON_LEFT: i32 = 0x01;
const MOUSE_BUTTON_RIGHT: i32 = 0x02;
const MOUSE_BUTTON_WHEEL: i32 = 0x04;
const MOUSE_BUTTON_BACK: i32 = 0x08;
const MOUSE_BUTTON_FORWARD: i32 = 0x10;

static NEXT_SESSION_ID: AtomicU32 = AtomicU32::new(1);
static MOUSE_OWNER_SESSION: AtomicU32 = AtomicU32::new(0);

fn claim_mouse(me: &message_proto::MouseEvent, session_id: u32) -> bool {
    let owner = MOUSE_OWNER_SESSION.load(Ordering::SeqCst);
    if owner == 0 || owner == session_id || me.mask & 0x7 == MOUSE_TYPE_DOWN {
        MOUSE_OWNER_SESSION.store(session_id, Ordering::SeqCst);
        true
    } else {
        false
    }
}

fn release_mouse_owner(session_id: u32) {
    MOUSE_OWNER_SESSION
        .compare_exchange(session_id, 0, Ordering::SeqCst, Ordering::SeqCst)
        .ok();
}

fn handle_mouse_event(me: &message_proto::MouseEvent, _screen_w: i32, _screen_h: i32) {
    let mask = me.mask;
    let x = me.x;
    let y = me.y;

    let evt_type = mask & 0x7;
    let buttons = mask >> 3;

    match evt_type {
        MOUSE_TYPE_MOVE => {
            input::mouse_move_to(x, y);
        }
        MOUSE_TYPE_DOWN => {

            if x != 0 || y != 0 {
                input::mouse_move_to(x, y);
            }
            match buttons {
                MOUSE_BUTTON_LEFT => input::mouse_down(input::MouseButton::Left),
                MOUSE_BUTTON_RIGHT => input::mouse_down(input::MouseButton::Right),
                MOUSE_BUTTON_WHEEL => input::mouse_down(input::MouseButton::Middle),
                MOUSE_BUTTON_BACK => input::mouse_down(input::MouseButton::Back),
                MOUSE_BUTTON_FORWARD => input::mouse_down(input::MouseButton::Forward),
                _ => {}
            }
        }
        MOUSE_TYPE_UP => {
            if x != 0 || y != 0 {
                input::mouse_move_to(x, y);
            }
            match buttons {
                MOUSE_BUTTON_LEFT => input::mouse_up(input::MouseButton::Left),
                MOUSE_BUTTON_RIGHT => input::mouse_up(input::MouseButton::Right),
                MOUSE_BUTTON_WHEEL => input::mouse_up(input::MouseButton::Middle),
                MOUSE_BUTTON_BACK => input::mouse_up(input::MouseButton::Back),
                MOUSE_BUTTON_FORWARD => input::mouse_up(input::MouseButton::Forward),
                _ => {}
            }
        }
        MOUSE_TYPE_WHEEL | MOUSE_TYPE_TRACKPAD => {
            let wheel_delta = if evt_type == MOUSE_TYPE_WHEEL { WHEEL_DELTA } else { 1 };
            let hscroll = -x * wheel_delta;
            let vscroll = y * wheel_delta;
            if vscroll != 0 {
                input::mouse_scroll(vscroll);
            }
            if hscroll != 0 {
                input::mouse_hscroll(hscroll);
            }
        }
        _ => {}
    }
}

fn handle_key_event(ke: &message_proto::KeyEvent) {
    if let Some(message_proto::key_event::Union::ControlKey(ck)) = &ke.union {
        if ck.enum_value_or_default() == message_proto::ControlKey::CtrlAltDel {
            if ke.down || ke.press {
                let sent = platform::send_ctrl_alt_del();
                crate::config::write_log(&format!("[server] Ctrl+Alt+Del sent={}", sent));
            }
            return;
        }
    }
    let down = ke.down;
    let mode = ke.mode.enum_value_or(message_proto::KeyboardMode::Legacy);

    match mode {
        message_proto::KeyboardMode::Legacy => legacy_keyboard_mode(ke),
        message_proto::KeyboardMode::Translate => translate_keyboard_mode(ke),
        message_proto::KeyboardMode::Map => map_keyboard_mode(ke),
        _ => legacy_keyboard_mode(ke),
    }

    if ke.press {
        if let Some(message_proto::key_event::Union::ControlKey(ck)) = &ke.union {
            if let Some(vk) = control_key_to_vk(*ck) {
                input::vk_event(vk, true);
                input::vk_event(vk, false);
            }
        }
    }
}

fn legacy_keyboard_mode(ke: &message_proto::KeyEvent) {
    let down = ke.down;

    let has_modifiers = ke.modifiers.iter().any(|m| {
        let k = m.enum_value_or_default();
        matches!(k,
            message_proto::ControlKey::Control |
            message_proto::ControlKey::RControl |
            message_proto::ControlKey::Alt |
            message_proto::ControlKey::RAlt |
            message_proto::ControlKey::Meta |
            message_proto::ControlKey::RWin
        )
    });

    match &ke.union {
        Some(message_proto::key_event::Union::ControlKey(ck)) => {
            if let Some(vk) = control_key_to_vk(*ck) {
                input::vk_event(vk, down);
            }
        }
        Some(message_proto::key_event::Union::Chr(chr)) => {

            input::legacy_char_event(*chr, down, has_modifiers);
        }
        Some(message_proto::key_event::Union::Unicode(ch)) => {

            if let Ok(c) = char::try_from(*ch) {
                if down {
                    input::unicode_char_down(c as u16);
                } else {
                    input::unicode_char_up(c as u16);
                }
            }
        }
        Some(message_proto::key_event::Union::Seq(seq)) => {

            input::unicode_sequence(seq);
        }
        Some(message_proto::key_event::Union::Win2winHotkey(code)) => {
            input::win2win_hotkey_event(*code, down);
        }
        _ => {}
    }
}

fn translate_keyboard_mode(ke: &message_proto::KeyEvent) {
    let down = ke.down;

    match &ke.union {
        Some(message_proto::key_event::Union::Chr(code)) => {
            input::translate_chr_event(*code, down);
        }
        Some(message_proto::key_event::Union::Seq(seq)) => {

            input::unicode_sequence(seq);
        }
        Some(message_proto::key_event::Union::Win2winHotkey(code)) => {
            input::win2win_hotkey_event(*code, down);
        }
        Some(message_proto::key_event::Union::ControlKey(ck)) => {
            if let Some(vk) = control_key_to_vk(*ck) {
                input::vk_event(vk, down);
            }
        }
        _ => {}
    }
}

fn map_keyboard_mode(ke: &message_proto::KeyEvent) {
    let down = ke.down;

    match &ke.union {
        Some(message_proto::key_event::Union::Chr(code)) => {

            input::key_event(*code as u16, down);
        }
        Some(message_proto::key_event::Union::ControlKey(ck)) => {
            if let Some(vk) = control_key_to_vk(*ck) {
                input::vk_event(vk, down);
            }
        }
        Some(message_proto::key_event::Union::Seq(seq)) => {
            input::unicode_sequence(seq);
        }
        _ => {}
    }
}

const SCREEN_SIZE_CHECK_INTERVAL: Duration = Duration::from_millis(500);

fn bitrate_for_size_kbps(width: i32, height: i32) -> u32 {
    ((width.max(0) as u32).saturating_mul(height.max(0) as u32) / 100).max(200)
}

fn scaled_bitrate_kbps(base_kbps: u32, quality_ratio: f32) -> u32 {
    ((base_kbps as f32 * quality_ratio) as u32).max(200)
}

fn video_frame_interval(image_quality: message_proto::ImageQuality, custom_fps: u32) -> Duration {
    Duration::from_millis(1000 / video_target_fps(image_quality, custom_fps))
}

fn start_video(
    d: &capture::DisplayInfo,
    quality_ratio: f32,
    frame_interval: Duration,
) -> io::Result<(video_worker::VideoWorker, u32)> {
    let capturer = CapturerGDI::new(&d.name, d.width, d.height)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    let mut encoder = vpx::Vp8Encoder::new(d.width as u32, d.height as u32)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    crate::config::write_log(&format!("[server] VP8 encoder initialized ({}x{})", d.width, d.height));
    let base_kbps = bitrate_for_size_kbps(d.width, d.height);
    if (quality_ratio - 1.0).abs() > f32::EPSILON {
        let kbps = scaled_bitrate_kbps(base_kbps, quality_ratio);
        if !encoder.set_bitrate(kbps) {
            crate::config::write_log(&format!("[server] set_bitrate({}) failed, keeping default", kbps));
        }
    }
    Ok((video_worker::VideoWorker::start(capturer, encoder, frame_interval), base_kbps))
}

fn switch_display_msg(d: &capture::DisplayInfo) -> message_proto::Message {
    let mut sd = message_proto::SwitchDisplay::new();
    sd.display = 0;
    sd.x = d.x;
    sd.y = d.y;
    sd.width = d.width;
    sd.height = d.height;
    let mut misc = message_proto::Misc::new();
    misc.set_switch_display(sd);
    let mut msg = message_proto::Message::new();
    msg.set_misc(misc);
    msg
}

fn link_dashboard_response_msg(accepted: bool, reason: &str) -> message_proto::Message {
    let mut resp = message_proto::LinkDashboardResponse::new();
    resp.accepted = accepted;
    resp.reason = reason.to_string();
    let mut misc = message_proto::Misc::new();
    misc.union = Some(message_proto::misc::Union::LinkDashboardResponse(resp));
    let mut msg = message_proto::Message::new();
    msg.set_misc(misc);
    msg
}

fn option_yes(value: protobuf::EnumOrUnknown<message_proto::option_message::BoolOption>) -> Option<bool> {
    match value.enum_value() {
        Ok(message_proto::option_message::BoolOption::Yes) => Some(true),
        Ok(message_proto::option_message::BoolOption::No) => Some(false),
        _ => None,
    }
}

fn block_input_msg(state: message_proto::back_notification::BlockInputState) -> message_proto::Message {
    let mut notification = message_proto::BackNotification::new();
    notification.set_block_input_state(state);
    let mut misc = message_proto::Misc::new();
    misc.set_back_notification(notification);
    let mut msg = message_proto::Message::new();
    msg.set_misc(misc);
    msg
}

fn privacy_mode_msg(
    state: message_proto::back_notification::PrivacyModeState,
    details: String,
    impl_key: &str,
) -> message_proto::Message {
    let mut notification = message_proto::BackNotification::new();
    notification.set_privacy_mode_state(state);
    notification.details = details;
    notification.impl_key = impl_key.to_string();
    let mut misc = message_proto::Misc::new();
    misc.set_back_notification(notification);
    let mut msg = message_proto::Message::new();
    msg.set_misc(misc);
    msg
}

fn set_privacy_mode(on: bool, impl_key: &str) -> message_proto::Message {
    use message_proto::back_notification::PrivacyModeState;
    let (state, details) = if on {
        match crate::privacy::turn_on() {
            Ok(()) => (PrivacyModeState::PrvOnSucceeded, String::new()),
            Err(e) => (PrivacyModeState::PrvOnFailed, e),
        }
    } else {
        crate::privacy::turn_off();
        (PrivacyModeState::PrvOffSucceeded, String::new())
    };
    crate::config::write_log(&format!(
        "[server] Privacy mode {} requested by peer -> {:?}",
        if on { "on" } else { "off" },
        state
    ));
    privacy_mode_msg(state, details, impl_key)
}

fn handle_misc(misc: &message_proto::Misc) -> Option<message_proto::Message> {
    match &misc.union {
        Some(message_proto::misc::Union::ChatMessage(chat)) => {
            crate::config::write_log(&format!("[server] Chat: {}", chat.text));

            if let Some(cm_sid) = get_cm_session() {
                let sid = &cm_sid; {
                    cm::append_chat_message(sid, "Peer", &chat.text);
                }
            }
        }
        Some(message_proto::misc::Union::CloseReason(reason)) => {
            crate::config::write_log(&format!("[server] Peer closed: {}", reason));
        }
        Some(message_proto::misc::Union::TogglePrivacyMode(t)) => {
            return Some(set_privacy_mode(t.on, &t.impl_key));
        }
        Some(message_proto::misc::Union::RestartRemoteDevice(_)) => {
            crate::config::write_log(&format!("[server] Restart requested by remote peer"));

            let restart_opt = crate::config::Config2::load().get_option("enable-remote-restart");
            if restart_opt == "N" {
                crate::config::write_log("[server] Remote restart denied — disabled in settings");
                return None;
            }

            unsafe {
                #[repr(C)]
                struct Luid { low: u32, high: i32 }
                #[repr(C)]
                struct LuidAndAttributes { luid: Luid, attributes: u32 }
                #[repr(C)]
                struct TokenPrivileges { count: u32, privileges: [LuidAndAttributes; 1] }

                extern "system" {
                    fn GetCurrentProcess() -> *mut std::ffi::c_void;
                    fn OpenProcessToken(proc_h: *mut std::ffi::c_void, access: u32, token: *mut *mut std::ffi::c_void) -> i32;
                    fn LookupPrivilegeValueA(system: *const u8, name: *const u8, luid: *mut Luid) -> i32;
                    fn AdjustTokenPrivileges(token: *mut std::ffi::c_void, disable: i32, new_state: *mut TokenPrivileges, buf: u32, prev: *mut std::ffi::c_void, ret: *mut u32) -> i32;
                    fn CloseHandle(h: *mut std::ffi::c_void) -> i32;
                    fn ExitWindowsEx(flags: u32, reason: u32) -> i32;
                }

                let mut token: *mut std::ffi::c_void = std::ptr::null_mut();
                if OpenProcessToken(GetCurrentProcess(), 0x0020 | 0x0008, &mut token) != 0 {
                    let mut luid = Luid { low: 0, high: 0 };
                    if LookupPrivilegeValueA(std::ptr::null(), b"SeShutdownPrivilege\0".as_ptr(), &mut luid) != 0 {
                        let mut tp = TokenPrivileges {
                            count: 1,
                            privileges: [LuidAndAttributes { luid, attributes: 0x00000002 }],
                        };
                        AdjustTokenPrivileges(token, 0, &mut tp, 0, std::ptr::null_mut(), std::ptr::null_mut());
                    }
                    CloseHandle(token);
                }
                let ret = ExitWindowsEx(0x02 | 0x04, 0);
                crate::config::write_log(&format!("[server] ExitWindowsEx returned {}", ret));
            }
        }
        _ => {}
    }
    None
}

fn control_key_to_vk(ck: protobuf::EnumOrUnknown<message_proto::ControlKey>) -> Option<u16> {
    use message_proto::ControlKey;
    let ck = ck.enum_value_or_default();
    let vk = match ck {
        ControlKey::Alt => 0x12,
        ControlKey::Backspace => 0x08,
        ControlKey::CapsLock => 0x14,
        ControlKey::Control => 0x11,
        ControlKey::Delete => 0x2E,
        ControlKey::DownArrow => 0x28,
        ControlKey::End => 0x23,
        ControlKey::Escape => 0x1B,
        ControlKey::F1 => 0x70,
        ControlKey::F2 => 0x71,
        ControlKey::F3 => 0x72,
        ControlKey::F4 => 0x73,
        ControlKey::F5 => 0x74,
        ControlKey::F6 => 0x75,
        ControlKey::F7 => 0x76,
        ControlKey::F8 => 0x77,
        ControlKey::F9 => 0x78,
        ControlKey::F10 => 0x79,
        ControlKey::F11 => 0x7A,
        ControlKey::F12 => 0x7B,
        ControlKey::Home => 0x24,
        ControlKey::LeftArrow => 0x25,
        ControlKey::Meta => 0x5B,
        ControlKey::PageDown => 0x22,
        ControlKey::PageUp => 0x21,
        ControlKey::Return => 0x0D,
        ControlKey::RightArrow => 0x27,
        ControlKey::Shift => 0x10,
        ControlKey::Space => 0x20,
        ControlKey::Tab => 0x09,
        ControlKey::UpArrow => 0x26,
        ControlKey::Numpad0 => 0x60,
        ControlKey::Numpad1 => 0x61,
        ControlKey::Numpad2 => 0x62,
        ControlKey::Numpad3 => 0x63,
        ControlKey::Numpad4 => 0x64,
        ControlKey::Numpad5 => 0x65,
        ControlKey::Numpad6 => 0x66,
        ControlKey::Numpad7 => 0x67,
        ControlKey::Numpad8 => 0x68,
        ControlKey::Numpad9 => 0x69,
        ControlKey::Insert => 0x2D,
        ControlKey::Scroll => 0x91,
        ControlKey::NumLock => 0x90,
        ControlKey::Pause => 0x13,
        ControlKey::Multiply => 0x6A,
        ControlKey::Add => 0x6B,
        ControlKey::Subtract => 0x6D,
        ControlKey::Decimal => 0x6E,
        ControlKey::Divide => 0x6F,
        ControlKey::RShift => 0xA1,
        ControlKey::RControl => 0xA3,
        ControlKey::RAlt => 0xA5,
        ControlKey::Apps => 0x5D,
        ControlKey::RWin => 0x5C,
        ControlKey::VolumeMute => 0xAD,
        ControlKey::VolumeDown => 0xAE,
        ControlKey::VolumeUp => 0xAF,
        ControlKey::LockScreen => {
            platform::lock_screen();
            return None;
        }
        _ => return None,
    };
    Some(vk)
}

pub fn compute_password_hash(password: &str, salt: &str, challenge: &str) -> [u8; 32] {
    crate::crypto::compute_password_hash(password, salt, challenge)
}

fn compute_prehashed_check(password: &str, challenge: &str) -> [u8; 32] {
    use crate::crypto::Sha256;
    let mut h1 = Sha256::new();
    h1.update(password.as_bytes());
    let d1 = h1.finalize();
    let mut h2 = Sha256::new();
    h2.update(&d1);
    h2.update(challenge.as_bytes());
    h2.finalize()
}

fn generate_random_string(len: usize) -> String {
    crate::config::generate_random_string(len)
}

fn wait_keepalive_replies(stream: &mut FramedStream, sent: u32, mut replies: u32) {
    let deadline = Instant::now() + Duration::from_secs(3);
    stream.set_read_timeout(Some(Duration::from_millis(250))).ok();
    while replies < sent && Instant::now() < deadline {
        match stream.recv_msg() {
            Ok(data) => {
                if let Ok(msg) = message_proto::Message::parse_from_bytes(&data) {
                    if let Some(message_proto::message::Union::TestDelay(_)) = msg.union {
                        replies += 1;
                    }
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    }
}

fn run_port_forward_loop(
    stream: &mut FramedStream,
    target_host: &str,
    target_port: u16,
    stop: &Arc<AtomicBool>,
) -> io::Result<()> {
    use std::net::TcpStream as StdTcpStream;

    crate::config::write_log(&format!("[server/pf] Connecting to target {}:{}", target_host, target_port));

    let addrs: Vec<std::net::SocketAddr> =
        std::net::ToSocketAddrs::to_socket_addrs(&(target_host, target_port))?
            .collect();
    if addrs.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "DNS resolve failed for tunnel target"));
    }
    let mut target = StdTcpStream::connect_timeout(&addrs[0], Duration::from_secs(5))?;
    target.set_nodelay(true).ok();
    target.set_nonblocking(true).ok();

    crate::config::write_log("[server/pf] Connected to target, starting bidirectional relay");
    stream.set_read_timeout(Some(Duration::from_millis(20))).ok();

    let mut buf = [0u8; 65536];
    let mut from_viewer = vec![0u8; 65536];
    let mut idle_count = 0u32;
    let mut last_cm_check = Instant::now();
    let mut last_switch_check = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) { break; }

        if last_cm_check.elapsed() >= Duration::from_millis(500) {
            last_cm_check = Instant::now();
            if cm_disconnect_requested() {
                crate::config::write_log("[server/pf] CM user disconnected session");
                break;
            }
        }
        if last_switch_check.elapsed() >= Duration::from_secs(2) {
            last_switch_check = Instant::now();
            if crate::config::Config2::load().get_option("enable-tunnel") == "N" {
                crate::config::write_log("[server/pf] TCP Tunneling switched off, ending tunnel");
                break;
            }
        }

        let mut had_data = false;

        match stream.read_raw(&mut from_viewer) {
            Ok(0) => break,
            Ok(n) => {
                had_data = true;
                use std::io::Write;
                if target.write_all(&from_viewer[..n]).is_err() { break; }
                target.flush().ok();
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }

        match std::io::Read::read(&mut target, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                had_data = true;
                if stream.write_raw(&buf[..n]).is_err() { break; }
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }

        if !had_data {
            idle_count += 1;
            if idle_count > 10 {
                std::thread::sleep(Duration::from_millis(5));
            }
        } else {
            idle_count = 0;
        }
    }

    crate::config::write_log("[server/pf] Port forward session ended");
    Ok(())
}

pub fn file_transfer_allowed() -> bool {
    crate::config::Config2::load().get_option("enable-file-transfer") != "N"
}

fn close_file_transfer_denied(stream: &mut FramedStream) {
    crate::config::write_log("[server/ft] File transfer permission removed, closing the session");
    let mut misc = message_proto::Misc::new();
    misc.set_close_reason("No permission of file transfer".to_string());
    let mut msg = message_proto::Message::new();
    msg.set_misc(misc);
    let _ = stream.send_msg(&msg.write_to_bytes().unwrap_or_default());
    std::thread::sleep(Duration::from_millis(150));
}

fn run_file_transfer_loop(
    stream: &mut FramedStream,
    stop: &Arc<AtomicBool>,
) -> io::Result<()> {
    crate::config::write_log("[server/ft] Entering file transfer loop");

    stream.set_read_timeout(Some(Duration::from_millis(100))).ok();

    let mut send_jobs: HashMap<i32, SendJob> = HashMap::new();

    let mut write_jobs: HashMap<i32, WriteJob> = HashMap::new();
    let mut timeout_count: u64 = 0;

    let mut delayed_dir_sent = false;
    let mut last_keepalive = Instant::now();
    let mut last_cm_check = Instant::now();
    let mut show_hidden = false;

    loop {
        if stop.load(Ordering::Relaxed) {
            crate::config::write_log("[server/ft] Stop flag set, exiting loop");
            break;
        }

        if last_cm_check.elapsed() >= Duration::from_millis(500) {
            last_cm_check = Instant::now();
            if cm_disconnect_requested() {
                crate::config::write_log("[server/ft] CM user disconnected session");
                send_session_close(stream);
                break;
            }
            if !file_transfer_allowed() {
                close_file_transfer_denied(stream);
                break;
            }
        }

        if last_keepalive.elapsed() >= Duration::from_secs(3) {
            last_keepalive = Instant::now();
            let mut td = message_proto::TestDelay::new();
            td.from_client = false;
            let mut msg = message_proto::Message::new();
            msg.set_test_delay(td);
            if stream.send_msg(&msg.write_to_bytes().map_err(io_err)?).is_err() {
                break;
            }
        }

        if next_ready_send(&send_jobs).is_some() && stream.bytes_waiting() == 0 {
            send_pending_blocks(stream, &mut send_jobs)?;
            continue;
        }

        let data = match stream.recv_msg() {
            Ok(d) => d,
            Err(ref e) if e.kind() == io::ErrorKind::TimedOut || e.kind() == io::ErrorKind::WouldBlock => {
                timeout_count += 1;

                if !delayed_dir_sent && timeout_count >= 5 {
                    delayed_dir_sent = true;

                    let home = crate::file_transfer::host_home_dir();
                    let fd = if !home.is_empty() && std::path::Path::new(&home).is_dir() {
                        file_transfer::read_dir_to_proto(&home, false)
                            .unwrap_or_else(|_| file_transfer::get_drives())
                    } else {
                        file_transfer::get_drives()
                    };
                    crate::config::write_log(&format!("[server/ft] Sending delayed initial dir: path='{}' {} entries", fd.path, fd.entries.len()));
                    let mut fr = message_proto::FileResponse::new();
                    fr.set_dir(fd);
                    let mut msg = message_proto::Message::new();
                    msg.set_file_response(fr);
                    let _ = stream.send_msg(&msg.write_to_bytes().map_err(io_err)?);
                }
                if timeout_count % 50 == 1 {
                    crate::config::write_log(&format!("[server/ft] Waiting for messages... (timeouts={})", timeout_count));
                }

                send_pending_blocks(stream, &mut send_jobs)?;
                continue;
            }
            Err(e) => {
                crate::config::write_log(&format!("[server/ft] Peer disconnected: {}", e));
                break;
            }
        };

        if let Ok(msg) = message_proto::Message::parse_from_bytes(&data) {
            match msg.union {
                Some(message_proto::message::Union::FileAction(fa)) => {
                    handle_file_action(stream, fa, &mut send_jobs, &mut write_jobs, &mut show_hidden)?;
                }
                Some(message_proto::message::Union::FileResponse(fr)) => {
                    handle_file_response_server(stream, fr, &mut write_jobs)?;
                }
                Some(message_proto::message::Union::TestDelay(_td)) => {
                }
                Some(message_proto::message::Union::Misc(misc)) => {
                    match &misc.union {
                        Some(message_proto::misc::Union::CloseReason(reason)) => {
                            crate::config::write_log(&format!("[server/ft] Peer closed: {}", reason));
                            break;
                        }
                        Some(message_proto::misc::Union::ChatMessage(chat)) => {
                            crate::config::write_log(&format!("[server/ft] Chat: {}", chat.text));
                            if let Some(cm_sid) = get_cm_session() {
                                let sid = &cm_sid; {
                                    cm::append_chat_message(sid, "Peer", &chat.text);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        send_pending_blocks(stream, &mut send_jobs)?;
    }

    Ok(())
}

struct SendFile {
    path: String,
    is_dir_marker: bool,
}

#[derive(Debug, PartialEq)]
enum SendStage {
    Announce,
    Waiting,
    Sending,
}

#[derive(Debug, PartialEq)]
enum SendStep {
    Digest(i32),
    Wait,
    Block(i32),
    DirMarker(i32),
    Done(i32),
}

enum SendAnswer {
    Skip,
    From(u64),
}

struct SendJob {
    id: i32,
    files: Vec<SendFile>,
    current: usize,
    offset: u64,
    blk_id: u32,
    stage: SendStage,
}

impl SendJob {
    fn new(id: i32, files: Vec<SendFile>, first_file: i32) -> Self {
        let current = if first_file > 0 && (first_file as usize) < files.len() {
            first_file as usize
        } else {
            0
        };
        SendJob { id, files, current, offset: 0, blk_id: 0, stage: SendStage::Announce }
    }

    fn next_step(&self) -> SendStep {
        let file_num = self.current as i32;
        match self.files.get(self.current) {
            None => SendStep::Done(self.files.len() as i32),
            Some(f) if f.is_dir_marker => SendStep::DirMarker(file_num),
            Some(_) => match self.stage {
                SendStage::Announce => SendStep::Digest(file_num),
                SendStage::Waiting => SendStep::Wait,
                SendStage::Sending => SendStep::Block(file_num),
            },
        }
    }

    fn next_file(&mut self) {
        self.current += 1;
        self.offset = 0;
        self.blk_id = 0;
        self.stage = SendStage::Announce;
    }

    fn digest_sent(&mut self) {
        self.stage = SendStage::Waiting;
    }

    fn confirm(&mut self, file_num: i32, answer: SendAnswer) -> bool {
        if self.stage != SendStage::Waiting || file_num != self.current as i32 {
            return false;
        }
        match answer {
            SendAnswer::Skip => self.next_file(),
            SendAnswer::From(offset) => {
                self.offset = offset;
                self.stage = SendStage::Sending;
            }
        }
        true
    }

    fn block_sent(&mut self, len: usize) {
        if len == 0 {
            self.next_file();
        } else {
            self.offset += len as u64;
            self.blk_id += 1;
        }
    }
}

fn next_ready_send(send_jobs: &HashMap<i32, SendJob>) -> Option<i32> {
    send_jobs
        .iter()
        .filter(|(_, job)| job.next_step() != SendStep::Wait)
        .map(|(id, _)| *id)
        .min()
}

struct WriteJob {
    path: String,
    offset: u64,
    id: i32,
    file_num: i32,
    done: bool,
}

fn send_parent_refresh(stream: &mut FramedStream, deleted_path: &str, include_hidden: bool) -> io::Result<()> {
    let parent = std::path::Path::new(deleted_path)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let fd = if parent.is_empty() {
        file_transfer::get_drives()
    } else {
        match file_transfer::read_dir_to_proto(&parent, include_hidden) {
            Ok(fd) => fd,
            Err(e) => {
                crate::config::write_log(&format!("[server/ft] Parent refresh read error: {}", e));
                return Ok(());
            }
        }
    };
    let mut fr = message_proto::FileResponse::new();
    fr.set_dir(fd);
    let mut msg = message_proto::Message::new();
    msg.set_file_response(fr);
    stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
    Ok(())
}

fn send_upload_overwrite_decision(
    stream: &mut FramedStream,
    id: i32,
    file_num: i32,
    dest_path: &str,
    client_file_size: u64,
) -> io::Result<()> {
    if std::path::Path::new(dest_path).is_file() {
        let mut digest = message_proto::FileTransferDigest::new();
        digest.id = id;
        digest.file_num = file_num;
        digest.file_size = client_file_size;
        digest.transferred_size = 0;
        digest.is_upload = true;
        let mut fr = message_proto::FileResponse::new();
        fr.set_digest(digest);
        let mut msg = message_proto::Message::new();
        msg.set_file_response(fr);
        stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
        crate::config::write_log(&format!("[server/ft] Dest exists, sent overwrite Digest: id={} file_num={}", id, file_num));
    } else {
        let mut sc = message_proto::FileTransferSendConfirmRequest::new();
        sc.id = id;
        sc.file_num = file_num;
        sc.union = Some(message_proto::file_transfer_send_confirm_request::Union::OffsetBlk(0));
        let mut fa = message_proto::FileAction::new();
        fa.union = Some(message_proto::file_action::Union::SendConfirm(sc));
        let mut msg = message_proto::Message::new();
        msg.set_file_action(fa);
        stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
        crate::config::write_log(&format!("[server/ft] Dest absent, auto-confirmed upload: id={} file_num={}", id, file_num));
    }
    Ok(())
}

fn handle_file_action(
    stream: &mut FramedStream,
    fa: message_proto::FileAction,
    send_jobs: &mut HashMap<i32, SendJob>,
    write_jobs: &mut HashMap<i32, WriteJob>,
    show_hidden: &mut bool,
) -> io::Result<()> {
    match fa.union {
        Some(message_proto::file_action::Union::ReadDir(rd)) => {
            crate::config::write_log(&format!("[server/ft] ReadDir request: path='{}', hidden={}", rd.path, rd.include_hidden));
            *show_hidden = rd.include_hidden;
            let home;
            let path = if rd.path.is_empty() {
                home = file_transfer::host_home_dir();
                home.as_str()
            } else {
                rd.path.as_str()
            };
            let fd = if path.is_empty() || path == "/" {
                file_transfer::get_drives()
            } else {
                file_transfer::read_dir_to_proto(path, rd.include_hidden)
                    .unwrap_or_else(|e| {
                        crate::config::write_log(&format!("[server/ft] ReadDir error: {}", e));
                        let mut fd = message_proto::FileDirectory::new();
                        fd.path = path.to_string();
                        fd
                    })
            };
            crate::config::write_log(&format!("[server/ft] ReadDir response: path='{}', entries={}", fd.path, fd.entries.len()));
            let mut fr = message_proto::FileResponse::new();
            fr.set_dir(fd);
            let mut msg = message_proto::Message::new();
            msg.set_file_response(fr);
            stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
        }
        Some(message_proto::file_action::Union::Receive(recv_req)) => {

            let id = recv_req.id;
            let dest_path = recv_req.path.clone();
            crate::config::write_log(&format!("[server/ft] Receive (upload): id={} dest='{}' files_count={}", id, dest_path, recv_req.files.len()));

            if let Some(parent) = std::path::Path::new(&dest_path).parent() {
                if !parent.exists() {
                    let _ = std::fs::create_dir_all(parent);
                    crate::config::write_log(&format!("[server/ft] Created parent dir: '{}'", parent.display()));
                }
            }

            let is_single_file = recv_req.files.len() <= 1
                && recv_req.files.first().map(|f| f.name.is_empty()).unwrap_or(true);
            if is_single_file {

                let client_file_size = recv_req.files.first().map(|f| f.size).unwrap_or(0);

                crate::config::write_log(&format!("[server/ft] Write job (single): id={} file_num=0 dest='{}' client_size={}", id, dest_path, client_file_size));
                write_jobs.insert(id * 1000, WriteJob {
                    path: dest_path.clone(),
                    offset: 0,
                    id,
                    file_num: 0,
                    done: false,
                });
            } else {

                for (i, fe) in recv_req.files.iter().enumerate() {

                    if fe.name.ends_with('/') {
                        let dir_path = std::path::Path::new(&dest_path).join(&fe.name);
                        let _ = std::fs::create_dir_all(&dir_path);
                        crate::config::write_log(&format!("[server/ft] Created empty dir: '{}'", dir_path.display()));
                        continue;
                    }
                    let file_path = std::path::Path::new(&dest_path).join(&fe.name)
                        .to_string_lossy().to_string();
                    crate::config::write_log(&format!("[server/ft] Write job (multi): id={} file_num={} dest='{}'", id, i, file_path));
                    write_jobs.insert(id * 1000 + i as i32, WriteJob {
                        path: file_path.clone(),
                        offset: 0,
                        id,
                        file_num: i as i32,
                        done: false,
                    });
                }
                crate::config::write_log(&format!("[server/ft] Processed {} files for multi-file upload", recv_req.files.len()));
            }
        }
        Some(message_proto::file_action::Union::Send(send_req)) => {
            let id = send_req.id;
            let path = send_req.path.clone();
            crate::config::write_log(&format!("[server/ft] Send request (download): id={} path='{}' file_num={}", id, path, send_req.file_num));

            let p = std::path::Path::new(&path);
            if p.is_file() || p.is_dir() {
                let entries = file_transfer::get_recursive_files(&path, send_req.include_hidden)
                    .unwrap_or_default();
                let files: Vec<SendFile> = entries
                    .iter()
                    .map(|entry| SendFile {
                        path: if entry.name.is_empty() {
                            path.clone()
                        } else {
                            p.join(&entry.name).to_string_lossy().to_string()
                        },
                        is_dir_marker: entry.name.ends_with('/'),
                    })
                    .collect();

                let mut fd = message_proto::FileDirectory::new();
                fd.id = id;
                fd.path = path.clone();
                fd.entries = entries.into();
                let mut fr = message_proto::FileResponse::new();
                fr.set_dir(fd);
                let mut msg = message_proto::Message::new();
                msg.set_file_response(fr);
                stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;

                crate::config::write_log(&format!("[server/ft] Queued send job: id={} files={} path='{}'", id, files.len(), path));
                send_jobs.insert(id, SendJob::new(id, files, send_req.file_num));
            } else {
                let mut err = message_proto::FileTransferError::new();
                err.id = id;
                err.file_num = send_req.file_num;
                err.error = "Not exists".to_string();
                let mut fr = message_proto::FileResponse::new();
                fr.set_error(err);
                let mut msg = message_proto::Message::new();
                msg.set_file_response(fr);
                stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
                crate::config::write_log(&format!("[server/ft] Send error: path '{}' not found", path));
            }
        }
        Some(message_proto::file_action::Union::SendConfirm(confirm)) => {
            let answer = match confirm.union {
                Some(message_proto::file_transfer_send_confirm_request::Union::Skip(true)) => SendAnswer::Skip,
                Some(message_proto::file_transfer_send_confirm_request::Union::OffsetBlk(offset)) => SendAnswer::From(offset as u64),
                _ => SendAnswer::From(0),
            };
            let accepted = send_jobs
                .get_mut(&confirm.id)
                .map(|job| job.confirm(confirm.file_num, answer))
                .unwrap_or(false);
            crate::config::write_log(&format!("[server/ft] SendConfirm: id={} file_num={} accepted={}", confirm.id, confirm.file_num, accepted));
        }
        Some(message_proto::file_action::Union::Create(create)) => {
            let mut fr = message_proto::FileResponse::new();
            match std::fs::create_dir_all(&create.path) {
                Ok(_) => {
                    let mut done = message_proto::FileTransferDone::new();
                    done.id = create.id;
                    fr.set_done(done);
                }
                Err(e) => {
                    crate::config::write_log(&format!("[server/ft] Create dir error: {}", e));
                    let mut err = message_proto::FileTransferError::new();
                    err.id = create.id;
                    err.error = e.to_string();
                    fr.set_error(err);
                }
            }
            if create.id != 0 {
                send_file_response(stream, fr)?;
            }
        }
        Some(message_proto::file_action::Union::RemoveDir(rd)) => {
            crate::config::write_log(&format!("[server/ft] RemoveDir: path='{}' id={} recursive={}", rd.path, rd.id, rd.recursive));
            let result = if rd.recursive {
                std::fs::remove_dir_all(&rd.path)
            } else {
                std::fs::remove_dir(&rd.path)
            };
            match result {
                Ok(_) => {
                    crate::config::write_log(&format!("[server/ft] RemoveDir OK: '{}'", rd.path));
                    send_parent_refresh(stream, &rd.path, *show_hidden)?;
                }
                Err(e) => crate::config::write_log(&format!("[server/ft] RemoveDir error: {}", e)),
            }
        }
        Some(message_proto::file_action::Union::RemoveFile(rf)) => {
            crate::config::write_log(&format!("[server/ft] RemoveFile: path='{}' id={} file_num={}", rf.path, rf.id, rf.file_num));
            match std::fs::remove_file(&rf.path) {
                Ok(_) => {
                    crate::config::write_log(&format!("[server/ft] RemoveFile OK: '{}'", rf.path));
                    send_parent_refresh(stream, &rf.path, *show_hidden)?;
                }
                Err(e) => crate::config::write_log(&format!("[server/ft] RemoveFile error: {}", e)),
            }
        }
        Some(message_proto::file_action::Union::Cancel(cancel)) => {

            send_jobs.remove(&cancel.id);
            write_jobs.retain(|_, job| job.id != cancel.id);
        }
        Some(message_proto::file_action::Union::Rename(rename)) => {
            let src = std::path::Path::new(&rename.path);
            if let Some(parent) = src.parent() {
                let dest = parent.join(&rename.new_name);
                if let Err(e) = std::fs::rename(src, &dest) {
                    crate::config::write_log(&format!("[server/ft] Rename error: {}", e));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn handle_file_response_server(
    stream: &mut FramedStream,
    fr: message_proto::FileResponse,
    write_jobs: &mut HashMap<i32, WriteJob>,
) -> io::Result<()> {

    let fr_type = match &fr.union {
        Some(message_proto::file_response::Union::Block(b)) => format!("Block(id={} fn={} len={})", b.id, b.file_num, b.data.len()),
        Some(message_proto::file_response::Union::Done(d)) => format!("Done(id={} fn={})", d.id, d.file_num),
        Some(message_proto::file_response::Union::Error(e)) => format!("Error(id={} err={})", e.id, e.error),
        Some(message_proto::file_response::Union::Digest(d)) => format!("Digest(id={} fn={} size={})", d.id, d.file_num, d.file_size),
        Some(message_proto::file_response::Union::Dir(d)) => format!("Dir(path={} entries={})", d.path, d.entries.len()),
        _ => "Unknown".to_string(),
    };
    crate::config::write_log(&format!("[server/ft] FileResponse: {} (write_jobs={})", fr_type, write_jobs.len()));

    match fr.union {
        Some(message_proto::file_response::Union::Block(block)) => {
            let key = block.id * 1000 + block.file_num;
            if let Some(job) = write_jobs.get_mut(&key) {
                if job.done { return Ok(()); }

                let decoded = if block.compressed {
                    file_transfer::zstd_decompress(&block.data)
                } else {
                    block.data.to_vec()
                };
                match file_transfer::write_file_block(&job.path, &decoded, job.offset) {
                    Ok(_) => {
                        job.offset += decoded.len() as u64;
                        if block.blk_id % 100 == 0 {
                            crate::config::write_log(&format!("[server/ft] Writing block: id={} file_num={} blk={} offset={}",
                                block.id, block.file_num, block.blk_id, job.offset));
                        }
                    }
                    Err(e) => {
                        crate::config::write_log(&format!("[server/ft] Write error: id={} file_num={} err={}", block.id, block.file_num, e));
                        job.done = true;

                        let mut err = message_proto::FileTransferError::new();
                        err.id = block.id;
                        err.file_num = block.file_num;
                        err.error = e.to_string();
                        let mut fr_err = message_proto::FileResponse::new();
                        fr_err.set_error(err);
                        let mut msg = message_proto::Message::new();
                        msg.set_file_response(fr_err);
                        stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)?;
                    }
                }
            } else {
                crate::config::write_log(&format!("[server/ft] Received block for unknown job: id={} file_num={} key={}", block.id, block.file_num, key));
            }
        }
        Some(message_proto::file_response::Union::Digest(d)) => {
            if let Some(job) = write_jobs.get(&(d.id * 1000 + d.file_num)) {
                let path = job.path.clone();
                send_upload_overwrite_decision(stream, d.id, d.file_num, &path, d.file_size)?;
            }
        }
        Some(message_proto::file_response::Union::Done(done)) => {
            let before = write_jobs.len();
            write_jobs.retain(|_, job| job.id != done.id);
            let closed = before - write_jobs.len();
            if closed > 0 {
                crate::config::write_log(&format!("[server/ft] Write complete: id={} file_num={} files={}", done.id, done.file_num, closed));
                let mut echo = message_proto::FileTransferDone::new();
                echo.id = done.id;
                echo.file_num = done.file_num;
                let mut fr_echo = message_proto::FileResponse::new();
                fr_echo.set_done(echo);
                let mut msg_echo = message_proto::Message::new();
                msg_echo.set_file_response(fr_echo);
                stream.send_msg(&msg_echo.write_to_bytes().map_err(io_err)?)?;
            } else {
                crate::config::write_log(&format!("[server/ft] Done for unknown job: id={} file_num={}", done.id, done.file_num));
            }
        }
        _ => {}
    }
    Ok(())
}

fn send_file_response(stream: &mut FramedStream, fr: message_proto::FileResponse) -> io::Result<()> {
    let mut msg = message_proto::Message::new();
    msg.set_file_response(fr);
    stream.send_msg(&msg.write_to_bytes().map_err(io_err)?)
}

fn send_pending_blocks(
    stream: &mut FramedStream,
    send_jobs: &mut HashMap<i32, SendJob>,
) -> io::Result<()> {
    let id = match next_ready_send(send_jobs) {
        Some(id) => id,
        None => return Ok(()),
    };
    let job = match send_jobs.get_mut(&id) {
        Some(job) => job,
        None => return Ok(()),
    };
    let mut finished = false;

    match job.next_step() {
        SendStep::Wait => {}
        SendStep::Digest(file_num) => {
            let path = job.files[job.current].path.clone();
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_file() => {
                    let mut digest = message_proto::FileTransferDigest::new();
                    digest.id = id;
                    digest.file_num = file_num;
                    digest.file_size = meta.len();
                    digest.last_modified = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let mut fr = message_proto::FileResponse::new();
                    fr.set_digest(digest);
                    send_file_response(stream, fr)?;
                    crate::config::write_log(&format!("[server/ft] Sent Digest: id={} file_num={} size={}", id, file_num, meta.len()));
                    job.digest_sent();
                }
                _ => {
                    crate::config::write_log(&format!("[server/ft] File gone before send: id={} file_num={} path='{}'", id, file_num, path));
                    job.next_file();
                }
            }
        }
        SendStep::DirMarker(file_num) => {
            let mut block = message_proto::FileTransferBlock::new();
            block.id = id;
            block.file_num = file_num;
            let mut fr = message_proto::FileResponse::new();
            fr.set_block(block);
            send_file_response(stream, fr)?;
            job.next_file();
        }
        SendStep::Block(file_num) => {
            let path = job.files[job.current].path.clone();
            match file_transfer::read_file_block(&path, job.offset) {
                Ok(data) => {
                    let len = data.len();
                    let mut block = message_proto::FileTransferBlock::new();
                    block.id = id;
                    block.file_num = file_num;
                    block.data = data.into();
                    block.compressed = false;
                    block.blk_id = job.blk_id;
                    let mut fr = message_proto::FileResponse::new();
                    fr.set_block(block);
                    send_file_response(stream, fr)?;
                    if job.blk_id % 100 == 0 {
                        crate::config::write_log(&format!("[server/ft] Sending blocks: id={} file_num={} blk={} offset={}", id, file_num, job.blk_id, job.offset));
                    }
                    job.block_sent(len);
                }
                Err(e) => {
                    crate::config::write_log(&format!("[server/ft] Read error: id={} file_num={} path='{}' err={}", id, file_num, path, e));
                    let mut err = message_proto::FileTransferError::new();
                    err.id = id;
                    err.file_num = file_num;
                    err.error = e.to_string();
                    let mut fr = message_proto::FileResponse::new();
                    fr.set_error(err);
                    send_file_response(stream, fr)?;
                    finished = true;
                }
            }
        }
        SendStep::Done(file_num) => {
            let mut done = message_proto::FileTransferDone::new();
            done.id = id;
            done.file_num = file_num;
            let mut fr = message_proto::FileResponse::new();
            fr.set_done(done);
            send_file_response(stream, fr)?;
            crate::config::write_log(&format!("[server/ft] Send complete: id={} files={}", id, file_num));
            finished = true;
        }
    }

    if finished {
        send_jobs.remove(&id);
    }
    Ok(())
}

fn io_err<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::new(io::ErrorKind::Other, e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_cursor_check_does_not_echo_the_owners_own_move() {
        assert!(is_own_pointer_echo(7, 7, true, false));
    }

    #[test]
    fn a_viewer_without_the_mouse_still_gets_every_move() {
        assert!(!is_own_pointer_echo(7, 8, true, true));
    }

    #[test]
    fn a_move_the_app_did_not_make_is_reported() {
        assert!(!is_own_pointer_echo(7, 7, false, false));
    }

    fn mouse(mask: i32, x: i32) -> message_proto::Message {
        let mut me = message_proto::MouseEvent::new();
        me.mask = mask;
        me.x = x;
        let mut msg = message_proto::Message::new();
        msg.set_mouse_event(me);
        msg
    }

    fn key() -> message_proto::Message {
        let mut msg = message_proto::Message::new();
        msg.set_key_event(message_proto::KeyEvent::new());
        msg
    }

    fn shape(messages: &[message_proto::Message]) -> Vec<(i32, i32)> {
        messages
            .iter()
            .map(|m| match &m.union {
                Some(message_proto::message::Union::MouseEvent(me)) => (me.mask, me.x),
                _ => (-1, -1),
            })
            .collect()
    }

    fn send_job(markers: &[bool]) -> SendJob {
        let files = markers
            .iter()
            .map(|m| SendFile { path: String::new(), is_dir_marker: *m })
            .collect();
        SendJob::new(7, files, 0)
    }

    fn send_whole_file(job: &mut SendJob, file_num: i32) {
        assert_eq!(job.next_step(), SendStep::Digest(file_num));
        job.digest_sent();
        assert_eq!(job.next_step(), SendStep::Wait);
        assert!(job.confirm(file_num, SendAnswer::From(0)));
        assert_eq!(job.next_step(), SendStep::Block(file_num));
        job.block_sent(10);
        assert_eq!(job.next_step(), SendStep::Block(file_num));
        job.block_sent(0);
    }

    #[test]
    fn a_folder_is_sent_one_file_at_a_time_with_one_done_at_the_end() {
        let mut job = send_job(&[false, false, false, false]);
        for file_num in 0..4 {
            send_whole_file(&mut job, file_num);
        }
        assert_eq!(job.next_step(), SendStep::Done(4));
    }

    #[test]
    fn a_skipped_file_moves_on_without_ending_the_job() {
        let mut job = send_job(&[false, false, false]);
        send_whole_file(&mut job, 0);
        assert_eq!(job.next_step(), SendStep::Digest(1));
        job.digest_sent();
        assert!(job.confirm(1, SendAnswer::Skip));
        send_whole_file(&mut job, 2);
        assert_eq!(job.next_step(), SendStep::Done(3));
    }

    #[test]
    fn an_empty_file_still_gets_its_closing_block() {
        let mut job = send_job(&[false]);
        job.digest_sent();
        assert!(job.confirm(0, SendAnswer::From(0)));
        assert_eq!(job.next_step(), SendStep::Block(0));
        job.block_sent(0);
        assert_eq!(job.next_step(), SendStep::Done(1));
    }

    #[test]
    fn a_confirm_for_another_file_or_before_the_digest_is_ignored() {
        let mut job = send_job(&[false, false]);
        assert!(!job.confirm(0, SendAnswer::From(0)));
        job.digest_sent();
        assert!(!job.confirm(1, SendAnswer::From(0)));
        assert_eq!(job.next_step(), SendStep::Wait);
        assert!(job.confirm(0, SendAnswer::From(0)));
        assert!(!job.confirm(0, SendAnswer::Skip));
        assert_eq!(job.next_step(), SendStep::Block(0));
    }

    #[test]
    fn a_resume_starts_at_the_byte_the_viewer_names() {
        let mut job = send_job(&[false]);
        job.digest_sent();
        assert!(job.confirm(0, SendAnswer::From(4096)));
        assert_eq!(job.offset, 4096);
    }

    #[test]
    fn an_empty_folder_marker_needs_no_confirm() {
        let mut job = send_job(&[true, false]);
        assert_eq!(job.next_step(), SendStep::DirMarker(0));
        job.next_file();
        assert_eq!(job.next_step(), SendStep::Digest(1));
    }

    #[test]
    fn the_lowest_ready_job_goes_first_and_waiting_jobs_are_passed_over() {
        let mut jobs: HashMap<i32, SendJob> = HashMap::new();
        jobs.insert(9, send_job(&[false]));
        jobs.insert(3, send_job(&[false]));
        assert_eq!(next_ready_send(&jobs), Some(3));
        jobs.get_mut(&3).unwrap().digest_sent();
        assert_eq!(next_ready_send(&jobs), Some(9));
        jobs.get_mut(&9).unwrap().digest_sent();
        assert_eq!(next_ready_send(&jobs), None);
    }

    #[test]
    fn only_the_last_move_of_each_run_is_kept_in_order() {
        let left_down = (1 << 3) | MOUSE_TYPE_DOWN;
        let left_drag = 1 << 3;
        let left_up = (1 << 3) | MOUSE_TYPE_UP;
        let input = vec![
            mouse(MOUSE_TYPE_MOVE, 1),
            mouse(MOUSE_TYPE_MOVE, 2),
            mouse(MOUSE_TYPE_MOVE, 3),
            mouse(left_down, 3),
            mouse(left_drag, 4),
            mouse(left_drag, 5),
            key(),
            mouse(left_drag, 6),
            mouse(left_up, 6),
            mouse(MOUSE_TYPE_MOVE, 7),
        ];
        assert_eq!(
            shape(&merge_mouse_move_runs(input)),
            vec![(0, 3), (left_down, 3), (left_drag, 5), (-1, -1), (left_drag, 6), (left_up, 6), (0, 7)]
        );
    }

    #[test]
    fn wheel_and_relative_moves_are_never_merged() {
        let relative = 5;
        let input = vec![
            mouse(MOUSE_TYPE_WHEEL, 1),
            mouse(MOUSE_TYPE_WHEEL, 1),
            mouse(relative, 2),
            mouse(relative, 2),
        ];
        assert_eq!(merge_mouse_move_runs(input).len(), 4);
    }

    #[test]
    fn unreadable_messages_are_dropped() {
        let good = mouse(MOUSE_TYPE_MOVE, 9).write_to_bytes().unwrap();
        let parsed = parse_peer_messages(vec![vec![0xff, 0xff, 0xff], good]);
        assert_eq!(shape(&parsed), vec![(0, 9)]);
    }
}
