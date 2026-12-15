/* libutil: number scanning and formatting shared by the calculator. */
#ifndef CALC_UTIL_H
#define CALC_UTIL_H

#include <stddef.h>

/*
 * Scans a decimal number at the start of TEXT: digits with an optional
 * fraction and exponent ("12", "0.5", ".5", "1e-3"). No sign, no leading
 * space. Stores the value in *VALUE and returns the number of characters
 * used, or 0 if TEXT does not start with a number.
 */
size_t util_scan_number(const char *text, double *value);

/*
 * Formats VALUE with up to 15 significant digits, writing "0" for negative
 * zero. Behaves like snprintf: returns the length of the full result.
 */
size_t util_format_number(double value, char *buffer, size_t size);

#endif
