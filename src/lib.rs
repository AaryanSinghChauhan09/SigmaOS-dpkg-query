//! dpkg-query(1)-compatible package database query tool.
//!
//! Reads the dpkg status database (`<admindir>/status`) plus the
//! per-package info files (`<admindir>/info/<pkg>.list`,
//! `<admindir>/diversions`) and answers queries the way Debian's
//! `dpkg-query` does:
//!
//! - `-l/--list [glob]` — aligned package table with three-letter
//!   status abbreviations (`ii `, `un `, `rc `, …).
//! - `-W/--show [--showformat FMT] [pkg…]` — field-template output
//!   (`${binary:Package}`, `${source:Package}`, `${db:Status-Abbrev}`,
//!   `${db:Status-Want}`, `${db:Status-Error}`, `${db:Status-Status}`,
//!   `\n`/`\t` escapes, `Multi-Arch: same` arch qualification).
//! - `-s/--status pkg…` — print control stanzas verbatim.
//! - `-S/--search pattern…` — which package owns a pathname
//!   (glob-aware), `pkg: /path` output.
//! - `-L/--listfiles pkg…` — files installed by a package, with
//!   `diverted by <pkg> to: <path>` annotations from the diversions
//!   database.
//!
//! Everything is read-only; `--admindir` selects the database root
//! (default `/var/lib/dpkg`) for testing against fixture trees.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// A parsed deb822 stanza from the status file.
#[derive(Debug, Clone, Default)]
pub struct Stanza {
    /// Ordered `(field-name, value)` pairs; values keep embedded
    /// newlines for multiline fields (e.g. `Description:`).
    pub fields: Vec<(String, String)>,
}

impl Stanza {
    /// First value for `name` (field names are case-insensitive in
    /// dpkg control files; lookups here are exact-match first, then
    /// case-insensitive).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == name)
            .or_else(|| {
                self.fields
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
            })
            .map(|(_, v)| v.as_str())
    }

    /// Short description: first line of the `Description` field.
    pub fn short_description(&self) -> String {
        self.get("Description")
            .map(|d| d.lines().next().unwrap_or("").trim().to_string())
            .unwrap_or_default()
    }

    /// The raw stanza rendered back as deb822 text.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (k, v) in &self.fields {
            for (i, line) in v.split('\n').enumerate() {
                if i == 0 {
                    out.push_str(&format!("{k}: {line}\n"));
                } else {
                    out.push_str(&format!(" {line}\n"));
                }
            }
        }
        out
    }
}

/// Parse a deb822 document (status file) into stanzas.
pub fn parse_status(text: &str) -> Vec<Stanza> {
    let mut stanzas = Vec::new();
    let mut cur = Stanza::default();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !cur.fields.is_empty() {
                stanzas.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            // continuation: append to last field value
            if let Some((_, v)) = cur.fields.last_mut() {
                v.push('\n');
                v.push_str(line.trim_start_matches([' ', '\t']));
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            cur.fields.push((
                k.trim().to_string(),
                v.strip_prefix(' ').unwrap_or(v).to_string(),
            ));
        }
    }
    if !cur.fields.is_empty() {
        stanzas.push(cur);
    }
    stanzas
}

/// The dpkg status database rooted at an admindir.
pub struct DpkgDb {
    pub admindir: PathBuf,
    /// Stanzas in status-file order.
    pub stanzas: Vec<Stanza>,
    /// `info/<pkg>.list` contents, lazily cached by package name.
    lists: BTreeMap<String, Vec<String>>,
    /// Diversion records `(from, to, owner_pkg)`.
    pub diversions: Vec<(String, String, String)>,
}

