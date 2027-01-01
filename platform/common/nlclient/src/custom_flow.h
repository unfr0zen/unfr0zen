#ifndef UNFR0ZEN_FLOW_H
#define UNFR0ZEN_FLOW_H
/* unfr0zen's settings screens' navigation, independent of the firmware. nestlocal
 * acknowledges the actions it requests. */

enum custom_page {
    CUSTOM_HOME,
    CUSTOM_MATTER,
    CUSTOM_ZIGBEE,
    CUSTOM_ZIGBEE_CONFIRM,
    CUSTOM_MATTER_PAIRING,
    CUSTOM_ZIGBEE_PAIRING,
    CUSTOM_MATTER_CONFIRM,
    CUSTOM_DOOM,
    CUSTOM_THEMES,
    CUSTOM_SCHEDULE,
    CUSTOM_HOLD,
    CUSTOM_HOLD_DURATION,
    CUSTOM_SCHEDULE_HOME,
    CUSTOM_PHONE,
    CUSTOM_PHONE_CONFIRM,
};

static inline int custom_same(const char *a, const char *b) {
    while (*a && *a == *b) {
        a++;
        b++;
    }
    return *a == *b;
}
/* The settings menu's own screens go before `name` when the entry listed
 * just before it is the leading Temperature sentinel (`after_temperature`)
 * and `name` is not that sentinel: before the first stock entry the unit
 * lists, which varies. */
static inline int custom_menu_insert_before(const char *name, int after_temperature) {
    return after_temperature && !custom_same(name, "temperature");
}

/* The settings menu's own screens, in the menu's order: added to
 * nlclient's screen table under names no stock screen has, each only with
 * its feature on (the SECTIONS layout's bits), SCHEDULE MODE always. */
enum {
    SECTION_ZIGBEE = 1,
    SECTION_MATTER = 2,
    SECTION_THEMES = 4,
    SECTION_DOOM = 8,
    SECTION_SCHEDULE = 16,
};
#define CUSTOM_SCREENS 5
/* The `i`th own screen's section bit and name. A function rather than a
 * table: the payload has no data relocations. */
static inline unsigned int custom_screen_section(unsigned int i) {
    return i == 0   ? SECTION_ZIGBEE
           : i == 1 ? SECTION_MATTER
           : i == 2 ? SECTION_THEMES
           : i == 3 ? SECTION_SCHEDULE
                    : SECTION_DOOM;
}
static inline const char *custom_screen_name(unsigned int i) {
    return i == 0   ? "unfr0zenzigbee"
           : i == 1 ? "unfr0zenmatter"
           : i == 2 ? "unfr0zenthemes"
           : i == 3 ? "unfr0zenschedule"
                    : "unfr0zendoom";
}

/* The page an entry opens on, by its screen's name: the UNFR0ZEN page (the
 * icon and version) in Legal Info's place. */
static inline enum custom_page custom_root(const char *name) {
    return custom_same(name, "unfr0zenzigbee")     ? CUSTOM_ZIGBEE
           : custom_same(name, "unfr0zenmatter")   ? CUSTOM_MATTER
           : custom_same(name, "unfr0zenthemes")   ? CUSTOM_THEMES
           : custom_same(name, "unfr0zendoom")     ? CUSTOM_DOOM
           : custom_same(name, "unfr0zenschedule") ? CUSTOM_SCHEDULE_HOME
                                                   : CUSTOM_HOME;
}

/* What the screen asks nestlocal for: Matter's pairing or its cancelling,
 * Zigbee's pairing, Doom's launch, and from REQUEST_THEME on the theme
 * page's choice. */
enum custom_request {
    REQUEST_MATTER_PAIRING = 0,
    REQUEST_ZIGBEE_PAIRING = 1,
    REQUEST_DOOM = 2,
    REQUEST_THEME = 3,
    REQUEST_SCHEDULE_ON = -1,
    REQUEST_SCHEDULE_OFF = -2,
    REQUEST_HOLD_ON = -3,
    REQUEST_HOLD_OFF = -4,
    REQUEST_HOLD_DURATION = -5,
    REQUEST_MATTER_CANCEL = -6,
    REQUEST_PHONE = -7,
    REQUEST_PHONE_REPLACE = -8,
    REQUEST_PHONE_CANCEL = -9,
};

