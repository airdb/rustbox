//! Pure-Rust `free` applet backed by `/proc/meminfo`.

use std::ffi::OsString;
use std::fs;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FreeUnit {
    Bytes,
    Kibi,
    Mebi,
    Gibi,
    Human,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct MemInfo {
    pub(super) mem_total_kb: u64,
    mem_free_kb: u64,
    mem_available_kb: Option<u64>,
    buffers_kb: u64,
    cached_kb: u64,
    sreclaimable_kb: u64,
    shmem_kb: u64,
    swap_total_kb: u64,
    swap_free_kb: u64,
}

impl MemInfo {
    fn buff_cache_kb(&self) -> u64 {
        self.buffers_kb
            .saturating_add(self.cached_kb)
            .saturating_add(self.sreclaimable_kb)
    }

    fn used_kb(&self) -> u64 {
        self.mem_total_kb
            .saturating_sub(self.mem_free_kb)
            .saturating_sub(self.buff_cache_kb())
    }

    fn available_kb(&self) -> u64 {
        self.mem_available_kb
            .unwrap_or_else(|| self.mem_free_kb.saturating_add(self.buff_cache_kb()))
    }

    fn swap_used_kb(&self) -> u64 {
        self.swap_total_kb.saturating_sub(self.swap_free_kb)
    }
}

pub fn free_main(args: Vec<OsString>) -> i32 {
    let mut unit = FreeUnit::Kibi;
    let mut si = false;

    for raw in args.iter().skip(1) {
        match raw.to_string_lossy().as_ref() {
            "-h" | "--human" => unit = FreeUnit::Human,
            "-b" | "--bytes" => unit = FreeUnit::Bytes,
            "-k" | "--kibi" | "--kilo" => unit = FreeUnit::Kibi,
            "-m" | "--mebi" | "--mega" => unit = FreeUnit::Mebi,
            "-g" | "--gibi" | "--giga" => unit = FreeUnit::Gibi,
            "--si" => si = true,
            "--help" => {
                println!(
                    "Usage: free [-b|-k|-m|-g|-h] [--si]\n\
                     Display amount of free and used memory in the system."
                );
                return 0;
            }
            other => {
                eprintln!("free: unrecognized option '{other}'");
                return 1;
            }
        }
    }

    let text = match fs::read_to_string("/proc/meminfo") {
        Ok(t) => t,
        Err(e) => {
            eprintln!("free: cannot read /proc/meminfo: {e}");
            return 1;
        }
    };

    let info = parse_meminfo(&text);
    print!("{}", format_free_table(&info, unit, si));
    0
}

pub(super) fn parse_meminfo(text: &str) -> MemInfo {
    let mut info = MemInfo::default();
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(val) = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        match key {
            "MemTotal" => info.mem_total_kb = val,
            "MemFree" => info.mem_free_kb = val,
            "MemAvailable" => info.mem_available_kb = Some(val),
            "Buffers" => info.buffers_kb = val,
            "Cached" => info.cached_kb = val,
            "SReclaimable" => info.sreclaimable_kb = val,
            "Shmem" => info.shmem_kb = val,
            "SwapTotal" => info.swap_total_kb = val,
            "SwapFree" => info.swap_free_kb = val,
            _ => {}
        }
    }
    info
}

fn format_mem_value(kb: u64, unit: FreeUnit, si: bool) -> String {
    let bytes = kb.saturating_mul(1024);
    let base: f64 = if si { 1000.0 } else { 1024.0 };
    match unit {
        FreeUnit::Bytes => bytes.to_string(),
        FreeUnit::Kibi => {
            if si {
                (bytes / 1000).to_string()
            } else {
                kb.to_string()
            }
        }
        FreeUnit::Mebi => {
            let div = if si { 1_000_000 } else { 1024 * 1024 };
            (bytes / div).to_string()
        }
        FreeUnit::Gibi => {
            let div = if si { 1_000_000_000 } else { 1024 * 1024 * 1024 };
            (bytes / div).to_string()
        }
        FreeUnit::Human => {
            let units = if si {
                ["B", "K", "M", "G", "T"]
            } else {
                ["B", "Ki", "Mi", "Gi", "Ti"]
            };
            let mut val = bytes as f64;
            let mut idx = 0usize;
            while val >= base && idx + 1 < units.len() {
                val /= base;
                idx += 1;
            }
            if idx == 0 {
                format!("{bytes}B")
            } else if val >= 10.0 {
                format!("{val:.0}{}", units[idx])
            } else {
                format!("{val:.1}{}", units[idx])
            }
        }
    }
}

fn format_free_table(info: &MemInfo, unit: FreeUnit, si: bool) -> String {
    let fmt = |kb| format_mem_value(kb, unit, si);
    let mut out = String::new();
    out.push_str(&format!(
        "{:<14}{:>11}{:>11}{:>11}{:>11}{:>11}{:>11}\n",
        "", "total", "used", "free", "shared", "buff/cache", "available"
    ));
    out.push_str(&format!(
        "{:<14}{:>11}{:>11}{:>11}{:>11}{:>11}{:>11}\n",
        "Mem:",
        fmt(info.mem_total_kb),
        fmt(info.used_kb()),
        fmt(info.mem_free_kb),
        fmt(info.shmem_kb),
        fmt(info.buff_cache_kb()),
        fmt(info.available_kb()),
    ));
    out.push_str(&format!(
        "{:<14}{:>11}{:>11}{:>11}\n",
        "Swap:",
        fmt(info.swap_total_kb),
        fmt(info.swap_used_kb()),
        fmt(info.swap_free_kb),
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_meminfo_and_formats_free_table() {
        let sample = "\
MemTotal:       262144 kB
MemFree:         65536 kB
MemAvailable:   196608 kB
Buffers:         16384 kB
Cached:          81920 kB
SwapCached:          0 kB
Shmem:            4096 kB
SReclaimable:    16384 kB
SwapTotal:      131072 kB
SwapFree:       100000 kB
";
        let info = parse_meminfo(sample);
        assert_eq!(info.mem_total_kb, 262_144);
        assert_eq!(info.buff_cache_kb(), 16_384 + 81_920 + 16_384);
        assert_eq!(info.used_kb(), 262_144 - 65_536 - (16_384 + 81_920 + 16_384));
        assert_eq!(info.available_kb(), 196_608);
        assert_eq!(info.swap_used_kb(), 31_072);

        let table = format_free_table(&info, FreeUnit::Human, false);
        assert!(table.contains("Mem:"));
        assert!(table.contains("256Mi"));
        assert!(table.contains("Swap:"));
    }
}
