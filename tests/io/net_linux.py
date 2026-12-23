"""Stock-Linux networking through the user-mode NAT: one check per case and vCPU count, each a boot. The cases, the guest, the
host's part and the judge are run_net_linux.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass, field

import run_net_linux as logic
from testkit.driver import Check, Driver, Group
from testkit import guest_files  # noqa: E402


class NetLinux(Driver):
    @dataclass
    class Params:
        cases: list = field(default_factory=lambda: list(logic.CASES))      # also of EXTRA_CASES
        vcpus: list = field(default_factory=lambda: [2])
        offline: bool = False                   # skip the DNS and HTTPS checks that need the internet

    def groups(self, ctx, case):
        p, transport = case.params, case.launch.get('machine.transport.nic') or 'mmio'
        if bad := set(p.cases) - {*logic.CASES, *logic.EXTRA_CASES}: raise ValueError(f'no case {", ".join(sorted(bad))}')
        prepared = ctx.out / 'prepared'         # the guest and the served files, once for all groups
        logic.prepare(prepared, transport)
        for name in p.cases:
            for vcpus in p.vcpus: yield Group(f'{name}-n{vcpus}', data=(name, int(vcpus), transport, prepared))

    def run(self, ctx, case, group):
        name, vcpus, transport, prepared = group.data
        blob_sha = logic.verified(prepared)
        host = '127.0.0.1' if name in logic.LOCAL_CASES else guest_files.lan_address()
        with logic.serving([name], host, prepared, ctx.out) as servers:
            reasons, recorded = logic.run_case(ctx.natemu(case.launch, 'vm'), name, vcpus, host, prepared, blob_sha,
                                               case.params.offline, transport, servers)
        if recorded: print('\n'.join(recorded), flush=True)
        ctx.check(Check(group.name, 'fail' if reasons else 'match', reasons, note='; '.join(recorded)))
