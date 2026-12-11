//! "ai.ai vhid": the model's own keyboard, mouse and absolute pointer, created through uinput.
//! They are separate devices from the human's hardware, so the two can be told apart:
//! this module also watches the physical devices to know when the owner last touched them.
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const ABS_MAX: i32 = 65535;

const UI_SET_EVBIT: u64 = 0x4004_5564;
const UI_SET_KEYBIT: u64 = 0x4004_5565;
const UI_SET_RELBIT: u64 = 0x4004_5566;
const UI_SET_ABSBIT: u64 = 0x4004_5567;
const UI_DEV_SETUP: u64 = 0x405c_5503;
const UI_ABS_SETUP: u64 = 0x401c_5504;
const UI_DEV_CREATE: u64 = 0x5501;
const EVIOCGNAME_80: u64 = 0x8050_4506;

const KEY_LEFTCTRL: u16 = 29;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_LEFTALT: u16 = 56;
const KEY_RIGHTALT: u16 = 100;
const KEY_LEFTMETA: u16 = 125;

struct Dev {
    kbd: File,
    ptr: File,
}

static DEV: OnceLock<Mutex<Option<Dev>>> = OnceLock::new();
static T0: OnceLock<Instant> = OnceLock::new();
/// ms since T0 of the last event on a physical input device; 0 = none seen yet
static OWNER_LAST: AtomicU64 = AtomicU64::new(0);
static WATCHING: AtomicU64 = AtomicU64::new(0);
static WARM: AtomicU64 = AtomicU64::new(0);

fn io(f: &File, req: u64, arg: libc::c_ulong) -> bool {
    unsafe { libc::ioctl(f.as_raw_fd(), req as _, arg) >= 0 }
}

fn make(name: &str, product: u16, keys: &[u16], rels: &[u16], abs: &[u16]) -> Result<File, String> {
    let f = OpenOptions::new().write(true).open("/dev/uinput").map_err(|e| format!("/dev/uinput: {e}"))?;
    io(&f, UI_SET_EVBIT, EV_KEY as _);
    for k in keys {
        io(&f, UI_SET_KEYBIT, *k as _);
    }
    if !rels.is_empty() {
        io(&f, UI_SET_EVBIT, EV_REL as _);
        for r in rels {
            io(&f, UI_SET_RELBIT, *r as _);
        }
    }
    if !abs.is_empty() {
        io(&f, UI_SET_EVBIT, EV_ABS as _);
        for a in abs {
            io(&f, UI_SET_ABSBIT, *a as _);
            let mut s = [0u8; 28];
            s[0..2].copy_from_slice(&a.to_le_bytes());
            s[12..16].copy_from_slice(&ABS_MAX.to_le_bytes());
            s[24..28].copy_from_slice(&200i32.to_le_bytes()); // units per mm: libinput wants a physical size
            io(&f, UI_ABS_SETUP, s.as_ptr() as _);
        }
    }
    let mut setup = [0u8; 92];
    setup[0..2].copy_from_slice(&0x06u16.to_le_bytes()); // BUS_VIRTUAL
    setup[2..4].copy_from_slice(&0xa1a1u16.to_le_bytes());
    setup[4..6].copy_from_slice(&product.to_le_bytes());
    setup[6..8].copy_from_slice(&1u16.to_le_bytes());
    setup[8..8 + name.len()].copy_from_slice(name.as_bytes());
    if !io(&f, UI_DEV_SETUP, setup.as_ptr() as _) || !io(&f, UI_DEV_CREATE, 0) {
        return Err("uinput device setup failed".into());
    }
    Ok(f)
}

pub fn available() -> bool {
    OpenOptions::new().write(true).open("/dev/uinput").is_ok()
}

/// Create the devices once and keep them, so a call costs microseconds, not a device hot-plug.
pub fn init() -> Result<(), String> {
    let slot = DEV.get_or_init(|| Mutex::new(None));
    let mut g = slot.lock().unwrap();
    if g.is_some() {
        return Ok(());
    }
    let mut keys: Vec<u16> = (1..=248).collect();
    keys.extend([BTN_LEFT, BTN_RIGHT, BTN_MIDDLE]);
    let kbd = make("ai.ai vhid keyboard", 1, &keys, &[REL_X, REL_Y, REL_WHEEL, REL_HWHEEL], &[])?;
    let ptr = make("ai.ai vhid pointer", 2, &[BTN_LEFT, BTN_RIGHT, BTN_MIDDLE], &[], &[ABS_X, ABS_Y])?;
    *g = Some(Dev { kbd, ptr });
    drop(g);
    std::thread::sleep(Duration::from_millis(400)); // let the compositor pick the devices up
    Ok(())
}