impl DpkgDb {
    /// Load `<admindir>/status`, `<admindir>/info/*.list` and
    /// `<admindir>/diversions` if present.
    pub fn load(admindir: &Path) -> std::io::Result<Self> {
        let status_path = admindir.join("status");
        let text = fs::read_to_string(&status_path)?;
        let stanzas = parse_status(&text);
        let mut lists = BTreeMap::new();
        let info = admindir.join("info");
        if let Ok(rd) = fs::read_dir(&info) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if let Some(pkg) = name.strip_suffix(".list") {
                    if let Ok(content) = fs::read_to_string(e.path()) {
                        lists.insert(
                            pkg.to_string(),
                            content
                                .lines()
                                .map(|l| l.trim_end().to_string())
                                .filter(|l| !l.is_empty())
                                .collect(),
                        );
                    }
                }
            }
        }
        let mut diversions = Vec::new();
        let div_path = admindir.join("diversions");
        if let Ok(text) = fs::read_to_string(&div_path) {
            let lines: Vec<&str> = text.lines().collect();
            for chunk in lines.chunks(3) {
                if chunk.len() == 3 {
                    diversions.push((
                        chunk[0].to_string(),
                        chunk[1].to_string(),
                        chunk[2].to_string(),
                    ));
                }
            }
        }
        Ok(Self {
            admindir: admindir.to_path_buf(),
            stanzas,
            lists,
            diversions,
        })
    }

    /// Stanza for package `name`, honoring `name:arch` qualification
    /// (the `:arch` suffix is ignored for lookup — dpkg-query reports
    /// the native instance).
    pub fn stanza(&self, name: &str) -> Option<&Stanza> {
        let bare = name.split(':').next().unwrap_or(name);
        self.stanzas.iter().find(|s| s.get("Package") == Some(bare))
    }

    /// All package names in status-file order.
    pub fn package_names(&self) -> Vec<&str> {
        self.stanzas
            .iter()
            .filter_map(|s| s.get("Package"))
            .collect()
    }

    /// Files installed by `name` (from `info/<pkg>.list`).
    pub fn listfiles(&self, name: &str) -> Option<&[String]> {
        self.lists
            .get(name.split(':').next().unwrap_or(name))
            .map(Vec::as_slice)
    }

    /// `(want, status, error)` triple from the `Status:` field
    /// (`install ok installed` → want=install, error=ok, status=installed).
    pub fn status_triple(s: &Stanza) -> (String, String, String) {
        let mut it = s.get("Status").unwrap_or("").split_whitespace();
        (
            it.next().unwrap_or("").to_string(),
            it.next().unwrap_or("").to_string(),
            it.next().unwrap_or("").to_string(),
        )
    }

    /// Three-letter status abbreviation used by `-l` and
    /// `${db:Status-Abbrev}`: want-letter, status-letter, error-letter
    /// (space when `ok`).
    pub fn status_abbrev(s: &Stanza) -> String {
        let (want, err, status) = Self::status_triple(s);
        let w = match want.as_str() {
            "install" => 'i',
            "hold" => 'h',
            "deinstall" | "remove" => 'r',
            "purge" => 'p',
            _ => 'u',
        };
        let st = match status.as_str() {
            "installed" => 'i',
            "config-files" => 'c',
            "half-installed" => 'F',
            "unpacked" => 'U',
            "half-configured" => 'h',
            "triggers-awaited" => 'W',
            "triggers-pending" => 't',
            "not-installed" => 'n',
            _ => ' ',
        };
        // upstream ordering is want, status, error
        let e = match err.as_str() {
            "ok" | "" => ' ',
            "reinstreq" => 'R',
            "hold" => 'H',
            _ => ' ',
        };
        format!("{w}{st}{e}")
    }
}

/// dpkg showformat field expansion. `fmt` is the `--showformat`
/// template; `\n`/`\t` escapes and `${...}` references are expanded
/// per package stanza.
pub fn expand_format(fmt: &str, s: &Stanza) -> String {
    let mut out = String::new();
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            },
            '$' if chars.peek() == Some(&'{') => {
                chars.next();
                let mut name = String::new();
                let mut depth = 1;
                for c2 in chars.by_ref() {
                    if c2 == '{' {
                        depth += 1;
                    } else if c2 == '}' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    name.push(c2);
                }
                out.push_str(&field_value(&name, s));
            }
            '$' if chars.peek() == Some(&'$') => {
                chars.next();
                out.push('$');
            }
            other => out.push(other),
        }
    }
    out
}

