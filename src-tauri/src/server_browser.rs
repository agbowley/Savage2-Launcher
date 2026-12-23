use regex::Regex;
use serde::Serialize;
use std::collections::HashMap;
use std::net::UdpSocket;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use phpserz::{PhpParser, PhpToken};

// K2 protocol constants
const NONRELIABLE_SEQUENCE: u32 = 4_053_261_978; // game src/k2/k2_protocol.h
const PACKET_NORMAL: u8 = 0x01;
const NETCMD_INFO_REQUEST: u8 = 0x01;
const NETCMD_INFO: u8 = 0x02;
const HEADER_SIZE: usize = 7; // uint32 seq + uint8 flags + uint16 clientID

const MASTER_SERVER_URL: &str =
    "https://masterserver1.talesofnewerth.com/irc_updater/svr_request_pub.php";
const MASTER_CACHE_SECONDS: u64 = 10;
const UDP_TIMEOUT_MS: u64 = 3000;

/// Cached master server data
static MASTER_CACHE: Mutex<Option<(Vec<MasterServerEntry>, Instant)>> = Mutex::new(None);

/// Cache of last-seen UDP results per server ID.
/// Keeps the most recent successful UDP response for each server so that
/// if a server temporarily stops responding, we still show its last-known data.
static LAST_SEEN: Mutex<Option<HashMap<String, (ServerEntry, Instant)>>> = Mutex::new(None);

/// Sliding window of ping samples per server (server ID â†’ Vec<(timestamp, ping_ms)>).
/// The displayed ping is the minimum value observed within the last 60 seconds.
const PING_WINDOW_SECS: u64 = 60;
static PING_HISTORY: Mutex<Option<HashMap<String, Vec<(Instant, u32)>>>> = Mutex::new(None);

/// An entry from the master server's PHP-serialized response.
#[derive(Debug, Clone)]
struct MasterServerEntry {
    id: String,
    ip: String,
    port: u16,
    official: bool,
    min_level: u32,
    max_level: u32,
}

/// Data parsed from a UDP NETCMD_INFO response.
#[derive(Debug)]
struct UdpServerInfo {
    server_name: String,
    num_players: u8,
    max_players: u8,
    game_time: String,
    map: String,
    next_map: String,
    location: String,
    min_players: u8,
    version: String,
    passworded: bool,
    reserved: bool,
}

/// The final server entry sent to the frontend.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerEntry {
    pub id: String,
    pub name: String,
    pub ip: String,
    pub port: u16,
    pub players: u8,
    pub max_players: u8,
    pub official: bool,
    pub min_level: u32,
    pub max_level: u32,
    pub in_game: bool,
    pub game_time: String,
    pub map: String,
    pub next_map: String,
    pub location: String,
    pub min_players: u8,
    pub version: String,
    pub passworded: bool,
    pub ping: u32,
    pub online: bool,
}

// â”€â”€ Master server â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Fetch the server list from the master server, using a 30-second cache.
async fn fetch_master_list() -> Result<Vec<MasterServerEntry>, String> {
    fetch_master_list_with_cache(true).await
}

async fn fetch_master_list_with_cache(allow_cache: bool) -> Result<Vec<MasterServerEntry>, String> {
    // Check cache
    {
        let cache = MASTER_CACHE.lock().map_err(|e| e.to_string())?;
        if let Some((ref entries, ref ts)) = *cache {
            if allow_cache && ts.elapsed() < Duration::from_secs(MASTER_CACHE_SECONDS) {
                return Ok(entries.clone());
            }
        }
    }

    let client = reqwest::Client::new();
    let resp = client
        .post(MASTER_SERVER_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body("f=get_online")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("Master server request failed: {e}"))?;

    let body = resp
        .bytes()
        .await
        .map_err(|e| format!("Failed to read master server response: {e}"))?;

    let entries = parse_php_server_list(&body)?;

    // Update cache
    {
        let mut cache = MASTER_CACHE.lock().map_err(|e| e.to_string())?;
        *cache = Some((entries.clone(), Instant::now()));
    }

    Ok(entries)
}

