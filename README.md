# copiedd

A simple GUI for `dd`, written in Rust (egui). Debian-based systems first, will package for other systems when I have time.

* **Write image**: ISO/IMG file to a drive (compressed `.gz .xz .zst .bz2` images work too)
* **Backup**: drive to image file, optional gzip/xz/zstd/bzip2 compression and SHA-256 file
* **Restore**: backup image (plain or compressed) back to a drive
* **Clone**: drive to drive
* Plain checkboxes for every GNU dd option: `bs ibs obs cbs count skip seek`, all `conv=`, `iflag=`, `oflag=` flags and `status=`
  (hover for the description; conflicting `conv` flags switch each other off). The exact command is shown under *Show advanced dd options*.
* Optional read-back **verify** after write/restore/clone

## Build (Debian / Ubuntu)

    sudo apt install build-essential pkg-config libgtk-3-dev libxkbcommon-dev libwayland-dev libx11-dev
    # Rust 1.85+  (rustup, or `sudo apt install cargo` on a recent release)
    cargo build --release
    cargo test

Runtime needs: `dd`, `lsblk`, `blockdev`, `umount`, `sync` (coreutils / util-linux), `pkexec` (package `pkexec`, or `policykit-1` on older releases),
and `gzip xz-utils zstd bzip2` only for the compression formats you use.

## Install

    sudo make install          # /usr/bin/copiedd + polkit policy + desktop entry

The polkit policy only applies to `/usr/bin/copiedd`. Running straight from `target/release/` still works; you just get the generic pkexec prompt.

## How it works

The GUI never runs as root. When you press START it runs `pkexec copiedd --worker`, sends the job as one JSON line and reads progress events back,
so there is one password prompt per job. The worker builds the pipeline (`[decompressor] -> dd -> [compressor]`) without a shell, parses
`status=progress`, verifies, and hands created files back to your user.

Safety rules enforced in the worker (not just the GUI):

* never writes to a drive that holds `/`, `/boot`, `/usr`, `/var`, `/home`, swap or a live-USB medium
* targets must be block devices; image bigger than target and clone to a smaller drive are refused
* mounted partitions on the target are unmounted first (or the job is refused)
* a destructive-action confirmation is shown first; closing the window is blocked while a job runs; cancelling kills dd

## Not done yet

Untested on real hardware by the author of this scaffold (only the pipeline, option building and verify logic have unit tests). Try it on a spare USB stick first.
Other distros: needs checking against their package names and polkit setup (Fedora/Arch package `polkit`; the policy file path is the same).
