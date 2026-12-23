#!/usr/bin/env python3
"""S1a check: fexc's access sites against the fixture programs and against the emitted code.

Run by the framework (tests/static/fexc_sites.py, one check per program); `known_ok` and `slice1` below are its parameters.

`slice1` compiles with `--profile slice1` (S1c): hardware TSO (plain ldr/str), exits through the dispatcher gate, block
cutting (no fixture instruction is cut since S3e admitted memory xchg, a `swap` site); the exit
literals (8-byte guest RIPs inside the code region) are not instructions and are masked from the disassembly.

For each program in fixtures/slice1/programs.json (compiled at its rip, 64-bit):
  1. EXPECTED vs SITES: the memory accesses the generator's `asm` implies (one per explicit memory operand,
     two for a read-modify-write, plus the implicit stack access of push/pop) must equal the exported sites per
     guest instruction (kind class and width). A fused push/pop pair counts for both of its guest instructions.
     `lea` has no access. Intent/rmw/segment must agree too.
  2. CODE vs SITES: disassembling the emitted code with `xcrun objdump`, every load/store whose base is not
     x28/sp (PC-relative literal loads have no base and are skipped) must be a site, and every site must sit on
     such an instruction of the matching width, base register and direction.
  3. the dense (default) and --sparse-pc tables give identical code bytes (sparse sites are unreliable: an instruction
     without a GuestOpcode is attributed to the previous one); the binary `--object` file agrees with the JSON.
Mismatches are reported, never skipped, in two kinds. `ERROR` is always a failure, including narrowed BT operands.
  ELIMINATED  a cmp/test/bt memory read whose flags are overwritten later has no native access at all (flag elimination
              deletes the flag computation, then dead-code elimination deletes the load): its fault is lost. Belongs to
              the precision work (S1b); fails unless known_ok is set.
A program fails if it has any ERROR, or any ELIMINATED without known_ok.
"""
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1])); from raw_root import RAW_ROOT  # noqa: E402
KNOWN_OK = False