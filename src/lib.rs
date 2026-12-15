//! dpkg-query(1)-compatible package database query tool.
//!
//! Reads the dpkg status database (`<admindir>/status`,
//! `<admindir>/available`) plus the per-package info files
//! (`<admindir>/info/<pkg>.<type>`, `<admindir>/diversions`) and
//! answers queries the way Debian's `dpkg-query` does:
//!
//! - `-l/--list [pattern]` — aligned package table with three-letter
//!   status abbreviations (`ii `, `un `, `rc `, …) and the legend
//!   header.
//! - `-W/--show [--showformat FMT] [pattern]` — field-template output
//!   (`${binary:Package}`, `${source:Package}`, `${db:Status-*}`,
//!   `${field;width}` justification, `\n`/`\t`/`\r`/`\\` escapes).
//! - `-s/--status pkg…` — canonical control stanzas (`varbuf_stanza`
//!   field order, not verbatim input).
//! - `-p/--print-avail pkg…` — same for the `available` database.
//! - `-S/--search pattern…` — which package owns a pathname.
//! - `-L/--listfiles pkg…` — files installed by a package, with
//!   diversion annotations.
//! - `--control-list/--control-show/-c/--control-path` — the
//!   per-package `info/` control files.
//!
//! Everything is read-only; `--admindir` selects the database root
//! (default `/var/lib/dpkg`) for testing against fixture trees.
//!
//! The status parser is a line-oriented port of `parse_stanza()` from
//! lib/dpkg/parse.c (including its EOF quirks), with field dispatch
//! (`pkg_parse_field`/`f_*`) and verification (`pkg_parse_verify`)
//! from fields.c, plus the lax-parser warnings and `near line N`
//! diagnostics.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

// ------------------------------------------------------------------
// Debian versions (port of parsehelp.c parseversion + varbufversion).
// ------------------------------------------------------------------

/// A parsed Debian version: `[epoch:]upstream[-revision]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DVersion {
    pub epoch: u32,
    /// Upstream part.
    pub version: String,
    /// Revision part; empty string means absent.
    pub revision: String,
}

impl DVersion {
    /// `dpkg_version_is_informative`.
    pub fn is_informative(&self) -> bool {
        self.epoch != 0 || !self.version.is_empty() || !self.revision.is_empty()
    }

    /// `varbufversion(vdew_nonambig)`.
    pub fn describe(&self) -> String {
        if !self.is_informative() {
            return "<none>".to_string();
        }
        let mut out = String::new();
        if self.epoch != 0 || self.version.contains(':') || self.revision.contains(':') {
            out.push_str(&format!("{}:", self.epoch));
        }
        out.push_str(&self.version);
        if !self.revision.is_empty() {
            out.push('-');
            out.push_str(&self.revision);
        }
        out
    }
}

/// `parseversion()` result: version plus optional (is_error, detail).
pub struct VersionParse {
    pub version: DVersion,
    pub diag: Option<(bool, String)>,
}

