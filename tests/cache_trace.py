"""Offline R1 transport and reporting checks. Run against the release binary."""
import json
import sys
import tempfile
from pathlib import Path

from custom_provider import OK, Lab, delta, tool

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "evals"))
from cache_report import report


def exercise(lab):
    def ask(sid, enabled=True):
        lab.alpha.seen.clear()
        lab.alpha.steps = [[tool("bash", command="echo witness"), delta("tool_calls"), OK[-1]], OK]
        result = lab.ask("alpha/think", sid=sid, GAP_CACHE_TRACE=str(int(enabled)))
        assert result[-1]["status"] == "completed"
        return lab.alpha.bodies(), result[-1]

    plain, before = ask("plain", False)
    (lab.config.parent / "sessions").rename(lab.config.parent / "previous")
    tracked, after = ask("plain")
    assert "cache_trace" not in before["telemetry"]
    assert len(plain) == len(tracked) == 2
    assert plain == tracked
    trace = after["telemetry"]["cache_trace"]
    assert [r["changes"] for r in trace] == [["first"], []], trace
    assert "witness" not in json.dumps(trace)
    assert trace[1]["previous_input"] == 100
    stats = report([json.dumps(after)])["all"]
    assert stats["stable_request_pct"] == 100
    assert stats["stable_previous_input_coverage_pct"] == 64
    print("PASS identical bodies and request count; prefix stability and coverage")

    lab.alpha.steps = [[delta(content="done"), delta("stop")]]
    missing = lab.ask("alpha/think", sid="missing", GAP_CACHE_TRACE="1")[-1]
    assert report([json.dumps(missing)])["all"]["hit_pct"] is None
    print("PASS missing cache usage")

    for _ in range(5):
        lab.ask("alpha/think", sid="compact")
    lab.alpha.steps = [[delta(content="## Progress\n- SUMMARY"), delta("stop"), OK[-1]], OK]
    final = lab.ask("alpha/think", sid="compact", GAP_AUTO_COMPACT_TOKENS="1", GAP_CACHE_TRACE="1")[-1]
    rows = final["telemetry"]["cache_trace"]
    assert rows[0]["changes"] == ["summary"] and "compaction" in rows[1]["changes"], rows
    assert report([json.dumps(final)])["compaction"]["input_tokens"] == 100
    print("PASS summary separated from post-compaction request")

    tasks = [{"name": f"reader{i}", "mode": "explore", "prompt": "reply OK"} for i in range(2)]
    lab.alpha.steps = [[tool("subagent", action="run", tasks=tasks), delta("tool_calls"), OK[-1]], OK, OK, OK]
    result = lab.ask("alpha/think", sid="parallel", GAP_CACHE_TRACE="1")[-1]
    data = report([json.dumps(result)])
    assert data["subagents"]["requests_by_change"] == {"first": 2}, data
    assert data["main"]["requests"] == 2 and not data["incomplete"]
    print("PASS isolated child observations")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        exercise(Lab(root))
