# Doom on the thermostat

Doom (the shareware episode) on every generation, in place of its UI: unfr0zen's
`--doom` installs it, and **Settings → Doom → Play** on the thermostat launches it.
Built from [doomgeneric](https://github.com/ozkl/doomgeneric)
(`platform/common/doom/doomgeneric`, a submodule) with this unit's platform layer,
`doomgeneric_nest.c`, as one static ARMv7 binary for both (`build.sh`, run by
`utils/build-firmware.sh` into `build/doom-armv7`).

On the unit:

- `/nestlabs/sbin/doom`, the game; `/usr/share/doom/doom1.wad`, the shareware
  WAD (fetched from Debian's `doom-wad-shareware` by the app's build and
  checked by SHA-256; never committed).
- `/nestlabs/share/images/G_unfr0zen_doom.png`, the title the UNFR0ZEN
  screen's Doom page shows: the WAD's `M_DOOM` at twice its size (246x120),
  made by the app's build.
- `/nestlabs/sbin/unfr0zen-doom` (`crates/nestlocal/rootfs/doom.sh`): takes
  the display from nlclient through its screen hand-over
  (`platform/common/nlclient/README.md`) and plays; with an nlclient patched
  before the hand-over, it stops nlclient, plays and starts it again.
  nestlocal runs it when the screen leaves `/var/run/unfr0zen/doom.request`
  (`crates/nestlocal/src/nlclient/doom.rs`).
- `/media/data/doom`: Doom's settings, saves and log.

The game:

- Picture: 320x200 scaled to the face's width; on the gen 3 (480x300) the
  circle cuts the status bar's outer corners, on the gen 1 and gen 2 it is
  shown as is.
- Controls: in a level you walk forward all along, the wheel (the gen 1's
  and gen 2's ring) turns and the button (their glass press) fires; use is pressed now and then, so doors and switches open as you
  walk into them. Dead, the button restarts. In the menus the wheel moves and
  the button selects, answering yes to questions. Holding the button for three
  seconds quits.
- Sound: the unit has no audio output but its piezo, one tone at a time: a
  pwm-beeper, or on the gen E the PWM channel and enable line its
  `product.config` names. Effects are Doom's PC speaker sounds; music is each
  song's highest note.
- While Doom runs nlclient keeps running and controlling the heating or
  cooling: Doom grabs the ring and the button, so nlclient sees none of
  them, and on the way out Doom puts back the framebuffer pages and pans to
  the one nlclient showed. An
  nlclient patched before the hand-over is stopped instead.
