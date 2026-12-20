# Releasing

The maintainer's checklist for tagging a release (`v0.1.0` is the first). Dry run first: `scripts/release.sh 0.1.0` builds and checks everything and publishes nothing. The
tag-time edits below make the tree say "tagged" instead of "not tagged yet"; `scripts/release.sh VERSION --publish` refuses a CHANGELOG heading that still says
`unreleased` and a `[VERSION]` section that still has the "Not tagged yet" paragraph, and the doc tests accept either state but fail on a mix of the two.

Do these in one commit on a branch, merge it to `main` and push (the publish preflight requires HEAD to be contained in `origin/main`), then publish.

1. `CHANGELOG.md`: change the heading `## [0.1.0] - unreleased` to `## [0.1.0] - YYYY-MM-DD` and delete the "Not tagged yet: ..." sentence at the start of that section (it is the opening of the
   release notes). Reword "none exist yet" in the release-artifacts bullet; the test `release_and_chart_docs_are_pinned` still requires the words "Still unmet: published images" in the CHANGELOG, so keep that bullet's opening and reword only its tail (what remains unmet after the tag).
2. `docs/channel-adapter-guide.md` section 17. Keep the `**State today:` prefix (a test requires it) and rewrite only the rest of that paragraph: e.g. "**State today: `v0.1.0` is tagged.** ...". It must
   no longer contain "no release has been tagged", "is prepared:", "has not happened" or "Pin a commit with `rev = \"<sha>\"` until it does" (the tests forbid those once the heading is dated). Keep the
   "Moving from `rev =` to `tag =`" heading and the sentence "Replace `rev = \"<sha>\"` by `tag = \"v0.1.0\"` in every `kubeclaw-*` git dependency." (pinned). Make the examples ("Once `v0.1.0` is published,
   replace ...", the install routes that "exist only after the release is published") use `tag = "v0.1.0"`. The other pinned section-17 sentences ("One tag `vX.Y.Z` is the version of every published artifact ...",
   "Nothing is published to crates.io: consume a tag with ...") stay as they are.
3. `README.md`: the status line and the "Versioning" paragraph must lose "No release has been tagged yet" and "`0.1.0` is prepared (...); tagging it is the maintainer's act." (forbidden once tagged); keep the other pinned Versioning sentences (the "**Versioning.** One tag versions every published artifact: ..." opening and "how to move from `rev =` to `tag =` are in `docs/channel-adapter-guide.md` section 17."). Also reword the ecosystem paragraph ("no tag exists yet", "pin a commit").
   `docs/ECOSYSTEM.md`: reword "declares version `0.1.0` and no tag exists yet".
4. `docs/scenario-gaps.md`: the "Extension ecosystem (release tags, SDK)" row: drop "tag and publish v0.1.0" and "the maintainer's release act"; the user flips `partial` to `present`.
5. `docs/PROJECT-STATE.md`: risk 432 ("Nothing is published") and any status line that says the release is pending. The Extension SDK row's sentence "the maintainer runs `scripts/release.sh 0.1.0 --publish`" is pinned by `project_state_has_risks_429_to_433_and_the_sdk_entry` in `e2e/tests/docs_ecosystem.rs`: keep it (for example "after the maintainer runs ... the images are published") or change that needle in the same commit.
6. `docs/INSTALL.md` ("Install with Helm": "Nothing is published yet"), `charts/kubeclaw/README.md` ("Nothing is published yet"), `charts/kubeclaw/values.yaml` (the image comment "They exist only after
   the maintainer publishes a release") and `charts/kubeclaw/templates/NOTES.txt` (line 8, "They exist only after the maintainer publishes"; chart_test.sh compares the rendered NOTES, so rerun it): say the images are published at the tag (linux/amd64 only).
7. `e2e/tests/docs_ecosystem.rs` needs no edit for the date (it derives the state from the CHANGELOG heading); if you reword a pinned sentence, change the needle there. Other doc tests that pin the
   CHANGELOG look for the `## [Unreleased]` and `## [0.1.0]` headings only.
8. Verify: `scripts/ci.sh docs` and `(cd e2e && cargo test --test docs_ecosystem)` pass on the edited tree, then `scripts/release.sh 0.1.0` (dry run), then `RELEASE_FORGE_URL=https://<forge> scripts/release.sh 0.1.0 --publish` (the release step uses a Forgejo/Gitea-compatible `/api/v1` releases API; `RELEASE_REPO` defaults to `mrmagooey/kubeclaw`).
9. After the publish: `scripts/verify-consumer.sh --tag v0.1.0` from a network outside your own (it fetches proto and both SDK crates as git dependencies).

`scripts/check-packaging.sh` proves a git consumer of the three crates resolves at the checked-out commit (`git = "file://..."`, `rev` = HEAD); uncommitted changes are not seen by it.
