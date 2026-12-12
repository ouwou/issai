//! Graphics cards, from the performance counters of Windows, which also tell about each process.

use std::collections::{BTreeMap, HashMap};
use std::ptr::{null, null_mut};

use windows_sys::Wdk::Graphics::Direct3D::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Performance::*;
use windows_sys::Win32::System::Registry::*;

use super::{from_wide, registry_number, registry_text, wide};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Gpu {
    /// The number that Windows gave it until it restarts.
    pub id: u64,
    pub name: String,
    pub driver: String,
    /// Percent by kind, such as `3D`, the most telling first.
    pub engines: Vec<(String, f64)>,
    pub dedicated_used: u64,
    pub dedicated: u64,
    pub shared_used: u64,
    pub shared: u64,
    /// Degrees Celsius, if it tells.
    pub temperature: Option<f64>,
}

impl Gpu {
    /// Percent of its busiest part, as Windows counts it.
    pub fn usage(&self) -> f64 {
        self.engines.iter().map(|e| e.1).fold(0.0, f64::max)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Now {
    pub gpus: Vec<Gpu>,
    /// Percent by process.
    pub processes: HashMap<u32, f64>,
    /// Of the processors, in MHz, if known.
    pub processor_mhz: Option<f64>,
}

/// What an instance of a counter is about, from a name such as
/// `pid_10528_luid_0x00000000_0x00019d79_phys_0_eng_3_engtype_Copy`.
#[derive(Debug, PartialEq)]
struct Instance<'a> {
    pid: u32,
    card: u64,
    engine: u32,
    kind: &'a str,
}

impl<'a> Instance<'a> {
    fn parse(name: &'a str) -> Option<Self> {
        let after = |key: &str| name.split_once(key).map(|(_, rest)| rest);
        let number = |text: &str| text.split('_').next()?.parse::<u32>().ok();
        let mut halves =
            after("luid_")?.split('_').map(|p| u32::from_str_radix(p.strip_prefix("0x").unwrap_or(p), 16).ok());
        let (high, low) = (halves.next()??, halves.next()??);
        Some(Self {
            pid: after("pid_").and_then(number).unwrap_or(0),
            card: (high as u64) << 32 | low as u64,
            engine: after("_eng_").and_then(number).unwrap_or(0),
            kind: after("_engtype_").unwrap_or_default(),
        })
    }
}

/// Kinds of engines, the most interesting first. Cards have many that hardly anyone knows.
const KNOWN: [&str; 7] = ["3D", "Copy", "Video Decode", "Video Encode", "Video Codec", "Compute", "Video Processing"];

/// `Video Codec` for `Video Codec 1`: which of them it is means nothing to anyone.
fn without_number(kind: &str) -> &str {
    kind.trim_end_matches(|c: char| c.is_ascii_digit() || c == ' ' || c == '_')
}

/// Puts those that people know first, and then the others.
fn order(engines: BTreeMap<String, f64>) -> Vec<(String, f64)> {
    let mut out: Vec<(String, f64)> = engines.into_iter().collect();
    out.sort_by_key(|(name, _)| KNOWN.iter().position(|k| k == name).unwrap_or(KNOWN.len()));
    out
}

/// What Windows noted about a card when it started it.
#[derive(Default)]
struct Card {
    name: String,
    driver: String,
    dedicated: u64,
    shared: u64,
    /// Draws on the processor, as if it was a card.
    software: bool,
}

fn cards() -> HashMap<u64, Card> {
    const CARDS: &str = r"SOFTWARE\Microsoft\DirectX";
    const MICROSOFT: u64 = 0x1414;
    let mut out = HashMap::new();
    unsafe {
        let mut key = null_mut();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide(CARDS).as_ptr(), 0, KEY_READ, &mut key) != ERROR_SUCCESS {
            return out;
        }
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let to = name.as_mut_ptr();
            if RegEnumKeyExW(key, i, to, &mut len, null(), null_mut(), null_mut(), null_mut()) != ERROR_SUCCESS {
                break;
            }
            let path = format!(r"{CARDS}\{}", from_wide(&name));
            let number = |name: &str| registry_number(&path, name).unwrap_or(0);
            let driver = number("DriverVersion");
            let part = |shift: u32| driver >> shift & 0xFFFF;
            out.insert(
                number("AdapterLuid"),
                Card {
                    name: registry_text(&path, "Description").unwrap_or_default(),
                    driver: if driver == 0 {
                        String::new()
                    } else {
                        format!("{}.{}.{}.{}", part(48), part(32), part(16), part(0))
                    },
                    dedicated: number("DedicatedVideoMemory"),
                    shared: number("SharedSystemMemory"),
                    software: number("VendorId") == MICROSOFT,
                },
            );
        }
        RegCloseKey(key);
    }
    out
}

