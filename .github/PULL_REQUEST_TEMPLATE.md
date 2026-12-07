## Summary

<!-- What does this change do, and why? -->

## Scope (affected area)

<!-- Tick every area this change touches. Used as the Conventional Commits scope. -->

- [ ] `core` — shared kernel (contracts, inference, fusion, storage, media)
- [ ] `portable` — portable / edge edition
- [ ] `platform` — platform / center edition
- [ ] `docs` — documentation only
- [ ] `ci` — CI, tooling, licensing/SBOM, benchmarks

## Contract impact

- [ ] No contract change
- [ ] Contract change — specify which: result envelope / model contract / pipeline-recipe / fusion policy / port interfaces / event schema / configuration

## Verification

<!-- How was this verified? Commands run, tests added, manual checks. -->

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] Frontend `npm run build` (if frontend touched)
- [ ] `scripts/test_rgbir_case.ps1` (if fusion / tracking / media pipeline touched)

## Checklist

- [ ] Commit messages follow Conventional Commits (`type(scope): subject`, scope ∈ `core` / `portable` / `platform`)
- [ ] No new `unwrap()` / `expect()` outside tests
- [ ] No errors swallowed with `let _ =`
- [ ] SQL changes are in `fg-store` only
- [ ] Comments explain *why*, in English
- [ ] No secrets, tokens, credentials or model weights committed