/* custom_choose's results: stay on the screen, or leave it. */
enum {
    CHOOSE_STAY = 1,
    CHOOSE_EXIT = 2,
};

/* Choice rows on every page but Themes, which has one per theme and Back. */
#define CHOICE_ROWS 5

/* A pairing that nestlocal has not acknowledged after this many status
 * polls has failed. */
#define PAIRING_TIMEOUT_TICKS 120

struct custom_flow {
    enum custom_page page;
    enum custom_page root;
    int action_failed;
    int theme_count;
    int hold_minutes;
    int hold_fraction;
    /* Matter has a controller: pairing asks before forgetting it. */
    int matter_paired;
    /* Negative when nestlocal is not installed. */
    /* A missing status (-1) hides pairing. Zero offers a new code and
     * one requires confirmation before replacing the current phone. */
    int phone_paired;
};

/* Insert `name`'s screen before the current entry in the legacy menu's
 * bounded arrays. Its original name is present, but its screen pointer is
 * not stored yet. The builder bounds the entire menu to fit its ABI's name
 * slots. */
static inline int custom_insert_legacy(const char **names, void **screens, unsigned int *name_count,
                                       unsigned int *screen_count, unsigned int *next, const char *name, void *screen) {
    unsigned int n = *name_count, s = *screen_count;
    if (!n || n > 29 || s != n + 1 || *next != s + 1)
        return 0;
    names[n] = names[n - 1];
    names[n - 1] = name;
    screens[s] = screen;
    ++*name_count;
    ++*screen_count;
    ++*next;
    return 1;
}

static inline int custom_menu_vector_valid(unsigned int begin, unsigned int end, unsigned int capacity) {
    return begin <= end && end <= capacity && !((begin | end | capacity) & 3) && capacity - begin <= 4096 &&
           (begin || !capacity);
}

static inline int custom_schedule_page(enum custom_page page) {
    return page == CUSTOM_SCHEDULE_HOME || page == CUSTOM_SCHEDULE || page == CUSTOM_HOLD ||
           page == CUSTOM_HOLD_DURATION;
}

/* The duration picker uses ring steps, with one minute per step. */
static inline void custom_duration_step(struct custom_flow *flow, int steps) {
    if (steps > 1440 - flow->hold_minutes)
        flow->hold_minutes = 1440;
    else if (steps < 1 - flow->hold_minutes)
        flow->hold_minutes = 1;
    else
        flow->hold_minutes += steps;
}

/* Native ring deltas are signed 16.16, including fractional motion. */
static inline int custom_duration_wheel(struct custom_flow *flow, int value) {
    int before = flow->hold_minutes;
    long long motion = (long long)flow->hold_fraction + value;
    flow->hold_fraction = (int)(motion % 65536);
    custom_duration_step(flow, (int)(motion / 65536));
    if ((flow->hold_minutes == 1 && flow->hold_fraction < 0) || (flow->hold_minutes == 1440 && flow->hold_fraction > 0))
        flow->hold_fraction = 0;
    return flow->hold_minutes != before;
}

/* schedule.status's numbers: available, enabled, hold expiry, hold minutes. */
#define CUSTOM_SCHEDULE_FIELDS 4

/* Strict numeric fields followed by an optional human-readable error. */
static inline int custom_schedule_status(const char *text, unsigned int fields[CUSTOM_SCHEDULE_FIELDS],
                                         const char **error) {
    for (int i = 0; i < CUSTOM_SCHEDULE_FIELDS; i++) {
        unsigned int value = 0;
        if (*text < '0' || *text > '9')
            return 0;
        while (*text >= '0' && *text <= '9') {
            unsigned int digit = (unsigned int)(*text++ - '0');
            if (value > (0xffffffffu - digit) / 10)
                return 0;
            value = value * 10 + digit;
        }
        fields[i] = value;
        if (i < CUSTOM_SCHEDULE_FIELDS - 1 && *text++ != ' ')
            return 0;
    }
    if (*text && *text != '\n')
        return 0;
    *error = *text ? text + 1 : text;
    return fields[0] <= 1 && fields[1] <= 1 && fields[3] >= 1 && fields[3] <= 1440;
}

