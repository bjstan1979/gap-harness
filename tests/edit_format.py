"""Offline CLI regression for inline Rust format checks. Requires rustfmt and cargo."""
import os
from pathlib import Path
import tempfile

from edit_resume import Lab, run


def exercise(lab):
    # Lab isolates HOME. Keep the installed toolchain available to rustup proxies.
    for name in ("RUSTUP", "CARGO"):
        lab.env.setdefault(name + "_HOME", str(Path.home() / ("." + name.lower())))
    (lab.wd / "Cargo.toml").write_text('[package]\nname="demo"\nversion="0.1.0"\nedition="2024"\n')
    (lab.wd / "src").mkdir()
    path = lab.wd / "src/lib.rs"
    original = b"fn one() {}\r\nfn two() {}\r\n"
    path.write_bytes(original)
    read = ("read", {"path": "src/lib.rs", "offset": 2, "limit": 1})
    patch = {"path": "src/lib.rs", "edits": [{"startLine": 2, "newText": "fn two(){let x=1;} "}]}
    check = "rustfmt --edition 2024 --check src/lib.rs"
    formatted = b"fn one() {}\r\nfn two() {\r\n    let x = 1;\r\n}\r\n"
    result = run(lab, "fmt", read, ("edit", dict(patch, verify=check)))[-1]
    assert not result["isError"] and path.read_bytes() == formatted, result
    body = lab.alpha.bodies()[-1]
    schema = next(t["function"] for t in body["tools"] if t["function"]["name"] == "edit")
    fields = schema["parameters"]["properties"]
    assert "retry" in fields and "autoformat" in fields["verify"]["description"]
    output = next(m["content"] for m in reversed(body["messages"]) if m["role"] == "tool")
    assert "rustfmt adjusted" in output and "let x = 1;" in output, output
    path.write_bytes(original)
    undo = run(lab, "undo", read, ("edit", dict(patch, verify=check)),
               ("undo", {"action": "undo"}))[-1]
    assert not undo["isError"] and path.read_bytes() == original, undo

    batch = {"files": [patch], "verify": "cargo fmt --all -- --check && exit 7"}
    result = run(lab, "later", read, ("edit", batch))[-1]
    assert result["isError"] and result["process"]["exit_code"] == 7, result
    assert path.read_bytes() == formatted

    # A pre-existing violation on an unread line must survive and fail verification.
    path.write_text("fn one(){}\nfn two() {}\n")
    result = run(lab, "outside", read, ("edit", dict(patch, verify=check)))[-1]
    assert result["isError"] and path.read_text() == "fn one(){}\nfn two(){let x=1;} \n", result

    for sid, extra in [("plain", {}), ("other", {"verify": "true"})]:
        path.write_bytes(original)
        result = run(lab, sid, read, ("edit", dict(patch, **extra)))[-1]
        assert not result["isError"] and b"let x=1;" in path.read_bytes(), result

    path.write_bytes(original)
    # Applying a preview must not silently change the previewed bytes.
    preview, applied = run(lab, "preview", read, ("edit", dict(patch, dryRun=True)),
                           ("edit", {"retry": "op1", "dryRun": False, "verify": check}))[-2:]
    assert not preview["isError"] and applied["isError"], (preview, applied)
    assert b"let x=1;" in path.read_bytes(), applied

    path.write_bytes(original)
    exact = {"path": "src/lib.rs", "edits": [{"oldText": "fn two() {}", "newText": "fn two(){}"}]}
    result = run(lab, "literal", ("edit", dict(exact, verify=check)))[-1]
    assert result["isError"] and path.read_bytes() == original.replace(b"two() {}", b"two(){}"), result

    path.write_text("fn one() {}\nfn middle() {}\nfn two() {}\n")
    multi = {"path": "src/lib.rs", "edits": [
        {"startLine": 1, "newText": "fn one(){let x=1;}"},
        {"afterLine": 2, "newText": "fn extra(){let y=2;}"}
    ], "verify": "cargo fmt --check"}
    result = run(lab, "multi", ("read", {"path": "src/lib.rs"}), ("edit", multi))[-1]
    assert not result["isError"], result
    assert path.read_text() == ("fn one() {\n    let x = 1;\n}\nfn middle() {}\n"
                                "fn extra() {\n    let y = 2;\n}\nfn two() {}\n")
    print("PASS Rust checks, schema, diff, CRLF, undo, later failure, unrelated lines, literal and multi")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        exercise(Lab(root))
