# droid-usage

- Run `scripts/dev-test.sh` after edits; commit, then run `scripts/pre-pr-test.sh` before push/PR; `scripts/full-test.sh` before merging to `main`.
- Change or remove existing tests, golden files, or lower `MIN_TEST_COUNT` only with user approval.
- Run an independent diff review (scoped to code/config, e.g. `--diff-filter=AM`) before handback or push (or disclose if unavailable).
