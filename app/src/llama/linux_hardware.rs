//! Linux GPU inventory, including WSL where NVIDIA is exposed without DRM cards.
//! Zero VRAM means unknown/shared memory, never all of the host's RAM.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::hardware::{Gpu, GpuVendor};

pub(super) fn detect(drm: &Path) -> Option<Gpu> {
    let mut cards = drm_cards(drm);
    if let Some(output) = nvidia_query("name,memory.total") {
        cards.extend(parse_nvidia(&output));
    }
    cards.into_iter().max_by_key(|gpu| gpu.vram_bytes)
}

/// Live free VRAM on the biggest dedicated GPU (matching `detect`), or `None` when the driver
/// doesn't expose used/free VRAM (for example shared-memory integrated graphics).
pub(super) fn available_vram(drm: &Path) -> Option<u64> {
    let mut cards = drm_vram_free(drm);
    if let Some(output) = nvidia_query("memory.total,memory.free") {
        cards.extend(parse_nvidia_memory(&output));
    }
    cards.into_iter().max_by_key(|(total, _)| *total).map(|(_, free)| free)
}

fn drm_cards(drm: &Path) -> Vec<Gpu> {
    drm_card_devices(drm)
        .into_iter()
        .filter_map(|(name, device)| {
            let hex = std::fs::read_to_string(device.join("vendor")).ok()?;
            let vendor = GpuVendor::from_pci_id(u32::from_str_radix(hex.trim().trim_start_matches("0x"), 16).ok()?);
            let vram_bytes = read_u64(&device.join("mem_info_vram_total")).unwrap_or(0);
            let name = std::fs::read_to_string(device.join("product_name"))
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| format!("{vendor:?} graphics ({name})"));
            Some(Gpu {
                name,
                vendor,
                vram_bytes,
            })
        })
        .collect()
}

fn drm_vram_free(drm: &Path) -> Vec<(u64, u64)> {
    drm_card_devices(drm)
        .into_iter()
        .filter_map(|(_, device)| {
            let total = read_u64(&device.join("mem_info_vram_total")).filter(|&bytes| bytes > 0)?;
            let used = read_u64(&device.join("mem_info_vram_used"))?;
            Some((total, total.saturating_sub(used)))
        })
        .collect()
}

fn drm_card_devices(drm: &Path) -> Vec<(String, std::path::PathBuf)> {
    let Ok(entries) = std::fs::read_dir(drm) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let text = name.to_str()?;
            let number = text.strip_prefix("card")?;
            if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            Some((text.to_string(), entry.path().join("device")))
        })
        .collect()
}

fn read_u64(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn nvidia_query(fields: &str) -> Option<String> {
    // WSL's utility is not always on PATH. Do not invoke a shell or wait indefinitely.
    let query = format!("--query-gpu={fields}");
    for program in ["nvidia-smi", "/usr/lib/wsl/lib/nvidia-smi"] {
        let Ok(mut child) = Command::new(program)
            .args([query.as_str(), "--format=csv,noheader,nounits"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
        else {
            continue;
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => {
                    use std::io::Read;
                    let mut result = String::new();
                    child.stdout.take()?.take(16_384).read_to_string(&mut result).ok()?;
                    return Some(result);
                }
                Ok(Some(_)) => break,
                _ if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
    None
}

fn parse_nvidia(output: &str) -> Vec<Gpu> {
    output
        .lines()
        .filter_map(|line| {
            let (name, mib) = line.rsplit_once(',')?;
            Some(Gpu {
                name: name.trim().to_string(),
                vendor: GpuVendor::Nvidia,
                vram_bytes: mib.trim().parse::<u64>().ok()?.checked_mul(1024 * 1024)?,
            })
        })
        .collect()
}

fn parse_nvidia_memory(output: &str) -> Vec<(u64, u64)> {
    output
        .lines()
        .filter_map(|line| {
            let (total_mib, free_mib) = line.split_once(',')?;
            let total = total_mib.trim().parse::<u64>().ok()?.checked_mul(1024 * 1024)?;
            let free = free_mib.trim().parse::<u64>().ok()?.checked_mul(1024 * 1024)?;
            (total > 0).then_some((total, free.min(total)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wsl_and_multiple_cards_are_read_without_treating_unknown_as_memory() {
        let cards = parse_nvidia("RTX 4070, 12282\nRTX 3060, 12288\nunknown, [N/A]\n");
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[1].vram_bytes, 12 * 1024 * 1024 * 1024);
        assert!(parse_nvidia("broken").is_empty());

        let mem = parse_nvidia_memory("8192, 6144\n12288, 9216\n[N/A], [N/A]\n");
        assert_eq!(
            mem,
            vec![
                (8192 * 1024 * 1024, 6144 * 1024 * 1024),
                (12288 * 1024 * 1024, 9216 * 1024 * 1024),
            ]
        );
    }
    #[test]
    fn drm_ignores_connectors_and_preserves_unknown_memory() {
        let folder = std::env::temp_dir().join(format!("jobfinder-drm-{}", std::process::id()));
        let device = folder.join("card0/device");
        std::fs::create_dir_all(&device).unwrap();
        std::fs::create_dir_all(folder.join("card0-HDMI-A-1")).unwrap();
        std::fs::write(device.join("vendor"), "0x8086\n").unwrap();
        let cards = drm_cards(&folder);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].vendor, GpuVendor::Intel);
        assert_eq!(cards[0].vram_bytes, 0);
        assert_eq!(drm_vram_free(&folder), Vec::new());

        let dgpu = folder.join("card1/device");
        std::fs::create_dir_all(&dgpu).unwrap();
        std::fs::write(dgpu.join("vendor"), "0x1002\n").unwrap();
        std::fs::write(dgpu.join("mem_info_vram_total"), "8573157376\n").unwrap();
        std::fs::write(dgpu.join("mem_info_vram_used"), "1573157376\n").unwrap();
        assert_eq!(drm_vram_free(&folder), vec![(8_573_157_376, 7_000_000_000)]);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
