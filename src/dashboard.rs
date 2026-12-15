
use crate::config::{self, Config2};
use crate::crypto::Sha256;
use crate::websocket::WssClient;
use crate::wininet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DASHBOARD_API_URL: &str = "https://dashboard.hoptodesk.com/api";
const DASHBOARD_WS_HOST: &str = "dashboard.hoptodesk.com";
const DASHBOARD_WS_PATH: &str = "/socket.io/";
const DEVICE_KEY_ERROR_CODES: [&str; 2] = ["device_key_invalid", "device_key_required"];
const LINK_POLL_SECS: u64 = 10;
const LINK_RETRY_MAX_SECS: u64 = 300;
const HEARTBEAT_INTERVAL_SECS: u64 = 30;
const RECONNECT_DELAY_BASE_SECS: u64 = 1;
const RECONNECT_DELAY_MAX_SECS: u64 = 10;
const WS_READ_TIMEOUT_SECS: u64 = 90;
const WS_LOOP_TICK_MS: u64 = 1000;
const GOODBYE_REPLY_WAIT: Duration = Duration::from_millis(300);
const MAX_PENDING_SESSION_EVENTS: usize = 64;
const MAX_PENDING_MCP_REPLIES: usize = 32;
const DASHBOARD_PASSWORD_MIN_CHARS: usize = 8;
const DASHBOARD_PASSWORD_MAX_CHARS: usize = 128;

#[derive(Clone)]
struct SessionMeta {
    session_type: String,
    remote_ip: String,
    peer_name: String,
}

struct SessionEvent {
    started: bool,
    meta: SessionMeta,
    timestamp: u64,
}

struct HostSessions {
    active: usize,
    meta: SessionMeta,
    pending: Vec<SessionEvent>,
}

static DASHBOARD_RUNNING: AtomicBool = AtomicBool::new(false);
static HOST_SESSIONS: Mutex<HostSessions> = Mutex::new(HostSessions {
    active: 0,
    meta: SessionMeta {
        session_type: String::new(),
        remote_ip: String::new(),
        peer_name: String::new(),
    },
    pending: Vec::new(),
});
static TICKET_REPLY_COUNTER: AtomicU64 = AtomicU64::new(0);
static MCP_REPLIES: Mutex<Vec<serde_json::Value>> = Mutex::new(Vec::new());
static LINKING_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static LINK_GENERATION: AtomicU64 = AtomicU64::new(0);

fn api_base() -> String {
    let url = Config2::load().get_option("dashboard-api-url");
    if url.is_empty() {
        DASHBOARD_API_URL.to_string()
    } else {
        url
    }
}

fn ws_endpoint() -> (String, u16, String) {
    parse_wss_url(&Config2::load().get_option("dashboard-ws-url")).unwrap_or_else(|| {
        (DASHBOARD_WS_HOST.to_string(), 443, DASHBOARD_WS_PATH.to_string())
    })
}

fn parse_wss_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("wss://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (authority, 443),
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), port, path.to_string()))
}

fn apply_region_from_response(resp: &serde_json::Value) {
    let region = &resp["dashboard_region"];
    if let (Some(api), Some(ws)) = (region["api"].as_str(), region["ws"].as_str()) {
        if api.starts_with("https://") && parse_wss_url(ws).is_some() {
            let mut cfg2 = Config2::load();
            if cfg2.get_option("dashboard-api-url") != api || cfg2.get_option("dashboard-ws-url") != ws {
                cfg2.set_option("dashboard-api-url", api);
                cfg2.set_option("dashboard-ws-url", ws);
                cfg2.save();
                config::write_log(&format!("[dashboard] Dashboard region set to {}", api));
            }
        }
    }
}

fn forget_dashboard_link(reason: &str) {
    config::write_log(&format!("[dashboard] {}, unlinking", reason));
    let mut cfg2 = Config2::load();
    cfg2.set_option("dashboard_user_id", "");
    cfg2.set_option("invite_code", "");
    cfg2.set_option("dashboard-device-key", "");
    cfg2.save();
}

pub fn is_linked() -> bool {
    let cfg = Config2::load();
    !cfg.get_option("dashboard_user_id").is_empty()
}

