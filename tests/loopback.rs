//! End-to-end tests: drive the real `copiedd --worker` against loop devices.
//!
//! These need root and real block devices, so they are skipped unless
//! `COPIEDD_LOOP_TESTS=1` is set and the tests run as root. Run them with:
//!
//!     scripts/run-loop-tests.sh
//!
//! Always use `--test-threads=1`: several tests look for stray `dd` processes.

use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_copiedd");
const MIB: usize = 1 << 20;

/// (tool, serde name of Compression, file extension)
const FORMATS: &[(&str, &str, &str)] = &[
    ("gzip", "Gzip", ".gz"),
    ("xz", "Xz", ".xz"),
    ("zstd", "Zstd", ".zst"),
    ("bzip2", "Bzip2", ".bz2"),
];

macro_rules! require_loop {
    () => {
        if !loop_tests_enabled() {
            eprintln!("SKIPPED: set COPIEDD_LOOP_TESTS=1 and run as root to enable");
            return;
        }
    };
}

fn loop_tests_enabled() -> bool {
    std::env::var("COPIEDD_LOOP_TESTS").is_ok() && unsafe { libc::geteuid() } == 0
}

fn have(tool: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {tool} >/dev/null")])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// ----------------------------------------------------------------- fixtures

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// Per-test scratch directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("copiedd-it-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Deterministic pseudo-random bytes (xorshift64*), so failures reproduce.
fn pattern(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
        })
        .collect()
}

/// A loop device backed by a sparse file; detached on drop.
struct Loop {
    dev: String,
}

impl Loop {
    fn new(dir: &Scratch, size: usize) -> Loop {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let file = dir.path(&format!("disk{n}.img"));
        File::create(&file).unwrap().set_len(size as u64).unwrap();
        let out = Command::new("losetup")
            .args(["--find", "--show"])
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "losetup failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Loop {
            dev: String::from_utf8_lossy(&out.stdout).trim().to_string(),
        }
    }

    fn fill(&self, data: &[u8]) {
        let mut f = OpenOptions::new().write(true).open(&self.dev).unwrap();
        f.write_all(data).unwrap();
        f.sync_all().unwrap();
    }

    fn read(&self, len: usize) -> Vec<u8> {
        // Drop cached pages so we see what dd wrote with O_DIRECT.
        let _ = Command::new("blockdev")
            .arg("--flushbufs")
            .arg(&self.dev)
            .status();
        let mut buf = vec![0u8; len];
        File::open(&self.dev).unwrap().read_exact(&mut buf).unwrap();
        buf
    }
}

impl Drop for Loop {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.dev).output();
        let _ = Command::new("losetup").args(["-d", &self.dev]).output();
    }
}

fn mounts_contain(path: &str) -> bool {
    fs::read_to_string("/proc/mounts")
        .unwrap()
        .lines()
        .any(|l| l.split_whitespace().nth(1) == Some(path))
}

// ------------------------------------------------------------- worker driver

struct Outcome {
    ok: bool,
    message: String,
    events: Vec<Value>,
}

