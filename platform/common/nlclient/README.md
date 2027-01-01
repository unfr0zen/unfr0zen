# Native unfr0zen settings screens

Recovery reads the device's `nlclient`, discovers its native UI addresses and
C++ object layouts, then links the embedded settings-screen ARM object **in memory**.
The finished GUI and CLI require no Python, GCC, clang, LLVM linker, pip,
network access, or installed disassembly library to patch the screen.
The object is compiled once with the firmware when building the app.

Rust discovery reads ELF imports, screen registrations, ARM call graphs and
address-independent instruction fingerprints. Capstone's ARM decoder is statically linked.
The display-wake accessor is resolved from the client pointer passed to the globals initializer.
Unsupported ELF layouts, unknown instruction shapes, missing imports or
unsupported relocations fail before device writes. The Legal Info factory and layer identify the settings ABI. On builds where
Legal Info displays text, the WWN Equipment layer supplies the image and
text layout calls. Both paths require the discovered functions to have the
loads, stores and library calls used by the linked screen.

The compact ABI, found on the gen 3's 5.6-7, uses 32-byte strings and
`custom-screen-legacy.o`. Discovery checks the timeout API, constructor sizes,
string fields and vtable layout. Its [legacy baseline](tests/legacy/README.md)
records discovery, linking, output and undo checks.

The screen also carries the OpenTherm supply worker wherever discovery finds
nlclient's setters of the `heatlinkheat` and `supplytemp` settings: each is
the function that passes its key to `nlSettings::SetValue` after comparing
its argument with a field of the globals and storing it there. The worker
calls the supply setter and reads both fields (`OT_HEAT_OFFSET`,
`OT_SUPPLY_OFFSET`); without both setters `OT_SUPPLY` is 0 and it never
runs. It reads the initial setpoint on the UI thread. Each live write checks
the installation limits, OpenTherm mode and expected current value on that
thread, then acknowledges the value read back from the field.

The settings menu has one entry per section: **ZIGBEE**, **MATTER**,
**THEMES**, **SCHEDULE MODE** and **DOOM** right after its first entry, with Schedule
always present and the others only when that feature was installed
(`--zigbee`, `--matter`, `--doom`; THEMES wherever
nestlocal is installed on firmware the theme preload binds), and **UNFR0ZEN** in Legal Info's place, just before Reset. Each
tile shows its own 80px glyph (`G_unfr0zen_<section>_80px.png`; UNFR0ZEN's is
`G_unfr0zen_glyph_80px.png`) above its name. The Thermostat E uses opaque white
52 px glyphs from `assets/gen-e/`. An entry opens its page
directly, and Back on that page returns to the menu. The tiles and pages follow
the stock display language (`nlBundle::GetCurrentLocale`): English,
German, Spanish, French, Italian and Dutch. Spain's and the US's Spanish,
and France's and Canada's French, have catalogs of their own, as in stock;
other regional variants share their language's. Unknown or missing locales
use English. Each catalog (`src/locales/*.inc`) uses the same message IDs
in the same order as English and stock's own words for what stock also
shows (BACK, DONE, the schedule, the ring); numeric labels use a `%u`
placeholder. Pairing
codes, theme names and service commands retain their original values.
The UNFR0ZEN page has the
**192×192 unfr0zen icon**, the line “unfr0zen” with the version of the app
that set up the unit (`/etc/unfr0zen/version`), and DONE. When nestlocal publishes `phone.paired`, **Pair iPhone** appears
above DONE. The native screen sends `P` (pair), `R` (confirmed replacement)
or `C` (cancel) in `phone.request`. The service publishes `phone.png` before
the scan prompt in `phone.status` and removes it when pairing closes. The QR
has a four-module margin and an integral scale, up to 195 px on gen 3 or
130 px on the smaller displays. The Matter files are separate.

