//! The privileged worker. The GUI starts `copiedd --worker` through pkexec
//! (or directly when already root), writes one JSON `Job` line to stdin and
//! reads `Event` lines from stdout. A line "cancel" on stdin (or closing
//! stdin) aborts the job.
//!
//! Every external program is started with an explicit argument vector, never
//! through a shell, so file names can't inject commands.

use crate::ddopts::{DdOptions, Plumbing};
use crate::devices;
use crate::model::{Compression, Event, Job, Mode};
use crate::util::{human_bytes, which};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

type Cancel = Arc<AtomicBool>;

pub fn emit(ev: &Event) {
    let line = serde_json::to_string(ev).unwrap_or_default();
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn log(s: impl Into<String>) {
    emit(&Event::Log { text: s.into() });
}

fn stage(s: impl Into<String>) {
    emit(&Event::Stage { text: s.into() });
}

pub fn main() -> i32 {
    let mut first = String::new();
    if io::stdin().lock().read_line(&mut first).unwrap_or(0) == 0 {
        eprintln!("copiedd worker: no job received on stdin");
        return 2;
    }
    let job: Job = match serde_json::from_str(first.trim()) {
        Ok(j) => j,
        Err(e) => {
            emit(&Event::Done {
                ok: false,
                message: format!("invalid job: {e}"),
            });
            return 2;
        }
    };

    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    {
        let cancel = cancel.clone();
        thread::spawn(move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(l) if l.trim() == "cancel" => cancel.store(true, SeqCst),
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            // EOF: the GUI went away, stop what we are doing.
            cancel.store(true, SeqCst);
        });
    }

    match run(&job, &cancel) {
        Ok(message) => {
            emit(&Event::Done { ok: true, message });
            0
        }
        Err(message) => {
            emit(&Event::Done { ok: false, message });
            1
        }
    }
}

// ---------------------------------------------------------------- validation

fn is_block(p: &str) -> bool {
    fs::metadata(p)
        .map(|m| m.file_type().is_block_device())
        .unwrap_or(false)
}

