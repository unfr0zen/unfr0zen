#ifndef UNFR0ZEN_LOCALE_H
#define UNFR0ZEN_LOCALE_H

#include "custom_flow.h"

/* Stock words Spain's and the US's Spanish, and France's and Canada's
 * French, differently: each has its own catalog. Both English selections
 * share one, and other regions use their language's first catalog. */
enum custom_locale {
    CUSTOM_EN,
    CUSTOM_DE,
    CUSTOM_ES,
    CUSTOM_ES_US,
    CUSTOM_FR,
    CUSTOM_FR_CA,
    CUSTOM_IT,
    CUSTOM_NL,
    CUSTOM_LOCALE_COUNT,
};

static inline enum custom_locale custom_locale_code(const char *code) {
    if (!code || !code[0] || !code[1] || (code[2] && code[2] != '_' && code[2] != '-'))
        return CUSTOM_EN;
    const char *region = code[2] ? code + 3 : "";
    if (code[0] == 'd' && code[1] == 'e')
        return CUSTOM_DE;
    if (code[0] == 'e' && code[1] == 's')
        return region[0] == 'U' && region[1] == 'S' && !region[2] ? CUSTOM_ES_US : CUSTOM_ES;
    if (code[0] == 'f' && code[1] == 'r')
        return region[0] == 'C' && region[1] == 'A' && !region[2] ? CUSTOM_FR_CA : CUSTOM_FR;
    if (code[0] == 'i' && code[1] == 't')
        return CUSTOM_IT;
    if (code[0] == 'n' && code[1] == 'l')
        return CUSTOM_NL;
    return CUSTOM_EN;
}

/* Each language's NUL-separated catalog contains no pointer table. */
static const char *custom_catalog(enum custom_locale locale) {
#define TEXT(id, text) text "\0"
    switch (locale) {
    case CUSTOM_DE:
        return
#include "locales/de.inc"
            ;
    case CUSTOM_ES:
        return
#include "locales/es.inc"
            ;
    case CUSTOM_ES_US:
        return
#include "locales/es_us.inc"
            ;
    case CUSTOM_FR:
        return
#include "locales/fr.inc"
            ;
    case CUSTOM_FR_CA:
        return
#include "locales/fr_ca.inc"
            ;
    case CUSTOM_IT:
        return
#include "locales/it.inc"
            ;
    case CUSTOM_NL:
        return
#include "locales/nl.inc"
            ;
    default:
        return
#include "locales/en.inc"
            ;
    }
#undef TEXT
}

static inline const char *custom_next_text(const char *text) {
    while (*text++)
        ;
    return text;
}

/* Unknown strings stay intact, including identifiers and text from the device. */
static const char *custom_tr(enum custom_locale locale, const char *text) {
    if (!*text || locale <= CUSTOM_EN || locale >= CUSTOM_LOCALE_COUNT)
        return text;
    const char *english = custom_catalog(CUSTOM_EN), *translated = custom_catalog(locale);
    while (*english && *translated) {
        if (custom_same(text, english))
            return translated;
        english = custom_next_text(english);
        translated = custom_next_text(translated);
    }
    return text;
}

/* Writes a decimal value without a trailing NUL, returning its length. */
static inline unsigned int custom_put_number(char *text, unsigned int value) {
    unsigned int length = 0;
    for (unsigned int rest = value; rest; rest /= 10)
        length++;
    if (!length)
        length = 1;
    for (unsigned int i = length; i > 0; value /= 10)
        text[--i] = '0' + value % 10;
    return length;
}

/* The numeric labels have one %u placeholder, in the language's order. */
static inline unsigned int custom_number_text(enum custom_locale locale, const char *text, unsigned int value,
                                              char *out, unsigned int size) {
    const char *format = custom_tr(locale, text);
    unsigned int n = 0;
    while (*format && n + 1 < size) {
        if (format[0] == '%' && format[1] == 'u') {
            char number[10];
            unsigned int digits = custom_put_number(number, value);
            for (unsigned int i = 0; i < digits && n + 1 < size; i++)
                out[n++] = number[i];
            format += 2;
        } else {
            out[n++] = *format++;
        }
    }
    if (size)
        out[n] = 0;
    return n;
}

/* The Zigbee countdown is a status with a changing number. All other
 * service states match their English text exactly. */
static inline const char *custom_status_text(enum custom_locale locale, const char *status, char *out,
                                             unsigned int size) {
    const char *prefix = "Pairing... ";
    const char *at = status;
    while (*prefix && *prefix == *at) {
        prefix++;
        at++;
    }
    if (!*prefix && *at >= '0' && *at <= '9') {
        unsigned int seconds = 0;
        while (*at >= '0' && *at <= '9' && seconds <= 999)
            seconds = seconds * 10 + (unsigned int)(*at++ - '0');
        if (seconds <= 999 && custom_same(at, "s remaining")) {
            custom_number_text(locale, "Pairing... %us remaining", seconds, out, size);
            return out;
        }
    }
    return custom_tr(locale, status);
}

#endif
