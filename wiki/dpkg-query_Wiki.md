# SigmaOS-dpkg-query Component Wiki

dpkg-query(1)-compatible package database query tool (-l/-W/-s/-S/-L)

## Overview

SigmaOS-dpkg-query is a SigmaOS component. **Language:** rust · **Tier:** 2 · **Stability:** beta

**Provides:** `dpkg-query` `sigmaos-dpkg-query`

**Depends on:** (none)

**License:** GPL-3.0-or-later · **Maturity:** Implemented

**Test evidence:** cargo test (4 unit + 10 AAA); differential sweep 496/504 vs dpkg-query 1.22.6ubuntu6.6 — sole diffs are intentional --version branding

## Engineering principles

SigmaOS components follow fleet-wide rules: single responsibility,
fail-fast errors, secure defaults, SOLID/GRASP, DRY/KISS/YAGNI,
AAA + FIRST testing, SigmaOS identity only, GPL-3.0-or-later, and
`#![forbid(unsafe_code)]` outside kernel/driver modules.

## Development & verification

Run the build/test/lint gates before committing:

```sh
cargo build
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

See `AGENTS.md` and `COMPONENT.toml` for the full contract and agent rules.

## Roadmap

**Next milestone:** perl pkg-hash iteration-order edge cases in -S warnings; FIEMAP fallback on filesystems without extents

## See Also

- [Home](Home.md)
- [SigmaOS connector](https://github.com/AaryanSinghChauhan09/SigmaOS) — fleet registry and hub

---

*This page summarizes registry metadata; implementation details are established from the component repository's source, CI, and release evidence.*
