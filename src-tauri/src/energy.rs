//! Energy log: integrates the PC's power draw over time into per-hour and per-day buckets,
//! and splits it between process categories.
//!
//! What is measured: GPU board power (NVML) and CPU package power (RAPL via PawnIO).
//! What is estimated: the CPU when PawnIO is unavailable, and the rest of the PC
//! (board, RAM, disks, fans) as a fixed wattage. Everything is converted to wall power
//! with the PSU efficiency, plus the monitor if configured.
//!
//! Stored in energy.json next to the settings. Every hour is kept (about 1 MB per year).
//!
//! The energy of each app per hour goes to one file per month in the same folder
//! (apps-YYYY-MM.json), so energy.json keeps its fields. Only the current month's file is
//! written; within a run, a month that went by is never written again (after a restart,
//! the first hour that gets app energy opens its own month's file, whatever month that is).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, Timelike};
use serde::{Deserialize, Serialize};

/// Category id for energy no app caused: idle CPU/GPU, board, RAM, disks, fans, monitor.
pub const BASE: &str = "__base";

#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Bucket {
    /// Wall energy in Wh, and its split (also at the wall).
    pub wh: f64,
    pub cpu: f64,
    pub gpu: f64,
    pub rest: f64,
    /// Seconds the PC was measured in this bucket.
    pub secs: f64,
}

/// Energy one app caused, at the wall: its part of the CPU and of the GPU energy.
#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug, PartialEq)]
#[serde(default)]
pub struct AppEnergy {
    pub wh: f64,
    pub cpu: f64,
    pub gpu: f64,
}

/// hour ("YYYY-MM-DD HH", the same key as `hours`) -> app -> energy at the wall.
type AppHours = BTreeMap<String, BTreeMap<String, AppEnergy>>;

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Store {
    days: BTreeMap<String, Bucket>,
    hours: BTreeMap<String, Bucket>,
    /// day -> category id -> Wh at the wall.
    categories: BTreeMap<String, BTreeMap<String, f64>>,
}

#[derive(Serialize, Clone, Copy, Default)]
#[serde(rename_all = "camelCase")]
pub struct Power {
    pub cpu: f32,
    pub cpu_measured: bool,
    pub gpu: f32,
    pub rest: f32,
    pub monitor: f32,
    /// Estimated draw at the wall socket.
    pub wall: f32,
}

/// How much of the CPU and GPU load a category (or an app) had (percent of the whole machine).
pub struct Share {
    pub id: String,
    pub cpu: f32,
    pub gpu: f32,
}

pub struct Energy {
    path: PathBuf,
    store: Store,
    apps: AppLog,
    /// Each app's load at the last process scan; energy is split by it until the next scan.
    app_loads: Vec<Share>,
    last: Option<Instant>,
    saved: Instant,
}

impl Energy {
    pub fn load(path: PathBuf) -> Self {
        let store = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let apps = AppLog::new(path.parent().map(Path::to_path_buf).unwrap_or_default());
        Self { path, store, apps, app_loads: Vec::new(), last: None, saved: Instant::now() }
    }

    /// Sets each app's load, from a process scan (see `app_loads`).
    pub fn set_app_loads(&mut self, loads: Vec<Share>) {
        self.app_loads = loads;
    }

    /// Adds the energy used since the previous call at the current power draw.
    /// `shares` are the categories' loads; the apps' loads are the last ones set.
    pub fn add(&mut self, p: &Power, eff: f64, shares: &[Share]) {
        self.add_at(p, eff, shares, Instant::now(), Local::now());
    }

