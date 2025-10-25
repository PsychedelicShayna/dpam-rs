// src/main.rs
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::os::unix::fs as unix_fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Serialize, Deserialize, Clone)]
struct Partition {
    partuuid: String,
    filesystem: Option<String>,
    description: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct SymLink {
    target_alias: String,
    rel_path: String,
    description: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct Config {
    #[serde(default)]
    partitions: HashMap<String, Partition>,
    #[serde(default)]
    symlinks: HashMap<String, SymLink>,
}

impl Config {
    /// Resolve an alias into the base partition alias (following symlink chain).
    fn get_base_partition(&self, alias: &str) -> Option<String> {
        if self.partitions.contains_key(alias) {
            return Some(alias.to_string());
        }
        // follow symlink chain, protecting against infinite loops by tracking visited aliases
        let mut visited = std::collections::HashSet::new();
        let mut current = alias;
        while let Some(sym) = self.symlinks.get(current) {
            if !visited.insert(current.to_string()) {
                // loop detected
                return None;
            }
            current = &sym.target_alias;
            if self.partitions.contains_key(current) {
                return Some(current.to_string());
            }
        }
        None
    }

    /// Get full filesystem path for an alias: /mnt/alias/<base> plus any relative path from symlinks.
    fn get_full_path(&self, alias: &str) -> Option<PathBuf> {
        // We will follow symlink chain building rel paths.
        let mut rel_components: Vec<String> = Vec::new();
        let mut current = alias;
        let mut visited = std::collections::HashSet::new();

        loop {
            if visited.contains(current) {
                // loop
                return None;
            }
            visited.insert(current.to_string());

            if self.partitions.contains_key(current) {
                let base = PathBuf::from("/mnt/alias").join(current);
                // append reversed components
                let mut path = base;
                for comp in rel_components.iter().rev() {
                    if !comp.is_empty() {
                        path = path.join(comp);
                    }
                }
                return Some(path);
            } else if let Some(sym) = self.symlinks.get(current) {
                if !sym.rel_path.is_empty() {
                    rel_components.push(sym.rel_path.clone());
                }
                current = &sym.target_alias;
            } else {
                return None;
            }
        }
    }
}

/// Run a command and return trimmed stdout as a String. Includes stderr on failure.
fn run_command(cmd: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("Failed to spawn command: {cmd} {args:?}"))?;

    // Convert stdout/stderr without panicking on invalid UTF-8.
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() {
        // prefer stderr, fall back to status code
        let msg = if !stderr.is_empty() {
            stderr
        } else {
            format!(
                "Command {:?} exited with status {:?}",
                cmd,
                output.status.code()
            )
        };
        Err(anyhow!(msg))
    } else {
        Ok(stdout)
    }
}

/// Find `/dev/<name>` by PARTUUID using lsblk. Returns None if not found or lsblk fails.
fn find_device_by_partuuid(partuuid: &str) -> Option<PathBuf> {
    // try to use lsblk -P for robust parsing if available
    if let Ok(output) = run_command("lsblk", &["-P", "-o", "NAME,PARTUUID"]) {
        // example line: NAME="sda1" PARTUUID="...-01"
        for line in output.lines() {
            let mut name_opt: Option<String> = None;
            let mut partuuid_opt: Option<String> = None;
            for kv in line.split_whitespace() {
                if let Some(eq) = kv.find('=') {
                    let (k, v) = kv.split_at(eq);
                    // v starts with '='
                    let val = v.trim_start_matches('=').trim_matches('"');
                    match k {
                        "NAME" => name_opt = Some(val.to_string()),
                        "PARTUUID" => partuuid_opt = Some(val.to_string()),
                        _ => {}
                    }
                }
            }
            if let (Some(name), Some(pu)) = (name_opt, partuuid_opt) {
                if pu == partuuid {
                    return Some(PathBuf::from("/dev").join(name));
                }
            }
        }
    }

    // Fallback to older parsing (space separated)
    let output = Command::new("lsblk")
        .args(["-o", "NAME,PARTUUID", "-n", "--raw"].as_slice())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let out = String::from_utf8_lossy(&output.stdout);
    for line in out.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 2 && parts[1] == partuuid {
            return Some(PathBuf::from("/dev").join(parts[0]));
        }
    }
    None
}

