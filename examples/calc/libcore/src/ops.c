#include "ops.h"

#include <math.h>

static enum core_status checked(double value, double *result)
{
    *result = value;
    if (isnan(value))
        return CORE_ERR_DOMAIN;
    return isinf(value) ? CORE_ERR_RANGE : CORE_OK;
}

enum core_status core_op_add(double a, double b, double *result)
{
    return checked(a + b, result);
}

enum core_status core_op_sub(double a, double b, double *result)
{
    return checked(a - b, result);
}

enum core_status core_op_mul(double a, double b, double *result)
{
    return checked(a * b, result);
}

enum core_status core_op_div(double a, double b, double *result)
{
    if (b == 0.0)
        return CORE_ERR_DIV_ZERO;
    return checked(a / b, result);
}

enum core_status core_op_mod(double a, double b, double *result)
{
    if (b == 0.0)
        return CORE_ERR_DIV_ZERO;
    return checked(fmod(a, b), result);
}

enum core_status core_op_pow(double a, double b, double *result)
{
    return checked(pow(a, b), result);
}

const struct core_op_info *core_find_op(char symbol)
{
    size_t i;
    for (i = 0; i < CORE_OP_COUNT; i++)
        if (core_ops[i].symbol == symbol)
            return &core_ops[i];
    return NULL;
}

size_t core_op_count(void)
{
    return CORE_OP_COUNT;
}

int core_max_precedence(void)
{
    int max = 1;
    size_t i;
    for (i = 0; i < CORE_OP_COUNT; i++)
        if (core_ops[i].precedence > max)
            max = core_ops[i].precedence;
    return max;
}