/// Parse the PHP-serialized server list into MasterServerEntry values.
fn parse_php_server_list(data: &[u8]) -> Result<Vec<MasterServerEntry>, String> {
    let mut parser = PhpParser::new(data);

    // Top level: array of servers
    let top = parser
        .read_token()
        .map_err(|e| format!("PHP parse error: {e}"))?;
    let num_servers = match top {
        PhpToken::Array { elements } => elements,
        _ => return Err("Expected PHP array at top level".into()),
    };

    let mut entries = Vec::new();

    for _ in 0..num_servers {
        // Read key (server ID) â€” skip it
        let _key = parser.read_token().map_err(|e| format!("PHP parse error: {e}"))?;

        // Read value â€” should be an inner array
        let inner = parser.read_token().map_err(|e| format!("PHP parse error: {e}"))?;
        let num_fields = match inner {
            PhpToken::Array { elements } => elements,
            _ => continue,
        };

        let mut fields: HashMap<String, String> = HashMap::new();
        for _ in 0..num_fields {
            let k = parser.read_token().map_err(|e| format!("PHP parse error: {e}"))?;
            let v = parser.read_token().map_err(|e| format!("PHP parse error: {e}"))?;
            let key = token_to_string(&k);
            let val = token_to_string(&v);
            fields.insert(key, val);
        }

        // Consume End token for inner array
        let _ = parser.next_token();

        let port_str = fields.get("port").cloned().unwrap_or_default();
        let Some(port) = port_str.parse::<u16>().ok().filter(|p| *p > 0) else { continue };
        if fields.get("id").and_then(|s| s.parse::<u32>().ok()).filter(|id| *id > 0).is_none() { continue; }

        entries.push(MasterServerEntry {
            id: fields.get("id").cloned().unwrap_or_default(),
            ip: fields.get("ip").cloned().unwrap_or_default(),
            port,
            official: fields.get("official").map_or(false, |v| v == "1"),
            min_level: fields
                .get("minlevel")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            max_level: fields
                .get("maxlevel")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
        });
    }

    Ok(entries)
}

/// Convert a PHP token to a string.
fn token_to_string(token: &PhpToken) -> String {
    match token {
        PhpToken::String(s) => String::from_utf8_lossy(s.as_bytes()).to_string(),
        PhpToken::Integer(i) => i.to_string(),
        PhpToken::Float(f) => f.to_string(),
        PhpToken::Boolean(b) => if *b { "1" } else { "0" }.to_string(),
        PhpToken::Null => String::new(),
        _ => String::new(),
    }
}

// â”€â”€ UDP protocol â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Build a K2 NETCMD_INFO_REQUEST packet (12 bytes).
fn build_info_request(server_num: i32) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(12);
    // Header: uint32 LE sequence, uint8 flags, uint16 LE clientID
    pkt.extend_from_slice(&NONRELIABLE_SEQUENCE.to_le_bytes());
    pkt.push(PACKET_NORMAL);
    pkt.extend_from_slice(&0u16.to_le_bytes());
    // Payload: int8 cmd, int32 LE server_num
    pkt.push(NETCMD_INFO_REQUEST);
    pkt.extend_from_slice(&server_num.to_le_bytes());
    pkt
}

/// Read a null-terminated C string from a byte slice at the given offset.
/// Returns (string, new_offset) or None if no null terminator is found.
fn read_cstring(data: &[u8], offset: usize) -> Option<(String, usize)> {
    let remaining = data.get(offset..)?;
    let null_pos = remaining.iter().position(|&b| b == 0)?;
    let s = String::from_utf8_lossy(&remaining[..null_pos]).to_string();
    Some((s, offset + null_pos + 1))
}

/// Parse a UDP NETCMD_INFO response.
fn parse_info_response(data: &[u8]) -> Option<UdpServerInfo> {
    if data.len() < HEADER_SIZE + 1 {
        return None;
    }

    let mut pos = HEADER_SIZE;

    // Command byte
    let cmd = *data.get(pos)?;
    pos += 1;
    if cmd != NETCMD_INFO {
        return None;
    }

    // server_num (i32 LE) â€” skip
    if pos + 4 > data.len() {
        return None;
    }
    pos += 4;

    let (server_name, new_pos) = read_cstring(data, pos)?;
    pos = new_pos;

    let num_players = *data.get(pos)?;
    pos += 1;
    let max_players = *data.get(pos)?;
    pos += 1;

    let (game_time, new_pos) = read_cstring(data, pos)?;
    pos = new_pos;
    let (map, new_pos) = read_cstring(data, pos)?;
    pos = new_pos;
    let (next_map, new_pos) = read_cstring(data, pos)?;
    pos = new_pos;
    let (location, new_pos) = read_cstring(data, pos)?;
    pos = new_pos;

    let min_players = *data.get(pos)?;
    pos += 1;
    let _sandbox = *data.get(pos)?;
    pos += 1;

    let (_races, new_pos) = read_cstring(data, pos)?;
    pos = new_pos;
    let (version, new_pos) = read_cstring(data, pos)?;
    pos = new_pos;

    let passworded = *data.get(pos)? != 0;
    let reserved = data.get(pos + 1).copied().unwrap_or(1) != 0;

    Some(UdpServerInfo {
        server_name: strip_colour_codes(&server_name),
        num_players,
        max_players,
        game_time: strip_colour_codes(&game_time),
        map: strip_colour_codes(&map),
        next_map: strip_colour_codes(&next_map),
        location: strip_colour_codes(&location),
        min_players,
        version: strip_colour_codes(&version),
        passworded,
        reserved,
    })
}