/* Whether the page shows an operation in progress (a pairing). */
static int custom_activity(enum custom_page page) {
    return page == CUSTOM_MATTER_PAIRING || page == CUSTOM_ZIGBEE_PAIRING;
}

static inline int custom_matter(enum custom_page page) {
    return page == CUSTOM_MATTER || page == CUSTOM_MATTER_PAIRING || page == CUSTOM_MATTER_CONFIRM;
}

/* Goes to the page's parent; false where that is the settings menu: the
 * entry's own page, and Matter's pairing. */
static int custom_back(struct custom_flow *flow) {
    /* Matter's page shows its pairing again while the window is open
     * (custom_matter_refresh), so the pairing's Back leaves too. */
    if (flow->page == flow->root || flow->page == CUSTOM_MATTER_PAIRING)
        return 0;
    flow->page = custom_matter(flow->page)                                                    ? CUSTOM_MATTER
                 : flow->page == CUSTOM_ZIGBEE_PAIRING || flow->page == CUSTOM_ZIGBEE_CONFIRM ? CUSTOM_ZIGBEE
                                                                                              : flow->root;
    flow->action_failed = 0;
    return 1;
}

/* Back on a page: its parent, or out to the settings menu. */
static int custom_back_choice(struct custom_flow *flow) { return custom_back(flow) ? CHOOSE_STAY : CHOOSE_EXIT; }

static inline int starts_with(const char *text, const char *prefix) {
    while (*prefix) {
        if (*text++ != *prefix++)
            return 0;
    }
    return 1;
}

/* Follows Matter's status while pairing; true when the page changed or the
 * pairing started. nestlocal consuming the request acknowledges an attempt
 * even when polling misses its open window. A terminal status waits for
 * one more poll, since the worker removes the request before publishing
 * its new status. */
static inline int custom_matter_refresh(struct custom_flow *flow, const char *status, int pending, int *started,
                                        unsigned int ticks) {
    if (flow->page == CUSTOM_MATTER && starts_with(status, "Pairing open") &&
        !starts_with(status, "Pairing open. Already paired")) {
        flow->page = CUSTOM_MATTER_PAIRING;
        *started = 1;
        return 1;
    }
    if (flow->page != CUSTOM_MATTER_PAIRING)
        return 0;
    if (starts_with(status, "Matter not enabled") || starts_with(status, "Starting Matter") ||
        starts_with(status, "Not enabled") || starts_with(status, "Unavailable") ||
        (!*started && pending && ticks >= PAIRING_TIMEOUT_TICKS)) {
        flow->page = CUSTOM_MATTER;
        flow->action_failed = 1;
        return 1;
    }
    if (starts_with(status, "Removing controllers"))
        return 0;
    if (!*started && !pending) {
        *started = 1;
        return 1;
    }
    if (*started && !pending &&
        (starts_with(status, "Paired") || starts_with(status, "Ready to pair") ||
         starts_with(status, "Pairing timed out") || starts_with(status, "Pairing failed") ||
         starts_with(status, "Pairing cancelled"))) {
        flow->page = CUSTOM_MATTER;
        flow->action_failed = 0;
        return 1;
    }
    return 0;
}

/* Acts on the page's entry `choice`, asking `request` for what nestlocal
 * does. Returns CHOOSE_EXIT to leave the screen, else CHOOSE_STAY. */