/// Resolve one `${...}` reference.
fn field_value(name: &str, s: &Stanza) -> String {
    let pkg = s.get("Package").unwrap_or("");
    let arch = s.get("Architecture").unwrap_or("");
    match name {
        "binary:Package" => {
            if s.get("Multi-Arch") == Some("same") {
                format!("{pkg}:{arch}")
            } else {
                pkg.to_string()
            }
        }
        "binary:Version" => s.get("Version").unwrap_or("").to_string(),
        "binary:Architecture" => arch.to_string(),
        "binary:Description" => s.get("Description").unwrap_or("").to_string(),
        "binary:Synonym" => String::new(),
        "source:Package" => s.get("Source").unwrap_or(pkg).to_string(),
        "db:Status-Abbrev" => DpkgDb::status_abbrev(s),
        "db:Status-Want" => DpkgDb::status_triple(s).0,
        "db:Status-Error" => {
            let e = DpkgDb::status_triple(s).1;
            if e == "ok" {
                String::new()
            } else {
                e
            }
        }
        "db:Status-Status" => DpkgDb::status_triple(s).2,
        "Conffiles" => s.get("Conffiles").unwrap_or("").to_string(),
        _ => {
            // plain ${Field} lookup, case-insensitive fallback
            s.get(name)
                .map(str::to_string)
                .or_else(|| {
                    s.fields
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(name))
                        .map(|(_, v)| v.clone())
                })
                .unwrap_or_default()
        }
    }
}

/// `dpkg-query -l` table. `patterns` are `*`/`?` globs matched
/// against the package name; empty = all packages.
pub fn list_table(db: &DpkgDb, patterns: &[String]) -> String {
    let rows: Vec<&Stanza> = db
        .stanzas
        .iter()
        .filter(|s| {
            let name = s.get("Package").unwrap_or("");
            patterns.is_empty() || patterns.iter().any(|p| glob_match(p, name))
        })
        .collect();
    if rows.is_empty() {
        return String::new();
    }
    let nw = rows
        .iter()
        .map(|s| s.get("Package").unwrap_or("").len())
        .max()
        .unwrap_or(0)
        .max("Name".len());
    let vw = rows
        .iter()
        .map(|s| s.get("Version").unwrap_or("<none>").len())
        .max()
        .unwrap_or(0)
        .max("Version".len());
    let aw = rows
        .iter()
        .map(|s| s.get("Architecture").unwrap_or("<none>").len())
        .max()
        .unwrap_or(0)
        .max("Architecture".len());
    let mut out = String::new();
    out.push_str("Desired=Unknown/Install/Remove/Purge/Hold\n");
    out.push_str(
        "| Status=Not/Inst/Conf-files/Unpacked/halF-conf/Half-inst/trig-aWait/Trig-pend\n",
    );
    out.push_str("|/ Err?=(none)/Reinst-required (Status,Err: uppercase=bad)\n");
    out.push_str(&format!(
        "||/ {:<nw$} {:<vw$} {:<aw$} Description\n",
        "Name", "Version", "Architecture"
    ));
    out.push_str(&format!(
        "+++-{}-{}-{}-\n",
        "=".repeat(nw),
        "=".repeat(vw),
        "=".repeat(aw)
    ));
    for s in rows {
        let name = s.get("Package").unwrap_or("");
        let ver = s.get("Version").unwrap_or("<none>");
        let arch = s.get("Architecture").unwrap_or("<none>");
        let desc = s.short_description();
        out.push_str(&format!(
            "{} {:<nw$} {:<vw$} {:<aw$} {}\n",
            DpkgDb::status_abbrev(s),
            name,
            ver,
            arch,
            desc
        ));
    }
    out
}

