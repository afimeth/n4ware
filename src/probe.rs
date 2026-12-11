//! Hardware probes: turn this machine's hardware into typed capabilities.
//! Everything is read from /proc and /sys; only USB phones need a helper process.
use crate::Cap;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn rd(p: &str) -> String {
    fs::read_to_string(p).unwrap_or_default().trim().to_string()
}

fn rd_path(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_default().trim().to_string()
}

fn cap(kind: &str, name: &str, attrs: &[(&str, String)]) -> Cap {
    let mut m = BTreeMap::new();
    for (k, v) in attrs {
        if !v.is_empty() {
            m.insert(k.to_string(), v.clone());
        }
    }
    Cap { kind: kind.into(), name: name.into(), attrs: m }
}

fn dirs(p: &str) -> Vec<String> {
    dirs_path(Path::new(p))
}

fn dirs_path(p: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(p)
        .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

#[derive(Clone, Debug)]
struct GpuProbeEnv {
    sys_pci: PathBuf,
    sys_drm: PathBuf,
    proc_nvidia: PathBuf,
    dev_dir: PathBuf,
}

impl GpuProbeEnv {
    fn system() -> Self {
        Self {
            sys_pci: PathBuf::from("/sys/bus/pci/devices"),
            sys_drm: PathBuf::from("/sys/class/drm"),
            proc_nvidia: PathBuf::from("/proc/driver/nvidia/gpus"),
            dev_dir: PathBuf::from("/dev"),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct NvidiaSmiInfo {
    index: String,
    pci_bus: String,
    uuid: String,
    model: String,
    vram_mb: String,
    driver_version: String,
    compute_cap: String,
}

#[derive(Clone, Debug, Default)]
struct GpuRecord {
    pci_bus: String,
    vendor_id: String,
    device_id: String,
    vendor_name: String,
    pci_class: String,
    driver: String,
    driver_version: String,
    model: String,
    uuid: String,
    vram_mb: String,
    compute_cap: String,
    nv_index: String,
    nv_minor: String,
    excluded: bool,
    drm_card: String,
    drm_render: String,
    sources: BTreeSet<&'static str>,
    smi_ok: bool,
}

pub(crate) fn normalize_pci_bus(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let (dev_s, fn_s) = parts[2].split_once('.')?;
    let domain = u32::from_str_radix(parts[0], 16).ok()?;
    let bus = u8::from_str_radix(parts[1], 16).ok()?;
    let dev = u8::from_str_radix(dev_s, 16).ok()?;
    let func = u8::from_str_radix(fn_s, 16).ok()?;
    if domain <= 0xffff {
        Some(format!("{domain:04x}:{bus:02x}:{dev:02x}.{func:x}"))
    } else {
        Some(format!("{domain:x}:{bus:02x}:{dev:02x}.{func:x}"))
    }
}

fn pci_bus_number(pci_bus: &str) -> Option<u8> {
    let mut it = pci_bus.split(':');
    let _domain = it.next()?;
    let bus = it.next()?;
    u8::from_str_radix(bus, 16).ok()
}

fn classify_pci_display_class(raw: &str) -> Option<&'static str> {
    let s = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
    let code = u32::from_str_radix(s, 16).ok()?;
    let base = (code >> 16) & 0xff;
    let sub = (code >> 8) & 0xff;
    if base != 0x03 {
        return None;
    }
    match sub {
        0x00 => Some("vga"),
        0x01 => Some("xga"),
        0x02 => Some("3d"),
        0x80 => Some("display"),
        _ => Some("display"),
    }
}

fn vendor_name_from_id(vendor: &str) -> &'static str {
    match vendor.trim().to_ascii_lowercase().as_str() {
        "0x10de" => "nvidia",
        "0x8086" => "intel",
        "0x1002" => "amd",
        _ => "other",
    }
}

fn clean_smi_field(s: &str) -> String {
    let t = s.trim();
    if t.is_empty()
        || t.eq_ignore_ascii_case("n/a")
        || t.eq_ignore_ascii_case("[n/a]")
        || t.eq_ignore_ascii_case("[not supported]")
        || t.eq_ignore_ascii_case("not supported")
    {
        String::new()
    } else {
        t.to_string()
    }
}

fn parse_nvidia_smi_csv(stdout: &str) -> Vec<NvidiaSmiInfo> {
    let mut rows = Vec::new();
    for line in stdout.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        let cols: Vec<&str> = l.split(',').map(|x| x.trim()).collect();
        if cols.len() < 5 {
            continue;
        }
        let pci_bus = normalize_pci_bus(cols[1]).unwrap_or_default();
        let uuid = clean_smi_field(cols[2]);
        if pci_bus.is_empty() && uuid.is_empty() {
            continue;
        }
        rows.push(NvidiaSmiInfo {
            index: clean_smi_field(cols[0]),
            pci_bus,
            uuid,
            model: clean_smi_field(cols[3]),
            vram_mb: clean_smi_field(cols[4]),
            driver_version: cols.get(5).map(|s| clean_smi_field(s)).unwrap_or_default(),
            compute_cap: cols.get(6).map(|s| clean_smi_field(s)).unwrap_or_default(),
        });
    }
    rows
}

fn query_nvidia_smi_inventory() -> Vec<NvidiaSmiInfo> {
    let queries = [
        "index,pci.bus_id,uuid,name,memory.total,driver_version,compute_cap",
        "index,pci.bus_id,uuid,name,memory.total,driver_version",
    ];
    for q in queries {
        if let Ok(o) = Command::new("nvidia-smi")
            .args([&format!("--query-gpu={q}"), "--format=csv,noheader,nounits"])
            .output()
        {
            if o.status.success() {
                let rows = parse_nvidia_smi_csv(&String::from_utf8_lossy(&o.stdout));
                if !rows.is_empty() {
                    return rows;
                }
            }
        }
    }
    Vec::new()
}

fn read_driver_name(dev_dir: &Path) -> String {
    if let Ok(target) = fs::read_link(dev_dir.join("driver")) {
        if let Some(name) = target.file_name().and_then(|s| s.to_str()) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    for line in rd_path(&dev_dir.join("uevent")).lines() {
        if let Some(drv) = line.strip_prefix("DRIVER=") {
            let d = drv.trim();
            if !d.is_empty() {
                return d.to_string();
            }
        }
    }
    String::new()
}

fn drm_pci_bus(drm_dev_path: &Path) -> Option<String> {
    for line in rd_path(&drm_dev_path.join("uevent")).lines() {
        if let Some(slot) = line.strip_prefix("PCI_SLOT_NAME=") {
            if let Some(norm) = normalize_pci_bus(slot) {
                return Some(norm);
            }
        }
    }
    if let Ok(canon) = fs::canonicalize(drm_dev_path) {
        if let Some(base) = canon.file_name().and_then(|s| s.to_str()) {
            if let Some(norm) = normalize_pci_bus(base) {
                return Some(norm);
            }
        }
    }
    if let Ok(link) = fs::read_link(drm_dev_path) {
        if let Some(base) = link.file_name().and_then(|s| s.to_str()) {
            if let Some(norm) = normalize_pci_bus(base) {
                return Some(norm);
            }
        }
    }
    None
}

fn gpu_role(rec: &GpuRecord) -> &'static str {
    if rec.pci_class == "3d" {
        return "dgpu";
    }
    if rec.vendor_name == "nvidia" {
        return "dgpu";
    }
    if !rec.pci_bus.is_empty() {
        if let Some(bus) = pci_bus_number(&rec.pci_bus) {
            return if bus == 0 { "igpu" } else { "dgpu" };
        }
    }
    "igpu"
}

fn gpu_usable(rec: &GpuRecord, dev_dir: &Path) -> bool {
    if rec.excluded {
        return false;
    }
    let drv = rec.driver.as_str();
    if drv == "vfio-pci" || drv == "simple-framebuffer" {
        return false;
    }
    let has_dri_node = (!rec.drm_render.is_empty() && dev_dir.join("dri").join(&rec.drm_render).exists())
        || (!rec.drm_card.is_empty() && dev_dir.join("dri").join(&rec.drm_card).exists());
    if rec.vendor_name == "nvidia" {
        if rec.smi_ok {
            return true;
        }
        if drv == "nvidia" {
            let has_nv_minor = !rec.nv_minor.is_empty() && dev_dir.join(format!("nvidia{}", rec.nv_minor)).exists();
            let has_nv_ctl = dev_dir.join("nvidiactl").exists();
            return has_nv_minor || has_nv_ctl || has_dri_node;
        }
        if drv == "nouveau" {
            return has_dri_node;
        }
        return false;
    }
    !drv.is_empty() && has_dri_node
}

fn discover_gpus(env: &GpuProbeEnv, smi_rows: &[NvidiaSmiInfo]) -> Vec<Cap> {
    let mut records: BTreeMap<String, GpuRecord> = BTreeMap::new();

    // Pass A: PCI sysfs (VGA 0x0300, XGA 0x0301, 3D controller 0x0302, Display 0x0380)
    for entry in dirs_path(&env.sys_pci) {
        let dev_path = env.sys_pci.join(&entry);
        let Some(pci_class) = classify_pci_display_class(&rd_path(&dev_path.join("class"))) else {
            continue;
        };
        let Some(pci_bus) = normalize_pci_bus(&entry) else {
            continue;
        };
        let vendor_id = rd_path(&dev_path.join("vendor")).to_ascii_lowercase();
        let device_id = rd_path(&dev_path.join("device")).to_ascii_lowercase();
        let driver = read_driver_name(&dev_path);
        let vram_mb = rd_path(&dev_path.join("mem_info_vram_total"))
            .parse::<u64>()
            .ok()
            .filter(|&b| b > 0)
            .map(|b| (b / (1024 * 1024)).to_string())
            .unwrap_or_default();

        let rec = records.entry(pci_bus.clone()).or_default();
        rec.pci_bus = pci_bus;
        if !vendor_id.is_empty() {
            rec.vendor_name = vendor_name_from_id(&vendor_id).to_string();
            rec.vendor_id = vendor_id;
        }
        if !device_id.is_empty() {
            rec.device_id = device_id;
        }
        rec.pci_class = pci_class.to_string();
        if !driver.is_empty() {
            rec.driver = driver;
        }
        if !vram_mb.is_empty() && rec.vram_mb.is_empty() {
            rec.vram_mb = vram_mb;
        }
        rec.sources.insert("pci");
    }

    // Pass B: DRM sysfs (both card* and renderD*, deduplicated into PCI or platform device)
    let mut platform_keys: BTreeMap<String, String> = BTreeMap::new();
    for entry in dirs_path(&env.sys_drm) {
        let is_card = entry.starts_with("card") && !entry.contains('-');
        let is_render = entry.starts_with("renderD");
        if !is_card && !is_render {
            continue;
        }
        let drm_entry_path = env.sys_drm.join(&entry);
        let drm_dev = drm_entry_path.join("device");
        if !drm_dev.exists() {
            continue;
        }
        let key = if let Some(pci_bus) = drm_pci_bus(&drm_dev) {
            pci_bus
        } else {
            let canonical_dev = fs::canonicalize(&drm_dev)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| entry.clone());
            platform_keys
                .entry(canonical_dev)
                .or_insert_with(|| entry.clone())
                .clone()
        };

        let rec = records.entry(key.clone()).or_default();
        if rec.pci_bus.is_empty() {
            if let Some(norm) = normalize_pci_bus(&key) {
                rec.pci_bus = norm;
            }
        }
        if is_card && rec.drm_card.is_empty() {
            rec.drm_card = entry.clone();
        }
        if is_render && rec.drm_render.is_empty() {
            rec.drm_render = entry.clone();
        }
        let vendor_id = rd_path(&drm_dev.join("vendor")).to_ascii_lowercase();
        let device_id = rd_path(&drm_dev.join("device")).to_ascii_lowercase();
        if rec.vendor_id.is_empty() && !vendor_id.is_empty() {
            rec.vendor_id = vendor_id;
        }
        if rec.device_id.is_empty() && !device_id.is_empty() {
            rec.device_id = device_id;
        }
        if rec.vendor_name.is_empty() {
            rec.vendor_name = if !rec.vendor_id.is_empty() {
                vendor_name_from_id(&rec.vendor_id).to_string()
            } else {
                "other".to_string()
            };
        }
        if rec.driver.is_empty() {
            let drv = read_driver_name(&drm_dev);
            if !drv.is_empty() {
                rec.driver = drv;
            }
        }
        rec.sources.insert("drm");
    }

    // Pass C: NVIDIA procfs (/proc/driver/nvidia/gpus/<bdf>/information)
    for entry in dirs_path(&env.proc_nvidia) {
        let Some(pci_bus) = normalize_pci_bus(&entry) else {
            continue;
        };
        let info = rd_path(&env.proc_nvidia.join(&entry).join("information"));
        if info.is_empty() {
            continue;
        }
        let rec = records.entry(pci_bus.clone()).or_default();
        rec.pci_bus = pci_bus;
        if rec.vendor_name.is_empty() {
            rec.vendor_name = "nvidia".to_string();
        }
        if rec.driver.is_empty() {
            rec.driver = "nvidia".to_string();
        }
        for line in info.lines() {
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim();
                let v = v.trim();
                match k {
                    "Model" if !v.is_empty() => rec.model = v.to_string(),
                    "GPU UUID" if !v.is_empty() => rec.uuid = v.to_string(),
                    "Device Minor" if !v.is_empty() => rec.nv_minor = v.to_string(),
                    "GPU Excluded" => rec.excluded = v.eq_ignore_ascii_case("yes"),
                    _ => {}
                }
            }
        }
        rec.sources.insert("proc_nvidia");
    }

    // Pass D: reconcile with nvidia-smi by normalized PCI bus ID (fallback: UUID)
    for row in smi_rows {
        let key = if !row.pci_bus.is_empty() {
            row.pci_bus.clone()
        } else if !row.uuid.is_empty() {
            records
                .iter()
                .find(|(_, r)| r.uuid == row.uuid)
                .map(|(k, _)| k.clone())
                .unwrap_or_else(|| row.uuid.clone())
        } else {
            continue;
        };
        let rec = records.entry(key).or_default();
        if !row.pci_bus.is_empty() {
            rec.pci_bus = row.pci_bus.clone();
        }
        rec.vendor_name = "nvidia".to_string();
        if rec.driver.is_empty() {
            rec.driver = "nvidia".to_string();
        }
        if !row.index.is_empty() {
            rec.nv_index = row.index.clone();
        }
        if !row.uuid.is_empty() {
            rec.uuid = row.uuid.clone();
        }
        if !row.model.is_empty() {
            rec.model = row.model.clone();
        }
        if !row.vram_mb.is_empty() {
            rec.vram_mb = row.vram_mb.clone();
        }
        if !row.driver_version.is_empty() {
            rec.driver_version = row.driver_version.clone();
        }
        if !row.compute_cap.is_empty() {
            rec.compute_cap = row.compute_cap.clone();
        }
        rec.smi_ok = true;
        rec.sources.insert("nvidia-smi");
    }

    let mut items: Vec<(String, GpuRecord, &'static str, bool)> = records
        .into_iter()
        .map(|(k, r)| {
            let role = gpu_role(&r);
            let usable = gpu_usable(&r, &env.dev_dir);
            (k, r, role, usable)
        })
        .collect();

    // Deterministic order: usable discrete GPUs first, then usable iGPUs, then observed-only, sorted by stable key.
    items.sort_by(|(ka, _, ra, ua), (kb, _, rb, ub)| {
        (!*ua, *ra != "dgpu", ka).cmp(&(!*ub, *rb != "dgpu", kb))
    });

    items
        .into_iter()
        .map(|(key, rec, role, usable)| {
            let name = if !rec.pci_bus.is_empty() {
                rec.pci_bus.clone()
            } else if !rec.uuid.is_empty() {
                rec.uuid.clone()
            } else if !rec.drm_card.is_empty() {
                rec.drm_card.clone()
            } else {
                key
            };
            let pci_id = if !rec.vendor_id.is_empty() && !rec.device_id.is_empty() {
                format!("{}:{}", rec.vendor_id, rec.device_id)
            } else {
                String::new()
            };
            let telemetry = if rec.smi_ok {
                "nvidia-smi"
            } else if !rec.pci_bus.is_empty() && (!rec.drm_card.is_empty() || !rec.drm_render.is_empty() || !rec.driver.is_empty()) {
                "sysfs"
            } else {
                "none"
            };
            let sources = rec.sources.iter().copied().collect::<Vec<_>>().join(",");
            let vendor = if rec.vendor_name.is_empty() { "other".to_string() } else { rec.vendor_name };
            cap(
                "gpu",
                &name,
                &[
                    ("vendor", vendor),
                    ("role", role.to_string()),
                    ("pci", pci_id),
                    ("pci_bus", rec.pci_bus),
                    ("pci_class", rec.pci_class),
                    ("driver", rec.driver),
                    ("driver_version", rec.driver_version),
                    ("model", rec.model),
                    ("uuid", rec.uuid),
                    ("vram_mb", rec.vram_mb),
                    ("compute_cap", rec.compute_cap),
                    ("nv_index", rec.nv_index),
                    ("drm_card", rec.drm_card),
                    ("drm_render", rec.drm_render),
                    ("sources", sources),
                    ("observed", "yes".to_string()),
                    ("usable", if usable { "yes" } else { "no" }.to_string()),
                    ("verified", "no".to_string()),
                    ("status", if usable { "usable" } else { "observed" }.to_string()),
                    ("telemetry", telemetry.to_string()),
                ],
            )
        })
        .collect()
}

