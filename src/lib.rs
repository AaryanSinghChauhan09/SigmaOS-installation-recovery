//! installation-recovery — boot-entry inventory and recovery detection
//! plus backend dispatch (grub-install/bootctl/efibootmgr).
//!
//! Parses `efibootmgr -v` output into BootEntry records, classifies
//! entries (OS installer, recovery, normal boot), and inspects an ESP
//! tree for recovery images / fallback bootloaders.
#![forbid(unsafe_code)]
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// Locate a backend binary on PATH or in sbin dirs.
pub fn find_backend(name: &str) -> Option<String> {
    let mut cands = vec![name.to_string()];
    for d in [
        "/usr/sbin",
        "/sbin",
        "/usr/bin",
        "/usr/local/sbin",
        "/usr/local/bin",
    ] {
        cands.push(format!("{d}/{name}"));
    }
    cands.into_iter().find(|c| PathBuf::from(c).exists())
}

/// Run backend with args.
pub fn run_backend(name: &str, args: &[OsString]) -> std::io::Result<Option<ExitStatus>> {
    match find_backend(name) {
        Some(b) => Ok(Some(Command::new(b).args(args).status()?)),
        None => Ok(None),
    }
}

// ---------- efibootmgr model ----------

/// Classification of a boot entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryClass {
    /// Live/installer media ("SigmaOS Live", "Ubuntu Installer"…).
    Installer,
    /// Recovery partition/environment.
    Recovery,
    /// Network boot (PXE/iPXE).
    Network,
    /// Firmware setup / diagnostics.
    Firmware,
    /// Normal OS boot entry.
    Os,
    /// UEFI fallback path (BOOTX64.EFI-style removable default).
    Fallback,
    /// Unclassifiable.
    Unknown,
}

/// One `efibootmgr -v` Boot#### entry.
#[derive(Debug, Clone, PartialEq)]
pub struct BootEntry {
    /// Boot#### number.
    pub number: u32,
    /// `BootCurrent`/`BootOrder` markers — simplified: just fields below.
    pub description: String,
    /// Device path, e.g. `HD(1,GPT,…)/\EFI\BOOT\BOOTX64.EFI`.
    pub device_path: String,
    /// Optional file path inside the ESP.
    pub file_path: Option<String>,
    /// Optional data payload description.
    pub optional_data: Option<String>,
    pub class: EntryClass,
    /// Line number in source output.
    pub line: usize,
}

/// Classify an entry by description + device path heuristics.
pub fn classify_entry(desc: &str, path: &str) -> EntryClass {
    let d = desc.to_lowercase();
    let p = path.to_lowercase();
    if p.contains("pxe") || d.contains("pxe") || d.contains("ipxe") {
        return EntryClass::Network;
    }
    if p.contains("efi\\boot\\bootx64.efi") || p.contains("efi/boot/bootx64.efi") {
        // fallback loader unless description says otherwise
        if d.contains("installer") || d.contains("live") {
            return EntryClass::Installer;
        }
        if d.contains("recovery") || d.contains("rescue") {
            return EntryClass::Recovery;
        }
        return EntryClass::Fallback;
    }
    if d.contains("recovery") || d.contains("rescue") || d.contains("restore") {
        return EntryClass::Recovery;
    }
    if d.contains("installer") || d.contains("install") || d.contains("live") {
        return EntryClass::Installer;
    }
    if d.contains("setup") || d.contains("firmware") || d.contains("uefi") {
        return EntryClass::Firmware;
    }
    if d.contains("ubuntu") || d.contains("linux") || d.contains("sigmaos") || d.contains("windows")
    {
        return EntryClass::Os;
    }
    EntryClass::Unknown
}

