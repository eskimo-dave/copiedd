//! The Rufus-style window.

use crate::ddopts::{parse_size, DdOptions, FlagDef, NumOpt, Plumbing, Status, CONV, IFLAG, OFLAG};
use crate::devices::{self, Drive};
use crate::model::{Compression, Event, Job, Mode};
use crate::util::{human_bytes, human_duration, today_ymd, which};
use eframe::egui::{self, Color32, RichText};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

// The options people reach for most often (bootable USB, clones, image backups).
// They are shown in "Common dd options"; everything else stays under "advanced".
const COMMON_CONV: &[&str] = &["fsync", "noerror", "sync", "notrunc", "sparse"];
const COMMON_IFLAG: &[&str] = &["fullblock"];
const COMMON_OFLAG: &[&str] = &["direct"];

/// Longer tooltips for the common options.
fn common_tip(group: &str, name: &str) -> Option<&'static str> {
    Some(match (group, name) {
        ("conv", "fsync") => "Flush data and metadata to the drive before dd exits, so it is safe to unplug afterwards",
        ("conv", "noerror") => "Keep going after a read error instead of stopping. Errors are hidden and the copy may be damaged; for a failing drive ddrescue is the better tool",
        ("conv", "sync") => "Pad short input blocks with zeros so data stays aligned. Normally used together with noerror",
        ("conv", "notrunc") => "Do not truncate the output file; for overwriting part of an existing file (use with seek)",
        ("conv", "sparse") => "Skip writing all-zero blocks; saves space when the output is an image file",
        ("iflag", "fullblock") => "Wait for a full input block on every read. Needed with count= or when reading from a pipe (added automatically for compressed images)",
        ("oflag", "direct") => "Bypass the page cache so the progress bar is accurate and there is no long flush at the end",
        _ => return None,
    })
}

enum Msg {
    Event(Event),
    Text(String),
    Eof,
}

#[derive(Clone, Copy)]
enum PickKind {
    Image,
    Save,
}

#[derive(Clone)]
struct Confirm {
    job: Job,
    title: String,
    text: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Outcome {
    Ready,
    Running,
    Success,
    Failure,
}

struct Run {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Msg>,
    exit: Option<ExitStatus>,
    eof: bool,
    worker_started: bool,
    cancelled: bool,
    done_event: Option<(bool, String)>,
    started: Instant,
    stage: String,
    done: u64,
    total: Option<u64>,
    written: u64,
    speed: f64,
    last_t: Instant,
    last_done: u64,
}

pub struct App {
    mode: Mode,
    drives: Vec<Drive>,
    drive_error: Option<String>,
    show_all: bool,
    include_parts: bool,
    last_refresh: Instant,
    src_path: String,
    dst_path: String,
    image_path: String,
    backup_path: String,
    compression: Compression,
    checksum: bool,
    verify: bool,
    unmount: bool,
    opts: DdOptions,
    run: Option<Run>,
    outcome: Outcome,
    status_text: String,
    last_fraction: f32,
    log: Vec<String>,
    confirm: Option<Confirm>,
    picker: Option<Receiver<(PickKind, Option<PathBuf>)>>,
}

impl App {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let mut app = App {
            mode: Mode::Write,
            drives: Vec::new(),
            drive_error: None,
            show_all: false,
            include_parts: false,
            last_refresh: Instant::now(),
            src_path: String::new(),
            dst_path: String::new(),
            image_path: String::new(),
            backup_path: String::new(),
            compression: Compression::None,
            checksum: false,
            verify: false,
            unmount: true,
            opts: DdOptions::defaults_for(Mode::Write),
            run: None,
            outcome: Outcome::Ready,
            status_text: "READY".into(),
            last_fraction: 0.0,
            log: Vec::new(),
            confirm: None,
            picker: None,
        };
        app.refresh();
        app
    }

    // ------------------------------------------------------------- drives

    fn refresh(&mut self) {
        self.last_refresh = Instant::now();
        match devices::list(self.include_parts) {
            Ok(list) => {
                self.drive_error = None;
                if list != self.drives {
                    self.drives = list;
                }
            }
            Err(e) => self.drive_error = Some(e),
        }
        self.ensure_selection();
    }