/// Probed once at start: things that do not change while the machine is up.
pub fn fixed() -> Vec<Cap> {
    let mut out = Vec::new();

    // cpu
    let ci = rd("/proc/cpuinfo");
    let model = ci.lines().find(|l| l.starts_with("model name")).and_then(|l| l.split(':').nth(1)).unwrap_or("").trim().to_string();
    let threads = ci.lines().filter(|l| l.starts_with("processor")).count();
    let avx2 = ci.lines().find(|l| l.starts_with("flags")).map(|l| l.contains(" avx2")).unwrap_or(false);
    let device = Command::new("getprop").arg("ro.product.model").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    out.push(cap("cpu", "cpu0", &[("model", model), ("device", device), ("threads", threads.to_string()), ("avx2", avx2.to_string()), ("arch", std::env::consts::ARCH.to_string())]));

    // memory
    let kb = rd("/proc/meminfo").lines().find(|l| l.starts_with("MemTotal")).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    out.push(cap("mem", "ram", &[("gb", format!("{:.1}", kb as f64 / 1048576.0))]));

    // gpus (PCI 0x03xx including VGA + 3D controller, DRM card/render, /proc/driver/nvidia, reconciled with nvidia-smi)
    let smi_rows = query_nvidia_smi_inventory();
    out.extend(discover_gpus(&GpuProbeEnv::system(), &smi_rows));

    // audio cards
    for l in rd("/proc/asound/cards").lines() {
        if let (Some(a), Some(b)) = (l.find('['), l.find("]:")) {
            let id = l[a + 1..b].trim().to_string();
            let desc = l[b + 2..].trim().to_string();
            out.push(cap("audio", &id, &[("desc", desc)]));
        }
    }
    // an Android node drives its own screen and apps
    let release = Command::new("getprop").arg("ro.build.version.release").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    if !release.is_empty() {
        let gp = |k: &str| Command::new("getprop").arg(k).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        out.push(cap("android", "self", &[("android", release), ("model", gp("ro.product.model")), ("root", if rd("/proc/self/status").lines().any(|l| l.starts_with("Uid:") && l.split_whitespace().nth(1) == Some("0")) { "yes".into() } else { String::new() })]));
    }
    out
}

