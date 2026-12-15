#include "util.h"

#include <ctype.h>
#include <stdlib.h>
#include <string.h>

static size_t digits(const char *text, size_t at)
{
    size_t end = at;
    while (isdigit((unsigned char)text[end]))
        end++;
    return end - at;
}

size_t util_scan_number(const char *text, double *value)
{
    char buffer[64];
    char *end;
    size_t length = digits(text, 0);
    size_t mantissa = length;

    if (text[length] == '.') {
        size_t fraction = digits(text, length + 1);
        mantissa += fraction;
        length += 1 + fraction;
    }
    if (mantissa == 0)
        return 0;
    if (text[length] == 'e' || text[length] == 'E') {
        size_t at = length + 1;
        if (text[at] == '+' || text[at] == '-')
            at++;
        if (digits(text, at) > 0)
            length = at + digits(text, at);
    }
    if (length >= sizeof buffer)
        return 0;
    memcpy(buffer, text, length);
    buffer[length] = '\0';
    *value = strtod(buffer, &end);
    return end == buffer + length ? length : 0;
}
