//! sigmaos-dpkg-query — dpkg-query(1)-compatible database queries.

#![forbid(unsafe_code)]

use sigmaos_dpkg_query as q;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
sigmaos-dpkg-query — query the SigmaOS/dpkg package database

USAGE:
    sigmaos-dpkg-query [OPTIONS] <ACTION> [ARGS]

ACTIONS:
    -l, --list [GLOB...]        list packages (table)
    -W, --show [PKG...]         show fields (--showformat FMT)
    -s, --status PKG...         print control stanza(s)
    -S, --search PATTERN...     which package owns PATH
    -L, --listfiles PKG...      list files installed by PKG

OPTIONS:
    --admindir DIR   dpkg database dir (default /var/lib/dpkg)
    -f, --showformat FMT   field template for --show
    -h, --help       this help

Exit codes: 0 ok, 1 query found nothing / package missing, 2 usage.
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let mut admindir = PathBuf::from("/var/lib/dpkg");
    let mut format = String::new();
    let mut action = String::new();
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "--admindir" => {
                i += 1;
                admindir = args.get(i).map(PathBuf::from).unwrap_or(admindir);
            }
            s if s.starts_with("--admindir=") => {
                admindir = PathBuf::from(&s["--admindir=".len()..]);
            }
            "-f" | "--showformat" => {
                i += 1;
                format = args.get(i).cloned().unwrap_or_default();
            }
            s if s.starts_with("--showformat=") => {
                format = s["--showformat=".len()..].to_string();
            }
            "-l" | "--list" | "-W" | "--show" | "-s" | "--status" | "-S" | "--search" | "-L"
            | "--listfiles" => {
                if action.is_empty() {
                    action = a.clone();
                } else {
                    rest.push(a.clone());
                }
            }
            s if s.starts_with('-') => {
                eprintln!("sigmaos-dpkg-query: unknown option {s}");
                return ExitCode::from(2);
            }
            _ => rest.push(a.clone()),
        }
        i += 1;
    }
    let db = match q::DpkgDb::load(&admindir) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("sigmaos-dpkg-query: cannot read {admindir:?}: {e}");
            return ExitCode::from(2);
        }
    };
    match action.as_str() {
        "-l" | "--list" => {
            print!("{}", q::list_table(&db, &rest));
            ExitCode::SUCCESS
        }
        "-W" | "--show" => {
            if format.is_empty() {
                format = "${binary:Package}\t${binary:Version}\n".to_string();
            }
            let names = if rest.is_empty() {
                db.package_names().iter().map(|s| s.to_string()).collect()
            } else {
                rest.clone()
            };
            let mut missing = false;
            for n in &names {
                match db.stanza(n) {
                    Some(s) => print!("{}", q::expand_format(&format, s)),
                    None => {
                        eprintln!("sigmaos-dpkg-query: no packages found matching {n}");
                        missing = true;
                    }
                }
            }
            if missing {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        "-s" | "--status" => {
            if rest.is_empty() {
                eprintln!("sigmaos-dpkg-query: --status needs a package name");
                return ExitCode::from(2);
            }
            let (out, missing) = q::status_output(&db, &rest);
            print!("{out}");
            for m in &missing {
                eprintln!("dpkg-query: package '{m}' is not installed and no info is available");
            }
            if missing.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        "-S" | "--search" => {
            if rest.is_empty() {
                eprintln!("sigmaos-dpkg-query: --search needs a pattern");
                return ExitCode::from(2);
            }
            let mut rc = ExitCode::SUCCESS;
            for (pat, hits) in q::search(&db, &rest) {
                if hits.is_empty() {
                    eprintln!("sigmaos-dpkg-query: no path found matching pattern {pat}");
                    rc = ExitCode::FAILURE;
                } else {
                    for (pkg, path) in hits {
                        println!("{pkg}: {path}");
                    }
                }
            }
            rc
        }
        "-L" | "--listfiles" => {
            if rest.is_empty() {
                eprintln!("sigmaos-dpkg-query: --listfiles needs a package name");
                return ExitCode::from(2);
            }
            let mut rc = ExitCode::SUCCESS;
            for n in &rest {
                match q::listfiles_output(&db, n) {
                    Some(out) => print!("{out}"),
                    None => {
                        eprintln!("sigmaos-dpkg-query: package '{n}' is not installed");
                        rc = ExitCode::FAILURE;
                    }
                }
            }
            rc
        }
        _ => {
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