    fn visible(&self, as_target: bool) -> Vec<Drive> {
        self.drives
            .iter()
            .filter(|d| (self.show_all || d.is_external()) && !(as_target && d.system))
            .cloned()
            .collect()
    }

    fn ensure_selection(&mut self) {
        let targets = self.visible(true);
        let sources = self.visible(false);
        if !targets.iter().any(|d| d.path == self.dst_path) {
            self.dst_path = targets.first().map(|d| d.path.clone()).unwrap_or_default();
        }
        if !sources.iter().any(|d| d.path == self.src_path) {
            self.src_path = sources
                .iter()
                .find(|d| d.path != self.dst_path)
                .or(sources.first())
                .map(|d| d.path.clone())
                .unwrap_or_default();
        }
    }

    fn drive(&self, path: &str) -> Option<&Drive> {
        self.drives.iter().find(|d| d.path == path)
    }

    // ------------------------------------------------------------ checking

    /// (errors that block START, warnings)
    fn problems(&self) -> (Vec<String>, Vec<String>) {
        let mut errs = Vec::new();
        let mut warns = Vec::new();
        let rep = self.opts.validate();
        errs.extend(rep.errors);
        warns.extend(rep.warnings);

        let check_target = |errs: &mut Vec<String>, d: Option<&Drive>| match d {
            None => errs.push("Select a target device.".into()),
            Some(d) if d.system => errs.push("The target holds the running system.".into()),
            Some(d) if d.readonly => errs.push("The target device is read-only.".into()),
            _ => {}
        };

        match self.mode {
            Mode::Write | Mode::Restore => {
                let target = self.drive(&self.dst_path);
                check_target(&mut errs, target);
                if self.image_path.trim().is_empty() {
                    errs.push("Select an image file.".into());
                } else {
                    match fs::metadata(&self.image_path) {
                        Ok(m) if m.is_file() => {
                            if let Some(d) = target {
                                if Compression::from_path(&self.image_path) == Compression::None
                                    && m.len() > d.size
                                {
                                    errs.push(format!(
                                        "Image ({}) is larger than the device ({}).",
                                        human_bytes(m.len()),
                                        human_bytes(d.size)
                                    ));
                                }
                            }
                        }
                        _ => errs.push("Image file not found.".into()),
                    }
                }
            }
            Mode::Backup => {
                match self.drive(&self.src_path) {
                    None => errs.push("Select a source drive.".into()),
                    Some(d) if !d.mounts.is_empty() => warns.push(
                        "The source has mounted filesystems; the backup may be inconsistent."
                            .into(),
                    ),
                    _ => {}
                }
                let p = self.backup_path.trim();
                if p.is_empty() {
                    errs.push("Choose where to save the backup image.".into());
                } else {
                    let path = std::path::Path::new(p);
                    let parent = path
                        .parent()
                        .filter(|x| !x.as_os_str().is_empty())
                        .unwrap_or(std::path::Path::new("."));
                    if path.is_dir() {
                        errs.push("The backup path is a folder; add a file name.".into());
                    } else if !parent.is_dir() {
                        errs.push("The backup folder does not exist.".into());
                    }
                }
            }
            Mode::Clone => {
                let (s, t) = (self.drive(&self.src_path), self.drive(&self.dst_path));
                if s.is_none() {
                    errs.push("Select a source drive.".into());
                }
                check_target(&mut errs, t);
                if let (Some(s), Some(t)) = (s, t) {
                    if s.path == t.path {
                        errs.push("Source and target are the same drive.".into());
                    } else if t.size < s.size {
                        errs.push(format!(
                            "Target ({}) is smaller than the source ({}).",
                            human_bytes(t.size),
                            human_bytes(s.size)
                        ));
                    }
                }
            }
        }
        (errs, warns)
    }

    fn build_job(&self) -> Job {
        let (source, target) = match self.mode {
            Mode::Write | Mode::Restore => (self.image_path.trim(), self.dst_path.as_str()),
            Mode::Backup => (self.src_path.as_str(), self.backup_path.trim()),
            Mode::Clone => (self.src_path.as_str(), self.dst_path.as_str()),
        };
        Job {
            mode: self.mode,
            source: source.to_string(),
            target: target.to_string(),
            options: self.opts.clone(),
            compression: if self.mode == Mode::Backup {
                self.compression
            } else {
                Compression::None
            },
            unmount: self.unmount,
            verify: self.verify && self.mode != Mode::Backup,
            checksum: self.checksum && self.mode == Mode::Backup,
        }
    }

