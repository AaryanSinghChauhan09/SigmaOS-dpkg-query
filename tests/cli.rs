//! AAA integration tests for the sigmaos-dpkg-query CLI binary.

use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_sigmaos-dpkg-query"))
}

const STATUS: &str = "Package: bash\nEssential: yes\nStatus: install ok installed\nPriority: required\nSection: shells\nInstalled-Size: 1900\nMaintainer: Someone <s@x>\nArchitecture: amd64\nVersion: 5.2.21-2ubuntu4\nDescription: GNU Bourne Again SHell\n Bash is an sh-compatible command language interpreter.\nMulti-Arch: same\n\nPackage: oldpkg\nStatus: deinstall ok config-files\nPriority: optional\nSection: utils\nInstalled-Size: 10\nMaintainer: Old <o@x>\nArchitecture: amd64\nVersion: 1.0-1\nDescription: leftover config package\n";

fn sandbox() -> (tempfile::TempDir, std::path::PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let adm = d.path().join("dpkg");
    std::fs::create_dir_all(adm.join("info")).unwrap();
    std::fs::write(adm.join("status"), STATUS).unwrap();
    std::fs::write(
        adm.join("info/bash.list"),
        "/.\n/bin\n/bin/bash\n/usr/bin/bash\n",
    )
    .unwrap();
    std::fs::write(adm.join("info/oldpkg.list"), "/etc\n/etc/oldpkg.conf\n").unwrap();
    std::fs::write(
        adm.join("diversions"),
        "/bin\n/bin.usr-is-merged\nbase-files\n/etc/oldpkg.conf\n/etc/oldpkg.conf.distrib\noldpkg\n",
    )
    .unwrap();
    (d, adm)
}

#[test]
fn list_shows_aligned_table_with_status_abbrev() {
    // Arrange
    let (_t, adm) = sandbox();
    let a = adm.to_str().unwrap();

    // Act
    let out = bin().args(["--admindir", a, "-l"]).output().unwrap();

    // Assert
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Desired=Unknown/Install/Remove/Purge/Hold"));
    assert!(stdout.contains("ii  bash"));
    assert!(stdout.contains("rc  oldpkg"));
    assert!(stdout.contains("GNU Bourne Again SHell"));
}

#[test]
fn list_glob_filters_packages() {
    // Arrange
    let (_t, adm) = sandbox();
    let a = adm.to_str().unwrap();

    // Act
    let out = bin().args(["--admindir", a, "-l", "ba*"]).output().unwrap();

    // Assert
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("bash"));
    assert!(!stdout.contains("oldpkg"));
}

#[test]
fn show_default_and_showformat() {
    // Arrange
    let (_t, adm) = sandbox();
    let a = adm.to_str().unwrap();

    // Act: default format is name<TAB>version<newline>
    let out = bin()
        .args(["--admindir", a, "-W", "bash"])
        .output()
        .unwrap();

    // Assert
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("bash:amd64\t5.2.21-2ubuntu4\n"));

    // Act: custom --showformat with db fields and escapes
    let out = bin()
        .args([
            "--admindir",
            a,
            "-W",
            "--showformat",
            "${binary:Package} ${db:Status-Abbrev}\\n",
            "bash",
        ])
        .output()
        .unwrap();

    // Assert
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(stdout, "bash:amd64 ii \n");
}

#[test]
fn show_missing_package_fails() {
    // Arrange
    let (_t, adm) = sandbox();
    let a = adm.to_str().unwrap();

    // Act
    let out = bin()
        .args(["--admindir", a, "-W", "nosuchpkg"])
        .output()
        .unwrap();

    // Assert
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("no packages found matching nosuchpkg"));
}

#[test]
fn status_prints_stanza_and_missing_errors() {
    // Arrange
    let (_t, adm) = sandbox();
    let a = adm.to_str().unwrap();

    // Act
    let out = bin()
        .args(["--admindir", a, "-s", "bash"])
        .output()
        .unwrap();

    // Assert
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Package: bash\n"));
    assert!(stdout.contains("Version: 5.2.21-2ubuntu4\n"));

    // Act: unknown package → failure exit, dpkg-style stderr
    let out = bin()
        .args(["--admindir", a, "-s", "ghost"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("package 'ghost' is not installed"));
}

#[test]
fn search_finds_owning_package_and_misses() {
    // Arrange
    let (_t, adm) = sandbox();
    let a = adm.to_str().unwrap();

    // Act
    let out = bin()
        .args(["--admindir", a, "-S", "/bin/ba*"])
        .output()
        .unwrap();

    // Assert
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("bash:amd64: /bin/bash\n"));

    // Act: no match → exit 1
    let out = bin()
        .args(["--admindir", a, "-S", "/nonexistent"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn listfiles_shows_diversion_annotations() {
    // Arrange
    let (_t, adm) = sandbox();
    let a = adm.to_str().unwrap();

    // Act
    let out = bin()
        .args(["--admindir", a, "-L", "bash"])
        .output()
        .unwrap();

    // Assert
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("/bin\n"));
    assert!(stdout.contains("diverted by base-files to: /bin.usr-is-merged\n"));

    // Act: unknown package → exit 1
    let out = bin()
        .args(["--admindir", a, "-L", "ghost"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn missing_status_db_is_empty_not_error() {
    // Arrange
    let d = tempfile::tempdir().unwrap();
    let a = d.path().to_str().unwrap();

    // Act
    let out = bin().args(["--admindir", a, "-l"]).output().unwrap();

    // Assert: absent status file behaves like an empty database
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.is_empty());
}

#[test]
fn unreadable_status_db_is_error() {
    // Arrange
    let d = tempfile::tempdir().unwrap();
    let adm = d.path().join("dpkg");
    std::fs::create_dir_all(&adm).unwrap();
    let status = adm.join("status");
    std::fs::write(&status, STATUS).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&status, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    let a = adm.to_str().unwrap();

    // Act
    let out = bin().args(["--admindir", a, "-l"]).output().unwrap();

    // Assert
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("failed to open package info file"));
    assert!(stderr.contains("for reading: Permission denied"));
    assert!(!stderr.contains("os error"));
}

#[test]
fn unknown_action_prints_usage() {
    // Arrange
    let (_t, adm) = sandbox();
    let a = adm.to_str().unwrap();

    // Act
    let out = bin()
        .args(["--admindir", a, "frobnicate"])
        .output()
        .unwrap();

    // Assert
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("need an action option"));
}
