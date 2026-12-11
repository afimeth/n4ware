//! n4ware: one small native daemon per node, no hub.
//! Each node probes its own hardware into typed capabilities, heartbeats its peers over UDP,
//! and keeps the whole mesh view locally. Any node answers for the mesh and forwards a call
//! to the node that owns the hardware. A node that is alone keeps working with what it has.
mod probe;
mod vhid;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 8747;
const HB_MS: u64 = 500;
const ALIVE_MS: u128 = 2_000;
const DEAD_MS: u128 = 10_000;
const CALL_TIMEOUT_S: u64 = 120;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Cap {
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub attrs: BTreeMap<String, String>,
}

#[derive(Deserialize, Default)]
struct Config {
    node: String,
    ip: String,
    #[serde(default)]
    seeds: Vec<String>,
    #[serde(default)]
    aliases: BTreeMap<String, String>,
    /// IPs allowed to run actions. Empty = the seeds. Everyone else on the tailnet is read-only.
    #[serde(default)]
    trusted: Vec<String>,
    /// Owner seat: refuse vhid input unless the physical devices have been idle this long.
    #[serde(default)]
    owner_idle_s: u64,
}

struct Peer {
    ip: String,
    last: Instant,
    rtt_us: u64,
    digest: u64,
    epoch: u64,
    caps: Vec<Cap>,
    fetching: bool,
    state: &'static str,
}

struct State {
    node: String,
    ip: String,
    epoch: u64,
    caps: Vec<Cap>,
    digest: u64,
    peers: BTreeMap<String, Peer>,
    /// every address worth talking to, and when it last answered
    addrs: BTreeMap<String, Option<Instant>>,
    trusted: BTreeSet<String>,
    owner_idle_s: u64,
    subs: Vec<mpsc::Sender<String>>,
    home: String,
}

type Shared = Arc<Mutex<State>>;

fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn fnv(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for x in b {
        h ^= *x as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn digest(caps: &[Cap]) -> u64 {
    fnv(serde_json::to_string(caps).unwrap_or_default().as_bytes())
}

fn allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_loopback() || (v.octets()[0] == 100 && (v.octets()[1] & 0xc0) == 64),
        IpAddr::V6(v) => v.is_loopback(),
    }
}

fn b64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len() * 4 / 3 + 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        s.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    s
}

fn unb64(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for ch in s.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn emit(st: &mut State, ev: Value) {
    let line = ev.to_string();
    st.subs.retain(|s| s.send(line.clone()).is_ok());
}

/// Selector: `kind[:name][@node]`. Kind matches exactly or as a dotted prefix ("phone" = phone.ios).
/// Name matches the capability name, its alias, or a substring of any attribute.
struct Sel {
    kind: String,
    name: String,
    node: String,
}

fn parse_sel(s: &str) -> Sel {
    let (left, node) = match s.rsplit_once('@') {
        Some((l, n)) => (l, n.to_string()),
        None => (s, String::new()),
    };
    let (kind, name) = match left.split_once(':') {
        Some((k, n)) => (k.to_string(), n.to_string()),
        None => (left.to_string(), String::new()),
    };
    Sel { kind, name, node }
}

fn sel_match(sel: &Sel, node: &str, c: &Cap) -> bool {
    if !sel.node.is_empty() && sel.node != node {
        return false;
    }
    if !(sel.kind.is_empty() || sel.kind == "*" || c.kind == sel.kind || c.kind.starts_with(&format!("{}.", sel.kind))) {
        return false;
    }
    if sel.name.is_empty() {
        return true;
    }
    let n = sel.name.to_lowercase();
    c.name.to_lowercase() == n || c.attrs.values().any(|v| v.to_lowercase().contains(&n))
}

fn peer_state(p: &Peer) -> &'static str {
    let age = p.last.elapsed().as_millis();
    if age < ALIVE_MS {
        "alive"
    } else if age < DEAD_MS {
        "suspect"
    } else {
        "dead"
    }
}

// ---------------------------------------------------------------- gossip

