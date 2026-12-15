/*
 * Precedence-climbing evaluator. Binary operators, with their precedence
 * and associativity, come from the generated operator table; unary minus
 * binds tighter than every binary operator except on its right
 * (-2^2 is -4, 2^-1 is 0.5).
 */
#include "core.h"
#include "util.h"

#include <math.h>

#define MAX_DEPTH 200

struct parser {
    const char *text;
    size_t pos;
    int depth;
    int unary_precedence;
    enum core_status status;
    size_t error_pos;
};

static int fail(struct parser *p, enum core_status status, size_t at)
{
    if (p->status == CORE_OK) {
        p->status = status;
        p->error_pos = at;
    }
    return 0;
}

static void skip_space(struct parser *p)
{
    while (p->text[p->pos] == ' ' || p->text[p->pos] == '\t')
        p->pos++;
}

static int parse_expression(struct parser *p, int min_precedence, double *value);

static int parse_operand(struct parser *p, double *value)
{
    size_t start;
    size_t used;

    skip_space(p);
    start = p->pos;
    if (++p->depth > MAX_DEPTH)
        return fail(p, CORE_ERR_SYNTAX, start);
    if (p->text[start] == '(') {
        p->pos++;
        if (!parse_expression(p, 1, value))
            return 0;
        skip_space(p);
        if (p->text[p->pos] != ')')
            return fail(p, CORE_ERR_SYNTAX, p->pos);
        p->pos++;
    } else if (p->text[start] == '-') {
        p->pos++;
        if (!parse_expression(p, p->unary_precedence, value))
            return 0;
        *value = -*value;
    } else {
        used = util_scan_number(p->text + start, value);
        if (used == 0)
            return fail(p, CORE_ERR_SYNTAX, start);
        if (!isfinite(*value))
            return fail(p, CORE_ERR_RANGE, start);
        p->pos += used;
    }
    p->depth--;
    return 1;
}

static int parse_expression(struct parser *p, int min_precedence, double *value)
{
    double left;

    if (!parse_operand(p, &left))
        return 0;
    for (;;) {
        const struct core_op_info *op;
        size_t at;
        double right;
        enum core_status status;

        skip_space(p);
        at = p->pos;
        op = p->text[at] == '\0' ? NULL : core_find_op(p->text[at]);
        if (op == NULL || op->precedence < min_precedence)
            break;
        p->pos++;
        if (!parse_expression(p, op->right_assoc ? op->precedence : op->precedence + 1,
                              &right))
            return 0;
        status = op->apply(left, right, &left);
        if (status != CORE_OK)
            return fail(p, status, at);
    }
    *value = left;
    return 1;
}

struct core_result core_eval(const char *expression)
{
    struct parser p = {expression, 0, 0, 1, CORE_OK, 0};
    struct core_result result = {CORE_OK, 0.0, 0};
    double value = 0.0;

    p.unary_precedence = core_max_precedence();
    if (parse_expression(&p, 1, &value)) {
        skip_space(&p);
        if (p.text[p.pos] != '\0')
            fail(&p, CORE_ERR_SYNTAX, p.pos);
    }
    result.status = p.status;
    result.position = p.error_pos;
    if (p.status == CORE_OK)
        result.value = value;
    return result;
}

const char *core_status_text(enum core_status status)
{
    switch (status) {
    case CORE_OK:
        return "ok";
    case CORE_ERR_SYNTAX:
        return "syntax error";
    case CORE_ERR_DIV_ZERO:
        return "division by zero";
    case CORE_ERR_DOMAIN:
        return "result is not a real number";
    case CORE_ERR_RANGE:
        return "result out of range";
    }
    return "unknown error";
}

size_t core_format(double value, char *buffer, size_t size)
{
    return util_format_number(value, buffer, size);
}