impl Outcome {
    fn log(&self) -> String {
        self.events
            .iter()
            .filter(|e| e["ev"] == "log")
            .filter_map(|e| e["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
    #[track_caller]
    fn assert_ok(&self) {
        assert!(
            self.ok,
            "job failed: {}\nlog:\n{}",
            self.message,
            self.log()
        );
    }
    #[track_caller]
    fn assert_refused(&self, needle: &str) {
        assert!(
            !self.ok,
            "job unexpectedly succeeded (wanted refusal containing {needle:?})"
        );
        assert!(
            self.message.contains(needle),
            "wrong refusal: {:?} (wanted {needle:?})",
            self.message
        );
    }
}

fn job(mode: &str, source: &str, target: &str) -> Value {
    json!({
        "mode": mode, "source": source, "target": target,
        "options": {}, "compression": "None",
        "unmount": true, "verify": false, "checksum": false
    })
}

fn run_worker(job: Value) -> Outcome {
    run_worker_with(job, |_| false)
}

/// Run a job; `cancel_when` is shown every event and may ask for a cancel.
fn run_worker_with(job: Value, mut cancel_when: impl FnMut(&Value) -> bool) -> Outcome {
    let mut child = Command::new(BIN)
        .arg("--worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("cannot start worker");
    // Keep stdin open for the whole run: EOF means "cancel" to the worker.
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{job}").unwrap();
    stdin.flush().unwrap();

    let mut events = Vec::new();
    let mut cancelled = false;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        let ev: Value = serde_json::from_str(&line)
            .unwrap_or_else(|_| panic!("worker printed non-JSON: {line}"));
        if !cancelled && cancel_when(&ev) {
            writeln!(stdin, "cancel").unwrap();
            stdin.flush().unwrap();
            cancelled = true;
        }
        events.push(ev);
    }
    child.wait().unwrap();
    drop(stdin);

    let last = events.last().expect("worker produced no events");
    assert_eq!(last["ev"], "done", "last event must be 'done': {last}");
    Outcome {
        ok: last["ok"].as_bool().unwrap(),
        message: last["message"].as_str().unwrap().to_string(),
        events,
    }
}

/// Compare byte buffers without dumping megabytes into the test log on failure.
#[track_caller]
fn assert_bytes_eq(actual: &[u8], expected: &[u8], what: &str) {
    assert_eq!(actual.len(), expected.len(), "{what}: length differs");
    if let Some(i) = actual.iter().zip(expected).position(|(a, b)| a != b) {
        panic!(
            "{what}: first difference at byte offset {i} (got {:#04x}, want {:#04x})",
            actual[i], expected[i]
        );
    }
}

fn compress(tool: &str, src: &Path, dst: &Path) {
    let out = File::create(dst).unwrap();
    let st = Command::new(tool)
        .arg("-c")
        .arg(src)
        .stdout(out)
        .status()
        .unwrap();
    assert!(st.success(), "{tool} failed");
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

// -------------------------------------------------------------------- tests

#[test]
fn cli_basics_need_no_root() {
    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("copiedd "));

    // Garbage on the worker's stdin must produce a clean failure, not a hang.
    let mut child = Command::new(BIN)
        .arg("--worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "this is not json").unwrap();
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert!(
        out.contains("\"ok\":false") && out.contains("invalid job"),
        "{out}"
    );
    assert!(!child.wait().unwrap().success());
}

#[test]
fn write_image_with_verify() {
    require_loop!();
    let d = Scratch::new();
    let dev = Loop::new(&d, 16 * MIB);
    let data = pattern(8 * MIB, 1);
    fs::write(d.path("a.img"), &data).unwrap();

    let mut j = job("Write", s(&d.path("a.img")), &dev.dev);
    j["verify"] = json!(true);
    let o = run_worker(j);
    o.assert_ok();
    assert!(o.log().contains("Verified"), "{}", o.log());
    assert_bytes_eq(&dev.read(8 * MIB), &data, "device content");
}

#[test]
fn write_and_restore_every_compressed_format() {
    require_loop!();
    let d = Scratch::new();
    let data = pattern(8 * MIB, 2);
    fs::write(d.path("raw.img"), &data).unwrap();
    let mut tested = 0;
    for (tool, _, ext) in FORMATS.iter().filter(|(t, _, _)| have(t)) {
        let dev = Loop::new(&d, 16 * MIB);
        let packed = d.path(&format!("raw.img{ext}"));
        compress(tool, &d.path("raw.img"), &packed);
        let mut j = job("Restore", s(&packed), &dev.dev);
        j["verify"] = json!(true);
        let o = run_worker(j);
        assert!(o.ok, "{tool}: {}\n{}", o.message, o.log());
        assert_bytes_eq(
            &dev.read(8 * MIB),
            &data,
            &format!("{tool}: device content"),
        );
        tested += 1;
    }
    assert!(tested >= 1, "no compression tools available");
}

#[test]
fn backup_plain_with_checksum() {
    require_loop!();
    let d = Scratch::new();
    let dev = Loop::new(&d, 16 * MIB);
    let data = pattern(16 * MIB, 3);
    dev.fill(&data);

    let mut j = job("Backup", &dev.dev, s(&d.path("b.img")));
    j["checksum"] = json!(true);
    let o = run_worker(j);
    o.assert_ok();
    assert_bytes_eq(&fs::read(d.path("b.img")).unwrap(), &data, "backup file");
    assert!(d.path("b.img.sha256").is_file(), "checksum file missing");
    let st = Command::new("sha256sum")
        .args(["-c", "b.img.sha256"])
        .current_dir(&d.0)
        .status()
        .unwrap();
    assert!(st.success(), "sha256sum -c rejected the checksum file");
}

#[test]
fn backup_then_restore_roundtrip_every_format() {
    require_loop!();
    let d = Scratch::new();
    let data = pattern(16 * MIB, 4);
    let mut tested = 0;
    for (tool, name, ext) in FORMATS.iter().filter(|(t, _, _)| have(t)) {
        let src = Loop::new(&d, 16 * MIB);
        let dst = Loop::new(&d, 16 * MIB);
        src.fill(&data);
        let image = d.path(&format!("backup.img{ext}"));

        let mut j = job("Backup", &src.dev, s(&image));
        j["compression"] = json!(name);
        let o = run_worker(j);
        assert!(o.ok, "{tool} backup: {}\n{}", o.message, o.log());
        assert!(image.is_file());

        let mut j = job("Restore", s(&image), &dst.dev);
        j["verify"] = json!(true);
        let o = run_worker(j);
        assert!(o.ok, "{tool} restore: {}\n{}", o.message, o.log());
        assert_bytes_eq(&dst.read(16 * MIB), &data, &format!("{tool}: roundtrip"));
        tested += 1;
    }
    assert!(tested >= 1, "no compression tools available");
}

#[test]
fn clone_to_larger_drive_with_verify() {
    require_loop!();
    let d = Scratch::new();
    let (a, b) = (Loop::new(&d, 16 * MIB), Loop::new(&d, 24 * MIB));
    let data = pattern(16 * MIB, 5);
    a.fill(&data);

    let mut j = job("Clone", &a.dev, &b.dev);
    j["verify"] = json!(true);
    let o = run_worker(j);
    o.assert_ok();
    assert_bytes_eq(&b.read(16 * MIB), &data, "clone target");
}

#[test]
fn dd_options_are_passed_through() {
    require_loop!();
    let d = Scratch::new();
    let dev = Loop::new(&d, 16 * MIB);
    let data = pattern(8 * MIB, 6);
    fs::write(d.path("a.img"), &data).unwrap();

    // bs=1M skip=1 count=2: device must receive image bytes [1 MiB, 3 MiB).
    let mut j = job("Write", s(&d.path("a.img")), &dev.dev);
    j["verify"] = json!(true);
    j["options"] = json!({
        "bs":    {"on": true, "value": "1M"},
        "skip":  {"on": true, "value": "1"},
        "count": {"on": true, "value": "2"}
    });
    let o = run_worker(j);
    o.assert_ok();
    assert_bytes_eq(&dev.read(2 * MIB), &data[MIB..3 * MIB], "partial copy");
    assert!(
        o.log().contains("Verification skipped"),
        "verify should be skipped with skip=: {}",
        o.log()
    );
}

#[test]
fn refuses_bad_jobs_and_leaves_devices_alone() {
    require_loop!();
    let d = Scratch::new();
    let dev = Loop::new(&d, 16 * MIB);
    let small = Loop::new(&d, 8 * MIB);
    let before = pattern(16 * MIB, 7);
    dev.fill(&before);
    fs::write(d.path("small.img"), pattern(MIB, 8)).unwrap();
    fs::write(d.path("big.img"), pattern(20 * MIB, 9)).unwrap();
    fs::create_dir(d.path("adir")).unwrap();

    run_worker(job(
        "Write",
        s(&d.path("small.img")),
        s(&d.path("small.img")),
    ))
    .assert_refused("not a block device");
    run_worker(job("Write", s(&d.path("big.img")), &dev.dev))
        .assert_refused("larger than the target");
    run_worker(job("Write", "/nonexistent.img", &dev.dev)).assert_refused("image file not found");
    run_worker(job("Clone", &dev.dev, &small.dev)).assert_refused("smaller than source");
    run_worker(job("Clone", &dev.dev, &dev.dev)).assert_refused("same device");
    run_worker(job("Backup", &dev.dev, s(&d.path("adir")))).assert_refused("regular file");
    run_worker(job("Backup", s(&d.path("small.img")), s(&d.path("x.img"))))
        .assert_refused("not a block device");

    // conv=ascii,ebcdic cannot be combined (CONV[0] = ascii, CONV[1] = ebcdic).
    let mut conv = vec![false; 16];
    conv[0] = true;
    conv[1] = true;
    let mut j = job("Write", s(&d.path("small.img")), &dev.dev);
    j["options"] = json!({ "conv": conv });
    run_worker(j).assert_refused("cannot combine");

    assert_bytes_eq(
        &dev.read(16 * MIB),
        &before,
        "a refused job modified the device",
    );
}

#[test]
fn mounted_targets_are_unmounted_or_refused() {
    require_loop!();
    if !have("mkfs.ext4") {
        eprintln!("SKIPPED: mkfs.ext4 not installed");
        return;
    }
    let d = Scratch::new();
    let dev = Loop::new(&d, 16 * MIB);
    let st = Command::new("mkfs.ext4")
        .args(["-q", "-F", &dev.dev])
        .status()
        .unwrap();
    assert!(st.success());
    fs::write(d.path("a.img"), pattern(MIB, 10)).unwrap();

    // 1. A drive mounted somewhere that looks like the running system is never touched.
    let sys_mp = format!("/boot/copiedd-it-{}", std::process::id());
    fs::create_dir_all(&sys_mp).unwrap();
    assert!(Command::new("mount")
        .args([&dev.dev, &sys_mp])
        .status()
        .unwrap()
        .success());
    let o = run_worker(job("Write", s(&d.path("a.img")), &dev.dev));
    let still_mounted = mounts_contain(&sys_mp);
    let _ = Command::new("umount").arg(&sys_mp).status();
    let _ = fs::remove_dir(&sys_mp);
    o.assert_refused("running system");
    assert!(still_mounted, "worker must not unmount a system drive");

    // 2. An ordinary mount: refused without the unmount option, unmounted with it.
    let mp = d.path("mnt");
    fs::create_dir(&mp).unwrap();
    assert!(Command::new("mount")
        .args([&dev.dev, s(&mp)])
        .status()
        .unwrap()
        .success());
    let mut j = job("Write", s(&d.path("a.img")), &dev.dev);
    j["unmount"] = json!(false);
    run_worker(j).assert_refused("mounted filesystems");
    assert!(
        mounts_contain(s(&mp)),
        "refused job must leave the mount alone"
    );

    let o = run_worker(job("Write", s(&d.path("a.img")), &dev.dev));
    o.assert_ok();
    assert!(!mounts_contain(s(&mp)), "target should have been unmounted");
}

#[test]
fn cancel_stops_dd_and_removes_partial_backup() {
    require_loop!();
    let d = Scratch::new();
    let dev = Loop::new(&d, 64 * MIB);
    dev.fill(&pattern(4 * MIB, 11));

    // bs=1 means one syscall per byte: tens of seconds of work, so the
    // cancel always lands mid-copy even on a fast machine.
    let mut j = job("Backup", &dev.dev, s(&d.path("slow.img")));
    j["options"] = json!({ "bs": {"on": true, "value": "1"} });
    let o = run_worker_with(j, |ev| {
        ev["ev"] == "progress" && ev["done"].as_u64().unwrap_or(0) > 0
    });

    assert!(
        !o.ok,
        "job finished before the cancel landed; make the workload slower"
    );
    assert!(
        o.message.contains("Canceled"),
        "unexpected failure: {}",
        o.message
    );
    assert!(
        !d.path("slow.img").exists(),
        "partial backup should be removed"
    );

    thread::sleep(Duration::from_millis(500));
    let stray = Command::new("pgrep").args(["-x", "dd"]).status().unwrap();
    assert!(!stray.success(), "a dd process survived the cancel");
}