fn ev(f: &mut File, t: u16, c: u16, v: i32) {
    let e = libc::input_event { time: libc::timeval { tv_sec: 0, tv_usec: 0 }, type_: t, code: c, value: v };
    let b = unsafe { std::slice::from_raw_parts(&e as *const _ as *const u8, std::mem::size_of::<libc::input_event>()) };
    let _ = f.write_all(b);
}

fn syn(f: &mut File) {
    ev(f, EV_SYN, 0, 0);
    std::thread::sleep(Duration::from_micros(1500));
}

fn tap_key(f: &mut File, code: u16, mods: &[u16]) {
    for m in mods {
        ev(f, EV_KEY, *m, 1);
        syn(f);
    }
    ev(f, EV_KEY, code, 1);
    syn(f);
    std::thread::sleep(Duration::from_millis(4));
    ev(f, EV_KEY, code, 0);
    syn(f);
    for m in mods.iter().rev() {
        ev(f, EV_KEY, *m, 0);
        syn(f);
    }
}

/// Turkish Q: character -> (keycode, shift, altgr)
fn trq(c: char) -> Option<(u16, bool, bool)> {
    let rows: [(&str, u16); 3] = [("qwertyuıopğü", 16), ("asdfghjklşi", 30), ("zxcvbnmöç.", 44)];
    let urows: [(&str, u16); 3] = [("QWERTYUIOPĞÜ", 16), ("ASDFGHJKLŞİ", 30), ("ZXCVBNMÖÇ:", 44)];
    for (s, base) in rows {
        if let Some(i) = s.chars().position(|x| x == c) {
            return Some((base + i as u16, false, false));
        }
    }
    for (s, base) in urows {
        if let Some(i) = s.chars().position(|x| x == c) {
            return Some((base + i as u16, true, false));
        }
    }
    if let Some(i) = "1234567890*-".chars().position(|x| x == c) {
        return Some((2 + i as u16, false, false));
    }
    if let Some(i) = "!'^+%&/()=?_".chars().position(|x| x == c) {
        return Some((2 + i as u16, true, false));
    }
    Some(match c {
        ' ' => (57, false, false),
        '\n' => (28, false, false),
        '\t' => (15, false, false),
        ',' => (43, false, false),
        ';' => (43, true, false),
        '`' => (43, false, true),
        '"' => (41, false, false),
        'é' => (41, true, false),
        '<' => (86, false, false),
        '>' => (86, true, false),
        '|' => (86, false, true),
        '£' => (3, false, true),
        '#' => (4, false, true),
        '$' => (5, false, true),
        '{' => (8, false, true),
        '[' => (9, false, true),
        ']' => (10, false, true),
        '}' => (11, false, true),
        '\\' => (12, false, true),
        '@' => (16, false, true),
        '€' => (18, false, true),
        '~' => (27, false, true),
        _ => return None,
    })
}

fn named_key(n: &str) -> Option<u16> {
    Some(match n {
        "ctrl" | "control" => KEY_LEFTCTRL,
        "shift" => KEY_LEFTSHIFT,
        "alt" => KEY_LEFTALT,
        "altgr" => KEY_RIGHTALT,
        "super" | "meta" | "win" => KEY_LEFTMETA,
        "enter" | "return" => 28,
        "esc" | "escape" => 1,
        "tab" => 15,
        "space" => 57,
        "backspace" => 14,
        "delete" | "del" => 111,
        "insert" => 110,
        "home" => 102,
        "end" => 107,
        "pgup" | "pageup" => 104,
        "pgdn" | "pagedown" => 109,
        "up" => 103,
        "down" => 108,
        "left" => 105,
        "right" => 106,
        "capslock" => 58,
        "print" | "printscreen" => 99,
        "mute" => 113,
        "voldown" => 114,
        "volup" => 115,
        "playpause" => 164,
        "next" => 163,
        "prev" => 165,
        "brightdown" => 224,
        "brightup" => 225,
        "f11" => 87,
        "f12" => 88,
        _ => {
            if let Some(d) = n.strip_prefix('f').and_then(|d| d.parse::<u16>().ok()) {
                if (1..=10).contains(&d) {
                    return Some(58 + d);
                }
            }
            let mut it = n.chars();
            let (c, rest) = (it.next()?, it.next());
            if rest.is_some() {
                return None;
            }
            trq(c)?.0
        }
    })
}