A separate
**SCHEDULE MODE** tile shows the
[Material Design Icons calendar-clock](https://pictogrammers.com/library/mdi/icon/calendar-clock/)
glyph, the schedule's state under its name (ON, OFF or ON HOLD, read from
`schedule.status` each time the menu appears), and offers Schedule, Hold, Hold
duration and DONE. Schedule offers explicit On and Off, the current one checked
as stock lists check theirs (the THEMES page checks the theme shown), and each
page opens on its checked row. Off pauses indefinitely;
On restores the saved schedule. Hold offers Start / renew and Cancel; renewal
moves only the expiry, and cancellation restores the saved schedule. The duration
picker uses the ring for 1–1440 minutes, click to save and Back to cancel.
A timed hold started while off also restores the schedule at expiry. Turning
the home-screen dial during a timed hold ends it at the saved week's next
scheduled change, which renewal cannot move.
Status shows On, Off, or Held with minutes remaining, and unavailable/error states.
These pages poll status without keeping the display awake. Pages open at the
top; status updates preserve the viewport unless pairing completes. The larger
QR has 10px of extra spacing above its manual code. **DOOM** opens its page:
Doom's title (`G_unfr0zen_doom.png`, which the app makes from the WAD when it
installs Doom), how to quit, and Play and Back. **Play** asks nestlocal to
launch the game, which takes the screen until it quits and then returns to
this page.

Matter displays a QR and manual pairing code generated by rs-matter from
the configured passcode/discriminator, plus live commissioning status.
**Enable pairing** asks whether to forget all Matter controllers and pair again.
**Forget and pair** removes their saved credentials and active sessions before
opening a basic commissioning window for up to 15 minutes, with an animated
activity indicator. Back cancels the confirmation without sending a request.
Once confirmed, forgetting cannot be undone: a failed or cancelled new pairing
does not restore the old controllers. Wi-Fi and Zigbee settings are retained.
An in-flight commissioning attempt rolls back before its credentials are removed.
The confirmed action uses `matter-reset.request`; legacy `matter.request` callers
retain their non-destructive replacement behavior until commissioning succeeds.
Initial enrollment opens commissioning automatically; the Matter screen shows
Ready to pair above the QR/code and offers Back. Completion switches to a
compact Paired status with Enable pairing and Back, resetting the viewport so
the result is visible without turning the ring. The active page polls every
250 ms and also recognizes completion when the open window falls between polls.
Paired thermostats offer Enable pairing when their window is closed to replace
the controller. Controllers can also remove their own pairing. The status text is separated from the manual code by a blank line.

Zigbee shows network/activity status. **Enable pairing** asks for confirmation
before leaving an existing network and forgetting its saved credentials. Enable permit
joining on the coordinator first. The menu attempt has a 30-second deadline
covering scanning and joining, with seconds remaining. Timeout stops further
automatic attempts until another Enable pairing request. Radio operations
finish at their normal command/wait boundaries. Back leaves the page; it
does not cancel an already sent request. nestlocal does not watch the ring;
holding it no longer starts Zigbee pairing.
While an activity page is visible, stock user-activity notifications keep the
display and device awake: for the open Matter window, or at most 30 seconds
for Zigbee. Back or completion stops those notifications and restores normal inactivity behavior.

## The settings menu

ZIGBEE, MATTER, THEMES, SCHEDULE MODE and DOOM are screens of their own on
every build: Legal Info's factory (`legalinfo`) builds UNFR0ZEN's screen
instead, and with it the others, which it adds to nlclient's screen table
under names no stock screen has (`custom_screen_name` in `src/custom_flow.h`)
through nlclient's own table addition, the function beside the screen lookup
that loads the same table and calls `PL_HashTableAdd` (called at its first
instruction: frame-pointer builds start it with `mov r12, sp`). No other
stock screen is replaced, so stock code that opens one by name finds the
stock screen: the Lock page's Add opens Nest app's. Nest app (`account`),
Software (`update`), Nest Pro (`proinfoscreen`), Nest Protect (`topaz`) and
Rush Hour Rewards (`utility`), which need Nest's service, leave the menu;
Lock (`templock`), System Info and the other stock entries stay. The compact
ABI (5.6-7) has no compatible theme dial, so THEMES is refused there before
writes.