/// Probed every few seconds: things that come and go (cables, hot-plug).
pub fn live(aliases: &BTreeMap<String, String>) -> Vec<Cap> {
    let mut out = Vec::new();

    // displays (connected connectors only)
    for c in dirs("/sys/class/drm") {
        if !c.starts_with("card") || !c.contains('-') {
            continue;
        }
        if rd(&format!("/sys/class/drm/{c}/status")) != "connected" {
            continue;
        }
        let mode = rd(&format!("/sys/class/drm/{c}/modes")).lines().next().unwrap_or("").to_string();
        let name = c.splitn(2, '-').nth(1).unwrap_or(&c).to_string();
        out.push(cap("display", &name, &[("mode", mode)]));
    }

    // cameras (one entry per device, not per video node)
    let mut seen = Vec::new();
    for v in dirs("/sys/class/video4linux") {
        if rd(&format!("/sys/class/video4linux/{v}/index")) != "0" {
            continue;
        }
        let n = rd(&format!("/sys/class/video4linux/{v}/name"));
        if seen.contains(&n) {
            continue;
        }
        seen.push(n.clone());
        out.push(cap("camera", &v, &[("desc", n)]));
    }

    // input devices: keyboards, mice, gamepads
    let mut name = String::new();
    for l in rd("/proc/bus/input/devices").lines() {
        if let Some(n) = l.strip_prefix("N: Name=") {
            name = n.trim_matches('"').to_string();
        } else if let Some(h) = l.strip_prefix("H: Handlers=") {
            let class = if h.contains("js") {
                "gamepad"
            } else if h.contains("mouse") {
                "pointer"
            } else if h.contains("kbd") && h.contains("leds") {
                "keyboard"
            } else {
                ""
            };
            let ev = h.split_whitespace().find(|s| s.starts_with("event")).unwrap_or("").to_string();
            if !class.is_empty() && !ev.is_empty() && !name.to_lowercase().contains("virtual") {
                out.push(cap("input", &ev, &[("class", class.to_string()), ("desc", name.clone())]));
            }
        }
    }

    // storage
    for b in dirs("/sys/block") {
        if b.starts_with("loop") || b.starts_with("ram") || b.starts_with("zram") || b.starts_with("dm-") || b.starts_with("nbd") || b.starts_with("sr") {
            continue;
        }
        let sectors: u64 = rd(&format!("/sys/block/{b}/size")).parse().unwrap_or(0);
        if sectors == 0 {
            continue;
        }
        let model = rd(&format!("/sys/block/{b}/device/model"));
        let rot = rd(&format!("/sys/block/{b}/queue/rotational"));
        let removable = rd(&format!("/sys/block/{b}/removable"));
        out.push(cap("storage", &b, &[("gb", format!("{:.0}", sectors as f64 * 512.0 / 1e9)), ("model", model), ("type", if rot == "1" { "hdd".into() } else { "ssd".into() }), ("removable", if removable == "1" { "yes".into() } else { String::new() })]));
    }

    // battery (the machine's own, not a mouse's)
    for p in dirs("/sys/class/power_supply") {
        let d = format!("/sys/class/power_supply/{p}");
        if rd(&format!("{d}/type")) == "Battery" && rd(&format!("{d}/scope")) != "Device" {
            out.push(cap("battery", &p, &[("model", rd(&format!("{d}/model_name")))]));
        }
    }

    // phones on USB: iOS through usbmuxd, Android through a running adb server
    if let Ok(o) = Command::new("idevice_id").arg("-l").output() {
        for u in String::from_utf8_lossy(&o.stdout).lines() {
            let u = u.trim();
            if u.is_empty() {
                continue;
            }
            out.push(cap("phone.ios", u, &[("alias", aliases.get(u).cloned().unwrap_or_default()), ("link", "usb".into())]));
        }
    }
    let adb_running = dirs("/proc").iter().any(|p| p.chars().all(|c| c.is_ascii_digit()) && rd(&format!("/proc/{p}/comm")) == "adb");
    if adb_running {
        if let Ok(o) = Command::new("adb").arg("devices").output() {
            for l in String::from_utf8_lossy(&o.stdout).lines().skip(1) {
                let mut it = l.split_whitespace();
                if let (Some(serial), Some("device")) = (it.next(), it.next()) {
                    let link = if serial.contains(':') { "tcp" } else { "usb" };
                    out.push(cap("phone.android", serial, &[("alias", aliases.get(serial).cloned().unwrap_or_default()), ("link", link.into())]));
                }
            }
        }
    }
    out
}