/// Return the mountpoint for a device (e.g. "/dev/sda1" -> "/mnt/whatever").
fn get_mountpoint(device: &Path) -> Option<String> {
    // lsblk -no MOUNTPOINT /dev/XXX
    match run_command(
        "lsblk",
        &["-o", "MOUNTPOINT", "-n", device.to_str().unwrap_or("")],
    ) {
        Ok(s) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// Check if `device` is mounted at exactly `expected` path.
fn is_mounted(device: &Path, expected: &Path) -> bool {
    if let Some(mp) = get_mountpoint(device) {
        if let Ok(p) = PathBuf::from(mp).canonicalize() {
            if let Ok(expected_can) = expected.canonicalize() {
                return p == expected_can;
            }
            return p == expected;
        }
    }
    false
}

/// Mount a device at a mountpoint (creates mountpoint dir). Uses sudo mount.
/// If filesystem is Some, passes -t <fstype>.
fn mount_partition(device: &Path, mountpoint: &Path, filesystem: &Option<String>) -> Result<()> {
    fs::create_dir_all(mountpoint).with_context(|| {
        format!(
            "Failed to create mountpoint directory {}",
            mountpoint.display()
        )
    })?;

    let mut args: Vec<&str> = Vec::new();
    args.push("mount");
    if let Some(fs_type) = filesystem {
        args.push("-t");
        args.push(fs_type.as_str());
    }
    args.push(
        device
            .to_str()
            .ok_or_else(|| anyhow!("Invalid device path"))?,
    );
    args.push(
        mountpoint
            .to_str()
            .ok_or_else(|| anyhow!("Invalid mountpoint path"))?,
    );

    // Use sudo to escalate if necessary
    run_command("sudo", &args).with_context(|| {
        format!(
            "Failed to mount {} at {}",
            device.display(),
            mountpoint.display()
        )
    })?;
    Ok(())
}

/// Return human readable used/size string from `df -h <mountpoint>` like "10G/100G".
/// Returns None if df fails or parsing fails.
fn get_space(mountpoint: &Path) -> Option<String> {
    let mp_str = mountpoint.to_str()?;
    let out = run_command("df", &["-h", mp_str]).ok()?;
    let mut lines = out.lines();
    // skip header
    let _header = lines.next()?;
    if let Some(line) = lines.next() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        // typical columns: Filesystem Size Used Avail Use% Mounted on
        if parts.len() >= 3 {
            let used = parts[2];
            let total = parts[1];
            return Some(format!("{used}/{total}"));
        }
    }
    None
}

/// Ensure alias is mounted and return the mountpoint path. Follows symlinks to base partition.
fn ensure_mounted(config: &Config, alias: &str) -> Result<PathBuf> {
    let base = config
        .get_base_partition(alias)
        .ok_or(anyhow!("No base partition for alias '{alias}'"))?;

    let part = config
        .partitions
        .get(&base)
        .ok_or(anyhow!("Partition entry for '{base}' disappeared"))?;

    let device = find_device_by_partuuid(&part.partuuid)
        .ok_or_else(|| anyhow!("Device for PARTUUID {} not found", part.partuuid))?;

    let mountpoint = PathBuf::from("/mnt/alias").join(&base);
    if !is_mounted(&device, &mountpoint) {
        mount_partition(&device, &mountpoint, &part.filesystem)?;
    }
    Ok(mountpoint)
}

/// Create a filesystem symlink under /mnt/sym/<alias> that points to the resolved path.
/// If an existing entry exists, it will be removed (file, symlink, or empty dir). Non-empty dir will error.
fn create_symlink(config: &Config, alias: &str) -> Result<PathBuf> {
    let full = config
        .get_full_path(alias)
        .ok_or_else(|| anyhow!("Unable to resolve full path for alias '{alias}'"))?;

    let sym_root = PathBuf::from("/mnt/sym");
    let sym_path = sym_root.join(alias);

    if let Some(parent) = sym_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create parent for {}", sym_path.display()))?;
    }

    // If path exists remove it if appropriate.
    if sym_path.exists() {
        let metadata = fs::symlink_metadata(&sym_path)
            .with_context(|| format!("Failed to inspect existing {}", sym_path.display()))?;
        if metadata.file_type().is_symlink() || metadata.is_file() {
            fs::remove_file(&sym_path)
                .with_context(|| format!("Failed to remove existing {}", sym_path.display()))?;
        } else if metadata.is_dir() {
            // refuse to remove non-empty directories
            let is_empty = fs::read_dir(&sym_path)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false);
            if is_empty {
                fs::remove_dir(&sym_path).with_context(|| {
                    format!("Failed to remove existing directory {}", sym_path.display())
                })?;
            } else {
                return Err(anyhow!(
                    "Refusing to overwrite non-empty directory {}",
                    sym_path.display()
                ));
            }
        } else {
            // other file types: try remove_file
            fs::remove_file(&sym_path).with_context(|| {
                format!(
                    "Failed to remove existing special file {}",
                    sym_path.display()
                )
            })?;
        }
    }

    unix_fs::symlink(&full, &sym_path).with_context(|| {
        format!(
            "Failed to create symlink {} -> {}",
            sym_path.display(),
            full.display()
        )
    })?;

    Ok(sym_path)
}

