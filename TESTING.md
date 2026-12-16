# Testing copiedd

Four layers, from cheapest to most realistic. All run in GitHub Actions (`.github/workflows/`) and most run locally.

| Layer | What it proves | Where | Needs root |
|---|---|---|---|
| Unit tests (`cargo test`) | option building, dd size parsing, lsblk/mount parsing, pipeline plumbing (gzip round-trip), verify mismatch detection | `src/*.rs`, `ci.yml` | no |
| Loop-device integration (`tests/loopback.rs`) | the real worker against real block devices: write, restore (gzip/xz/zstd/bzip2), backup + checksum, clone, verify, dd option pass-through, cancel, every safety refusal, mounted-target handling | `test.yml` job `loopback` | yes |
| GUI smoke (`scripts/gui-smoke.sh`) | the GUI starts under a virtual display, opens a window and draws it (screenshot is uploaded as an artifact) | `test.yml` job `gui-smoke` | no |
| Package install (`cargo deb` + containers) | the `.deb` builds and installs/removes cleanly on Debian 12/13 and Ubuntu 22.04/24.04, has no missing libraries, ships the polkit policy and desktop file | `test.yml` jobs `package`, `install` | no |

## Run locally

```
cargo test                      # unit tests; loop tests skip themselves
./scripts/run-loop-tests.sh     # loop-device tests (uses sudo; needs losetup, jq)
./scripts/run-loop-tests.sh dd_options   # just one test, by name
./scripts/gui-smoke.sh target/debug/copiedd   # needs xvfb xdotool imagemagick
cargo deb                       # then: sudo apt install /tmp/copy-of.deb
```

The loop-device tests only ever write to loop devices they create themselves (`losetup --find`), never to a real drive.
They do briefly create and remove one directory under `/boot` to test the "system drive" refusal.
Apt-install the compressors you want covered (`gzip xz-utils zstd bzip2`) and `e2fsprogs`; tests for missing tools are skipped or reduced.
Use a VM or WSL2 if you would rather not run them on your main install. Some kernels (e.g. old WSL) have no loop support; `sudo losetup -f` tells you.

## What is deliberately NOT covered

* Real USB hardware, SD readers, and polkit's password dialog (needs a human and a desktop session).
* Wayland-specific behaviour. The smoke test uses X11 (Xvfb).
* Distros other than the four in the install matrix. Add a line to the `matrix.image` list in `test.yml` to extend it.

## When a test fails

* `first difference at byte offset N` - the device or file content differs from what was sent; N is the first bad byte.
* `job unexpectedly succeeded (wanted refusal containing ...)` - a safety check stopped working. Treat as a release blocker.
* `cancel ... finished before the cancel landed` - the workload got too fast; make the copy slower in that test (smaller `bs`).
* GUI smoke fails: download the `gui-smoke` artifact from the run (`startup.png`, `app.log`).
