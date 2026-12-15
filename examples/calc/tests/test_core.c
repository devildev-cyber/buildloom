/* Unit tests for libcore, linked against the shared library. */
#include "check.h"
#include "core.h"

static int evaluates(const char *expression, double expected)
{
    struct core_result result = core_eval(expression);
    return result.status == CORE_OK && result.value == expected;
}

static int fails(const char *expression, enum core_status status, size_t position)
{
    struct core_result result = core_eval(expression);
    return result.status == status && result.position == position;
}

int main(void)
{
    CHECK(evaluates("1+2*3", 7.0));
    CHECK(evaluates("(1+2)*3", 9.0));
    CHECK(evaluates("10-4-3", 3.0));
    CHECK(evaluates("2^3^2", 512.0));
    CHECK(evaluates("-2^2", -4.0));
    CHECK(evaluates("2^-1", 0.5));
    CHECK(evaluates("--2", 2.0));
    CHECK(evaluates("-2*3", -6.0));
    CHECK(evaluates("7%3", 1.0));
    CHECK(evaluates("10/4", 2.5));
    CHECK(evaluates("  1 +\t1 ", 2.0));

    CHECK(fails("1/0", CORE_ERR_DIV_ZERO, 1));
    CHECK(fails("5%(2-2)", CORE_ERR_DIV_ZERO, 1));
    CHECK(fails("(1+2", CORE_ERR_SYNTAX, 4));
    CHECK(fails("1+", CORE_ERR_SYNTAX, 2));
    CHECK(fails("", CORE_ERR_SYNTAX, 0));
    CHECK(fails("1 2", CORE_ERR_SYNTAX, 2));
    CHECK(fails("1e999", CORE_ERR_RANGE, 0));
    CHECK(fails("(-8)^0.5", CORE_ERR_DOMAIN, 4));
    CHECK(fails("10^400", CORE_ERR_RANGE, 2));

    CHECK(core_op_count() == 6);
    CHECK(core_find_op('^') != NULL && core_find_op('^')->right_assoc);
    CHECK(core_find_op('?') == NULL);
    return check_summary("test_core");
}
