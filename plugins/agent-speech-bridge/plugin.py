"""One turn.completed -> one queued report. No automatic retry or tray startup."""
import json
import os
from pathlib import Path
import subprocess
import sys


def bridge():
    override = os.getenv('GAP_SPEECH_BRIDGE')
    if override:
        if not Path(override).is_absolute():
            raise ValueError('Expected an absolute bridge path')
        return [override]
    if os.name == 'nt':
        home = Path(os.environ['USERPROFILE'])
        python = sys.executable
        cli = home / 'Tools/listen-hotkey/dist/listen_cli.py'
    else:
        user = os.getenv('GAP_SPEECH_WINDOWS_USER', 'Administrator')
        python = f'/mnt/c/Users/{user}/AppData/Local/Programs/Python/Python311/python.exe'
        cli = rf'C:\Users\{user}\Tools\listen-hotkey\dist\listen_cli.py'
    return [python, '-X', 'utf8', str(cli)]


def run():
    event = json.load(sys.stdin)
    if event['api_version'] != 1 or event['event'] != 'turn.completed':
        return False
    text = event['output']['speech'].strip()
    if not text or len(text) > 400:
        return False
    result = subprocess.run(
        bridge() + ['speak', '--stdin', '--title', 'gap-harness', '--client', 'gap-harness'],
        input=text.encode('utf-8'), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        timeout=6, creationflags=getattr(subprocess, 'CREATE_NO_WINDOW', 0),
    )
    return result.returncode == 0 and json.loads(result.stdout).get('ok') is True


if __name__ == '__main__':
    try:
        ok = run()
    except (OSError, ValueError, KeyError, subprocess.TimeoutExpired):
        ok = False
    print(json.dumps({'ok': ok}))
    sys.exit(0 if ok else 1)
