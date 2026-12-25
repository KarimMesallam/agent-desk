# Contributing to agent-desk

Bug reports, focused pull requests, and platform test reports (macOS, Linux, WSL2, Termux) are welcome.

## Before you open a pull request

1. Keep changes scoped to one problem or feature.
2. Run the local checks before pushing:
   - Rust: `cargo fmt --manifest-path container/Cargo.toml --check && cargo clippy --manifest-path container/Cargo.toml --all-targets -- -D warnings && cargo test --locked --manifest-path container/Cargo.toml`
   - Python: `ruff check bin/desk bin/desk-mcp bin/desk-stop bin/desk-ask bin/desk-agy-hook skills/desk/scripts/handoff && python3 -m pytest -q tests`
3. Add or update a regression test for every behavioral change.
4. Keep personal paths, hostnames, API keys, and credentials out of commits and fixtures.

## Contributor License Agreement (CLA)

To keep the MIT core repository legally clean for downstream users and commercial offerings built on top of it, external contributors agree to the repository Contributor License Agreement (signed in one click on GitHub before a PR is merged). Your contribution remains licensed under MIT in this repository.

## Reporting security issues

Do not open a public issue for a vulnerability in pairing, shell staging, or credential handling. Use GitHub private vulnerability reporting on `KarimMesallam/agent-desk`.
