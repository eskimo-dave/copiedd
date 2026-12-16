//! Complete model of GNU dd's operands: numeric operands, conv=, iflag=,
//! oflag= and status=, plus validation and argument building.

use crate::model::Mode;
use crate::util::shell_quote;
use serde::{Deserialize, Serialize};

pub struct FlagDef {
    pub name: &'static str,
    pub help: &'static str,
}

const fn f(name: &'static str, help: &'static str) -> FlagDef {
    FlagDef { name, help }
}

pub const CONV: &[FlagDef] = &[
    f("ascii", "from EBCDIC to ASCII"),
    f("ebcdic", "from ASCII to EBCDIC"),
    f("ibm", "from ASCII to alternate EBCDIC"),
    f(
        "block",
        "pad newline-terminated records with spaces to cbs-size",
    ),
    f(
        "unblock",
        "replace trailing spaces in cbs-size records with newline",
    ),
    f("lcase", "change upper case to lower case"),
    f("ucase", "change lower case to upper case"),
    f(
        "sparse",
        "try to seek rather than write all-NUL output blocks",
    ),
    f("swab", "swap every pair of input bytes"),
    f(
        "sync",
        "pad every input block with NULs to ibs-size; with block/unblock, pad with spaces",
    ),
    f("excl", "fail if the output file already exists"),
    f("nocreat", "do not create the output file"),
    f("notrunc", "do not truncate the output file"),
    f("noerror", "continue after read errors"),
    f("fdatasync", "physically write output data before finishing"),
    f("fsync", "likewise, but also write metadata"),
];

pub const IFLAG: &[FlagDef] = &[
    f(
        "append",
        "append mode (makes sense only for output; conv=notrunc suggested)",
    ),
    f("direct", "use direct I/O for data"),
    f("directory", "fail unless a directory"),
    f("dsync", "use synchronized I/O for data"),
    f("sync", "use synchronized I/O for data and metadata"),
    f("fullblock", "accumulate full blocks of input"),
    f("nonblock", "use non-blocking I/O"),
    f("noatime", "do not update access time"),
    f("nocache", "discard cached data"),
    f("noctty", "do not assign controlling terminal from file"),
    f("nofollow", "do not follow symbolic links"),
    f("count_bytes", "treat count=N as a byte count"),
    f("skip_bytes", "treat skip=N as a byte count"),
];

pub const OFLAG: &[FlagDef] = &[
    f(
        "append",
        "append mode (makes sense only for output; conv=notrunc suggested)",
    ),
    f("direct", "use direct I/O for data"),
    f("directory", "fail unless a directory"),
    f("dsync", "use synchronized I/O for data"),
    f("sync", "use synchronized I/O for data and metadata"),
    f("nonblock", "use non-blocking I/O"),
    f("noatime", "do not update access time"),
    f("nocache", "discard cached data"),
    f("noctty", "do not assign controlling terminal from file"),
    f("nofollow", "do not follow symbolic links"),
    f("seek_bytes", "treat seek=N as a byte count"),
];

/// conv= flags that cannot be combined (dd refuses them).
const CONV_EXCLUSIVE: &[&[&str]] = &[
    &["ascii", "ebcdic", "ibm"],
    &["block", "unblock"],
    &["lcase", "ucase"],
    &["excl", "nocreat"],
];

/// Flags that make no sense (or fail) when dd writes into a pipe.
const OUT_PIPE_BAD_CONV: &[&str] = &["fsync", "fdatasync", "sparse", "notrunc", "excl", "nocreat"];
/// Only these input flags are kept when dd reads from a pipe.
const IN_PIPE_OK_IFLAG: &[&str] = &["fullblock", "count_bytes", "skip_bytes"];
/// Conversions that change the data, so a byte-for-byte verify can't work.
const DATA_CHANGING_CONV: &[&str] = &[
    "ascii", "ebcdic", "ibm", "block", "unblock", "lcase", "ucase", "swab",
];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NumOpt {
    pub on: bool,
    pub value: String,
}

