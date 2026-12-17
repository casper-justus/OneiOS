# XnuPrelink pairing tests

The [pinned XnuPrelink revision](https://github.com/UniXNU/XnuPrelink/commit/9b950f2e104da77f494e8f2735c6f044f0e4db4d)
has two matcher fixtures, 23F84 and 24A446. With six tracked inputs per iOS
build, that previously gave eight entries in `kb.json` on a clean checkout.
[PR #315](https://github.com/akshaynexus/OneiOS/pull/315) pins the
[26C5035r supplement](https://github.com/UniXNU/XnuPrelink/commit/e1b222b7403073fbfd79fedbcbbb2632a313abbd)
separately. Run `scripts/setup/get-references.sh XnuPrelink` to fetch both.
The setup script checks the supplement's Git revision and fixture blob.
Only the missing 26C5035r file is taken from the supplement. Existing matcher
directories keep their priority.

The [phone tests](../../tools/oneios-tool/crates/oneios-phone/src/kb.rs)
stage the tracked 24A446 and 24B156 records in temporary directories with
synthetic matcher files. They check exact manifest entries, fallback
and duplicate handling, and errors for missing inputs. Packaging still
requires real XnuPrelink fixtures and uses the same selection rules.

```sh
cargo test --locked --offline --manifest-path tools/oneios-tool/Cargo.toml \
  -p oneios-phone --lib kb::tests -- --test-threads=8
```

All three tests passed on Linux with both pins, the engine alone and
`external/` hidden. The full phone library suite passed 204 tests with
four optional shell tests ignored. With freshly fetched references, the
rebuilt `oneios-tool app kb` staged nine files plus `kb.json` for each
build in temporary assets directories. Both passed `--check` and both
supplement copies matched the reviewed blob. No APK or phone test.