fn button(n: Option<&String>) -> u16 {
    match n.map(|s| s.as_str()) {
        Some("right") => BTN_RIGHT,
        Some("middle") => BTN_MIDDLE,
        _ => BTN_LEFT,
    }
}

fn num(a: &[String], i: usize) -> Result<i32, String> {
    a.get(i).and_then(|s| s.parse::<f64>().ok()).map(|v| v as i32).ok_or_else(|| format!("argument {} must be a number", i + 1))
}

fn abs_move(f: &mut File, x: i32, y: i32, w: i32, h: i32) {
    // approach from one unit away first: an absolute event that repeats the last position is dropped
    ev(f, EV_ABS, ABS_X, ((x.clamp(0, w - 1) as i64 * ABS_MAX as i64 / (w - 1).max(1) as i64) as i32 - 1).max(0));
    syn(f);
    ev(f, EV_ABS, ABS_X, (x.clamp(0, w - 1) as i64 * ABS_MAX as i64 / (w - 1).max(1) as i64) as i32);
    ev(f, EV_ABS, ABS_Y, (y.clamp(0, h - 1) as i64 * ABS_MAX as i64 / (h - 1).max(1) as i64) as i32);
    syn(f);
}

pub const HELP: &str = "vhid: move X Y [W H] | rel DX DY | click [left|right|middle] [N] | down [BTN] | up [BTN] | drag X1 Y1 X2 Y2 | scroll DY [DX] | key COMBO (ctrl+shift+t) [N] | type TEXT";

