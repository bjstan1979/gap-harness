"""Live, outcome-only edit scenarios. Run with --live --output <new directory>."""

import argparse
import subprocess
import sys
from pathlib import Path

import edit_stress as stress


def check_checkout(wd):
    """Check public behavior in a fresh interpreter, outside the model's context."""
    program = """
from checkout import total
from reports import receipt
for n in (0, 1, 2, 5, 12):
    rows = [(str(i), p, q) for i, (p, q) in enumerate([(5, 1), (15, 1), (99, 3), (25, 0), (10001, 2)] * 3)][:n]
    saved = list(rows)
    for rate in (0, 1, 10, 33, 50, 99, 100):
        expected = sum((price * qty * (100 - rate) + 50) // 100 for _, price, qty in rows)
        assert total(iter(rows), discount=rate) == expected, (n, rate)
        assert receipt(iter(rows), discount=rate) == f'{n} items / {expected} cents'
    assert total(rows) == sum(p * q for _,p,q in rows)
    assert receipt(rows) == f'{n} items / {total(rows)} cents'
    assert rows == saved
for f in (receipt, total):
    for rate in (-1, 101):
        try: f([], discount=rate)
        except ValueError: pass
        else: raise AssertionError('invalid discount accepted')
"""
    try:
        result = subprocess.run(
            [
                sys.executable,
                "-IB",
                "-c",
                "import sys; sys.path.insert(0, '.')\n" + program,
            ],
            cwd=wd,
            capture_output=True,
            check=False,
            timeout=10,
        )
    except subprocess.TimeoutExpired:
        return ["behavior check timed out"]
    return (
        []
        if result.returncode == 0
        else [result.stderr.decode(errors="replace")[-400:]]
    )


def scenarios():
    cases = {}
    src = "key\nuse(key, tag, tag)\nif active:\n\twork()\nif queued:\n\twork()\n"
    cases["dispatch"] = (
        {"handler.py": src, "配置 1.ini": stress.MIX},
        {
            "handler.py": src.replace(
                "use(key, tag, tag)", "use(tag, key, key)"
            ).replace("if queued:\n", "if queued:\n\tprepare()\n"),
            "配置 1.ini": stress.CASES["mixed"][1]["配置 1.ini"],
        },
        (
            "调整排队处理。handler.py 中只交换 use 调用里 key 和 tag 两个标识符的所有出现，"
            "只在 queued 分支的 work() 前增加单独一行 prepare()。配置中只开启乙段的 mode。"
        ),
    )
    data = "".join(f"{n:05d}|OLD|组{n % 7}\n" for n in range(1, 4001)) + "end=OLD"
    cases["ledger"] = (
        {"ledger.txt": data, "audit.txt": "state=pending\nrows=0\n"},
        {
            "ledger.txt": data.replace("|OLD|", "|NEW|").replace(
                "02001|NEW|", "02001|HOLD|"
            ),
            "audit.txt": "state=ready\nrows=4000\n",
        },
        (
            "迁移 ledger.txt 中所有编号记录，第二列改为 NEW，唯一例外是编号 02001 要改为 HOLD。"
            "尾部的非编号记录保持原样。在 audit.txt 中更新实际记录总数和状态 ready。请核实最终分布。"
        ),
    )
    cases["join"] = (
        {
            "release.txt": "title\r\nsplit-\r\nname\nobsolete\r\nend\n",
            "说明.md": "甲\n- 待发布\n乙\n- 待发布\n丙\n- 待发布",
        },
        {
            "release.txt": "title\r\nsplit-NAME\nend\nchecksum=pending\n",
            "说明.md": "甲\n- 待发布\n乙\n- 已发布\n丙\n- 待发布",
        },
        (
            "整理 release.txt：拼接 split- 和 name 成一行 split-NAME，沿用原 name 行的 LF，"
            "删除 obsolete 行，在 end 下一行追加 checksum=pending 并保留最终 LF。说明.md 只把乙的状态改成已发布。"
        ),
    )
    # Separate control, with identical source bytes and oracle. Keep the original
    # prompt intact so case mistakes stay visible across runs.
    source, expected, task = cases["join"]
    cases["join_explicit"] = (
        source,
        expected,
        task.replace(
            "拼接 split- 和 name 成一行 split-NAME",
            "先把 name 转成大写 NAME，再拼接到 split- 后面得到 split-NAME",
        ),
    )
    manifest = {
        f"地区 {i:02}.ini": f"[live]\nport={8000 + i}\n[test]\nport={8000 + i}\n"
        for i in range(1, 22)
    }
    cases["rollout"] = (
        manifest,
        {
            **{k: v.replace("port=8", "port=9", 1) for k, v in manifest.items()},
            "上线/状态.txt": "ready=21\n",
            "上线/.keep": "",
        },
        (
            "所有地区配置的 live 端口加 1000，test 段保持原样。新增空文件 上线/.keep，"
            "以及 上线/状态.txt，内容为 ready= 后接实际变更地区数，末尾一个 LF。检查没有漏改。"
        ),
    )
    rows = "".join(f"    rule({i}, 'keep')\n" for i in range(1, 151))
    legacy = "def load():\n" + rows + "    return 'v1'\n"
    cases["rules"] = (
        {"registry.py": legacy, "version": "v1"},
        {
            "registry.py": legacy.replace("    rule(1,", "    begin()\n    rule(1,")
            .replace("    rule(51, 'keep')\n", "")
            .replace("rule(100, 'keep')", "rule(100, 'safe')")
            .replace("    return 'v1'", "    commit()\n    return 'v2'"),
            "version": "v2",
        },
        (
            "升级规则注册表到 v2。load 先调用 begin()，移除编号 51 的规则，编号 100 的模式改为 safe，"
            "其余规则保持原编号和顺序。在 return 前调用 commit()。每个调用单独成行。同步返回值和 version 文件。"
        ),
    )
    cases["checkout"] = (
        {
            "checkout.py": "def total(rows):\n    return sum(price * qty for _, price, qty in rows)\n",
            "reports.py": "from checkout import total\n\ndef receipt(rows):\n    return f'{len(rows)} items / {total(rows)} cents'\n",
        },
        check_checkout,
        (
            "给结算模块和收据模块加折扣功能，设计与实现方式自行决定。total 和 receipt 均支持可选关键字参数 "
            "discount，默认 0，表示减免百分之几。输入为 0 到 100 的整数，越界即使空订单也抛 ValueError。"
            "按每行单价乘数量后打折，四舍五入到分再相加，正好半分向上。收据格式不变，items 是行数。"
            "支持一次性迭代器，不改输入，不破坏旧调用。请自己设计测试并验证，使用 Python 标准库。"
        ),
    )
    return cases


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--exe", type=Path, default=Path("target/release/gap-harness"))
    free = scenarios()
    parser.add_argument("--cases", nargs="+", choices=list(free), default=list(free))
    args = parser.parse_args()
    args.output.mkdir(mode=0o700, parents=True, exist_ok=False)
    args.open_tools = True
    args.save_trace = True
    prompt = (
        "请在当前项目完成以下任务，文件修改使用 edit，检查和验证方法自行决定。"
        "保留未要求改变的内容及其字节格式，包括缩进、BOM、混合换行和文件末尾状态。"
        "不要留下临时文件，完成后简短汇报。\n"
    )
    raise SystemExit(
        0
        if stress.run(args, "codebuddy", cases=free, prompt=prompt, timeout=210)
        else 1
    )