    fn preview(&self) -> String {
        let job = self.build_job();
        let or = |s: &str, ph: &str| {
            if s.is_empty() {
                ph.to_string()
            } else {
                s.to_string()
            }
        };
        let (src, dst) = (or(&job.source, "<source>"), or(&job.target, "<target>"));
        let q = crate::util::shell_quote;
        match self.mode {
            Mode::Backup if job.compression != Compression::None => {
                let tool = job.compression.tool().unwrap_or("");
                let args = job.compression.compress_args().join(" ");
                let dd = self.opts.preview(
                    Some(&src),
                    None,
                    Plumbing {
                        in_pipe: false,
                        out_pipe: true,
                    },
                );
                format!("{dd} | {tool} {args} > {}", q(&dst))
            }
            Mode::Write | Mode::Restore
                if Compression::from_path(&job.source) != Compression::None =>
            {
                let c = Compression::from_path(&job.source);
                let dd = self.opts.preview(
                    None,
                    Some(&dst),
                    Plumbing {
                        in_pipe: true,
                        out_pipe: false,
                    },
                );
                format!(
                    "{} {} < {} | {dd}",
                    c.tool().unwrap_or(""),
                    c.decompress_args().join(" "),
                    q(&src)
                )
            }
            _ => self
                .opts
                .preview(Some(&src), Some(&dst), Plumbing::default()),
        }
    }

    // -------------------------------------------------------- file dialogs

    fn pick(&mut self, ctx: &egui::Context, kind: PickKind) {
        let (tx, rx) = mpsc::channel();
        self.picker = Some(rx);
        let ctx = ctx.clone();
        let suggested = self.suggested_backup_name();
        thread::spawn(move || {
            let dialog = rfd::FileDialog::new();
            let res = match kind {
                PickKind::Image => dialog.set_title("Select disk image").pick_file(),
                PickKind::Save => dialog
                    .set_title("Save backup image as")
                    .set_file_name(&suggested)
                    .save_file(),
            };
            let _ = tx.send((kind, res));
            ctx.request_repaint();
        });
    }

    fn suggested_backup_name(&self) -> String {
        let name = self
            .drive(&self.src_path)
            .map(|d| d.short_name().replace('/', "-"))
            .unwrap_or_else(|| "drive".into());
        format!(
            "backup-{name}-{}.img{}",
            today_ymd(),
            self.compression.ext()
        )
    }

    /// Keep the backup file's extension in step with the chosen compression.
    fn fix_backup_ext(&mut self) {
        let mut p = self.backup_path.trim().to_string();
        if p.is_empty() {
            return;
        }
        let old = Compression::from_path(&p);
        if old != Compression::None {
            p.truncate(p.len() - old.ext().len());
        }
        p.push_str(self.compression.ext());
        self.backup_path = p;
    }