The menu is a static list of screen names between two `temperature`
entries, which nlclient reads in a loop of fixed length. The setup rewrites
the list without the entries it leaves out and shortens the loop's bound to
match (`crates/unfr0zen-core/src/nlclient/menu.rs`); the stock entries keep
their order, and the slots past the bound keep valid names for nlclient's
lookup of a screen by name. Where more than one loop walks the list (6.0-6
also asks each listed screen in turn), the bound shortened is the one of the
loop that builds the menu, which holds the insertion below; the others walk
the whole list.

The native menu's screen lookup is wrapped at its validated construction-loop
call: at the first entry listed after the leading Temperature sentinel (the
first stock entry the unit shows, which varies), the wrapper inserts the
entries' own screens before returning the original screen. All original list
slots and both temperature sentinels stay.
Modern clients use a non-owning screen-pointer vector, grown through the native
vector helper: inserting at the end, or on the older libstdc++ of 6.0-6 and the gen E's 6.1-9 appending
(`_M_emplace_back_aux`, `MENU_GROW_APPENDS`); older clients use fixed name and screen arrays with checked
capacity and live counter invariants: 32 names on 5.9, 27 on 5.6-7. The
entries left out make room for the rest of the list, SCHEDULE MODE and every
optional entry, whichever stock entries the unit shows; a menu that would not
fit is refused before writes. Unknown insertion, lookup, growth or
table-addition shapes are refused before patching. No ELF data relocations or
additional writable payload segments are needed.

## The temperature lock

nlclient's own Lock page sets the lock (a PIN, then a range or one
temperature), which nlclient itself enforces; it offers to only while the unit
is connected and paired with Nest's service. The function choosing the page
logs why at each exit, then sets the page: returning it on 6.x and the gen E,
passing it to the page's virtual setter on 5.x. The setup makes each refusal
("we're not connected", "we're not paired", "we're not paired to phoenix")
set the lock question's page as "connected and paired" does
(`crates/unfr0zen-core/src/nlclient/lock.rs`), so a unit locks with no
account. The lock lives in the device bucket's `temperature_lock`,
`temperature_lock_pin_hash` (base64 SHA-1 of the PIN followed by the serial),
`temperature_lock_low_temp` and `temperature_lock_high_temp`, which nestlocal
also sets.

## The Heat Link check

A Heat Link model (a gen 2 on a Heat Link base, gen 3 Display-3.x and
Display-5.x, Thermostat E) whose radio nestlocal holds for Zigbee or Thread
never reaches a wireless Heat Link, and nlclient's wiring check then stops it on a
Heat Link error (H71 and its neighbours). One function raises them all: it
calls the error collector it is given (virtual slot 8), then raises each
error by its index in nlclient's wiring error names, from
`errorheatlinkconnectionnoheat` (5.6-7 numbers them one past its table).
Its first check, the thermostat's power (`errorheatlinkconnectionnopower`),
stays: with Zigbee or Thread the setup makes the function return where that
check's paths meet (`crates/unfr0zen-core/src/nlclient/heat_link.rs`), where
6.4-8 returns for a Works With Nest boiler; 6.5-14 has no such mode. On a
remote thermostat, whatever its radio, it returns before the power check too,
right after the collector call: that check only looks for C and Rh among the
terminals, which are simulated there, and nlclient's 1H and 1C have no C. One
word, `pop` or, in a frame pointer build, `ldmdb r11`, restoring what its
prologue saved; discovery checks nothing between moves sp (or, with a frame
pointer, r11 and the r12 it is set from) before that point.
A build with no such function, or more than one, is refused before writes.

## The WPAN sleep controller