/// Query a single game server via UDP, returning info and ping in ms.
fn query_server_udp(ip: &str, port: u16) -> Option<(UdpServerInfo, u32)> {
    let addr = format!("{ip}:{port}");
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket
        .set_read_timeout(Some(Duration::from_millis(UDP_TIMEOUT_MS)))
        .ok()?;

    let pkt = build_info_request(1);
    let start = Instant::now();
    socket.send_to(&pkt, &addr).ok()?;

    let mut buf = [0u8; 4096];
    let (n, _) = socket.recv_from(&mut buf).ok()?;
    let ping = start.elapsed().as_millis() as u32;

    let info = parse_info_response(&buf[..n])?;
    Some((info, ping))
}

// â”€â”€ Helpers â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Strip K2 colour codes (^X where X is any character) from a string.
fn strip_colour_codes(s: &str) -> String {
    let re = Regex::new(r"\^.").unwrap();
    re.replace_all(s, "").to_string()
}

/// Parse a game_time string like "02:15" into whether the game is in progress.
fn is_in_game(game_time: &str) -> bool {
    let trimmed = game_time.trim();
    !trimmed.is_empty() && trimmed != "Waiting" && trimmed != "0:00" && trimmed != "00:00"
}

// â”€â”€ Tauri command â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

#[tauri::command(async)]
pub async fn fetch_servers() -> Result<Vec<ServerEntry>, String> {
    let master_entries = fetch_master_list().await?;

    // Query all servers via UDP in parallel using blocking threads
    let mut handles = Vec::new();
    for entry in &master_entries {
        let ip = entry.ip.clone();
        let port = entry.port;
        handles.push(tokio::task::spawn_blocking(move || {
            query_server_udp(&ip, port)
        }));
    }

    let mut results: Vec<Option<(UdpServerInfo, u32)>> = Vec::with_capacity(handles.len());
    for handle in handles {
        let result = handle.await.unwrap_or(None);
        results.push(result);
    }

    let now = Instant::now();

    // Record raw ping samples and compute smoothed (minimum-over-window) values
    let mut ping_cache = PING_HISTORY.lock().map_err(|e| e.to_string())?;
    let history = ping_cache.get_or_insert_with(HashMap::new);
    let cutoff = now - Duration::from_secs(PING_WINDOW_SECS);

    for (master, udp_result) in master_entries.iter().zip(results.iter()) {
        if let Some((_, ping)) = udp_result {
            let samples = history.entry(master.id.clone()).or_insert_with(Vec::new);
            samples.push((now, *ping));
            // Evict samples older than the window
            samples.retain(|(ts, _)| *ts >= cutoff);
        } else {
            // Evict stale samples even when the server didn't respond
            if let Some(samples) = history.get_mut(&master.id) {
                samples.retain(|(ts, _)| *ts >= cutoff);
            }
        }
    }

    // Helper: get the smoothed ping (minimum over the sliding window)
    let smoothed_ping = |id: &str, raw: u32| -> u32 {
        history
            .get(id)
            .and_then(|samples| samples.iter().map(|(_, p)| *p).min())
            .unwrap_or(raw)
    };

    // Update LAST_SEEN cache with fresh UDP responses
    let mut cache = LAST_SEEN.lock().map_err(|e| e.to_string())?;
    let seen = cache.get_or_insert_with(HashMap::new);

    for (master, udp_result) in master_entries.iter().zip(results.iter()) {
        if let Some((info, ping)) = udp_result {
            let entry = ServerEntry {
                id: master.id.clone(),
                name: info.server_name.clone(),
                ip: master.ip.clone(),
                port: master.port,
                players: info.num_players,
                max_players: info.max_players,
                official: master.official,
                min_level: master.min_level,
                max_level: master.max_level,
                in_game: is_in_game(&info.game_time),
                game_time: info.game_time.clone(),
                map: info.map.clone(),
                next_map: info.next_map.clone(),
                location: info.location.clone(),
                min_players: info.min_players,
                version: info.version.clone(),
                passworded: info.passworded,
                ping: smoothed_ping(&master.id, *ping),
                online: true,
            };
            seen.insert(master.id.clone(), (entry, now));
        }
    }

    // Evict ping history for servers no longer in the master list
    let master_ids: std::collections::HashSet<String> =
        master_entries.iter().map(|e| e.id.clone()).collect();
    history.retain(|id, _| master_ids.contains(id));
    drop(ping_cache);

    // Build output: only include servers that have responded to UDP at least once.
    // - If UDP responded this cycle â†’ live data (online=true)
    // - Else if we have cached UDP data â†’ show cached info (online=false)
    // - Else (never responded) â†’ skip entirely (stale master entry)
    let servers: Vec<ServerEntry> = master_entries
        .iter()
        .zip(results.iter())
        .filter_map(|(master, udp_result)| {
            if udp_result.is_some() {
                // Just inserted above, guaranteed present
                Some(seen.get(&master.id).unwrap().0.clone())
            } else if let Some((cached, _)) = seen.get(&master.id) {
                // Previously responded, temporarily offline
                let mut stale = cached.clone();
                stale.online = false;
                stale.ping = 0;
                Some(stale)
            } else {
                // Never responded to UDP â€” stale master entry, skip
                None
            }
        })
        .collect();

    // Evict cache entries no longer in the master list
    seen.retain(|id, _| master_ids.contains(id));

    drop(cache);

    Ok(servers)
}