/// Command handlers
fn cmd_def(config: &mut Config, args: &[String]) {
    if args.len() < 2 {
        println!("Usage: dpam def <alias> <path> [desc] [tags]");
        return;
    }
    let alias = args[0].trim().to_string();
    let path = args[1].trim().to_string();
    let desc = args.get(2).cloned();

    let tags = args
        .get(3)
        .map(|s| s.split(',').map(|t| t.trim().to_string()).collect())
        .unwrap_or_default();

    if config.partitions.contains_key(&alias) || config.symlinks.contains_key(&alias) {
        println!("Alias {alias} already exists");
        return;
    }

    if path.starts_with("/dev/") {
        // device -> record PARTUUID and fstype
        match run_command("lsblk", &["-o", "PARTUUID", "-n", &path]) {
            Ok(puuid) if !puuid.is_empty() => {
                let fstype = run_command("lsblk", &["-o", "FSTYPE", "-n", &path])
                    .ok()
                    .and_then(|s| if s.is_empty() { None } else { Some(s) });
                config.partitions.insert(
                    alias.clone(),
                    Partition {
                        partuuid: puuid,
                        filesystem: fstype,
                        description: desc,
                        tags,
                    },
                );

                println!("Defined partition {alias}");
            }
            _ => {
                println!("No PARTUUID for {path}");
            }
        }
    } else {
        // symlink format: <target>/<optional/rel/path>
        let mut parts = path.splitn(2, '/');
        let target = parts.next().unwrap_or("").to_string();
        let rel_path = parts.next().unwrap_or("").to_string();

        if !config.partitions.contains_key(&target) && !config.symlinks.contains_key(&target) {
            println!("Target alias {target} not found");
            return;
        }

        config.symlinks.insert(
            alias.clone(),
            SymLink {
                target_alias: target,
                rel_path,
                description: desc,
                tags,
            },
        );

        println!("Defined symlink {alias}");
    }
}

fn cmd_list(config: &Config) {
    println!(
        "{:<15} {:<8} {:<8} {:<10} {:<25} {:<30} {:<30} Path/Device",
        "Alias", "Type", "Present", "Mounted", "Space", "Description", "Tags"
    );

    // list partitions sorted
    let mut parts: Vec<_> = config.partitions.iter().collect();
    parts.sort_by_key(|(k, _)| *k);

    for (alias, part) in parts {
        let device = find_device_by_partuuid(&part.partuuid);
        let present = if device.is_some() { "Yes" } else { "No" };
        let mountpoint = PathBuf::from("/mnt/alias").join(alias);
        let mounted =
            device
                .as_ref()
                .and_then(|d| get_mountpoint(d))
                .map_or("No".to_string(), |mp| {
                    if mp == mountpoint.to_str().unwrap_or_default() {
                        "Yes".to_string()
                    } else {
                        format!("No (mounted {mp})")
                    }
                });

        let space = device
            .as_ref()
            .and_then(|d| get_mountpoint(d).and_then(|mp| get_space(Path::new(&mp))))
            .or_else(|| get_space(&mountpoint))
            .unwrap_or_else(|| "N/A".to_string());

        let desc = part.description.as_deref().unwrap_or("");
        let tags = part.tags.join(",");

        let dev_str = device
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "N/A".to_string());

        println!(
            "{:<15} {:<8} {:<8} {:<10} {:<25} {:<30} {:<30} {}",
            alias, "part", present, mounted, space, desc, tags, dev_str
        );
    }

    // list symlinks sorted
    let mut syms: Vec<_> = config.symlinks.iter().collect();

    syms.sort_by_key(|(k, _)| *k);

    for (alias, sym) in syms {
        let present = config
            .get_base_partition(alias)
            .map(|base| {
                find_device_by_partuuid(&config.partitions[&base].partuuid)
                    .map(|_| "Yes".to_string())
                    .unwrap_or_else(|| "No".to_string())
            })
            .unwrap_or_else(|| "No".to_string());

        let sym_path = PathBuf::from("/mnt/sym").join(alias);
        let mounted = if sym_path.exists() { "Yes" } else { "No" };
        let desc = sym.description.as_deref().unwrap_or("");
        let tags = sym.tags.join(",");
        println!(
            "{:<15} {:<8} {:<8} {:<10} {:<25} {:<30} {:<30} {}",
            alias,
            "sym",
            present,
            mounted,
            "N/A",
            desc,
            tags,
            sym_path.display()
        );
    }
}