    fn add_at(&mut self, p: &Power, eff: f64, shares: &[Share], now: Instant, t: DateTime<Local>) {
        let Some(prev) = self.last.replace(now) else { return };
        // A long gap means the PC slept or the app was suspended: don't count it.
        let secs = now.duration_since(prev).as_secs_f64();
        if secs > 15.0 {
            return;
        }
        let h = secs / 3600.0;
        let eff = eff.clamp(0.5, 1.0);
        let add = |b: &mut Bucket| {
            b.cpu += p.cpu as f64 / eff * h;
            b.gpu += p.gpu as f64 / eff * h;
            b.rest += (p.rest as f64 / eff + p.monitor as f64) * h;
            b.wh += p.wall as f64 * h;
            b.secs += secs;
        };
        let day = t.format("%Y-%m-%d").to_string();
        let hour = format!("{day} {:02}", t.hour());
        add(self.store.days.entry(day.clone()).or_default());
        add(self.store.hours.entry(hour.clone()).or_default());

        // CPU energy goes to categories by their share of CPU load, GPU energy by GPU load.
        // Whatever no app claims (idle, the rest of the PC, the monitor) is the base.
        let cats = self.store.categories.entry(day).or_default();
        let total_cpu: f32 = shares.iter().map(|s| s.cpu).sum();
        let total_gpu: f32 = shares.iter().map(|s| s.gpu).sum();
        let mut claimed = 0.0;
        for s in shares {
            let (cpu, gpu) = part(p, eff, h, s, total_cpu, total_gpu);
            let wh = cpu + gpu;
            if wh > 0.0 {
                *cats.entry(s.id.clone()).or_default() += wh;
                claimed += wh;
            }
        }
        *cats.entry(BASE.into()).or_default() += (p.wall as f64 * h - claimed).max(0.0);

        // The same split per app, into the hour of the month's file.
        let total_cpu: f32 = self.app_loads.iter().map(|s| s.cpu).sum();
        let total_gpu: f32 = self.app_loads.iter().map(|s| s.gpu).sum();
        let parts: Vec<(&str, f64, f64)> = self
            .app_loads
            .iter()
            .map(|s| {
                let (cpu, gpu) = part(p, eff, h, s, total_cpu, total_gpu);
                (s.id.as_str(), cpu, gpu)
            })
            .filter(|(_, cpu, gpu)| cpu + gpu > 0.0)
            .collect();
        if !parts.is_empty() {
            if let Some(apps) = self.apps.hour(&hour) {
                for (id, cpu, gpu) in parts {
                    let e = apps.entry(id.to_string()).or_default();
                    e.cpu += cpu;
                    e.gpu += gpu;
                    e.wh += cpu + gpu;
                }
            }
        }

        if self.saved.elapsed().as_secs() >= 30 {
            self.save();
        }
    }

    pub fn save(&mut self) {
        if let Ok(s) = serde_json::to_string(&self.store) {
            // Write then rename, so a crash mid-write never loses the history.
            let tmp = self.path.with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
        self.apps.save();
        self.saved = Instant::now();
    }

    pub fn days(&self) -> Vec<(String, Bucket)> {
        self.store.days.iter().rev().take(400).map(|(k, v)| (k.clone(), *v)).collect()
    }

    pub fn hours(&self) -> Vec<(String, Bucket)> {
        self.store.hours.iter().rev().take(48).map(|(k, v)| (k.clone(), *v)).collect()
    }

    /// Category totals (Wh) for days starting with `prefix` ("2026-11" for a month, "2026-11-10" for a day).
    pub fn categories(&self, prefix: &str) -> BTreeMap<String, f64> {
        let mut out = BTreeMap::new();
        for (_, cats) in self.store.categories.iter().filter(|(d, _)| d.starts_with(prefix)) {
            for (id, wh) in cats {
                *out.entry(id.clone()).or_insert(0.0) += wh;
            }
        }
        out
    }

    /// Writes three CSVs (per day, per hour, per category and day) and returns their folder.
    /// `price` is R$/kWh; `names` maps category ids to display names.
    pub fn export_csv(&self, dir: &Path, price: f64, names: &BTreeMap<String, String>) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        let n = |v: f64, d: usize| format!("{v:.d$}").replace('.', ",");
        // Semicolons and decimal commas: what Excel expects in pt-BR.
        let mut days = String::from("\u{feff}data;kwh;reais;cpu_kwh;gpu_kwh;resto_kwh;horas_medidas\n");
        for (d, b) in &self.store.days {
            let _ = writeln!(days, "{d};{};{};{};{};{};{}", n(b.wh / 1000.0, 4), n(b.wh / 1000.0 * price, 2), n(b.cpu / 1000.0, 4), n(b.gpu / 1000.0, 4), n(b.rest / 1000.0, 4), n(b.secs / 3600.0, 2));
        }
        let mut hours = String::from("\u{feff}data;hora;wh;reais;cpu_wh;gpu_wh;resto_wh;minutos_medidos\n");
        for (k, b) in &self.store.hours {
            let (d, h) = k.split_once(' ').unwrap_or((k, ""));
            let _ = writeln!(hours, "{d};{h};{};{};{};{};{};{}", n(b.wh, 1), n(b.wh / 1000.0 * price, 3), n(b.cpu, 1), n(b.gpu, 1), n(b.rest, 1), n(b.secs / 60.0, 1));
        }
        let mut cats = String::from("\u{feff}data;categoria;kwh;reais\n");
        for (d, m) in &self.store.categories {
            for (id, wh) in m {
                let name = names.get(id).cloned().unwrap_or_else(|| id.clone());
                let _ = writeln!(cats, "{d};{name};{};{}", n(wh / 1000.0, 4), n(wh / 1000.0 * price, 2));
            }
        }
        std::fs::write(dir.join("consumo-por-dia.csv"), days)?;
        std::fs::write(dir.join("consumo-por-hora.csv"), hours)?;
        std::fs::write(dir.join("consumo-por-categoria.csv"), cats)?;
        Ok(dir.to_path_buf())
    }
}