pub fn get_invite_code() -> String {
    let cfg = Config2::load();
    let code = cfg.get_option("invite_code");
    if !code.is_empty() {
        return code;
    }
    let path = config::config_dir().join("InviteCode.toml");
    if let Ok(content) = std::fs::read_to_string(&path) {
        let trimmed = content.trim().to_string();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    String::new()
}

pub fn get_dashboard_user_id() -> String {
    let cfg = Config2::load();
    cfg.get_option("dashboard_user_id")
}

pub fn get_device_key() -> String {
    Config2::load().get_option("dashboard-device-key")
}

fn store_device_key(value: &serde_json::Value) {
    if let Some(key) = value.as_str() {
        if !key.is_empty() && key != get_device_key() {
            let mut cfg2 = Config2::load();
            cfg2.set_option("dashboard-device-key", key);
            cfg2.save();
            config::write_log("[dashboard] Stored device key");
        }
    }
}

pub fn validate_invite(invite_code: &str) -> Result<(String, String, String, String), String> {
    let url = format!(
        "{}?action=validateInvite&invite_code={}",
        api_base(), invite_code
    );
    let body = wininet::http_get(&url)?;
    let resp: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("JSON parse error: {}", e))?;
    if resp["success"].as_bool() != Some(true) {
        return Err(format!("validateInvite failed: {}", resp));
    }
    apply_region_from_response(&resp);
    let invite = &resp["invite"];
    let enrollment_token = invite["enrollment_token"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let dashboard_user_id = invite["dashboard_user_id"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let invite_type = invite["invite_type"]
        .as_str()
        .unwrap_or("standard")
        .to_string();
    let account_name = invite["account_name"]
        .as_str()
        .unwrap_or("")
        .to_string();
    if dashboard_user_id.is_empty() || dashboard_user_id.starts_with("DASH-") {
        return Err(format!("Invalid dashboard_user_id: {}", dashboard_user_id));
    }
    Ok((enrollment_token, dashboard_user_id, invite_type, account_name))
}

pub fn get_share_invite() -> Result<String, String> {
    let dashboard_user_id = get_dashboard_user_id();
    if dashboard_user_id.is_empty() {
        return Err("Not linked to a dashboard".to_string());
    }
    let device_id = config::Config::load().id;
    if device_id.is_empty() {
        return Err("Device ID not available".to_string());
    }
    let url = format!("{}?action=getShareInvite", api_base());
    let device_key = get_device_key();
    let mut params: Vec<(&str, &str)> = vec![
        ("device_id", &device_id),
        ("dashboard_user_id", &dashboard_user_id),
    ];
    if !device_key.is_empty() {
        params.push(("device_key", &device_key));
    }
    let body = wininet::http_post_form(&url, &params)?;
    let resp: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("JSON parse error: {}", e))?;
    if resp["success"].as_bool() != Some(true) {
        return Err(format!("getShareInvite failed: {}", resp));
    }
    let code = resp["invite_code"].as_str().unwrap_or("").to_string();
    if code.is_empty() {
        return Err("getShareInvite returned empty code".to_string());
    }
    Ok(code)
}

pub fn register_device(
    enrollment_token: &str,
    invite_code: &str,
    device_id: &str,
    device_name: &str,
    os_name: &str,
    mac: &str,
) -> Result<String, String> {
    let url = format!("{}?action=registerDevice", api_base());
    let device_key = get_device_key();
    let mut params: Vec<(&str, &str)> = vec![
        ("device_id", device_id),
        ("device_name", device_name),
        ("computer_name", device_name),
        ("os", os_name),
        ("mac_address", mac),
        ("key_capable", "1"),
    ];
    if !device_key.is_empty() {
        params.push(("device_key", &device_key));
    }
    if !enrollment_token.is_empty() {
        params.push(("enrollment_token", enrollment_token));
    }
    if !invite_code.is_empty() {
        params.push(("invite_code", invite_code));
    }
    let body = wininet::http_post_form(&url, &params)?;
    let resp: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("JSON parse error: {}", e))?;
    apply_region_from_response(&resp);
    if resp["success"].as_bool() != Some(true) {
        return Err(format!("registerDevice failed: {}", resp));
    }
    store_device_key(&resp["device_key"]);
    let dashboard_user_id = resp["dashboard_user_id"]
        .as_str()
        .unwrap_or("")
        .to_string();
    if let Some(account_name) = resp["account_name"].as_str() {
        if !account_name.is_empty() {
            let mut cfg2 = Config2::load();
            cfg2.set_option("dashboard_account_name", account_name);
            cfg2.save();
        }
    }
    config::write_log(&format!(
        "[dashboard] Device registered (user_id={})",
        dashboard_user_id
    ));
    Ok(dashboard_user_id)
}

pub fn get_network_settings(invite_code: &str) -> Result<(), String> {
    let url = format!(
        "{}?action=getNetworkSettingsByInvite&invite_code={}",
        api_base(), invite_code
    );
    let body = wininet::http_get(&url)?;
    let resp: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("JSON parse error: {}", e))?;
    if resp["success"].as_bool() != Some(true) {
        config::write_log("[dashboard] getNetworkSettingsByInvite: not successful");
        return Ok(());
    }
    let network_type = resp["network_type"].as_str().unwrap_or("hoptodesk");
    if network_type == "custom" {
        let api_json = serde_json::json!({
            "turnservers": [{
                "protocol": "turn",
                "host": resp["turn_host"].as_str().unwrap_or(""),
                "port": resp["turn_port"].as_str().unwrap_or(""),
                "username": resp["turn_username"].as_str().unwrap_or(""),
                "password": resp["turn_password"].as_str().unwrap_or("")
            }],
            "rendezvous": {
                "host": resp["rendezvous_host"].as_str().unwrap_or(""),
                "port": resp["rendezvous_port"].as_str().unwrap_or("")
            },
            "none": "none"
        });
        let api_json_path = config::config_dir().join("api.json");
        std::fs::write(
            &api_json_path,
            serde_json::to_string_pretty(&api_json).unwrap_or_default(),
        )
        .map_err(|e| format!("Failed to write api.json: {}", e))?;
        config::write_log(&format!(
            "[dashboard] Wrote custom network config to {:?}",
            api_json_path
        ));
    }
    Ok(())
}

