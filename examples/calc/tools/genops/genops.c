/*
 * genops: generates libcore's operator table from operator definitions.
 *
 *     genops DEFINITIONS HEADER SOURCE
 *
 * Each line of DEFINITIONS that is not blank and does not start with '#'
 * defines one binary operator:
 *
 *     name  symbol  precedence  left|right  description...
 *
 * The generated files depend only on the definitions themselves: comments,
 * blank lines and spacing never change them, and nothing time- or
 * path-dependent is written.
 */
#include <ctype.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define MAX_OPS 16
#define MAX_NAME 32
#define MAX_DESCRIPTION 96

struct op {
    char name[MAX_NAME];
    char symbol;
    long precedence;
    int right_assoc;
    char description[MAX_DESCRIPTION];
};

static const char *def_path;
static int def_line;

static int fail(const char *message)
{
    fprintf(stderr, "genops: %s:%d: %s\n", def_path, def_line, message);
    return 0;
}

static char *skip_space(char *p)
{
    while (*p != '\0' && isspace((unsigned char)*p))
        p++;
    return p;
}

/* Splits off the next whitespace-separated field, or returns NULL. */
static char *next_field(char **cursor)
{
    char *start = skip_space(*cursor);
    char *end = start;
    if (*start == '\0')
        return NULL;
    while (*end != '\0' && !isspace((unsigned char)*end))
        end++;
    if (*end != '\0')
        *end++ = '\0';
    *cursor = end;
    return start;
}

static int valid_name(const char *name)
{
    if (*name == '\0' || strlen(name) >= MAX_NAME)
        return 0;
    for (; *name != '\0'; name++)
        if (!islower((unsigned char)*name) && *name != '_')
            return 0;
    return 1;
}

static int parse_line(char *line, struct op *op)
{
    char *cursor = line;
    char *name = next_field(&cursor);
    char *symbol = next_field(&cursor);
    char *precedence = next_field(&cursor);
    char *assoc = next_field(&cursor);
    char *description = skip_space(cursor);
    char *end;

    if (name == NULL || symbol == NULL || precedence == NULL || assoc == NULL ||
        *description == '\0')
        return fail("expected: name symbol precedence left|right description");
    if (!valid_name(name))
        return fail("operator names are lower-case letters and '_'");
    if (strlen(symbol) != 1 || strchr("+-*/%^", symbol[0]) == NULL)
        return fail("the symbol must be one of + - * / % ^");
    errno = 0;
    op->precedence = strtol(precedence, &end, 10);
    if (errno != 0 || *end != '\0' || op->precedence < 1 || op->precedence > 9)
        return fail("the precedence must be a number from 1 to 9");
    if (strcmp(assoc, "left") == 0)
        op->right_assoc = 0;
    else if (strcmp(assoc, "right") == 0)
        op->right_assoc = 1;
    else
        return fail("the associativity must be 'left' or 'right'");
    if (strlen(description) >= MAX_DESCRIPTION || strpbrk(description, "\"\\") != NULL)
        return fail("the description is too long or contains '\"' or '\\'");
    strcpy(op->name, name);
    op->symbol = symbol[0];
    strcpy(op->description, description);
    return 1;
}

static int read_definitions(struct op *ops, int *count)
{
    char line[256];
    FILE *in = fopen(def_path, "r");
    int ok = 1;

    if (in == NULL) {
        fprintf(stderr, "genops: %s: %s\n", def_path, strerror(errno));
        return 0;
    }
    while (ok && fgets(line, sizeof line, in) != NULL) {
        char *text;
        int i;

        def_line++;
        if (strchr(line, '\n') == NULL && !feof(in)) {
            ok = fail("line too long");
            break;
        }
        line[strcspn(line, "\r\n")] = '\0';
        text = skip_space(line);
        if (*text == '\0' || *text == '#')
            continue;
        if (*count == MAX_OPS) {
            ok = fail("too many operators");
            break;
        }
        ok = parse_line(text, &ops[*count]);
        for (i = 0; ok && i < *count; i++) {
            if (strcmp(ops[i].name, ops[*count].name) == 0)
                ok = fail("duplicate operator name");
            else if (ops[i].symbol == ops[*count].symbol)
                ok = fail("duplicate operator symbol");
        }
        if (ok)
            (*count)++;
    }
    if (ok && ferror(in)) {
        fprintf(stderr, "genops: %s: read error\n", def_path);
        ok = 0;
    }
    fclose(in);
    if (ok && *count == 0)
        ok = fail("no operators defined");
    return ok;
}

static void upper(char *out, const char *in)
{
    while (*in != '\0')
        *out++ = (char)toupper((unsigned char)*in++);
    *out = '\0';
}

static int finish(FILE *out, const char *path)
{
    int failed = ferror(out);
    if (fclose(out) != 0 || failed) {
        fprintf(stderr, "genops: %s: write error\n", path);
        return 0;
    }
    return 1;
}

static int write_header(const char *path, const struct op *ops, int count)
{
    char name[MAX_NAME];
    int i;
    FILE *out = fopen(path, "w");

    if (out == NULL) {
        fprintf(stderr, "genops: %s: %s\n", path, strerror(errno));
        return 0;
    }
    fputs("/* Generated by genops from the operator definitions. Do not edit. */\n"
          "#ifndef CALC_GEN_OPS_H\n"
          "#define CALC_GEN_OPS_H\n"
          "\n"
          "#include \"core.h\"\n"
          "\n"
          "enum core_op {\n",
          out);
    for (i = 0; i < count; i++) {
        upper(name, ops[i].name);
        fprintf(out, "    CORE_OP_%s,\n", name);
    }
    fputs("    CORE_OP_COUNT\n"
          "};\n"
          "\n",
          out);
    for (i = 0; i < count; i++)
        fprintf(out, "enum core_status core_op_%s(double a, double b, double *result);\n",
                ops[i].name);
    fputs("\n"
          "extern const struct core_op_info core_ops[CORE_OP_COUNT];\n"
          "\n"
          "#endif\n",
          out);
    return finish(out, path);
}

static int write_source(const char *path, const struct op *ops, int count)
{
    int i;
    FILE *out = fopen(path, "w");

    if (out == NULL) {
        fprintf(stderr, "genops: %s: %s\n", path, strerror(errno));
        return 0;
    }
    fputs("/* Generated by genops from the operator definitions. Do not edit. */\n"
          "#include \"ops.h\"\n"
          "\n"
          "const struct core_op_info core_ops[CORE_OP_COUNT] = {\n",
          out);
    for (i = 0; i < count; i++)
        fprintf(out, "    {\"%s\", '%c', %ld, %d, \"%s\", core_op_%s},\n", ops[i].name,
                ops[i].symbol, ops[i].precedence, ops[i].right_assoc, ops[i].description,
                ops[i].name);
    fputs("};\n", out);
    return finish(out, path);
}

int main(int argc, char **argv)
{
    struct op ops[MAX_OPS];
    int count = 0;

    if (argc != 4) {
        fprintf(stderr, "usage: genops DEFINITIONS HEADER SOURCE\n");
        return 2;
    }
    def_path = argv[1];
    if (!read_definitions(ops, &count))
        return 1;
    if (!write_header(argv[2], ops, count) || !write_source(argv[3], ops, count))
        return 1;
    return 0;
}