fn c_isdigit(b: u8) -> bool {
    b.is_ascii_digit()
}
fn c_isalpha(b: u8) -> bool {
    b.is_ascii_alphabetic()
}
fn c_isalnum(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}
fn c_isblank(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}
fn c_isspace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `parseversion()` from lib/dpkg/parsehelp.c.
pub fn parse_version(string: &str) -> VersionParse {
    let bytes = string.as_bytes();
    let mut start = 0usize;
    while start < bytes.len() && c_isblank(bytes[start]) {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && c_isblank(bytes[end - 1]) {
        end -= 1;
    }
    let s = &string[start..end];

    macro_rules! verr {
        ($($a:tt)*) => {
            return VersionParse {
                version: DVersion::default(),
                diag: Some((true, format!($($a)*))),
            }
        };
    }

    if s.is_empty() {
        verr!("version string is empty");
    }
    // Embedded non-blank after the first run of blanks.
    let sb = s.as_bytes();
    let mut e = 0usize;
    while e < sb.len() && !c_isblank(sb[e]) {
        e += 1;
    }
    let mut p = e;
    while p < sb.len() && c_isblank(sb[p]) {
        p += 1;
    }
    if p < sb.len() {
        verr!("version string has embedded spaces");
    }
    let token = &s[..e];

    let mut epoch: u32 = 0;
    let mut rest = token;
    if let Some(colon) = token.find(':') {
        let pre = &token[..colon];
        // strtol semantics: optional single sign, then digits; anything
        // else means no conversion ("empty") or trailing junk ("not
        // number").
        let pb = pre.as_bytes();
        let mut i = usize::from(pb.first().is_some_and(|&c| c == b'+' || c == b'-'));
        let neg = pb.first() == Some(&b'-');
        let dstart = i;
        while i < pb.len() && c_isdigit(pb[i]) {
            i += 1;
        }
        if i == dstart {
            verr!("epoch in version is empty");
        }
        if i != pb.len() {
            verr!("epoch in version is not number");
        }
        let digits = &pre[if neg || pb.first() == Some(&b'+') {
            1
        } else {
            0
        }..];
        let val: i64 = digits.parse().unwrap_or(i64::MAX);
        let val = if neg { -val } else { val };
        if val < 0 {
            verr!("epoch in version is negative");
        }
        if val > i32::MAX as i64 {
            verr!("epoch in version is too big");
        }
        epoch = val as u32;
        rest = &token[colon + 1..];
        if rest.is_empty() {
            verr!("nothing after colon in version number");
        }
    }

    let (upstream, revision) = match rest.rfind('-') {
        Some(h) => {
            if h + 1 == rest.len() {
                verr!("revision number is empty");
            }
            (&rest[..h], &rest[h + 1..])
        }
        None => (rest, ""),
    };
    if upstream.is_empty() {
        verr!("version number is empty");
    }

    // Soft checks → warnings (lax keeps them non-fatal).
    let mut warn: Option<&str> = None;
    let ub = upstream.as_bytes();
    if !c_isdigit(ub[0]) {
        warn = Some("version number does not start with digit");
    } else {
        for &c in &ub[1..] {
            if !(c_isdigit(c) || c_isalpha(c) || matches!(c, b'.' | b'-' | b'+' | b'~' | b':')) {
                warn = Some("invalid character in version number");
                break;
            }
        }
    }
    if warn.is_none() {
        for &c in revision.as_bytes() {
            if !(c_isdigit(c) || c_isalpha(c) || matches!(c, b'.' | b'+' | b'~')) {
                warn = Some("invalid character in revision number");
                break;
            }
        }
    }

    VersionParse {
        version: DVersion {
            epoch,
            version: upstream.to_string(),
            revision: revision.to_string(),
        },
        diag: warn.map(|m| (false, m.to_string())),
    }
}

// ------------------------------------------------------------------
// Name legality + arch model.
// ------------------------------------------------------------------

/// `pkg_name_is_illegal()` — Some(reason) when illegal.
pub fn pkg_name_is_illegal(name: &str) -> Option<String> {
    const ALSOALLOWED: &str = "-+._";
    let b = name.as_bytes();
    if b.is_empty() {
        return Some("may not be empty string".to_string());
    }
    if !c_isalnum(b[0]) {
        return Some("must start with an alphanumeric character".to_string());
    }
    for &c in &b[1..] {
        if !(c_isalnum(c) || ALSOALLOWED.contains(c as char)) {
            return Some(format!(
                "character '{}' not allowed (only letters, digits and characters '{}')",
                c as char, ALSOALLOWED
            ));
        }
    }
    None
}

/// `dpkg_arch_name_is_illegal()`.
pub fn arch_name_is_illegal(name: &str) -> Option<String> {
    let b = name.as_bytes();
    if b.is_empty() {
        return Some("may not be empty string".to_string());
    }
    if !c_isalnum(b[0]) {
        return Some("must start with an alphanumeric".to_string());
    }
    for &c in &b[1..] {
        if !(c_isalnum(c) || c == b'-') {
            return Some(format!(
                "character '{}' not allowed (only letters, digits and characters '{}')",
                c as char, "-"
            ));
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchKind {
    None,
    Empty,
    Wildcard,
    All,
    Native,
    Foreign,
    Illegal,
}

/// A `struct dpkg_arch`.
#[derive(Debug, Clone)]
pub struct Arch {
    pub name: String,
    pub kind: ArchKind,
}

impl Arch {
    fn none() -> Self {
        Self {
            name: String::new(),
            kind: ArchKind::None,
        }
    }
    fn empty() -> Self {
        Self {
            name: String::new(),
            kind: ArchKind::Empty,
        }
    }
}

/// Native architecture (`dpkg --print-architecture`).
pub fn native_arch_name() -> String {
    if let Ok(out) = std::process::Command::new("dpkg")
        .args(["--print-architecture"])
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    "amd64".to_string()
}

/// `dpkg_arch_find`.
pub fn arch_find(name: Option<&str>, native: &str) -> Arch {
    match name {
        None => Arch::none(),
        Some("") => Arch::empty(),
        Some(n) => {
            let kind = if n == "any" {
                ArchKind::Wildcard
            } else if n == "all" {
                ArchKind::All
            } else if n == native {
                ArchKind::Native
            } else if arch_name_is_illegal(n).is_some() {
                ArchKind::Illegal
            } else {
                ArchKind::Foreign
            };
            Arch {
                name: n.to_string(),
                kind,
            }
        }
    }
}

/// `dpkg_arch_describe`.
pub fn arch_describe(a: &Arch) -> &str {
    match a.kind {
        ArchKind::None => "<none>",
        ArchKind::Empty => "<empty>",
        _ => a.name.as_str(),
    }
}

// ------------------------------------------------------------------
// Package model.
// ------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Want {
    #[default]
    Unknown,
    Install,
    Hold,
    Deinstall,
    Purge,
}

impl Want {
    fn name(self) -> &'static str {
        ["unknown", "install", "hold", "deinstall", "purge"][self as usize]
    }
    fn abbrev(self) -> char {
        ['u', 'i', 'h', 'r', 'p'][self as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Eflag {
    #[default]
    Ok,
    Reinstreq,
}

impl Eflag {
    fn name(self) -> &'static str {
        ["ok", "reinstreq"][self as usize]
    }
    fn abbrev(self) -> char {
        [' ', 'R'][self as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Status {
    #[default]
    NotInstalled,
    ConfigFiles,
    HalfInstalled,
    Unpacked,
    HalfConfigured,
    TriggersAwaited,
    TriggersPending,
    Installed,
}

impl Status {
    fn name(self) -> &'static str {
        [
            "not-installed",
            "config-files",
            "half-installed",
            "unpacked",
            "half-configured",
            "triggers-awaited",
            "triggers-pending",
            "installed",
        ][self as usize]
    }
    fn abbrev(self) -> char {
        ['n', 'c', 'H', 'U', 'F', 'W', 't', 'i'][self as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiArch {
    No,
    Same,
    Allowed,
    Foreign,
}

impl MultiArch {
    fn name(self) -> &'static str {
        ["no", "same", "allowed", "foreign"][self as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Priority {
    Required,
    Important,
    Standard,
    Optional,
    Extra,
    #[default]
    Unknown,
    Other,
}

impl Priority {
    fn name(self) -> &'static str {
        [
            "required",
            "important",
            "standard",
            "optional",
            "extra",
            "unknown",
        ][self as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepKind {
    Replaces,
    Provides,
    Depends,
    PreDepends,
    Recommends,
    Suggests,
    Breaks,
    Conflicts,
    Enhances,
}

impl DepKind {
    fn field_name(self) -> &'static str {
        [
            "Replaces",
            "Provides",
            "Depends",
            "Pre-Depends",
            "Recommends",
            "Suggests",
            "Breaks",
            "Conflicts",
            "Enhances",
        ][self as usize]
    }
}

pub const REL_NONE: i32 = 0;
pub const REL_EQ: i32 = 1;
pub const REL_LT: i32 = 2;
pub const REL_GT: i32 = 4;

#[derive(Debug, Clone)]
pub struct DepPossi {
    /// Lowercased set name.
    pub name: String,
    pub arch_qual: Option<String>,
    pub verrel: i32,
    pub version: DVersion,
}

#[derive(Debug, Clone)]
pub struct Dependency {
    pub kind: DepKind,
    pub possis: Vec<DepPossi>,
}

#[derive(Debug, Clone)]
pub struct Conffile {
    pub name: String,
    pub hash: String,
    pub obsolete: bool,
    pub remove_on_upgrade: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ArchiveEntry {
    pub name: Option<String>,
    pub size: Option<String>,
    pub md5sum: Option<String>,
    pub msdosname: Option<String>,
}

/// One pkgbin (installed or available).
#[derive(Debug, Clone)]
pub struct PkgBin {
    pub essential: bool,
    pub protected: bool,
    pub installedsize: Option<String>,
    pub origin: Option<String>,
    pub maintainer: Option<String>,
    pub bugs: Option<String>,
    pub source: Option<String>,
    pub description: Option<String>,
    pub version: DVersion,
    pub conffiles: Vec<Conffile>,
    pub deps: Vec<Dependency>,
    pub arbs: Vec<(String, String)>,
    pub arch: Arch,
    pub multiarch: MultiArch,
}

impl Default for PkgBin {
    fn default() -> Self {
        Self {
            essential: false,
            protected: false,
            installedsize: None,
            origin: None,
            maintainer: None,
            bugs: None,
            source: None,
            description: None,
            version: DVersion::default(),
            conffiles: Vec::new(),
            deps: Vec::new(),
            arbs: Vec::new(),
            arch: Arch::none(),
            multiarch: MultiArch::No,
        }
    }
}

impl PkgBin {
    /// `pkgbin_blank`.
    fn blank(&mut self) {
        self.essential = false;
        self.protected = false;
        self.installedsize = None;
        self.origin = None;
        self.maintainer = None;
        self.bugs = None;
        self.source = None;
        self.version = DVersion::default();
        self.conffiles.clear();
        self.deps.clear();
        self.arbs.clear();
        self.description = None;
    }
}

/// A `struct pkginfo` (one arch instance).
#[derive(Debug, Clone, Default)]
pub struct Pkg {
    pub want: Want,
    pub eflag: Eflag,
    pub status: Status,
    pub priority: Priority,
    pub otherpriority: Option<String>,
    pub section: Option<String>,
    pub configversion: DVersion,
    pub trigpend: Vec<String>,
    pub trigaw: Vec<String>,
    pub installed: PkgBin,
    pub available: PkgBin,
    pub archives: Vec<ArchiveEntry>,
    /// Canonical file names from the .list infodb file (ensure_pkg_files).
    pub files: Vec<String>,
    /// Whether ensure_pkg_files has run for this instance.
    pub files_loaded: bool,
}

/// `struct pkgset`.
#[derive(Debug, Default)]
pub struct PkgSet {
    pub name: String,
    pub pkgs: Vec<Pkg>,
    /// Creation order (pkg_hash bucket-chain insertion order).
    pub seq: u64,
}

// ------------------------------------------------------------------
// Display helpers.
// ------------------------------------------------------------------

/// `pkgbin_name_needs_arch(pnaw_nonambig)`.
pub fn needs_arch(bin: &PkgBin, _native: &str) -> bool {
    if matches!(bin.arch.kind, ArchKind::None | ArchKind::Empty) {
        return false;
    }
    if bin.multiarch == MultiArch::Same {
        return true;
    }
    if matches!(bin.arch.kind, ArchKind::Native | ArchKind::All) {
        return false;
    }
    true
}

/// `pkgbin_name(pnaw_nonambig)`.
pub fn pkg_display_name(set_name: &str, bin: &PkgBin, native: &str) -> String {
    if needs_arch(bin, native) {
        format!("{set_name}:{}", bin.arch.name)
    } else {
        set_name.to_string()
    }
}

/// `pkg_synopsis`.
pub fn pkg_synopsis(pkg: &Pkg) -> String {
    let desc = pkg
        .installed
        .description
        .as_deref()
        .or(pkg.available.description.as_deref())
        .unwrap_or("(no description available)");
    match desc.find('\n') {
        Some(i) => desc[..i].to_string(),
        None => desc.to_string(),
    }
}

/// `pkg_is_informative`.
pub fn pkg_is_informative(pkg: &Pkg, bin: &PkgBin) -> bool {
    if std::ptr::eq(bin, &pkg.installed)
        && (pkg.want != Want::Unknown
            || pkg.eflag != Eflag::Ok
            || pkg.status != Status::NotInstalled
            || pkg.configversion.is_informative())
    {
        return true;
    }
    !bin.deps.is_empty()
        || bin.description.is_some()
        || bin.maintainer.is_some()
        || bin.origin.is_some()
        || bin.bugs.is_some()
        || bin.installedsize.is_some()
        || bin.source.is_some()
        || bin.version.is_informative()
        || !bin.conffiles.is_empty()
        || !bin.arbs.is_empty()
}

// ------------------------------------------------------------------
// parse_stanza port (line-oriented, verified against dpkg-deb port).
// ------------------------------------------------------------------

/// Fatal parse diagnostic (ohshit path).
pub struct ParseFatal {
    pub msg: String,
}

/// `parsedb_state` context.
struct Pdb<'a> {
    filename: &'a str,
    /// Lowercased Package name once seen (for `package 'x'` prefix).
    pkg_name: Option<String>,
    /// Arch/multiarch seen so far for arch-qualified error names.
    arch_name: String,
    arch_kind: ArchKind,
    multiarch_same: bool,
    native: String,
}

impl<'a> Pdb<'a> {
    fn pkg_part(&self) -> String {
        match &self.pkg_name {
            Some(name) => {
                // pkgbin_name(pnaw_nonambig) approximation on the
                // partially parsed bin.
                let mut shown = name.clone();
                let needs = self.multiarch_same
                    || (!matches!(self.arch_kind, ArchKind::None | ArchKind::Empty)
                        && self.arch_kind != ArchKind::Native
                        && self.arch_kind != ArchKind::All);
                if needs {
                    shown.push(':');
                    shown.push_str(&self.arch_name);
                }
                format!(" package '{shown}'")
            }
            None => String::new(),
        }
    }

    fn prefix(&self, lno: usize) -> String {
        format!(
            "parsing file '{}' near line {}{}:\n ",
            self.filename,
            lno,
            self.pkg_part()
        )
    }

    fn perr(&self, lno: usize, msg: &str) -> ParseFatal {
        ParseFatal {
            msg: format!("{}{}", self.prefix(lno), msg),
        }
    }

    fn pwarn(&self, lno: usize, msg: &str) {
        eprintln!("dpkg-query: warning: {}{}", self.prefix(lno), msg);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum NvMode {
    Last,
    Next,
    Fallback,
}

/// `parse_nv`.
fn parse_nv<'a>(mode: NvMode, s: &'a str, table: &[(&str, i32)]) -> Result<(i32, &'a str), String> {
    if s.is_empty() {
        return Err("is missing a value".to_string());
    }
    let lower = s.to_ascii_lowercase();
    for &(name, val) in table {
        if lower.len() >= name.len() && lower[..name.len()] == *name {
            let mut end = name.len();
            let b = s.as_bytes();
            while end < b.len() && c_isspace(b[end]) {
                end += 1;
            }
            if mode != NvMode::Next && end < b.len() {
                return Err("has trailing junk".to_string());
            }
            return Ok((val, &s[end..]));
        }
    }
    if mode == NvMode::Fallback {
        return Ok((-1, ""));
    }
    Err(format!("has invalid value '{:.50}'", s))
}

const WANTINFOS: &[(&str, i32)] = &[
    ("unknown", 0),
    ("install", 1),
    ("hold", 2),
    ("deinstall", 3),
    ("purge", 4),
];
const EFLAGINFOS: &[(&str, i32)] = &[("ok", 0), ("reinstreq", 1)];
const STATUSINFOS: &[(&str, i32)] = &[
    ("not-installed", 0),
    ("config-files", 1),
    ("half-installed", 2),
    ("unpacked", 3),
    ("half-configured", 4),
    ("triggers-awaited", 5),
    ("triggers-pending", 6),
    ("installed", 7),
];
const BOOLEANINFOS: &[(&str, i32)] = &[("no", 0), ("yes", 1)];
const MULTIARCHINFOS: &[(&str, i32)] = &[("no", 0), ("same", 1), ("allowed", 2), ("foreign", 3)];
// NB: upstream priorityinfos is a value-indexed table where PKG_PRIO_OTHER
// leaves a NULL hole, so "unknown" is unreachable and parses as OTHER.
const PRIORITYINFOS: &[(&str, i32)] = &[
    ("required", 0),
    ("important", 1),
    ("standard", 2),
    ("optional", 3),
    ("extra", 4),
];

#[derive(Clone, Copy, PartialEq)]
enum BinSlot {
    Installed,
    Available,
}

/// Per-stanza build state.
struct Builder {
    pkg: Pkg,
    pkg_set_name: Option<String>,
    stanza_section: Option<String>,
    stanza_priority: Priority,
    stanza_otherpriority: Option<String>,
    archives: Vec<ArchiveEntry>,
    archives_started: bool,
    archives_short: bool,
}

impl Builder {
    fn new() -> Self {
        Self {
            pkg: Pkg::default(),
            pkg_set_name: None,
            stanza_section: None,
            stanza_priority: Priority::Unknown,
            stanza_otherpriority: None,
            archives: Vec::new(),
            archives_started: false,
            archives_short: false,
        }
    }

    fn bin_mut(&mut self, slot: BinSlot) -> &mut PkgBin {
        match slot {
            BinSlot::Installed => &mut self.pkg.installed,
            BinSlot::Available => &mut self.pkg.available,
        }
    }

    fn bin(&self, slot: BinSlot) -> &PkgBin {
        match slot {
            BinSlot::Installed => &self.pkg.installed,
            BinSlot::Available => &self.pkg.available,
        }
    }
}

/// A raw parsed stanza ready for db insertion.
struct RawStanza {
    builder: Builder,
}

/// `path_skip_slash_dotslash`.
fn skip_slash_dotslash(path: &str) -> &str {
    let mut p = path;
    loop {
        if let Some(r) = p.strip_prefix('/') {
            p = r;
        } else if let Some(r) = p.strip_prefix("./") {
            p = r;
        } else {
            return p;
        }
    }
}

/// Last word before `from` inside `pseudo` (which models the C code's
/// `value[-1] == ' '` invariant by prepending a space).
fn conff_lastword(pseudo: &str, from: usize, endent: usize) -> Option<(usize, usize, usize)> {
    let vb = pseudo.as_bytes();
    if from <= 1 || from > vb.len() {
        return None;
    }
    // Search backwards from `from - 1` for ' '.
    let mut lastspc = from;
    loop {
        if lastspc == 0 {
            return None;
        }
        lastspc -= 1;
        if vb[lastspc] == b' ' {
            break;
        }
        if lastspc <= 1 {
            return None;
        }
    }
    if lastspc <= 1 || lastspc >= endent.saturating_sub(1) {
        return None;
    }
    Some((lastspc + 1, from - (lastspc + 1), lastspc))
}

/// `f_conffiles`.
fn parse_conffiles(
    pdb: &Pdb,
    lno: usize,
    value: &str,
    slot_bin: &mut PkgBin,
) -> Result<(), ParseFatal> {
    let vb = value.as_bytes();
    let mut pos = 0usize;
    while pos < vb.len() {
        let c = vb[pos];
        pos += 1;
        if c == b'\n' {
            continue;
        }
        if c != b' ' {
            return Err(pdb.perr(
                lno,
                &format!(
                    "value for 'Conffiles' field has line starting with non-space '{}'",
                    c as char
                ),
            ));
        }
        let line_start = pos;
        let mut endent = pos;
        while endent < vb.len() && vb[endent] != b'\n' {
            endent += 1;
        }
        let line = &value[line_start..endent];
        // Model `value[-1] == ' '`: prepend a space.
        let pseudo = format!(" {line}");
        let pend = pseudo.len();
        let malformed = |pdb: &Pdb| {
            pdb.perr(
                lno,
                &format!(
                    "value for 'Conffiles' field has malformed line '{:.250}'",
                    line
                ),
            )
        };
        let (mut ws, mut wl, mut new_from) = match conff_lastword(&pseudo, pend, pend) {
            Some(t) => t,
            None => return Err(malformed(pdb)),
        };
        let word_at = |a: usize, l: usize| pseudo[a..a + l].to_string();
        let mut flags_obsolete = false;
        let mut flags_rou = false;
        if wl == "remove-on-upgrade".len() && word_at(ws, wl) == "remove-on-upgrade" {
            flags_rou = true;
            match conff_lastword(&pseudo, new_from, pend) {
                Some(t) => {
                    ws = t.0;
                    wl = t.1;
                    new_from = t.2;
                }
                None => return Err(malformed(pdb)),
            }
        }
        if wl == "obsolete".len() && word_at(ws, wl) == "obsolete" {
            flags_obsolete = true;
            match conff_lastword(&pseudo, new_from, pend) {
                Some(t) => {
                    ws = t.0;
                    wl = t.1;
                    new_from = t.2;
                }
                None => return Err(malformed(pdb)),
            }
        }
        // Filename: pseudo[1..new_from] minus leading /./ components.
        let fname_raw = &pseudo[1..new_from];
        let fname = skip_slash_dotslash(fname_raw);
        let skipped = fname_raw.len() - fname.len();
        let name_len = new_from.saturating_sub(1 + skipped);
        if name_len == 0 {
            return Err(pdb.perr(
                lno,
                "root or empty directory listed as a conffile in 'Conffiles' field",
            ));
        }
        let cf_name = format!("/{}", &fname[..name_len.min(fname.len())]);
        let cf_hash = word_at(ws, wl);
        slot_bin.conffiles.push(Conffile {
            name: cf_name,
            hash: cf_hash,
            obsolete: flags_obsolete,
            remove_on_upgrade: flags_rou,
        });
        pos = endent;
        if pos < vb.len() && vb[pos] == b'\n' {
            pos += 1;
        }
    }
    Ok(())
}

/// `f_dependency`.
fn parse_dependency(
    pdb: &Pdb,
    lno: usize,
    value: &str,
    kind: DepKind,
    native: &str,
    slot_bin: &mut PkgBin,
) -> Result<(), ParseFatal> {
    if value.is_empty() {
        return Ok(());
    }
    let b = value.as_bytes();
    let mut p = 0usize;
    let depname_show = |n: &str| n.chars().take(255).collect::<String>();
    loop {
        let mut possis: Vec<DepPossi> = Vec::new();
        loop {
            let ns = p;
            while p < b.len()
                && !c_isspace(b[p])
                && b[p] != b':'
                && b[p] != b'('
                && b[p] != b','
                && b[p] != b'|'
            {
                p += 1;
            }
            let name_raw = &value[ns..p];
            if name_raw.is_empty() {
                return Err(pdb.perr(
                    lno,
                    &format!(
                        "'{}' field, missing package name, or garbage where package name expected",
                        kind.field_name()
                    ),
                ));
            }
            if let Some(e) = pkg_name_is_illegal(name_raw) {
                return Err(pdb.perr(
                    lno,
                    &format!(
                        "'{}' field, invalid package name '{}': {}",
                        kind.field_name(),
                        depname_show(name_raw),
                        e
                    ),
                ));
            }
            let dep_name = name_raw.to_lowercase();

            let mut arch_qual: Option<String> = None;
            if p < b.len() && b[p] == b':' {
                p += 1;
                let as_ = p;
                while p < b.len()
                    && !c_isspace(b[p])
                    && b[p] != b'('
                    && b[p] != b','
                    && b[p] != b'|'
                {
                    p += 1;
                }
                let aname = &value[as_..p];
                if aname.is_empty() {
                    return Err(pdb.perr(
                        lno,
                        &format!(
                            "'{}' field, missing architecture name, or garbage where architecture name expected",
                            kind.field_name()
                        ),
                    ));
                }
                if let Some(e) = arch_name_is_illegal(aname) {
                    return Err(pdb.perr(
                        lno,
                        &format!(
                            "'{}' field, reference to '{}': invalid architecture name '{}': {}",
                            kind.field_name(),
                            depname_show(&dep_name),
                            depname_show(aname),
                            e
                        ),
                    ));
                }
                let _ = native;
                arch_qual = Some(aname.to_string());
            }

            while p < b.len() && c_isspace(b[p]) {
                p += 1;
            }

            let mut verrel = REL_NONE;
            let mut dver = DVersion::default();
            if p < b.len() && b[p] == b'(' {
                p += 1;
                while p < b.len() && c_isspace(b[p]) {
                    p += 1;
                }
                if p < b.len() {
                    let c1 = b[p];
                    if c1 == b'<' || c1 == b'>' {
                        p += 1;
                        verrel = if c1 == b'<' { REL_LT } else { REL_GT };
                        if p < b.len() {
                            let c2 = b[p];
                            if c2 == b'=' {
                                verrel |= REL_EQ;
                                p += 1;
                            } else if c2 == c1 {
                                p += 1;
                            } else if c2 == b'<' || c2 == b'>' {
                                return Err(pdb.perr(
                                    lno,
                                    &format!(
                                        "'{}' field, reference to '{}':\n bad version relationship {}{}",
                                        kind.field_name(),
                                        depname_show(&dep_name),
                                        c1 as char,
                                        c2 as char
                                    ),
                                ));
                            } else {
                                pdb.pwarn(
                                    lno,
                                    &format!(
                                        "'{}' field, reference to '{}':\n '{}' is obsolete, use '{}=' or '{}{}' instead",
                                        kind.field_name(),
                                        depname_show(&dep_name),
                                        c1 as char,
                                        c1 as char,
                                        c1 as char,
                                        c1 as char
                                    ),
                                );
                                verrel |= REL_EQ;
                            }
                        }
                    } else if c1 == b'=' {
                        verrel = REL_EQ;
                        p += 1;
                    } else {
                        pdb.pwarn(
                            lno,
                            &format!(
                                "'{}' field, reference to '{}':\n implicit exact match on version number, suggest using '=' instead",
                                kind.field_name(),
                                depname_show(&dep_name)
                            ),
                        );
                        verrel = REL_EQ;
                    }
                }
                if verrel != REL_EQ && kind == DepKind::Provides {
                    pdb.pwarn(
                        lno,
                        &format!(
                            "'{}' field, reference to '{}': only exact versions may be used for '{}' field",
                            kind.field_name(),
                            depname_show(&dep_name),
                            kind.field_name()
                        ),
                    );
                }
                if p < b.len() && !(c_isspace(b[p]) || c_isalnum(b[p])) {
                    pdb.pwarn(
                        lno,
                        &format!(
                            "'{}' field, reference to '{}':\n version value starts with non-alphanumeric, suggest adding a space",
                            kind.field_name(),
                            depname_show(&dep_name)
                        ),
                    );
                }
                while p < b.len() && c_isspace(b[p]) {
                    p += 1;
                }
                let vs = p;
                while p < b.len() && b[p] != b')' && b[p] != b'(' {
                    if c_isspace(b[p]) {
                        break;
                    }
                    p += 1;
                }
                let vlen = p - vs;
                while p < b.len() && c_isspace(b[p]) {
                    p += 1;
                }
                if p >= b.len() {
                    return Err(pdb.perr(
                        lno,
                        &format!(
                            "'{}' field, reference to '{}': version unterminated",
                            kind.field_name(),
                            depname_show(&dep_name)
                        ),
                    ));
                }
                if b[p] != b')' {
                    return Err(pdb.perr(
                        lno,
                        &format!(
                            "'{}' field, reference to '{}': version contains '{}' instead of ')'",
                            kind.field_name(),
                            depname_show(&dep_name),
                            b[p] as char
                        ),
                    ));
                }
                let vstr = &value[vs..vs + vlen];
                let vp = parse_version(vstr);
                if let Some((is_err, detail)) = vp.diag {
                    if is_err {
                        return Err(pdb.perr(
                            lno,
                            &format!(
                                "'{}' field, reference to '{}': version '{}': {}",
                                kind.field_name(),
                                depname_show(&dep_name),
                                vstr,
                                detail
                            ),
                        ));
                    }
                    pdb.pwarn(
                        lno,
                        &format!(
                            "'{}' field, reference to '{}': version '{}': {}",
                            kind.field_name(),
                            depname_show(&dep_name),
                            vstr,
                            detail
                        ),
                    );
                }
                dver = vp.version;
                p += 1;
                while p < b.len() && c_isspace(b[p]) {
                    p += 1;
                }
            }

            possis.push(DepPossi {
                name: dep_name,
                arch_qual,
                verrel,
                version: dver,
            });

            if p >= b.len() || b[p] == b',' {
                break;
            }
            if b[p] != b'|' {
                return Err(pdb.perr(
                    lno,
                    &format!(
                        "'{}' field, syntax error after reference to package '{}'",
                        kind.field_name(),
                        possis.last().map(|d| d.name.clone()).unwrap_or_default()
                    ),
                ));
            }
            if matches!(
                kind,
                DepKind::Conflicts | DepKind::Breaks | DepKind::Provides | DepKind::Replaces
            ) {
                return Err(pdb.perr(
                    lno,
                    &format!(
                        "alternatives ('|') not allowed in '{}' field",
                        kind.field_name()
                    ),
                ));
            }
            p += 1;
            while p < b.len() && c_isspace(b[p]) {
                p += 1;
            }
        }
        slot_bin.deps.push(Dependency { kind, possis });
        if p >= b.len() {
            break;
        }
        p += 1; // consume ','
        while p < b.len() && c_isspace(b[p]) {
            p += 1;
        }
    }
    Ok(())
}

/// Canonical fieldinfo name for a field name (case-insensitive).
fn canonical_field(name: &str) -> Option<&'static str> {
    const NAMES: &[&str] = &[
        "Package",
        "Essential",
        "Protected",
        "Status",
        "Priority",
        "Section",
        "Installed-Size",
        "Origin",
        "Maintainer",
        "Bugs",
        "Architecture",
        "Multi-Arch",
        "Source",
        "Version",
        "Config-Version",
        "Replaces",
        "Provides",
        "Depends",
        "Pre-Depends",
        "Recommends",
        "Suggests",
        "Breaks",
        "Conflicts",
        "Enhances",
        "Conffiles",
        "Filename",
        "Size",
        "MD5sum",
        "MSDOS-Filename",
        "Description",
        "Triggers-Pending",
        "Triggers-Awaited",
        "Recommended",
        "Optional",
        "Class",
        "Revision",
        "Package-Revision",
        "Package_Revision",
    ];
    NAMES.iter().copied().find(|n| n.eq_ignore_ascii_case(name))
}

/// `pkg_parse_field` + f_* dispatch.
#[allow(clippy::too_many_arguments)]
fn parse_field(
    pdb: &mut Pdb,
    lno: usize,
    name: &str,
    value: &str,
    slot: BinSlot,
    builder: &mut Builder,
    recordavailable: bool,
    rejectstatus: bool,
    native: &str,
    encountered: &mut std::collections::HashMap<String, usize>,
) -> Result<(), ParseFatal> {
    if let Some(cname) = canonical_field(name) {
        let e = encountered.entry(cname.to_string()).or_insert(0);
        if *e > 0 {
            return Err(pdb.perr(lno, &format!("duplicate value for '{cname}' field")));
        }
        *e += 1;
        dispatch_known(
            pdb,
            lno,
            cname,
            value,
            slot,
            builder,
            recordavailable,
            rejectstatus,
            native,
        )
    } else {
        if name.len() < 2 {
            return Err(pdb.perr(lno, &format!("user-defined field name '{name}' too short")));
        }
        let bin = builder.bin_mut(slot);
        if bin.arbs.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            return Err(pdb.perr(
                lno,
                &format!("duplicate value for user-defined field '{name}'"),
            ));
        }
        bin.arbs.push((name.to_string(), value.to_string()));
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_known(
    pdb: &mut Pdb,
    lno: usize,
    name: &str,
    value: &str,
    slot: BinSlot,
    builder: &mut Builder,
    recordavailable: bool,
    rejectstatus: bool,
    native: &str,
) -> Result<(), ParseFatal> {
    match name {
        "Package" => {
            if let Some(e) = pkg_name_is_illegal(value) {
                return Err(pdb.perr(
                    lno,
                    &format!("invalid package name in 'Package' field: {e}"),
                ));
            }
            let lname = value.to_lowercase();
            pdb.pkg_name = Some(lname.clone());
            builder.pkg_set_name = Some(lname);
        }
        "Essential" | "Protected" => {
            if !value.is_empty() {
                match parse_nv(NvMode::Last, value, BOOLEANINFOS) {
                    Ok((v, _)) => {
                        let b = builder.bin_mut(slot);
                        if name == "Essential" {
                            b.essential = v != 0;
                        } else {
                            b.protected = v != 0;
                        }
                    }
                    Err(e) => {
                        return Err(pdb.perr(lno, &format!("boolean (yes/no) '{name}' field: {e}")));
                    }
                }
            }
        }
        "Status" => {
            if rejectstatus {
                return Err(pdb.perr(lno, "value for 'Status' field not allowed in this context"));
            }
            if recordavailable {
                return Ok(());
            }
            let mut rest = value;
            let (w, r) = parse_nv(NvMode::Next, rest, WANTINFOS)
                .map_err(|e| pdb.perr(lno, &format!("first (want) word in 'Status' field: {e}")))?;
            builder.pkg.want = [
                Want::Unknown,
                Want::Install,
                Want::Hold,
                Want::Deinstall,
                Want::Purge,
            ][w as usize];
            rest = r;
            let (ef, r) = parse_nv(NvMode::Next, rest, EFLAGINFOS).map_err(|e| {
                pdb.perr(lno, &format!("second (error) word in 'Status' field: {e}"))
            })?;
            builder.pkg.eflag = [Eflag::Ok, Eflag::Reinstreq][ef as usize];
            rest = r;
            let (st, _) = parse_nv(NvMode::Last, rest, STATUSINFOS).map_err(|e| {
                pdb.perr(lno, &format!("third (status) word in 'Status' field: {e}"))
            })?;
            builder.pkg.status = [
                Status::NotInstalled,
                Status::ConfigFiles,
                Status::HalfInstalled,
                Status::Unpacked,
                Status::HalfConfigured,
                Status::TriggersAwaited,
                Status::TriggersPending,
                Status::Installed,
            ][st as usize];
        }
        "Priority" => {
            if !value.is_empty() {
                match parse_nv(NvMode::Fallback, value, PRIORITYINFOS) {
                    Ok((v, _)) => {
                        if v < 0 {
                            builder.stanza_priority = Priority::Other;
                            builder.stanza_otherpriority = Some(value.to_string());
                        } else {
                            builder.stanza_priority = [
                                Priority::Required,
                                Priority::Important,
                                Priority::Standard,
                                Priority::Optional,
                                Priority::Extra,
                                Priority::Unknown,
                            ][v as usize];
                        }
                    }
                    Err(e) => {
                        return Err(pdb.perr(lno, &format!("word in 'Priority' field: {e}")));
                    }
                }
            }
        }
        "Section" => {
            if !value.is_empty() {
                builder.stanza_section = Some(value.to_string());
            }
        }
        "Class" => {
            pdb.pwarn(lno, "obsolete 'Class' field used");
            if !value.is_empty() {
                match parse_nv(NvMode::Fallback, value, PRIORITYINFOS) {
                    Ok((v, _)) => {
                        if v < 0 {
                            builder.stanza_priority = Priority::Other;
                            builder.stanza_otherpriority = Some(value.to_string());
                        } else {
                            builder.stanza_priority = [
                                Priority::Required,
                                Priority::Important,
                                Priority::Standard,
                                Priority::Optional,
                                Priority::Extra,
                                Priority::Unknown,
                            ][v as usize];
                        }
                    }
                    Err(e) => {
                        return Err(pdb.perr(lno, &format!("word in 'Class' field: {e}")));
                    }
                }
            }
        }
        "Installed-Size" | "Origin" | "Maintainer" | "Bugs" | "Source" | "Description" => {
            if !value.is_empty() {
                let bin = builder.bin_mut(slot);
                let dst = match name {
                    "Installed-Size" => &mut bin.installedsize,
                    "Origin" => &mut bin.origin,
                    "Maintainer" => &mut bin.maintainer,
                    "Bugs" => &mut bin.bugs,
                    "Source" => &mut bin.source,
                    "Description" => &mut bin.description,
                    _ => unreachable!(),
                };
                *dst = Some(value.to_string());
            }
        }
        "Architecture" => {
            let a = arch_find(Some(value), native);
            pdb.arch_name = value.to_string();
            pdb.arch_kind = a.kind;
            builder.bin_mut(slot).arch = a;
            if pdb.arch_kind == ArchKind::Illegal {
                pdb.pwarn(
                    lno,
                    &format!(
                        "'{value}' is not a valid architecture name in 'Architecture' field: {}",
                        arch_name_is_illegal(value).unwrap_or_default()
                    ),
                );
            }
        }
        "Multi-Arch" => {
            if !value.is_empty() {
                match parse_nv(NvMode::Last, value, MULTIARCHINFOS) {
                    Ok((v, _)) => {
                        let m = [
                            MultiArch::No,
                            MultiArch::Same,
                            MultiArch::Allowed,
                            MultiArch::Foreign,
                        ][v as usize];
                        builder.bin_mut(slot).multiarch = m;
                        pdb.multiarch_same = m == MultiArch::Same;
                    }
                    Err(e) => {
                        return Err(pdb.perr(
                            lno,
                            &format!("quadstate (foreign/allowed/same/no) 'Multi-Arch' field: {e}"),
                        ));
                    }
                }
            }
        }
        "Version" => {
            let vp = parse_version(value);
            if let Some((_, detail)) = vp.diag {
                return Err(pdb.perr(
                    lno,
                    &format!("'Version' field value '{:.250}': {}", value, detail),
                ));
            }
            builder.bin_mut(slot).version = vp.version;
        }
        "Config-Version" => {
            if rejectstatus {
                return Err(pdb.perr(
                    lno,
                    "value for 'Config-Version' field not allowed in this context",
                ));
            }
            if recordavailable {
                return Ok(());
            }
            let vp = parse_version(value);
            if let Some((_, detail)) = vp.diag {
                return Err(pdb.perr(
                    lno,
                    &format!("'Config-Version' field value '{:.250}': {}", value, detail),
                ));
            }
            builder.pkg.configversion = vp.version;
        }
        "Conffiles" => {
            parse_conffiles(pdb, lno, value, builder.bin_mut(slot))?;
        }
        "Filename" | "Size" | "MD5sum" | "MSDOS-Filename" => {
            if !recordavailable {
                return Err(pdb.perr(
                    lno,
                    &format!("archive details '{name}' field not allowed in status file"),
                ));
            }
            if value.is_empty() {
                return Err(pdb.perr(lno, &format!("empty archive details '{name}' field")));
            }
            let vals: Vec<&str> = value.split_whitespace().collect();
            if !builder.archives_started {
                builder.archives_started = true;
                builder.archives = (0..vals.len()).map(|_| ArchiveEntry::default()).collect();
            } else if vals.len() > builder.archives.len() {
                return Err(pdb.perr(
                    lno,
                    &format!(
                        "too many values in archive details '{name}' field (compared to others)"
                    ),
                ));
            }
            for (i, v) in vals.iter().enumerate() {
                let e = &mut builder.archives[i];
                match name {
                    "Filename" => e.name = Some(v.to_string()),
                    "Size" => e.size = Some(v.to_string()),
                    "MD5sum" => e.md5sum = Some(v.to_string()),
                    "MSDOS-Filename" => e.msdosname = Some(v.to_string()),
                    _ => unreachable!(),
                }
            }
            if vals.len() < builder.archives.len() {
                builder.archives_short = true;
            }
        }
        "Triggers-Pending" | "Triggers-Awaited" => {
            if rejectstatus {
                return Err(pdb.perr(
                    lno,
                    &format!("value for '{name}' field not allowed in this context"),
                ));
            }
            for word in value.split_whitespace() {
                if name == "Triggers-Pending" {
                    if word.bytes().any(|c| c <= b' ' || c >= 0x7f) {
                        return Err(pdb.perr(
                            lno,
                            &format!(
                                "illegal pending trigger name '{word}': trigger name contains invalid character"
                            ),
                        ));
                    }
                    if builder.pkg.trigpend.iter().any(|t| t == word) {
                        return Err(pdb.perr(lno, &format!("duplicate pending trigger '{word}'")));
                    }
                    builder.pkg.trigpend.push(word.to_string());
                } else {
                    let (wname, warch) = match word.split_once(':') {
                        Some((n, a)) => (n, Some(a)),
                        None => (word, None),
                    };
                    if let Some(e) = pkg_name_is_illegal(wname) {
                        let spec = spec_display(wname, warch);
                        return Err(pdb.perr(
                            lno,
                            &format!(
                                "illegal package name in awaited trigger '{word}': illegal package name in specifier '{spec}': {e}"
                            ),
                        ));
                    }
                    if let Some(a) = warch {
                        let emsg = if a.is_empty() {
                            "may not be empty string".to_string()
                        } else {
                            arch_name_is_illegal(a).unwrap_or_default()
                        };
                        if !emsg.is_empty() {
                            let spec = spec_display(wname, warch);
                            return Err(pdb.perr(
                                lno,
                                &format!(
                                    "illegal package name in awaited trigger '{word}': illegal architecture name in specifier '{spec}': {emsg}"
                                ),
                            ));
                        }
                    }
                    if builder.pkg.trigaw.iter().any(|t| t == word) {
                        return Err(
                            pdb.perr(lno, &format!("duplicate awaited trigger package '{word}'"))
                        );
                    }
                    builder.pkg.trigaw.push(word.to_lowercase());
                }
            }
        }
        "Replaces" | "Provides" | "Depends" | "Pre-Depends" | "Recommends" | "Suggests"
        | "Breaks" | "Conflicts" | "Enhances" => {
            let kind = match name {
                "Replaces" => DepKind::Replaces,
                "Provides" => DepKind::Provides,
                "Depends" => DepKind::Depends,
                "Pre-Depends" => DepKind::PreDepends,
                "Recommends" => DepKind::Recommends,
                "Suggests" => DepKind::Suggests,
                "Breaks" => DepKind::Breaks,
                "Conflicts" => DepKind::Conflicts,
                "Enhances" => DepKind::Enhances,
                _ => unreachable!(),
            };
            parse_dependency(pdb, lno, value, kind, native, builder.bin_mut(slot))?;
        }
        "Recommended" | "Optional" => {
            pdb.pwarn(lno, &format!("obsolete '{name}' field used"));
            let kind = if name == "Recommended" {
                DepKind::Recommends
            } else {
                DepKind::Suggests
            };
            parse_dependency(pdb, lno, value, kind, native, builder.bin_mut(slot))?;
        }
        "Revision" | "Package-Revision" | "Package_Revision" => {
            pdb.pwarn(lno, &format!("obsolete '{name}' field used"));
            if !value.is_empty() {
                let bin = builder.bin_mut(slot);
                if !bin.version.revision.is_empty() {
                    bin.version.version =
                        format!("{}-{}", bin.version.version, bin.version.revision);
                }
                bin.version.revision = value.to_string();
            }
        }
        _ => unreachable!("canonical_field returned unknown '{name}'"),
    }
    Ok(())
}

/// `pkg_parse_verify` (status-file rules).
fn verify_stanza(
    pdb: &mut Pdb,
    lno: usize,
    builder: &mut Builder,
    slot: BinSlot,
    recordavailable: bool,
) -> Result<(), ParseFatal> {
    if builder.pkg_set_name.is_none() {
        return Err(pdb.perr(lno, "missing 'Package' field"));
    }
    if builder.pkg_set_name.as_deref() == Some("") {
        return Err(pdb.perr(lno, "empty value for 'Package' field"));
    }

    let status = builder.pkg.status;
    let bin = builder.bin(slot);

    if recordavailable || (status != Status::NotInstalled && status != Status::HalfInstalled) {
        if bin.description.is_none() {
            pdb.pwarn(lno, "missing 'Description' field");
        }
        if bin.maintainer.is_none() {
            pdb.pwarn(lno, "missing 'Maintainer' field");
        }
        if !bin.version.is_informative() || bin.version.version.is_empty() {
            return Err(pdb.perr(lno, "missing 'Version' field"));
        }
    }

    let arch_kind = bin.arch.kind;
    if recordavailable || status > Status::HalfInstalled {
        match arch_kind {
            ArchKind::None => pdb.pwarn(lno, "missing 'Architecture' field"),
            ArchKind::Empty => pdb.pwarn(lno, "empty value for 'Architecture' field"),
            _ => {}
        }
    }
    if arch_kind == ArchKind::None {
        builder.bin_mut(slot).arch = Arch::empty();
    }
    let arch_kind = builder.bin(slot).arch.kind;
    if arch_kind == ArchKind::Empty && builder.bin(slot).multiarch == MultiArch::Same {
        return Err(pdb.perr(
            lno,
            "package has 'Multi-Arch: same' field but is missing architecture",
        ));
    }
    if arch_kind == ArchKind::All && builder.bin(slot).multiarch == MultiArch::Same {
        return Err(pdb.perr(
            lno,
            "package has 'Multi-Arch: same' field but is architecture 'all'",
        ));
    }

    if !recordavailable {
        let cv_set = builder.pkg.configversion.is_informative();
        if cv_set {
            if matches!(
                status,
                Status::Installed | Status::NotInstalled | Status::TriggersPending
            ) {
                return Err(pdb.perr(
                    lno,
                    "'Config-Version' field present for package with inappropriate 'Status' field",
                ));
            }
        } else if matches!(status, Status::Installed | Status::TriggersPending) {
            builder.pkg.configversion = builder.bin(slot).version.clone();
        }

        let has_trigaw = !builder.pkg.trigaw.is_empty();
        let has_trigpend = !builder.pkg.trigpend.is_empty();
        if has_trigaw && (status <= Status::ConfigFiles || status >= Status::TriggersPending) {
            return Err(pdb.perr(
                lno,
                &format!(
                    "package has status {} but triggers are awaited",
                    status.name()
                ),
            ));
        } else if status == Status::TriggersAwaited && !has_trigaw {
            return Err(pdb.perr(
                lno,
                &format!(
                    "package has status {} but no triggers awaited",
                    status.name()
                ),
            ));
        }
        if has_trigpend && !(status == Status::TriggersPending || status == Status::TriggersAwaited)
        {
            return Err(pdb.perr(
                lno,
                &format!(
                    "package has status {} but triggers are pending",
                    status.name()
                ),
            ));
        } else if status == Status::TriggersPending && !has_trigpend {
            return Err(pdb.perr(
                lno,
                &format!(
                    "package has status {} but no triggers pending",
                    status.name()
                ),
            ));
        }

        if status == Status::NotInstalled && !builder.bin(slot).conffiles.is_empty() {
            pdb.pwarn(
                lno,
                &format!(
                    "package has status {} and has conffiles, forgetting them",
                    status.name()
                ),
            );
            builder.bin_mut(slot).conffiles.clear();
        }

        if status == Status::NotInstalled && builder.pkg.eflag == Eflag::Ok {
            if matches!(builder.pkg.want, Want::Purge | Want::Deinstall) {
                builder.pkg.want = Want::Unknown;
            }
            if builder.pkg.want == Want::Install && builder.bin(slot).arch.kind == ArchKind::Empty {
                builder.pkg.want = Want::Unknown;
            }
        }

        if status == Status::NotInstalled
            && builder.pkg.eflag == Eflag::Ok
            && builder.pkg.want == Want::Unknown
        {
            builder.bin_mut(slot).blank();
        }
    }
    Ok(())
}

fn starts_field_sep(line: &str) -> bool {
    line.as_bytes()
        .first()
        .is_some_and(|&b| c_isspace(b) && b != b'\n')
}

/// Diagnostic for an unterminated final line (same machine as the
/// dpkg-deb port — parse_stanza is shared).
fn eof_line_error(line: &str, filename: &str, i: usize, pdb: &Pdb) -> ParseFatal {
    let err = |msg: String| ParseFatal {
        msg: format!(
            "parsing file '{filename}' near line {i}{}:\n {msg}",
            pdb.pkg_part()
        ),
    };
    let bytes = line.as_bytes();
    let mut j = 0usize;
    while j < bytes.len() && !c_isspace(bytes[j]) && bytes[j] != b':' {
        j += 1;
    }
    if j == 0 {
        return err("empty field name".into());
    }
    if j == bytes.len() {
        let name_raw = &line[..j];
        if name_raw.starts_with('-') {
            return err(format!("field name '{name_raw}' cannot start with hyphen"));
        }
        let shown = String::from_utf8_lossy(&bytes[..j.saturating_sub(1)]);
        return err(format!("end of file after field name '{shown}'"));
    }
    let name_raw = &line[..j];
    if name_raw.starts_with('-') {
        return err(format!("field name '{name_raw}' cannot start with hyphen"));
    }
    let mut k = j;
    while k < bytes.len() && c_isspace(bytes[k]) {
        k += 1;
    }
    if k >= bytes.len() || k == bytes.len() - 1 {
        return err(format!("end of file after field name '{name_raw}'"));
    }
    if bytes[k] != b':' {
        return err(format!("field name '{name_raw}' must be followed by colon"));
    }
    let mut m = k + 1;
    while m < bytes.len() && c_isspace(bytes[m]) {
        m += 1;
    }
    if m >= bytes.len() || m == bytes.len() - 1 {
        err(format!(
            "end of file before value of field '{name_raw}' (missing final newline)"
        ))
    } else {
        err(format!(
            "end of file during value of field '{name_raw}' (missing final newline)"
        ))
    }
}

/// Parse a whole status/available file into raw stanzas.
fn parse_db_text(
    text: &str,
    filename: &str,
    pdb: &mut Pdb,
    recordavailable: bool,
    rejectstatus: bool,
) -> Result<Vec<RawStanza>, ParseFatal> {
    let slot = if recordavailable {
        BinSlot::Available
    } else {
        BinSlot::Installed
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let nl_total = text.bytes().filter(|&b| b == b'\n').count();
    let eof_idx = if text.is_empty() || text.ends_with('\n') {
        usize::MAX
    } else {
        lines.len() - 1
    };
    let last_idx = if text.is_empty() {
        usize::MAX
    } else if text.ends_with('\n') {
        lines.len().saturating_sub(2)
    } else {
        lines.len() - 1
    };

    let mut out = Vec::new();
    let native = pdb.native.clone();
    let mut i = 0usize;
    // Skip leading blank lines.
    while i < lines.len() && lines[i].is_empty() {
        i += 1;
    }

    while i < lines.len() {
        // Per-stanza state.
        pdb.pkg_name = None;
        pdb.arch_name.clear();
        pdb.arch_kind = ArchKind::None;
        pdb.multiarch_same = false;
        let mut builder = Builder::new();
        let mut encountered: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();

        // Field loop: each iteration parses one field starting at
        // lines[i] (a non-continuation, non-empty line).
        let stanza_lno;
        loop {
            let line = lines[i];
            // lno while scanning line i = i (newlines consumed before it).
            if line.is_empty() {
                stanza_lno = i;
                break; // stanza separator
            }
            if i == eof_idx {
                if line.len() == 1 {
                    stanza_lno = nl_total;
                    break; // lone trailing byte quirk
                }
                return Err(eof_line_error(line, filename, i, pdb));
            }
            if starts_field_sep(line) {
                return Err(pdb.perr(i + 1, "empty field name"));
            }
            // Field name scan.
            let bytes = line.as_bytes();
            let mut j = 0usize;
            while j < bytes.len() && !c_isspace(bytes[j]) && bytes[j] != b':' {
                j += 1;
            }
            let name_raw = &line[..j];
            if name_raw.is_empty() {
                return Err(pdb.perr(i + 1, "empty field name"));
            }
            if name_raw.starts_with('-') {
                return Err(pdb.perr(
                    i + 1,
                    &format!("field name '{name_raw}' cannot start with hyphen"),
                ));
            }
            let mut k = j;
            while k < bytes.len() && c_isspace(bytes[k]) {
                k += 1;
            }
            if k >= bytes.len() || bytes[k] != b':' {
                if k < bytes.len() {
                    return Err(pdb.perr(
                        i + 1,
                        &format!("field name '{name_raw}' must be followed by colon"),
                    ));
                }
                if i == last_idx {
                    return Err(
                        pdb.perr(i + 1, &format!("end of file after field name '{name_raw}'"))
                    );
                }
                return Err(pdb.perr(i + 1, &format!("newline in field name '{name_raw}'")));
            }
            // Skip blanks after ':' on the same line.
            let mut vstart = k + 1;
            while vstart < bytes.len() && c_isspace(bytes[vstart]) {
                vstart += 1;
            }
            if i == last_idx && vstart >= bytes.len() {
                return Err(pdb.perr(
                    i + 1,
                    &format!(
                        "end of file before value of field '{name_raw}' (missing final newline)"
                    ),
                ));
            }

            // Assemble value: first-line remainder + verbatim
            // continuation lines.
            let mut value = String::new();
            if vstart < bytes.len() {
                value.push_str(&line[vstart..]);
            } else {
                value.push('\n');
            }
            let mut end_i = i;
            i += 1;
            while i < lines.len() {
                let cl = lines[i];
                if starts_field_sep(cl) {
                    if i == eof_idx {
                        if cl.len() == 1 {
                            break; // lone trailing byte
                        }
                        return Err(pdb.perr(
                            i + 1,
                            &format!(
                                "end of file during value of field '{name_raw}' (missing final newline)"
                            ),
                        ));
                    }
                    // Whitespace-only continuation → lax warning.
                    if cl.bytes().all(c_isspace) {
                        // lno at the warning = newlines consumed before
                        // this line's '\n' → i (0-based) — verify
                        // empirically; use i.
                        pdb.pwarn(i, &format!("blank line in value of field '{name_raw}'"));
                    }
                    value.push('\n');
                    value.push_str(cl);
                    end_i = i;
                    i += 1;
                } else {
                    break;
                }
            }
            // Trim trailing c_isspace.
            while value.ends_with(|c: char| c_isspace(c as u8)) {
                value.pop();
            }
            if vstart >= bytes.len() && value == "\n" {
                value.clear();
            }
            let end_line = end_i + 1; // ps->lno after field's last '\n'

            parse_field(
                pdb,
                end_line,
                name_raw,
                &value,
                slot,
                &mut builder,
                recordavailable,
                rejectstatus,
                &native,
                &mut encountered,
            )?;

            // After parse_field: break on EOF or blank-line lookahead.
            if i >= lines.len() {
                stanza_lno = nl_total + usize::from(text.ends_with('\n'));
                break;
            }
            if lines[i].is_empty() {
                // Blank separator: consume its '\n'.
                stanza_lno = i + 1;
                i += 1;
                break;
            }
            // Continue with next field on lines[i].
        }

        verify_stanza(pdb, stanza_lno, &mut builder, slot, recordavailable)?;
        out.push(RawStanza { builder });

        // Skip blank lines before next stanza.
        while i < lines.len() && lines[i].is_empty() {
            i += 1;
        }
        if i >= lines.len() {
            break;
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------
// Database.
// ------------------------------------------------------------------

/// fsys node: one canonical pathname.
#[derive(Debug)]
struct FsysNode {
    /// Canonical name with leading '/'.
    name: String,
    /// Owning (set_name, pkg_index) pairs, prepend order.
    owners: Vec<(String, usize)>,
    /// (useinstead_node_name, camefrom_node_name, pkgset_name).
    divert: Option<(String, String, Option<String>)>,
}

struct Fsys {
    /// name without leading '/' → node index.
    nodes: BTreeMap<String, usize>,
    /// FNV bucket → node indices (real fsys_hash_iter order).
    buckets: Vec<Vec<usize>>,
    all: Vec<FsysNode>,
}

const FSYS_BINS: usize = 262139;
/// pkg-hash.c BINS.
const PKG_BINS: usize = 65521;

fn fnv1a(s: &str) -> u32 {
    let mut h: u32 = 2166136261;
    for &b in s.as_bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16777619);
    }
    h
}

/// `str_fnv_hash(name) % BINS` for the pkg hash.
fn pkg_bucket(name: &str) -> usize {
    (fnv1a(name) as usize) % PKG_BINS
}

/// First-extent physical offset for each path, via `filefrag -v`
/// (stand-in for the FIEMAP ioctl in pkg_files_optimize_load).
/// Returns one entry per input path, in order; unparseable → 0.
fn filefrag_first_extents(paths: &[PathBuf]) -> Vec<i64> {
    let mut out = vec![0i64; paths.len()];
    if paths.is_empty() {
        return out;
    }
    let args: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    let Ok(res) = std::process::Command::new("filefrag")
        .arg("-v")
        .args(&args)
        .output()
    else {
        return out;
    };
    let text = String::from_utf8_lossy(&res.stdout);
    let mut cur: Option<usize> = None;
    let mut seen = vec![false; paths.len()];
    // filefrag emits one "File size of PATH is SIZE" block per argument,
    // in argument order.
    let mut next = 0usize;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("File size of ") {
            // Header is "File size of PATH is SIZE"; blocks arrive in
            // argument order.
            let mut matched = None;
            while next < paths.len() {
                let p = paths[next].display().to_string();
                if rest
                    .strip_prefix(p.as_str())
                    .is_some_and(|r| r.starts_with(" is "))
                {
                    matched = Some(next);
                    next += 1;
                    break;
                }
                next += 1;
            }
            cur = matched;
            continue;
        }
        let Some(ci) = cur else { continue };
        if seen[ci] {
            continue;
        }
        let t = line.trim_start();
        // Extent line: "   0:   0.. 4095:  12345..  16384:   4096:  flags"
        let Some(colon1) = t.find(':') else { continue };
        // Must start with the extent index digits.
        if !t[..colon1].trim().chars().all(|c| c.is_ascii_digit()) || t[..colon1].trim().is_empty()
        {
            continue;
        }
        let after_idx = &t[colon1 + 1..];
        // physical_offset is the second ".."-separated field group.
        let groups: Vec<&str> = after_idx.split(':').collect();
        if groups.len() < 2 {
            continue;
        }
        // groups[0] = logical range, groups[1] = physical range.
        let phys = groups[1].trim();
        let num: String = phys.chars().take_while(|c| c.is_ascii_digit()).collect();
        if num.is_empty() {
            continue;
        }
        if let Ok(v) = num.parse::<i64>() {
            out[ci] = v;
            seen[ci] = true;
        }
    }
    out
}

impl Fsys {
    fn new() -> Self {
        Self {
            nodes: BTreeMap::new(),
            buckets: vec![Vec::new(); FSYS_BINS],
            all: Vec::new(),
        }
    }

    fn find_or_create(&mut self, raw: &str) -> usize {
        let key = skip_slash_dotslash(raw).to_string();
        if let Some(&i) = self.nodes.get(&key) {
            return i;
        }
        let idx = self.all.len();
        self.all.push(FsysNode {
            name: format!("/{key}"),
            owners: Vec::new(),
            divert: None,
        });
        self.nodes.insert(key.clone(), idx);
        let b = (fnv1a(&key) as usize) % FSYS_BINS;
        self.buckets[b].push(idx);
        idx
    }
}

/// The loaded dpkg database.
pub struct DpkgDb {
    pub admindir: PathBuf,
    pub native: String,
    pub sets: BTreeMap<String, PkgSet>,
    pub infodb_format: u32,
    fsys: Option<Fsys>,
    diversions_loaded: bool,
}

/// `pkg_infodb_open`-style read: `None` when the file does not exist, an
/// error distinguishing open vs read failures like real dpkg.
fn read_pkg_info_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    let mut f = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "failed to open package info file '{}' for reading: {}",
                path.display(),
                io_err_str(&e)
            ));
        }
    };
    let mut buf = Vec::new();
    match f.read_to_end(&mut buf) {
        Ok(_) => Ok(Some(buf)),
        Err(e) => Err(format!(
            "reading package info file '{}': {}",
            path.display(),
            io_err_str(&e)
        )),
    }
}

/// strerror(3)-style text without Rust's ` (os error N)` suffix.
fn io_err_str(e: &std::io::Error) -> String {
    let s = e.to_string();
    match s.find(" (os error") {
        Some(i) => s[..i].to_string(),
        None => s,
    }
}

impl DpkgDb {
    pub fn load(admindir: &Path) -> Result<Self, String> {
        Self::load_with(admindir, false)
    }

    /// `loadavail` mirrors `--load-avail`/`-p`.
    pub fn load_with(admindir: &Path, loadavail: bool) -> Result<Self, String> {
        let native = native_arch_name();
        let mut sets: BTreeMap<String, PkgSet> = BTreeMap::new();
        let mut next_seq: u64 = 0;

        let status_path = admindir.join("status");
        let status_text = read_pkg_info_file(&status_path)?
            .map(|d| String::from_utf8_lossy(&d).into_owned())
            .unwrap_or_default();
        {
            let mut pdb = Pdb {
                filename: Box::leak(status_path.to_string_lossy().into_owned().into_boxed_str()),
                pkg_name: None,
                arch_name: String::new(),
                arch_kind: ArchKind::None,
                multiarch_same: false,
                native: native.clone(),
            };
            let stanzas = parse_db_text(
                &status_text,
                &status_path.to_string_lossy(),
                &mut pdb,
                false,
                false,
            )
            .map_err(|f| f.msg)?;
            for st in stanzas {
                insert_stanza(&mut sets, &mut next_seq, st, false)?;
            }
        }

        if loadavail {
            let avail_path = admindir.join("available");
            if let Some(d) = read_pkg_info_file(&avail_path)? {
                let avail_text = String::from_utf8_lossy(&d).into_owned();
                let mut pdb = Pdb {
                    filename: Box::leak(avail_path.to_string_lossy().into_owned().into_boxed_str()),
                    pkg_name: None,
                    arch_name: String::new(),
                    arch_kind: ArchKind::None,
                    multiarch_same: false,
                    native: native.clone(),
                };
                let stanzas = parse_db_text(
                    &avail_text,
                    &avail_path.to_string_lossy(),
                    &mut pdb,
                    true,
                    true,
                )
                .map_err(|f| f.msg)?;
                for st in stanzas {
                    insert_stanza(&mut sets, &mut next_seq, st, true)?;
                }
            }
        }

        // Not-installed packages keep only their arch identity in the
        // installed pkgbin (real parsedb blanks the rest).
        for set in sets.values_mut() {
            for pkg in &mut set.pkgs {
                if pkg.status == Status::NotInstalled {
                    let arch = pkg.installed.arch.clone();
                    let multiarch = pkg.installed.multiarch;
                    pkg.installed = PkgBin::default();
                    pkg.installed.arch = arch;
                    pkg.installed.multiarch = multiarch;
                }
            }
        }

        let infodb_format = read_infodb_format(admindir);

        Ok(Self {
            admindir: admindir.to_path_buf(),
            native,
            sets,
            infodb_format,
            fsys: None,
            diversions_loaded: false,
        })
    }

    /// All instances sorted by `pkg_sorter_by_nonambig_name_arch`.
    pub fn all_instances(&self) -> Vec<(&PkgSet, &Pkg)> {
        let mut v: Vec<(&PkgSet, &Pkg)> = Vec::new();
        for set in self.sets.values() {
            for pkg in &set.pkgs {
                v.push((set, pkg));
            }
        }
        v.sort_by(|a, b| instance_cmp(a.0, a.1, b.0, b.1, &self.native));
        v
    }

    /// `-l`/`-W` pattern matching.
    pub fn match_patterns(&self, specs: &[PkgSpec]) -> (Vec<(&PkgSet, &Pkg)>, Vec<usize>) {
        let mut found = vec![0usize; specs.len()];
        let mut out = Vec::new();
        for (set, pkg) in self.all_instances() {
            let mut any = false;
            for (i, sp) in specs.iter().enumerate() {
                if sp.matches(set, pkg) {
                    found[i] += 1;
                    any = true;
                }
            }
            if any {
                out.push((set, pkg));
            }
        }
        (out, found)
    }

    /// Resolve a `-s`/`-L`/`-p`/`-c` argument (PKG_SPEC_ARCH_SINGLE).
    /// Returns owned data so the db can be mutated afterwards.
    ///
    /// Mirrors pkg_spec_parse_pkg + pkg_spec_get_pkg, including the Ubuntu
    /// patch that rewrites an ambiguous no-arch spec to the native arch
    /// instead of failing, and pkg_hash_find_pkg's create-on-miss blank.
    pub fn resolve_singleton(&self, arg: &str, _action: &str) -> Result<Resolved, String> {
        let (name, arch) = split_spec(arg);
        if let Some(e) = pkg_name_is_illegal(name) {
            return Err(format!(
                "illegal package name in specifier '{}': {}",
                spec_display(name, arch),
                e
            ));
        }
        let spec_arch = arch.map(|a| arch_find(Some(a), &self.native));
        if let Some(a) = &spec_arch {
            if matches!(a.kind, ArchKind::Illegal | ArchKind::Empty) {
                let raw = arch.unwrap_or("");
                let e = arch_name_is_illegal(raw)
                    .unwrap_or_else(|| "may not be empty string".to_string());
                return Err(format!(
                    "illegal architecture name in specifier '{}:{}': {}",
                    name, raw, e
                ));
            }
        }
        let lname = name.to_lowercase();
        let blank = |arch: Option<&str>| {
            let bin = PkgBin {
                arch: arch_find(arch, &self.native),
                ..PkgBin::default()
            };
            Resolved {
                set_name: lname.clone(),
                pidx: usize::MAX,
                display: pkg_display_name(&lname, &bin, &self.native),
                blank: true,
            }
        };
        let set = self.sets.get(&lname);
        // pkgset_installed_instances: pkgs with status != not-installed.
        let inst = set.map_or(0, |s| {
            s.pkgs
                .iter()
                .filter(|p| p.status != Status::NotInstalled)
                .count()
        });
        // Ubuntu patch: arch NONE + >1 installed instance → native arch.
        let eff_arch = match (&spec_arch, inst > 1 && arch.is_none()) {
            (None, true) => Some(self.native.as_str()),
            (a, _) => a.as_ref().map(|x| x.name.as_str()),
        };
        let Some(eff) = eff_arch else {
            // pkg_hash_find_singleton.
            let Some(set) = set else {
                return Ok(blank(None));
            };
            if set.pkgs.is_empty() {
                return Ok(blank(None));
            }
            match inst {
                0 => {
                    // First pkg whose available.arch is native or all,
                    // else the first entry.
                    let pick = set
                        .pkgs
                        .iter()
                        .position(|p| {
                            matches!(p.available.arch.kind, ArchKind::Native | ArchKind::All)
                        })
                        .unwrap_or(0);
                    let pkg = &set.pkgs[pick];
                    return Ok(Resolved {
                        set_name: lname.clone(),
                        pidx: pick,
                        display: pkg_display_name(&lname, &pkg.installed, &self.native),
                        blank: false,
                    });
                }
                1 => {
                    let pick = set
                        .pkgs
                        .iter()
                        .position(|p| p.status != Status::NotInstalled)
                        .unwrap_or(0);
                    let pkg = &set.pkgs[pick];
                    return Ok(Resolved {
                        set_name: lname.clone(),
                        pidx: pick,
                        display: pkg_display_name(&lname, &pkg.installed, &self.native),
                        blank: false,
                    });
                }
                _ => {
                    return Err(format!(
                        "ambiguous package name '{}' with more than one installed instance",
                        lname
                    ));
                }
            }
        };
        // pkg_hash_find_pkg(set, arch): match installed.arch, else blank.
        let Some(set) = set else {
            return Ok(blank(Some(eff)));
        };
        // Lone unused slot (arch NONE) is adopted for this arch.
        if set.pkgs.len() == 1 && matches!(set.pkgs[0].installed.arch.kind, ArchKind::None) {
            let pkg = &set.pkgs[0];
            let mut bin = pkg.installed.clone();
            bin.arch = arch_find(Some(eff), &self.native);
            return Ok(Resolved {
                set_name: lname.clone(),
                pidx: 0,
                display: pkg_display_name(&lname, &bin, &self.native),
                blank: false,
            });
        }
        for (i, pkg) in set.pkgs.iter().enumerate() {
            if pkg.installed.arch.name == eff {
                return Ok(Resolved {
                    set_name: lname.clone(),
                    pidx: i,
                    display: pkg_display_name(&lname, &pkg.installed, &self.native),
                    blank: false,
                });
            }
        }
        Ok(blank(Some(eff)))
    }

    /// `pkg_infodb_get_file` path for a filetype.
    pub fn infodb_file(&self, set_name: &str, pkg: &Pkg, filetype: &str) -> PathBuf {
        let mut name = set_name.to_string();
        if pkg.installed.multiarch == MultiArch::Same && self.infodb_format == 1 {
            name.push(':');
            name.push_str(&pkg.installed.arch.name);
        }
        self.admindir
            .join("info")
            .join(format!("{name}.{filetype}"))
    }

    /// Lazily create the empty fsys hash.
    fn fsys_base(&mut self) -> Result<&mut Fsys, String> {
        if self.fsys.is_none() {
            self.fsys = Some(Fsys::new());
        }
        Ok(self.fsys.as_mut().unwrap())
    }

    /// `ensure_diversions`.
    pub fn ensure_diversions(&mut self) -> Result<(), String> {
        if self.diversions_loaded {
            return Ok(());
        }
        self.diversions_loaded = true;
        let admindir = self.admindir.clone();
        let fsys = self.fsys_base()?;
        Self::load_diversions(admindir, fsys)
    }

    /// `ensure_packagefiles_available` for one instance: parse the .list
    /// infodb file into canonical fsys nodes and `pkg.files`.
    pub fn ensure_pkg_files(&mut self, sname: &str, pidx: usize) -> Result<(), String> {
        let (status, configversion, disp, listpath) = {
            let pkg = &self.sets[sname].pkgs[pidx];
            (
                pkg.status,
                pkg.configversion.clone(),
                pkg_display_name(sname, &pkg.installed, &self.native),
                self.infodb_file(sname, pkg, "list"),
            )
        };
        {
            let pkg = self
                .sets
                .get_mut(sname)
                .unwrap()
                .pkgs
                .get_mut(pidx)
                .unwrap();
            if pkg.files_loaded {
                return Ok(());
            }
            pkg.files_loaded = true;
            // Packages which aren't installed don't have a files list.
            if pkg.status == Status::NotInstalled {
                return Ok(());
            }
        }

        let content = match fs::read(&listpath) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if status != Status::ConfigFiles && configversion.is_informative() {
                    eprintln!(
                        "dpkg-query: warning: files list file for package '{}' missing; assuming package has no files currently installed",
                        disp
                    );
                }
                return Ok(());
            }
            Err(e) => {
                return Err(format!(
                    "loading files list file for package '{}': {}",
                    disp, e
                ));
            }
        };
        if content.is_empty() {
            return Ok(());
        }
        // Parse all lines first (borrow of sets ends before fsys writes).
        let mut names = Vec::new();
        let mut start = 0usize;
        while start < content.len() {
            let nl = content[start..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|i| start + i + 1);
            let Some(nl) = nl else {
                return Err(format!(
                    "files list file for package '{}' is missing final newline",
                    disp
                ));
            };
            let mut line_end = nl - 1;
            if line_end > start && content[line_end - 1] == b'/' {
                line_end -= 1;
            }
            if line_end == start {
                return Err(format!(
                    "files list file for package '{}' contains empty filename",
                    disp
                ));
            }
            names.push(String::from_utf8_lossy(&content[start..line_end]).into_owned());
            start = nl;
        }
        {
            let fsys = self.fsys_base()?;
            for name in &names {
                let node = fsys.find_or_create(name);
                fsys.all[node].owners.insert(0, (sname.to_string(), pidx));
            }
        }
        let pkg = &mut self.sets.get_mut(sname).unwrap().pkgs[pidx];
        pkg.files = names
            .iter()
            .map(|n| format!("/{}", skip_slash_dotslash(n)))
            .collect();
        Ok(())
    }

    /// `ensure_allinstfiles_available_quiet` — every instance in pkg_hash
    /// iteration order, re-sorted by .list FIEMAP physical offset
    /// (pkg_files_optimize_load).
    pub fn ensure_all_files(&mut self) -> Result<(), String> {
        // pkg_hash_iter_next_pkg order: bucket, then set chain (seq),
        // then arch_next (pidx).
        let mut order: Vec<(String, usize)> = Vec::new();
        for (sname, set) in &self.sets {
            for pidx in 0..set.pkgs.len() {
                order.push((sname.clone(), pidx));
            }
        }
        order.sort_by(|a, b| {
            let sa = &self.sets[&a.0];
            let sb = &self.sets[&b.0];
            (pkg_bucket(&a.0), sa.seq, a.1).cmp(&(pkg_bucket(&b.0), sb.seq, b.1))
        });
        // pkg_files_optimize_load: physical offset of each .list file's
        // first extent; -1 when the file cannot be opened.
        let mut cand: Vec<(String, usize)> = Vec::new();
        let mut paths: Vec<PathBuf> = Vec::new();
        let mut opened: Vec<bool> = Vec::new();
        for (sname, pidx) in &order {
            let pkg = &self.sets[sname].pkgs[*pidx];
            if pkg.status == Status::NotInstalled {
                continue;
            }
            let list = self.infodb_file(sname, pkg, "list");
            let ok = fs::File::open(&list).is_ok();
            if ok {
                paths.push(list);
            }
            opened.push(ok);
            cand.push((sname.clone(), *pidx));
        }
        let frag = filefrag_first_extents(&paths);
        let mut fi = 0usize;
        let mut keyed: Vec<(i64, usize)> = Vec::with_capacity(cand.len());
        for (i, (_, _)) in cand.iter().enumerate() {
            let off = if opened[i] {
                let v = frag.get(fi).copied().unwrap_or(0);
                fi += 1;
                v
            } else {
                -1
            };
            keyed.push((off, i));
        }
        keyed.sort_by_key(|&(o, _)| o);
        for &(_, i) in &keyed {
            let (sname, pidx) = cand[i].clone();
            self.ensure_pkg_files(&sname, pidx)?;
        }
        Ok(())
    }

    /// Instance list sorted by `pkg_sorter_by_nonambig_name_arch`.
    fn sorted_instances(&self) -> Vec<(String, usize)> {
        let mut v: Vec<(String, usize, &PkgSet, &Pkg)> = Vec::new();
        for (name, set) in &self.sets {
            for (i, pkg) in set.pkgs.iter().enumerate() {
                v.push((name.clone(), i, set, pkg));
            }
        }
        v.sort_by(|a, b| instance_cmp(a.2, a.3, b.2, b.3, &self.native));
        v.into_iter().map(|(n, i, _, _)| (n, i)).collect()
    }

    /// `pkg_infodb_foreach` over `info/` for one installed pkgbin.
    /// Returns (full path, filetype) pairs in readdir order.
    pub fn control_files(&self, res: &Resolved) -> Vec<(PathBuf, String)> {
        let Some(set) = self.sets.get(&res.set_name) else {
            return Vec::new();
        };
        let pkg = &set.pkgs[res.pidx];
        let bin = &pkg.installed;
        let mut pkgname = res.set_name.clone();
        if bin.multiarch == MultiArch::Same && self.infodb_format == 1 {
            pkgname.push(':');
            pkgname.push_str(&bin.arch.name);
        }
        let info_dir = self.admindir.join("info");
        let Ok(rd) = fs::read_dir(&info_dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for ent in rd.flatten() {
            let fname = ent.file_name();
            let Some(fname) = fname.to_str() else {
                continue;
            };
            if fname.starts_with('.') {
                continue;
            }
            let Some(dot) = fname.rfind('.') else {
                continue;
            };
            if dot != pkgname.len() || fname[..dot] != pkgname {
                continue;
            }
            let filetype = &fname[dot + 1..];
            if filetype == "list" || filetype == "conffiles" || filetype.len() > 100 {
                continue;
            }
            out.push((info_dir.join(fname), filetype.to_string()));
        }
        out
    }

    /// `pkg_infodb_get_file` path (no existence check).
    pub fn infodb_file_named(&self, res: &Resolved, filetype: &str) -> PathBuf {
        let mut name = res.set_name.clone();
        if let Some(set) = self.sets.get(&res.set_name) {
            let pkg = &set.pkgs[res.pidx];
            if pkg.installed.multiarch == MultiArch::Same && self.infodb_format == 1 {
                name.push(':');
                name.push_str(&pkg.installed.arch.name);
            }
        }
        self.admindir
            .join("info")
            .join(format!("{name}.{filetype}"))
    }

    fn load_diversions(admindir: PathBuf, fsys: &mut Fsys) -> Result<(), String> {
        let divpath = admindir.join("diversions");
        let data = match fs::read(&divpath) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("failed to read diversions file: {e}")),
        };
        let text = String::from_utf8_lossy(&data);
        let mut lines = text.lines();
        while let (Some(from), Some(to), Some(who)) = (lines.next(), lines.next(), lines.next()) {
            let from_node = fsys.find_or_create(from);
            let to_node = fsys.find_or_create(to);
            let pkgset = if who == ":" {
                None
            } else {
                Some(who.to_lowercase())
            };
            if fsys.all[from_node].divert.is_some() || fsys.all[to_node].divert.is_some() {
                return Err(format!(
                    "conflicting diversions involving '{from}' or '{to}'"
                ));
            }
            fsys.all[from_node].divert = Some((
                fsys.all[to_node].name.clone(),
                String::new(),
                pkgset.clone(),
            ));
            fsys.all[to_node].divert =
                Some((String::new(), fsys.all[from_node].name.clone(), pkgset));
        }
        Ok(())
    }
}

fn split_spec(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once(':') {
        Some((n, a)) => (n, Some(a)),
        None => (arg, None),
    }
}

fn spec_display(name: &str, arch: Option<&str>) -> String {
    match arch {
        Some(a) => format!("{name}:{a}"),
        None => name.to_string(),
    }
}

/// `pkg_sorter_by_nonambig_name_arch`.
fn instance_cmp(
    a_set: &PkgSet,
    a: &Pkg,
    b_set: &PkgSet,
    b: &Pkg,
    native: &str,
) -> std::cmp::Ordering {
    a_set.name.cmp(&b_set.name).then_with(|| {
        let an = needs_arch(&a.installed, native);
        let bn = needs_arch(&b.installed, native);
        match (an, bn) {
            (true, true) => a.installed.arch.name.cmp(&b.installed.arch.name),
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => std::cmp::Ordering::Equal,
        }
    })
}

/// Result of singleton resolution (`pkg_hash_get_singleton` +
/// `dpkg_options_parse_pkgname`): either a real instance or a synthesized
/// blank not-installed package.
#[derive(Debug, Clone)]
pub struct Resolved {
    /// Lowercased pkgset name.
    pub set_name: String,
    /// Index into `PkgSet::pkgs` (usize::MAX when blank).
    pub pidx: usize,
    /// `pkg_name(pnaw_nonambig)` display form.
    pub display: String,
    /// True when resolution produced a blank package.
    pub blank: bool,
}

/// `-l`/`-W` pattern spec (PKG_SPEC_PATTERNS | PKG_SPEC_ARCH_WILDCARD).
#[derive(Debug, Clone)]
pub struct PkgSpec {
    pub name: String,
    pub arch: Option<String>,
    name_is_pattern: bool,
    arch_is_pattern: bool,
}

impl PkgSpec {
    pub fn parse(arg: &str) -> Self {
        let (name, arch) = split_spec(arg);
        Self {
            name: name.to_string(),
            arch: arch.map(str::to_string),
            name_is_pattern: name.contains(['*', '[', '?', '\\']),
            arch_is_pattern: arch.is_some_and(|a| a.contains(['*', '[', '?', '\\'])),
        }
    }

    pub fn matches(&self, set: &PkgSet, pkg: &Pkg) -> bool {
        let name_ok = if self.name_is_pattern {
            glob_match(&self.name, &set.name)
        } else {
            self.name == set.name
        };
        if !name_ok {
            return false;
        }
        match &self.arch {
            None => true,
            Some(ap) => {
                let arch_name = &pkg.installed.arch.name;
                if self.arch_is_pattern {
                    glob_match(ap, arch_name)
                } else {
                    ap == arch_name || (ap.is_empty() && pkg.installed.arch.kind == ArchKind::Empty)
                }
            }
        }
    }
}

/// `pkg_parse_copy` — insert a stanza into the db.
/// `next_seq` assigns pkgset creation order (pkg_hash bucket chains).
fn insert_stanza(
    sets: &mut BTreeMap<String, PkgSet>,
    next_seq: &mut u64,
    st: RawStanza,
    available: bool,
) -> Result<(), String> {
    let mut b = st.builder;
    if builder_archives_short(&b) {
        return Err("too few values in archive details field (compared to others)".to_string());
    }
    let setname = match b.pkg_set_name.clone() {
        Some(n) => n,
        None => return Err("missing 'Package' field".to_string()),
    };
    // f_depends: every dependency name gets a pkgset (dop->ed).
    let depnames: Vec<String> = b
        .bin(if available {
            BinSlot::Available
        } else {
            BinSlot::Installed
        })
        .deps
        .iter()
        .flat_map(|d| d.possis.iter().map(|p| p.name.clone()))
        .collect();
    // pkg->set->name is the canonical (lowercased) pkgset name.
    let setname = setname.to_lowercase();
    if let Some(set) = sets.get_mut(&setname) {
        set.name = setname.clone();
    } else {
        let set = PkgSet {
            seq: *next_seq,
            name: setname.clone(),
            ..Default::default()
        };
        *next_seq += 1;
        sets.insert(setname.clone(), set);
    }

    let slot = if available {
        BinSlot::Available
    } else {
        BinSlot::Installed
    };
    // f_depends: every dependency name gets a pkgset (dop->ed), created in
    // dep-field order after the stanza's own set.
    for dn in &depnames {
        let dn = dn.to_lowercase();
        if let Some(s) = sets.get_mut(&dn) {
            s.name = dn;
        } else {
            let mut s = PkgSet {
                seq: *next_seq,
                ..Default::default()
            };
            *next_seq += 1;
            s.name = dn.clone();
            // pkgset_blank embeds one pkginfo with arch NONE; it is reused
            // by the first real stanza for this set (pkg_hash_get_pkg).
            s.pkgs.push(Pkg::default());
            sets.insert(dn.clone(), s);
        }
    }
    let set = sets.get_mut(&setname).unwrap();
    let arch_key = arch_slot_key(&b.bin(slot).arch);
    // pkg_hash_get_pkg: a lone unused slot (arch NONE, no arch_next) is
    // adopted for the stanza's architecture.
    let reuse = set.pkgs.len() == 1 && matches!(set.pkgs[0].installed.arch.kind, ArchKind::None);
    let idx = if reuse {
        let a = b.bin(slot).arch.clone();
        let p = &mut set.pkgs[0];
        p.installed.arch = a.clone();
        p.available.arch = a;
        0
    } else {
        match set
            .pkgs
            .iter()
            .position(|p| arch_slot_key(&p.installed.arch) == arch_key)
        {
            Some(i) => i,
            None => {
                // pkg_hash_get_pkg: a fresh pkginfo gets the slot arch in
                // both the installed and available pkgbins.
                let mut pkg = Pkg::default();
                let a = b.bin(slot).arch.clone();
                pkg.installed.arch = a.clone();
                pkg.available.arch = a;
                set.pkgs.push(pkg);
                set.pkgs.len() - 1
            }
        }
    };
    let dst = &mut set.pkgs[idx];

    if let Some(sec) = &b.stanza_section {
        if available || dst.section.is_none() {
            dst.section = Some(sec.clone());
        }
    }
    if b.stanza_priority != Priority::Unknown && (available || dst.priority == Priority::Unknown) {
        dst.priority = b.stanza_priority;
        if b.stanza_priority == Priority::Other {
            dst.otherpriority = b.stanza_otherpriority.clone();
        }
    }

    if available {
        dst.available = b.bin(BinSlot::Available).clone();
        dst.archives = std::mem::take(&mut b.archives);
        // The pkginfo's instance arch identity lives in the installed
        // pkgbin even for available-only packages.
        if matches!(dst.installed.arch.kind, ArchKind::None | ArchKind::Empty) {
            dst.installed.arch = dst.available.arch.clone();
            dst.installed.multiarch = dst.available.multiarch;
        }
    } else {
        dst.installed = b.bin(BinSlot::Installed).clone();
        dst.want = b.pkg.want;
        dst.eflag = b.pkg.eflag;
        dst.status = b.pkg.status;
        dst.configversion = b.pkg.configversion.clone();
        dst.trigpend = std::mem::take(&mut b.pkg.trigpend);
        dst.trigaw = std::mem::take(&mut b.pkg.trigaw);
    }
    Ok(())
}

fn builder_archives_short(b: &Builder) -> bool {
    b.archives_short
}

fn arch_slot_key(a: &Arch) -> String {
    match a.kind {
        ArchKind::None | ArchKind::Empty => String::new(),
        _ => a.name.clone(),
    }
}

/// `parse_db_version` for `info/format`.
fn read_infodb_format(admindir: &Path) -> u32 {
    let path = admindir.join("info").join("format");
    let Ok(text) = fs::read_to_string(&path) else {
        return 0;
    };
    let digits: String = text
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        eprintln!(
            "dpkg-query: error: corrupt info database format file '{}'",
            path.display()
        );
        std::process::exit(2);
    }
    let v: u32 = digits.parse().unwrap_or(u32::MAX);
    if v >= 2 {
        eprintln!(
            "dpkg-query: error: info database format ({v}) is bogus or too new; try getting a newer dpkg"
        );
        std::process::exit(2);
    }
    v
}

// ------------------------------------------------------------------
// -l table.
// ------------------------------------------------------------------

/// `list_format` for `-l`.
pub fn list_table(db: &DpkgDb, patterns: &[String]) -> (String, Vec<usize>) {
    let specs: Vec<PkgSpec> = patterns.iter().map(|p| PkgSpec::parse(p)).collect();
    let (rows, found) = if patterns.is_empty() {
        let rows: Vec<(&PkgSet, &Pkg)> = db
            .all_instances()
            .into_iter()
            .filter(|(_, p)| p.status != Status::NotInstalled)
            .collect();
        (rows, Vec::new())
    } else {
        db.match_patterns(&specs)
    };
    if rows.is_empty() {
        return (String::new(), found);
    }

    let mut nw = 14usize;
    let mut vw = 12usize;
    let mut aw = 12usize;
    let mut dw = 33usize;
    let mut names = Vec::new();
    let mut vers = Vec::new();
    let mut archs = Vec::new();
    let mut descs = Vec::new();
    for (set, pkg) in &rows {
        let name = pkg_display_name(&set.name, &pkg.installed, &db.native);
        let mut ver = pkg.installed.version.describe();
        if ver.is_empty() {
            ver = "<none>".to_string();
        }
        let arch = arch_describe(&pkg.installed.arch).to_string();
        let desc = pkg_synopsis(pkg);
        nw = nw.max(name.chars().count());
        vw = vw.max(ver.chars().count());
        aw = aw.max(arch.chars().count());
        dw = dw.max(desc.chars().count());
        names.push(name);
        vers.push(ver);
        archs.push(arch);
        descs.push(desc);
    }

    let mut out = String::new();
    out.push_str("Desired=Unknown/Install/Remove/Purge/Hold\n");
    out.push_str(
        "| Status=Not/Inst/Conf-files/Unpacked/halF-conf/Half-inst/trig-aWait/Trig-pend\n",
    );
    out.push_str("|/ Err?=(none)/Reinst-required (Status,Err: uppercase=bad)\n");
    out.push_str(&format!(
        "||/ {:<nw$} {:<vw$} {:<aw$} {}\n",
        "Name", "Version", "Architecture", "Description"
    ));
    out.push_str("+++-");
    out.push_str(&"=".repeat(nw));
    out.push('-');
    out.push_str(&"=".repeat(vw));
    out.push('-');
    out.push_str(&"=".repeat(aw));
    out.push('-');
    out.push_str(&"=".repeat(dw));
    out.push('\n');

    for (i, (_, pkg)) in rows.iter().enumerate() {
        let set = rows[i].0;
        let _ = set;
        let abbrev = format!(
            "{}{}{}",
            pkg.want.abbrev(),
            pkg.status.abbrev(),
            pkg.eflag.abbrev()
        );
        let desc: String = descs[i].chars().take(dw).collect();
        out.push_str(&format!(
            "{} {:<nw$} {:<vw$} {:<aw$} {}\n",
            abbrev, names[i], vers[i], archs[i], desc
        ));
    }
    (out, found)
}

// ------------------------------------------------------------------
// showformat engine.
// ------------------------------------------------------------------

#[derive(Debug)]
pub enum FmtNode {
    Str(String),
    Field { name: String, width: i64 },
}

/// `pkg_format_parse`.
pub fn parse_showformat(fmt: &str) -> Result<Vec<FmtNode>, String> {
    let b = fmt.as_bytes();
    let mut nodes = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'$' && i + 1 < b.len() && b[i + 1] == b'{' {
            let mut j = i + 2;
            let mut found = None;
            while j < b.len() {
                if b[j] == b'}' {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            let Some(end) = found else {
                return Err("missing closing brace".to_string());
            };
            let inner = &fmt[i + 2..end];
            let (fname, width) = match inner.rfind(';') {
                Some(semi) => {
                    let wstr = &inner[semi + 1..];
                    let w = if wstr.trim().is_empty() {
                        0
                    } else {
                        parse_width(wstr).ok_or_else(|| {
                            format!(
                                "invalid character '{}' in field width",
                                wstr.chars().last().unwrap_or(' ')
                            )
                        })?
                    };
                    (&inner[..semi], w)
                }
                None => (inner, 0),
            };
            nodes.push(FmtNode::Field {
                name: fname.to_string(),
                width,
            });
            i = end + 1;
        } else {
            let mut j = i;
            let mut s = String::new();
            while j < b.len() {
                if b[j] == b'$' && j + 1 < b.len() && b[j + 1] == b'{' {
                    break;
                }
                if b[j] == b'\\' && j + 1 < b.len() {
                    j += 1;
                    let c = b[j] as char;
                    s.push(match c {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        _ => c,
                    });
                    j += 1;
                } else {
                    let ch_len = utf8_len(b[j]);
                    s.push_str(&fmt[j..j + ch_len]);
                    j += ch_len;
                }
            }
            if s.is_empty() && j == i {
                s.push('$');
                j += 1;
            }
            nodes.push(FmtNode::Str(s));
            i = j;
        }
    }
    if nodes.is_empty() {
        return Err("may not be empty string".to_string());
    }
    Ok(nodes)
}

fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

/// strtol base-0 width parse.
fn parse_width(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let (neg, digits) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty() {
        return None;
    }
    let v = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        i64::from_str_radix(hex, 16).ok()?
    } else if digits.len() > 1 && digits.starts_with('0') {
        i64::from_str_radix(&digits[1..], 8).ok()?
    } else {
        digits.parse::<i64>().ok()?
    };
    Some(if neg { -v } else { v })
}

/// Field value for `${name}` — virtinfos, fieldinfos, arbitrary.
fn field_value(db: &DpkgDb, set: &PkgSet, pkg: &Pkg, installed: bool, name: &str) -> String {
    let bin = if installed {
        &pkg.installed
    } else {
        &pkg.available
    };
    let lname = name.to_ascii_lowercase();

    // virtinfos.
    match lname.as_str() {
        "binary:package" => {
            return pkg_display_name(&set.name, &pkg.installed, &db.native);
        }
        "binary:synopsis" | "binary:summary" => {
            let d = pkg
                .installed
                .description
                .as_deref()
                .or(pkg.available.description.as_deref())
                .unwrap_or("(no description available)");
            let end = d.find('\n').unwrap_or(d.len());
            return d[..end].to_string();
        }
        "db:status-abbrev" => {
            if installed {
                return format!(
                    "{}{}{}",
                    pkg.want.abbrev(),
                    pkg.status.abbrev(),
                    pkg.eflag.abbrev()
                );
            }
            return String::new();
        }
        "db:status-want" => {
            if installed {
                return pkg.want.name().to_string();
            }
            return String::new();
        }
        "db:status-status" => {
            if installed {
                return pkg.status.name().to_string();
            }
            return String::new();
        }
        "db:status-eflag" => {
            if installed {
                return pkg.eflag.name().to_string();
            }
            return String::new();
        }
        "db-fsys:files" => {
            if !installed {
                return String::new();
            }
            return pkg.files.iter().map(|f| format!(" {f}\n")).collect();
        }
        "db-fsys:last-modified" => {
            if pkg.status == Status::NotInstalled {
                return String::new();
            }
            let path = db.infodb_file(&set.name, pkg, "list");
            return match fs::metadata(&path).and_then(|m| m.modified()) {
                Ok(t) => t
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs().to_string())
                    .unwrap_or_default(),
                Err(_) => String::new(),
            };
        }
        "source:package" => {
            let src = bin.source.as_deref().unwrap_or(&set.name);
            let end = src.find(' ').unwrap_or(src.len());
            return src[..end].to_string();
        }
        "source:version" | "source:upstream-version" => {
            let mut v = bin.version.clone();
            if let Some(src) = &bin.source {
                if let Some(lp) = src.find('(') {
                    if let Some(rp) = src[lp + 1..].find(')') {
                        let vs = &src[lp + 1..lp + 1 + rp];
                        let vp = parse_version(vs);
                        if vp.diag.is_none() {
                            v = vp.version;
                        }
                    }
                }
            }
            if lname == "source:upstream-version" {
                return v.version;
            }
            return v.describe();
        }
        _ => {}
    }

    // fieldinfos → wcall.
    if let Some(v) = known_field_value(db, set, pkg, bin, installed, name) {
        return v;
    }

    // arbitrary fields.
    for (n, v) in &bin.arbs {
        if n.eq_ignore_ascii_case(name) {
            return v.clone();
        }
    }
    String::new()
}

/// wcall output for known fields in value mode.
fn known_field_value(
    db: &DpkgDb,
    set: &PkgSet,
    pkg: &Pkg,
    bin: &PkgBin,
    installed: bool,
    name: &str,
) -> Option<String> {
    let lname = name.to_ascii_lowercase();
    let _ = db;
    match lname.as_str() {
        "package" => Some(set.name.clone()),
        "essential" => Some(if bin.essential { "yes" } else { "no" }.into()),
        "protected" => Some(if bin.protected { "yes" } else { "no" }.into()),
        "status" => {
            if installed {
                Some(format!(
                    "{} {} {}",
                    pkg.want.name(),
                    pkg.eflag.name(),
                    pkg.status.name()
                ))
            } else {
                Some(String::new())
            }
        }
        "priority" => {
            if pkg.priority == Priority::Unknown {
                return Some(String::new());
            }
            Some(match pkg.priority {
                Priority::Other => pkg.otherpriority.clone().unwrap_or_default(),
                p => p.name().to_string(),
            })
        }
        "section" => pkg.section.clone(),
        "installed-size" => bin.installedsize.clone(),
        "origin" => bin.origin.clone(),
        "maintainer" => bin.maintainer.clone(),
        "bugs" => bin.bugs.clone(),
        "architecture" => match bin.arch.kind {
            ArchKind::None | ArchKind::Empty => Some(String::new()),
            _ => Some(bin.arch.name.clone()),
        },
        "multi-arch" => Some(bin.multiarch.name().to_string()),
        "source" => bin.source.clone(),
        "version" => {
            if !bin.version.is_informative() {
                return Some(String::new());
            }
            Some(bin.version.describe())
        }
        "config-version" => {
            if !installed || !pkg.configversion.is_informative() {
                return Some(String::new());
            }
            if matches!(
                pkg.status,
                Status::Installed | Status::NotInstalled | Status::TriggersPending
            ) {
                return Some(String::new());
            }
            Some(pkg.configversion.describe())
        }
        "conffiles" => {
            if !installed || bin.conffiles.is_empty() {
                return Some(String::new());
            }
            let mut out = String::new();
            for (i, cf) in bin.conffiles.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                out.push(' ');
                out.push_str(&cf.name);
                out.push(' ');
                out.push_str(&cf.hash);
                if cf.obsolete {
                    out.push_str(" obsolete");
                }
                if cf.remove_on_upgrade {
                    out.push_str(" remove-on-upgrade");
                }
            }
            Some(out)
        }
        "filename" | "size" | "md5sum" | "msdos-filename" => {
            if installed {
                return Some(String::new());
            }
            // w_archives over pkg->archives.
            let mut out = String::new();
            for (i, e) in pkg.archives.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                let v = match lname.as_str() {
                    "filename" => e.name.as_deref().unwrap_or(""),
                    "size" => e.size.as_deref().unwrap_or(""),
                    "md5sum" => e.md5sum.as_deref().unwrap_or(""),
                    _ => e.msdosname.as_deref().unwrap_or(""),
                };
                out.push_str(v);
            }
            Some(out)
        }
        "description" => bin.description.clone(),
        "triggers-pending" => {
            if !installed || pkg.trigpend.is_empty() {
                return Some(String::new());
            }
            let mut out = String::new();
            for t in &pkg.trigpend {
                out.push(' ');
                out.push_str(t);
            }
            Some(out)
        }
        "triggers-awaited" => {
            if !installed || pkg.trigaw.is_empty() {
                return Some(String::new());
            }
            let mut out = String::new();
            for t in &pkg.trigaw {
                out.push(' ');
                let (n, a) = split_spec(t);
                out.push_str(n);
                if let Some(aa) = a {
                    out.push(':');
                    out.push_str(aa);
                }
            }
            Some(out)
        }
        "replaces" | "provides" | "depends" | "pre-depends" | "recommends" | "suggests"
        | "breaks" | "conflicts" | "enhances" => {
            let kind = match lname.as_str() {
                "replaces" => DepKind::Replaces,
                "provides" => DepKind::Provides,
                "depends" => DepKind::Depends,
                "pre-depends" => DepKind::PreDepends,
                "recommends" => DepKind::Recommends,
                "suggests" => DepKind::Suggests,
                "breaks" => DepKind::Breaks,
                "conflicts" => DepKind::Conflicts,
                "enhances" => DepKind::Enhances,
                _ => unreachable!(),
            };
            let mut out = String::new();
            let mut first = true;
            for d in &bin.deps {
                if d.kind != kind {
                    continue;
                }
                if !first {
                    out.push_str(", ");
                }
                first = false;
                let mut pfirst = true;
                for possi in &d.possis {
                    if !pfirst {
                        out.push_str(" | ");
                    }
                    pfirst = false;
                    out.push_str(&possi.name);
                    if let Some(aq) = &possi.arch_qual {
                        out.push(':');
                        out.push_str(aq);
                    }
                    if possi.verrel != REL_NONE {
                        out.push_str(" (");
                        out.push_str(verrel_str(possi.verrel));
                        out.push(' ');
                        out.push_str(&possi.version.describe());
                        out.push(')');
                    }
                }
            }
            Some(out)
        }
        "recommended" | "optional" | "class" | "revision" | "package-revision"
        | "package_revision" => Some(String::new()),
        _ => None,
    }
}

/// `pkg_format_item`/`pkg_format_print` for one package.
pub fn format_package(
    db: &DpkgDb,
    nodes: &[FmtNode],
    set: &PkgSet,
    pkg: &Pkg,
    installed: bool,
) -> String {
    let mut out = String::new();
    for node in nodes {
        match node {
            FmtNode::Str(s) => out.push_str(s),
            FmtNode::Field { name, width } => {
                let raw = field_value(db, set, pkg, installed, name);
                if *width == 0 {
                    out.push_str(&raw);
                } else {
                    let w = width.unsigned_abs() as usize;
                    let len = raw.chars().count();
                    if len >= w {
                        out.push_str(&raw.chars().take(w).collect::<String>());
                    } else {
                        let pad = w - len;
                        if *width > 0 {
                            out.push_str(&" ".repeat(pad));
                            out.push_str(&raw);
                        } else {
                            out.push_str(&raw);
                            out.push_str(&" ".repeat(pad));
                        }
                    }
                }
            }
        }
    }
    out
}

// ------------------------------------------------------------------
// -s stanza rendering (varbuf_stanza + fw_printheader).
// ------------------------------------------------------------------

fn render_dep_field(out: &mut String, kind: DepKind, bin: &PkgBin, header: bool) {
    let mut first = true;
    for d in &bin.deps {
        if d.kind != kind {
            continue;
        }
        if first {
            if header {
                out.push_str(&format!("{}: ", kind.field_name()));
            }
            first = false;
        } else {
            out.push_str(", ");
        }
        let mut pfirst = true;
        for possi in &d.possis {
            if !pfirst {
                out.push_str(" | ");
            }
            pfirst = false;
            out.push_str(&possi.name);
            if let Some(aq) = &possi.arch_qual {
                out.push(':');
                out.push_str(aq);
            }
            if possi.verrel != REL_NONE {
                out.push_str(" (");
                out.push_str(verrel_str(possi.verrel));
                out.push(' ');
                out.push_str(&possi.version.describe());
                out.push(')');
            }
        }
    }
    if !first {
        out.push('\n');
    }
}

/// Decode a dep version-relationship bitmask to its `(...)` text.
fn verrel_str(v: i32) -> &'static str {
    match v {
        REL_EQ => "=",
        x if x == (REL_GT | REL_EQ) => ">=",
        REL_GT => ">>",
        x if x == (REL_LT | REL_EQ) => "<=",
        REL_LT => "<<",
        _ => "?",
    }
}

/// Render one stanza field with `Name: ` header.
fn render_header_field(set: &PkgSet, pkg: &Pkg, fname: &str) -> String {
    let lname = fname.to_ascii_lowercase();
    let mut out = String::new();
    match lname.as_str() {
        "package" => out.push_str(&format!("Package: {}\n", set.name)),
        "essential" => {
            if pkg.installed.essential {
                out.push_str("Essential: yes\n");
            }
        }
        "protected" => {
            if pkg.installed.protected {
                out.push_str("Protected: yes\n");
            }
        }
        "status" => out.push_str(&format!(
            "Status: {} {} {}\n",
            pkg.want.name(),
            pkg.eflag.name(),
            pkg.status.name()
        )),
        "priority" => {
            if pkg.priority != Priority::Unknown {
                let v = match pkg.priority {
                    Priority::Other => pkg.otherpriority.clone().unwrap_or_default(),
                    p => p.name().to_string(),
                };
                out.push_str(&format!("Priority: {v}\n"));
            }
        }
        "section" => {
            if let Some(s) = &pkg.section {
                out.push_str(&format!("Section: {s}\n"));
            }
        }
        "installed-size" => {
            if let Some(v) = &pkg.installed.installedsize {
                out.push_str(&format!("Installed-Size: {v}\n"));
            }
        }
        "origin" => {
            if let Some(v) = &pkg.installed.origin {
                out.push_str(&format!("Origin: {v}\n"));
            }
        }
        "maintainer" => {
            if let Some(v) = &pkg.installed.maintainer {
                out.push_str(&format!("Maintainer: {v}\n"));
            }
        }
        "bugs" => {
            if let Some(v) = &pkg.installed.bugs {
                out.push_str(&format!("Bugs: {v}\n"));
            }
        }
        "architecture" => {
            if !matches!(pkg.installed.arch.kind, ArchKind::None | ArchKind::Empty) {
                out.push_str(&format!("Architecture: {}\n", pkg.installed.arch.name));
            }
        }
        "multi-arch" => {
            if pkg.installed.multiarch != MultiArch::No {
                out.push_str(&format!("Multi-Arch: {}\n", pkg.installed.multiarch.name()));
            }
        }
        "source" => {
            if let Some(v) = &pkg.installed.source {
                out.push_str(&format!("Source: {v}\n"));
            }
        }
        "version" => {
            if pkg.installed.version.is_informative() {
                out.push_str(&format!("Version: {}\n", pkg.installed.version.describe()));
            }
        }
        "config-version" => {
            if pkg.configversion.is_informative()
                && !matches!(
                    pkg.status,
                    Status::Installed | Status::NotInstalled | Status::TriggersPending
                )
            {
                out.push_str(&format!(
                    "Config-Version: {}\n",
                    pkg.configversion.describe()
                ));
            }
        }
        "conffiles" => {
            if !pkg.installed.conffiles.is_empty() {
                out.push_str("Conffiles:\n");
                for (i, cf) in pkg.installed.conffiles.iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push(' ');
                    out.push_str(&cf.name);
                    out.push(' ');
                    out.push_str(&cf.hash);
                    if cf.obsolete {
                        out.push_str(" obsolete");
                    }
                    if cf.remove_on_upgrade {
                        out.push_str(" remove-on-upgrade");
                    }
                }
                out.push('\n');
            }
        }
        "description" => {
            if let Some(v) = &pkg.installed.description {
                out.push_str("Description: ");
                out.push_str(v);
                out.push('\n');
            }
        }
        "triggers-pending" => {
            if !pkg.trigpend.is_empty() {
                out.push_str("Triggers-Pending:");
                for t in &pkg.trigpend {
                    out.push(' ');
                    out.push_str(t);
                }
                out.push('\n');
            }
        }
        "triggers-awaited" => {
            if !pkg.trigaw.is_empty() {
                out.push_str("Triggers-Awaited:");
                for t in &pkg.trigaw {
                    out.push(' ');
                    let (n, a) = split_spec(t);
                    out.push_str(n);
                    if let Some(aa) = a {
                        out.push(':');
                        out.push_str(aa);
                    }
                }
                out.push('\n');
            }
        }
        "replaces" => render_dep_field(&mut out, DepKind::Replaces, &pkg.installed, true),
        "provides" => render_dep_field(&mut out, DepKind::Provides, &pkg.installed, true),
        "depends" => render_dep_field(&mut out, DepKind::Depends, &pkg.installed, true),
        "pre-depends" => render_dep_field(&mut out, DepKind::PreDepends, &pkg.installed, true),
        "recommends" => render_dep_field(&mut out, DepKind::Recommends, &pkg.installed, true),
        "suggests" => render_dep_field(&mut out, DepKind::Suggests, &pkg.installed, true),
        "breaks" => render_dep_field(&mut out, DepKind::Breaks, &pkg.installed, true),
        "conflicts" => render_dep_field(&mut out, DepKind::Conflicts, &pkg.installed, true),
        "enhances" => render_dep_field(&mut out, DepKind::Enhances, &pkg.installed, true),
        _ => {
            for (n, v) in &pkg.installed.arbs {
                if n.eq_ignore_ascii_case(fname) {
                    out.push_str(&format!("{n}: {v}\n"));
                    break;
                }
            }
        }
    }
    out
}

