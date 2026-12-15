#!/bin/sh
# Runs the calc executable on every case in CASES and compares its output.
#
#     run_calc.sh CALC CASES
#
# Each case is a line "EXPRESSION => EXPECTED OUTPUT"; blank lines and lines
# starting with '#' are ignored.
set -u

calc=$1
cases=$2
passed=0
failed=0

while IFS= read -r line; do
    case $line in
        '' | '#'*) continue ;;
    esac
    expression=${line%% => *}
    expected=${line#* => }
    actual=$("$calc" "$expression")
    if [ "$actual" = "$expected" ]; then
        passed=$((passed + 1))
    else
        failed=$((failed + 1))
        printf 'FAIL: %s\n  expected: %s\n  actual:   %s\n' "$expression" "$expected" "$actual"
    fi
done < "$cases"

printf 'check_calc: %d cases, %d failed\n' "$((passed + failed))" "$failed"
[ "$failed" -eq 0 ]