/// Asks drivers directly for what there is no counter for. Handles by card.
#[derive(Default)]
struct Drivers(HashMap<u64, u32>);

impl Drivers {
    fn open() -> Self {
        let mut found = [D3DKMT_ADAPTERINFO::default(); 16];
        let mut all = D3DKMT_ENUMADAPTERS2 { NumAdapters: found.len() as u32, pAdapters: found.as_mut_ptr() };
        if unsafe { D3DKMTEnumAdapters2(&mut all) } < 0 {
            return Self::default();
        }
        let id = |l: LUID| (l.HighPart as u32 as u64) << 32 | l.LowPart as u64;
        Self(found[..all.NumAdapters as usize].iter().map(|a| (id(a.AdapterLuid), a.hAdapter)).collect())
    }

    fn temperature(&self, card: u64) -> Option<f64> {
        let mut data = D3DKMT_ADAPTER_PERFDATA::default();
        let mut query = D3DKMT_QUERYADAPTERINFO {
            hAdapter: *self.0.get(&card)?,
            Type: KMTQAITYPE_ADAPTERPERFDATA,
            pPrivateDriverData: (&raw mut data).cast(),
            PrivateDriverDataSize: size_of::<D3DKMT_ADAPTER_PERFDATA>() as u32,
        };
        let status = unsafe { D3DKMTQueryAdapterInfo(&mut query) };
        (status >= 0 && data.Temperature > 0).then(|| data.Temperature as f64 / 10.0)
    }
}

impl Drop for Drivers {
    fn drop(&mut self) {
        for &handle in self.0.values() {
            unsafe { D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: handle }) };
        }
    }
}

/// Not in windows-sys: do not stop at 100 %.
const PDH_FMT_NOCAP100: PDH_FMT = 0x8000;

/// Setting up takes a while, and asking some milliseconds, so this is for a thread of its own.
pub struct Counters {
    query: PDH_HQUERY,
    engines: PDH_HCOUNTER,
    dedicated: PDH_HCOUNTER,
    shared: PDH_HCOUNTER,
    speed: PDH_HCOUNTER,
    base_mhz: u32,
    buffer: Vec<u64>,
    cards: HashMap<u64, Card>,
    drivers: Drivers,
}

impl Counters {
    /// `base_mhz` is the usual speed of the processors, of which Windows gives the percentage.
    pub fn open(base_mhz: u32) -> Option<Self> {
        unsafe {
            let mut query = null_mut();
            if PdhOpenQueryW(null(), 0, &mut query) != 0 {
                return None;
            }
            // Null if there is no such thing, such as without a graphics card.
            let add = |path: &str| {
                let mut counter = null_mut();
                PdhAddEnglishCounterW(query, wide(path).as_ptr(), 0, &mut counter);
                counter
            };
            let out = Self {
                query,
                engines: add(r"\GPU Engine(*)\Utilization Percentage"),
                dedicated: add(r"\GPU Adapter Memory(*)\Dedicated Usage"),
                shared: add(r"\GPU Adapter Memory(*)\Shared Usage"),
                speed: add(r"\Processor Information(_Total)\% Processor Performance"),
                base_mhz,
                buffer: Vec::new(),
                cards: cards(),
                drivers: Drivers::open(),
            };
            PdhCollectQueryData(query);
            Some(out)
        }
    }