/// `varbuf_stanza` for the installed pkgbin.
pub fn render_stanza(set: &PkgSet, pkg: &Pkg) -> String {
    const ORDER: &[&str] = &[
        "Package",
        "Essential",
        "Protected",
        "Status",
        "Priority",
        "Section",
        "Installed-Size",
        "Origin",
        "Maintainer",
        "Bugs",
        "Architecture",
        "Multi-Arch",
        "Source",
        "Version",
        "Config-Version",
        "Replaces",
        "Provides",
        "Depends",
        "Pre-Depends",
        "Recommends",
        "Suggests",
        "Breaks",
        "Conflicts",
        "Enhances",
        "Conffiles",
        "Filename",
        "Size",
        "MD5sum",
        "MSDOS-Filename",
        "Description",
        "Triggers-Pending",
        "Triggers-Awaited",
    ];
    let mut out = String::new();
    for f in ORDER {
        out.push_str(&render_header_field(set, pkg, f));
    }
    for (n, v) in &pkg.installed.arbs {
        out.push_str(&format!("{n}: {v}\n"));
    }
    out
}

/// `varbuf_stanza` for the available pkgbin (-p).
pub fn render_stanza_avail(set: &PkgSet, pkg: &Pkg) -> String {
    // Same order, but fields read from pkg.available; pkg-level fields
    // (Status/Priority/Section/Config-Version/Triggers) still come from
    // the pkg — real -p prints available stanza which includes
    // Status/Config-Version? No: available pkgbin has no Status field;
    // varbuf_stanza(pkg, &pkg->available) renders pkgbin fields +
    // pkg-level Priority/Section only when informative for that bin.
    // Empirically -p prints the available control stanza including
    // Priority/Section/Description/etc but NOT Status/Config-Version.
    const ORDER: &[&str] = &[
        "Package",
        "Essential",
        "Protected",
        "Priority",
        "Section",
        "Installed-Size",
        "Origin",
        "Maintainer",
        "Bugs",
        "Architecture",
        "Multi-Arch",
        "Source",
        "Version",
        "Replaces",
        "Provides",
        "Depends",
        "Pre-Depends",
        "Recommends",
        "Suggests",
        "Breaks",
        "Conflicts",
        "Enhances",
        "Filename",
        "Size",
        "MD5sum",
        "MSDOS-Filename",
        "Description",
        "Triggers-Pending",
        "Triggers-Awaited",
    ];
    let bin = &pkg.available;
    let mut out = String::new();
    for f in ORDER {
        let lname = f.to_ascii_lowercase();
        match lname.as_str() {
            "package" => out.push_str(&format!("Package: {}\n", set.name)),
            "essential" => {
                if bin.essential {
                    out.push_str("Essential: yes\n");
                }
            }
            "protected" => {
                if bin.protected {
                    out.push_str("Protected: yes\n");
                }
            }
            "priority" => {
                if pkg.priority != Priority::Unknown {
                    let v = match pkg.priority {
                        Priority::Other => pkg.otherpriority.clone().unwrap_or_default(),
                        p => p.name().to_string(),
                    };
                    out.push_str(&format!("Priority: {v}\n"));
                }
            }
            "section" => {
                if let Some(s) = &pkg.section {
                    out.push_str(&format!("Section: {s}\n"));
                }
            }
            "installed-size" => {
                if let Some(v) = &bin.installedsize {
                    out.push_str(&format!("Installed-Size: {v}\n"));
                }
            }
            "origin" => {
                if let Some(v) = &bin.origin {
                    out.push_str(&format!("Origin: {v}\n"));
                }
            }
            "maintainer" => {
                if let Some(v) = &bin.maintainer {
                    out.push_str(&format!("Maintainer: {v}\n"));
                }
            }
            "bugs" => {
                if let Some(v) = &bin.bugs {
                    out.push_str(&format!("Bugs: {v}\n"));
                }
            }
            "architecture" => {
                if !matches!(bin.arch.kind, ArchKind::None | ArchKind::Empty) {
                    out.push_str(&format!("Architecture: {}\n", bin.arch.name));
                }
            }
            "multi-arch" => {
                if bin.multiarch != MultiArch::No {
                    out.push_str(&format!("Multi-Arch: {}\n", bin.multiarch.name()));
                }
            }
            "source" => {
                if let Some(v) = &bin.source {
                    out.push_str(&format!("Source: {v}\n"));
                }
            }
            "version" => {
                if bin.version.is_informative() {
                    out.push_str(&format!("Version: {}\n", bin.version.describe()));
                }
            }
            "conffiles" => {} // installed-only
            "filename" => {
                let mut line = String::new();
                for (i, e) in pkg.archives.iter().enumerate() {
                    if i > 0 {
                        line.push(' ');
                    }
                    line.push_str(e.name.as_deref().unwrap_or(""));
                }
                if !line.is_empty() {
                    out.push_str(&format!("Filename: {line}\n"));
                }
            }
            "size" => {
                let mut line = String::new();
                for (i, e) in pkg.archives.iter().enumerate() {
                    if i > 0 {
                        line.push(' ');
                    }
                    line.push_str(e.size.as_deref().unwrap_or(""));
                }
                if !line.is_empty() {
                    out.push_str(&format!("Size: {line}\n"));
                }
            }
            "md5sum" => {
                let mut line = String::new();
                for (i, e) in pkg.archives.iter().enumerate() {
                    if i > 0 {
                        line.push(' ');
                    }
                    line.push_str(e.md5sum.as_deref().unwrap_or(""));
                }
                if !line.is_empty() {
                    out.push_str(&format!("MD5sum: {line}\n"));
                }
            }
            "msdos-filename" => {
                let mut line = String::new();
                for (i, e) in pkg.archives.iter().enumerate() {
                    if i > 0 {
                        line.push(' ');
                    }
                    line.push_str(e.msdosname.as_deref().unwrap_or(""));
                }
                if !line.is_empty() {
                    out.push_str(&format!("MSDOS-Filename: {line}\n"));
                }
            }
            "description" => {
                if let Some(v) = &bin.description {
                    out.push_str("Description: ");
                    out.push_str(v);
                    out.push('\n');
                }
            }
            "triggers-pending" | "triggers-awaited" => {} // installed-only
            "replaces" => render_dep_field(&mut out, DepKind::Replaces, bin, true),
            "provides" => render_dep_field(&mut out, DepKind::Provides, bin, true),
            "depends" => render_dep_field(&mut out, DepKind::Depends, bin, true),
            "pre-depends" => render_dep_field(&mut out, DepKind::PreDepends, bin, true),
            "recommends" => render_dep_field(&mut out, DepKind::Recommends, bin, true),
            "suggests" => render_dep_field(&mut out, DepKind::Suggests, bin, true),
            "breaks" => render_dep_field(&mut out, DepKind::Breaks, bin, true),
            "conflicts" => render_dep_field(&mut out, DepKind::Conflicts, bin, true),
            "enhances" => render_dep_field(&mut out, DepKind::Enhances, bin, true),
            _ => {}
        }
    }
    // Arbitrary fields print last, in insertion order (varbuf_stanza).
    for (n, v) in &bin.arbs {
        out.push_str(&format!("{n}: {v}\n"));
    }
    out
}