pub fn link_device() -> Result<(), String> {
    link_with_code(&get_invite_code())
}

pub fn link_with_code(invite_code: &str) -> Result<(), String> {
    if invite_code.is_empty() {
        return Err("No invite code set".to_string());
    }
    if LINKING_IN_PROGRESS.swap(true, Ordering::SeqCst) {
        return Err("Linking already in progress".to_string());
    }
    let result = link_device_inner(invite_code);
    LINKING_IN_PROGRESS.store(false, Ordering::SeqCst);
    result
}

fn link_device_inner(invite_code: &str) -> Result<(), String> {

    config::write_log(&format!(
        "[dashboard] Linking device with invite code: {}...",
        &invite_code[..invite_code.len().min(8)]
    ));

    let (enrollment_token, dashboard_user_id, _invite_type, account_name) = validate_invite(invite_code)?;
    if !account_name.is_empty() {
        let mut cfg2 = Config2::load();
        cfg2.set_option("dashboard_account_name", &account_name);
        cfg2.save();
    }

    let cfg = config::Config::load();
    let device_id = cfg.id.clone();
    if device_id.is_empty() {
        return Err("Device ID not available".to_string());
    }

    let device_name = hostname();
    let os_name = "windows";
    let mac = get_mac_address();

    let resolved_user_id = register_device(
        &enrollment_token,
        invite_code,
        &device_id,
        &device_name,
        os_name,
        &mac,
    )?;

    let final_user_id = if !resolved_user_id.is_empty() {
        resolved_user_id
    } else {
        dashboard_user_id
    };

    if !final_user_id.is_empty() {
        let mut cfg2 = Config2::load();
        cfg2.set_option("dashboard_user_id", &final_user_id);
        cfg2.set_option("dashboard_device_id", &device_id);
        cfg2.set_option("last_enrolled_invite_code", invite_code);
        cfg2.save();
        LINK_GENERATION.fetch_add(1, Ordering::SeqCst);
        config::write_log(&format!(
            "[dashboard] Dashboard user ID stored: {}",
            final_user_id
        ));
    }

    if let Err(e) = get_network_settings(invite_code) {
        config::write_log(&format!(
            "[dashboard] Failed to get network settings: {}",
            e
        ));
    }

    let mut cfg2 = Config2::load();
    cfg2.set_option("invite_code", "");
    cfg2.save();
    let _ = std::fs::remove_file(config::config_dir().join("InviteCode.toml"));

    Ok(())
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "HopToDesk-XP".to_string())
}

fn get_mac_address() -> String {
    #[repr(C)]
    struct IpAdapterInfo {
        next: *mut IpAdapterInfo,
        combo_index: u32,
        adapter_name: [u8; 260],
        description: [u8; 132],
        address_length: u32,
        address: [u8; 8],
        index: u32,
        _type: u32,
        dhcp_enabled: u32,
        current_ip: [u8; 60],
        gateway: [u8; 60],
        dhcp_server: [u8; 60],
        have_wins: i32,
        primary_wins: [u8; 60],
        secondary_wins: [u8; 60],
        lease_obtained: u32,
        lease_expires: u32,
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetAdaptersInfo(info: *mut IpAdapterInfo, size: *mut u32) -> u32;
    }

    unsafe {
        let mut size: u32 = 0;
        GetAdaptersInfo(ptr::null_mut(), &mut size);
        if size == 0 {
            return String::new();
        }
        let mut buffer = vec![0u8; size as usize];
        let info = buffer.as_mut_ptr() as *mut IpAdapterInfo;
        if GetAdaptersInfo(info, &mut size) != 0 {
            return String::new();
        }
        let adapter = &*info;
        let len = adapter.address_length as usize;
        if len == 0 || len > 8 {
            return String::new();
        }
        adapter.address[..len]
            .iter()
            .map(|b| format!("{:02X}", b))
            .collect::<Vec<_>>()
            .join(":")
    }
}

use std::ptr;

fn get_timezone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        return tz;
    }

    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        _standard_name: [u16; 32],
        _standard_date: [u16; 8],
        _standard_bias: i32,
        _daylight_name: [u16; 32],
        _daylight_date: [u16; 8],
        _daylight_bias: i32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTimeZoneInformation(tz: *mut TimeZoneInformation) -> u32;
    }
    unsafe {
        let mut tz: TimeZoneInformation = std::mem::zeroed();
        GetTimeZoneInformation(&mut tz);
        let offset_minutes = -tz.bias;
        let hours = offset_minutes / 60;
        let mins = (offset_minutes % 60).abs();
        if mins == 0 {
            format!("UTC{:+}", hours)
        } else {
            format!("UTC{:+}:{:02}", hours, mins)
        }
    }
}

fn mcp_response(payload: &str) -> serde_json::Value {
    let response = crate::mcp_server::handle_mcp_request(payload)
        .unwrap_or_else(|| r#"{"error":"no response"}"#.to_string());
    serde_json::from_str(&response).unwrap_or_default()
}

fn mcp_replies() -> std::sync::MutexGuard<'static, Vec<serde_json::Value>> {
    MCP_REPLIES.lock().unwrap_or_else(|e| e.into_inner())
}

