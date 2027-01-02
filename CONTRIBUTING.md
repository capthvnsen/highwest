# Working on HighWest

Found a bug, or missing something? [Open an issue](https://github.com/capthvnsen/highwest/issues/new). Issues are public: leave out customers' details and keys.

## Working on it

Every cargo step runs inside the pinned Rust build image, never on the host.

- `scripts/check.sh`: format, clippy, tests, the page scripts' tests, `cargo deny`, brand lock, contract hashes, release image.
- `scripts/release-check.sh`: the release proofs, benches, budgets and local architecture builds.
- `dev/smoke.sh`: runs HighWest locally behind the test-only sign-in at http://localhost:48480 (`KEEP=1` leaves it running).
- `BRAND.lock`: the sha256 of the logo, fonts and style sheet in `assets/`; `scripts/check.sh` fails if one changes without the lock being updated.
- Licence: AGPL-3.0-only; see `LICENSE`.

## The docs site

The pages are the Markdown files in `docs/`, and `bloody.json` holds the settings. With [Bloody](https://bloodydocs.com/) installed, `bloody dev` shows the site while you write, `bloody check` finds broken links, and `bloody build` writes it to `target/docs-site`.

## Cutting a release

Push a tag such as `v0.2.3`. `.github/workflows/release.yml` then runs `scripts/release-check.sh` on amd64 and arm64 machines, its five parts side by side; when all pass it publishes both images and one multi-arch index to this repository's container registry, and drafts a release holding the index digest; publish the draft by hand. Starting the workflow by hand checks and builds only, unless "publish" is ticked.