/// Probed every 30 s: the tailnet and KDE Connect. Also returns tailnet peers worth knocking on.
pub fn slow() -> (Vec<Cap>, Vec<String>) {
    let mut out = Vec::new();
    let mut found = Vec::new();
    if let Some(v) = tailscale() {
        let me = &v["Self"];
        out.push(cap("tailnet", "self", &[
            ("ip", me["TailscaleIPs"][0].as_str().unwrap_or("").to_string()),
            ("host", me["HostName"].as_str().unwrap_or("").to_string()),
            ("dns", me["DNSName"].as_str().unwrap_or("").trim_end_matches('.').to_string()),
            ("exit_node_offer", if me["ExitNodeOption"] == true { "yes".into() } else { String::new() }),
        ]));
        if let Some(peers) = v["Peer"].as_object() {
            for p in peers.values() {
                let os = p["OS"].as_str().unwrap_or("");
                if p["Online"] == true && (os == "linux" || os == "android") {
                    if let Some(ip) = p["TailscaleIPs"][0].as_str() {
                        found.push(ip.to_string());
                    }
                }
            }
        }
    }
    if let Ok(o) = Command::new("kdeconnect-cli").args(["-a", "--id-name-only"]).output() {
        for l in String::from_utf8_lossy(&o.stdout).lines() {
            if let Some((id, name)) = l.trim().split_once(' ') {
                out.push(cap("kdeconnect", id, &[("device", name.to_string())]));
            }
        }
    }
    (out, found)
}

