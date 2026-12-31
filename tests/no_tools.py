"""A headless text-only caller must not dispatch unsolicited model calls."""

import tempfile

from custom_provider import Lab, delta, tool

with tempfile.TemporaryDirectory() as root:
    lab = Lab(root)
    lab.alpha.steps = [[tool("bash", command="touch leaked"), delta("tool_calls")]]
    out = lab.ask("alpha/think", "--no-tools", expected=1)
    assert out[-1]["status"] == "failed" and not (lab.wd / "leaked").exists()
    assert not lab.alpha.bodies()[0].get("tools")
    assert lab.ask("alpha/think", "--no-tools", sid="ok")[-1]["text"] == "COMPLETE"
    print("PASS text-only requests")