// ------------------------------------------------------------------
// -S / -L.
// ------------------------------------------------------------------

/// `path_trim_slash_slashdot`.
fn trim_slash_slashdot(path: &str) -> &str {
    let b = path.as_bytes();
    let mut e = b.len();
    while e >= 2 {
        let last = b[e - 1];
        if last == b'/' || (last == b'.' && b[e - 2] == b'/') {
            e -= 1;
        } else {
            break;
        }
    }
    &path[..e]
}

/// `searchoutput` for one node: diversion lines + owners line.
/// Returns the "found" count (owners + diversion presence).
fn search_node_out(db: &DpkgDb, node: &FsysNode, out: &mut String) -> usize {
    let mut found = 0usize;
    if let Some((useinstead, camefrom, pkgset)) = &node.divert {
        found += 1;
        let name_from = if camefrom.is_empty() {
            node.name.as_str()
        } else {
            camefrom.as_str()
        };
        let name_to = if useinstead.is_empty() {
            node.name.as_str()
        } else {
            useinstead.as_str()
        };
        if let Some(ps) = pkgset {
            out.push_str(&format!("diversion by {ps} from: {name_from}\n"));
            out.push_str(&format!("diversion by {ps} to: {name_to}\n"));
        } else {
            out.push_str(&format!("local diversion from: {name_from}\n"));
            out.push_str(&format!("local diversion to: {name_to}\n"));
        }
    }
    if !node.owners.is_empty() {
        found += node.owners.len();
        let mut first = true;
        for (sname, pidx) in &node.owners {
            if !first {
                out.push_str(", ");
            }
            first = false;
            let pkg = &db.sets[sname].pkgs[*pidx];
            out.push_str(&pkg_display_name(sname, &pkg.installed, &db.native));
        }
        out.push_str(": ");
        out.push_str(&node.name);
        out.push('\n');
    }
    found
}