fn fetch_inv(sh: Shared, node: String, ip: String) {
    let res = rpc_pooled(&format!("{ip}:{PORT}"), &json!({"op": "inv"}), 5);
    let mut st = sh.lock().unwrap();
    let mut events = Vec::new();
    if let Some(p) = st.peers.get_mut(&node) {
        p.fetching = false;
        if let Ok(v) = res {
            let caps: Vec<Cap> = serde_json::from_value(v["caps"].clone()).unwrap_or_default();
            for c in &caps {
                if !p.caps.contains(c) {
                    events.push(json!({"ev": "cap.up", "node": node, "kind": c.kind, "name": c.name, "attrs": c.attrs}));
                }
            }
            for c in &p.caps {
                if !caps.contains(c) {
                    events.push(json!({"ev": "cap.down", "node": node, "kind": c.kind, "name": c.name}));
                }
            }
            p.digest = v["digest"].as_u64().unwrap_or(0);
            p.caps = caps;
        }
    }
    for e in events {
        emit(&mut st, e);
    }
}

fn udp_rx(sh: Shared, sock: UdpSocket, t0: Instant) {
    let mut buf = [0u8; 2048];
    loop {
        let (n, src) = match sock.recv_from(&mut buf) {
            Ok(x) => x,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        if !allowed(src.ip()) {
            continue;
        }
        let v: Value = match serde_json::from_slice(&buf[..n]) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let node = v["n"].as_str().unwrap_or("").to_string();
        let ip = src.ip().to_string();
        let mut st = sh.lock().unwrap();
        if node.is_empty() || node == st.node {
            continue;
        }
        let d = v["d"].as_u64().unwrap_or(0);
        let e = v["e"].as_u64().unwrap_or(0);
        st.addrs.insert(ip.clone(), Some(Instant::now()));
        if let Some(list) = v["p"].as_array() {
            for a in list.iter().filter_map(|a| a.as_str()) {
                if a != st.ip {
                    st.addrs.entry(a.to_string()).or_insert(None);
                }
            }
        }
        let is_new = !st.peers.contains_key(&node);
        let p = st.peers.entry(node.clone()).or_insert(Peer { ip: ip.clone(), last: Instant::now(), rtt_us: 0, digest: 0, epoch: e, caps: vec![], fetching: false, state: "dead" });
        p.ip = ip.clone();
        p.last = Instant::now();
        if p.epoch != e {
            p.epoch = e;
            p.digest = 0;
        }
        if v["t"] == "ack" {
            let sent = v["ts"].as_u64().unwrap_or(0);
            let now = t0.elapsed().as_micros() as u64;
            if now >= sent {
                let r = now - sent;
                p.rtt_us = if p.rtt_us == 0 { r } else { (p.rtt_us * 7 + r) / 8 };
            }
        }
        let need = p.digest != d && !p.fetching;
        if need {
            p.fetching = true;
        }
        if v["t"] == "hb" {
            let ack = json!({"t": "ack", "n": st.node, "e": st.epoch, "d": st.digest, "ts": v["ts"]});
            let _ = sock.send_to(ack.to_string().as_bytes(), src);
        }
        if is_new {
            emit(&mut st, json!({"ev": "node.seen", "node": node, "ip": ip}));
        }
        drop(st);
        if need {
            let sh2 = sh.clone();
            std::thread::spawn(move || fetch_inv(sh2, node, ip));
        }
    }
}

fn udp_tx(sh: Shared, sock: UdpSocket, t0: Instant) {
    let mut tick: u64 = 0;
    loop {
        tick += 1;
        let (msg, addrs) = {
            let mut st = sh.lock().unwrap();
            // liveness transitions
            let mut evs = Vec::new();
            for (n, p) in st.peers.iter_mut() {
                let s = peer_state(p);
                if s != p.state {
                    evs.push(json!({"ev": format!("node.{s}"), "node": n}));
                    p.state = s;
                }
            }
            for e in evs {
                emit(&mut st, e);
            }
            // peers that answer get the fast beat; silent addresses are only knocked on every 10 s
            let live = |t: &Option<Instant>| t.map(|x| x.elapsed().as_millis() < DEAD_MS).unwrap_or(false);
            let heard: Vec<String> = st.addrs.iter().filter(|(_, t)| live(t)).map(|(a, _)| a.clone()).collect();
            let targets: Vec<String> = st.addrs.iter().filter(|(_, t)| live(t) || tick % 20 == 1).map(|(a, _)| a.clone()).collect();
            (json!({"t": "hb", "n": st.node, "e": st.epoch, "d": st.digest, "ts": t0.elapsed().as_micros() as u64, "p": heard}), targets)
        };
        let bytes = msg.to_string().into_bytes();
        for a in addrs {
            let _ = sock.send_to(&bytes, format!("{a}:{PORT}"));
        }
        std::thread::sleep(Duration::from_millis(HB_MS));
    }
}

fn prober(sh: Shared, aliases: BTreeMap<String, String>) {
    let fixed = probe::fixed();
    let mut slow: Vec<Cap> = Vec::new();
    let mut round: u64 = 0;
    loop {
        if round % 10 == 0 {
            // every 30 s: the tailnet and KDE Connect, which need a helper process each
            let (caps, found) = probe::slow();
            slow = caps;
            let mut st = sh.lock().unwrap();
            let me = st.ip.clone();
            for ip in found {
                if ip != me {
                    st.addrs.entry(ip).or_insert(None);
                }
            }
        }
        round += 1;
        let mut caps = fixed.clone();
        caps.extend(probe::live(&aliases));
        caps.extend(slow.iter().cloned());
        let one = |kind: &str, name: &str, k: &str, v: &str| Cap { kind: kind.into(), name: name.into(), attrs: [(k.to_string(), v.to_string())].into_iter().collect() };
        if vhid::available() {
            caps.push(one("vhid", "ai.ai", "layout", "tr-q"));
        }
        if vhid::owner_idle_ms().is_some() {
            caps.push(one("seat", "owner", "watch", "physical input devices"));
        }
        caps.push(one("exec", "sh", "shell", "sh -c"));
        let home = sh.lock().unwrap().home.clone();
        if std::path::Path::new(&format!("{home}/.local/share/llm-seat/seat.py")).exists() {
            caps.push(one("dom", "seat", "engine", "firefox headless (marionette)"));
        }
        let d = digest(&caps);
        {
            let mut st = sh.lock().unwrap();
            if d != st.digest {
                let me = st.node.clone();
                let mut evs = Vec::new();
                for c in &caps {
                    if !st.caps.contains(c) {
                        evs.push(json!({"ev": "cap.up", "node": me, "kind": c.kind, "name": c.name, "attrs": c.attrs}));
                    }
                }
                for c in &st.caps {
                    if !caps.contains(c) {
                        evs.push(json!({"ev": "cap.down", "node": me, "kind": c.kind, "name": c.name}));
                    }
                }
                st.caps = caps;
                st.digest = d;
                for e in evs {
                    emit(&mut st, e);
                }
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

// ---------------------------------------------------------------- rpc

fn rpc(addr: &str, req: &Value, timeout_s: u64) -> Result<Value, String> {
    let sa: SocketAddr = addr.parse().map_err(|e| format!("{e}"))?;
    let mut s = TcpStream::connect_timeout(&sa, Duration::from_secs(3)).map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(Duration::from_secs(timeout_s)));
    s.write_all(format!("{req}\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).map_err(|e| e.to_string())?;
    serde_json::from_str(&line).map_err(|e| format!("bad reply: {e}"))
}

type Conn = (TcpStream, BufReader<TcpStream>);
static POOL: OnceLock<Mutex<HashMap<String, Conn>>> = OnceLock::new();

fn dial(addr: &str, timeout_s: u64) -> Result<Conn, String> {
    let sa: SocketAddr = addr.parse().map_err(|e| format!("{e}"))?;
    let s = TcpStream::connect_timeout(&sa, Duration::from_secs(3)).map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(Duration::from_secs(timeout_s)));
    let r = BufReader::new(s.try_clone().map_err(|e| e.to_string())?);
    Ok((s, r))
}

/// Request over a kept-open connection to a peer; a stale connection is redialled once.
fn rpc_pooled(addr: &str, req: &Value, timeout_s: u64) -> Result<Value, String> {
    let pool = POOL.get_or_init(|| Mutex::new(HashMap::new()));
    let line_out = format!("{req}\n");
    let mut reused = pool.lock().unwrap().remove(addr);
    for attempt in 0..2 {
        let mut conn = match reused.take() {
            Some(c) => c,
            None => dial(addr, timeout_s)?,
        };
        let fresh = attempt == 1;
        let _ = conn.0.set_read_timeout(Some(Duration::from_secs(timeout_s)));
        let mut line = String::new();
        let ok = conn.0.write_all(line_out.as_bytes()).is_ok() && conn.1.read_line(&mut line).map(|n| n > 0).unwrap_or(false);
        if ok {
            let v = serde_json::from_str(&line).map_err(|e| format!("bad reply: {e}"));
            pool.lock().unwrap().insert(addr.to_string(), conn);
            return v;
        }
        if fresh {
            break;
        }
    }
    Err(format!("peer {addr} did not answer"))
}

fn ledger(home: &str, rec: &Value) {
    let dir = format!("{home}/.local/state/n4ware");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(format!("{dir}/ledger.jsonl")) {
        let _ = writeln!(f, "{rec}");
    }
}

/// Run an action on hardware this node owns: built-ins first, then the driver for the kind.
fn run_local(home: &str, node: &str, c: &Cap, action: &str, args: &[String], screen: (i32, i32), owner_idle_s: u64) -> Value {
    if c.kind == "seat" && action == "stat" {
        return json!({"ok": true, "out": json!({"owner_idle_s": vhid::owner_idle_ms().map(|m| m / 1000)}).to_string()});
    }
    if c.kind == "vhid" && action != "info" {
        // the human always wins on their own seat
        if owner_idle_s > 0 {
            match vhid::owner_idle_ms() {
                None => return json!({"ok": false, "err": "owner seat: cannot see the physical input devices, so input is refused"}),
                Some(ms) if ms < owner_idle_s * 1000 => return json!({"ok": false, "err": format!("owner is using this seat (idle {:.1} s, need {owner_idle_s} s)", ms as f64 / 1000.0)}),
                _ => {}
            }
        }
        return match vhid::act(action, args, screen) {
            Ok(o) => json!({"ok": true, "out": o}),
            Err(e) => json!({"ok": false, "err": e}),
        };
    }
    if c.kind == "exec" && action == "run" {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(args.join(" ")).current_dir(home);
        return run_cmd(cmd);
    }
    match action {
        "info" => return json!({"ok": true, "out": serde_json::to_string(c).unwrap_or_default()}),
        "stat" => {
            return match probe::stat(c) {
                Some(v) => json!({"ok": true, "out": v.to_string()}),
                None => json!({"ok": false, "err": format!("no stat for {}", c.kind)}),
            }
        }
        _ => {}
    }
    let driver = format!("{home}/.config/n4ware/drivers/{}", c.kind);
    if !std::path::Path::new(&driver).exists() {
        return json!({"ok": false, "err": format!("no driver for {} on {node}", c.kind)});
    }
    let mut cmd = Command::new(&driver);
    cmd.arg(action).arg(&c.name).args(args).env("N4W_NODE", node).env("N4W_CAP", serde_json::to_string(c).unwrap_or_default());
    run_cmd(cmd)
}

/// Run a process to the end (or the timeout) and wrap what it printed.
fn run_cmd(mut cmd: Command) -> Value {
    let mut child = match cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => return json!({"ok": false, "err": format!("spawn: {e}")}),
    };
    let (mut so, mut se) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b);
        b
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed().as_secs() > CALL_TIMEOUT_S => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => break None,
        }
    };
    let out = t_out.join().unwrap_or_default();
    let err = String::from_utf8_lossy(&t_err.join().unwrap_or_default()).to_string();
    let ok = status.map(|s| s.success()).unwrap_or(false);
    let mut v = json!({"ok": ok});
    match String::from_utf8(out) {
        Ok(s) => v["out"] = json!(s),
        Err(e) => v["b64"] = json!(b64(e.as_bytes())),
    }
    if !ok {
        let tail: String = err.chars().rev().take(400).collect::<String>().chars().rev().collect();
        v["err"] = json!(if status.is_none() { format!("timeout after {CALL_TIMEOUT_S}s") } else { tail });
    }
    v
}

fn all_caps(st: &State, include_dead: bool) -> Vec<(String, String, u64, &'static str, Cap)> {
    let mut v = Vec::new();
    for c in &st.caps {
        v.push((st.node.clone(), st.ip.clone(), 0, "self", c.clone()));
    }
    for (n, p) in &st.peers {
        let s = peer_state(p);
        if s == "alive" || include_dead {
            for c in &p.caps {
                v.push((n.clone(), p.ip.clone(), p.rtt_us, s, c.clone()));
            }
        }
    }
    v
}

fn handle(sh: &Shared, req: &Value, from: IpAddr) -> Value {
    match req["op"].as_str().unwrap_or("") {
        "inv" => {
            let st = sh.lock().unwrap();
            json!({"node": st.node, "epoch": st.epoch, "digest": st.digest, "caps": st.caps})
        }
        "view" => {
            let st = sh.lock().unwrap();
            let mut nodes = vec![json!({"node": st.node, "ip": st.ip, "state": "self", "rtt_us": 0, "caps": st.caps.len()})];
            for (n, p) in &st.peers {
                nodes.push(json!({"node": n, "ip": p.ip, "state": peer_state(p), "rtt_us": p.rtt_us, "caps": p.caps.len(), "age_ms": p.last.elapsed().as_millis() as u64}));
            }
            json!({"nodes": nodes})
        }
        "find" => {
            let st = sh.lock().unwrap();
            let sel = parse_sel(req["sel"].as_str().unwrap_or(""));
            let all = req["all"].as_bool().unwrap_or(false);
            let caps: Vec<Value> = all_caps(&st, all).into_iter().filter(|(n, _, _, _, c)| sel_match(&sel, n, c)).map(|(n, _, rtt, s, c)| json!({"node": n, "state": s, "rtt_us": rtt, "kind": c.kind, "name": c.name, "attrs": c.attrs})).collect();
            json!({"caps": caps})
        }
        "invoke" => {
            let t = Instant::now();
            let sel_s = req["sel"].as_str().unwrap_or("").to_string();
            let action = req["action"].as_str().unwrap_or("info").to_string();
            let args: Vec<String> = req["args"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
            let hop = req["hop"].as_u64().unwrap_or(0);
            let sel = parse_sel(&sel_s);
            let (me, home, screen, owner_idle_s, pick) = {
                let st = sh.lock().unwrap();
                let screen = st.caps.iter().find(|c| c.kind == "display").and_then(|c| c.attrs.get("mode")).and_then(|m| m.split_once('x')).and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))).unwrap_or((1920, 1080));
                let mut c: Vec<_> = all_caps(&st, false).into_iter().filter(|(n, _, _, _, c)| sel_match(&sel, n, c)).collect();
                // the node that owns it locally wins, then the closest peer
                c.sort_by_key(|(_, _, rtt, s, _)| (*s != "self", *rtt));
                (st.node.clone(), st.home.clone(), screen, st.owner_idle_s, c.into_iter().next())
            };
            let Some((owner, ip, _, state, cap)) = pick else {
                return json!({"ok": false, "err": format!("nothing alive matches '{sel_s}'")});
            };
            // reading is open to the tailnet; acting needs a trusted caller
            let reads = action == "info" || action == "stat";
            let trusted = from.is_loopback() || sh.lock().unwrap().trusted.contains(&from.to_string());
            if !reads && !trusted {
                let rec = json!({"t": now_s(), "from": from.to_string(), "cap": format!("{}/{}/{}", owner, cap.kind, cap.name), "action": action, "ok": false, "denied": true});
                ledger(&home, &rec);
                return json!({"ok": false, "err": format!("{from} is not trusted to run '{action}'")});
            }
            let mut res = if state == "self" {
                run_local(&home, &me, &cap, &action, &args, screen, owner_idle_s)
            } else if hop > 0 {
                json!({"ok": false, "err": "forwarding loop refused"})
            } else {
                let exact = format!("{}:{}@{}", cap.kind, cap.name, owner);
                match rpc_pooled(&format!("{ip}:{PORT}"), &json!({"op": "invoke", "sel": exact, "action": action, "args": args, "hop": 1}), CALL_TIMEOUT_S + 5) {
                    Ok(v) => v,
                    Err(e) => json!({"ok": false, "err": e}),
                }
            };
            let ms = t.elapsed().as_micros() as f64 / 1000.0;
            res["node"] = json!(owner);
            res["cap"] = json!(format!("{}/{}/{}", owner, cap.kind, cap.name));
            res["ms"] = json!((ms * 100.0).round() / 100.0);
            if hop == 0 {
                res["via"] = json!(me);
            }
            let size = res["out"].as_str().map(|s| s.len()).or(res["b64"].as_str().map(|s| s.len() * 3 / 4)).unwrap_or(0);
            let rec = json!({"t": now_s(), "from": from.to_string(), "cap": res["cap"], "action": action, "args": args, "ok": res["ok"], "ms": res["ms"], "bytes": size, "hop": hop});
            ledger(&home, &rec);
            let mut st = sh.lock().unwrap();
            emit(&mut st, json!({"ev": "call", "cap": res["cap"], "action": action, "ok": res["ok"], "ms": res["ms"]}));
            res
        }
        other => json!({"ok": false, "err": format!("unknown op '{other}'")}),
    }
}

