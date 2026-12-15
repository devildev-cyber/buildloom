/* A minimal test harness: CHECK records failures and keeps going. */
#ifndef CALC_CHECK_H
#define CALC_CHECK_H

#include <stdio.h>

static int checks_run;
static int checks_failed;

#define CHECK(condition)                                                        \
    do {                                                                        \
        checks_run++;                                                           \
        if (!(condition)) {                                                     \
            checks_failed++;                                                    \
            printf("FAIL %s:%d: %s\n", __FILE__, __LINE__, #condition);         \
        }                                                                       \
    } while (0)

static int check_summary(const char *suite)
{
    printf("%s: %d checks, %d failed\n", suite, checks_run, checks_failed);
    return checks_failed == 0 ? 0 : 1;
}

#endif
