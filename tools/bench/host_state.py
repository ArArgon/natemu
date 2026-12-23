"""This Mac while a benchmark runs on it: its load, heat and power, recorded beside the numbers."""
import datetime
import subprocess


def sh(cmd, **kw):
    r = subprocess.run(cmd, shell=isinstance(cmd, str), capture_output=True, text=True, **kw)
    return (r.stdout + r.stderr).strip()


def host_state():
    return {'time': datetime.datetime.now().isoformat(timespec='seconds'), 'uptime': sh('uptime'),
            'cpu_usage': sh("top -l 2 -n 0 -s 1 | grep 'CPU usage' | tail -1"), 'thermal': sh('pmset -g therm | head -3'),
            'power': sh('pmset -g batt | head -2'), 'top_cpu': sh('ps -Ao pcpu,comm -r | head -6')}
