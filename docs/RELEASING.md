# Releasing

The maintainer's checklist for tagging a release (`v0.1.0` is the first). Dry run first: `scripts/release.sh 0.1.0` builds and checks everything and publishes nothing. The
tag-time edits below make the tree say "tagged" instead of "not tagged yet"; `scripts/release.sh VERSION --publish` refuses a CHANGELOG heading that still says
`unreleased` and a `[VERSION]` section that still has the "Not tagged yet" paragraph, and the doc tests accept either state but fail on a mix of the two.

Do these in one commit on a branch, merge it to `main` and push (the publish preflight requires HEAD to be contained in `origin/main`), then publish.

1. `CHANGELOG.md`: change the heading `## [0.1.0] - unreleased` to `## [0.1.0] - YYYY-MM-DD` and delete the "Not tagged yet: ..." sentence at the start of that section (it is the opening of the
   forgejo release notes). Reword "none exist yet" / "nothing is published until ..." statements in the section.
2. `docs/channel-adapter-guide.md` section 17: replace the "**State today: no release has been tagged.** ..." paragraph with a statement that `v0.1.0` is tagged, drop "Pin a commit with `rev`
   until it does", and make the examples (`rev = "<sha>"`, "Once `v0.1.0` is published, replace ...", the install routes that "exist only after the release is published") use `tag = "v0.1.0"`.
3. `README.md`: the status line ("No release has been tagged yet"), the ecosystem paragraph ("no tag exists yet", "no satellite ... pin a commit") and the "Versioning" paragraph.
4. `docs/scenario-gaps.md`: the "Extension ecosystem (release tags, SDK)" row: drop "tag and publish v0.1.0" and "the maintainer's release act"; the user flips `partial` to `present`.
5. `docs/PROJECT-STATE.md`: risk 432 ("Nothing is published") and any status line that says the release is pending.
6. `docs/INSTALL.md` ("Install with Helm": "Nothing is published yet"), `charts/kubeclaw/README.md` ("Nothing is published yet") and `charts/kubeclaw/values.yaml` (the image comment "They exist only after
   the maintainer publishes a release"): say the images are published at the tag (linux/amd64 only).
7. `e2e/tests/docs_ecosystem.rs` needs no edit for the date (it derives the state from the CHANGELOG heading); if you reword a pinned sentence, change the needle there. Other doc tests that pin the
   CHANGELOG look for the `## [Unreleased]` and `## [0.1.0]` headings only.
8. Verify: `scripts/ci.sh docs` and `(cd e2e && cargo test --test docs_ecosystem)` pass on the edited tree, then `scripts/release.sh 0.1.0` (dry run), then `scripts/release.sh 0.1.0 --publish`.
9. After the publish: `scripts/verify-consumer.sh --tag v0.1.0` from a network outside the forge's LAN (it fetches proto and both SDK crates as git dependencies).

`scripts/check-packaging.sh` proves a git consumer of the three crates resolves at the checked-out commit (`git = "file://..."`, `rev` = HEAD); uncommitted changes are not seen by it.