With Zigbee or Thread, wpantund is stopped, and nlclient's `nlWPANSleepController`
keeps asking it before each sleep and after each wake until it gives up. The
setup makes the controller answer for it
(`crates/unfr0zen-core/src/nlclient/wpan_sleep.rs`): the function calling
`BeginLowPower_Async` sets the low-power state to done (2, the value its
give-up stores) and returns, and the IsOkToSleep query branches to the
controller's allow with `WpantundAllowsSleep` (0) in r1. Discovery finds them
by the controller's give-up messages and the imports they call, in every build
from 5.6-7 on.

## The Display-5 switch to Phoenix

Every start, right after it logs `client globals: Paired to Phoenix`, a
Thermostat E's nlclient (6.1-9, 6.3-5, 6.5-14) checks whether the unit is a
Display-5.x, the model sold with a Heat Link, and if so moves it to Nest's
newer service, Phoenix, whatever `usephoenix` says: it then waits for
Phoenix's Weave tunnel and never asks nestlocal's transport for its buckets.
Where nestlocal serves nlclient's service, the setup makes that check never
switch (`crates/unfr0zen-core/src/nlclient/phoenix.rs`): the check is
`cmp r0, #0` on the model test, then `beq` past the switch (6.1-9), which
becomes `b`, or `bne` to it (6.3-5, 6.5-14), which becomes a no-op; the
switch is `mov r1, #1`, `mov r0, rN` and a call to the setter that loads
`isonphoenix` at its start. Another 6.1-9 build inlines the model test,
`cmp rN, #4` and `beq` to the switch, after branching to the virtual test
instead for a class overriding it, which goes to the same switch: there the
call becomes the no-op. Gen 3 builds from 6.0-6 test the same model, which a
gen 3 never is, and are left as they are.

A Display-5.x reaches its Heat Link over Weave, in a thread nlclient starts,
sets up and passes heating commands only for a unit on Phoenix (it starts for
an older Heat Link too): off it, the unit shows H158 and never heats. So the
setup also makes that code ask for the model where it asks for Phoenix
(`crates/unfr0zen-core/src/nlclient/weave.rs`), except with Zigbee, Thread,
Heat without the Heat Link or a remote thermostat, which reach no Heat Link. Both are virtual tests of
nlclient's client object, so each `ldr rX, [rY, #slot]` takes the model
test's slot instead: the one starting the thread, those of the thread's
start, loop, shutdown and command functions, and the one of the error
screen's Check Again. The one subscribing to Nest's service stays, and the
two functions opening the Weave tunnel to that service return at once.

## Screen hand-over

While the process whose pid is in `/var/run/unfr0zen/screen.owner` is alive,
nlclient keeps running (and controlling the heating) but shows nothing, so
that process owns the display; Doom's launcher uses it. The check is live
(`kill(pid, 0)` on every frame), so the display returns to nlclient the
moment the owner exits or dies; a stale file does nothing. Discovery picks
one of two kinds (`layout_HANDOVER`), or none, which patches without it:

- **1, EGL**. nlclient's `eglSwapBuffers` call (the `swap_call_slot` anchor)
  goes through `custom_swap`, which skips presenting
  while the display is owned. A thread of nlclient's own lights the display
  every 2 s meanwhile, as a command from Home Assistant does, since the
  owner grabs the ring and the button.
- **2, framebuffer**. nlclient draws into its own mapping of fb0's two
  pages (`nlARMFramebuffer`, found by its RTTI)
  and pans between them in its vtable's third method. That slot goes through
  `custom_flip`: while the display is owned it maps private memory over that
  mapping in place (`mmap` `MAP_FIXED`), so nlclient draws unseen, pans
  nothing, waits 100 ms a frame and lights the display every 2 s; then it
  maps fb0 back. The mapping's descriptor, address and length are the fields
  the class's init stores (`discovery.framebuffer`).

nlclient leaves its pid in `/var/run/unfr0zen/keeper.pid` (kind 2: and its
globals) at its first bucket commit or click on this screen; a launcher
whose nlclient is not that pid stops nlclient instead.

## Screen timeout

