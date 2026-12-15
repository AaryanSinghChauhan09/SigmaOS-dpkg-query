//! sigmaos-dpkg-query — dpkg-query(1)-compatible database queries.

#![forbid(unsafe_code)]

use sigmaos_dpkg_query as q;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

const PROG: &str = "dpkg-query";

fn badusage(msg: &str) -> ExitCode {
    eprintln!("{PROG}: error: {msg}");
    eprintln!();
    eprintln!("Use --help for help about querying packages.");
    ExitCode::from(2)
}

fn ohshit(msg: &str) -> ExitCode {
    eprintln!("{PROG}: error: {msg}");
    ExitCode::from(2)
}

fn notice(msg: &str) {
    eprintln!("{PROG}: {msg}");
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    ListFiles,
    Status,
    PrintAvail,
    List,
    Search,
    Show,
    ControlPath,
    ControlList,
    ControlShow,
    Help,
    Version,
}

impl Action {
    fn short(self) -> Option<char> {
        Some(match self {
            Action::ListFiles => 'L',
            Action::Status => 's',
            Action::PrintAvail => 'p',
            Action::List => 'l',
            Action::Search => 'S',
            Action::Show => 'W',
            Action::ControlPath => 'c',
            Action::ControlList | Action::ControlShow | Action::Version => return None,
            Action::Help => '?',
        })
    }
    fn long(self) -> &'static str {
        match self {
            Action::ListFiles => "listfiles",
            Action::Status => "status",
            Action::PrintAvail => "print-avail",
            Action::List => "list",
            Action::Search => "search",
            Action::Show => "show",
            Action::ControlPath => "control-path",
            Action::ControlList => "control-list",
            Action::ControlShow => "control-show",
            Action::Help => "help",
            Action::Version => "version",
        }
    }
    /// `-%c (--%s)` or `--%s` for long-only actions.
    fn display(self) -> String {
        match self.short() {
            Some(c) => format!("-{c} (--{})", self.long()),
            None => format!("--{}", self.long()),
        }
    }
    /// The `--%s` name used in badusage messages (cipaction->olong).
    fn olong(self) -> &'static str {
        self.long()
    }
}

struct Opts {
    admindir: Option<PathBuf>,
    root: Option<PathBuf>,
    loadavail: bool,
    showformat: Option<String>,
    action: Option<Action>,
    action_args: Vec<String>,
}

