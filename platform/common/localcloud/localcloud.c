/* Preloaded into nlclient on a unit running nestlocal, which serves
 * nlclient's cloud on the unit itself (127.0.0.1). nlclient opens its cloud
 * connection only once its network layer reports a connected network, so
 * without Wi-Fi it would never reach nestlocal, and nothing nestlocal offers
 * (Zigbee, Matter, the external temperature) would ever get the thermostat's
 * state. Loopback is always up: this reports the network connected.
 *
 * nlclient learns of its network from libnlnetworkmanager's events, read
 * through nlNetworkEvent::Connected, and asks nlNetworkConnectivity whether
 * it is connected; both are calls into the library, which the preload takes
 * over. The first event nlclient handles becomes the change to connected,
 * which runs nlclient's own connect path; every event after it is no change,
 * so a Wi-Fi network coming or going later never runs it again. nlclient's
 * network recovery, which keeps the unit awake to scan, asks connman and not
 * the library: it runs whenever Wi-Fi is on without a network.
 *
 * The same symbols in every generation's nlclient build. */

typedef _Bool bool;

/* bool nlNetworkEvent::Connected::IsConnected() const */
bool _ZNK14nlNetworkEvent9Connected11IsConnectedEv(const void *event) {
    (void)event;
    return 1;
}

static const void *first_event;
static bool past_first;

/* bool nlNetworkEvent::Connected::IsChange() const: true for every look at
 * the first event, false from the first look at another one on. */
bool _ZNK14nlNetworkEvent9Connected8IsChangeEv(const void *event) {
    if (past_first) {
        return 0;
    }
    if (!first_event) {
        first_event = event;
    }
    if (event == first_event) {
        return 1;
    }
    past_first = 1;
    return 0;
}

/* bool nlNetworkConnectivity::IsConnected() const */
bool _ZNK21nlNetworkConnectivity11IsConnectedEv(const void *connectivity) {
    (void)connectivity;
    return 1;
}

int access(const char *path, int mode);
void *dlsym(void *handle, const char *name);
#define F_OK      0
#define RTLD_NEXT ((void *)-1)

/* nestlocal's sign that it turned Wi-Fi off. */
#define WIFI_OFF "/var/run/unfr0zen/wifi.off"

/* nlError nlNetworkConnectivity::RecalculatePowered(bool apply): notes whether
 * Wi-Fi is on and, to apply, turns it to what nlclient's settings say. Looked
 * up when it is needed: nlclient's children load this library too, without
 * it, and glibc 2.19 (gen 1 and gen 2) crashes on a weak reference. */
#define RECALCULATE_POWERED "_ZN21nlNetworkConnectivity18RecalculatePoweredEb"

/* nlError nlNetworkConnectivity::HandleNetworkTechnologyPoweredChanged(
 *     const nl::NetworkManager::Technology &technology, bool powered)
 *
 * Firmware 5 turns Wi-Fi back on at once here, which firmware 6 does not. Off
 * by nestlocal, it stays off. */
#define POWERED_CHANGED \
    _ZN21nlNetworkConnectivity37HandleNetworkTechnologyPoweredChangedERKN2nl14NetworkManager10TechnologyEb
#define NAME_OF(symbol) #symbol
#define NAME(symbol)    NAME_OF(symbol)

int POWERED_CHANGED(void *connectivity, const void *technology, bool powered) {
    if (!powered && access(WIFI_OFF, F_OK) == 0) {
        int (*recalculate)(void *, bool) = dlsym(RTLD_NEXT, RECALCULATE_POWERED);
        if (recalculate) {
            return recalculate(connectivity, 0);
        }
    }
    int (*nests)(void *, const void *, bool) = dlsym(RTLD_NEXT, NAME(POWERED_CHANGED));
    return nests(connectivity, technology, powered);
}
