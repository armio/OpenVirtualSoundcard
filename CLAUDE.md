# Working on OpenVirtualSoundcard with Claude Code

How to build, test and contribute is in `CONTRIBUTING.md`; the protocol
reference is `docs/PROTOCOL.md`. Follow the clean-room rules there.

## Checks

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

CI also runs `cargo deny` and a macOS check. The macOS end-to-end test and
anything on real Dante equipment run on Mario's Mac, not in a cloud session.

## After a PR is open

- Fix what is small and clear: a failing check, a merge conflict, a review
  comment with an obvious fix. Escalate to Mario a protocol redesign, a
  change of defaults (latency, clocking), or more scope.
- Push at most 3 times for the same failing check or comment. If it still
  fails, stop and tell Mario what was tried.
- Never merge. Mario merges.
- The repository's house rules for looking after PRs are in
  `.claude/skills/steward/SKILL.md`.
