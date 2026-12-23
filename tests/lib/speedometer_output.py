"""What Speedometer's page prints on the guest's console (tests/bench/speedometer/hook.js and serve.py)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import re


def parse_json_line(text: str, tag: str):
    """The JSON object of the last console line `SP <tag> {...}` in `text` (None when there is none or it is unreadable).
    The console may end lines with CR, carry stray bytes before the tag, and be cut off: the object is decoded from its
    first brace, so what follows it is ignored."""
    found = None
    for m in re.finditer(rf'SP {re.escape(tag)} (\{{)', text):
        try: d, _ = json.JSONDecoder().raw_decode(text, m.start(1))
        except ValueError: continue
        if isinstance(d, dict): found = d
    return found
