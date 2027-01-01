# Repository Guidelines

## Project Structure & Module Organization

This Rust 2021 workspace builds USB recovery tools for Nest thermostats:

- `crates/unfr0zen-core`: firmware parsing, setup, and recovery logic.
- `crates/unfr0zen-host`: USB workflows, embedded assets, and host orchestration.
- Device-specific code sits in one module per device (`diamond3`, `j49`, `onyx`: the Thermostat E) in core and host, plus host's `diamond` (the gen 1's x-loader, which the OMAP flow sends in place of the j49's when the unit's app gadget or `--device` names a gen 1, and the kernel its initramfs runs on); `unfr0zen-host::device` identifies the unit on USB by its identity in any mode and the run dispatches to its device's flow; the gen 1 and gen 2 share their boot ROM's identity, and in that mode the OMAP flow reads the generation from the NAND's U-Boot environment (`nlmodel`) once the flasher runs.
- `crates/unfr0zen-apply`: the setup engine on the unit, a static ARMv7 binary running `unfr0zen-core::setup` on the mounted root volume. Each generation's setup bundle (`unfr0zen-core::bundle`: one tar of apply, nestlocal, overlays, the screen object and the hook scripts in `platform/diamond3/bundle/` or `platform/j49/bundle/`, each file's SHA-256 in its manifest; the gen 1 and gen 2 share one) carries it, and every generation's run boots an initramfs (`unfr0zen-core::initramfs`, `unfr0zen-host::initramfs`) that runs it on the unit; `unfr0zen-host::bundle` assembles the bundle from the app's assets, the `unfr0zen-bundle` tool packs it, and `utils/bundle/sign.sh` signs it for a release in a job of its own (`utils/bundle/release.pub` is the key units check updates against).
- `crates/unfr0zen-gui` and `crates/unfr0zen-cli`: the `unfr0zen` executable (egui window) and the terminal interface, a library it runs when given arguments on Linux and macOS; Windows has the window only.
- `crates/nestlocal`: device service implementing MQTT, Matter, and Zigbee; startup scripts live in `rootfs/`, the shared Lua helpers and theme API guide in `themes/`; distributable dials live in `unfr0zen/themes`. Its `src/` groups each protocol in `mqtt/`, `matter/` and `zigbee/`, shared controls in `thermostat/`, Nest service and buckets in `cloud/`, native UI and settings in `nlclient/`, OTA in `update/`, OS integration in `system/`, and hardware in `device/`, `radio/` and `sensor/`.
- `crates/nestlocal-theme`: the customizable home screen themes, the themes drawn in nlclient (in its GLES2 context, or on the CPU where nlclient draws there) by the library `platform/common/theme` preloads.
- `platform/`: what is built for and installed on the thermostat, by device:
  - `common/`: both generations. `nlclient/` (native settings screen, assets, binary discovery references, C tests), `radio/` (radio firmware, each radio's board, linker and OpenThread files in `em3581/` and `em357/`; OpenThread integration in `thread/`), `doom/` (doomgeneric submodule plus its platform layer), `wakefilter/` (the library preloaded into nlsleepd that adds nestlocal's Wi-Fi wake patterns to its own), `theme/` (the library preloaded into nlclient that draws customizable home screen themes).
  - `common/imx6/`, `common/uboot/`, and `common/zbwake/`: shared i.MX6 initramfs, logo and build-record tools and the recovery U-Boots' NAND tests, and radio wake module. Each board supplies its own wake-module configuration and release list.
  - `diamond3/`: the gen 3. The setup keeps unfr0zen's programs and data off the root volume of every generation, on the scratch volume under `/media/scratch/.unfr0zen` (`unfr0zen-core::common::scratch`), and moves those an older setup left on root; `bundle/`'s hooks mount it in the initramfs. `bootstrap/` (ROM stage and boot wrapper), `uboot/` (recovery U-Boot submodule, patches and build scripts), `zbwake/` (board configuration and release list).
  - `onyx/`: the Thermostat E's display setup, U-Boot configuration and wake-module board configuration.
  - `diamond/`: the gen 1. Its x-loader build: Nest's diamond-usb-loader, made to serve USB when its boot list runs out.
  - `j49/`: the gen 2, and the gen 1's kernel. x-loader build and bare-metal NAND flasher, loaded through x-loader's USB loader with the kernels and the initramfs, which the flasher boots (`unfr0zen-core::j49::boot`); the USB-serial kernels (`kernel.sh`, the gen 1's with `diamond`), the initramfs's musl busybox and `initramfs-init`, `bundle/`'s hooks, `zbwake/` module, and dropbear for `--ssh`. A NAND image (`run_image`) is still set up on the host, its root slot alone.
- `utils/`: `build-firmware.sh` builds all of `platform/` into `build/`; `make_macos_app.sh` and `install_linux.sh` package the app. `ci/` holds the build image's Dockerfile, the Matter test image's (`ci/matter/`) and the CircleCI config that publishes them, run only when one changes; `matter/` runs connectedhomeip's Matter certification tests against nestlocal serving a test unit (`certify.py`).
- `docs/`: the website, unfr0zen.com: plain HTML served by GitHub Pages from `docs/` on `main`.
- `assets/`: app icons, the Linux `.desktop` entry, and the README's app screenshot, routes figure and overview diagram (light and dark).
- `integrations/`: files users install on their side: Home Assistant blueprints (`home-assistant/`) and the Zigbee2MQTT converter (`zigbee2mqtt/`).
- `.circleci/`: `config.yml` is the setup workflow, choosing the configs to merge by the paths a push changed and the jobs to run by what the cache holds (`utils/ci/configs.py` holds the tables, each job's inputs among them, and validates every selection); `common.yml` the executors and module commands they share; `release.yml` the release workflow; `lint.yml` the formatters and linters, run for any change. Each subsystem has a `.circleci/config.yml` of its own with its jobs: `platform/diamond3` (recovery), `platform/common/zbwake`, `platform/j49`, `platform/diamond`, `platform/common/radio`, `platform/common/doom`, `platform/common/nlclient` and `crates/nestlocal` each define a module's; `utils/ci` holds the images' workflow, run when their files change, and `crates` the app's, run when anything built changes: every module, the tests, the Matter certification tests and the app for one target of each operating system.

Generated outputs belong in ignored `build/`, `target/`, `dist/`, or `.work/` directories.

User documentation for integrations and options (app and CLI) is the website's `docs/integrations/index.html`; update it when an option, its app label, or integration behavior changes. The website's `docs/protocols/index.html` documents nestlocal's MQTT topics, commands and state, Zigbee endpoints and clusters, and Matter endpoints for third-party integrations; update it when any of them changes.

## Build, Test, and Development Commands

Run commands from the repository root:

```sh
git submodule update --init
utils/build-firmware.sh
cargo build --release -p unfr0zen-gui
cargo run -p unfr0zen-gui -- --help
cargo test --workspace --locked
sh utils/make_macos_app.sh
```

The firmware build supplies assets embedded by the host crates; cargo runs it when `build/` lacks them, except on Windows and in CI. Run it yourself after changing firmware sources. macOS uses Docker for firmware compilation. See `BUILDING.md` for platform dependencies. The packaging command produces `dist/unfr0zen.app`.

## Coding Style & Naming Conventions

Every language has a formatter and a linter, run by pre-commit (`.pre-commit-config.yaml`, each tool's configuration at the root) and by CI on every push; before committing run `pre-commit run --all-files`, or `pre-commit install` to run them on each commit. Match surrounding style and use four-space indentation in Rust. Use `snake_case` for functions/modules, `PascalCase` for types, and `SCREAMING_SNAKE_CASE` for constants. Keep changes focused; avoid unrelated formatting or refactoring. Comments explain current behavior and lasting constraints, not debugging history.

## Testing Guidelines

Rust tests use `#[test]` and integration tests under `crates/unfr0zen-core/tests/`. Name tests after observable behavior. CI also runs:

```sh
clang -std=c11 -Wall -Wextra -Werror platform/common/nlclient/tests/custom_flow_test.c -o /tmp/custom-flow-test
/tmp/custom-flow-test
python3 -m pytest platform/common/radio/tests
cargo clippy --workspace --locked --all-targets -- -D warnings
```

For binary patch changes, follow `platform/common/nlclient/tests/README.md`; strict patch tests require private firmware samples. Report hardware verification separately from host tests. No numeric coverage threshold is specified.

## Commits and PR titles

```text
subsys: lowercase imperative summary
```

Everything after the colon is **lowercase**. The subject fits in 72 columns, no trailing period. The subsystem prefix matches the area the change touches — check `git log --format=%s -20 -- <path>` for precedent. Common prefixes:

| Prefix       | Area                                                           |
| ------------ | -------------------------------------------------------------- |
| `app:`       | the unfr0zen application (GUI, CLI, self-update, host library) |
| `nestlocal:` | the on-device service; nest deeper with `nestlocal: thread:`   |
| `client-ng:` | the thermostat UI submodule                                    |
| `ci:`        | CircleCI configs and build infrastructure                      |
| `radio:`     | radio firmware and Thread/Zigbee protocol                      |
| `j49:`       | gen 2 device-specific code                                     |
| `platform:`  | build scripts, bootstrap, x-loader, kernel modules             |
| `docs:`      | documentation only                                             |

Never `WIP`, `fix`, or bare verbs without a subsystem prefix.

Body is optional — omit it for self-explanatory changes. When present, wrap at 72 columns, at most three lines: why the change is needed and any non-obvious choice.

- One logical change per commit, and every commit builds and passes its tests on its own. Fold review fixes into the commit that owns the lines instead of adding fixup commits; without an interactive terminal: `git commit --fixup=<sha>`, then `GIT_SEQUENCE_EDITOR=true GIT_EDITOR=true git rebase -i --autosquash origin/main`.
- Update a branch with `git rebase origin/main`, never by merging `main` into it.
- Stage explicit paths (`git add <file>`) rather than `git add -A` or `commit -a`, which pick up stray files. Before pushing, review `git show --stat origin/main..HEAD`.
- Before opening a pull request, run `cargo test --workspace --locked`, `cargo clippy --workspace --locked --all-targets -- -D warnings` and `pre-commit run --all-files` yourself, and open it only when all three pass. Never open one to let CI find a failure: every CI run costs money. Do not tick a pull request checklist box for a command you did not run.
- Branches: `feature/<short-name>` for features, `bugfix/<short-name>` for fixes.

## Pull requests

- A PR is one self-contained change. PRs are squash-merged: the PR title becomes the commit subject on `main` (with `(#N)` appended after a space), so it must follow the `subsys: lowercase summary` format above.
- PR body is short — one or two sentences describing the change. No padding.
- CI (`.circleci/`) runs the app's workflow for a PR changing anything built and for a push to `main`: it builds each module of the firmware, the app for `linux-x86_64`, `windows-x86_64` and `macos`, and the tests above. A job runs only when its inputs changed since it last passed (the build image, its sources, the modules it takes: `MODULES`, `CHECK` and `APP_CHECK` in `utils/ci/configs.py`, to update when a job reads a new path), and otherwise reports success at once; a release runs every job, and a pipeline started with the parameter `force` (job names, or `all`) runs those and everything taking them whatever the cache holds. A PR merges only when it is green: GitHub requires the job `ci` alone, which follows nestlocal, the tests and the apps in the app workflow and otherwise runs on its own. A `vX.Y.Z` tag on `main` runs the release workflow, building the app for every target and publishing them as a GitHub release. After editing any config, run `utils/ci/configs.py validate`.
- A fork's PR runs the same checks on GitHub Actions (`.github/workflows/fork.yml`), but for `apply-reference`, without secrets; GitHub holds a newcomer's run until a member approves it. CircleCI's `ci` says nothing of it: merge it on a green `fork` run. Change a check in both places.
- Never describe an undisclosed vulnerability in a public issue, PR or commit.

## Security & Device Configuration

Do not commit firmware dumps, credentials, pairing keys, or private device logs. Preserve saved network credentials during device testing. Thread and Zigbee require exclusive ownership of the onboard radio; document the final device configuration after hardware tests.