fn serve(sh: Shared, l: TcpListener) {
    let mut errs: u64 = 0;
    for s in l.incoming() {
        // a failing accept must not spin: back off and say why
        let s = match s {
            Ok(s) => {
                errs = 0;
                s
            }
            Err(e) => {
                errs += 1;
                if errs == 1 || errs % 100 == 0 {
                    eprintln!("n4ware: accept failed ({errs}x): {e}");
                }
                if errs >= 30 {
                    // the address went away under us (VPN restart): let the supervisor start us fresh
                    eprintln!("n4ware: listener is dead, exiting for a clean restart");
                    std::process::exit(1);
                }
                std::thread::sleep(Duration::from_millis(if errs < 10 { 50 } else { 1000 }));
                continue;
            }
        };
        let from = match s.peer_addr() {
            Ok(a) => a.ip(),
            Err(_) => continue,
        };
        if !allowed(from) {
            continue;
        }
        let sh = sh.clone();
        std::thread::spawn(move || {
            let _ = s.set_nodelay(true);
            let mut w = match s.try_clone() {
                Ok(w) => w,
                Err(_) => return,
            };
            let mut r = BufReader::new(s);
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let req: Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = writeln!(w, "{}", json!({"ok": false, "err": format!("bad json: {e}")}));
                        continue;
                    }
                };
                if req["op"] == "sub" {
                    let (tx, rx) = mpsc::channel::<String>();
                    sh.lock().unwrap().subs.push(tx);
                    for ev in rx {
                        if writeln!(w, "{ev}").is_err() {
                            return;
                        }
                    }
                    return;
                }
                let res = handle(&sh, &req, from);
                if writeln!(w, "{res}").is_err() {
                    return;
                }
            }
        });
    }
}

