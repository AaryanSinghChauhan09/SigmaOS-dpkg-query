# SigmaOS-dpkg-query

dpkg-query(1)-compatible package database query tool (-l/-W/-s/-S/-L)

**Status:** Implemented · stability `beta` · rust · GPL-3.0-or-later

## Component Contract

- **Provides:** `dpkg-query`, `sigmaos-dpkg-query`
- **Depends on:** none declared
- **Test evidence:** `cargo test (4 unit + 10 AAA); differential sweep 496/504 vs dpkg-query 1.22.6ubuntu6.6 — sole diffs are intentional --version branding`
- **Next milestone:** perl pkg-hash iteration-order edge cases in -S warnings; FIEMAP fallback on filesystems without extents

## Overview

> `dpkg-query(1)`-compatible package database query tool

Queries the dpkg package database (`/var/lib/dpkg/status` +
`/var/lib/dpkg/info`) with the familiar `dpkg-query` option surface:
listing, show, search, and file listing.

## Details

- **Kind:** binary + library (`sigmaos-dpkg-query`)
- **Language:** Rust
- **Maturity:** Implemented — `cargo test` (4 unit + 10 AAA);
  **differential sweep 496/504** vs `dpkg-query 1.22.6ubuntu6.6` — the sole
  diffs are intentional `--version` branding
- **License:** GPL-3.0-or-later

## Build & Test

```sh
cargo build --release
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

## Usage

```sh
sigmaos-dpkg-query -l [pattern]        # list packages
sigmaos-dpkg-query -W pkg...           # show package fields
sigmaos-dpkg-query -s pkg...           # status fields
sigmaos-dpkg-query -S pattern          # search owning package
sigmaos-dpkg-query -L pkg...           # list package files
sigmaos-dpkg-query --admindir DIR --root DIR --no-pager
sigmaos-dpkg-query --contents/--control-show/--control-path/--control-list
sigmaos-dpkg-query --print-avail/--load-avail
```

## What's next

Perl pkg-hash iteration-order edge cases in `-S` warnings; FIEMAP fallback
on filesystems without extents — see `COMPONENT.toml`.

## See Also

- [SigmaOS-dpkg-md5sums](https://github.com/AaryanSinghChauhan09/SigmaOS-dpkg-md5sums)
- [SigmaOS-dpkg-divert](https://github.com/AaryanSinghChauhan09/SigmaOS-dpkg-divert)

## Links

- [Repository](https://github.com/AaryanSinghChauhan09/SigmaOS-dpkg-query)
- [README](../README.md) · [AGENTS](../AGENTS.md) · [COMPONENT.toml](../COMPONENT.toml)
- [SigmaOS Fleet Registry](https://github.com/AaryanSinghChauhan09/SigmaOS)
- [SigmaOS Documentation](https://github.com/AaryanSinghChauhan09/SigmaOS/wiki)