/// `dpkg-query -S pattern…`: search every `info/*.list` for lines
/// matching `pattern` (exact or glob). Returns
/// `(pattern, Vec<(pkg, path)>)` per pattern, in argument order.
pub fn search(db: &DpkgDb, patterns: &[String]) -> Vec<(String, Vec<(String, String)>)> {
    patterns
        .iter()
        .map(|pat| {
            let mut hits = Vec::new();
            for (pkg, files) in &db.lists {
                for f in files {
                    if path_matches(pat, f) {
                        hits.push((pkg.clone(), f.clone()));
                    }
                }
            }
            hits.sort();
            (pat.clone(), hits)
        })
        .collect()
}

/// Pathname match for `-S`: `*`/`?`/`[]` glob or exact equality.
fn path_matches(pat: &str, path: &str) -> bool {
    if !pat.contains(['*', '?', '[']) {
        return pat == path;
    }
    glob_match(pat, path)
}

/// Minimal glob matcher: `*` (any run incl. `/`), `?` (one char),
/// `[...]` classes with `!`/`^` negation and ranges.
pub fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    m_seq(&p, 0, &t, 0)
}

fn m_seq(p: &[char], mut pi: usize, t: &[char], mut ti: usize) -> bool {
    while pi < p.len() {
        match p[pi] {
            '*' => {
                // collapse consecutive stars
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
                let neg = j < p.len() && (p[j] == '!' || p[j] == '^');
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
                    return false; // unterminated class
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

/// `dpkg-query -L pkg`: the package's `.list` entries with diversion
/// annotations. For each list line equal to a diversion `from` path,
/// a `diverted by <owner> to: <to>` line follows.
pub fn listfiles_output(db: &DpkgDb, name: &str) -> Option<String> {
    let files = db.listfiles(name)?;
    let mut out = String::new();
    for f in files {
        out.push_str(f);
        out.push('\n');
        for (from, to, owner) in &db.diversions {
            if from == f {
                out.push_str(&format!("diverted by {owner} to: {to}\n"));
            }
        }
    }
    Some(out)
}

/// `dpkg-query -s pkg`: render the stanza(s) verbatim.
pub fn status_output(db: &DpkgDb, names: &[String]) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut missing = Vec::new();
    for n in names {
        match db.stanza(n) {
            Some(s) => {
                out.push_str(&s.render());
                out.push('\n');
            }
            None => missing.push(n.clone()),
        }
    }
    (out, missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = "Package: bash\nEssential: yes\nStatus: install ok installed\nPriority: required\nSection: shells\nInstalled-Size: 1900\nMaintainer: Someone <s@x>\nArchitecture: amd64\nVersion: 5.2.21-2ubuntu4\nDescription: GNU Bourne Again SHell\n Bash is an sh-compatible command language interpreter.\n It executes commands read from the standard input.\nMulti-Arch: same\n\nPackage: oldpkg\nStatus: deinstall ok config-files\nPriority: optional\nSection: utils\nInstalled-Size: 10\nMaintainer: Old <o@x>\nArchitecture: amd64\nVersion: 1.0-1\nDescription: leftover config package\n";

    fn fixture_db() -> (tempfile::TempDir, DpkgDb) {
        let dir = tempfile::tempdir().unwrap();
        let adm = dir.path().join("dpkg");
        fs::create_dir_all(adm.join("info")).unwrap();
        fs::write(adm.join("status"), STATUS).unwrap();
        fs::write(
            adm.join("info/bash.list"),
            "/.\n/bin\n/bin/bash\n/usr\n/usr/bin/bash\n",
        )
        .unwrap();
        fs::write(adm.join("info/oldpkg.list"), "/etc\n/etc/oldpkg.conf\n").unwrap();
        fs::write(
            adm.join("diversions"),
            "/bin\n/bin.usr-is-merged\nbase-files\n/etc/oldpkg.conf\n/etc/oldpkg.conf.distrib\noldpkg\n",
        )
        .unwrap();
        let db = DpkgDb::load(&adm).unwrap();
        (dir, db)
    }

    #[test]
    fn parses_status_stanzas_with_multiline() {
        let stanzas = parse_status(STATUS);
        assert_eq!(stanzas.len(), 2);
        assert_eq!(stanzas[0].get("Package"), Some("bash"));
        assert!(stanzas[0].get("Description").unwrap().contains('\n'));
        assert_eq!(stanzas[1].get("Status"), Some("deinstall ok config-files"));
    }

    #[test]
    fn status_abbrev_letters() {
        let stanzas = parse_status(STATUS);
        assert_eq!(DpkgDb::status_abbrev(&stanzas[0]), "ii ");
        assert_eq!(DpkgDb::status_abbrev(&stanzas[1]), "rc ");
    }

    #[test]
    fn showformat_fields() {
        let (_d, db) = fixture_db();
        let s = db.stanza("bash").unwrap();
        assert_eq!(
            expand_format("${binary:Package} ${binary:Version}\\n", s),
            "bash:amd64 5.2.21-2ubuntu4\n"
        );
        assert_eq!(
            expand_format("${db:Status-Abbrev}|${db:Status-Status}", s),
            "ii |installed"
        );
        assert_eq!(expand_format("${Installed-Size}", s), "1900");
        assert_eq!(expand_format("${source:Package}", s), "bash");
        assert_eq!(expand_format("a${NoSuch}b", s), "ab");
    }

    #[test]
    fn list_table_has_header_and_rows() {
        let (_d, db) = fixture_db();
        let t = list_table(&db, &[]);
        assert!(t.contains("Desired=Unknown/Install/Remove/Purge/Hold"));
        assert!(t.contains("||/ Name"));
        assert!(t.contains("ii  bash"));
        assert!(t.contains("rc  oldpkg"));
        assert!(t.contains("GNU Bourne Again SHell"));
        assert!(t.contains("leftover config package"));
    }

    #[test]
    fn search_finds_owner_with_glob() {
        let (_d, db) = fixture_db();
        let res = search(&db, &["/bin/ba*".to_string(), "/nonexistent".to_string()]);
        assert_eq!(
            res[0].1,
            vec![("bash".to_string(), "/bin/bash".to_string())]
        );
        assert!(res[1].1.is_empty());
    }

    #[test]
    fn listfiles_shows_diversions() {
        let (_d, db) = fixture_db();
        let out = listfiles_output(&db, "bash").unwrap();
        assert!(out.contains("/bin\n"));
        assert!(out.contains("diverted by base-files to: /bin.usr-is-merged\n"));
        let out2 = listfiles_output(&db, "oldpkg").unwrap();
        assert!(out2.contains("diverted by oldpkg to: /etc/oldpkg.conf.distrib\n"));
    }

    #[test]
    fn glob_match_basics() {
        assert!(glob_match("core*", "coreutils"));
        assert!(glob_match("*.deb", "foo.deb"));
        assert!(!glob_match("core*", "score"));
        assert!(glob_match("/bin/ed?", "/bin/ed1"));
        assert!(glob_match("a[bc]d", "abd"));
        assert!(!glob_match("a[!b]d", "abd"));
        assert!(glob_match("/usr/*/x", "/usr/lib/x"));
    }

    #[test]
    fn stanza_render_roundtrip() {
        let stanzas = parse_status(STATUS);
        let r = stanzas[0].render();
        assert!(r.starts_with("Package: bash\n"));
        assert!(r.contains("Description: GNU Bourne Again SHell\n Bash is an sh-compatible"));
        let reparsed = parse_status(&format!("{r}\n"));
        assert_eq!(reparsed[0].get("Package"), Some("bash"));
        assert_eq!(reparsed[0].fields.len(), stanzas[0].fields.len());
    }
}