fn daemon() {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    let cfg: Config = std::fs::read_to_string(format!("{home}/.config/n4ware/config.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    if cfg.node.is_empty() || cfg.ip.is_empty() {
        eprintln!("n4ware: ~/.config/n4ware/config.json needs \"node\" and \"ip\"");
        std::process::exit(2);
    }
    let sh: Shared = Arc::new(Mutex::new(State {
        node: cfg.node.clone(),
        ip: cfg.ip.clone(),
        epoch: now_s(),
        caps: vec![],
        digest: 0,
        peers: BTreeMap::new(),
        addrs: cfg.seeds.iter().filter(|s| **s != cfg.ip).map(|s| (s.clone(), None)).collect(),
        owner_idle_s: cfg.owner_idle_s,
        trusted: if cfg.trusted.is_empty() { cfg.seeds.iter().cloned().collect() } else { cfg.trusted.iter().cloned().collect() },
        subs: vec![],
        home,
    }));
    let t0 = Instant::now();
    vhid::start_watch();
    if vhid::available() {
        if let Err(e) = vhid::init() {
            eprintln!("n4ware: vhid: {e}");
        }
    }

    // local clients always work, even before (or without) the mesh address
    let lo = TcpListener::bind(("127.0.0.1", PORT)).expect("bind 127.0.0.1");
    {
        let sh = sh.clone();
        std::thread::spawn(move || serve(sh, lo));
    }
    {
        let sh = sh.clone();
        let aliases = cfg.aliases.clone();
        std::thread::spawn(move || prober(sh, aliases));
    }
    // the mesh side waits for the tailnet address instead of failing
    let (udp, tcp) = loop {
        match (UdpSocket::bind((cfg.ip.as_str(), PORT)), TcpListener::bind((cfg.ip.as_str(), PORT))) {
            (Ok(u), Ok(t)) => break (u, t),
            _ => std::thread::sleep(Duration::from_secs(2)),
        }
    };
    eprintln!("n4ware: node {} on {}:{PORT}", cfg.node, cfg.ip);
    {
        let (sh, u) = (sh.clone(), udp.try_clone().expect("udp clone"));
        std::thread::spawn(move || udp_rx(sh, u, t0));
    }
    {
        let sh = sh.clone();
        std::thread::spawn(move || udp_tx(sh, udp, t0));
    }
    serve(sh, tcp);
}

// ---------------------------------------------------------------- cli

fn local(req: Value) -> Value {
    match rpc(&format!("127.0.0.1:{PORT}"), &req, CALL_TIMEOUT_S + 10) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("n4ware: daemon not reachable ({e})");
            std::process::exit(1);
        }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    match a.first().map(|s| s.as_str()) {
        Some("daemon") => daemon(),
        Some("nodes") => {
            let v = local(json!({"op": "view"}));
            println!("{:<10} {:<8} {:>9}  {:>4}  {}", "NODE", "STATE", "RTT", "CAPS", "IP");
            for n in v["nodes"].as_array().cloned().unwrap_or_default() {
                let rtt = n["rtt_us"].as_u64().unwrap_or(0);
                let r = if n["state"] == "self" { "-".to_string() } else { format!("{:.2} ms", rtt as f64 / 1000.0) };
                println!("{:<10} {:<8} {:>9}  {:>4}  {}", n["node"].as_str().unwrap_or(""), n["state"].as_str().unwrap_or(""), r, n["caps"], n["ip"].as_str().unwrap_or(""));
            }
        }
        Some("ls") => {
            let all = a.iter().any(|x| x == "--all");
            let sel = a.iter().skip(1).find(|x| !x.starts_with("--")).cloned().unwrap_or_default();
            let v = local(json!({"op": "find", "sel": sel, "all": all}));
            for c in v["caps"].as_array().cloned().unwrap_or_default() {
                let attrs: Vec<String> = c["attrs"].as_object().map(|m| m.iter().map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or(""))).collect()).unwrap_or_default();
                let id = format!("{}:{}@{}", c["kind"].as_str().unwrap_or(""), c["name"].as_str().unwrap_or(""), c["node"].as_str().unwrap_or(""));
                println!("{:<46} {}", id, attrs.join("  "));
            }
        }
        Some("call") if a.len() >= 3 => {
            let mut args: Vec<String> = a[3..].to_vec();
            let mut outfile = None;
            if let Some(i) = args.iter().position(|x| x == "-o") {
                if i + 1 < args.len() {
                    outfile = Some(args.remove(i + 1));
                    args.remove(i);
                }
            }
            let v = local(json!({"op": "invoke", "sel": a[1], "action": a[2], "args": args}));
            let bytes: Vec<u8> = match (v["out"].as_str(), v["b64"].as_str()) {
                (Some(s), _) => s.as_bytes().to_vec(),
                (_, Some(b)) => unb64(b),
                _ => vec![],
            };
            match outfile {
                Some(f) => {
                    std::fs::write(&f, &bytes).expect("write output");
                    println!("{f}");
                }
                None => {
                    let _ = std::io::stdout().write_all(&bytes);
                    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
                        println!();
                    }
                }
            }
            eprintln!("[{} {} {} ms]", v["cap"].as_str().unwrap_or("?"), if v["ok"] == true { "ok" } else { "FAILED" }, v["ms"]);
            if v["ok"] != true {
                eprintln!("{}", v["err"].as_str().unwrap_or(""));
                std::process::exit(1);
            }
        }
        Some("watch") => {
            let mut s = TcpStream::connect(("127.0.0.1", PORT)).expect("daemon not reachable");
            s.write_all(b"{\"op\":\"sub\"}\n").unwrap();
            for l in BufReader::new(s).lines().flatten() {
                println!("{l}");
            }
        }
        Some("json") if a.len() >= 2 => println!("{}", local(serde_json::from_str(&a[1]).expect("json"))),
        _ => {
            eprintln!("n4ware {}\n  daemon                         run the node\n  nodes                          mesh view from this node\n  ls [SEL] [--all]               capabilities (SEL = kind[:name][@node])\n  call SEL ACTION [ARGS] [-o F]  use a capability wherever it lives\n  watch                          live events\n  json '{{\"op\":...}}'              raw request", env!("CARGO_PKG_VERSION"));
            std::process::exit(2);
        }
    }
}