    /// Calls `each` with every instance of a counter and its value.
    fn each(&mut self, counter: PDH_HCOUNTER, mut each: impl FnMut(Instance, f64)) {
        if counter.is_null() {
            return;
        }
        unsafe {
            let count = loop {
                let mut size = (self.buffer.len() * 8) as u32;
                let mut count = 0;
                let to = self.buffer.as_mut_ptr().cast();
                match PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, to) {
                    0 => break count as usize,
                    PDH_MORE_DATA if size as usize > self.buffer.len() * 8 => {
                        self.buffer.resize(size as usize / 8 + 1024, 0);
                    }
                    _ => return,
                }
            };
            let items = self.buffer.as_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            for item in std::slice::from_raw_parts(items, count) {
                // Those just started have no value yet.
                if !matches!(item.FmtValue.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA) {
                    continue;
                }
                let len = (0..).take_while(|&i| *item.szName.add(i) != 0).count();
                let name = String::from_utf16_lossy(std::slice::from_raw_parts(item.szName, len));
                if let Some(instance) = Instance::parse(&name) {
                    each(instance, item.FmtValue.Anonymous.doubleValue);
                }
            }
        }
    }

    fn processor_mhz(&self) -> Option<f64> {
        if self.speed.is_null() || self.base_mhz == 0 {
            return None;
        }
        let mut value = PDH_FMT_COUNTERVALUE::default();
        // Above 100 % when processors run faster than they are sold for.
        let format = PDH_FMT_DOUBLE | PDH_FMT_NOCAP100;
        let status = unsafe { PdhGetFormattedCounterValue(self.speed, format, null_mut(), &mut value) };
        (status == 0).then(|| unsafe { value.Anonymous.doubleValue } / 100.0 * self.base_mhz as f64)
    }

    pub fn now(&mut self) -> Now {
        let mut out = Now::default();
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return out;
        }
        out.processor_mhz = self.processor_mhz();

        let mut gpus: BTreeMap<u64, Gpu> = BTreeMap::new();
        self.each(self.dedicated, |i, value| gpus.entry(i.card).or_default().dedicated_used += value as u64);
        self.each(self.shared, |i, value| gpus.entry(i.card).or_default().shared_used += value as u64);
        // One that was started meanwhile.
        if gpus.keys().any(|id| !self.cards.contains_key(id)) {
            self.cards = cards();
            self.drivers = Drivers::open();
            for id in gpus.keys() {
                self.cards.entry(*id).or_default();
            }
        }
        gpus.retain(|id, _| !self.cards[id].software);

        // What all processes do with an engine adds up, and each is as busy as its busiest one.
        let mut engines: HashMap<(u64, u32), (String, f64)> = HashMap::new();
        let mut shares: HashMap<(u32, u64, u32), f64> = HashMap::new();
        self.each(self.engines, |i, value| {
            if !gpus.contains_key(&i.card) {
                return;
            }
            engines.entry((i.card, i.engine)).or_insert_with(|| (i.kind.to_string(), 0.0)).1 += value;
            if value > 0.0 {
                *shares.entry((i.pid, i.card, i.engine)).or_default() += value;
            }
        });
        for ((pid, ..), share) in shares {
            let most = out.processes.entry(pid).or_default();
            *most = most.max(share.min(100.0));
        }
        for (id, gpu) in gpus {
            let mut kinds: BTreeMap<String, f64> = BTreeMap::new();
            for (_, (kind, value)) in engines.iter().filter(|((card, _), _)| *card == id) {
                let most = kinds.entry(without_number(kind).to_string()).or_default();
                *most = most.max(value.min(100.0));
            }
            let card = &self.cards[&id];
            out.gpus.push(Gpu {
                id,
                name: if card.name.is_empty() { "Graphics card".into() } else { card.name.clone() },
                driver: card.driver.clone(),
                dedicated: card.dedicated,
                shared: card.shared,
                engines: order(kinds),
                temperature: self.drivers.temperature(id),
                ..gpu
            });
        }
        out
    }
}

impl Drop for Counters {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_names() {
        let name = "pid_10528_luid_0x00000001_0x00019D79_phys_0_eng_10_engtype_Video Codec 0";
        let want = Instance { pid: 10528, card: 0x1_0001_9D79, engine: 10, kind: "Video Codec 0" };
        assert_eq!(Instance::parse(name), Some(want));
        let memory = Instance::parse("luid_0x00000000_0x00019d79_phys_0").unwrap();
        assert_eq!((memory.card, memory.kind), (0x19D79, ""));
        assert_eq!(Instance::parse("_Total"), None);
        assert_eq!(Instance::parse("luid_x"), None);
    }

    #[test]
    fn puts_the_known_engines_first() {
        let all = ["Compute", "Timer", "Copy", "High Priority 3D", "Video Codec", "3D"];
        let sorted = order(all.iter().map(|n| (n.to_string(), 0.0)).collect());
        let names: Vec<&str> = sorted.iter().map(|e| e.0.as_str()).collect();
        assert_eq!(names, ["3D", "Copy", "Video Codec", "Compute", "High Priority 3D", "Timer"]);
        for (kind, name) in [("Video Codec 1", "Video Codec"), ("Compute_0", "Compute"), ("3D", "3D")] {
            assert_eq!(without_number(kind), name);
        }
    }

    #[test]
    fn asks_windows() {
        let start = std::time::Instant::now();
        let Some(mut counters) = Counters::open(3000) else { return };
        println!("set up in {:?}", start.elapsed());
        for _ in 0..2 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let start = std::time::Instant::now();
            let now = counters.now();
            println!("{:?} {:#?} {:?}", start.elapsed(), now.gpus, now.processor_mhz);
            println!("{:?}", now.processes.iter().filter(|p| *p.1 > 0.1).collect::<Vec<_>>());
            for g in &now.gpus {
                assert!((0.0..=100.0).contains(&g.usage()) && !g.name.is_empty());
            }
        }
    }
}