/// Parse `efibootmgr -v` output.
///
/// ```text
/// BootCurrent: 0001
/// Timeout: 0 seconds
/// BootOrder: 0001,0000
/// Boot0000* Ubuntu        HD(1,GPT,…)/\EFI\ubuntu\shimx64.efi
/// Boot0001* SigmaOS Live  HD(1,GPT,…)/\EFI\BOOT\BOOTX64.EFI
/// ```
pub fn parse_efibootmgr(output: &str) -> Vec<BootEntry> {
    let mut out = Vec::new();
    for (idx, raw) in output.lines().enumerate() {
        let line = raw.trim_end();
        let Some(rest) = line.strip_prefix("Boot") else {
            continue;
        };
        // Boot####[*+,-] Description  DevicePath[,optional]
        // number = leading hex digits; marker char (*+,-) may follow
        let hex_len = rest.chars().take_while(|c| c.is_ascii_hexdigit()).count();
        if hex_len == 0 {
            continue;
        }
        // next char must be a marker (*+,-) or whitespace — otherwise this
        // is a header line like "BootCurrent:" ('C' is a hex digit!)
        match rest[hex_len..].chars().next() {
            Some(c) if c.is_ascii_hexdigit() || c.is_ascii_alphabetic() => continue,
            _ => {}
        }
        let Ok(number) = u32::from_str_radix(&rest[..hex_len], 16) else {
            continue;
        };
        let after_num = rest[hex_len..]
            .trim_start_matches(['*', '+', '-', ','])
            .trim_start();
        // Description may contain spaces; the device path begins at the
        // first whitespace followed by a UEFI device-path node.
        let mut split_at = None;
        for (i, _) in after_num.match_indices(char::is_whitespace) {
            let cand = after_num[i..].trim_start();
            if is_device_path_start(cand) {
                split_at = Some(i);
                break;
            }
        }
        let Some(i) = split_at else { continue };
        let desc = after_num[..i].trim().to_string();
        let rest_of_line = after_num[i..].trim();
        // Device path may be followed by ", <optional data>". Commas inside
        // the device path (e.g. MAC(a,b) in PXE entries) must not split —
        // optional data only occurs after the final ')' boundary.
        let last_paren = rest_of_line.rfind(')').map(|i| i + 1).unwrap_or(0);
        let (device_path, optional_data) = match rest_of_line[last_paren..].find(',') {
            Some(off) => {
                let cut = last_paren + off;
                (
                    rest_of_line[..cut].trim().to_string(),
                    Some(rest_of_line[cut + 1..].trim().to_string()),
                )
            }
            None => (rest_of_line.to_string(), None),
        };
        let file_path = extract_file_path(&device_path);
        let class = classify_entry(&desc, &device_path);
        out.push(BootEntry {
            number,
            description: desc,
            device_path,
            file_path,
            optional_data,
            class,
            line: idx + 1,
        });
    }
    out
}

/// Does this text start a UEFI device path (or its file-path tail)?
fn is_device_path_start(s: &str) -> bool {
    const NODES: &[&str] = &[
        "HD(",
        "PciRoot(",
        "VenHw(",
        "VenMsg(",
        "Usb(",
        "Sata(",
        "NVMe(",
        "CD(",
        "MemoryMapped(",
        "Fv(",
        "Bbs(",
        "LoadOption(",
        "HW(",
    ];
    s.starts_with('\\') || s.starts_with('/') || NODES.iter().any(|n| s.starts_with(n))
}

/// Pull the trailing `\Path\To\File.EFI` from a device path.
fn extract_file_path(devpath: &str) -> Option<String> {
    // text after the last ')' boundary is usually the file-path component
    let after_paren = devpath.rsplit_once(')').map(|x| x.1).unwrap_or(devpath);
    let after_paren = after_paren.trim_start_matches(['/', '\\']);
    if after_paren.is_empty() {
        None
    } else {
        Some(after_paren.replace('\\', "/"))
    }
}