fn queue_mcp_reply(reply: serde_json::Value) {
    let mut replies = mcp_replies();
    if replies.len() >= MAX_PENDING_MCP_REPLIES {
        replies.remove(0);
    }
    replies.push(reply);
}

fn send_mcp_replies(ws: &mut WssClient) -> Result<(), String> {
    loop {
        let reply = {
            let mut replies = mcp_replies();
            if replies.is_empty() {
                return Ok(());
            }
            replies.remove(0)
        };
        if let Err(e) = send_socketio_event(ws, "mcp:response", &reply) {
            mcp_replies().insert(0, reply);
            return Err(e);
        }
    }
}

fn send_socketio_event(ws: &mut WssClient, event: &str, data: &serde_json::Value) -> Result<(), String> {
    let payload = format!("42/device,[{},{}]", serde_json::json!(event), data);
    ws.send_text(&payload).map_err(|e| format!("WS send failed: {}", e))
}

fn handle_incoming_message(text: &str) -> Result<Option<(String, serde_json::Value)>, String> {
    if let Some(json_str) = text.strip_prefix("42/device,") {
        if let Ok(arr) = serde_json::from_str::<serde_json::Value>(json_str) {
            if let Some(event) = arr.get(0).and_then(|v| v.as_str()) {
                match event {
                    "registered" => {
                        if let Some(data) = arr.get(1) {
                            store_device_key(&data["device_key"]);
                            if let Some(uid) = data["dashboard_user_id"].as_str() {
                                if !uid.is_empty() && get_dashboard_user_id().is_empty() {
                                    let mut cfg2 = Config2::load();
                                    cfg2.set_option("dashboard_user_id", uid);
                                    cfg2.save();
                                    config::write_log("[dashboard] Stored dashboard_user_id from WS register ACK");
                                }
                            }
                        }
                    }
                    "heartbeat_ack" => {}
                    "error" => {
                        if let Some(data) = arr.get(1) {
                            let code = data["code"].as_str().unwrap_or("");
                            config::write_log(&format!("[dashboard] Server error event '{}'", code));
                            if code == "unknown_account" && data["dashboard_region"].is_object() {
                                apply_region_from_response(data);
                                return Err("Dashboard region changed".to_string());
                            }
                            if DEVICE_KEY_ERROR_CODES.contains(&code) {
                                forget_dashboard_link(code);
                                return Err(format!("Device key rejected: {}", code));
                            }
                        }
                    }
                    "unlinked" => {
                        forget_dashboard_link("Device has been permanently deleted");
                        return Err("Device unlinked from dashboard".to_string());
                    }
                    "ticket:reply" => {
                        if arr.get(1).is_some() {
                            config::write_log("[dashboard] Ticket reply notification received");
                            TICKET_REPLY_COUNTER.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    "wol:send" => {
                        if let Some(data) = arr.get(1) {
                            if let Some(target_mac) = data["target_mac"].as_str() {
                                config::write_log(&format!("[dashboard] WoL request for MAC {}", target_mac));
                                send_wol_packet(target_mac);
                            }
                        }
                    }
                    "settings:password" => {
                        if let Some(data) = arr.get(1) {
                            return Ok(Some(("settings:password_result".to_string(), apply_dashboard_password(data))));
                        }
                    }
                    "mcp:request" => {
                        if let Some(data) = arr.get(1) {
                            let request_id = data["request_id"].as_str().unwrap_or("").to_string();
                            let payload = &data["payload"];
                            let payload_str = payload.to_string();
                            config::write_log(&format!("[dashboard] MCP request (id={})", request_id));
                            if crate::exec_ops::is_exec_request(payload) || crate::mcp_server::is_run_command_request(payload) {
                                std::thread::spawn(move || {
                                    let response = mcp_response(&payload_str);
                                    queue_mcp_reply(serde_json::json!({
                                        "request_id": request_id,
                                        "response": response
                                    }));
                                });
                                return Ok(None);
                            }
                            return Ok(Some(("mcp:response".to_string(), serde_json::json!({
                                "request_id": request_id,
                                "response": mcp_response(&payload_str)
                            }))));
                        }
                    }
                    _ => {
                        config::write_log(&format!("[dashboard] Unknown event '{}'", event));
                    }
                }
            }
        }
    }
    Ok(None)
}

fn apply_dashboard_password(data: &serde_json::Value) -> serde_json::Value {
    let change_id = data["change_id"].clone();
    let password = data["password"].as_str().unwrap_or_default();
    let chars = password.chars().count();
    if chars < DASHBOARD_PASSWORD_MIN_CHARS || chars > DASHBOARD_PASSWORD_MAX_CHARS {
        return serde_json::json!({ "change_id": change_id, "ok": false, "error": "invalid_password" });
    }
    let ok = config::Config::set_permanent_password(password);
    config::write_log(&format!("[dashboard] Connection password change {}", if ok { "applied" } else { "not kept" }));
    if ok {
        serde_json::json!({ "change_id": change_id, "ok": true })
    } else {
        serde_json::json!({ "change_id": change_id, "ok": false, "error": "not_kept" })
    }
}

fn dashboard_ws_loop(dashboard_user_id: &str, link_attempts: &mut LinkAttempts) -> Result<(), String> {
    let link_generation = LINK_GENERATION.load(Ordering::SeqCst);
    let (ws_host, ws_port, ws_path) = ws_endpoint();
    let path = format!(
        "{}?dashboard_user_id={}&EIO=4&transport=websocket",
        ws_path, dashboard_user_id
    );
    config::write_log(&format!("[dashboard] Connecting to dashboard WebSocket at {}", ws_host));

    let mut ws = WssClient::connect(&ws_host, ws_port, &path)
        .map_err(|e| format!("WSS connect failed: {}", e))?;
    let _power_link = crate::power::track_with_goodbye("dashboard", ws.socket());

    let open_msg = ws.recv_text().map_err(|e| format!("WS read open: {}", e))?;
    if !open_msg.starts_with('0') {
        return Err(format!("Expected Engine.IO open packet, got: {}", open_msg));
    }

    ws.send_text("40/device,").map_err(|e| format!("WS send ns join: {}", e))?;

    let ack_msg = ws.recv_text().map_err(|e| format!("WS read ns ack: {}", e))?;
    if !ack_msg.starts_with("40/device") {
        return Err(format!("Expected namespace ACK, got: {}", ack_msg));
    }

    let cfg = config::Config::load();
    let device_id = cfg.id.clone();
    let computer_name = hostname();
    let timezone = get_timezone();
    let mac = get_mac_address();

    let wol_enabled = is_wol_enabled();
    let register_data = serde_json::json!({
        "device_id": device_id,
        "dashboard_user_id": dashboard_user_id,
        "key_capable": true,
        "key_scheme": 2,
        "device_key": get_device_key(),
        "timezone": timezone,
        "computer_name": computer_name,
        "os": "windows",
        "mac_address": mac,
        "wol_enabled": wol_enabled,
        "two_fa": !Config2::load().get_option("2fa").is_empty(),
        "access_lock_capable": false,
        "set_password": true
    });

    std::thread::sleep(Duration::from_millis(500));
    send_socketio_event(&mut ws, "register", &register_data)?;

    config::write_log("[dashboard] WebSocket connected and registered");

    ws.set_read_timeout(Some(Duration::from_millis(WS_LOOP_TICK_MS)))
        .map_err(|e| format!("set_read_timeout: {}", e))?;

    let mut last_heartbeat = Instant::now();
    let mut last_ws_data = Instant::now();
    let mut was_in_session = false;
    let mut prev_cpu_times = crate::platform::get_cpu_times();

    loop {
        if LINK_GENERATION.load(Ordering::SeqCst) != link_generation {
            config::write_log("[dashboard] Dashboard link changed, reconnecting");
            break;
        }

        if crate::power::is_suspended() {
            say_goodbye(&mut ws);
            break;
        }

        match ws.recv_text() {
            Ok(text) => {
                last_ws_data = Instant::now();

                if text == "2" {
                    ws.send_text("3").map_err(|e| format!("WS pong failed: {}", e))?;
                    continue;
                }

                if text == "3" {
                    continue;
                }

                if let Some((resp_event, resp_data)) = handle_incoming_message(&text)? {
                    send_socketio_event(&mut ws, &resp_event, &resp_data)?;
                }
            }
            Err(e) => {
                let kind = e.kind();
                if kind == std::io::ErrorKind::WouldBlock || kind == std::io::ErrorKind::TimedOut {

                    if last_ws_data.elapsed() > Duration::from_secs(WS_READ_TIMEOUT_SECS) {
                        config::write_log(&format!(
                            "[dashboard] No data for {}s, reconnecting",
                            WS_READ_TIMEOUT_SECS
                        ));
                        break;
                    }
                } else {
                    return Err(format!("WS read error: {}", e));
                }
            }
        }

        report_session_events(&mut ws, &device_id, &mut was_in_session)?;
        send_mcp_replies(&mut ws)?;

        if last_heartbeat.elapsed() >= Duration::from_secs(HEARTBEAT_INTERVAL_SECS) {
            let wol_now = is_wol_enabled();
            let cur_cpu_times = crate::platform::get_cpu_times();
            let cpu_pct = match (prev_cpu_times, cur_cpu_times) {
                (Some((pi, pk, pu)), Some((ci, ck, cu))) => {
                    let idle = ci.saturating_sub(pi);
                    let total = ck.saturating_sub(pk).saturating_add(cu.saturating_sub(pu));
                    if total > 0 {
                        ((total.saturating_sub(idle)).saturating_mul(100) / total).min(100) as i64
                    } else {
                        0
                    }
                }
                _ => 0,
            };
            prev_cpu_times = cur_cpu_times;
            let heartbeat = serde_json::json!({
                "device_id": device_id,
                "version": crate::VERSION,
                "timezone": timezone,
                "in_session": was_in_session,
                "wol_enabled": wol_now,
                "cpu_pct": cpu_pct,
                "mem_pct": crate::platform::get_mem_pct(),
                "disk_pct": crate::platform::get_disk_pct(),
                "battery_pct": -1
            });
            send_socketio_event(&mut ws, "heartbeat", &heartbeat)?;
            last_heartbeat = Instant::now();
            link_attempts.try_pending_code();
        }
    }

    Ok(())
}

fn say_goodbye(ws: &mut WssClient) {
    if let Err(e) = ws.send_goodbye() {
        config::write_log(&format!("[dashboard] Could not say goodbye before sleep: {}", e));
        return;
    }
    let _ = ws.set_read_timeout(Some(GOODBYE_REPLY_WAIT));
    let started = Instant::now();
    while started.elapsed() < GOODBYE_REPLY_WAIT {
        if ws.recv_text().is_err() {
            break;
        }
    }
    config::write_log(&format!("[dashboard] Said goodbye before sleep in {} ms", started.elapsed().as_millis()));
}

#[derive(Default)]
struct LinkAttempts {
    code: String,
    failures: u32,
    last: Option<Instant>,
}

impl LinkAttempts {
    fn try_pending_code(&mut self) {
        let code = get_invite_code();
        if code.is_empty() {
            return;
        }
        if is_linked() && code == Config2::load().get_option("last_enrolled_invite_code") {
            return;
        }
        if code != self.code {
            self.code = code.clone();
            self.failures = 0;
            self.last = None;
        }
        let wait = Duration::from_secs((LINK_POLL_SECS << self.failures.min(5)).min(LINK_RETRY_MAX_SECS));
        if self.last.map_or(false, |at| at.elapsed() < wait) {
            return;
        }
        self.last = Some(Instant::now());
        match link_with_code(&code) {
            Ok(()) => {
                config::write_log("[dashboard] Device linked with the invite code");
                *self = Self::default();
            }
            Err(e) => {
                self.failures = self.failures.saturating_add(1);
                config::write_log(&format!("[dashboard] Failed to link device: {}", e));
            }
        }
    }
}

pub fn start() {
    if DASHBOARD_RUNNING.swap(true, Ordering::SeqCst) {
        config::write_log("[dashboard] Already running");
        return;
    }

    let mut link_attempts = LinkAttempts::default();
    let mut reconnect_delay = RECONNECT_DELAY_BASE_SECS;
    let mut waiting_logged = false;

    loop {
        if crate::power::wait_until_awake() {
            reconnect_delay = RECONNECT_DELAY_BASE_SECS;
        }
        link_attempts.try_pending_code();

        let dashboard_user_id = get_dashboard_user_id();
        if dashboard_user_id.is_empty() {
            if !waiting_logged {
                config::write_log("[dashboard] Not linked to a dashboard");
                waiting_logged = true;
            }
            reconnect_delay = RECONNECT_DELAY_BASE_SECS;
            std::thread::sleep(Duration::from_secs(LINK_POLL_SECS));
            continue;
        }
        waiting_logged = false;

        match dashboard_ws_loop(&dashboard_user_id, &mut link_attempts) {
            Ok(()) => {
                config::write_log("[dashboard] WebSocket loop ended normally");
                reconnect_delay = RECONNECT_DELAY_BASE_SECS;
            }
            Err(e) => {
                config::write_log(&format!("[dashboard] WebSocket error: {}", e));
            }
        }

        if !is_linked() {
            continue;
        }

        if crate::power::wait_until_awake() {
            reconnect_delay = RECONNECT_DELAY_BASE_SECS;
            continue;
        }

        config::write_log(&format!(
            "[dashboard] Reconnecting in {}s...",
            reconnect_delay
        ));
        std::thread::sleep(Duration::from_secs(reconnect_delay));
        reconnect_delay = (reconnect_delay * 2).min(RECONNECT_DELAY_MAX_SECS);
    }
}

const ATTACHMENT_MAGIC: &[u8; 4] = b"HTDE";

pub fn encrypt_attachment(data: &[u8], dashboard_user_id: &str) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(dashboard_user_id.as_bytes());
    let key = hasher.finalize();
    let mut out = Vec::with_capacity(4 + data.len());
    out.extend_from_slice(ATTACHMENT_MAGIC);
    for (i, &b) in data.iter().enumerate() {
        out.push(b ^ key[i % 32]);
    }
    out
}

pub fn decrypt_attachment(data: &[u8], dashboard_user_id: &str) -> Vec<u8> {
    if data.len() < 4 || &data[..4] != ATTACHMENT_MAGIC {
        return data.to_vec();
    }
    let mut hasher = Sha256::new();
    hasher.update(dashboard_user_id.as_bytes());
    let key = hasher.finalize();
    let encoded = &data[4..];
    encoded
        .iter()
        .enumerate()
        .map(|(i, &b)| b ^ key[i % 32])
        .collect()
}

pub fn percent_decode_path(s: &str) -> String {
    let mut result = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(
                std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""),
                16,
            ) {
                result.push(byte);
                i += 3;
                continue;
            }
        }
        result.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&result).to_string()
}