fn is_file(p: &str) -> bool {
    fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

fn size_of(path: &str) -> Result<u64, String> {
    let mut f = File::open(path).map_err(|e| format!("cannot open {path}: {e}"))?;
    f.seek(SeekFrom::End(0))
        .map_err(|e| format!("cannot determine size of {path}: {e}"))
}

fn require_tool(c: Compression) -> Result<(), String> {
    let tool = c.tool().expect("compression tool");
    if which(tool).is_none() {
        return Err(format!(
            "'{tool}' is not installed (sudo apt install {})",
            c.package()
        ));
    }
    Ok(())
}

fn validate(job: &Job) -> Result<(), String> {
    let report = job.options.validate();
    if !report.errors.is_empty() {
        return Err(report.errors.join("; "));
    }
    match job.mode {
        Mode::Write | Mode::Restore => {
            if !is_file(&job.source) {
                return Err(format!("image file not found: {}", job.source));
            }
            if !is_block(&job.target) {
                return Err(format!("{} is not a block device", job.target));
            }
            if Compression::from_path(&job.source) == Compression::None {
                let (img, dev) = (size_of(&job.source)?, size_of(&job.target)?);
                if img > dev {
                    return Err(format!(
                        "image ({}) is larger than the target device ({})",
                        human_bytes(img),
                        human_bytes(dev)
                    ));
                }
            }
        }
        Mode::Backup => {
            if !is_block(&job.source) {
                return Err(format!("{} is not a block device", job.source));
            }
            let t = Path::new(&job.target);
            if t.is_dir() || is_block(&job.target) {
                return Err("backup destination must be a regular file path".into());
            }
            let parent = t
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            if !parent.is_dir() {
                return Err(format!("folder does not exist: {}", parent.display()));
            }
            if job.compression != Compression::None {
                require_tool(job.compression)?;
            }
        }
        Mode::Clone => {
            if !is_block(&job.source) || !is_block(&job.target) {
                return Err("both source and target must be block devices".into());
            }
            let same = fs::canonicalize(&job.source).ok() == fs::canonicalize(&job.target).ok();
            if same {
                return Err("source and target are the same device".into());
            }
            let (s, t) = (size_of(&job.source)?, size_of(&job.target)?);
            if t < s {
                return Err(format!(
                    "target ({}) is smaller than source ({})",
                    human_bytes(t),
                    human_bytes(s)
                ));
            }
        }
    }
    Ok(())
}

/// Refuse to overwrite the running system, then unmount anything on the target.
fn guard_target(target: &str, unmount: bool) -> Result<(), String> {
    let nodes = devices::device_nodes(target);
    let mut mounted: Vec<(String, String)> = devices::proc_mounts()
        .into_iter()
        .filter(|(src, _)| nodes.contains(src))
        .collect();
    for (src, mp) in &mounted {
        if devices::is_system_mount(mp) {
            return Err(format!(
                "refusing to overwrite {target}: {src} is mounted at {mp} and belongs to the running system"
            ));
        }
    }
    if devices::swaps().iter().any(|s| nodes.contains(s)) {
        return Err(format!(
            "refusing to overwrite {target}: it is in use as swap"
        ));
    }
    if mounted.is_empty() {
        return Ok(());
    }
    if !unmount {
        return Err(format!(
            "{target} has mounted filesystems ({}); unmount them or enable the unmount option",
            mounted
                .iter()
                .map(|m| m.1.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // Deepest mount points first so nested mounts come off cleanly.
    mounted.sort_by_key(|m| std::cmp::Reverse(m.1.len()));
    for (_, mp) in mounted {
        stage(format!("Unmounting {mp}"));
        let out = Command::new("umount")
            .arg(&mp)
            .output()
            .map_err(|e| format!("cannot run umount: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "cannot unmount {mp}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    Ok(())
}

fn invoker_uid() -> Option<u32> {
    std::env::var("PKEXEC_UID")
        .or_else(|_| std::env::var("SUDO_UID"))
        .ok()
        .and_then(|s| s.parse().ok())
}

/// Files we create as root are handed back to the user who asked for them.
fn chown_to_invoker(path: &str) {
    if let Some(uid) = invoker_uid() {
        if let Err(e) = std::os::unix::fs::chown(path, Some(uid), None) {
            log(format!("Note: could not change owner of {path}: {e}"));
        }
    }
}

// ------------------------------------------------------------------- running

fn run(job: &Job, cancel: &Cancel) -> Result<String, String> {
    validate(job)?;
    match job.mode {
        Mode::Write | Mode::Restore | Mode::Clone => to_device(job, cancel),
        Mode::Backup => backup(job, cancel),
    }
}

fn to_device(job: &Job, cancel: &Cancel) -> Result<String, String> {
    let target = job.target.as_str();
    guard_target(target, job.unmount)?;

    let src_comp = if job.mode == Mode::Clone {
        Compression::None
    } else {
        Compression::from_path(&job.source)
    };
    let src = if src_comp == Compression::None {
        Endpoint::Path(&job.source)
    } else {
        require_tool(src_comp)?;
        Endpoint::Compressed(&job.source, src_comp)
    };
    let total_hint = if src_comp == Compression::None {
        Some(job.options.expected_bytes(size_of(&job.source)?))
    } else {
        None
    };

    stage(match job.mode {
        Mode::Clone => "Cloning drive",
        Mode::Restore => "Restoring image",
        _ => "Writing image",
    });
    let written = run_pipeline(
        &job.options,
        src,
        Endpoint::Path(target),
        total_hint,
        cancel,
    )?;

    stage("Flushing buffers");
    let _ = Command::new("sync").status();

    if job.verify {
        if !job.options.verify_compatible() {
            log("Verification skipped: skip/seek/conversion options change the data layout");
        } else {
            let expected = if written > 0 {
                written
            } else {
                total_hint.unwrap_or(0)
            };
            if expected == 0 {
                log("Verification skipped: number of bytes written is unknown (status=progress is off)");
            } else {
                verify(src, target, expected, cancel)?;
                log(format!("Verified {} OK", human_bytes(expected)));
            }
        }
    }

    // Let the kernel notice the new partition table.
    let _ = Command::new("blockdev")
        .arg("--rereadpt")
        .arg(target)
        .output();

    Ok(format!(
        "Finished: {} written to {target}",
        human_bytes(written)
    ))
}

fn backup(job: &Job, cancel: &Cancel) -> Result<String, String> {
    let (src, dst) = (job.source.as_str(), job.target.as_str());
    let existed = Path::new(dst).exists();

    let nodes = devices::device_nodes(src);
    for (s, mp) in devices::proc_mounts() {
        if nodes.contains(&s) {
            log(format!(
                "Warning: {s} is mounted at {mp}; the backup may not be consistent"
            ));
        }
    }

    let total_hint = size_of(src).ok().map(|s| job.options.expected_bytes(s));
    stage("Backing up drive");
    let dest = if job.compression == Compression::None {
        Endpoint::Path(dst)
    } else {
        Endpoint::Compressed(dst, job.compression)
    };
    if let Err(e) = run_pipeline(&job.options, Endpoint::Path(src), dest, total_hint, cancel) {
        if !existed {
            let _ = fs::remove_file(dst);
            log("Removed the incomplete backup file");
        } else {
            log("The existing backup file was overwritten and is incomplete");
        }
        return Err(e);
    }
    let _ = Command::new("sync").status();
    chown_to_invoker(dst);

    if job.checksum {
        checksum(dst, cancel)?;
    }
    let size = fs::metadata(dst).map(|m| m.len()).unwrap_or(0);
    Ok(format!("Backup complete: {dst} ({})", human_bytes(size)))
}

fn checksum(path: &str, cancel: &Cancel) -> Result<(), String> {
    stage("Computing SHA-256 checksum");
    emit(&Event::Progress {
        done: 0,
        total: None,
        written: 0,
    });
    let p = Path::new(path);
    let dir = p
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = p.file_name().ok_or("bad backup path")?;
    let mut child = Command::new("sha256sum")
        .arg("--")
        .arg(name)
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run sha256sum: {e}"))?;
    loop {
        if cancel.load(SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Canceled".into());
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("sha256sum: {e}")),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("sha256sum: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "sha256sum failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let sum_path = format!("{path}.sha256");
    fs::write(&sum_path, &out.stdout).map_err(|e| format!("cannot write {sum_path}: {e}"))?;
    chown_to_invoker(&sum_path);
    log(format!("Checksum written to {sum_path}"));
    Ok(())
}

// ------------------------------------------------------------------ pipeline

#[derive(Clone, Copy)]
enum Endpoint<'a> {
    Path(&'a str),
    Compressed(&'a str, Compression),
}

/// Kills and reaps every child when dropped, so an early `?` can't leak a
/// running dd.
#[derive(Default)]
struct Procs {
    list: Vec<(String, Child)>,
}

impl Procs {
    fn push(&mut self, name: &str, c: Child) {
        self.list.push((name.to_string(), c));
    }
    fn kill_all(&mut self) {
        for (_, c) in &mut self.list {
            let _ = c.kill();
        }
    }
}

impl Drop for Procs {
    fn drop(&mut self) {
        self.kill_all();
        for (_, c) in &mut self.list {
            let _ = c.wait();
        }
    }
}

fn describe(st: ExitStatus) -> String {
    if let Some(c) = st.code() {
        format!("exited with code {c}")
    } else if let Some(s) = st.signal() {
        format!("was killed by signal {s}")
    } else {
        "failed".into()
    }
}

/// dd (status=progress) rewrites one line with '\r'; split on both '\r' and
/// '\n', pick up "<N> bytes ..." lines for progress, and log the rest.
fn dd_stderr_thread(mut r: ChildStderr, bytes: Arc<AtomicU64>) -> JoinHandle<()> {
    fn handle(seg: &mut Vec<u8>, bytes: &AtomicU64) {
        if seg.is_empty() {
            return;
        }
        let line = String::from_utf8_lossy(seg).trim().to_string();
        seg.clear();
        if line.is_empty() {
            return;
        }
        let digits = line.trim_start_matches(|c: char| !c.is_ascii_digit());
        if let Some((num, rest)) = digits.split_once(' ') {
            if rest.starts_with("bytes") {
                if let Ok(n) = num.parse::<u64>() {
                    bytes.store(n, SeqCst);
                    return;
                }
            }
        }
        log(line);
    }
    thread::spawn(move || {
        let (mut seg, mut buf) = (Vec::new(), [0u8; 4096]);
        loop {
            let n = match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for &b in &buf[..n] {
                if b == b'\r' || b == b'\n' {
                    handle(&mut seg, &bytes);
                } else {
                    seg.push(b);
                }
            }
        }
        handle(&mut seg, &bytes);
    })
}

fn log_thread(r: ChildStderr, tool: &'static str) -> JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(r).lines().map_while(Result::ok) {
            if !line.trim().is_empty() {
                log(format!("{tool}: {line}"));
            }
        }
    })
}

/// Feed the compressed image into the decompressor ourselves so progress can
/// be reported against the compressed file size.
fn feeder(
    mut file: File,
    mut stdin: ChildStdin,
    counter: Arc<AtomicU64>,
    cancel: Cancel,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = vec![0u8; 1 << 20];
        loop {
            if cancel.load(SeqCst) {
                break;
            }
            let n = match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    log(format!("read error: {e}"));
                    break;
                }
            };
            if stdin.write_all(&buf[..n]).is_err() {
                break;
            }
            counter.fetch_add(n as u64, SeqCst);
        }
    })
}

/// [decompressor] -> dd -> [compressor], with progress and cancellation.
/// Returns the number of bytes dd reported as copied.
fn run_pipeline(
    opts: &DdOptions,
    src: Endpoint,
    dst: Endpoint,
    total_hint: Option<u64>,
    cancel: &Cancel,
) -> Result<u64, String> {
    let in_pipe = matches!(src, Endpoint::Compressed(..));
    let out_pipe = matches!(dst, Endpoint::Compressed(..));
    let (args, notes) = opts.args(
        if let Endpoint::Path(p) = src {
            Some(p)
        } else {
            None
        },
        if let Endpoint::Path(p) = dst {
            Some(p)
        } else {
            None
        },
        Plumbing { in_pipe, out_pipe },
    );
    for n in &notes {
        log(format!("Note: {n}"));
    }
    log(format!("Running: dd {}", args.join(" ")));

    // Open everything first so a failure doesn't leave half a pipeline behind.
    let in_file = match src {
        Endpoint::Compressed(p, c) => {
            require_tool(c)?;
            Some(File::open(p).map_err(|e| format!("cannot open {p}: {e}"))?)
        }
        _ => None,
    };
    let out_file = match dst {
        Endpoint::Compressed(p, c) => {
            require_tool(c)?;
            Some(File::create(p).map_err(|e| format!("cannot create {p}: {e}"))?)
        }
        _ => None,
    };

    let mut procs = Procs::default();
    let mut threads: Vec<JoinHandle<()>> = Vec::new();
    let feed_bytes = Arc::new(AtomicU64::new(0));
    let dd_bytes = Arc::new(AtomicU64::new(0));
    let mut feed_total = None;
    let mut dd_stdin = Stdio::null();

    if let (Endpoint::Compressed(_, comp), Some(file)) = (src, in_file) {
        feed_total = file.metadata().ok().map(|m| m.len());
        let tool = comp.tool().expect("tool");
        let mut c = Command::new(tool)
            .args(comp.decompress_args())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start {tool}: {e}"))?;
        let (cin, cout, cerr) = (
            c.stdin.take().unwrap(),
            c.stdout.take().unwrap(),
            c.stderr.take().unwrap(),
        );
        dd_stdin = Stdio::from(cout);
        threads.push(log_thread(cerr, tool));
        threads.push(feeder(file, cin, feed_bytes.clone(), cancel.clone()));
        procs.push(tool, c);
    }

    let mut dd = Command::new("dd")
        .args(&args)
        .env("LC_ALL", "C")
        .stdin(dd_stdin)
        .stdout(if out_pipe {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start dd: {e}"))?;
    threads.push(dd_stderr_thread(
        dd.stderr.take().unwrap(),
        dd_bytes.clone(),
    ));
    let dd_out = dd.stdout.take();
    procs.push("dd", dd);

    if let (Endpoint::Compressed(_, comp), Some(file), Some(dd_out)) = (dst, out_file, dd_out) {
        let tool = comp.tool().expect("tool");
        let mut c = Command::new(tool)
            .args(comp.compress_args())
            .stdin(Stdio::from(dd_out))
            .stdout(Stdio::from(file))
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start {tool}: {e}"))?;
        threads.push(log_thread(c.stderr.take().unwrap(), tool));
        procs.push(tool, c);
    }

    let total = if in_pipe { feed_total } else { total_hint };
    let progress = |feed: &AtomicU64, dd: &AtomicU64| {
        let written = dd.load(SeqCst);
        let done = if in_pipe { feed.load(SeqCst) } else { written };
        emit(&Event::Progress {
            done,
            total,
            written,
        });
    };

    let mut reported = vec![false; procs.list.len()];
    let mut failures: Vec<String> = Vec::new();
    let mut aborting = false;
    let mut canceled = false;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    loop {
        if !canceled && cancel.load(SeqCst) {
            canceled = true;
            aborting = true;
            procs.kill_all();
        }
        let mut running = false;
        let mut new_failure = false;
        for (i, (name, c)) in procs.list.iter_mut().enumerate() {
            match c.try_wait() {
                Ok(Some(st)) => {
                    if !reported[i] {
                        reported[i] = true;
                        if !st.success() && !aborting {
                            failures.push(format!("{name} {}", describe(st)));
                            new_failure = true;
                        }
                    }
                }
                Ok(None) => running = true,
                Err(e) => {
                    if !reported[i] {
                        reported[i] = true;
                        failures.push(format!("{name}: {e}"));
                        new_failure = true;
                    }
                }
            }
        }
        if new_failure {
            aborting = true;
            procs.kill_all();
        }
        if last_emit.elapsed() >= Duration::from_millis(250) {
            progress(&feed_bytes, &dd_bytes);
            last_emit = Instant::now();
        }
        if !running {
            break;
        }
        thread::sleep(Duration::from_millis(80));
    }
    for t in threads {
        let _ = t.join();
    }
    progress(&feed_bytes, &dd_bytes);

    if canceled {
        return Err("Canceled".into());
    }
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }
    Ok(dd_bytes.load(SeqCst))
}

// -------------------------------------------------------------------- verify

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Compare the first `nbytes` of the source with what is now on the device.
fn verify(src: Endpoint, dev: &str, nbytes: u64, cancel: &Cancel) -> Result<(), String> {
    stage("Verifying written data");
    // Drop the kernel's cached copy so we read what is really on the disk.
    let _ = Command::new("blockdev")
        .arg("--flushbufs")
        .arg(dev)
        .output();

    let mut procs = Procs::default();
    let mut reader: Box<dyn Read> = match src {
        Endpoint::Path(p) => Box::new(File::open(p).map_err(|e| format!("cannot open {p}: {e}"))?),
        Endpoint::Compressed(p, comp) => {
            let tool = comp.tool().expect("tool");
            let f = File::open(p).map_err(|e| format!("cannot open {p}: {e}"))?;
            let mut c = Command::new(tool)
                .args(comp.decompress_args())
                .stdin(Stdio::from(f))
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("cannot start {tool}: {e}"))?;
            let out = c.stdout.take().unwrap();
            procs.push(tool, c);
            Box::new(out)
        }
    };
    let mut device = File::open(dev).map_err(|e| format!("cannot open {dev}: {e}"))?;

    let (mut a, mut b) = (vec![0u8; 4 << 20], vec![0u8; 4 << 20]);
    let mut done = 0u64;
    let mut last = Instant::now() - Duration::from_secs(1);
    while done < nbytes {
        if cancel.load(SeqCst) {
            return Err("Canceled".into());
        }
        let want = (a.len() as u64).min(nbytes - done) as usize;
        let na = read_full(&mut reader, &mut a[..want])
            .map_err(|e| format!("read error on source: {e}"))?;
        if na == 0 {
            break;
        }
        let nb = read_full(&mut device, &mut b[..na])
            .map_err(|e| format!("read error on {dev}: {e}"))?;
        if nb < na || a[..na] != b[..na] {
            let at = (0..nb.min(na))
                .find(|&i| a[i] != b[i])
                .unwrap_or(nb.min(na));
            return Err(format!(
                "Verification FAILED: data differs at byte offset {}",
                done + at as u64
            ));
        }
        done += na as u64;
        if last.elapsed() >= Duration::from_millis(250) {
            emit(&Event::Progress {
                done,
                total: Some(nbytes),
                written: done,
            });
            last = Instant::now();
        }
    }
    emit(&Event::Progress {
        done,
        total: Some(nbytes),
        written: done,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_roundtrip_through_pipeline() {
        let dir = std::env::temp_dir().join(format!("copiedd-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (raw, gz, out) = (
            dir.join("raw.img"),
            dir.join("raw.img.gz"),
            dir.join("out.img"),
        );
        let data: Vec<u8> = (0..5_000_003u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
            .collect();
        fs::write(&raw, &data).unwrap();

        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        let opts = DdOptions::new();
        let (raw_s, gz_s, out_s) = (
            raw.to_str().unwrap(),
            gz.to_str().unwrap(),
            out.to_str().unwrap(),
        );

        let n = run_pipeline(
            &opts,
            Endpoint::Path(raw_s),
            Endpoint::Compressed(gz_s, Compression::Gzip),
            Some(data.len() as u64),
            &cancel,
        )
        .unwrap();
        assert_eq!(n as usize, data.len());
        run_pipeline(
            &opts,
            Endpoint::Compressed(gz_s, Compression::Gzip),
            Endpoint::Path(out_s),
            None,
            &cancel,
        )
        .unwrap();
        assert_eq!(fs::read(&out).unwrap(), data);

        // The verifier should accept the match and reject a corrupted copy.
        verify(
            Endpoint::Compressed(gz_s, Compression::Gzip),
            out_s,
            data.len() as u64,
            &cancel,
        )
        .unwrap();
        let mut bad = data.clone();
        bad[4_000_000] ^= 0xff;
        fs::write(&out, &bad).unwrap();
        let err = verify(Endpoint::Path(raw_s), out_s, data.len() as u64, &cancel).unwrap_err();
        assert!(err.contains("4000000"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failing_dd_is_reported() {
        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        let opts = DdOptions::new();
        let err = run_pipeline(
            &opts,
            Endpoint::Path("/nonexistent/file"),
            Endpoint::Path("/dev/null"),
            None,
            &cancel,
        )
        .unwrap_err();
        assert!(err.contains("dd"), "{err}");
    }
}
