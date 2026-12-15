/* libcore: the calculator's expression evaluator (a shared library). */
#ifndef CALC_CORE_H
#define CALC_CORE_H

#include <stddef.h>

enum core_status {
    CORE_OK = 0,
    CORE_ERR_SYNTAX,
    CORE_ERR_DIV_ZERO,
    CORE_ERR_DOMAIN,
    CORE_ERR_RANGE
};

/* One binary operator; the table is generated from schema/ops.def. */
struct core_op_info {
    const char *name;
    char symbol;
    int precedence;
    int right_assoc;
    const char *description;
    enum core_status (*apply)(double a, double b, double *result);
};

struct core_result {
    enum core_status status;
    double value;     /* valid when status is CORE_OK */
    size_t position;  /* offset of the error in the expression */
};

/*
 * Evaluates an arithmetic expression: decimal numbers, parentheses, unary
 * minus and the binary operators of the operator table.
 */
struct core_result core_eval(const char *expression);

const char *core_status_text(enum core_status status);

/* Formats a value like snprintf; see util_format_number. */
size_t core_format(double value, char *buffer, size_t size);

/* The operator with SYMBOL, or NULL. */
const struct core_op_info *core_find_op(char symbol);

size_t core_op_count(void);

/* The highest precedence of any operator. */
int core_max_precedence(void);

#endif
