//! Types shared by the GUI and the privileged worker. A `Job` is sent to the
//! worker as one JSON line; the worker answers with a stream of `Event`s.

use crate::ddopts::DdOptions;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Write,
    Backup,
    Restore,
    Clone,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Write, Mode::Backup, Mode::Restore, Mode::Clone];

    pub fn label(self) -> &'static str {
        match self {
            Mode::Write => "Write image",
            Mode::Backup => "Backup",
            Mode::Restore => "Restore",
            Mode::Clone => "Clone",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Mode::Write => "Write an ISO/IMG file to a drive (like Rufus in DD mode)",
            Mode::Backup => "Read a drive into an image file, optionally compressed",
            Mode::Restore => "Write a backup image (plain or compressed) back to a drive",
            Mode::Clone => "Copy one drive directly onto another drive",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Compression {
    None,
    Gzip,
    Xz,
    Zstd,
    Bzip2,
}

impl Compression {
    pub fn label(self) -> &'static str {
        match self {
            Compression::None => "none",
            Compression::Gzip => "gzip (.gz)",
            Compression::Xz => "xz (.xz)",
            Compression::Zstd => "zstd (.zst)",
            Compression::Bzip2 => "bzip2 (.bz2)",
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            Compression::None => "",
            Compression::Gzip => ".gz",
            Compression::Xz => ".xz",
            Compression::Zstd => ".zst",
            Compression::Bzip2 => ".bz2",
        }
    }

    pub fn tool(self) -> Option<&'static str> {
        match self {
            Compression::None => None,
            Compression::Gzip => Some("gzip"),
            Compression::Xz => Some("xz"),
            Compression::Zstd => Some("zstd"),
            Compression::Bzip2 => Some("bzip2"),
        }
    }

    /// Debian/Ubuntu package that provides the tool.
    pub fn package(self) -> &'static str {
        match self {
            Compression::None => "",
            Compression::Gzip => "gzip",
            Compression::Xz => "xz-utils",
            Compression::Zstd => "zstd",
            Compression::Bzip2 => "bzip2",
        }
    }

    pub fn compress_args(self) -> &'static [&'static str] {
        match self {
            Compression::None => &[],
            Compression::Gzip => &["-c"],
            Compression::Xz => &["-c", "-T0"],
            Compression::Zstd => &["-c", "-T0", "-q"],
            Compression::Bzip2 => &["-c"],
        }
    }

    pub fn decompress_args(self) -> &'static [&'static str] {
        match self {
            Compression::None => &[],
            Compression::Zstd => &["-dc", "-q"],
            _ => &["-dc"],
        }
    }

    pub fn from_path(path: &str) -> Compression {
        let p = path.to_ascii_lowercase();
        if p.ends_with(".gz") {
            Compression::Gzip
        } else if p.ends_with(".xz") {
            Compression::Xz
        } else if p.ends_with(".zst") || p.ends_with(".zstd") {
            Compression::Zstd
        } else if p.ends_with(".bz2") {
            Compression::Bzip2
        } else {
            Compression::None
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub mode: Mode,
    /// Image file (Write/Restore) or device (Backup/Clone).
    pub source: String,
    /// Device (Write/Restore/Clone) or image file (Backup).
    pub target: String,
    pub options: DdOptions,
    /// Output compression (Backup only; input compression is detected
    /// from the file extension).
    pub compression: Compression,
    pub unmount: bool,
    pub verify: bool,
    pub checksum: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum Event {
    Stage {
        text: String,
    },
    Progress {
        done: u64,
        total: Option<u64>,
        written: u64,
    },
    Log {
        text: String,
    },
    Done {
        ok: bool,
        message: String,
    },
}
