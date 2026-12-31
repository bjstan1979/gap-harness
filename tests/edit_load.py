"""Offline pressure tests against the Linux release (or GAP_TEST_EXE)."""

import random
import tempfile
from concurrent.futures import ThreadPoolExecutor

from custom_provider import OK, Endpoint, Lab, delta, tool


def batch(files):
    return [[tool("edit", files=files), delta("tool_calls")], OK]


def shuffled_edits(lab):
    rng = random.Random(20261228)
    for run in range(25):
        files, expected = [], {}
        for k in range(20):
            path = lab.wd / f"文 {k}.txt"
            source, target, edits = [], [], []
            for n in range(1, 11):
                line = f"\t{k:02d}·{n}😀"
                eol = rng.choice(["\n", "\r\n"] if n < 10 else ["\n", "\r\n", ""])
                change = line + "甲"
                source.append(line + eol)
                target.append(change + eol)
                edits.append({"oldText": line, "newText": change})
            bom = rng.choice(["", "\ufeff"])
            path.write_bytes((bom + "".join(source)).encode())
            expected[path] = (bom + "".join(target)).encode()
            rng.shuffle(edits)
            files.append({"path": path.name, "edits": edits})
        lab.beta.seen.clear()
        lab.beta.steps = batch(files)
        events = lab.ask("beta/small", sid=f"many-{run}")
        assert [e["isError"] for e in events if e["type"] == "tool_end"] == [False]
        for path, data in expected.items():
            assert path.read_bytes() == data, (run, path)
    print("PASS 25 batches x 20 files x 10 shuffled edits", flush=True)


def mixed_fragments(lab):
    # Build expected bytes directly. Replacements deliberately reintroduce
    # other needles so sequential mutation would corrupt the result.
    rng = random.Random(20261229)
    for run in range(10):
        files, expected = [], {}
        for k in range(20):
            path = lab.wd / f"混合 {k}.txt"
            bom = rng.choice(["", "\ufeff"])
            first, second, third, fourth = [rng.choice(["\r\n", "\n"]) for _ in range(4)]
            eof = rng.choice(["", "\r\n", "\n"])
            ind = rng.choice(["    ", "\t"])
            original = (f"{bom}name{first}say(name, 😺, tag, tag){second}"
                        f"{ind}work(){third}{ind}work(){fourth}末尾{eof}")
            path.write_bytes(original.encode())
            arg = rng.choice(["别名", "name + tag", "🐈"])
            edits = [
                dict(oldText="name", nearLine=2, newText=arg),
                dict(oldText="😺", newText=""),
                dict(oldText="tag", replaceAll=True, newText="name"),
                dict(oldText="work()", nearLine=4, newText="start()\nwork()"),
                dict(oldText="末尾", newText="终点"),
            ]
            # Insertion before an unchanged suffix inherits the preceding EOL.
            expected[path] = (
                f"{bom}name{first}say({arg}, , name, name){second}"
                f"{ind}work(){third}{ind}start(){third}{ind}work(){fourth}终点{eof}").encode()
            rng.shuffle(edits)
            files.append(dict(path=path.name, edits=edits))
        rng.shuffle(files)
        lab.beta.seen.clear()
        lab.beta.steps = batch(files)
        events = lab.ask("beta/small", sid=f"mixed-{run}")
        assert [e["isError"] for e in events if e["type"] == "tool_end"] == [False], events[-3:]
        for path, data in expected.items():
            assert path.read_bytes() == data, (run, path, data, path.read_bytes())
    print("PASS 10 batches x 20 files x 5 interacting edits", flush=True)


def compete(lab):
    # Separate scripted responses, shared workspace and lock directory.
    endpoints = [Endpoint() for _ in range(8)]
    lab.write({str(j): {"base_url": e.url} for j, e in enumerate(endpoints)})
    paths = [lab.wd / f"file-{k}" for k in range(6)]

    def writer(j, cycle):
        events = lab.ask(f"{j}/small", sid=f"race-{cycle}-{j}")
        return [e["isError"] for e in events if e["type"] == "tool_end"]

    with ThreadPoolExecutor(8) as pool:
        for cycle in range(12):
            for path in paths:
                path.write_text("original")
            for j, endpoint in enumerate(endpoints):
                endpoint.seen.clear()
                operation = {"oldText": "original", "newText": f"winner-{j}"}
                order = paths if j % 2 else reversed(paths)
                endpoint.steps = batch([{"path": p.name, "edits": [operation]} for p in order])
            results = list(pool.map(writer, range(8), [cycle] * 8))
            assert results.count([False]) == 1 and results.count([True]) == 7, results
            winner = results.index([False])
            for path in paths:
                assert path.read_text() == f"winner-{winner}", (cycle, results, path)
    print("PASS 12 rounds of 8 competing CLI processes x 6 files")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as home:
        lab = Lab(home)
        shuffled_edits(lab)
        mixed_fragments(lab)
        compete(lab)