/// Run one input action. `screen` is the desktop size that absolute coordinates refer to.
pub fn act(action: &str, a: &[String], screen: (i32, i32)) -> Result<String, String> {
    init()?;
    let mut g = DEV.get().unwrap().lock().unwrap();
    let d = g.as_mut().ok_or("vhid not ready")?;
    match action {
        "move" => {
            let (w, h) = if a.len() >= 4 { (num(a, 2)?, num(a, 3)?) } else { screen };
            // the compositor drops the first absolute events of a new device: repeat the first move
            let n = if WARM.swap(1, Ordering::Relaxed) == 0 { 5 } else { 1 };
            for _ in 0..n {
                abs_move(&mut d.ptr, num(a, 0)?, num(a, 1)?, w, h);
                if n > 1 {
                    std::thread::sleep(Duration::from_millis(60));
                }
            }
        }
        "rel" => {
            ev(&mut d.kbd, EV_REL, REL_X, num(a, 0)?);
            ev(&mut d.kbd, EV_REL, REL_Y, num(a, 1)?);
            syn(&mut d.kbd);
        }
        "click" => {
            let b = button(a.first());
            let n = a.iter().find_map(|s| s.parse::<u32>().ok()).unwrap_or(1);
            for _ in 0..n {
                ev(&mut d.ptr, EV_KEY, b, 1);
                syn(&mut d.ptr);
                std::thread::sleep(Duration::from_millis(15));
                ev(&mut d.ptr, EV_KEY, b, 0);
                syn(&mut d.ptr);
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        "down" | "up" => {
            ev(&mut d.ptr, EV_KEY, button(a.first()), (action == "down") as i32);
            syn(&mut d.ptr);
        }
        "drag" => {
            let (x1, y1, x2, y2) = (num(a, 0)?, num(a, 1)?, num(a, 2)?, num(a, 3)?);
            let n = if WARM.swap(1, Ordering::Relaxed) == 0 { 5 } else { 1 };
            for _ in 0..n {
                abs_move(&mut d.ptr, x1, y1, screen.0, screen.1);
                std::thread::sleep(Duration::from_millis(30));
            }
            ev(&mut d.ptr, EV_KEY, BTN_LEFT, 1);
            syn(&mut d.ptr);
            for i in 1..=20 {
                abs_move(&mut d.ptr, x1 + (x2 - x1) * i / 20, y1 + (y2 - y1) * i / 20, screen.0, screen.1);
                std::thread::sleep(Duration::from_millis(8));
            }
            ev(&mut d.ptr, EV_KEY, BTN_LEFT, 0);
            syn(&mut d.ptr);
        }
        "scroll" => {
            ev(&mut d.kbd, EV_REL, REL_WHEEL, -num(a, 0)?);
            if a.len() > 1 {
                ev(&mut d.kbd, EV_REL, REL_HWHEEL, num(a, 1)?);
            }
            syn(&mut d.kbd);
        }
        "key" => {
            let combo = a.first().ok_or("key needs a combo")?.to_lowercase();
            let n = a.get(1).and_then(|s| s.parse::<u32>().ok()).unwrap_or(1);
            let mut codes = Vec::new();
            for part in combo.split('+') {
                codes.push(named_key(part).ok_or_else(|| format!("unknown key '{part}'"))?);
            }
            let (last, mods) = codes.split_last().ok_or("empty combo")?;
            for _ in 0..n {
                tap_key(&mut d.kbd, *last, mods);
            }
        }
        "type" => {
            let text = a.join(" ").replace("\\n", "\n");
            let bad: Vec<char> = text.chars().filter(|c| trq(*c).is_none()).collect();
            if !bad.is_empty() {
                return Err(format!("no key for {bad:?} on the tr-q layout"));
            }
            for c in text.chars() {
                let (code, shift, altgr) = trq(c).unwrap();
                let mut mods = Vec::new();
                if shift {
                    mods.push(KEY_LEFTSHIFT);
                }
                if altgr {
                    mods.push(KEY_RIGHTALT);
                }
                tap_key(&mut d.kbd, code, &mods);
            }
        }
        _ => return Err(HELP.into()),
    }
    Ok("ok".into())
}

// ---------------------------------------------------------------- the human side

fn dev_name(f: &File) -> String {
    let mut b = [0u8; 80];
    unsafe { libc::ioctl(f.as_raw_fd(), EVIOCGNAME_80 as _, b.as_mut_ptr()) };
    String::from_utf8_lossy(&b).trim_end_matches('\0').to_string()
}

/// Follow every physical input device that this user may read and remember the last touch.
/// Devices made by software (ours, ydotool, other virtual ones) do not count as the owner.
pub fn start_watch() {
    let t0 = *T0.get_or_init(Instant::now);
    std::thread::spawn(move || {
        let mut seen: Vec<String> = Vec::new();
        loop {
            let mut names: Vec<String> = std::fs::read_dir("/dev/input").map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.starts_with("event")).collect()).unwrap_or_default();
            names.sort();
            for n in names {
                if seen.contains(&n) {
                    continue;
                }
                let Ok(mut f) = File::open(format!("/dev/input/{n}")) else { continue };
                seen.push(n);
                let name = dev_name(&f).to_lowercase();
                if name.starts_with("ai.ai") || name.contains("virtual") || name.contains("ydotool") {
                    continue;
                }
                WATCHING.fetch_add(1, Ordering::Relaxed);
                std::thread::spawn(move || {
                    let sz = std::mem::size_of::<libc::input_event>();
                    let mut buf = vec![0u8; sz * 32];
                    while let Ok(n) = f.read(&mut buf) {
                        if n < sz {
                            break;
                        }
                        // type sits right after the timestamp; keys, motion and touch count
                        for e in buf[..n].chunks_exact(sz) {
                            let ty = u16::from_le_bytes([e[sz - 8], e[sz - 7]]);
                            if (1..=3).contains(&ty) {
                                OWNER_LAST.store(t0.elapsed().as_millis() as u64 + 1, Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                    WATCHING.fetch_sub(1, Ordering::Relaxed);
                });
            }
            std::thread::sleep(Duration::from_secs(10));
        }
    });
}

/// How long the owner has been away from the physical devices. None = this node cannot tell.
pub fn owner_idle_ms() -> Option<u64> {
    if WATCHING.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let now = T0.get()?.elapsed().as_millis() as u64;
    Some(match OWNER_LAST.load(Ordering::Relaxed) {
        0 => now,
        t => now.saturating_sub(t),
    })
}