fn tailscale() -> Option<serde_json::Value> {
    let o = Command::new("tailscale").args(["status", "--json"]).output().ok()?;
    serde_json::from_slice(&o.stdout).ok()
}

fn parse_nvidia_smi_stat(stdout: &str, fallback_pci: &str, fallback_uuid: &str) -> Option<serde_json::Value> {
    use serde_json::json;
    let line = stdout.lines().find(|l| !l.trim().is_empty())?;
    let v: Vec<String> = line.split(',').map(clean_smi_field).collect();
    let opt = |i: usize| v.get(i).filter(|s| !s.is_empty()).cloned();
    let pci_bus = opt(6)
        .and_then(|s| normalize_pci_bus(&s))
        .or_else(|| if !fallback_pci.is_empty() { Some(fallback_pci.to_string()) } else { None });
    let uuid = opt(5).or_else(|| if !fallback_uuid.is_empty() { Some(fallback_uuid.to_string()) } else { None });
    Some(json!({
        "backend": "nvidia-smi",
        "pci_bus": pci_bus,
        "uuid": uuid,
        "util_pct": opt(0),
        "vram_used_mb": opt(1),
        "vram_total_mb": opt(2),
        "temp_c": opt(3),
        "power_w": opt(4),
    }))
}

fn stat_gpu_sysfs(sys_pci: &Path, cap: &Cap) -> Option<serde_json::Value> {
    use serde_json::json;
    let pci_bus = cap.attrs.get("pci_bus").map(|s| s.as_str()).unwrap_or("");
    if pci_bus.is_empty() {
        return None;
    }
    let dev_path = sys_pci.join(pci_bus);
    if !dev_path.exists() {
        return None;
    }
    let util_pct = {
        let s = rd_path(&dev_path.join("gpu_busy_percent"));
        if s.is_empty() { None } else { Some(s) }
    };
    let vram_used_mb = rd_path(&dev_path.join("mem_info_vram_used"))
        .parse::<u64>()
        .ok()
        .map(|b| (b / (1024 * 1024)).to_string());
    let vram_total_mb = rd_path(&dev_path.join("mem_info_vram_total"))
        .parse::<u64>()
        .ok()
        .map(|b| (b / (1024 * 1024)).to_string());
    let temp_c = dirs_path(&dev_path.join("hwmon")).into_iter().find_map(|h| {
        rd_path(&dev_path.join("hwmon").join(h).join("temp1_input"))
            .parse::<i64>()
            .ok()
            .map(|mc| (mc / 1000).to_string())
    });
    Some(json!({
        "backend": "sysfs",
        "pci_bus": pci_bus,
        "vendor": cap.attrs.get("vendor"),
        "driver": cap.attrs.get("driver"),
        "usable": cap.attrs.get("usable"),
        "util_pct": util_pct,
        "vram_used_mb": vram_used_mb,
        "vram_total_mb": vram_total_mb,
        "temp_c": temp_c,
    }))
}

