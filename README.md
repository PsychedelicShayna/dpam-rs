# DPAM (Disk Partition Auto Mount)

The benefits partition UUID aliasing, as well as the point of symlink aliasing and this whole idea in general, is much more obvious when watching it in action.

[![asciicast](https://asciinema.org/a/HqM3F2x5RQFCLcbJQopvgGISO.svg)](https://asciinema.org/a/HqM3F2x5RQFCLcbJQopvgGISO)

This is a quirky little utility. It addresses a problem I have constantly, where upon restarting my system with around 6 disks inserted constantly (some internal, some external), they often have their names swapped around.

This even happens my boot drive, since I have two 2TB M.2. SSD's, and which one is which alternates between.

- /dev/nvme0n1
- /dev/nvme0n1p1
- /dev/nvme1n1
- /dev/nvme1n1p1
- /dev/nvme1n1p2

Not to mention the rest of the disk I have plugged in..

- /dev/sda
- /dev/sda1
- /dev/sda2
- /dev/sda3
- /dev/sdb
- /dev/sdb1
- /dev/sdb2
- /dev/sdc
- /dev/sdc1
- /dev/sdd
- /dev/sde
- /dev/sdf
- /dev/sdg
- /dev/sdh
- /dev/sdh1
- /dev/sdi
- /dev/sdi1


What's annoying is having to identify which one is which via `fdisk -l` every time. This is a solution to that, by allowing you to define an alias that's tied to the partition's physical UUID, which remains static.

This must always be executed as root via `sudo`, as the aliases are stored relative to the user, and `root` permissions are required for `mount`, `umount`, and several other operations. I recommend wrapping this in a simple Bash script:

```bash
#!/bin/bash
sudo /usr/local/bin/dpam.bin "$@"
```

## Examples & Usage

Let's start with this one.

```
dpam def efi /dev/nvme1n1p1 
```

This creates an alias called "efi" stored in a `.json` file, that stores the UUID of the partition `/dev/nvme1n1p1`, regardless if the name changes on the next reboot. From now on, to `dpam` "efi" means __the EFI partition, always__.

You can optionally also add a description and tags to an alias, to make the contents of the disk easier to identify when running `dpam list` to view your defined aliases.
```
dpam def efi /dev/nvme1n1p1 "An optional description" "optional,tags"
```

Once an alias is defined, the stored UUID can be used with other commands to find the correct device under `/dev`, the correct partition, and automatically mount it under a fixed known mountpoint `/mnt/alias/<name>` -- whatever name you choose for the alias, is represented as a folder in `/mnt/alias`, and will always be mounted there.

This mounts it to `/mnt/alias/efi`
```
dpam m efi  
```

This unmounts it
```
dpam u efi
```

That means you can reliably point programs to paths on other disks by pointing them to the corresponding alias in /mnt/alias/ that you've defined, without worrying about having to mount the correct device and partition number.
You can also cd to any of those alases, as `dpam go` spits out a `cd /mnt/alias/<name>` that you can eval with your shell (Fish in my case).
```
eval (dpam go efi)
```

To view the aliases you have defined:
```
dpam list
```


If your device path doesn't start with a `/` then it turns into a symlink, and the first part of the path is treated as the name of another alias.
First, let's say we have a drive full of data, including Steam games.
```
dpam def datadrive /dev/sdf3 "Contains lots of data"
```

That then allows you to do the following
```
dpam def steamgames datadrive/gaming/launchers/Steam/steamapps/common "Steam Game Folder" "games,steam"
```

Attempting to `eval (dpam go steamgames)` while `/dev/sdf3` is unmounted, will automatically:
- Automatically find the drive and partition associated with the UUID aliased to "datadrive"
- Mount that partition to /mnt/alias/datadrive
- Refresh or create the symlink /mnt/sym/steamgames which points to /mnt/alias/datadrive/gaming/launchers/Steam/steamapps/common

The lack of a `/` is what separates an alias to a partition vs an alias to a folder within a partition (via a symbolic link)