How long the display stays lit after the last interaction is nlclient's
`sleeptimeout` (client.config, 30 s stock), which it reads once into its
client object: a default, and the timeout in force, which some screens set
for themselves and nlclient resets to the default. Discovery finds both
fields (`SLEEP_DEFAULT_OFFSET`, `SLEEP_ACTIVE_OFFSET`) where nlclient logs
that reset, and leaves them 0 on a build without it. nestlocal writes the
wanted timeout in ms to `/var/run/unfr0zen/screen.timeout`, then changes its
setting in the device bucket; on the commit that follows, the screen code
sets the default, and the timeout in force when it was the default. With no
file, the stock timeout stays.

## Screen brightness

nlclient's brightness manager has a setting, low, medium, high or auto
(`userdisplaybrightness`), and a level for each (`brightness.plist`, auto
following the ambient light). Discovery finds it where its setter logs an
invalid value: the setter, the code that applies the setting to the
backlight (both called by the Brightness screen), the globals' field
holding the manager, the setting's and the high level's fields; on a build
without them the screen code leaves brightness alone. nestlocal writes
`auto` or a level from 0 to 100 % to `/var/run/unfr0zen/screen.brightness`;
on the commit its setting's change brings, a level becomes the high
setting's, its own kept in `brightness.high` for auto to put back. Each
request applies once per nlclient (`screen.brightness.applied`), so a
choice on the unit's Brightness screen stays until the next one. What the
unit shows is in `screen.brightness.state`, which nestlocal reports.

## The maintenance band

