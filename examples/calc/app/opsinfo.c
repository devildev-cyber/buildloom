/* opsinfo: prints the operator table that genops generated. */
#include "ops.h"

#include <stdio.h>

int main(void)
{
    int i;

    printf("%-6s  %-4s  %-10s  %-5s  %s\n", "symbol", "name", "precedence", "assoc",
           "description");
    for (i = 0; i < CORE_OP_COUNT; i++) {
        const struct core_op_info *op = &core_ops[i];
        printf("%-6c  %-4s  %-10d  %-5s  %s\n", op->symbol, op->name, op->precedence,
               op->right_assoc ? "right" : "left", op->description);
    }
    return 0;
}