impl NumOpt {
    fn new(on: bool, value: &str) -> Self {
        Self {
            on,
            value: value.to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Default,
    None,
    Noxfer,
    Progress,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Plumbing {
    pub in_pipe: bool,
    pub out_pipe: bool,
}

#[derive(Default)]
pub struct Report {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DdOptions {
    pub bs: NumOpt,
    pub ibs: NumOpt,
    pub obs: NumOpt,
    pub cbs: NumOpt,
    pub count: NumOpt,
    pub skip: NumOpt,
    pub seek: NumOpt,
    pub conv: Vec<bool>,
    pub iflag: Vec<bool>,
    pub oflag: Vec<bool>,
    pub status: Status,
}

impl Default for DdOptions {
    fn default() -> Self {
        Self::new()
    }
}

fn find(defs: &[FlagDef], name: &str) -> usize {
    defs.iter()
        .position(|d| d.name == name)
        .expect("known dd flag")
}

fn picked(defs: &[FlagDef], vals: &[bool]) -> Vec<&'static str> {
    defs.iter()
        .zip(vals)
        .filter(|(_, on)| **on)
        .map(|(d, _)| d.name)
        .collect()
}

/// Parse a dd size such as `512`, `4M`, `1GiB`, `2x1M` (GNU dd syntax).
pub fn parse_size(s: &str) -> Option<u64> {
    let mut total: u128 = 1;
    for part in s.trim().split('x') {
        total = total.checked_mul(parse_one(part)?)?;
    }
    u64::try_from(total).ok()
}

fn parse_one(p: &str) -> Option<u128> {
    let p = p.trim();
    let idx = p.find(|c: char| !c.is_ascii_digit()).unwrap_or(p.len());
    let (num, suffix) = p.split_at(idx);
    let n: u128 = num.parse().ok()?;
    let mult: u128 = match suffix {
        "" | "c" => 1,
        "w" => 2,
        "b" => 512,
        "kB" | "KB" => 1_000,
        "k" | "K" | "KiB" => 1 << 10,
        "MB" => 1_000_000,
        "M" | "MiB" => 1 << 20,
        "GB" => 1_000_000_000,
        "G" | "GiB" => 1 << 30,
        "TB" => 1_000_000_000_000,
        "T" | "TiB" => 1 << 40,
        "PB" => 1_000_000_000_000_000,
        "P" | "PiB" => 1 << 50,
        _ => return None,
    };
    n.checked_mul(mult)
}

impl DdOptions {
    pub fn new() -> Self {
        Self {
            bs: NumOpt::new(true, "4M"),
            ibs: NumOpt::new(false, "512"),
            obs: NumOpt::new(false, "512"),
            cbs: NumOpt::new(false, "80"),
            count: NumOpt::new(false, "1"),
            skip: NumOpt::new(false, "0"),
            seek: NumOpt::new(false, "0"),
            conv: vec![false; CONV.len()],
            iflag: vec![false; IFLAG.len()],
            oflag: vec![false; OFLAG.len()],
            status: Status::Progress,
        }
    }

    /// Sensible defaults per operation: writes to a device use direct I/O and
    /// fsync so the progress bar is honest and the data is really on the disk.
    pub fn defaults_for(mode: Mode) -> Self {
        let mut o = Self::new();
        if mode != Mode::Backup {
            o.conv[find(CONV, "fsync")] = true;
            o.oflag[find(OFLAG, "direct")] = true;
        }
        o
    }

    pub fn iflag_on(&self, name: &str) -> bool {
        self.iflag[find(IFLAG, name)]
    }

    pub fn conv_on(&self, name: &str) -> bool {
        self.conv[find(CONV, name)]
    }

    /// Call after the user toggled conv flag `i`; turns off conflicting flags.
    pub fn after_conv_change(&mut self, i: usize, now_on: bool) {
        if !now_on {
            return;
        }
        let name = CONV[i].name;
        for group in CONV_EXCLUSIVE.iter().filter(|g| g.contains(&name)) {
            for other in group.iter().filter(|o| **o != name) {
                self.conv[find(CONV, other)] = false;
            }
        }
    }

    pub fn set_status(&mut self, s: Status, on: bool) {
        self.status = if on { s } else { Status::Default };
    }

    fn size(opt: &NumOpt) -> Option<u64> {
        if opt.on {
            parse_size(&opt.value)
        } else {
            None
        }
    }

    /// Input block size dd will really use.
    pub fn in_block(&self) -> u64 {
        Self::size(&self.bs)
            .or_else(|| Self::size(&self.ibs))
            .filter(|b| *b > 0)
            .unwrap_or(512)
    }

    /// How many bytes dd will read from a source of `source_size` bytes.
    pub fn expected_bytes(&self, source_size: u64) -> u64 {
        let ib = self.in_block();
        let mut n = source_size;
        if let Some(s) = Self::size(&self.skip) {
            let bytes = if self.iflag_on("skip_bytes") {
                s
            } else {
                s.saturating_mul(ib)
            };
            n = n.saturating_sub(bytes);
        }
        if let Some(c) = Self::size(&self.count) {
            let bytes = if self.iflag_on("count_bytes") {
                c
            } else {
                c.saturating_mul(ib)
            };
            n = n.min(bytes);
        }
        n
    }

    /// True when the output is expected to be byte-identical to the input
    /// (so a read-back comparison is meaningful).
    pub fn verify_compatible(&self) -> bool {
        !self.skip.on && !self.seek.on && !DATA_CHANGING_CONV.iter().any(|c| self.conv_on(c))
    }

    pub fn validate(&self) -> Report {
        let mut r = Report::default();
        let sized = [
            ("bs", &self.bs, false),
            ("ibs", &self.ibs, false),
            ("obs", &self.obs, false),
            ("cbs", &self.cbs, false),
            ("count", &self.count, true),
            ("skip", &self.skip, true),
            ("seek", &self.seek, true),
        ];
        for (name, opt, zero_ok) in sized {
            if !opt.on {
                continue;
            }
            match parse_size(&opt.value) {
                None => r.errors.push(format!(
                    "{name}={} is not a valid number (examples: 512, 4M, 1GiB, 2x1M)",
                    opt.value
                )),
                Some(0) if !zero_ok => r.errors.push(format!("{name} must be greater than zero")),
                _ => {}
            }
        }
        for group in CONV_EXCLUSIVE {
            let on: Vec<_> = group.iter().filter(|n| self.conv_on(n)).collect();
            if on.len() > 1 {
                r.errors
                    .push(format!("conv= cannot combine {}", group.join(", ")));
            }
        }
        if (self.conv_on("block") || self.conv_on("unblock")) && !self.cbs.on {
            r.errors
                .push("conv=block/unblock needs cbs= to be set".into());
        }
        if self.bs.on && (self.ibs.on || self.obs.on) {
            r.warnings.push("ibs/obs are ignored when bs is set".into());
        }
        if self.conv_on("noerror") {
            if self.conv_on("sync") {
                r.warnings.push("conv=noerror hides read errors and the copy may be damaged; for a failing drive ddrescue is safer".into());
            } else {
                r.warnings.push("conv=noerror without conv=sync shifts the data after a read error; add sync, or use ddrescue for a failing drive".into());
            }
        }
        if self.status != Status::Progress {
            r.warnings
                .push("status=progress is off: the progress bar will not move".into());
        }
        r
    }

    /// Build the dd operand list. Returns `(args, notes)` where notes lists
    /// options that were dropped because they cannot work with a pipe.
    pub fn args(
        &self,
        input: Option<&str>,
        output: Option<&str>,
        p: Plumbing,
    ) -> (Vec<String>, Vec<String>) {
        let mut a = Vec::new();
        let mut notes = Vec::new();
        if let Some(i) = input {
            a.push(format!("if={i}"));
        }
        if let Some(o) = output {
            a.push(format!("of={o}"));
        }
        for (name, opt) in [
            ("bs", &self.bs),
            ("ibs", &self.ibs),
            ("obs", &self.obs),
            ("cbs", &self.cbs),
            ("count", &self.count),
            ("skip", &self.skip),
        ] {
            if opt.on {
                a.push(format!("{name}={}", opt.value.trim()));
            }
        }
        if self.seek.on {
            if p.out_pipe {
                notes.push("seek= ignored: output is a pipe".to_string());
            } else {
                a.push(format!("seek={}", self.seek.value.trim()));
            }
        }

        let mut conv = Vec::new();
        for name in picked(CONV, &self.conv) {
            if p.out_pipe && OUT_PIPE_BAD_CONV.contains(&name) {
                notes.push(format!("conv={name} ignored: output is a compressor pipe"));
            } else {
                conv.push(name);
            }
        }
        if !conv.is_empty() {
            a.push(format!("conv={}", conv.join(",")));
        }

        let mut iflag = Vec::new();
        for name in picked(IFLAG, &self.iflag) {
            if p.in_pipe && !IN_PIPE_OK_IFLAG.contains(&name) {
                notes.push(format!(
                    "iflag={name} ignored: input is a decompressor pipe"
                ));
            } else {
                iflag.push(name);
            }
        }
        if p.in_pipe && !iflag.contains(&"fullblock") {
            iflag.push("fullblock");
        }
        if !iflag.is_empty() {
            a.push(format!("iflag={}", iflag.join(",")));
        }

        let oflag = picked(OFLAG, &self.oflag);
        if p.out_pipe {
            if !oflag.is_empty() {
                notes.push("oflag= ignored: output is a compressor pipe".to_string());
            }
        } else if !oflag.is_empty() {
            a.push(format!("oflag={}", oflag.join(",")));
        }

        match self.status {
            Status::Default => {}
            Status::None => a.push("status=none".into()),
            Status::Noxfer => a.push("status=noxfer".into()),
            Status::Progress => a.push("status=progress".into()),
        }
        (a, notes)
    }

    /// Human-readable command line for the GUI preview.
    pub fn preview(&self, input: Option<&str>, output: Option<&str>, p: Plumbing) -> String {
        let (args, _) = self.args(input, output, p);
        let quoted: Vec<String> = args
            .iter()
            .map(|s| match s.split_once('=') {
                Some((k, v)) if k == "if" || k == "of" => format!("{k}={}", shell_quote(v)),
                _ => s.clone(),
            })
            .collect();
        format!("dd {}", quoted.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512"), Some(512));
        assert_eq!(parse_size("4M"), Some(4 << 20));
        assert_eq!(parse_size("1kB"), Some(1000));
        assert_eq!(parse_size("2x1M"), Some(2 << 20));
        assert_eq!(parse_size("1GiB"), Some(1 << 30));
        assert_eq!(parse_size("12q"), None);
        assert_eq!(parse_size(""), None);
    }

    #[test]
    fn default_args() {
        let o = DdOptions::defaults_for(Mode::Write);
        let (a, _) = o.args(Some("a.iso"), Some("/dev/sdb"), Plumbing::default());
        assert_eq!(
            a,
            [
                "if=a.iso",
                "of=/dev/sdb",
                "bs=4M",
                "conv=fsync",
                "oflag=direct",
                "status=progress"
            ]
        );
    }

    #[test]
    fn pipe_filtering() {
        let o = DdOptions::defaults_for(Mode::Write);
        let (a, notes) = o.args(
            None,
            Some("/dev/sdb"),
            Plumbing {
                in_pipe: true,
                out_pipe: false,
            },
        );
        assert!(a.contains(&"iflag=fullblock".to_string()));
        assert!(notes.is_empty());
        let (a, notes) = o.args(
            Some("/dev/sdb"),
            None,
            Plumbing {
                in_pipe: false,
                out_pipe: true,
            },
        );
        assert!(!a
            .iter()
            .any(|s| s.starts_with("conv=") || s.starts_with("oflag=")));
        assert_eq!(notes.len(), 2);
    }

    #[test]
    fn noerror_warns() {
        let mut o = DdOptions::new();
        assert!(o.validate().warnings.is_empty());
        o.conv[find(CONV, "noerror")] = true;
        assert!(o
            .validate()
            .warnings
            .iter()
            .any(|w| w.contains("without conv=sync")));
        o.conv[find(CONV, "sync")] = true;
        assert!(o.validate().warnings.iter().any(|w| w.contains("ddrescue")));
    }

    #[test]
    fn conv_conflicts() {
        let mut o = DdOptions::new();
        let (asc, ebc) = (find(CONV, "ascii"), find(CONV, "ebcdic"));
        o.conv[asc] = true;
        o.conv[ebc] = true;
        o.after_conv_change(ebc, true);
        assert!(!o.conv[asc] && o.conv[ebc]);
    }
}
