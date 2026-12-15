/* Unit tests for libutil, linked against the static library. */
#include "check.h"
#include "util.h"

#include <string.h>

static int scans(const char *text, size_t length, double value)
{
    double got = -1.0;
    return util_scan_number(text, &got) == length && got == value;
}

static int formats(double value, const char *expected)
{
    char buffer[64];
    size_t length = util_format_number(value, buffer, sizeof buffer);
    return length == strlen(expected) && strcmp(buffer, expected) == 0;
}

int main(void)
{
    double ignored;

    CHECK(scans("42", 2, 42.0));
    CHECK(scans("0.25+1", 4, 0.25));
    CHECK(scans(".5", 2, 0.5));
    CHECK(scans("1e3", 3, 1000.0));
    CHECK(scans("2E-1)", 4, 0.2));
    CHECK(scans("7e", 1, 7.0));
    CHECK(util_scan_number("", &ignored) == 0);
    CHECK(util_scan_number(".", &ignored) == 0);
    CHECK(util_scan_number("-1", &ignored) == 0);
    CHECK(util_scan_number(" 1", &ignored) == 0);
    CHECK(util_scan_number("inf", &ignored) == 0);

    CHECK(formats(3.0, "3"));
    CHECK(formats(0.1 + 0.2, "0.3"));
    CHECK(formats(-0.0, "0"));
    CHECK(formats(1e20, "1e+20"));
    CHECK(formats(-2.5, "-2.5"));
    return check_summary("test_util");
}
