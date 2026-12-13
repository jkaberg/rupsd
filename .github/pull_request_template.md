## Summary
- What changed and why?

## Linked issue
- Closes #

## Logs (required for driver, profile and shutdown changes, redacted)
- Include debug logs from a real UPS that show the behaviour before/after this change.
- Remove serial numbers, host names and anything else you do not want public.

## Test
- Describe how you tested it: the UPS model, the steps and the observed result.

## Validation
- [ ] New behaviour has tests; a new or changed profile comes with a dump under `fixtures/`.
- [ ] I attached relevant redacted logs.
- [ ] `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` and `python3 scripts/ci/checks.py all` pass.
