"""Crash, outage and perception fault injection against the actual CLI.

Every case states a gap between what the model is told and what is really on
disk, on the wire or in the process table. Run after cargo build --release, or
set GAP_TEST_EXE. Pass case names to run a subset; --report never stops early.
"""
import sys
import tempfile

from resilience_cases import (  # noqa: F401 - registers test cases on import
    perception_and_context,
    network_and_recovery,
    undo_and_fastpath,
    jobs_and_alarms,
    truthful_reports,
    subagents,
    append_only,
    cancel_and_connections,
    tool_table,
    raw_write,
)
from resilience_cases.harness import CASES, Lab


def main():
    names = [a for a in sys.argv[1:] if not a.startswith("-")]
    report = "--report" in sys.argv
    failed = []
    for fn in CASES:
        if names and fn.__name__ not in names:
            continue
        with tempfile.TemporaryDirectory() as root:
            lab = Lab(root)
            try:
                fn(lab)
                print("PASS", fn.__name__, flush=True)
            except Exception as error:  # noqa: BLE001 - reported below
                failed.append(fn.__name__)
                print("FAIL", fn.__name__, "::", str(error).replace("\n", " ")[:220], flush=True)
                if not report:
                    raise
            finally:
                lab.server.shutdown()
    print(f"{len(failed)} failed")
    sys.exit(bool(failed))


if __name__ == "__main__":
    main()