    fn poll_picker(&mut self) {
        let Some(rx) = &self.picker else { return };
        if let Ok((kind, path)) = rx.try_recv() {
            self.picker = None;
            if let Some(p) = path {
                let s = p.to_string_lossy().to_string();
                match kind {
                    PickKind::Image => self.image_path = s,
                    PickKind::Save => {
                        self.backup_path = s;
                        self.fix_backup_ext();
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------- running

    fn request_start(&mut self, ctx: &egui::Context) {
        let job = self.build_job();
        match self.mode {
            Mode::Backup => {
                if std::path::Path::new(&job.target).exists() {
                    self.confirm = Some(Confirm {
                        title: "Overwrite file?".into(),
                        text: format!("{} already exists and will be replaced.", job.target),
                        job,
                    });
                } else {
                    self.start(ctx, job);
                }
            }
            _ => {
                let dev = self
                    .drive(&job.target)
                    .map(|d| d.display().trim().to_string())
                    .unwrap_or_else(|| job.target.clone());
                self.confirm = Some(Confirm {
                    title: "WARNING: data will be destroyed".into(),
                    text: format!(
                        "ALL DATA ON THIS DRIVE WILL BE DESTROYED:\n\n{dev}\n\nSource: {}\n\nThis cannot be undone.",
                        job.source
                    ),
                    job,
                });
            }
        }
    }

    fn start(&mut self, ctx: &egui::Context, job: Job) {
        self.log.clear();
        self.last_fraction = 0.0;
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(e) => return self.fail_to_start(format!("cannot locate my own executable: {e}")),
        };
        let is_root = unsafe { libc::geteuid() } == 0;
        let mut cmd;
        if is_root {
            cmd = Command::new(&exe);
        } else {
            if which("pkexec").is_none() {
                return self.fail_to_start(
                    "pkexec was not found. Install polkit (sudo apt install pkexec) or run copiedd as root.".into(),
                );
            }
            cmd = Command::new("pkexec");
            cmd.arg(&exe);
        }
        cmd.arg("--worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return self.fail_to_start(format!("cannot start the helper: {e}")),
        };
        let mut stdin = child.stdin.take().expect("stdin");
        let line = serde_json::to_string(&job).unwrap_or_default();
        if writeln!(stdin, "{line}")
            .and_then(|_| stdin.flush())
            .is_err()
        {
            let _ = child.kill();
            return self.fail_to_start("cannot send the job to the helper".into());
        }

        let (tx, rx) = mpsc::channel();
        let out = child.stdout.take().expect("stdout");
        let err = child.stderr.take().expect("stderr");
        {
            let (tx, ctx) = (tx.clone(), ctx.clone());
            thread::spawn(move || {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    let msg = match serde_json::from_str::<Event>(&line) {
                        Ok(ev) => Msg::Event(ev),
                        Err(_) => Msg::Text(line),
                    };
                    let _ = tx.send(msg);
                    ctx.request_repaint();
                }
                let _ = tx.send(Msg::Eof);
                ctx.request_repaint();
            });
        }
        {
            let ctx = ctx.clone();
            thread::spawn(move || {
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    let _ = tx.send(Msg::Text(line));
                    ctx.request_repaint();
                }
            });
        }

        let now = Instant::now();
        self.run = Some(Run {
            child,
            stdin: Some(stdin),
            rx,
            exit: None,
            eof: false,
            worker_started: false,
            cancelled: false,
            done_event: None,
            started: now,
            stage: String::new(),
            done: 0,
            total: None,
            written: 0,
            speed: 0.0,
            last_t: now,
            last_done: 0,
        });
        self.outcome = Outcome::Running;
        self.status_text = "Waiting for authentication...".into();
    }

    fn fail_to_start(&mut self, msg: String) {
        self.log.push(msg.clone());
        self.outcome = Outcome::Failure;
        self.status_text = msg;
    }

    fn cancel(&mut self) {
        if let Some(run) = &mut self.run {
            run.cancelled = true;
            if let Some(stdin) = &mut run.stdin {
                let _ = writeln!(stdin, "cancel").and_then(|_| stdin.flush());
            }
            if !run.worker_started {
                // Still at the password prompt: nothing to stop but pkexec.
                let _ = run.child.kill();
            }
            self.status_text = "Cancelling...".into();
        }
    }

    fn poll_run(&mut self) {
        let Some(run) = self.run.as_mut() else { return };
        while let Ok(msg) = run.rx.try_recv() {
            match msg {
                Msg::Event(ev) => {
                    run.worker_started = true;
                    match ev {
                        Event::Stage { text } => {
                            self.log.push(format!("== {text}"));
                            run.stage = text;
                            run.done = 0;
                            run.total = None;
                            run.last_done = 0;
                            run.speed = 0.0;
                            run.last_t = Instant::now();
                        }
                        Event::Progress {
                            done,
                            total,
                            written,
                        } => {
                            let now = Instant::now();
                            let dt = now.duration_since(run.last_t).as_secs_f64();
                            if dt > 0.4 {
                                let inst = done.saturating_sub(run.last_done) as f64 / dt;
                                run.speed = if run.speed == 0.0 {
                                    inst
                                } else {
                                    0.7 * run.speed + 0.3 * inst
                                };
                                run.last_t = now;
                                run.last_done = done;
                            }
                            run.done = done;
                            run.total = total;
                            run.written = written;
                        }
                        Event::Log { text } => self.log.push(text),
                        Event::Done { ok, message } => run.done_event = Some((ok, message)),
                    }
                }
                Msg::Text(t) => self.log.push(t),
                Msg::Eof => run.eof = true,
            }
        }
        if run.exit.is_none() {
            if let Ok(Some(st)) = run.child.try_wait() {
                run.exit = Some(st);
            }
        }
        if run.exit.is_some() && run.eof {
            let run = self.run.take().expect("run");
            let (ok, msg) = match run.done_event {
                Some(x) => x,
                None => match run.exit.and_then(|s| s.code()) {
                    _ if run.cancelled => (false, "Canceled".to_string()),
                    Some(126) => (false, "Authentication was cancelled or denied.".to_string()),
                    Some(127) => (
                        false,
                        "pkexec could not start the helper (authentication failed?).".to_string(),
                    ),
                    code => (
                        false,
                        format!("The helper stopped unexpectedly (exit status {code:?})."),
                    ),
                },
            };
            self.log.push(msg.clone());
            self.outcome = if ok {
                Outcome::Success
            } else {
                Outcome::Failure
            };
            self.last_fraction = if ok { 1.0 } else { self.last_fraction };
            self.status_text = if ok { format!("DONE - {msg}") } else { msg };
            self.refresh();
        }
    }

    // ------------------------------------------------------------------ UI

    fn section(ui: &mut egui::Ui, title: &str) {
        ui.add_space(8.0);
        ui.label(
            RichText::new(title)
                .strong()
                .color(ui.visuals().hyperlink_color),
        );
        ui.separator();
    }

    fn drive_combo(ui: &mut egui::Ui, id: &str, selected: &mut String, list: &[Drive]) {
        let text = list
            .iter()
            .find(|d| d.path == *selected)
            .map(|d| d.display().trim().to_string())
            .unwrap_or_else(|| "(no device found)".into());
        egui::ComboBox::from_id_salt(id)
            .width(380.0)
            .selected_text(text)
            .show_ui(ui, |ui| {
                for d in list {
                    ui.selectable_value(selected, d.path.clone(), d.display());
                }
            });
    }

    fn ui_main(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();

        Self::section(ui, "Operation");
        let prev = self.mode;
        ui.horizontal(|ui| {
            for m in Mode::ALL {
                ui.selectable_value(&mut self.mode, m, m.label());
            }
        });
        ui.label(RichText::new(self.mode.description()).small().weak());
        if self.mode != prev {
            if self.opts == DdOptions::defaults_for(prev) {
                self.opts = DdOptions::defaults_for(self.mode);
            }
            self.verify = matches!(self.mode, Mode::Restore | Mode::Clone);
        }

        Self::section(ui, "Drive Properties");
        let targets = self.visible(true);
        let sources = self.visible(false);
        egui::Grid::new("props")
            .num_columns(2)
            .spacing([12.0, 8.0])
            .show(ui, |ui| match self.mode {
                Mode::Write | Mode::Restore => {
                    ui.label("Device");
                    Self::drive_combo(ui, "dst", &mut self.dst_path, &targets);
                    ui.end_row();
                    ui.label(if self.mode == Mode::Write {
                        "Boot selection"
                    } else {
                        "Backup image"
                    });
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.image_path)
                                .desired_width(290.0)
                                .hint_text("path to .iso / .img / .img.gz / .img.zst ..."),
                        );
                        if ui.button("SELECT").clicked() {
                            self.pick(&ctx, PickKind::Image);
                        }
                    });
                    ui.end_row();
                }
                Mode::Backup => {
                    ui.label("Source drive");
                    Self::drive_combo(ui, "src", &mut self.src_path, &sources);
                    ui.end_row();
                    ui.label("Save as");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.backup_path)
                                .desired_width(290.0)
                                .hint_text("path of the image file to create"),
                        );
                        if ui.button("SAVE AS").clicked() {
                            self.pick(&ctx, PickKind::Save);
                        }
                    });
                    ui.end_row();
                }
                Mode::Clone => {
                    ui.label("Source drive");
                    Self::drive_combo(ui, "src", &mut self.src_path, &sources);
                    ui.end_row();
                    ui.label("Target drive");
                    Self::drive_combo(ui, "dst", &mut self.dst_path, &targets);
                    ui.end_row();
                }
            });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.checkbox(
                &mut self.show_all,
                "List all drives (including internal disks)",
            );
            if ui
                .checkbox(&mut self.include_parts, "List partitions")
                .changed()
            {
                self.refresh();
            }
            if ui.button("Refresh").clicked() {
                self.refresh();
            }
        });
        if let Some(e) = &self.drive_error {
            ui.colored_label(Color32::RED, e);
        }
        if self.mode != Mode::Backup {
            ui.label(
                RichText::new("Drives holding the running system are hidden as targets.")
                    .small()
                    .weak(),
            );
        }

        Self::section(ui, "Options");
        match self.mode {
            Mode::Backup => {
                ui.horizontal(|ui| {
                    ui.label("Compress with:");
                    for c in [
                        Compression::Gzip,
                        Compression::Xz,
                        Compression::Zstd,
                        Compression::Bzip2,
                    ] {
                        let mut on = self.compression == c;
                        if ui.checkbox(&mut on, c.label()).changed() {
                            self.compression = if on { c } else { Compression::None };
                            self.fix_backup_ext();
                        }
                    }
                });
                ui.checkbox(&mut self.checksum, "Create SHA-256 checksum file (.sha256)");
            }
            _ => {
                ui.checkbox(&mut self.verify, "Verify data after writing");
                ui.checkbox(
                    &mut self.unmount,
                    "Unmount target partitions before writing",
                );
            }
        }

        Self::section(ui, "Common dd options");
        self.ui_common_options(ui);

        ui.add_space(6.0);
        egui::CollapsingHeader::new(RichText::new("Show advanced dd options").strong())
            .default_open(false)
            .show(ui, |ui| {
                self.ui_dd_options(ui);
            });
    }

    fn num_row(ui: &mut egui::Ui, name: &str, help: &str, opt: &mut NumOpt) {
        ui.checkbox(&mut opt.on, format!("{name}="))
            .on_hover_text(help);
        let valid = !opt.on || parse_size(&opt.value).is_some();
        let mut edit = egui::TextEdit::singleline(&mut opt.value).desired_width(110.0);
        if !valid {
            edit = edit.text_color(Color32::RED);
        }
        ui.add_enabled(opt.on, edit);
    }

    fn flag_grid(
        ui: &mut egui::Ui,
        id: &str,
        group: &str,
        defs: &[FlagDef],
        vals: &mut [bool],
        cols: usize,
        show: impl Fn(&str) -> bool,
    ) -> Option<(usize, bool)> {
        let mut changed = None;
        egui::Grid::new(id)
            .num_columns(cols)
            .spacing([18.0, 4.0])
            .show(ui, |ui| {
                let mut n = 0;
                for (i, d) in defs.iter().enumerate() {
                    if !show(d.name) {
                        continue;
                    }
                    let mut v = vals[i];
                    let tip = common_tip(group, d.name).unwrap_or(d.help);
                    if ui.checkbox(&mut v, d.name).on_hover_text(tip).changed() {
                        vals[i] = v;
                        changed = Some((i, v));
                    }
                    n += 1;
                    if n % cols == 0 {
                        ui.end_row();
                    }
                }
            });
        changed
    }

    fn ui_common_options(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Hover over an option for its description.")
                .small()
                .weak(),
        );
        let o = &mut self.opts;
        egui::Grid::new("common_nums")
            .num_columns(4)
            .spacing([14.0, 5.0])
            .show(ui, |ui| {
                Self::num_row(
                    ui,
                    "bs",
                    "block size: bytes read and written at a time (4M-64M is typical for drives)",
                    &mut o.bs,
                );
                Self::num_row(
                    ui,
                    "count",
                    "copy only N input blocks (e.g. the first 1 MiB with bs=1M count=1)",
                    &mut o.count,
                );
                ui.end_row();
                Self::num_row(
                    ui,
                    "skip",
                    "skip N blocks at the start of the input",
                    &mut o.skip,
                );
                Self::num_row(
                    ui,
                    "seek",
                    "skip N blocks at the start of the output",
                    &mut o.seek,
                );
                ui.end_row();
            });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("conv=").strong());
            if let Some((i, on)) =
                Self::flag_grid(ui, "common_conv", "conv", CONV, &mut o.conv, 5, |n| {
                    COMMON_CONV.contains(&n)
                })
            {
                o.after_conv_change(i, on);
            }
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("iflag=").strong());
            Self::flag_grid(ui, "common_iflag", "iflag", IFLAG, &mut o.iflag, 1, |n| {
                COMMON_IFLAG.contains(&n)
            });
            ui.add_space(16.0);
            ui.label(RichText::new("oflag=").strong());
            Self::flag_grid(ui, "common_oflag", "oflag", OFLAG, &mut o.oflag, 1, |n| {
                COMMON_OFLAG.contains(&n)
            });
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("status=").strong());
            for (s, name, help) in [
                (
                    Status::Progress,
                    "progress",
                    "show periodic transfer statistics (needed for the progress bar)",
                ),
                (
                    Status::Noxfer,
                    "noxfer",
                    "suppress the final transfer statistics",
                ),
                (
                    Status::None,
                    "none",
                    "suppress everything except error messages",
                ),
            ] {
                let mut on = o.status == s;
                if ui.checkbox(&mut on, name).on_hover_text(help).changed() {
                    o.set_status(s, on);
                }
            }
        });

        ui.add_space(6.0);
        ui.label(RichText::new("Command").strong());
        ui.add(egui::Label::new(RichText::new(self.preview()).monospace()).selectable(true));
    }

    fn ui_dd_options(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Everything else dd supports. Hover over an option for its description.")
                .small()
                .weak(),
        );
        let o = &mut self.opts;
        egui::Grid::new("dd_nums")
            .num_columns(2)
            .spacing([14.0, 5.0])
            .show(ui, |ui| {
                Self::num_row(
                    ui,
                    "ibs",
                    "read up to BYTES bytes at a time (default: 512); ignored when bs is set",
                    &mut o.ibs,
                );
                ui.end_row();
                Self::num_row(
                    ui,
                    "obs",
                    "write BYTES bytes at a time (default: 512); ignored when bs is set",
                    &mut o.obs,
                );
                ui.end_row();
                Self::num_row(
                    ui,
                    "cbs",
                    "convert BYTES bytes at a time (for conv=block/unblock)",
                    &mut o.cbs,
                );
                ui.end_row();
            });

        ui.add_space(6.0);
        ui.label(RichText::new("conv=").strong());
        if let Some((i, on)) = Self::flag_grid(ui, "dd_conv", "conv", CONV, &mut o.conv, 4, |n| {
            !COMMON_CONV.contains(&n)
        }) {
            o.after_conv_change(i, on);
        }
        ui.add_space(4.0);
        ui.label(RichText::new("iflag=").strong());
        Self::flag_grid(ui, "dd_iflag", "iflag", IFLAG, &mut o.iflag, 4, |n| {
            !COMMON_IFLAG.contains(&n)
        });
        ui.add_space(4.0);
        ui.label(RichText::new("oflag=").strong());
        Self::flag_grid(ui, "dd_oflag", "oflag", OFLAG, &mut o.oflag, 4, |n| {
            !COMMON_OFLAG.contains(&n)
        });
    }

    fn ui_status(&mut self, ui: &mut egui::Ui, errs: &[String], warns: &[String]) {
        Self::section(ui, "Status");
        let run = self.run.as_ref();
        let fraction = match run {
            Some(r) => r
                .total
                .filter(|t| *t > 0)
                .map(|t| (r.done as f32 / t as f32).clamp(0.0, 1.0)),
            None => Some(self.last_fraction),
        };
        if let Some(f) = fraction {
            self.last_fraction = f;
        }
        let bar = match fraction {
            Some(f) => {
                let mut b = egui::ProgressBar::new(f)
                    .show_percentage()
                    .desired_height(24.0);
                match self.outcome {
                    Outcome::Success => b = b.fill(Color32::from_rgb(40, 160, 60)),
                    Outcome::Failure => b = b.fill(Color32::from_rgb(190, 50, 50)),
                    _ => {}
                }
                b
            }
            None => egui::ProgressBar::new(0.0)
                .animate(true)
                .text("working...")
                .desired_height(24.0),
        };
        ui.add(bar);

        let line = match run {
            Some(r) if !r.stage.is_empty() => {
                let mut s = r.stage.clone();
                if let Some(t) = r.total {
                    s.push_str(&format!("   {} / {}", human_bytes(r.done), human_bytes(t)));
                    if r.speed > 1.0 {
                        s.push_str(&format!("   {}/s", human_bytes(r.speed as u64)));
                        let left = t.saturating_sub(r.done) as f64 / r.speed;
                        s.push_str(&format!("   ETA {}", human_duration(left as u64)));
                    }
                } else if r.written > 0 {
                    s.push_str(&format!("   {} written", human_bytes(r.written)));
                }
                s.push_str(&format!(
                    "   elapsed {}",
                    human_duration(r.started.elapsed().as_secs())
                ));
                s
            }
            _ => self.status_text.clone(),
        };
        let color = match self.outcome {
            Outcome::Failure => Color32::from_rgb(200, 60, 60),
            Outcome::Success => Color32::from_rgb(40, 160, 60),
            _ => ui.visuals().text_color(),
        };
        ui.label(RichText::new(line).color(color));

        if self.run.is_none() {
            for e in errs.iter().take(3) {
                ui.colored_label(Color32::from_rgb(200, 60, 60), format!("• {e}"));
            }
            for w in warns.iter().take(2) {
                ui.colored_label(Color32::from_rgb(200, 130, 0), format!("• {w}"));
            }
        }

        egui::CollapsingHeader::new("Show log")
            .default_open(false)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(150.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        for l in &self.log {
                            ui.label(RichText::new(l).monospace().small());
                        }
                    });
            });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_picker();
        self.poll_run();

        let running = self.run.is_some();
        if ctx.input(|i| i.viewport().close_requested()) && running {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.log
                .push("Cannot close while an operation is running; cancel it first.".into());
        }
        if !running
            && self.confirm.is_none()
            && self.last_refresh.elapsed() > Duration::from_secs(3)
        {
            self.refresh();
        }
        ctx.request_repaint_after(if running {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(1)
        });

        let (errs, warns) = self.problems();

        let mut start = false;
        let mut cancel = false;
        let mut close = false;
        egui::TopBottomPanel::bottom("buttons").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("copiedd {}", env!("CARGO_PKG_VERSION")))
                        .small()
                        .weak(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !running,
                            egui::Button::new("CLOSE").min_size([110.0, 32.0].into()),
                        )
                        .clicked()
                    {
                        close = true;
                    }
                    if running {
                        if ui
                            .add(egui::Button::new("CANCEL").min_size([110.0, 32.0].into()))
                            .clicked()
                        {
                            cancel = true;
                        }
                    } else if ui
                        .add_enabled(
                            errs.is_empty(),
                            egui::Button::new("START").min_size([110.0, 32.0].into()),
                        )
                        .clicked()
                    {
                        start = true;
                    }
                });
            });
            ui.add_space(6.0);
        });

        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            self.ui_status(ui, &errs, &warns);
            ui.add_space(4.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_enabled_ui(!running, |ui| self.ui_main(ui));
                });
        });

        if let Some(c) = self.confirm.clone() {
            let (mut ok, mut no) = (false, false);
            let modal = egui::Modal::new(egui::Id::new("confirm")).show(ctx, |ui| {
                ui.set_width(430.0);
                ui.heading(&c.title);
                ui.add_space(8.0);
                ui.label(&c.text);
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui.button("OK").clicked() {
                        ok = true;
                    }
                    if ui.button("Cancel").clicked() {
                        no = true;
                    }
                });
            });
            if modal.should_close() {
                no = true;
            }
            if ok {
                self.confirm = None;
                self.start(ctx, c.job);
            } else if no {
                self.confirm = None;
            }
        }

        if start {
            self.request_start(ctx);
        }
        if cancel {
            self.cancel();
        }
        if close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}
