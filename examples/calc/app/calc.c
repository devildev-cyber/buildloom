/*
 * calc: evaluates arithmetic expressions.
 *
 *     calc EXPRESSION...   evaluates each argument
 *     calc                 evaluates each line of standard input
 *
 * Prints one result per expression, or "error: ..." with the column of the
 * problem. Exits with status 1 if any expression failed.
 */
#include "core.h"

#include <stdio.h>
#include <string.h>

static int evaluate(const char *expression)
{
    char text[64];
    struct core_result result = core_eval(expression);

    if (result.status != CORE_OK) {
        printf("error: %s at column %zu\n", core_status_text(result.status),
               result.position + 1);
        return 1;
    }
    core_format(result.value, text, sizeof text);
    printf("%s\n", text);
    return 0;
}

int main(int argc, char **argv)
{
    char line[1024];
    int failed = 0;
    int i;

    if (argc > 1) {
        for (i = 1; i < argc; i++)
            failed |= evaluate(argv[i]);
        return failed;
    }
    while (fgets(line, sizeof line, stdin) != NULL) {
        line[strcspn(line, "\n")] = '\0';
        if (line[0] != '\0')
            failed |= evaluate(line);
    }
    return failed;
}
