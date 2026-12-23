"""Writes the interpreter's corpus (tests/interp/interp_cases.py) as one JSON document.

    python3 tests/interp/write_interp_cases.py -o cases.json [--seed N]
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse
import json

import interp_cases


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('-o', '--output', required=True)
    ap.add_argument('--seed', type=int, default=interp_cases.SEED)
    a = ap.parse_args(argv)
    doc = interp_cases.corpus(a.seed)
    pathlib.Path(a.output).write_text(json.dumps(doc, indent=1, sort_keys=True) + '\n')
    print(f'{len(doc["cases"])} cases -> {a.output}')


if __name__ == '__main__':
    testenv.require_framework(__file__)
    main()
