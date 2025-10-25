use anyhow as ah;
use serde::*;
use serde_json;
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::process::exit;

#[derive(Serialize, Deserialize, Clone)]
struct Partition {
    partuuid: String,
    filesystem: Option<String>,
    description: Option<String>,
    tags: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct SymLink {
    target_alias: String,
    rel_path: String,
    description: Option<String>,
    tags: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Config {
    partitions: HashMap<String, Partition>,
    symlinks: HashMap<String, SymLink>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            partitions: HashMap::new(),
            symlinks: HashMap::new(),
        }
    }
}

fn run_command(args: &[&str]) -> ah::Result<String> {
    let output = Command::new(args[0])
        .args(&args[1..])
        .output()
        .map_err(|e| e.to_string())
        .unwrap();

    if !&output.status.success() {
        let str: String = String::from_utf8_lossy(&output.stderr).to_string();
        ah::bail!(str);
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn find_device_by_partuuid(partuuid: &str) -> Option<String> {
    let output = Command::new("lsblk")
        .args(["-o", "NAME,PARTUUID", "-n", "--raw"])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let lines = String::from_utf8_lossy(&output.stdout);

    for line in lines.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();

        if parts.len() == 2 && parts[1] == partuuid {
            return Some(format!("/dev/{}", parts[0]));
        }
    }
    None
}

fn get_mountpoint(device: &str) -> Option<String> {
    match run_command(&["lsblk", "-o", "MOUNTPOINT", "-n", device]) {
        Ok(s) if !s.is_empty() => Some(s),
        _ => None,
    }
}

fn is_mounted(device: &str, expected: &str) -> bool {
    if let Some(mp) = get_mountpoint(device) {
        mp == expected
    } else {
        false
    }
}

fn mount_partition(device: &str, mountpoint: &str, filesystem: &Option<String>) -> ah::Result<()> {
    // Ensure mountpoint/device exists.

    let mut cmd: Vec<&str> = vec!["sudo", "mount"];

    if let Some(fs) = filesystem {
        cmd.push("-t");
        cmd.push(fs);
    }

    cmd.push(device);
    cmd.push(mountpoint);

    run_command(&cmd)?;

    ah::Ok(())
}

fn get_space(mountpoint: &str) -> String {
    match run_command(&["df", "-h", mountpoint]) {
        Ok(o) => {
            let lines: Vec<&str> = o.lines().collect();
            if lines.len() > 1 {
                let parts: Vec<&str> = lines[1].split_whitespace().collect();
                if parts.len() >= 3 {
                    return format!("{}/{}", parts[2], parts[1]);
                }
            }
            "N/A".to_string()
        }
        _ => "N/A".to_string(),
    }
}

fn get_base_partition(config: &Config, alias: &str) -> Option<String> {
    if config.partitions.contains_key(alias) {
        return Some(alias.to_string());
    }

    if let Some(sym) = config.symlinks.get(alias) {
        return get_base_partition(config, &sym.target_alias);
    }

    None
}

fn get_full_path(config: &Config, alias: &str) -> Option<PathBuf> {
    if config.partitions.contains_key(alias) {
        Some(PathBuf::from("/mnt/alias").join(alias))
    } else if let Some(sym) = config.symlinks.get(alias) {
        if let Some(target_p) = get_full_path(config, &sym.target_alias) {
            let mut p = target_p;
            if !sym.rel_path.is_empty() {
                p = p.join(&sym.rel_path);
            }
            Some(p)
        } else {
            None
        }
    } else {
        None
    }
}

fn ensure_mounted(config: &Config, alias: &str) -> ah::Result<PathBuf> {
    let base = get_base_partition(config, alias).ok_or(ah::anyhow!("No base partition"))?;

    let part = config.partitions.get(&base).unwrap();

    let device_opt = find_device_by_partuuid(&part.partuuid);

    let device = device_opt.ok_or(ah::anyhow!("Device not found"))?;
    let mountpoint = PathBuf::from("/mnt/alias").join(&base);

    fs::create_dir_all(&mountpoint)?;

    let expected = mountpoint
        .to_str()
        .ok_or(ah::anyhow!("Invalid path"))?
        .to_string();

    if !is_mounted(&device, &expected) {
        mount_partition(&device, &expected, &part.filesystem)?;
    }

    ah::Ok(mountpoint)
}

fn create_symlink(config: &Config, alias: &str) -> ah::Result<()> {
    if !config.symlinks.contains_key(alias) {
        return Ok(());
    }

    let full_path = get_full_path(config, alias).ok_or(ah::anyhow!("Full path not found"))?;
    dbg!(&full_path);

    let sym_path = PathBuf::from("/mnt/sym").join(alias);
    dbg!(&sym_path);

    fs::create_dir_all(sym_path.parent().unwrap())?;

    if sym_path.exists() {
        fs::remove_file(&sym_path)?;
    }

    if sym_path.exists() {
        eprintln!("Symlink path {} already exists", sym_path.display());
        exit(1);
    }

    std::os::unix::fs::symlink(full_path, sym_path).map_err(|e| ah::anyhow!(e))?;

    Ok(())
}

fn cmd_def(config: &mut Config, args: &[String]) {
    if args.len() < 2 {
        println!("Usage: dpam def <alias> <path> [desc] [tags]");
        return;
    }

    let alias = args[0].clone();
    let path = args[1].clone();

    let desc = if args.len() > 2 {
        Some(args[2].clone())
    } else {
        None
    };

    let tags = if args.len() > 3 {
        args[3].split(',').map(|s| s.to_string()).collect()
    } else {
        vec![]
    };

    if config.partitions.contains_key(&alias) || config.symlinks.contains_key(&alias) {
        println!("Alias {} already exists", alias);
        return;
    }

    if path.starts_with("/dev/") {
        let partuuid_out = run_command(&["lsblk", "-o", "PARTUUID", "-n", &path]);

        let partuuid = match partuuid_out {
            Ok(u) if !u.is_empty() => u,
            _ => {
                println!("No PARTUUID for {}", path);
                return;
            }
        };
        let filesystem = match run_command(&["lsblk", "-o", "FSTYPE", "-n", &path]) {
            Ok(f) if !f.is_empty() => Some(f),
            _ => None,
        };
        config.partitions.insert(
            alias.clone(),
            Partition {
                partuuid,
                filesystem,
                description: desc,
                tags,
            },
        );
        println!("Defined partition {}", alias);
    } else {
        let parts: Vec<&str> = path.splitn(2, '/').collect();
        let target = parts[0].to_string();
        let rel_path = if parts.len() > 1 {
            parts[1].to_string()
        } else {
            String::new()
        };
        if !config.partitions.contains_key(&target) && !config.symlinks.contains_key(&target) {
            println!("Target alias {} not found", target);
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
        println!("Defined symlink {}", alias);
    }
}

fn cmd_list(config: &Config) {
    println!(
        "{:<15} {:<10} {:<8} {:<8} {:<25} {:<30} {:<30} {:<30} {}",
        "Alias",
        "Type",
        "Present",
        "Mounted",
        "Space",
        "Description",
        "Tags",
        "Mountpoint",
        "Device"
    );

    // Sortable hashmap 
    let mut aliases: Vec<&String> = config.partitions.keys().collect();
    aliases.sort();

    for alias in aliases {
        let part = &config.partitions[alias];

        let device = find_device_by_partuuid(&part.partuuid);
        let present = if device.is_some() { "Yes" } else { "No" };

        let space_for_sure = get_space(device.as_deref().unwrap_or("/dev/null"));

        let mut mounted = "No";
        let mut space = "N/A".to_string();

        if let Some(dev) = &device {
            space = get_space(&format!("/dev/{}", dev));

            if let Some(mp) = get_mountpoint(&dev) {
                let expected = format!("/mnt/alias/{}", alias);

                if mp == expected {
                    mounted = "Yes";
                    space = get_space(&mp);
                }
            }
        }

        let desc: &String = if let Some(d) = &part.description {
            d
        } else {
            &"".to_string()
        };

        let tags = part.tags.join(",");

        println!(
            "{:<15} {:<10} {:<8} {:<8} {:<25} {:<30} {:<30} {:<30} {}",
            alias,
            "part",
            present,
            mounted,
            // space,
            space_for_sure,
            desc,
            tags,
            format!("/mnt/alias/{}", alias),
            &device.unwrap_or("N/A".to_string())
        );
    }

    for (alias, sym) in &config.symlinks {
        let present = if let Some(base) = get_base_partition(config, alias) {
            if find_device_by_partuuid(&config.partitions[&base].partuuid).is_some() {
                "Yes"
            } else {
                "No"
            }
        } else {
            "No"
        };

        let sym_path = format!("/mnt/sym/{}", alias);
        let mounted = if PathBuf::from(&sym_path).exists() {
            "Yes"
        } else {
            "No"
        };

        let space = "N/A";
        let desc = if let Some(d) = &sym.description {
            d
        } else {
            &"".to_string()
        };
        // let desc = sym.description.as_ref().unwrap_or(&String::new());
        let tags = sym.tags.join(",");
        println!(
            "{:<15} {:<10} {:<8} {:<8} {:<25} {:<30} {:<30} {}",
            alias, "sym", present, mounted, space, desc, tags, sym_path
        );
    }
}

fn cmd_go(config: &Config, args: &[String]) {
    if args.is_empty() {
        println!("Usage: dpam go <alias>");
        return;
    }
    let alias = &args[0];
    if let Err(e) = ensure_mounted(config, alias) {
        println!("{}", e);
        return;
    }
    let path: String;

    if config.symlinks.contains_key(alias) {
        if let Err(e) = create_symlink(config, alias) {
            println!("{}", e);
            return;
        }
        path = format!("/mnt/sym/{}", alias);
    } else {
        path = format!("/mnt/alias/{}", alias);
    }

    println!("cd {}", path);
}

fn cmd_m(config: &Config, args: &[String]) {
    if args.is_empty() {
        println!("Usage: dpam m <alias>");
        return;
    }
    let alias = &args[0];
    if let Err(e) = ensure_mounted(config, alias) {
        println!("{}", e);
        return;
    }
    if config.symlinks.contains_key(alias) {
        if let Err(e) = create_symlink(config, alias) {
            println!("{}", e);
            return;
        }
    }
    println!("Mounted {}", alias);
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
    let mp = format!("/mnt/alias/{}", alias);
    let part = &config.partitions[alias];
    if let Some(device) = find_device_by_partuuid(&part.partuuid) {
        if let Some(curr_mp) = get_mountpoint(&device) {
            if curr_mp == mp {
                if let Err(e) = run_command(&["sudo", "umount", &mp]) {
                    println!("Error: {}", e);
                    return;
                }
                println!("Unmounted {}", alias);
                return;
            }
        }
    }
    println!("{} not mounted", alias);
}

fn cmd_rm(config: &mut Config, args: &[String]) {
    if args.is_empty() {
        println!("Usage: dpam rm <alias>");
        return;
    }
    let alias = &args[0];
    if config.partitions.remove(alias).is_some() {
        println!("Removed partition alias {}", alias);
        return;
    }
    if let Some(_) = config.symlinks.remove(alias) {
        let sym_path = PathBuf::from("/mnt/sym").join(alias);
        let _ = fs::remove_file(sym_path);
        println!("Removed symlink alias {}", alias);
        return;
    }
    println!("Alias {} not found", alias);
}

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        println!("Usage: dpam <def|list|go|m|u|rm> ...");
        return Ok(());
    }
    let _ = fs::create_dir_all("/mnt/alias");
    let _ = fs::create_dir_all("/mnt/sym");
    let home = env::var("HOME").expect("HOME not set");
    let config_dir = PathBuf::from(home).join(".config").join("dpam");
    let _ = fs::create_dir_all(&config_dir);
    let config_file = config_dir.join("config.json");
    let mut config: Config = if config_file.exists() {
        let contents = fs::read_to_string(&config_file)?;
        serde_json::from_str(&contents).unwrap_or_default()
    } else {
        Config::default()
    };
    let cmd = &args[1];
    let subargs = &args[2..];
    match cmd.as_str() {
        "def" => cmd_def(&mut config, subargs),
        "list" => cmd_list(&config),
        "go" => cmd_go(&config, subargs),
        "m" => cmd_m(&config, subargs),
        "u" => cmd_u(&config, subargs),
        "rm" => cmd_rm(&mut config, subargs),
        _ => println!("Unknown command"),
    }
    let json = serde_json::to_string_pretty(&config).unwrap();
    fs::write(config_file, json)?;
    Ok(())
}