pub fn submit_ticket(
    email: &str,
    subject: &str,
    description: &str,
    priority: &str,
) -> Result<i64, String> {
    let cfg = config::Config::load();
    let device_id = cfg.id.clone();
    let dashboard_user_id = get_dashboard_user_id();
    let device_name = hostname();
    let user_name = std::env::var("USERNAME").unwrap_or_default();

    let url = format!("{}?action=submitTicket", api_base());
    let body = wininet::http_post_form(
        &url,
        &[
            ("device_id", &device_id),
            ("dashboard_user_id", &dashboard_user_id),
            ("device_name", &device_name),
            ("user_name", &user_name),
            ("user_email", email),
            ("subject", subject),
            ("description", description),
            ("priority", priority),
        ],
    )?;
    let resp: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("JSON parse error: {}", e))?;
    if resp["success"].as_bool() != Some(true) {
        return Err(format!(
            "submitTicket failed: {}",
            resp["error"].as_str().unwrap_or("unknown error")
        ));
    }
    Ok(resp["ticket_id"].as_i64().unwrap_or(0))
}

pub fn get_my_tickets() -> Result<serde_json::Value, String> {
    let cfg = config::Config::load();
    let device_id = cfg.id.clone();
    let dashboard_user_id = get_dashboard_user_id();
    let url = format!("{}?action=getMyTickets", api_base());
    let body = wininet::http_post_form(
        &url,
        &[
            ("device_id", &device_id),
            ("dashboard_user_id", &dashboard_user_id),
            ("device_key", &get_device_key()),
        ],
    )?;
    let resp: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("JSON parse error: {}", e))?;
    if resp["success"].as_bool() != Some(true) {
        return Err(format!(
            "getMyTickets failed: {}",
            resp["error"].as_str().unwrap_or("unknown error")
        ));
    }
    Ok(resp["tickets"].clone())
}

