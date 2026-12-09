# Building unfr0zen

The first firmware build needs internet access: it downloads busybox, Nest's
kernel and x-loader sources, the Silicon Labs SDK and OpenThread at pinned
versions.

| Device             | How it is set up                                                                                                                                              |
| ------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `diamond3` (gen 3) | Recovery U-Boot over the ROM's serial download, then the slot's own kernel with an initramfs sets up its UBIFS root.                                          |
| `j49` (gen 2)      | Nest's own x-loader over the ROM's USB boot loads a NAND flasher; the host appends the changes to the slot's JFFS2 root in its erased blocks.                 |
| `diamond` (gen 1)  | The j49's x-loader (Nest's USB loaders for the two differ only in the muxing of pins the loader does not use), the same OMAP USB/NAND flasher and JFFS2 path. |

## Dependencies

### macOS

```sh
xcode-select --install
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Plus Docker, any of:

- [Docker Desktop](https://docs.docker.com/desktop/setup/install/mac-install/)
- Colima: `brew install colima docker && colima start --memory 8`
- Podman: `brew install podman && podman machine init --memory 8192 && podman machine start`, then put a `docker` → `podman` symlink on your `PATH`

Give the Docker VM at least 8 GiB of memory. With 2 GiB the nestlocal build is killed.

### Linux

```sh
# Debian / Ubuntu
sudo apt install build-essential pkg-config git curl bc bison flex libssl-dev \
    gcc-arm-none-eabi binutils-arm-none-eabi libnewlib-arm-none-eabi \
    gcc-arm-linux-gnueabihf libc6-dev-armhf-cross \
    libstdc++-arm-none-eabi-dev cmake ninja-build python3-pil libudev-dev clang
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
# zig 0.16.0: unpack https://ziglang.org/download/ and put zig on your PATH

# Arch
sudo pacman -S --needed base-devel pkgconf git curl bc bison flex openssl \
    arm-none-eabi-gcc arm-none-eabi-binutils arm-none-eabi-newlib cmake ninja \
    python-pillow rustup zig clang
rustup default stable

# All distributions
cargo install --locked cargo-zigbuild@0.23.4
```

On Arch, install `arm-linux-gnueabihf-gcc` from the AUR for the theme library.
On x86-64, LuaJIT builds 32-bit host tools. Install `libc6-dev-i386` and the
matching `lib32gcc-*-dev` package on Debian or Ubuntu, or `lib32-glibc` and
`lib32-gcc-libs` on Arch.

Plus [Docker](https://docs.docker.com/engine/install/) for the 1st and 2nd
generations' x-loader and the 2nd generation's USB-serial kernel. Without
the x-loader the app cannot reach those boards.

### Windows

- [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/), workload **Desktop development with C++**
- [Rust](https://rustup.rs) (`rustup-init.exe`, default MSVC toolchain)
- [Git for Windows](https://git-scm.com/download/win)

The firmware can't be built on Windows: build it on macOS or Linux and copy
`build/` into the repository.

## Build

The app, which embeds `build/` (macOS / Linux). If `build/` lacks any of the
firmware, nestlocal or Doom, cargo runs `utils/build-firmware.sh` first, which
takes minutes with no output of its own; its step logs go to `.work/`:

```sh
git submodule update --init
cargo build --release -p unfr0zen-gui
```

To rebuild the firmware after changing its sources, run it yourself:

```sh
utils/build-firmware.sh
```

On Windows, and where `CI` is set, cargo does not run it: `build/` must already
be there.

To rebuild only the Thermostat E recovery image, run
`platform/onyx/uboot/build_uboot.sh`.

The executable is `target/release/unfr0zen` (`unfr0zen.exe` on Windows). On
Linux and macOS, run with arguments, it is the command-line tool.

The version is `UNFR0ZEN_BUILD_VERSION`, which CI and
`utils/make_macos_app.sh` set from `git describe --tag --always --dirty`, else
the package version: a development build, which does not update itself.

### Packaging

- macOS universal app bundle: `sh utils/make_macos_app.sh` → `dist/unfr0zen.app`
- Linux desktop entry and icon: `sh utils/install_linux.sh`
- The setup bundles: the gen 3's (`diamond3`), which the app sends the unit to
  set itself up, and the gen 1's and gen 2's (`j49`), from which it sets
  up the slot on the host; `diamond` packs the same for the gen 1 under its
  own name, the bundle of the gen 1's update package:

  ```sh
  cargo run -p unfr0zen-host --bin unfr0zen-bundle -- pack diamond3 VERSION unfr0zen-ota-diamond3-VERSION.tgz
  ```

  Its manifest lists every file's SHA-256, which unpacking checks. With
  `UNFR0ZEN_BUNDLE_KEY` set (a base64 Ed25519 seed) it is signed too; a release
  always is, with the key in the CircleCI context `bundle-signing` (tag
  pipelines only), whose public half is `utils/bundle/release.pub`. Units
  install only updates signed by it, unless the developer option "allow
  unsigned updates" was on when they were set up. `unfr0zen-bundle keygen KEY` makes a key (and prints
  its public half), `unfr0zen-bundle verify BUNDLE PUBLIC-KEY` checks a
  signed bundle.

- The update packages, one per device, which units install over MQTT, Matter
  and Zigbee: `python3 utils/bundle/package.py [--base URL] BUNDLE...` wraps
  each `unfr0zen-ota-<device>-<tag>.tgz` in `unfr0zen-<device>-<tag>.ota`
  and writes Zigbee2MQTT's index of them, `unfr0zen-zigbee-ota.json`; the
  packages carry their own URL, the release's asset, or under `--base`.