fn registered_peer(host: &str, port: u16, expected: std::net::SocketAddrV4) -> bool {
    use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
    if port == 0 || expected.port() != port { return false; }
    let a = expected.ip().octets();
    let blocked = a[0] == 0 || a[0] == 10 || a[0] == 127 || a[0] >= 224 ||
        (a[0] == 100 && (64..=127).contains(&a[1])) || (a[0] == 169 && a[1] == 254) ||
        (a[0] == 172 && (16..=31).contains(&a[1])) || (a[0] == 192 && (a[1] == 0 || a[1] == 168 || (a[1] == 88 && a[2] == 99))) ||
        (a[0] == 198 && (a[1] == 18 || a[1] == 19 || (a[1] == 51 && a[2] == 100))) || (a[0] == 203 && a[1] == 0 && a[2] == 113);
    if blocked { return false; }
    if let Ok(ip) = host.parse::<Ipv4Addr>() { return ip == *expected.ip() && ip.to_string() == host; }
    // Handoff address is already pinned by the authenticated API. Here the registry's
    // host must independently resolve to that exact public IP; never forward a hostname.
    if host.len() > 253 || !host.contains('.') || !host.split('.').all(|label|
        !label.is_empty() && label.len() <= 63 && !label.starts_with('-') && !label.ends_with('-') &&
        label.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')) { return false; }
    (format!("{host}."), port).to_socket_addrs().ok().is_some_and(|mut it| it.any(|s| s.ip() == IpAddr::V4(*expected.ip())))
}

#[tauri::command(async)]
pub async fn resolve_web_server(id: String, address: String, version: String) -> Result<String, String> {
    let unavailable = || "The selected server is no longer available. Refresh the website and choose Join again.".to_owned();
    if id.parse::<u32>().ok().filter(|v| *v > 0).map(|v| v.to_string()) != Some(id.clone()) { return Err(unavailable()); }
    let peer: std::net::SocketAddrV4 = address.parse().map_err(|_| unavailable())?;
    if peer.to_string() != address { return Err(unavailable()); }
    let rows = fetch_master_list_with_cache(false).await?;
    let mut hits = rows.into_iter().filter(|r| r.id == id);
    let row = hits.next().ok_or_else(unavailable)?;
    if hits.next().is_some() { return Err(unavailable()); }
    tokio::task::spawn_blocking(move || {
        if !registered_peer(&row.ip, row.port, peer) { return Err(unavailable()); }
        let sock = UdpSocket::bind("0.0.0.0:0").map_err(|_| unavailable())?;
        sock.connect(peer).map_err(|_| unavailable())?;
        sock.set_read_timeout(Some(Duration::from_millis(UDP_TIMEOUT_MS))).map_err(|_| unavailable())?;
        let nonce: i32 = rand::random();
        sock.send(&build_info_request(nonce)).map_err(|_| unavailable())?;
        let mut buf = [0u8; 4096]; let n = sock.recv(&mut buf).map_err(|_| unavailable())?;
        if !web_status_matches(&buf[..n], nonce, &version) { return Err(unavailable()); }
        Ok(peer.to_string())
    }).await.map_err(|_| unavailable())?
}
fn web_status_matches(buf: &[u8], nonce: i32, version: &str) -> bool {
    buf.len() >= 12 && buf[..4] == NONRELIABLE_SEQUENCE.to_le_bytes() && buf[4] == PACKET_NORMAL &&
    buf[8..12] == nonce.to_le_bytes() && parse_info_response(buf).is_some_and(|info|
        info.version == version && !info.passworded && !info.reserved && info.num_players < info.max_players)
}

#[cfg(test)]
mod web_peer_tests {
    use super::*;
    #[test] fn native_join_requires_a_live_available_compatible_public_reply() {
        let mut p = vec![0x9a,0xde,0x97,0xf1,1,0,0,2,1,2,3,4];
        p.extend_from_slice(b"Fixture\0\x03\x10Waiting\0Eden\0Snow\0EU\0\x01\x00Human\0" );
        p.extend_from_slice(b"2.2.6.29\0\x00\x00");
        let nonce=0x04030201;
        assert!(web_status_matches(&p,nonce,"2.2.6.29"));
        assert!(!web_status_matches(&p,0,"2.2.6.29"));
        assert!(!web_status_matches(&p,nonce,"2.2.5.1"));
        let len=p.len();
        p[len-1]=1; assert!(!web_status_matches(&p,nonce,"2.2.6.29"));
        p[len-1]=0; p[len-2]=1; assert!(!web_status_matches(&p,nonce,"2.2.6.29"));
        p[len-2]=0; p[20]=16; assert!(!web_status_matches(&p,nonce,"2.2.6.29"));
    }
    #[test]
    fn connected_local_fixture_echoes_the_game_request_and_advertises_its_exact_build() {
        use std::{io, thread};
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let advertised = server.local_addr().unwrap();
        let worker = thread::spawn(move || -> io::Result<()> {
            let mut buffer = [0u8;64];
            let (n, source) = server.recv_from(&mut buffer)?;
            assert!(source.ip().is_loopback());
            assert_eq!(n,12);
            assert_eq!(&buffer[..8], &[0x9a,0xde,0x97,0xf1,1,0,0,1]);
            let mut reply = Vec::from(&buffer[..12]);
            reply[7]=2;
            reply.extend_from_slice(b"Fixture\0\x03\x10Waiting\0Eden\0Snow\0EU\0\x01\x00Human\0");
            reply.extend_from_slice(b"2.2.6.29\0\x00\x00");
            server.send_to(&reply, source)?;
            Ok(())
        });
        let socket=UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        socket.connect(advertised).unwrap();
        let nonce:i32=rand::random();
        socket.send(&build_info_request(nonce)).unwrap();
        let mut buffer=[0u8;4096];
        let n=socket.recv(&mut buffer).unwrap();
        assert!(web_status_matches(&buffer[..n],nonce,"2.2.6.29"));
        assert!(!web_status_matches(&buffer[..n],nonce,"2.2.5.1"));
        worker.join().unwrap().unwrap();
        // The production directory guard still rejects loopback: this exchange
        // is deliberately not an exception to that guard.
        assert!(!registered_peer("127.0.0.1",advertised.port(),advertised.to_string().parse().unwrap()));
    }
    #[test] fn request_matches_the_game_wire_header() {
        assert_eq!(build_info_request(0x04030201), vec![0x9a,0xde,0x97,0xf1,1,0,0,1,1,2,3,4]);
    }
    #[test] fn requires_public_matching_registered_endpoint() {
        for (host, port, addr, allowed) in [
            ("8.8.8.8", 11235, "8.8.8.8:11235", true),
            ("8.8.8.8", 11235, "8.8.8.8:11236", false),
            ("8.8.4.4", 11235, "8.8.8.8:11235", false),
            ("127.0.0.1", 11235, "127.0.0.1:11235", false),
            ("10.0.0.1", 11235, "10.0.0.1:11235", false),
            ("100.64.0.1", 11235, "100.64.0.1:11235", false),
        ] { assert_eq!(registered_peer(host, port, addr.parse().unwrap()), allowed); }
    }
}