pub fn get_conversation(ticket_id: i64) -> Result<serde_json::Value, String> {
    let cfg = config::Config::load();
    let device_id = cfg.id.clone();
    let url = format!("{}?action=getCustomerConversation", api_base());
    let body = wininet::http_post_form(
        &url,
        &[
            ("ticket_id", &ticket_id.to_string()),
            ("device_id", &device_id),
            ("device_key", &get_device_key()),
        ],
    )?;
    let resp: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("JSON parse error: {}", e))?;
    if resp["success"].as_bool() != Some(true) {
        return Err(format!(
            "getCustomerConversation failed: {}",
            resp["error"].as_str().unwrap_or("unknown error")
        ));
    }
    Ok(resp["messages"].clone())
}

pub fn add_reply(ticket_id: i64, message: &str) -> Result<(), String> {
    let cfg = config::Config::load();
    let device_id = cfg.id.clone();
    let url = format!("{}?action=addCustomerReply", api_base());
    let body = wininet::http_post_form(
        &url,
        &[
            ("ticket_id", &ticket_id.to_string()),
            ("device_id", &device_id),
            ("device_key", &get_device_key()),
            ("message", message),
        ],
    )?;
    let resp: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("JSON parse error: {}", e))?;
    if resp["success"].as_bool() != Some(true) {
        return Err(format!(
            "addCustomerReply failed: {}",
            resp["error"].as_str().unwrap_or("unknown error")
        ));
    }
    Ok(())
}

