# Gen 2 external-temperature verification

The patch discovers its own sites, separately from settings-screen ABI
discovery: no executable is accepted by its hash or version string. Every
anchor must resolve to exactly one candidate. Recovery restores an existing
patch through its verified undo journal before discovering again.

Every edited instruction/table word and the appended executable segment's
layout are checked before editing. The patch enables the loopback RCS input,
registers the dormant native views for the main menu's Active Sensor chooser,
omits the duplicate Settings carousel entry, and
suppresses the built-in mock sensors. Native control tests sample validity
separately from value, including 0 °C. The input accepts only temperature
commands, checks association before acknowledgement, frames split TCP writes,
and bounds command size and idle time. Stock teardown owns stop/join/delete;
SO_REUSEADDR permits restart with old connections in TIME_WAIT.

## Firmware checks

Clang assembles `j49-5.9.4-5.S` as a relocatable object. The emitter test
compares instruction bytes, local labels and branches against the assembly.
The stock tests check that discovery finds the reviewed sites of both
5.9.4-5 builds (2019, and the 2024 0NXR rebuild), then patch every gen 1 and
gen 2 executable in the corpus, checking the mapped hooks, the command table,
loopback address construction, teardown and journal replay in both
directions; every gen 3 and Thermostat E executable must be refused.

```sh
NLCLIENT_REQUIRE_FIRMWARE=1 cargo test --locked -p unfr0zen-core --lib --test nlclient_firmware
```

`NLCLIENT_RCS_OBJECT` overrides `build/j49-rcs-screen.o`. The parent README
describes the stock sample directory and `NLCLIENT_OBJECT` override.

The host C tests need no proprietary firmware:

```sh
clang -std=c11 -Wall -Wextra -Werror platform/common/nlclient/tests/rcs_screen_test.c -o .work/rcs-screen-test
.work/rcs-screen-test
cargo test --locked -p nestlocal sensor::
```

They cover view registration/failure/idempotence, the association gate,
fragmented/newline/EOF/oversized input, timeout/stop/error paths and clearing
stale acknowledgements. Rust sensor tests cover canonical IDs, actual delivery
acknowledgements, first-reading selection, native-startup versus manual OFF,
location updates, repeat/expiry behavior and concurrent new readings.