/// `dpkg_options_parse`: options may precede the action and may follow it
/// until the first non-option argument; the rest are action arguments.
fn parse_args(args: &[String]) -> Result<Opts, ExitCode> {
    let mut o = Opts {
        admindir: None,
        root: None,
        loadavail: false,
        showformat: None,
        action: None,
        action_args: Vec::new(),
    };
    let mut i = 0usize;
    let mut opts_done = false;
    while i < args.len() {
        let arg = &args[i];
        if opts_done {
            o.action_args.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            opts_done = true;
            i += 1;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            if long.is_empty() {
                opts_done = true;
                i += 1;
                continue;
            }
            let (name, inline_val) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (long, None),
            };
            // Long options.
            let take_value = |i: &mut usize, inline: Option<String>| -> Result<String, ExitCode> {
                if let Some(v) = inline {
                    return Ok(v);
                }
                *i += 1;
                match args.get(*i) {
                    Some(v) => Ok(v.clone()),
                    None => Err(badusage(&format!("--{name} option takes a value"))),
                }
            };
            match name {
                "admindir" => {
                    o.admindir = Some(PathBuf::from(take_value(&mut i, inline_val)?));
                }
                "root" => {
                    o.root = Some(PathBuf::from(take_value(&mut i, inline_val)?));
                }
                "load-avail" => {
                    if inline_val.is_some() {
                        return Err(badusage("option '--load-avail' doesn't allow a value"));
                    }
                    o.loadavail = true;
                }
                "no-pager" => {
                    if inline_val.is_some() {
                        return Err(badusage("option '--no-pager' doesn't allow a value"));
                    }
                }
                "showformat" => {
                    o.showformat = Some(take_value(&mut i, inline_val)?);
                }
                _ => {
                    // Long action names.
                    let act = match name {
                        "listfiles" => Action::ListFiles,
                        "status" => Action::Status,
                        "print-avail" => Action::PrintAvail,
                        "list" => Action::List,
                        "search" => Action::Search,
                        "show" => Action::Show,
                        "control-path" => Action::ControlPath,
                        "control-list" => Action::ControlList,
                        "control-show" => Action::ControlShow,
                        "help" => Action::Help,
                        "version" => Action::Version,
                        _ => {
                            return Err(badusage(&format!("unknown option --{name}")));
                        }
                    };
                    if act == Action::Help {
                        o.action = Some(act);
                    } else if let Some(prev) = o.action {
                        if prev != Action::Help {
                            return Err(badusage(&format!(
                                "conflicting actions {} and {}",
                                act.display(),
                                prev.display()
                            )));
                        }
                        o.action = Some(act);
                    } else {
                        o.action = Some(act);
                    }
                }
            }
            i += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            // Short option bundle.
            let chars: Vec<char> = arg[1..].chars().collect();
            let mut j = 0usize;
            while j < chars.len() {
                let c = chars[j];
                match c {
                    'L' | 's' | 'p' | 'l' | 'S' | 'W' | 'c' | '?' => {
                        let act = match c {
                            'L' => Action::ListFiles,
                            's' => Action::Status,
                            'p' => Action::PrintAvail,
                            'l' => Action::List,
                            'S' => Action::Search,
                            'W' => Action::Show,
                            'c' => Action::ControlPath,
                            '?' => Action::Help,
                            _ => unreachable!(),
                        };
                        if let Some(prev) = o.action {
                            if prev != Action::Help {
                                return Err(badusage(&format!(
                                    "conflicting actions {} and {}",
                                    act.display(),
                                    prev.display()
                                )));
                            }
                        }
                        o.action = Some(act);
                        j += 1;
                    }
                    'f' => {
                        // Rest of bundle is the value, else next argv.
                        let rest: String = chars[j + 1..].iter().collect();
                        if !rest.is_empty() {
                            o.showformat = Some(rest);
                            j = chars.len();
                        } else {
                            i += 1;
                            match args.get(i) {
                                Some(v) => {
                                    o.showformat = Some(v.clone());
                                    j = chars.len();
                                }
                                None => {
                                    return Err(badusage("-f option takes a value"));
                                }
                            }
                        }
                    }
                    _ => {
                        return Err(badusage(&format!("unknown option -{c}")));
                    }
                }
            }
            i += 1;
            continue;
        }
        // First non-option argument ends option parsing.
        opts_done = true;
        o.action_args.push(arg.clone());
        i += 1;
    }
    Ok(o)
}

fn usage() -> &'static str {
    concat!(
        "Usage: dpkg-query [<option>…] <command>\n",
        "\n",
        "Commands:\n",
        "  -s, --status [<package>…]        Display package status details.\n",
        "  -p, --print-avail [<package>…]   Display available version details.\n",
        "  -L, --listfiles <package>…       List files 'owned' by package(s).\n",
        "  -l, --list [<pattern>…]          List packages concisely.\n",
        "  -W, --show [<pattern>…]          Show information on package(s).\n",
        "  -S, --search <pattern>…          Find package(s) owning file(s).\n",
        "      --control-list <package>     Print the package control file list.\n",
        "      --control-show <package> <file>\n",
        "                                   Show the package control file.\n",
        "  -c, --control-path <package> [<file>]\n",
        "                                   Print path for package control file.\n",
        "\n",
        "  -?, --help                       Show this help message.\n",
        "      --version                    Show the version.\n",
        "\n",
        "Options:\n",
        "  --admindir=<directory>           Use <directory> instead of /var/lib/dpkg.\n",
        "  --root=<directory>               Use <directory> instead of /.\n",
        "  --load-avail                     Use available file on --show and --list.\n",
        "  --no-pager                       Disables the use of any pager.\n",
        "  -f|--showformat=<format>         Use alternative format for --show.\n",
        "\n",
        "Format syntax:\n",
        "  A format is a string that will be output for each package. The format\n",
        "  can include the standard escape sequences \\n (newline), \\r (carriage\n",
        "  return) or \\\\ (plain backslash). Package information can be included\n",
        "  by inserting variable references to package fields using the ${var[;width]}\n",
        "  syntax. Fields will be right-aligned unless the width is negative in which\n",
        "  case left alignment will be used.\n",
    )
}