/// One share's part of this interval's CPU and GPU energy at the wall, in Wh:
/// the CPU power times its part of the total CPU load, the same for the GPU.
fn part(p: &Power, eff: f64, h: f64, s: &Share, total_cpu: f32, total_gpu: f32) -> (f64, f64) {
    let cpu = if total_cpu > 0.5 { (p.cpu * s.cpu / total_cpu) as f64 / eff * h } else { 0.0 };
    let gpu = if total_gpu > 0.5 { (p.gpu * s.gpu / total_gpu) as f64 / eff * h } else { 0.0 };
    (cpu, gpu)
}

/// Each app's load from a process scan, grouped like the "by app" view: by process name
/// without ".exe", ignoring case. `procs` are (process name, CPU %, GPU %) of the whole
/// machine. An app's GPU load is capped at 100%, like a category's.
pub fn app_loads<S: AsRef<str>>(procs: impl IntoIterator<Item = (S, f32, f32)>) -> Vec<Share> {
    let mut by_app: BTreeMap<String, (f32, f32)> = BTreeMap::new();
    for (name, cpu, gpu) in procs {
        let a = by_app.entry(name.as_ref().trim_end_matches(".exe").to_lowercase()).or_default();
        a.0 += cpu;
        a.1 += gpu;
    }
    by_app.into_iter().map(|(id, (cpu, gpu))| Share { id, cpu, gpu: gpu.min(100.0) }).collect()
}

/// The energy of each app per hour (`AppHours`), one file per month: apps-YYYY-MM.json.
/// Only the current month is kept in memory and written.
struct AppLog {
    dir: PathBuf,
    /// The month being kept ("YYYY-MM"), once the first app energy came in.
    month: Option<String>,
    hours: AppHours,
    /// False when the month's file exists but could not be read: it is left alone.
    writable: bool,
    /// Changed since the file was last written.
    dirty: bool,
}

impl AppLog {
    fn new(dir: PathBuf) -> Self {
        Self { dir, month: None, hours: BTreeMap::new(), writable: false, dirty: false }
    }

    fn path(&self, month: &str) -> PathBuf {
        self.dir.join(format!("apps-{month}.json"))
    }