fn cmd_go(config: &Config, args: &[String]) {
    if args.is_empty() {
        println!("Usage: dpam go <alias>");
        return;
    }
    let alias = &args[0];
    match ensure_mounted(config, alias) {
        Ok(_) => {
            if config.symlinks.contains_key(alias) {
                if let Err(e) = create_symlink(config, alias) {
                    println!("Error creating symlink: {e}");
                    return;
                }


                // Change working directory of the shell
                println!("cd /mnt/sym/{alias}");
            } else {
                println!("cd /mnt/alias/{alias}");
            }
        }

        Err(e) => println!("Error: {e}"),
    }
}

fn cmd_m(config: &Config, args: &[String]) {
    if args.is_empty() {
        println!("Usage: dpam m <alias>");
        return;
    }
    let alias = &args[0];
    match ensure_mounted(config, alias) {
        Ok(_) => {
            if config.symlinks.contains_key(alias) {
                if let Err(e) = create_symlink(config, alias) {
                    println!("Error creating symlink: {e}");
                    return;
                }
            }

            println!("Mounted {alias}");
        }

        Err(e) => println!("Error: {e}"),
    }
}

fn cmd_u(config: &Config, args: &[String]) {
    if args.is_empty() {
        println!("Usage: dpam u <alias>");
        return;
    }
    let alias = &args[0];
    if !config.partitions.contains_key(alias) {
        println!("Can only unmount partitions");
        return;
    }
    let mp = PathBuf::from("/mnt/alias").join(alias);
    let part = &config.partitions[alias];
    if let Some(device) = find_device_by_partuuid(&part.partuuid) {
        if let Some(curr_mp) = get_mountpoint(&device) {
            if curr_mp == mp.to_str().unwrap_or_default() {
                match run_command("sudo", &["umount", mp.to_str().unwrap_or_default()]) {
                    Ok(_) => println!("Unmounted {alias}"),
                    Err(e) => println!("Error: {e}"),
                }
                return;
            }
        }
    }

    println!("{alias} not mounted");
}

fn cmd_rm(config: &mut Config, args: &[String]) {
    if args.is_empty() {
        println!("Usage: dpam rm <alias>");
        return;
    }
    let alias = &args[0];

    if config.partitions.remove(alias).is_some() {
        println!("Removed partition alias {alias}");
        return;
    }

    if config.symlinks.remove(alias).is_some() {
        let sym_path = PathBuf::from("/mnt/sym").join(alias);
        let _ = fs::remove_file(sym_path);
        println!("Removed symlink alias {alias}");
        return;
    }

    println!("Alias {alias} not found");
}

fn load_config(path: &Path) -> Result<Config> {
    if !path.exists() {
        return Ok(Config::default());
    }
    let contents = fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file {}", path.display()))?;
    serde_json::from_str(&contents)
        .with_context(|| {
            format!(
                "Failed to parse JSON config ({}). The file may be corrupted.",
                path.display()
            )
        })
        .or_else(|e| {
            // If parse fails, offer a safer fallback: back up the broken file and return default
            let backup = path.with_extension("json.broken");
            let _ = fs::copy(path, &backup);
            eprintln!(
                "Warning: corrupted config saved to {}: {}",
                backup.display(),
                e
            );
            Ok(Config::default())
        })
}

fn save_config(path: &Path, config: &Config) -> Result<()> {
    let json = serde_json::to_string_pretty(config)?;
    fs::write(path, json)
        .with_context(|| format!("Failed to write config to {}", path.display()))?;
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        println!("Usage: dpam <def|list|go|m|u|rm> ...");
        return Ok(());
    }

    // Ensure basic mount points exist (best effort)
    let _ = fs::create_dir_all("/mnt/alias");
    let _ = fs::create_dir_all("/mnt/sym");

    let home = env::var("HOME").context("HOME environment variable not set")?;
    let config_dir = PathBuf::from(home).join(".config").join("dpam");
    fs::create_dir_all(&config_dir)
        .with_context(|| format!("Failed to create config dir {}", config_dir.display()))?;
    let config_file = config_dir.join("config.json");

    let mut config = load_config(&config_file)?;

    let cmd = &args[1];
    let subargs = &args[2..];

    match cmd.as_str() {
        "def" => cmd_def(&mut config, subargs),
        "list" => cmd_list(&config),
        "go" => cmd_go(&config, subargs),
        "m" => cmd_m(&config, subargs),
        "u" => cmd_u(&config, subargs),
        "rm" => cmd_rm(&mut config, subargs),
        unknown => println!("Unknown command: {unknown}"),
    }

    save_config(&config_file, &config)?;
    Ok(())
}