/// Live numbers for a capability, read on demand (never part of the inventory).
pub fn stat(cap: &Cap) -> Option<serde_json::Value> {
    use serde_json::json;
    match cap.kind.as_str() {
        "mem" => {
            let mi = rd("/proc/meminfo");
            let g = |k: &str| mi.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
            Some(json!({"total_mb": g("MemTotal:") / 1024, "available_mb": g("MemAvailable:") / 1024, "swap_free_mb": g("SwapFree:") / 1024}))
        }
        "cpu" => {
            let la = rd("/proc/loadavg");
            let v: Vec<&str> = la.split_whitespace().collect();
            Some(json!({"load1": v.first(), "load5": v.get(1), "load15": v.get(2)}))
        }
        "battery" => {
            let b = format!("/sys/class/power_supply/{}", cap.name);
            Some(json!({"percent": rd(&format!("{b}/capacity")), "status": rd(&format!("{b}/status"))}))
        }
        "tailnet" => {
            let v = tailscale()?;
            let peers: Vec<serde_json::Value> = v["Peer"].as_object()?.values().map(|p| json!({"host": p["HostName"], "os": p["OS"], "ip": p["TailscaleIPs"][0], "online": p["Online"], "exit_node": p["ExitNode"], "relay": p["Relay"], "direct": p["CurAddr"]})).collect();
            Some(json!({"backend": v["BackendState"], "peers": peers}))
        }
        "gpu" => {
            let vendor = cap.attrs.get("vendor").map(|s| s.as_str()).unwrap_or("");
            if vendor == "nvidia" {
                let pci_bus = cap.attrs.get("pci_bus").map(|s| s.as_str()).unwrap_or("");
                let uuid = cap.attrs.get("uuid").map(|s| s.as_str()).unwrap_or("");
                let nv_idx = cap.attrs.get("nv_index").map(|s| s.as_str()).unwrap_or("");
                let target = if !uuid.is_empty() {
                    uuid
                } else if !pci_bus.is_empty() {
                    pci_bus
                } else if !nv_idx.is_empty() {
                    nv_idx
                } else {
                    cap.name.as_str()
                };
                let mut cmd = Command::new("nvidia-smi");
                if !target.is_empty() {
                    cmd.args(["-i", target]);
                }
                let o = cmd
                    .args([
                        "--query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,uuid,pci.bus_id",
                        "--format=csv,noheader,nounits",
                    ])
                    .output()
                    .ok()?;
                if !o.status.success() {
                    return None;
                }
                parse_nvidia_smi_stat(&String::from_utf8_lossy(&o.stdout), pci_bus, uuid)
            } else {
                stat_gpu_sysfs(Path::new("/sys/bus/pci/devices"), cap)
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_env(label: &str) -> (PathBuf, GpuProbeEnv) {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("n4ware-gpu-test-{}-{}-{}", std::process::id(), label, id));
        let _ = fs::remove_dir_all(&root);
        let env = GpuProbeEnv {
            sys_pci: root.join("sys/bus/pci/devices"),
            sys_drm: root.join("sys/class/drm"),
            proc_nvidia: root.join("proc/driver/nvidia/gpus"),
            dev_dir: root.join("dev"),
        };
        fs::create_dir_all(&env.sys_pci).unwrap();
        fs::create_dir_all(&env.sys_drm).unwrap();
        fs::create_dir_all(&env.proc_nvidia).unwrap();
        fs::create_dir_all(env.dev_dir.join("dri")).unwrap();
        (root, env)
    }

    fn write_f(p: &Path, content: &str) {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn add_pci(env: &GpuProbeEnv, bdf: &str, class: &str, vendor: &str, device: &str, driver: Option<&str>) {
        let d = env.sys_pci.join(bdf);
        write_f(&d.join("class"), &format!("{class}\n"));
        write_f(&d.join("vendor"), &format!("{vendor}\n"));
        write_f(&d.join("device"), &format!("{device}\n"));
        if let Some(drv) = driver {
            write_f(&d.join("uevent"), &format!("DRIVER={drv}\nPCI_SLOT_NAME={bdf}\n"));
        } else {
            write_f(&d.join("uevent"), &format!("PCI_SLOT_NAME={bdf}\n"));
        }
    }

    fn add_drm_pci(env: &GpuProbeEnv, drm_name: &str, bdf: &str, vendor: &str, device: &str, driver: &str, create_dev: bool) {
        let d = env.sys_drm.join(drm_name).join("device");
        write_f(&d.join("vendor"), &format!("{vendor}\n"));
        write_f(&d.join("device"), &format!("{device}\n"));
        write_f(&d.join("uevent"), &format!("DRIVER={driver}\nPCI_SLOT_NAME={bdf}\n"));
        if create_dev {
            write_f(&env.dev_dir.join("dri").join(drm_name), "");
        }
    }

    #[test]
    fn test_gpu_node_headless_3d_controller_gtx1050ti() {
        let (root, env) = temp_env("gpu-node");
        // Intel HD 630 iGPU (VGA, DRM card1 + renderD128)
        add_pci(&env, "0000:00:02.0", "0x030000", "0x8086", "0x591b", Some("i915"));
        add_drm_pci(&env, "card1", "0000:00:02.0", "0x8086", "0x591b", "i915", true);
        add_drm_pci(&env, "renderD128", "0000:00:02.0", "0x8086", "0x591b", "i915", true);
        // NVIDIA GTX 1050 Ti Mobile (3D controller 0x030200, NO DRM card* entry!)
        add_pci(&env, "0000:01:00.0", "0x030200", "0x10de", "0x1c8c", Some("nvidia"));
        write_f(
            &env.proc_nvidia.join("0000:01:00.0/information"),
            "Model: \t\t NVIDIA GeForce GTX 1050 Ti\nGPU UUID: \t GPU-gpu-node-1050ti\nBus Location: \t 0000:01:00.0\nDevice Minor: \t 0\nGPU Excluded:\t No\n",
        );
        write_f(&env.dev_dir.join("nvidia0"), "");
        write_f(&env.dev_dir.join("nvidiactl"), "");

        let smi = parse_nvidia_smi_csv("0, 00000000:01:00.0, GPU-gpu-node-1050ti, NVIDIA GeForce GTX 1050 Ti, 4096, 580.196.07, 6.1\n");
        let caps = discover_gpus(&env, &smi);

        assert_eq!(caps.len(), 2, "expected dGPU + iGPU without duplicates: {caps:?}");

        // dGPU must be ordered first
        let dgpu = &caps[0];
        assert_eq!(dgpu.name, "0000:01:00.0");
        assert_eq!(dgpu.attrs.get("vendor").map(String::as_str), Some("nvidia"));
        assert_eq!(dgpu.attrs.get("role").map(String::as_str), Some("dgpu"));
        assert_eq!(dgpu.attrs.get("pci").map(String::as_str), Some("0x10de:0x1c8c"));
        assert_eq!(dgpu.attrs.get("pci_class").map(String::as_str), Some("3d"));
        assert_eq!(dgpu.attrs.get("uuid").map(String::as_str), Some("GPU-gpu-node-1050ti"));
        assert_eq!(dgpu.attrs.get("vram_mb").map(String::as_str), Some("4096"));
        assert_eq!(dgpu.attrs.get("compute_cap").map(String::as_str), Some("6.1"));
        assert_eq!(dgpu.attrs.get("driver_version").map(String::as_str), Some("580.196.07"));
        assert_eq!(dgpu.attrs.get("observed").map(String::as_str), Some("yes"));
        assert_eq!(dgpu.attrs.get("usable").map(String::as_str), Some("yes"));
        assert_eq!(dgpu.attrs.get("verified").map(String::as_str), Some("no"));
        assert_eq!(dgpu.attrs.get("status").map(String::as_str), Some("usable"));
        assert_eq!(dgpu.attrs.get("telemetry").map(String::as_str), Some("nvidia-smi"));

        let igpu = &caps[1];
        assert_eq!(igpu.name, "0000:00:02.0");
        assert_eq!(igpu.attrs.get("vendor").map(String::as_str), Some("intel"));
        assert_eq!(igpu.attrs.get("role").map(String::as_str), Some("igpu"));
        assert_eq!(igpu.attrs.get("drm_card").map(String::as_str), Some("card1"));
        assert_eq!(igpu.attrs.get("drm_render").map(String::as_str), Some("renderD128"));
        assert_eq!(igpu.attrs.get("usable").map(String::as_str), Some("yes"));
        assert_eq!(igpu.attrs.get("verified").map(String::as_str), Some("no"));

        // Selector disambiguation checks
        let sel_dgpu = crate::parse_sel("gpu:dgpu@gpu-node");
        assert!(crate::sel_match(&sel_dgpu, "gpu-node", dgpu));
        assert!(!crate::sel_match(&sel_dgpu, "gpu-node", igpu));

        let sel_pci = crate::parse_sel("gpu:0000:01:00.0@gpu-node");
        assert!(crate::sel_match(&sel_pci, "gpu-node", dgpu));
        assert!(!crate::sel_match(&sel_pci, "gpu-node", igpu));

        let sel_uuid = crate::parse_sel("gpu:GPU-gpu-node-1050ti@gpu-node");
        assert!(crate::sel_match(&sel_uuid, "gpu-node", dgpu));
        assert!(!crate::sel_match(&sel_uuid, "gpu-node", igpu));

        let sel_igpu = crate::parse_sel("gpu:igpu@gpu-node");
        assert!(!crate::sel_match(&sel_igpu, "gpu-node", dgpu));
        assert!(crate::sel_match(&sel_igpu, "gpu-node", igpu));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_server_node_gtx950m_optimus_sm50_no_duplicates() {
        let (root, env) = temp_env("server-node");
        add_pci(&env, "0000:00:02.0", "0x030000", "0x8086", "0x1616", Some("i915"));
        add_drm_pci(&env, "card1", "0000:00:02.0", "0x8086", "0x1616", "i915", true);
        add_drm_pci(&env, "renderD128", "0000:00:02.0", "0x8086", "0x1616", "i915", true);

        add_pci(&env, "0000:01:00.0", "0x030200", "0x10de", "0x139a", Some("nvidia"));
        add_drm_pci(&env, "card0", "0000:01:00.0", "0x10de", "0x139a", "nvidia", true);
        add_drm_pci(&env, "renderD129", "0000:01:00.0", "0x10de", "0x139a", "nvidia", true);
        write_f(
            &env.proc_nvidia.join("0000:01:00.0/information"),
            "Model: NVIDIA GeForce GTX 950M\nGPU UUID: GPU-server-node-950m\nDevice Minor: 0\nGPU Excluded: No\n",
        );
        write_f(&env.dev_dir.join("nvidia0"), "");

        let smi = parse_nvidia_smi_csv("0, 00000000:01:00.0, GPU-server-node-950m, NVIDIA GeForce GTX 950M, 2048, 580.196.07, 5.0\n");
        let caps = discover_gpus(&env, &smi);

        assert_eq!(caps.len(), 2, "card0 + renderD129 + pci + proc + smi must collapse to one dGPU");
        let dgpu = &caps[0];
        assert_eq!(dgpu.name, "0000:01:00.0");
        assert_eq!(dgpu.attrs.get("drm_card").map(String::as_str), Some("card0"));
        assert_eq!(dgpu.attrs.get("drm_render").map(String::as_str), Some("renderD129"));
        assert_eq!(dgpu.attrs.get("compute_cap").map(String::as_str), Some("5.0"));
        assert_eq!(dgpu.attrs.get("vram_mb").map(String::as_str), Some("2048"));
        assert_eq!(dgpu.attrs.get("role").map(String::as_str), Some("dgpu"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_console_node_amd_1002_9923_and_sysfs_stat() {
        let (root, env) = temp_env("console-node");
        add_pci(&env, "0000:00:01.0", "0x030000", "0x1002", "0x9923", Some("amdgpu"));
        write_f(&env.sys_pci.join("0000:00:01.0/mem_info_vram_total"), "2147483648\n");
        write_f(&env.sys_pci.join("0000:00:01.0/mem_info_vram_used"), "536870912\n");
        write_f(&env.sys_pci.join("0000:00:01.0/gpu_busy_percent"), "15\n");
        write_f(&env.sys_pci.join("0000:00:01.0/hwmon/hwmon0/temp1_input"), "48000\n");
        add_drm_pci(&env, "card0", "0000:00:01.0", "0x1002", "0x9923", "amdgpu", true);
        add_drm_pci(&env, "renderD128", "0000:00:01.0", "0x1002", "0x9923", "amdgpu", true);

        let caps = discover_gpus(&env, &[]);
        assert_eq!(caps.len(), 1);
        let gpu = &caps[0];
        assert_eq!(gpu.name, "0000:00:01.0");
        assert_eq!(gpu.attrs.get("vendor").map(String::as_str), Some("amd"));
        assert_eq!(gpu.attrs.get("role").map(String::as_str), Some("igpu"));
        assert_eq!(gpu.attrs.get("pci").map(String::as_str), Some("0x1002:0x9923"));
        assert_eq!(gpu.attrs.get("vram_mb").map(String::as_str), Some("2048"));
        assert_eq!(gpu.attrs.get("observed").map(String::as_str), Some("yes"));
        assert_eq!(gpu.attrs.get("usable").map(String::as_str), Some("yes"));
        assert_eq!(gpu.attrs.get("verified").map(String::as_str), Some("no"));
        assert_eq!(gpu.attrs.get("telemetry").map(String::as_str), Some("sysfs"));

        let st = stat_gpu_sysfs(&env.sys_pci, gpu).expect("amd sysfs stat");
        assert_eq!(st["backend"], "sysfs");
        assert_eq!(st["util_pct"], "15");
        assert_eq!(st["vram_used_mb"], "512");
        assert_eq!(st["vram_total_mb"], "2048");
        assert_eq!(st["temp_c"], "48");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_multi_nvidia_cards_reconciliation_no_clobber() {
        let (root, env) = temp_env("multi-nv");
        add_pci(&env, "0000:00:02.0", "0x030000", "0x8086", "0x46a3", Some("i915"));
        add_drm_pci(&env, "card0", "0000:00:02.0", "0x8086", "0x46a3", "i915", true);

        add_pci(&env, "0000:01:00.0", "0x030000", "0x10de", "0x2820", Some("nvidia"));
        add_drm_pci(&env, "card1", "0000:01:00.0", "0x10de", "0x2820", "nvidia", true);
        add_pci(&env, "0000:02:00.0", "0x030200", "0x10de", "0x1c8c", Some("nvidia"));
        write_f(&env.dev_dir.join("nvidia0"), "");
        write_f(&env.dev_dir.join("nvidia1"), "");

        let smi = parse_nvidia_smi_csv(
            "0, 00000000:01:00.0, GPU-aaa, NVIDIA GeForce RTX 4070 Laptop GPU, 8188, 620.85.02, 8.9\n\
             1, 00000000:02:00.0, GPU-bbb, NVIDIA GeForce GTX 1050 Ti, 4096, 620.85.02, 6.1\n",
        );
        let caps = discover_gpus(&env, &smi);
        assert_eq!(caps.len(), 3);
        assert_eq!(caps[0].name, "0000:01:00.0");
        assert_eq!(caps[0].attrs.get("uuid").map(String::as_str), Some("GPU-aaa"));
        assert_eq!(caps[0].attrs.get("vram_mb").map(String::as_str), Some("8188"));
        assert_eq!(caps[0].attrs.get("compute_cap").map(String::as_str), Some("8.9"));

        assert_eq!(caps[1].name, "0000:02:00.0");
        assert_eq!(caps[1].attrs.get("uuid").map(String::as_str), Some("GPU-bbb"));
        assert_eq!(caps[1].attrs.get("vram_mb").map(String::as_str), Some("4096"));
        assert_eq!(caps[1].attrs.get("compute_cap").map(String::as_str), Some("6.1"));
        assert_eq!(caps[1].attrs.get("pci_class").map(String::as_str), Some("3d"));

        assert_eq!(caps[2].name, "0000:00:02.0");
        assert_eq!(caps[2].attrs.get("role").map(String::as_str), Some("igpu"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_observed_vs_usable_vfio_and_ignores_intel_gna() {
        let (root, env) = temp_env("observed-vfio");
        // Intel GNA (class 0x048000 multimedia controller) must NOT be enumerated as GPU
        add_pci(&env, "0000:00:08.0", "0x048000", "0x8086", "0x464f", Some("intel_gna"));
        // Discrete GPU bound to vfio-pci (observed, NOT usable)
        add_pci(&env, "0000:03:00.0", "0x030200", "0x10de", "0x1c8c", Some("vfio-pci"));

        let caps = discover_gpus(&env, &[]);
        assert_eq!(caps.len(), 1);
        let g = &caps[0];
        assert_eq!(g.name, "0000:03:00.0");
        assert_eq!(g.attrs.get("observed").map(String::as_str), Some("yes"));
        assert_eq!(g.attrs.get("usable").map(String::as_str), Some("no"));
        assert_eq!(g.attrs.get("verified").map(String::as_str), Some("no"));
        assert_eq!(g.attrs.get("status").map(String::as_str), Some("observed"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_non_pci_platform_drm_tv_box_dedup_and_no_empty_pci() {
        let (root, env) = temp_env("tv-box");
        let plat = root.join("sys/devices/platform/mali");
        write_f(&plat.join("uevent"), "DRIVER=panfrost\n");
        fs::create_dir_all(env.sys_drm.join("card0")).unwrap();
        fs::create_dir_all(env.sys_drm.join("renderD128")).unwrap();
        std::os::unix::fs::symlink(&plat, env.sys_drm.join("card0/device")).unwrap();
        std::os::unix::fs::symlink(&plat, env.sys_drm.join("renderD128/device")).unwrap();
        write_f(&env.dev_dir.join("dri/card0"), "");
        write_f(&env.dev_dir.join("dri/renderD128"), "");

        let caps = discover_gpus(&env, &[]);
        assert_eq!(caps.len(), 1, "platform card0 + renderD128 must merge");
        let g = &caps[0];
        assert_eq!(g.name, "card0");
        assert_eq!(g.attrs.get("vendor").map(String::as_str), Some("other"));
        assert!(!g.attrs.contains_key("pci"), "non-PCI device must not emit empty pci=:");
        assert_eq!(g.attrs.get("drm_card").map(String::as_str), Some("card0"));
        assert_eq!(g.attrs.get("drm_render").map(String::as_str), Some("renderD128"));
        assert_eq!(g.attrs.get("usable").map(String::as_str), Some("yes"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_pci_bus_normalization_and_smi_stat_parsing() {
        assert_eq!(normalize_pci_bus("00000000:01:00.0").as_deref(), Some("0000:01:00.0"));
        assert_eq!(normalize_pci_bus("0000:0A:00.0").as_deref(), Some("0000:0a:00.0"));
        assert_eq!(normalize_pci_bus("0001:02:03.4").as_deref(), Some("0001:02:03.4"));
        assert_eq!(normalize_pci_bus("not-a-pci-id"), None);

        let st = parse_nvidia_smi_stat(
            "12, 63, 4096, 44, [N/A], GPU-gpu-node-1050ti, 00000000:01:00.0\n",
            "0000:01:00.0",
            "",
        )
        .unwrap();
        assert_eq!(st["backend"], "nvidia-smi");
        assert_eq!(st["pci_bus"], "0000:01:00.0");
        assert_eq!(st["uuid"], "GPU-gpu-node-1050ti");
        assert_eq!(st["util_pct"], "12");
        assert_eq!(st["vram_used_mb"], "63");
        assert_eq!(st["vram_total_mb"], "4096");
        assert_eq!(st["temp_c"], "44");
        assert!(st["power_w"].is_null());
    }

    #[test]
    fn test_nvidia_smi_only_and_excluded_gpu_handling() {
        let (root, env) = temp_env("smi-only-excl");
        // Restricted sysfs (empty /sys/bus/pci/devices): nvidia-smi still discovers the GPU
        let smi = parse_nvidia_smi_csv("0, 00000000:01:00.0, GPU-fallback-uuid, NVIDIA GeForce GTX 1050 Ti, 4096, 580.196.07, 6.1\n");
        let caps = discover_gpus(&env, &smi);
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].name, "0000:01:00.0");
        assert_eq!(caps[0].attrs.get("uuid").map(String::as_str), Some("GPU-fallback-uuid"));
        assert_eq!(caps[0].attrs.get("usable").map(String::as_str), Some("yes"));
        assert_eq!(caps[0].attrs.get("verified").map(String::as_str), Some("no"));

        // Excluded GPU via /proc/driver/nvidia/gpus must be observed=yes, usable=no
        write_f(
            &env.proc_nvidia.join("0000:01:00.0/information"),
            "Model: NVIDIA GeForce GTX 1050 Ti\nGPU UUID: GPU-fallback-uuid\nDevice Minor: 0\nGPU Excluded: Yes\n",
        );
        let caps_excl = discover_gpus(&env, &[]);
        assert_eq!(caps_excl.len(), 1);
        assert_eq!(caps_excl[0].attrs.get("observed").map(String::as_str), Some("yes"));
        assert_eq!(caps_excl[0].attrs.get("usable").map(String::as_str), Some("no"));
        assert_eq!(caps_excl[0].attrs.get("status").map(String::as_str), Some("observed"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_console_node_observed_only_when_no_dri_node() {
        let (root, env) = temp_env("console-node-obs");
        add_pci(&env, "0000:00:01.0", "0x030000", "0x1002", "0x9923", None);
        let caps = discover_gpus(&env, &[]);
        assert_eq!(caps.len(), 1);
        assert_eq!(caps[0].name, "0000:00:01.0");
        assert_eq!(caps[0].attrs.get("vendor").map(String::as_str), Some("amd"));
        assert_eq!(caps[0].attrs.get("pci").map(String::as_str), Some("0x1002:0x9923"));
        assert_eq!(caps[0].attrs.get("observed").map(String::as_str), Some("yes"));
        assert_eq!(caps[0].attrs.get("usable").map(String::as_str), Some("no"));
        assert_eq!(caps[0].attrs.get("verified").map(String::as_str), Some("no"));
        assert_eq!(caps[0].attrs.get("status").map(String::as_str), Some("observed"));

        let _ = fs::remove_dir_all(&root);
    }
}