static int custom_choose(struct custom_flow *flow, int choice, int (*request)(int, void *), void *context) {
    if (choice < 0 || choice > (flow->page == CUSTOM_THEMES ? flow->theme_count : CHOICE_ROWS - 1))
        return CHOOSE_STAY;
    flow->action_failed = 0;
    if (flow->page == CUSTOM_HOME || flow->page == CUSTOM_PHONE_CONFIRM) {
        if (choice == 1 || (flow->page == CUSTOM_HOME && flow->phone_paired < 0))
            return custom_back_choice(flow);
        if (choice == 0) {
            if (flow->page == CUSTOM_HOME && flow->phone_paired) {
                flow->page = CUSTOM_PHONE_CONFIRM;
            } else {
                int action = flow->page == CUSTOM_HOME ? REQUEST_PHONE : REQUEST_PHONE_REPLACE;
                flow->action_failed = request(action, context) != 0;
                flow->page = CUSTOM_PHONE;
            }
        }
    } else if (flow->page == CUSTOM_PHONE) {
        if (choice == 0) {
            request(REQUEST_PHONE_CANCEL, context);
            return custom_back_choice(flow);
        }
    } else if (flow->page == CUSTOM_SCHEDULE_HOME) {
        if (choice == 3)
            return CHOOSE_EXIT;
        if (choice == 0)
            flow->page = CUSTOM_SCHEDULE;
        else if (choice == 1)
            flow->page = CUSTOM_HOLD;
        else if (choice == 2) {
            flow->page = CUSTOM_HOLD_DURATION;
            flow->hold_fraction = 0;
        }
    } else if (flow->page == CUSTOM_SCHEDULE || flow->page == CUSTOM_HOLD) {
        if (choice == 2)
            return custom_back_choice(flow);
        if (choice < 2) {
            int action = flow->page == CUSTOM_SCHEDULE ? (choice == 0 ? REQUEST_SCHEDULE_ON : REQUEST_SCHEDULE_OFF)
                                                       : (choice == 0 ? REQUEST_HOLD_ON : REQUEST_HOLD_OFF);
            flow->action_failed = request(action, context) != 0;
        }
    } else if (flow->page == CUSTOM_HOLD_DURATION) {
        if (choice == 0) {
            flow->action_failed =
                flow->hold_minutes < 1 || flow->hold_minutes > 1440 || request(REQUEST_HOLD_DURATION, context) != 0;
            if (!flow->action_failed)
                return custom_back_choice(flow);
        }
    } else if (flow->page == CUSTOM_THEMES) {
        /* A theme choice goes back as Back does; the last entry is Back. */
        if (choice < flow->theme_count)
            flow->action_failed = request(REQUEST_THEME + choice, context) != 0;
        if (!flow->action_failed)
            return custom_back_choice(flow);
    } else if (flow->page == CUSTOM_DOOM) {
        /* Play: nestlocal gives Doom the screen, which comes back to this page. */
        if (choice == 0)
            flow->action_failed = request(REQUEST_DOOM, context) != 0;
        else if (choice == 1)
            return custom_back_choice(flow);
    } else if (flow->page == CUSTOM_MATTER_PAIRING) {
        /* Matter's pairing has Cancel alone: its status brings the page back
         * to Matter's once nestlocal has closed the window. */
        if (choice == 0 && request(REQUEST_MATTER_CANCEL, context) != 0) {
            flow->page = CUSTOM_MATTER;
            flow->action_failed = 1;
        }
    } else if (custom_activity(flow->page)) {
        /* A pairing in progress has Back alone. */
        if (choice == 0)
            return custom_back_choice(flow);
    } else if (flow->page == CUSTOM_MATTER_CONFIRM) {
        if (choice == 0) {
            flow->action_failed = request(REQUEST_MATTER_PAIRING, context) != 0;
            flow->page = flow->action_failed ? CUSTOM_MATTER : CUSTOM_MATTER_PAIRING;
        } else if (choice == 1)
            return custom_back_choice(flow);
    } else if (flow->page == CUSTOM_ZIGBEE_CONFIRM) {
        if (choice == 0) {
            flow->action_failed = request(REQUEST_ZIGBEE_PAIRING, context) != 0;
            flow->page = flow->action_failed ? CUSTOM_ZIGBEE : CUSTOM_ZIGBEE_PAIRING;
        } else if (choice == 1)
            return custom_back_choice(flow);
    } else if (choice == 0 && flow->page == CUSTOM_MATTER && !flow->matter_paired) {
        /* Nothing to forget: Enable pairing opens it at once. */
        flow->action_failed = request(REQUEST_MATTER_PAIRING, context) != 0;
        flow->page = flow->action_failed ? CUSTOM_MATTER : CUSTOM_MATTER_PAIRING;
    } else if (choice == 0) {
        /* Matter's or Zigbee's page: Enable pairing, then confirm. */
        flow->page = flow->page == CUSTOM_MATTER ? CUSTOM_MATTER_CONFIRM : CUSTOM_ZIGBEE_CONFIRM;
    } else if (choice == 1)
        return custom_back_choice(flow);
    return CHOOSE_STAY;
}
#endif