pub fn get_attachments(ticket_id: i64) -> Result<serde_json::Value, String> {
    let cfg = config::Config::load();
    let device_id = cfg.id.clone();
    let url = format!("{}?action=getAttachments", api_base());
    let body = wininet::http_post_form(
        &url,
        &[
            ("ticket_id", &ticket_id.to_string()),
            ("device_id", &device_id),
            ("device_key", &get_device_key()),
        ],
    )?;
    let resp: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("JSON parse error: {}", e))?;
    if resp["success"].as_bool() != Some(true) {
        return Err(format!(
            "getAttachments failed: {}",
            resp["error"].as_str().unwrap_or("unknown error")
        ));
    }
    Ok(resp["attachments"].clone())
}

pub fn upload_attachment(ticket_id: i64, file_path: &str) -> Result<(), String> {
    let cfg = config::Config::load();
    let device_id = cfg.id.clone();
    let dashboard_user_id = get_dashboard_user_id();
    let file_path = percent_decode_path(file_path);
    let path = std::path::Path::new(&file_path);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let file_content =
        std::fs::read(&file_path).map_err(|e| format!("Cannot read file '{}': {}", file_path, e))?;

    let encrypted = if !dashboard_user_id.is_empty() {
        encrypt_attachment(&file_content, &dashboard_user_id)
    } else {
        file_content
    };

    let url = format!("{}?action=customerUploadAttachment", api_base());
    let body = wininet::http_post_multipart(
        &url,
        &[
            ("action", "customerUploadAttachment"),
            ("ticket_id", &ticket_id.to_string()),
            ("device_id", &device_id),
            ("device_key", &get_device_key()),
            ("customer_name", "Customer"),
        ],
        "file",
        &file_name,
        &encrypted,
    )?;
    let resp: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    if resp["success"].as_bool() == Some(false) {
        return Err(
            resp["message"]
                .as_str()
                .unwrap_or("upload failed")
                .to_string(),
        );
    }
    config::write_log(&format!(
        "[dashboard] Attachment uploaded: {}",
        file_name
    ));
    Ok(())
}

pub fn get_ticket_reply_counter() -> u64 {
    TICKET_REPLY_COUNTER.load(Ordering::Relaxed)
}

