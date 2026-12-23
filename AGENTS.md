# AGENTS.md — SigmaOS-dpkg-query

## Build & Test

```sh
cargo build
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

## Rules

- No unsafe code (`#![forbid(unsafe_code)]`).
- No hardcoded secrets — env vars or secret manager only.
- GPL-3.0-or-later. SigmaOS identity only; no upstream project references.
- Single `main` branch; feature branches only for work needing tests.
- Tests follow AAA pattern.
- Component manifest: `COMPONENT.toml`. Interconnect: `tools-sigmaos.sh`.
- NO DEMO & NO STUB — real working code only.

## Component notes

- `dpkg-query(1)`-compatible read-only queries against a dpkg admindir:
  `-l/--list` aligned table with three-letter status abbreviations,
  `-W/--show` with `--showformat` field templates (`${binary:Package}`,
  `${source:Package}`, `${db:Status-*}`, `\n`/`\t` escapes, `Multi-Arch:
  same` arch qualification), `-s/--status` verbatim stanzas,
  `-S/--search` glob-aware pathname ownership, `-L/--listfiles` with
  `diverted by <pkg> to:` annotations.
- `--admindir` selects the database root (default `/var/lib/dpkg`).

## Repository Skill

- Read `.agents/skills/sigmaos-dpkg-query-maintenance/SKILL.md` before changing code, tests, manifests, or documentation.
- Also load `~/.agents/skills/sigmaos-universal-component-maintenance/SKILL.md` (universal rules for all SigmaOS repos).
- Also load `~/.agents/skills/sigmaos-engineering-principles-extended/SKILL.md` (domain-specific rules).
- Also load `.agents/skills/sigmaos-debian-mint-parity/SKILL.md`, `.agents/skills/sigmaos-testing-and-verification/SKILL.md`, and `.agents/skills/sigmaos-docs-wiki-and-security/SKILL.md`.
