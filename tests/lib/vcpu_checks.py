"""What every vCPU's report from `natemu-host run-program` must satisfy whatever the vCPU ran: the translation accounting
(`per_vcpu_checks`) and the accounting of its kicks (`kick_checks`, `places`). Each returns or sums plain values; no VM."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)


def kick_checks(out, kicks=None):
    """Doorbell accounting of one vCPU's output (`kicks`: every kick must have been issued)."""
    k, problems = out.get('kicks'), []
    if k is None: return ['no kick report']
    spi = k['irqs'] - k['irq_sgis']
    # Every host kick is acknowledged once or still pending at the end (none lost or doubled).
    if spi + k['pending'] != k['issued']: problems.append(f"host doorbells {spi} + pending {k['pending']} != issued {k['issued']}")
    # Every doorbell stopped the vCPU once, or merged into the stop it wanted already.
    # Variant C hot-page promotion's bounded fallback stop (`Ring::Promote`) also takes the doorbell path
    # without being counted in `k['irqs']`.
    fallback = ((out.get('stats') or {}).get('k1') or {}).get('promotion', {}).get('fallback_stops', 0)
    if not (k['irqs'] <= k['stops'] + k['merged'] <= k['irqs'] + fallback):
        problems.append(f"stops {k['stops']} + merged {k['merged']} != doorbells {k['irqs']} (fallback_stops={fallback})")
    places = k['stops_entry'] + k['stops_dispatch'] + k['stops_l1'] + k['stops_exit'] + k['stops_resident']
    if places != k['stops']: problems.append(f"stops by place {places} != stops {k['stops']}")
    if out['stats']['stops'] != k['stops']: problems.append(f"resident stops {out['stats']['stops']} != {k['stops']}")
    # A merge is a failure only when the host kicker is the vCPU's only kick source (`kicks` given): it waits for each
    # stop before the next kick, while a peer's resident kick may legitimately land on a stop already wanted.
    if kicks is not None and k['merged']: problems.append(f"{k['merged']} doorbells merged")
    if kicks is not None and k['issued'] != kicks: problems.append(f"{k['issued']} of {kicks} kicks issued before the end")
    return problems


def places(ks):
    """Stops by place, summed over kick reports."""
    return {p: sum(k[f'stops_{p}'] for k in ks) for p in ('entry', 'dispatch', 'l1', 'exit', 'resident')}


def per_vcpu_checks(out, extra_contexts=0):
    """Checks every vCPU's output must pass whatever it ran."""
    problems = []
    if not out.get('tso'): problems.append('EnTSO not read back')
    if not out.get('frame_intact'): problems.append('FEX frame changed')
    st = out['stats']
    # (K1: a RIP whose linear page maps other bytes now, `remapped`, is translated again from those.)
    if st['flushes'] == 1 and st['invalidations'] == 0 and st['steps'] == 0:
        if st.get('distinct_mappings') is not None:
            k1 = st.get('k1', {})
            ordinary = st.get('ordinary_requests')
            # Post-turnover Variant C region compiles (or declined single-block fallbacks) legitimately re-translate
            # an existing (rip, context, frames) mapping once without an SMC invalidation.
            promo = st.get('region_compiles', 0) + st.get('region_declined', 0)
            if ordinary is not None:
                checks = k1.get('reuse', {}).get('checks', 0)
                if not (st['distinct_mappings'] <= ordinary <= st['distinct_mappings'] + promo) or st['requests'] > st['distinct_mappings'] + promo:
                    problems.append(f"ordinary host requests {ordinary} != {st['distinct_mappings']} distinct (rip, context, frames) mappings")
                if st['host_requests'] < ordinary or st['host_requests'] > ordinary + checks:
                    problems.append(f"total host requests {st['host_requests']} outside [{ordinary}, {ordinary + checks}]")
            else:
                checks = k1.get('reuse', {}).get('checks', 0) if k1.get('global_flushes', 0) else 0
                if not (st['distinct_mappings'] <= st['host_requests'] <= st['distinct_mappings'] + checks + promo) or st['requests'] > st['distinct_mappings'] + promo:
                    problems.append(f"host requests {st['host_requests']} != {st['distinct_mappings']} distinct (rip, context, frames) mappings")
        elif not st.get('k1', {}).get('remapped') and st['host_requests'] != st['distinct'] + extra_contexts:
            problems.append(f"host requests {st['host_requests']} != {st['distinct']} distinct RIPs + {extra_contexts} additional code contexts")
    return problems