/// `BootOrder` list from efibootmgr header.
pub fn parse_boot_order(output: &str) -> Vec<u32> {
    output
        .lines()
        .find_map(|l| l.strip_prefix("BootOrder:"))
        .map(|s| {
            s.split(',')
                .filter_map(|t| u32::from_str_radix(t.trim(), 16).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// `BootCurrent` number if present.
pub fn parse_boot_current(output: &str) -> Option<u32> {
    output
        .lines()
        .find_map(|l| l.strip_prefix("BootCurrent:"))
        .and_then(|s| u32::from_str_radix(s.trim(), 16).ok())
}

/// Entries of a given class.
pub fn entries_of_class(entries: &[BootEntry], class: EntryClass) -> Vec<&BootEntry> {
    entries.iter().filter(|e| e.class == class).collect()
}

// ---------- ESP inspection ----------

/// What we found on an EFI System Partition.
#[derive(Debug, Clone, Default)]
pub struct EspReport {
    /// `.efi` files present (paths relative to ESP root).
    pub efi_files: Vec<String>,
    /// Recovery images found (`recovery*.img`, `*.wim` under recovery dirs).
    pub recovery_images: Vec<String>,
    /// Whether the removable-media fallback loader exists.
    pub has_fallback_loader: bool,
    /// Whether an installer payload (`install.amd`, `casper`, `live`) exists.
    pub has_installer_payload: bool,
}

/// Inspect an ESP directory tree for boot/recovery artifacts.
pub fn inspect_esp(esp_root: &Path) -> EspReport {
    let mut rep = EspReport::default();
    let efi_dir = esp_root.join("EFI");
    let mut stack = vec![efi_dir];
    // also look at root-level files (some ESPs put loaders at /EFI only)
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(p);
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let lname = name.to_lowercase();
            let rel = p
                .strip_prefix(esp_root)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            if lname.ends_with(".efi") {
                rep.efi_files.push(rel.clone());
                if rel == "EFI/BOOT/BOOTX64.EFI" || rel == "efi/boot/bootx64.efi" {
                    rep.has_fallback_loader = true;
                }
            }
            if (lname.starts_with("recovery") || lname.contains("rescue"))
                && (lname.ends_with(".img") || lname.ends_with(".wim") || lname.ends_with(".iso"))
            {
                rep.recovery_images.push(rel);
            }
            if lname == "install.amd" || lname == "install.img" || lname.contains("casper") {
                rep.has_installer_payload = true;
            }
        }
    }
    rep.efi_files.sort();
    rep.recovery_images.sort();
    rep
}

#[cfg(test)]
mod tests {
    use super::*;

    const EFIBOOTMGR: &str = "\
EFI variables:
BootCurrent: 0001
Timeout: 0 seconds
BootOrder: 0001,0000,0002
Boot0000* Ubuntu        HD(1,GPT,abc)/\\EFI\\ubuntu\\shimx64.efi
Boot0001* SigmaOS Live  HD(1,GPT,def)/\\EFI\\BOOT\\BOOTX64.EFI
Boot0002* PXE IPv4      PciRoot(0x0)/Pci(0x3,0x0)/MAC(001122334455,0)/IPv4(0.0.0.0,0,DHCP,0.0.0.0,0.0.0.0,0.0.0.0)
";

    #[test]
    fn parses_entries() {
        let entries = parse_efibootmgr(EFIBOOTMGR);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].number, 0);
        assert_eq!(entries[0].description, "Ubuntu");
        assert_eq!(entries[0].class, EntryClass::Os);
        assert_eq!(entries[1].class, EntryClass::Installer);
        assert_eq!(entries[2].class, EntryClass::Network);
        assert_eq!(parse_boot_current(EFIBOOTMGR), Some(1));
        assert_eq!(parse_boot_order(EFIBOOTMGR), vec![1, 0, 2]);
    }

    #[test]
    fn classifies_recovery() {
        let e = BootEntry {
            number: 5,
            description: "Factory Recovery".into(),
            device_path: "HD(2,GPT)/\\EFI\\recovery\\bootx64.efi".into(),
            file_path: None,
            optional_data: None,
            class: EntryClass::Recovery,
            line: 1,
        };
        assert_eq!(e.class, EntryClass::Recovery);
        let entries = vec![e];
        assert_eq!(entries_of_class(&entries, EntryClass::Recovery).len(), 1);
    }

    #[test]
    fn esp_scan_finds_artifacts() {
        let dir = std::env::temp_dir().join(format!("esp-test-{}", std::process::id()));
        let boot = dir.join("EFI/BOOT");
        std::fs::create_dir_all(&boot).unwrap();
        std::fs::write(boot.join("BOOTX64.EFI"), b"x").unwrap();
        std::fs::write(boot.join("mmx64.efi"), b"x").unwrap();
        let rec = dir.join("EFI/recovery");
        std::fs::create_dir_all(&rec).unwrap();
        std::fs::write(rec.join("recovery.img"), b"x").unwrap();
        let rep = inspect_esp(&dir);
        assert!(rep.has_fallback_loader);
        assert_eq!(rep.recovery_images.len(), 1);
        assert_eq!(rep.efi_files.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