    /// The apps of `hour`, opening its month's file when that month starts. None when the
    /// hour is in a month that already went by (the clock went back), or in a month whose
    /// file could not be read: neither is written.
    fn hour(&mut self, hour: &str) -> Option<&mut BTreeMap<String, AppEnergy>> {
        let month = hour.get(..7)?;
        match self.month.as_deref() {
            Some(m) if m == month => {}
            Some(m) if month < m => return None,
            _ => self.open(month),
        }
        if !self.writable {
            return None;
        }
        self.dirty = true;
        Some(self.hours.entry(hour.to_string()).or_default())
    }

    /// Starts keeping `month`, with what its file already holds. The month that was kept
    /// before is dropped as it is: it is not written again.
    fn open(&mut self, month: &str) {
        let path = self.path(month);
        self.hours.clear();
        self.dirty = false;
        self.writable = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<AppHours>(&bytes) {
                Ok(hours) => {
                    self.hours = hours;
                    true
                }
                // Unreadable: keep it under another name and start the month empty.
                Err(_) => set_aside(&path),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            // It is there but could not be read (no permission, locked): don't touch it.
            Err(_) => false,
        };
        self.month = Some(month.to_string());
    }

    fn save(&mut self) {
        let Some(month) = &self.month else { return };
        if !self.writable || !self.dirty {
            return;
        }
        let Ok(s) = serde_json::to_string(&self.hours) else { return };
        // Write then rename, like energy.json.
        let path = self.path(month);
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, s).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
            self.dirty = false;
        }
    }
}

