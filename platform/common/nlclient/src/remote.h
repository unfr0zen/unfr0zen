/* A remote thermostat: a unit that switches no equipment of its own and
 * shows another thermostat's. nestlocal has nlclient simulate its wiring, so
 * it sends the base no switch commands, and gives what the other thermostat's
 * equipment does in REMOTE_STATUS ("heat cool fan", 0 or 1 each). On a remote
 * alone (crates/unfr0zen-core/src/nlclient/remote.rs), every branch to
 * nlclient's setter of a switch's state goes through custom_switch_set, which
 * sets those three switches from the file, and the others off, whatever the
 * unit's own control asks for: the dial, the history and the buckets all read
 * the base's switches. Without a whole status every switch is off.
 *
 * A wireless Heat Link's controller has switches of its own, set by the same
 * setter, and sends them to the Heat Link over the radio: they stay off, as
 * the other thermostat's heating would run the boiler wired to it. */
#define REMOTE_STATUS RUN "remote"
/* The setter's switches, of 19: the fan, and the first stage of each. */
enum { SWITCH_FAN = 0, SWITCH_COOL = 2, SWITCH_HEAT = 5 };

/* Whether a control is the base's, by its class's name: the word before a C++
 * object's method table is its type information, whose second word is that. */
static int base_control(void *control) {
    const char *name = (*(const char ****)control)[-1][1], *base = "21nlBackplateController";
    while (*base && *name == *base)
        name++, base++;
    return *name == *base;
}

int custom_switch_set(void *control, u32 which, int asked) {
    u32 status[3];
    int state = 0;
    (void)asked;
    if (base_control(control) && band_read(REMOTE_STATUS, status, 3) == 3)
        state = which == SWITCH_HEAT   ? status[0] != 0
                : which == SWITCH_COOL ? status[1] != 0
                : which == SWITCH_FAN  ? status[2] != 0
                                       : 0;
    return native_switch_set(control, which, state);
}