fn host_sessions() -> std::sync::MutexGuard<'static, HostSessions> {
    HOST_SESSIONS.lock().unwrap_or_else(|e| e.into_inner())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn set_in_session(active: bool, session_type: &str, remote_ip: &str, peer_name: &str) {
    let report = DASHBOARD_RUNNING.load(Ordering::SeqCst) && is_linked();
    let mut sessions = host_sessions();
    if active {
        sessions.active += 1;
        if sessions.active > 1 {
            return;
        }
        sessions.meta = SessionMeta {
            session_type: session_type.to_string(),
            remote_ip: remote_ip.to_string(),
            peer_name: peer_name.chars().take(200).collect(),
        };
    } else {
        if sessions.active == 0 {
            return;
        }
        sessions.active -= 1;
        if sessions.active > 0 {
            return;
        }
    }
    if report {
        if sessions.pending.len() >= MAX_PENDING_SESSION_EVENTS {
            sessions.pending.remove(0);
        }
        let meta = sessions.meta.clone();
        sessions.pending.push(SessionEvent { started: active, meta, timestamp: unix_now() });
    }
}

pub struct SessionGuard;

impl SessionGuard {
    pub fn start(session_type: &str, remote_ip: &str, peer_name: &str) -> Self {
        set_in_session(true, session_type, remote_ip, peer_name);
        SessionGuard
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        set_in_session(false, "", "", "");
    }
}

fn send_session_event(ws: &mut WssClient, device_id: &str, event: &SessionEvent) -> Result<(), String> {
    let session_type = if event.meta.session_type.is_empty() { "screen" } else { event.meta.session_type.as_str() };
    let mut payload = serde_json::json!({
        "device_id": device_id,
        "session_type": session_type,
        "remote_ip": event.meta.remote_ip,
        "timestamp": event.timestamp
    });
    if event.started && !event.meta.peer_name.is_empty() {
        payload["peer_name"] = serde_json::json!(event.meta.peer_name);
    }
    let name = if event.started { "remote_session_start" } else { "remote_session_end" };
    send_socketio_event(ws, name, &payload)
}

fn report_session_events(ws: &mut WssClient, device_id: &str, reported_active: &mut bool) -> Result<(), String> {
    let mut events = {
        let mut sessions = host_sessions();
        let mut events = std::mem::take(&mut sessions.pending);
        let active = sessions.active > 0;
        if events.is_empty() && active != *reported_active {
            events.push(SessionEvent { started: active, meta: sessions.meta.clone(), timestamp: unix_now() });
        }
        events
    };
    for i in 0..events.len() {
        if let Err(e) = send_session_event(ws, device_id, &events[i]) {
            let mut unsent = events.split_off(i);
            let mut sessions = host_sessions();
            unsent.append(&mut sessions.pending);
            sessions.pending = unsent;
            return Err(e);
        }
        *reported_active = events[i].started;
    }
    Ok(())
}

pub fn get_attachment_download_url(download_url: &str) -> String {
    if download_url.starts_with("http") {
        download_url.to_string()
    } else {
        format!("{}/{}", api_base(), download_url)
    }
}

pub fn send_wol_packet(mac_str: &str) {
    let mac_bytes: Vec<u8> = mac_str.split(':')
        .filter_map(|s| u8::from_str_radix(s, 16).ok())
        .collect();
    if mac_bytes.len() != 6 {
        config::write_log(&format!("[WOL] Invalid MAC: {}", mac_str));
        return;
    }
    let mut packet = vec![0xFFu8; 6];
    for _ in 0..16 {
        packet.extend_from_slice(&mac_bytes);
    }
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") {
        let _ = socket.set_broadcast(true);
        match socket.send_to(&packet, "255.255.255.255:9") {
            Ok(_) => config::write_log(&format!("[WOL] Magic packet sent to {}", mac_str)),
            Err(e) => config::write_log(&format!("[WOL] Send failed: {}", e)),
        }
    } else {
        config::write_log("[WOL] Failed to bind UDP socket");
    }
}

fn is_wol_enabled() -> bool {
    let cfg = Config2::load();
    cfg.get_option("enable-wol") == "Y"
}

#[cfg(test)]
mod tests {
    use super::parse_wss_url;

    #[test]
    fn parses_dashboard_socket_urls() {
        let endpoint = |host: &str, port: u16, path: &str| Some((host.to_string(), port, path.to_string()));
        assert_eq!(parse_wss_url("wss://dashboard.example.com/socket.io/"), endpoint("dashboard.example.com", 443, "/socket.io/"));
        assert_eq!(parse_wss_url("wss://dashboard.example.com:8443/socket.io/"), endpoint("dashboard.example.com", 8443, "/socket.io/"));
        assert_eq!(parse_wss_url("wss://dashboard.example.com"), endpoint("dashboard.example.com", 443, "/"));
        assert_eq!(parse_wss_url("https://dashboard.example.com/socket.io/"), None);
        assert_eq!(parse_wss_url("wss://:443/socket.io/"), None);
        assert_eq!(parse_wss_url("wss://dashboard.example.com:port/"), None);
        assert_eq!(parse_wss_url(""), None);
    }
}