/// `-S` search over the fsys hash. Returns (stdout, misses).
pub fn search_output(
    db: &mut DpkgDb,
    patterns: &[String],
) -> Result<(String, Vec<String>), String> {
    db.ensure_all_files()?;
    db.ensure_diversions()?;
    let mut out = String::new();
    let mut misses = Vec::new();
    for arg0 in patterns {
        let mut pat = arg0.clone();
        // Wrap unless the FIRST char is one of * ? [ /
        if !matches!(pat.chars().next(), Some('*' | '?' | '[' | '/')) {
            pat = format!("*{pat}*");
        }
        let is_glob = pat.contains(['*', '?', '[', '\\']);
        let mut found = 0usize;
        if !is_glob {
            let trimmed = trim_slash_slashdot(&pat);
            let key = skip_slash_dotslash(trimmed).to_string();
            if let Some(fsys) = &db.fsys {
                if let Some(&idx) = fsys.nodes.get(&key) {
                    found += search_node_out(db, &fsys.all[idx], &mut out);
                }
            }
        } else {
            let fsys = db.fsys.as_ref().unwrap();
            for b in &fsys.buckets {
                for &idx in b {
                    let node = &fsys.all[idx];
                    if glob_match(&pat, &node.name) {
                        found += search_node_out(db, node, &mut out);
                    }
                }
            }
        }
        if found == 0 {
            misses.push(pat.clone());
        }
    }
    Ok((out, misses))
}