fn version() {
    println!(
        "SigmaOS dpkg-query package management program query tool version 0.1.0 ({}).",
        q::native_arch_pub()
    );
    println!(
        "This is free software; see the GNU General Public License version 2 or\n\
later for copying conditions. There is NO warranty."
    );
}

/// Singleton resolution shared by -s/-L/-p/-c/--control-*.
fn resolve_all(
    db: &q::DpkgDb,
    args: &[String],
    action: Action,
) -> Result<Vec<q::Resolved>, ExitCode> {
    let mut out = Vec::new();
    for a in args {
        out.push(resolve_one(db, a, action)?);
    }
    Ok(out)
}

/// `dpkg_options_parse_pkgname`: resolve one arg, mapping spec errors to
/// badusage and everything else to ohshit.
fn resolve_one(db: &q::DpkgDb, arg: &str, action: Action) -> Result<q::Resolved, ExitCode> {
    match db.resolve_singleton(arg, action.olong()) {
        Ok(r) => Ok(r),
        Err(e) => {
            if e.starts_with("illegal ") {
                let mut end = arg.len().min(250);
                while !arg.is_char_boundary(end) {
                    end -= 1;
                }
                return Err(badusage(&format!(
                    "--{} needs a valid package name but '{}' is not: {}",
                    action.olong(),
                    &arg[..end],
                    e
                )));
            }
            Err(ohshit(&e))
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(o) => o,
        Err(rc) => return rc,
    };
    let Some(action) = opts.action else {
        return badusage("need an action option");
    };
    if action == Action::Help {
        print!("{}", usage());
        return ExitCode::SUCCESS;
    }
    if action == Action::Version {
        version();
        return ExitCode::SUCCESS;
    }

    let admindir = match (&opts.admindir, &opts.root) {
        (Some(d), _) => d.clone(),
        (None, Some(r)) => r.join("var/lib/dpkg"),
        (None, None) => PathBuf::from("/var/lib/dpkg"),
    };
    let loadavail = opts.loadavail || action == Action::PrintAvail;
    let mut db = match q::DpkgDb::load_with(&admindir, loadavail) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("{PROG}: error: {e}");
            return ExitCode::from(2);
        }
    };
    let argv = &opts.action_args;

    match action {
        Action::Status => {
            if argv.is_empty() {
                // writedb_stanzas(status): all informative installed bins.
                let order = db.sorted_instances_pub();
                for (sname, pidx) in order {
                    let set = &db.sets[&sname];
                    let pkg = &set.pkgs[pidx];
                    if q::pkg_is_informative_pub(pkg, &pkg.installed) {
                        print!("{}", q::render_stanza(set, pkg));
                        println!();
                    }
                }
                let _ = std::io::stdout().flush();
                return ExitCode::SUCCESS;
            }
            let mut misses = 0usize;
            for (i, a) in argv.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                let res = match resolve_one(&db, a, action) {
                    Ok(r) => r,
                    Err(rc) => return rc,
                };
                if res.blank {
                    notice(&format!(
                        "package '{}' is not installed and no information is available",
                        res.display
                    ));
                    misses += 1;
                    continue;
                }
                let set = &db.sets[&res.set_name];
                let pkg = &set.pkgs[res.pidx];
                // Real blank-check applies to real not-installed pkgs too.
                let blankish = pkg.status == q::Status::NotInstalled
                    && pkg.priority == q::Priority::Unknown
                    && pkg.section.is_none()
                    && pkg.archives.is_empty()
                    && pkg.want == q::Want::Unknown
                    && !q::pkg_is_informative_pub(pkg, &pkg.installed);
                if blankish {
                    notice(&format!(
                        "package '{}' is not installed and no information is available",
                        res.display
                    ));
                    misses += 1;
                } else {
                    print!("{}", q::render_stanza(set, pkg));
                }
            }
            if misses > 0 {
                eprintln!("Use dpkg --info (= dpkg-deb --info) to examine archive files.");
            }
            if misses > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Action::PrintAvail => {
            if argv.is_empty() {
                let order = db.sorted_instances_pub();
                for (sname, pidx) in order {
                    let set = &db.sets[&sname];
                    let pkg = &set.pkgs[pidx];
                    if q::pkg_is_informative_pub(pkg, &pkg.available) {
                        print!("{}", q::render_stanza_avail(set, pkg));
                        println!();
                    }
                }
                return ExitCode::SUCCESS;
            }
            let mut misses = 0usize;
            for (i, a) in argv.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                let res = match resolve_one(&db, a, action) {
                    Ok(r) => r,
                    Err(rc) => return rc,
                };
                let found = !res.blank
                    && db.sets.get(&res.set_name).is_some_and(|set| {
                        res.pidx < set.pkgs.len()
                            && q::pkg_is_informative_pub(
                                &set.pkgs[res.pidx],
                                &set.pkgs[res.pidx].available,
                            )
                    });
                if !found {
                    let disp = if res.blank {
                        res.display.clone()
                    } else {
                        // pkgbin_name(available, nonambig)
                        db.sets.get(&res.set_name).map_or_else(
                            || res.display.clone(),
                            |set| {
                                q::pkg_display_name_pub(
                                    &res.set_name,
                                    &set.pkgs[res.pidx].available,
                                    &db.native,
                                )
                            },
                        )
                    };
                    notice(&format!("package '{disp}' is not available"));
                    misses += 1;
                    continue;
                }
                let set = &db.sets[&res.set_name];
                print!("{}", q::render_stanza_avail(set, &set.pkgs[res.pidx]));
            }
            if misses > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Action::ListFiles => {
            if argv.is_empty() {
                return badusage("--listfiles needs at least one package name argument");
            }
            let mut misses = Vec::new();
            for (i, a) in argv.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                let res = match resolve_one(&db, a, action) {
                    Ok(r) => r,
                    Err(rc) => return rc,
                };
                match q::listfiles_pkg(&mut db, &res) {
                    Ok((chunk, miss)) => {
                        print!("{chunk}");
                        if let Some(m) = miss {
                            misses.push(m);
                        }
                    }
                    Err(e) => return ohshit(&e),
                }
            }
            let _ = std::io::stdout().flush();
            for m in &misses {
                notice(&format!("package '{m}' is not installed"));
            }
            if !misses.is_empty() {
                eprintln!(
                    "Use dpkg --contents (= dpkg-deb --contents) to list archive files contents."
                );
            }
            if misses.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Action::List | Action::Show => {
            let is_show = action == Action::Show;
            if is_show {
                let fmt = opts
                    .showformat
                    .clone()
                    .unwrap_or_else(|| "${binary:Package}\\t${Version}\\n".to_string());
                let nodes = match q::parse_showformat(&fmt) {
                    Ok(n) => n,
                    Err(e) => {
                        notice(&format!("error in show format: {e}"));
                        return ExitCode::from(2);
                    }
                };
                // db:Files needs the fsys database: no-arg dumps use
                // ensure_allinstfiles_available_quiet (phys-offset order);
                // patterned -W loads per-package in sorted order.
                if q::format_needs_db_fsys_pub(&nodes) {
                    let r = if argv.is_empty() {
                        db.ensure_all_files_pub()
                    } else {
                        db.ensure_files_sorted_pub()
                    };
                    if let Err(e) = r {
                        return ohshit(&e);
                    }
                }
                if argv.is_empty() {
                    let order = db.sorted_instances_pub();
                    for (sname, pidx) in order {
                        let set = &db.sets[&sname];
                        let pkg = &set.pkgs[pidx];
                        if pkg.status == q::Status::NotInstalled {
                            continue;
                        }
                        print!("{}", q::format_package(&db, &nodes, set, pkg, true));
                    }
                    return ExitCode::SUCCESS;
                }
                let (rows, found) = db.match_patterns_pub(
                    &argv
                        .iter()
                        .map(|p| q::PkgSpec::parse(p))
                        .collect::<Vec<_>>(),
                );
                for (set, pkg) in &rows {
                    print!("{}", q::format_package(&db, &nodes, set, pkg, true));
                }
                let mut misses = 0usize;
                for (i, f) in found.iter().enumerate() {
                    if *f == 0 {
                        notice(&format!("no packages found matching {}", argv[i]));
                        misses += 1;
                    }
                }
                return if misses > 0 {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                };
            }
            // -l
            let (out, found) = q::list_table_pub(&db, argv);
            print!("{out}");
            let mut misses = 0usize;
            for (i, f) in found.iter().enumerate() {
                if *f == 0 {
                    notice(&format!("no packages found matching {}", argv[i]));
                    misses += 1;
                }
            }
            if misses > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Action::Search => {
            if argv.is_empty() {
                return badusage("--search needs at least one file name pattern argument");
            }
            let (out, misses) = match q::search_output(&mut db, argv) {
                Ok(v) => v,
                Err(e) => return ohshit(&e),
            };
            print!("{out}");
            for m in &misses {
                notice(&format!("no path found matching pattern {m}"));
            }
            if misses.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Action::ControlPath => {
            if argv.is_empty() {
                return badusage("--control-path needs at least one package name argument");
            }
            if argv.len() > 2 {
                return badusage("--control-path takes at most two arguments");
            }
            let filetype = argv.get(1);
            if let Some(ft) = filetype {
                if let Some(c) = ft.chars().find(|c| *c == '/' || *c == '.') {
                    return badusage(&format!("control file contains {c}"));
                }
            }
            let resolved = match resolve_all(&db, &argv[..1], action) {
                Ok(r) => r,
                Err(rc) => return rc,
            };
            let res = &resolved[0];
            let notinst = res.blank
                || db.sets.get(&res.set_name).is_some_and(|set| {
                    res.pidx < set.pkgs.len()
                        && set.pkgs[res.pidx].status == q::Status::NotInstalled
                });
            if notinst {
                return ohshit(&format!("package '{}' is not installed", res.display));
            }
            match filetype {
                Some(ft) => {
                    let path = db.infodb_file_named_pub(res, ft);
                    if let Ok(md) = std::fs::metadata(&path) {
                        if md.is_file() {
                            println!("{}", path.display());
                        }
                    }
                }
                None => {
                    for (path, ft) in db.control_files_pub(res) {
                        if std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
                            println!("{}", path.display());
                        }
                        let _ = ft;
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Action::ControlList => {
            if argv.len() != 1 {
                return badusage("--control-list takes one package name argument");
            }
            let resolved = match resolve_all(&db, argv, action) {
                Ok(r) => r,
                Err(rc) => return rc,
            };
            let res = &resolved[0];
            let notinst = res.blank
                || db.sets.get(&res.set_name).is_some_and(|set| {
                    res.pidx < set.pkgs.len()
                        && set.pkgs[res.pidx].status == q::Status::NotInstalled
                });
            if notinst {
                return ohshit(&format!("package '{}' is not installed", res.display));
            }
            for (_, ft) in db.control_files_pub(res) {
                println!("{ft}");
            }
            ExitCode::SUCCESS
        }
        Action::ControlShow => {
            if argv.len() != 2 {
                return badusage("--control-show takes exactly two arguments");
            }
            let ft = &argv[1];
            if let Some(c) = ft.chars().find(|c| *c == '/' || *c == '.') {
                return badusage(&format!("control file contains {c}"));
            }
            let resolved = match resolve_all(&db, &argv[..1], action) {
                Ok(r) => r,
                Err(rc) => return rc,
            };
            let res = &resolved[0];
            let notinst = res.blank
                || db.sets.get(&res.set_name).is_some_and(|set| {
                    res.pidx < set.pkgs.len()
                        && set.pkgs[res.pidx].status == q::Status::NotInstalled
                });
            if notinst {
                return ohshit(&format!("package '{}' is not installed", res.display));
            }
            // has_file: lstat existence (any type).
            let path = db.infodb_file_named_pub(res, ft);
            if std::fs::symlink_metadata(&path).is_err() {
                return ohshit(&format!("control file '{ft}' does not exist"));
            }
            match std::fs::read(&path) {
                Ok(data) => {
                    let _ = std::io::stdout().write_all(&data);
                }
                Err(e) => {
                    return ohshit(&format!("failed to read '{}': {}", path.display(), e));
                }
            }
            ExitCode::SUCCESS
        }
        Action::Help | Action::Version => unreachable!(),
    }
}