/// Renames an unreadable file to "<name>.unreadable-<unix seconds>". False when that fails,
/// or when that name is taken (a rename would replace it).
fn set_aside(path: &Path) -> bool {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let aside = path.with_extension(format!("json.unreadable-{secs}"));
    match std::fs::symlink_metadata(&aside) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::rename(path, &aside).is_ok(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_energy_between_categories_and_base() {
        let dir = std::env::temp_dir().join(format!("kmon-energy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut e = Energy::load(dir.join("energy.json"));
        // 100 W CPU split 3:1, 50 W GPU all to "unreal", 50 W rest, 100% PSU efficiency.
        let p = Power { cpu: 100.0, cpu_measured: true, gpu: 50.0, rest: 50.0, monitor: 0.0, wall: 200.0 };
        let shares = [
            Share { id: "unreal".into(), cpu: 30.0, gpu: 80.0 },
            Share { id: "browsers".into(), cpu: 10.0, gpu: 0.0 },
        ];
        e.add(&p, 1.0, &shares); // first call only starts the clock
        e.last = Some(Instant::now() - std::time::Duration::from_secs(10));
        e.add(&p, 1.0, &shares);
        let day = Local::now().format("%Y-%m-%d").to_string();
        let c = e.categories(&day);
        let h = 10.0 / 3600.0;
        let close = |a: f64, b: f64| (a - b).abs() < 1e-3;
        assert!(close(c["unreal"], (75.0 + 50.0) * h), "{c:?}");
        assert!(close(c["browsers"], 25.0 * h), "{c:?}");
        assert!(close(c[BASE], 50.0 * h), "{c:?}");
        let total: f64 = c.values().sum();
        assert!(close(total, 200.0 * h));
        let out = e.export_csv(&dir, 1.0, &BTreeMap::new()).unwrap();
        let csv = std::fs::read_to_string(out.join("consumo-por-categoria.csv")).unwrap();
        assert!(csv.contains(";unreal;"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kmon-energy-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Local> {
        use chrono::{NaiveDate, TimeZone};
        let naive = NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, s).unwrap();
        Local.from_local_datetime(&naive).earliest().unwrap()
    }

    fn read_apps(dir: &Path, month: &str) -> AppHours {
        serde_json::from_slice(&std::fs::read(dir.join(format!("apps-{month}.json"))).unwrap()).unwrap()
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    const P: Power = Power { cpu: 100.0, cpu_measured: false, gpu: 50.0, rest: 50.0, monitor: 10.0, wall: 260.0 };

    /// A file as versions without `apps` wrote it (made-up values, same shape and number format).
    const OLD_FILE: &str = r#"{"days":{"2026-01-02":{"wh":748.8886218867576,"cpu":270.72324299582993,"gpu":423.55050045365863,"rest":618.4969979887894,"secs":374.8277230617726},"2026-01-03":{"wh":256.4722255381287,"cpu":720.9855883880703,"gpu":488.8269136734643,"rest":117.07248217759359,"secs":850.3825656484119}},"hours":{"2026-01-02 23":{"wh":215.46098621909283,"cpu":49.624841895775816,"gpu":164.0577170793033,"rest":172.81754718085017,"secs":151.0488151406037},"2026-01-03 00":{"wh":253.33066057841475,"cpu":196.45424030905795,"gpu":73.5801406639763,"rest":140.21293916456682,"secs":101.05728581278647}},"categories":{"2026-01-02":{"__base":238.12595937613065,"browsers":3.127623884446756,"other":283.7951647477893,"system":160.93240479167798},"2026-01-03":{"__base":138.7213743240872,"games":161.5475165957255}}}"#;

    #[test]
    fn a_file_from_before_comes_back_byte_for_byte() {
        let dir = temp_dir("old");
        let path = dir.join("energy.json");
        std::fs::write(&path, OLD_FILE).unwrap();
        let mut e = Energy::load(path.clone());
        assert_eq!(e.days().len(), 2);
        assert_eq!(e.hours().len(), 2);
        assert_eq!(e.categories("2026-01-02").len(), 4);
        e.save();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), OLD_FILE);
        assert_eq!(files(&dir), vec!["energy.json"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbers_survive_save_and_load_bit_for_bit() {
        // Every load and save cycle must keep the history exactly, not drift in the last digit.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let v = (x >> 11) as f64 / (1u64 << 53) as f64 * 10f64.powi((x % 9) as i32 - 3);
            let s = serde_json::to_string(&v).unwrap();
            let back: f64 = serde_json::from_str(&s).unwrap();
            assert_eq!(back.to_bits(), v.to_bits(), "{s}");
        }
    }

    #[test]
    fn app_loads_group_processes_by_name_without_exe_ignoring_case() {
        let loads = app_loads([
            ("chrome.exe", 12.0, 0.0),
            ("Chrome.exe", 8.0, 5.0),
            ("CHROME", 1.0, 0.0),
            ("Game.exe", 10.0, 70.0),
            ("game.exe", 0.0, 50.0),
            ("GameHelper.exe", 1.0, 1.0),
        ]);
        let got: Vec<(&str, f32, f32)> = loads.iter().map(|s| (s.id.as_str(), s.cpu, s.gpu)).collect();
        // One app's GPU load is capped at 100% (here 70 + 50).
        assert_eq!(got, vec![("chrome", 21.0, 5.0), ("game", 10.0, 100.0), ("gamehelper", 1.0, 1.0)]);
        assert!(app_loads(Vec::<(String, f32, f32)>::new()).is_empty());
    }

    #[test]
    fn apps_get_the_energy_split_like_categories_in_the_months_file() {
        let dir = temp_dir("apps");
        let path = dir.join("energy.json");
        let mut e = Energy::load(path.clone());
        let eff = 0.8;
        let cats = [
            Share { id: "browsers".into(), cpu: 30.0, gpu: 0.0 },
            Share { id: "games".into(), cpu: 10.0, gpu: 80.0 },
        ];
        let t0 = Instant::now();
        let s = std::time::Duration::from_secs;
        // Before any process scan there are no app loads: nothing goes to apps.
        e.add_at(&P, eff, &cats, t0, at(2026, 1, 2, 13, 29, 50));
        e.add_at(&P, eff, &cats, t0 + s(10), at(2026, 1, 2, 13, 30, 0));
        e.set_app_loads(app_loads([
            ("chrome.exe", 12.0, 0.0),
            ("Chrome.exe", 8.0, 0.0),
            ("msedge.exe", 10.0, 0.0),
            ("Game.exe", 10.0, 35.0),
            ("game.exe", 0.0, 25.0),
            ("overlay.exe", 0.0, 20.0),
            ("idle.exe", 0.0, 0.0),
        ]));
        e.add_at(&P, eff, &cats, t0 + s(20), at(2026, 1, 2, 13, 30, 10));
        e.add_at(&P, eff, &cats, t0 + s(30), at(2026, 1, 2, 13, 30, 20));
        // Too little load to split: nothing goes to the apps.
        let loads = std::mem::take(&mut e.app_loads);
        e.set_app_loads(app_loads([("chrome.exe", 0.2, 0.2), ("game.exe", 0.2, 0.2)]));
        e.add_at(&P, eff, &cats, t0 + s(40), at(2026, 1, 2, 13, 30, 30));
        e.set_app_loads(loads);
        // A gap over 15 s is not counted, for the apps either.
        e.add_at(&P, eff, &cats, t0 + s(60), at(2026, 1, 2, 13, 30, 50));
        e.save();

        let h = 20.0 / 3600.0; // two counted intervals of 10 s with app loads
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        let hour = "2026-01-02 13";
        let apps = read_apps(&dir, "2026-01");
        assert_eq!(apps.keys().collect::<Vec<_>>(), vec![hour]);
        let a = &apps[hour];
        assert_eq!(a.keys().map(|k| k.as_str()).collect::<Vec<_>>(), vec!["chrome", "game", "msedge", "overlay"]);
        let want = |name: &str, cpu: f64, gpu: f64| {
            let got = a[name];
            assert!(close(got.cpu, cpu * h) && close(got.gpu, gpu * h) && close(got.wh, (cpu + gpu) * h), "{name}: {got:?}");
        };
        // CPU 100 W / 0.8 split 20:10:10 over 40; GPU 50 W / 0.8 split 60:20 over 80.
        want("chrome", 62.5, 0.0);
        want("msedge", 31.25, 0.0);
        want("game", 31.25, 46.875);
        want("overlay", 0.0, 15.625);

        // The apps add up to the CPU and GPU energy of the intervals that had loads to split.
        let b = e.hours()[0].1;
        let sum = |f: fn(&AppEnergy) -> f64| a.values().map(f).sum::<f64>();
        let counted = 40.0 / 3600.0;
        assert!(close(b.secs, 40.0));
        assert!(close(sum(|x| x.cpu), 125.0 * h) && close(b.cpu, 125.0 * counted));
        assert!(close(sum(|x| x.gpu), 62.5 * h) && close(b.gpu, 62.5 * counted));

        // energy.json keeps exactly the fields it always had.
        let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.as_object().unwrap().keys().collect::<Vec<_>>(), vec!["categories", "days", "hours"]);
        assert_eq!(files(&dir), vec!["apps-2026-01.json", "energy.json"]);

        // A new hour opens a new entry; an hour in which no app had load gets none.
        e.add_at(&P, eff, &cats, t0 + s(65), at(2026, 1, 2, 14, 0, 5));
        e.set_app_loads(Vec::new());
        e.add_at(&P, eff, &cats, t0 + s(70), at(2026, 1, 2, 15, 0, 0));
        e.save();
        let apps = read_apps(&dir, "2026-01");
        assert_eq!(apps.keys().collect::<Vec<_>>(), vec![hour, "2026-01-02 14"]);
        assert!(close(apps["2026-01-02 14"]["chrome"].cpu, 62.5 * 5.0 / 3600.0));
        assert_eq!(e.hours()[0].0, "2026-01-02 15");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_months_file_is_continued_and_its_hours_kept() {
        let dir = temp_dir("continue");
        let before = r#"{"2026-01-02 09":{"code":{"wh":0.44,"cpu":0.31,"gpu":0.13},"node":{"wh":0.12,"cpu":0.12,"gpu":0.0}}}"#;
        std::fs::write(dir.join("apps-2026-01.json"), before).unwrap();
        let mut e = Energy::load(dir.join("energy.json"));
        e.set_app_loads(app_loads([("code.exe", 4.7, 1.3)]));
        let t0 = Instant::now();
        let s = std::time::Duration::from_secs;
        e.add_at(&P, 0.9, &[], t0, at(2026, 1, 2, 10, 0, 0));
        e.add_at(&P, 0.9, &[], t0 + s(2), at(2026, 1, 2, 10, 0, 2));
        e.save();
        let text = std::fs::read_to_string(dir.join("apps-2026-01.json")).unwrap();
        // The hours that were there come back byte for byte, ahead of the new one.
        assert!(text.starts_with(&before[..before.len() - 1]), "{text}");
        assert_eq!(read_apps(&dir, "2026-01").keys().collect::<Vec<_>>(), vec!["2026-01-02 09", "2026-01-02 10"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_months_file_is_set_aside_not_written_over() {
        let cases: [&[u8]; 5] = [b"{not json", b"", b"[1,2]", br#"{"2026-01-02 13":{"x":{"wh":"a"}}}"#, b"\xff\xfe{}"];
        for (i, bad) in cases.iter().enumerate() {
            let dir = temp_dir(&format!("unreadable{i}"));
            std::fs::write(dir.join("apps-2026-01.json"), bad).unwrap();
            let mut e = Energy::load(dir.join("energy.json"));
            e.set_app_loads(app_loads([("game.exe", 50.0, 0.0)]));
            let t0 = Instant::now();
            e.add_at(&P, 1.0, &[], t0, at(2026, 1, 2, 13, 0, 0));
            e.add_at(&P, 1.0, &[], t0 + std::time::Duration::from_secs(2), at(2026, 1, 2, 13, 0, 2));
            e.save();
            let names = files(&dir);
            let aside: Vec<&String> = names.iter().filter(|n| n.starts_with("apps-2026-01.json.unreadable-")).collect();
            assert_eq!(aside.len(), 1, "case {i}: {names:?}");
            assert_eq!(std::fs::read(dir.join(aside[0])).unwrap(), *bad, "case {i}");
            assert!(read_apps(&dir, "2026-01")["2026-01-02 13"]["game"].cpu > 0.0, "case {i}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_months_file_that_cannot_be_read_is_never_written() {
        let dir = temp_dir("noread");
        // A folder in the file's place: reading fails, and not because of its content.
        let month = dir.join("apps-2026-01.json");
        std::fs::create_dir(&month).unwrap();
        let mut e = Energy::load(dir.join("energy.json"));
        e.set_app_loads(app_loads([("game.exe", 50.0, 0.0)]));
        let t0 = Instant::now();
        let s = std::time::Duration::from_secs;
        e.add_at(&P, 1.0, &[], t0, at(2026, 1, 2, 13, 0, 0));
        e.add_at(&P, 1.0, &[], t0 + s(2), at(2026, 1, 2, 13, 0, 2));
        e.save();
        assert!(month.is_dir());
        assert_eq!(files(&dir), vec!["apps-2026-01.json", "energy.json"]);
        // Even once it could be written, that month stays untouched for the rest of the run.
        std::fs::remove_dir(&month).unwrap();
        e.add_at(&P, 1.0, &[], t0 + s(4), at(2026, 1, 2, 13, 0, 4));
        e.save();
        assert_eq!(files(&dir), vec!["energy.json"]);
        // The hours in energy.json are kept as always.
        assert!((e.hours()[0].1.secs - 4.0).abs() < 1e-9);
        // The next month is opened as usual.
        e.add_at(&P, 1.0, &[], t0 + s(6), at(2026, 2, 1, 0, 0, 1));
        e.save();
        assert_eq!(read_apps(&dir, "2026-02").keys().collect::<Vec<_>>(), vec!["2026-02-01 00"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_month_that_went_by_is_not_written_again() {
        let dir = temp_dir("turn");
        let mut e = Energy::load(dir.join("energy.json"));
        e.set_app_loads(app_loads([("game.exe", 50.0, 0.0)]));
        let t0 = Instant::now();
        let s = std::time::Duration::from_secs;
        e.add_at(&P, 1.0, &[], t0, at(2026, 1, 31, 23, 59, 40));
        e.add_at(&P, 1.0, &[], t0 + s(10), at(2026, 1, 31, 23, 59, 50));
        e.save();
        let jan = std::fs::read(dir.join("apps-2026-01.json")).unwrap();
        // Energy for January after the last save, then the month turns.
        e.add_at(&P, 1.0, &[], t0 + s(18), at(2026, 1, 31, 23, 59, 58));
        e.add_at(&P, 1.0, &[], t0 + s(26), at(2026, 2, 1, 0, 0, 6));
        e.save();
        assert_eq!(std::fs::read(dir.join("apps-2026-01.json")).unwrap(), jan);
        let feb = read_apps(&dir, "2026-02");
        assert_eq!(feb.keys().collect::<Vec<_>>(), vec!["2026-02-01 00"]);
        assert!((feb["2026-02-01 00"]["game"].cpu - 100.0 * 8.0 / 3600.0).abs() < 1e-9);
        // The clock going back into January writes nothing there, nor in February.
        let feb_bytes = std::fs::read(dir.join("apps-2026-02.json")).unwrap();
        e.add_at(&P, 1.0, &[], t0 + s(28), at(2026, 1, 31, 23, 59, 59));
        e.save();
        assert_eq!(std::fs::read(dir.join("apps-2026-01.json")).unwrap(), jan);
        assert_eq!(std::fs::read(dir.join("apps-2026-02.json")).unwrap(), feb_bytes);
        assert_eq!(files(&dir), vec!["apps-2026-01.json", "apps-2026-02.json", "energy.json"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_month_comes_from_the_local_hour() {
        // Local times at both ends of a month: whatever the time zone (other than UTC), one of
        // them falls in another month in UTC.
        let dir = temp_dir("month");
        let mut e = Energy::load(dir.join("energy.json"));
        e.set_app_loads(app_loads([("game.exe", 50.0, 0.0)]));
        let t0 = Instant::now();
        let s = std::time::Duration::from_secs;
        e.add_at(&P, 1.0, &[], t0, at(2026, 1, 31, 23, 30, 0));
        e.add_at(&P, 1.0, &[], t0 + s(2), at(2026, 1, 31, 23, 30, 2));
        e.save();
        e.add_at(&P, 1.0, &[], t0 + s(4), at(2026, 2, 1, 0, 30, 0));
        e.save();
        assert_eq!(read_apps(&dir, "2026-01").keys().collect::<Vec<_>>(), vec!["2026-01-31 23"]);
        assert_eq!(read_apps(&dir, "2026-02").keys().collect::<Vec<_>>(), vec!["2026-02-01 00"]);
        assert_eq!(files(&dir), vec!["apps-2026-01.json", "apps-2026-02.json", "energy.json"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_clock_going_back_an_hour_adds_to_the_hour_it_shows() {
        // When daylight saving time ends, the same hour comes twice: like `hours`, the apps of
        // both go to that one hour, and nothing is lost.
        let dir = temp_dir("dst");
        let mut e = Energy::load(dir.join("energy.json"));
        e.set_app_loads(app_loads([("game.exe", 50.0, 0.0)]));
        let t0 = Instant::now();
        let s = std::time::Duration::from_secs;
        e.add_at(&P, 1.0, &[], t0, at(2026, 1, 10, 0, 59, 56));
        e.add_at(&P, 1.0, &[], t0 + s(2), at(2026, 1, 10, 0, 59, 58));
        e.add_at(&P, 1.0, &[], t0 + s(4), at(2026, 1, 10, 0, 0, 0));
        e.add_at(&P, 1.0, &[], t0 + s(6), at(2026, 1, 10, 0, 0, 2));
        e.save();
        let apps = read_apps(&dir, "2026-01");
        assert_eq!(apps.keys().collect::<Vec<_>>(), vec!["2026-01-10 00"]);
        assert!((apps["2026-01-10 00"]["game"].cpu - 100.0 * 6.0 / 3600.0).abs() < 1e-9);
        assert!((e.hours()[0].1.cpu - 100.0 * 6.0 / 3600.0).abs() < 1e-9);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
