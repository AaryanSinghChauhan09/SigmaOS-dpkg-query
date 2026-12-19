# SigmaOS-dpkg-query
SigmaOS component. License: GPL-3.0-or-later. Rolling release.
## Build
```sh
cargo build && cargo test
```
## Packaging

`scripts/build-deb.sh` builds the binary with cargo and packs it as
`sigmaos-dpkg-query_<ver>_<arch>.deb` via `dpkg-deb` for the SigmaOS Debian
overlay (`SigmaOS-pkgs-deb`, suite `trixie-sigmaos`). The binary
installs as `sigmaos-dpkg-query` in the crate bin name already, so it cannot collide with the Debian `dpkg-query` package.
`tests/build-deb.sh` verifies the package. Flags:
`--debug`, `--output=DIR`, `--version=VER` (default `0.1.0-1` from
`Cargo.toml`).

## See Also
- [SigmaOS](https://github.com/AaryanSinghChauhan09/SigmaOS)
