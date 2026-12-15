#include "util.h"

#include <stdio.h>

size_t util_format_number(double value, char *buffer, size_t size)
{
    int written;

    if (value == 0.0)
        value = 0.0; /* drops the sign of negative zero */
    written = snprintf(buffer, size, "%.15g", value);
    return written < 0 ? 0 : (size_t)written;
}