How far the room may drift past the setpoint before heating or cooling runs
again is a band per side, which nestlocal can set
(`crates/unfr0zen-core/src/nlclient/band.rs`, `src/band.h`). It asks for
`heat cool` in hundredths of a °C, 0 for the unit's own, 17 to 83 otherwise
(0.3 to 1.5 °F, the range of Google's own app), in `/var/run/unfr0zen/band`,
and each bucket commit applies it; what is in force goes to `band.state`
(`pid heat-set cool-set heat cool`), which nestlocal reports. The setup gives
nestlocal `-maintenance-band` wherever it bound either kind.

From firmware 6.2 on (the gen 3's 6.2-27 to 6.5-14, the gen E's 6.3-5 and
6.5-14), nlclient learns each side's band: a selector picks 0.17, 0.28, 0.39
or 0.50 °C from the side's means of how far and how long its cycles move the
room, as nlclient loads them and as a cycle ends, and the band object
(nlElasticBand's parameters) keeps the result, which the controller reads as
it runs. Discovery finds the selector as the one function loading its first
threshold (0.0113333), every branch to it (three, unconditional, and no
stored address), and the band object's layout from the function making two
of them: each side's means, its window in s2 (3 heating, 5 cooling) and
where the band goes, returned in s0 or (6.2-27) stored through r1. Every
branch goes to the screen code's instead, which returns nestlocal's band for
a side that has one, else the learned one, and names the band object in
`/var/run/unfr0zen/band.object`, with the pid and start time of the nlclient
whose it is. A commit writes the request into the band object; a side going back to auto takes the selector's band for its means
then, as nlclient's own load would. nlclient saves the bands in force and
loads them only under 0.51 °C, else dropping its means: the setup raises that
limit, the one literal of the check the load calls first, to 0.84 °C.

Older firmware keeps fixed bands, 0.39 °C heating and 0.56 °C cooling, which
each rethink of its control makes with immediates, in 16.16 fixed point:
each side's far end a `movw`, and its near end, less an adjustment, an `rsb`
of the value's high byte then an `add` of its low byte, all stored to the
rethink's frame (another function makes the same through r0, for a caller).
Discovery finds those six instructions; a commit rewrites their immediates
in nlclient's own text, which mprotect makes writable for it, to nestlocal's
bands or back to the firmware's own. The safety band and the
other users of the same values are left alone.

## The temperature calibration

An offset on the backplate's temperature, which nlclient has no setting for
(`crates/unfr0zen-core/src/nlclient/calibration.rs`, `src/calibration.h`).
nestlocal gives it in tenths of a °C, -50 to 50, in
`/var/run/unfr0zen/calibration`. One function takes the backplate's
temperature message, found by its log: it converts the signed hundredths of a
°C to 16.16 fixed point and calls the setter of the sensor object, which the
screen, the control and the buckets all read. The setup makes that call go to
the screen code's, which adds the offset, so all of them have the corrected
reading, whatever nestlocal does afterwards. The simulated backplate calls the
same setter with readings made from the last one, where an offset would add
up: its calls stay, and it takes none.

Before the unit sleeps nlclient gives the backplate the temperatures to wake
it at, worked out from corrected readings, which the backplate compares with
its own. Their one encoder, found by its log too, is called through the screen
code, which takes the offset off them. The safety temperatures, at which the
backplate runs the equipment by itself should the head unit stop, are left as
they are, for its own reading.

What the last reading took goes to `calibration.state` (`pid offset`).
nestlocal offers the offset once an nlclient has written that file; the setup
finds both calls in every build from 5.6-7 on.

## The backplate's readings after a start

The backplate's own firmware takes the unit's heat off each temperature reading,
by a model of its last ten minutes of samples, one every 30 s: how long the unit
was awake, and what its sensors read. nlclient resets the backplate at every
start, whether a restart of its own or the unit's, which clears those samples.
The firmware then copies its first sample into all 20 places and takes the unit
for one awake throughout, so its readings can be off by up to a few °C, either
way, until ten minutes of new samples replace them.

The call the calibration goes through takes care of it first (`src/settle.h`):
the last reading before the start counts in full at the first one after it and
fades out over ten minutes, so each lies between the two. One older than ten
minutes, or more than 5 °C away, is not used, nor is one the backplate had not
settled for. Its age counts from before the first of several starts, so a crash
loop does not hold it. The wake thresholds stay the backplate's own, so the unit
may wake more often meanwhile. A reset nlclient makes later, without a start, is
not covered.

The last reading is in `/var/run/unfr0zen/backplate.reading`. nestlocal keeps a
copy on the data volume, about every two minutes, and puts it back as the unit
starts (`crates/nestlocal/src/nlclient/settle.rs`), so an update, a restart and
a short power cut are covered alike, where the unit keeps the time over them.

## The dial's theme

With customizable themes installed, nestlocal's options carry
`-themes` and the settings menu has a THEMES entry: its choices are
`/var/run/unfr0zen/theme.catalog` (`id<TAB>label` lines), the current one
`theme.status`, and a choice is written to `theme.request` for nestlocal,
then the page returns to the menu. The
theme itself is drawn in nlclient's own GPU context by a preloaded library
(`platform/common/theme`); the screen patch does not touch the dial.

## Gen 1 and gen 2 external temperature input

Selecting external temperature on a gen 1 or gen 2 enables the native RCS input and
the main menu's Active Sensor chooser. Like the settings screens, the patch
finds every site, call and object field in the stock binary
(`external_temperature::discover`): testaccess by its log strings, thread
name and command table, the dormant RCS sample command by its usage text,
the native post's association gate, the Active Sensor menu and the Settings
carousel by `remotecomfortscreen`, the thermostat's RCS temperature by its
backplate fallback log, the globals' screen and layer tables by their NSPR
hash calls, the RCS views by their log strings, and nlLayer's fields from
Legal Info's constructor. A binary missing any of them, or with more than
one candidate, fails before device writes.

nestlocal registers one cloud-associated virtual sensor, with the same
persistent identity and room assignment used on gen 3. The TCP transport
retries startup, sends fresh readings every 60 seconds, and selects only
after the native input accepts its sample. The source chooser offers This
thermostat and the sensor's room, without the firmware's simulated devices.
A manual backplate choice is respected; a native process restart restores
the external default once a fresh sample is accepted. Stale readings stop
being sent, leaving nlclient's own fallback and recovery in control.

The firmware contains its RCS views but omits their registrations. The
compiled `j49-rcs-screen.o` helper constructs them lazily on the UI thread
using an initialized native layer's dimensions and event target. The main
menu's Active Sensor item opens the native source chooser; the Settings
carousel omits the duplicate sensor-schedule entry. A null
view cannot be dereferenced by its native configuration method. Temperature
validity is separate from its numeric value, so 0 °C remains valid.

The input listens only on loopback and dispatches only temperature samples,
not the other stock test commands. Unassociated samples return Retry rather
than an acknowledgement. Newline/EOF framing handles split TCP writes;
commands have bounded size and a 1000 ms idle timeout, with the stop flag
checked between reads. Client initialization owns the joinable thread, and
the stock shutdown path stops, joins and frees it. SO_REUSEADDR permits
immediate restarts with connections in TIME_WAIT.

The code shares the screen's executable segment and undo journal. Deselecting
the option removes these patches while retaining the settings screen. The
[RCS tests](tests/external-temperature/README.md)
cover the additional native bindings and layouts.

## Gen 1 and gen 2 dark theme

With the dark theme selected (`--dark-theme`, or **Dark theme** under
Advanced in the app, offered for a gen 1 or gen 2), their settings screens take the
gen 3's colours: black backgrounds, white text, `#00a3d9` selection,
`#004157` fields being edited, `#666666` unselected rows and `#00a1f2`
carousel tiles. unfr0zen's settings screens draw with the stock palette, so they
follow it. Each colour comes from the corresponding gen 3 function. The
patch finds the palette operations through class vtables, call graphs and
the uses of colour constants, including calls to the background layer's
colour setter. It checks every site against the stock
executable before writing. A missing or ambiguous required operation stops setup.

The kernel's boot logo, Nest's cream disc, goes black too: a copy of the
kernel the unit boots (the stock one, or unfr0zen's with `--usb-shell`) with
only the logo's palette recoloured goes in the upper half of the slot's boot
partition, which U-Boot then boots first. The stock kernel stays where it
is, and U-Boot falls back to it should the copy not load.

The edits share the screen's undo journal, so a run without the option
restores the light colours while retaining the settings screen, and puts
back an undarkened kernel. The [dark theme tests](tests/dark-theme/README.md) check palette edits and undo.

## Runtime and build requirements

Run the packaged app or CLI. No screen-patching tools need to be installed on
the user's machine. A dry run discovers, links and reports changes without
writing to the device. Patching, hash checks and undo-journal generation all
happen in memory, without launching an external process or extracting source
into a temporary directory.

Developers still need the ordinary firmware/app build toolchain.
`utils/build-firmware.sh` compiles `build/custom-screen.o`,
`build/custom-screen-legacy.o` and `build/j49-rcs-screen.o` with ARM clang; `unfr0zen-host` embeds them into both
front ends. Cargo builds the bundled static
Capstone decoder with a C compiler, as it builds other native dependencies.
These compilers are build requirements only. There is no runtime compilation.
The decoder enables only the ARM architecture.

## Applying and upgrading

`src/custom_screen.c` uses stock screen, text, image and ring APIs;
`src/custom_flow.h` contains firmware-independent navigation. API addresses
and vtable layouts are discovered from the input ELF and supplied as absolute
symbols to the in-memory Rust linker. Mutable state lives on
the heap; the injected PT_LOAD segment is read/execute only.

Recovery verifies the input SHA256, stages a copy, applies the freshly built
changes, verifies the complete output SHA256 and atomically renames the copy.
The generated **undo journal** records changed original bytes, injected bytes,
and both hashes. It is generated per device, never used as a prebuilt shortcut:

- `/nestlabs/share/images/G_unfr0zen_192px.png` and the menu glyphs
  (`G_unfr0zen_*_80px.png`; on the gen E, `G_unfr0zen_*_52px.png`)
- `/etc/unfr0zen/nlclient.undo.gz`
- `/etc/unfr0zen/nlclient.original` — full original executable, root-only (mode 600);
  on the gen 3 `/media/scratch/.unfr0zen/backup/nlclient.original`, on its scratch
  volume, where a setup moves one an earlier version left on the root volume

Recovery creates and verifies the full original backup before replacing
`nlclient`. Subsequent runs preserve it without rewriting it. For devices
set up by an earlier version, recovery reconstructs the original using the
undo journal and saves that full copy. An existing backup with a different
hash stops patching and is left untouched.

On subsequent runs, the journal reconstructs the original executable on the
host before discovery and linking. This supports upgrades without a
separate stock download. An unchanged build is idempotent.

nestlocal and the screen communicate through root-only files in
`/var/run/unfr0zen`. nestlocal atomically publishes `matter.png`, `matter.code`
and protocol `.status` files, and `features` (a digit: Matter 1, Zigbee 2,
Doom 4); clicks atomically publish a `.request` (`matter`, `zigbee` or `doom`)
consumed by its worker. Startup removes stale requests and credentials.
Disabled/unavailable services report an error on action. Native timer events
refresh status once per second while the screen is open, even with the ring idle;
pairing activity animates four times per second.

`schedule.status` holds `available enabled hold_until hold_minutes` as decimal
fields (boolean 0/1, Unix seconds or 0, and 1–1440 minutes), followed by an
optional error on the next line. `schedule.request` holds one explicit command:
`schedule_enabled ON|OFF`, `hold ON|OFF`, or `hold_duration MINUTES`. The worker
claims it by rename, removes it after reading, and rejects requests older than
10 seconds. Neither this protocol nor schedule control requires MQTT.

## Build locally and verify

The CLI can patch a local stock executable without touching USB:

```sh
unfr0zen nlclient /path/to/stock/nlclient --out build/nlclient-screen
```

It writes the executable, `.json` discovery/build manifest and `.undo.gz`
journal. This uses the same embedded object and Rust builder as recovery.
Input and output paths must be distinct. The object has no mutable globals
or dynamic relocations. The linker reproduces `ld.lld -O0` section layout,
string order and ARM ABS32/REL32/CALL/JUMP24 relocations, and rejects any
unknown allocated section or relocation. It does not synthesize veneers.

```sh
cargo test -p unfr0zen-core -p unfr0zen-host -p unfr0zen-cli
NLCLIENT_REQUIRE_FIRMWARE=1 cargo test -p unfr0zen-core --test nlclient_firmware
NLCLIENT_REQUIRE_FIRMWARE=1 cargo test -p unfr0zen-core --lib native_screen_patch_is_automatic
```

The tests discover bindings in the private samples and compare the payload
linker with LLVM. See [tests/README.md](tests/README.md) for the test inputs.
Tests also cover moved ELF addresses, corrupted ABI rejection, unsupported
relocations, patch/undo round trips and recovery dry run/idempotence/upgrades,
including interrupted executable or journal writes.

To exercise the builder directly during development without the host/USB
crate, use the Rust example:

```sh
cargo run -p unfr0zen-core --bin nlclient -- \
  .work/firmware/nlclient-gen3-6.4-8 build/custom-screen.o build/nlclient-screen
```

QEMU testing uses a matching isolated NAND. Physical QR scanning, Matter
commissioning and a Zigbee radio join remain device acceptance checks.

## Undo locally

The full original is available directly at `/etc/unfr0zen/nlclient.original`
(the gen 3's at `/media/scratch/.unfr0zen/backup/nlclient.original`). A gen 3
whose scratch volume was wiped has only the undo journal, which turns the
patched executable back into the original.
Restore it to `/nestlabs/sbin/nlclient` with the executable's original ownership
and permissions (normally root-owned, mode 755), while nlclient is stopped.

Alternatively, use the undo journal:

Copy the executable and `/etc/unfr0zen/nlclient.undo.gz` from the device.
Reconstruct stock on the host:

```sh
unfr0zen nlclient nlclient-from-unit --undo nlclient.undo.gz --out nlclient-stock
```

Both hashes are checked. Install stock with nlclient stopped, then restart
it. A later recovery rebuilds unfr0zen's settings screens from that executable.