/// `-L` listfiles for one resolved package.
/// Returns (stdout chunk, miss display name).
pub fn listfiles_pkg(db: &mut DpkgDb, res: &Resolved) -> Result<(String, Option<String>), String> {
    let mut out = String::new();
    {
        let is_installed = !res.blank
            && db.sets.get(&res.set_name).is_some_and(|set| {
                res.pidx < set.pkgs.len() && set.pkgs[res.pidx].status != Status::NotInstalled
            });
        if !is_installed {
            return Ok((out, Some(res.display.clone())));
        }
    }
    db.ensure_pkg_files(&res.set_name, res.pidx)?;
    db.ensure_diversions()?;
    let files = db.sets[&res.set_name].pkgs[res.pidx].files.clone();
    if files.is_empty() {
        // en_IN gettext renders ASCII quotes as ‘’.
        let (lq, rq) = if std::env::var("LC_ALL")
            .or_else(|_| std::env::var("LANG"))
            .is_ok_and(|v| v.starts_with("en_IN"))
        {
            ('\u{2018}', '\u{2019}')
        } else {
            ('\'', '\'')
        };
        out.push_str(&format!(
            "Package {lq}{}{rq} does not contain any files (!)\n",
            res.display
        ));
        return Ok((out, None));
    }
    for f in &files {
        out.push_str(f);
        out.push('\n');
        // Diversion annotation: only FROM nodes (camefrom empty).
        let key = skip_slash_dotslash(f).to_string();
        if let Some(fsys) = &db.fsys {
            if let Some(&ni) = fsys.nodes.get(&key) {
                let node = &fsys.all[ni];
                if let Some((useinstead, camefrom, pkgset)) = &node.divert {
                    if camefrom.is_empty() {
                        if pkgset.is_none() {
                            out.push_str(&format!("locally diverted to: {}\n", useinstead));
                        } else if pkgset.as_deref() == Some(res.set_name.as_str()) {
                            out.push_str(&format!("package diverts others to: {}\n", useinstead));
                        } else {
                            out.push_str(&format!(
                                "diverted by {} to: {}\n",
                                pkgset.as_deref().unwrap_or(""),
                                useinstead
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok((out, None))
}

/// `-L` listfiles for resolved packages. Returns (stdout, misses).
pub fn listfiles_output(
    db: &mut DpkgDb,
    args: &[Resolved],
) -> Result<(String, Vec<String>), String> {
    let mut out = String::new();
    let mut misses = Vec::new();
    for (ai, res) in args.iter().enumerate() {
        if ai > 0 {
            out.push('\n');
        }
        let (chunk, miss) = listfiles_pkg(db, res)?;
        out.push_str(&chunk);
        if let Some(m) = miss {
            misses.push(m);
        }
    }
    Ok((out, misses))
}

// ------------------------------------------------------------------
// fnmatch(3).
// ------------------------------------------------------------------

/// `fnmatch(pat, text, 0)`.
pub fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    m_seq(&p, 0, &t, 0)
}

fn m_seq(p: &[char], mut pi: usize, t: &[char], mut ti: usize) -> bool {
    while pi < p.len() {
        match p[pi] {
            '*' => {
                while pi < p.len() && p[pi] == '*' {
                    pi += 1;
                }
                if pi == p.len() {
                    return true;
                }
                for k in ti..=t.len() {
                    if m_seq(p, pi, t, k) {
                        return true;
                    }
                }
                return false;
            }
            '?' => {
                if ti >= t.len() {
                    return false;
                }
                pi += 1;
                ti += 1;
            }
            '[' => {
                if ti >= t.len() {
                    return false;
                }
                let mut j = pi + 1;
                // POSIX fnmatch negates with '!' only.
                let neg = j < p.len() && p[j] == '!';
                if neg {
                    j += 1;
                }
                let mut matched = false;
                let mut first = true;
                while j < p.len() && (p[j] != ']' || first) {
                    first = false;
                    if j + 2 < p.len() && p[j + 1] == '-' && p[j + 2] != ']' {
                        if t[ti] >= p[j] && t[ti] <= p[j + 2] {
                            matched = true;
                        }
                        j += 3;
                    } else {
                        if t[ti] == p[j] {
                            matched = true;
                        }
                        j += 1;
                    }
                }
                if j >= p.len() {
                    // Unterminated bracket expression: glibc fnmatch
                    // treats '[' as a literal character.
                    if ti >= t.len() || t[ti] != '[' {
                        return false;
                    }
                    pi += 1;
                    ti += 1;
                    continue;
                }
                if matched == neg {
                    return false;
                }
                pi = j + 1;
                ti += 1;
            }
            '\\' if pi + 1 < p.len() => {
                if ti >= t.len() || t[ti] != p[pi + 1] {
                    return false;
                }
                pi += 2;
                ti += 1;
            }
            c => {
                if ti >= t.len() || t[ti] != c {
                    return false;
                }
                pi += 1;
                ti += 1;
            }
        }
    }
    ti == t.len()
}

// ------------------------------------------------------------------
// Public API wrappers used by the CLI.
// ------------------------------------------------------------------

impl DpkgDb {
    pub fn sorted_instances_pub(&self) -> Vec<(String, usize)> {
        self.sorted_instances()
    }
    pub fn match_patterns_pub(&self, specs: &[PkgSpec]) -> (Vec<(&PkgSet, &Pkg)>, Vec<usize>) {
        self.match_patterns(specs)
    }
    pub fn ensure_all_files_pub(&mut self) -> Result<(), String> {
        self.ensure_all_files()
    }
    /// `pkg_array_load_db_fsys`: per-instance ensure in
    /// nonambig name+arch sorted order (used by patterned `-W`).
    pub fn ensure_files_sorted_pub(&mut self) -> Result<(), String> {
        for (sname, pidx) in self.sorted_instances() {
            self.ensure_pkg_files(&sname, pidx)?;
        }
        Ok(())
    }
    pub fn ensure_diversions_pub(&mut self) -> Result<(), String> {
        self.ensure_diversions()
    }
    pub fn control_files_pub(&self, res: &Resolved) -> Vec<(PathBuf, String)> {
        self.control_files(res)
    }
    pub fn infodb_file_named_pub(&self, res: &Resolved, filetype: &str) -> PathBuf {
        self.infodb_file_named(res, filetype)
    }
}

pub fn pkg_is_informative_pub(pkg: &Pkg, bin: &PkgBin) -> bool {
    pkg_is_informative(pkg, bin)
}

pub fn pkg_display_name_pub(set_name: &str, bin: &PkgBin, native: &str) -> String {
    pkg_display_name(set_name, bin, native)
}

pub fn list_table_pub(db: &DpkgDb, patterns: &[String]) -> (String, Vec<usize>) {
    list_table(db, patterns)
}

/// `pkg_format_needs_db_fsys`: true when the format references
/// `db-fsys:` fields.
pub fn format_needs_db_fsys_pub(nodes: &[FmtNode]) -> bool {
    // pkg_format_needs_db_fsys: only db-fsys:Files requires the fsys db.
    nodes.iter().any(
        |n| matches!(n, FmtNode::Field { name, .. } if name.eq_ignore_ascii_case("db-fsys:Files")),
    )
}

/// Native architecture name for --version.
pub fn native_arch_pub() -> String {
    native_arch_name()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parse_basic() {
        let v = parse_version("1:2.0-1");
        assert_eq!(v.version.epoch, 1);
        assert_eq!(v.version.version, "2.0");
        assert_eq!(v.version.revision, "1");
        assert!(v.diag.is_none());
        assert_eq!(v.version.describe(), "1:2.0-1");
    }

    #[test]
    fn version_parse_epoch_display() {
        let v = parse_version("1:2:3");
        assert_eq!(v.version.describe(), "1:2:3");
    }

    #[test]
    fn name_legality() {
        assert!(pkg_name_is_illegal("bash").is_none());
        assert!(pkg_name_is_illegal("-bad").is_some());
        assert!(pkg_name_is_illegal("has space").is_some());
        assert!(pkg_name_is_illegal("under_score").is_none());
    }

    #[test]
    fn glob_basic() {
        assert!(glob_match("ba*", "bash"));
        assert!(glob_match("*sh", "bash"));
        assert!(!glob_match("ba?", "bash"));
        assert!(glob_match("b[ae]sh", "bash"));
        assert!(!glob_match("b[!a]sh", "bash"));
    }
}
