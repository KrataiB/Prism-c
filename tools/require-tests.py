"""Require exact successful libtest records, not just a successful Cargo exit."""

import sys


def missing_tests(lines, required):
    pending = {f"test {name} ... ok": name for name in required}
    for line in lines:
        pending.pop(line.rstrip("\r\n"), None)
    return sorted(pending.values())


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit("No required tests specified")
    sample = ["test one ... ok\n", "test two ... ignored\n", "test three_extra ... ok\n"]
    if missing_tests(sample, ["one", "two", "three", "absent"]) != ["absent", "three", "two"]:
        sys.exit("Test result parser self-check failed")
    if missing_tests(["running 0 tests\n"], ["one"]) != ["one"]:
        sys.exit("Empty test run self-check failed")
    missing = missing_tests(sys.stdin, sys.argv[1:])
    if missing:
        sys.exit("Required tests did not pass: " + ", ".join(missing))
